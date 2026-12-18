//! Engine handler for `document.convert` (spec #4755, #4852, #4853; ADR 0119).
//!
//! Converts caller-supplied Base64 bytes offline on the engine's analysis pool
//! with zero network I/O, zero browser launch, zero Run, zero index/history,
//! and zero implicit persistence.

use data_encoding::BASE64;
use goodfetch_engine::plugin_convert::{OfflineConvertRequest, try_convert_with_plugin};
use goodfetch_engine::plugin_kinds::content_type_extractor::settings_has_configured_plugins;
use goodfetch_engine::{CallContext, CallError, Contribution, Handler};
use goodfetch_extractor::{ConvertError, ConvertInput, convert_bytes};
use goodfetch_protocol::connection::{CancelledBy, cancelled_call};
use goodfetch_protocol::convert::{
    CONVERT_ENCODING_UNRESOLVED, CONVERT_FORMAT_UNSUPPORTED, CONVERT_INPUT_INVALID,
    ConvertEncodingUnresolvedDetails, ConvertFormatUnsupportedDetails, ConvertInputInvalidDetails,
    ConvertInvalidReason, ConvertParams, ConvertResult, ConvertUnsupportedReason, DOCUMENT_CONVERT,
};
use goodfetch_protocol::page::PASSAGE_INVALID;
use goodfetch_protocol::response_limits::{
    DEFAULT_MAX_BODY_SIZE, LimitSetting, NETWORK_MAX_BODY_SIZE, RESPONSE_LIMIT_EXCEEDED,
    ResponseLimitExceededDetails,
};

/// Registers `document.convert` on `contribution`.
pub(crate) fn with_convert_handler(contribution: Contribution) -> Contribution {
    contribution.with_handler(Handler::new(
        &DOCUMENT_CONVERT,
        |params: ConvertParams, context: CallContext| async move { handle(params, &context).await },
    ))
}

async fn handle(params: ConvertParams, context: &CallContext) -> Result<ConvertResult, CallError> {
    if context.is_cancelled() {
        return Err(cancelled());
    }

    let snapshot = context.engine().settings().snapshot().await;
    let resolved = snapshot.resolved().ok();
    let configured_limit = resolved.map_or(DEFAULT_MAX_BODY_SIZE, |resolved| {
        resolved.get::<u64>(&NETWORK_MAX_BODY_SIZE)
    });
    let (decoded, decoded_len, effective_limit) = decode_bounded_bytes(&params, configured_limit)?;

    if context.is_cancelled() {
        return Err(cancelled());
    }

    let plugins_configured = settings_has_configured_plugins(resolved);
    if params.extractor.is_some() || plugins_configured {
        let essence = classify_essence(
            params.content_type.as_deref(),
            &decoded,
            params.filename.as_deref(),
        );
        if let Some(result) = try_convert_with_plugin(
            context,
            resolved,
            OfflineConvertRequest {
                essence: &essence,
                base64_bytes: &params.bytes,
                raw_bytes_length: decoded_len,
                params: &params,
            },
        )
        .await?
        {
            return Ok(result);
        }
    }

    let work = context.engine().counted_work().clone();
    let work_for_task = work.clone();
    let base_url_for_err = params.base_url.clone();
    let content_type_for_task = params.content_type.clone();
    let filename_for_task = params.filename.clone();
    let encoding_for_task = params.encoding.clone();
    let base_url_for_task = params.base_url.clone();
    let formats_for_task = params.formats;
    let fields_for_task = params.fields.clone();
    let outcome = context
        .engine()
        .tasks()
        .analysis(&work, move || {
            let input = ConvertInput {
                bytes: &decoded,
                content_type: content_type_for_task.as_deref(),
                filename: filename_for_task.as_deref(),
                encoding: encoding_for_task.as_deref(),
                base_url: base_url_for_task.as_deref(),
                formats: formats_for_task,
                fields: &fields_for_task,
                max_bytes: effective_limit,
            };
            convert_bytes(&input, &work_for_task)
        })
        .await;

    if context.is_cancelled() {
        return Err(cancelled());
    }

    match outcome {
        Ok(result) => Ok(result),
        Err(
            err @ ConvertError::Unsupported {
                content_type: Some(_),
                reason: ConvertUnsupportedReason::UnsupportedContentType,
                ..
            },
        ) if params.extractor.is_none() && !plugins_configured => {
            if let ConvertError::Unsupported {
                content_type: Some(ref essence),
                ..
            } = err
                && let Some(result) = try_convert_with_plugin(
                    context,
                    resolved,
                    OfflineConvertRequest {
                        essence,
                        base64_bytes: &params.bytes,
                        raw_bytes_length: decoded_len,
                        params: &params,
                    },
                )
                .await?
            {
                return Ok(result);
            }
            Err(map_convert_error(err, base_url_for_err.as_deref()))
        }
        Err(err) => Err(map_convert_error(err, base_url_for_err.as_deref())),
    }
}

/// Validates `max_bytes` and decodes `params.bytes` without allocating past
/// the effective byte cap.
fn decode_bounded_bytes(
    params: &ConvertParams,
    configured_limit: u64,
) -> Result<(Vec<u8>, u64, u64), CallError> {
    let effective_limit = match params.max_bytes {
        Some(0) => {
            return Err(CallError::new(
                &CONVERT_INPUT_INVALID,
                "`max_bytes` must be at least 1 byte.",
                &ConvertInputInvalidDetails {
                    reason: ConvertInvalidReason::LimitExceeded,
                    detail: "`max_bytes` was 0".to_owned(),
                    fix: "Pass a positive `max_bytes` value or omit it to use `network.max_body_size`.".to_owned(),
                },
            ));
        }
        Some(requested) => requested.min(configured_limit),
        None => configured_limit,
    };

    // Guard Base64 decoded upper bound BEFORE decoding so oversized inputs are
    // rejected without allocating past the limit.
    let encoded_bytes = params.bytes.as_bytes();
    let max_encoded_len = effective_limit
        .saturating_div(3)
        .saturating_add(1)
        .saturating_mul(4);
    let encoded_len = u64::try_from(encoded_bytes.len()).unwrap_or(u64::MAX);
    if encoded_len > max_encoded_len {
        return Err(limit_exceeded_error(
            params.base_url.as_deref(),
            effective_limit,
        ));
    }

    let decoded = BASE64.decode(encoded_bytes).map_err(|err| {
        CallError::new(
            &CONVERT_INPUT_INVALID,
            format!("`bytes` is not valid Base64: {err}."),
            &ConvertInputInvalidDetails {
                reason: ConvertInvalidReason::InvalidBase64,
                detail: err.to_string(),
                fix: "Encode the raw input bytes with standard Base64 before calling `document.convert`.".to_owned(),
            },
        )
    })?;

    let decoded_len = u64::try_from(decoded.len()).unwrap_or(u64::MAX);
    if decoded_len > effective_limit {
        return Err(limit_exceeded_error(
            params.base_url.as_deref(),
            effective_limit,
        ));
    }

    Ok((decoded, decoded_len, effective_limit))
}

/// Resolves the lowercased MIME essence (`type/subtype`) from `content_type` or
/// bounded sniffing when `content_type` is absent or unknown (ADR 0119).
fn classify_essence(declared: Option<&str>, bytes: &[u8], filename: Option<&str>) -> String {
    const UNKNOWN: [&str; 3] = ["*/*", "unknown/unknown", "application/unknown"];
    if let Some(header) = declared {
        let essence = header
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if essence.contains('/') && !UNKNOWN.contains(&essence.as_str()) {
            return essence;
        }
    }
    if bytes.is_empty() {
        return "text/html".to_owned();
    }
    sniff_essence(bytes, filename.unwrap_or("")).to_owned()
}

fn sniff_essence(body: &[u8], path: &str) -> &'static str {
    let content = &body[..body.len().min(1024)];
    let html_slice = &content[..content.len().min(512)];
    let start = html_slice
        .iter()
        .position(|byte| !matches!(byte, b' ' | b'\t' | b'\n' | b'\x0B' | b'\x0C' | b'\r'))
        .unwrap_or(html_slice.len());
    let trimmed = &html_slice[start..];
    if trimmed.starts_with(b"<?xml") {
        return "text/xml";
    }
    for prefix in [
        b"<!DOCTYPE html".as_slice(),
        b"<script",
        b"<html",
        b"<!--",
        b"<head",
        b"<iframe",
        b"<h1",
        b"<div",
        b"<font",
        b"<table",
        b"<a",
        b"<style",
        b"<title",
        b"<b",
        b"<body",
        b"<br",
        b"<p",
    ] {
        if trimmed.len() >= prefix.len() && trimmed[..prefix.len()].eq_ignore_ascii_case(prefix) {
            return "text/html";
        }
    }
    let has_bom = content.starts_with(b"\xFE\xFF")
        || content.starts_with(b"\xFF\xFE")
        || content.starts_with(b"\xEF\xBB\xBF");
    let binary = !has_bom
        && content
            .iter()
            .any(|byte| *byte < 0x20 && !matches!(byte, b'\t' | b'\n' | b'\r' | b'\x0C' | b'\x1B'));
    let fallback = if binary {
        "application/octet-stream"
    } else {
        "text/plain"
    };
    let office_prefix = &content[..content.len().min(8)];
    let cfb = office_prefix.starts_with(b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1");
    let ooxml = office_prefix.starts_with(b"PK\x03\x04");
    if cfb || ooxml {
        let ext = std::path::Path::new(path)
            .extension()
            .and_then(std::ffi::OsStr::to_str);
        if ext.is_some_and(|e| e.eq_ignore_ascii_case("doc") || e.eq_ignore_ascii_case("docx")) {
            return if cfb {
                "application/msword"
            } else {
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
            };
        }
        if ext.is_some_and(|e| e.eq_ignore_ascii_case("xls") || e.eq_ignore_ascii_case("xlsx")) {
            return if cfb {
                "application/vnd.ms-excel"
            } else {
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
            };
        }
        if ext.is_some_and(|e| e.eq_ignore_ascii_case("ppt") || e.eq_ignore_ascii_case("pptx")) {
            return if cfb {
                "application/vnd.ms-powerpoint"
            } else {
                "application/vnd.openxmlformats-officedocument.presentationml.presentation"
            };
        }
    }
    let magic = &content[..content.len().min(42)];
    if magic.starts_with(b"%PDF-") {
        "application/pdf"
    } else if magic.starts_with(b"PK\x03\x04") {
        "application/zip"
    } else if magic.starts_with(b"\x1F\x8B\x08") {
        "application/x-gzip"
    } else if magic.starts_with(b"\x89PNG\x0D\x0A\x1A\x0A") {
        "image/png"
    } else if magic.starts_with(b"\xFF\xD8\xFF") {
        "image/jpeg"
    } else if magic.starts_with(b"GIF87a") || magic.starts_with(b"GIF89a") {
        "image/gif"
    } else {
        fallback
    }
}

/// `CallContext::is_cancelled` tracks the client's `$/cancel` token for this call.
fn cancelled() -> CallError {
    CallError::from_wire(cancelled_call(
        CancelledBy::Client,
        "`document.convert` was cancelled.",
    ))
}

fn limit_exceeded_error(base_url: Option<&str>, limit: u64) -> CallError {
    CallError::new(
        &RESPONSE_LIMIT_EXCEEDED,
        format!("Supplied input exceeded the {limit}-byte conversion limit."),
        &ResponseLimitExceededDetails {
            url: base_url.unwrap_or("").to_owned(),
            setting: LimitSetting::MaxBodySize,
            limit,
        },
    )
}

/// Maps an offline conversion error from `goodfetch-extractor` to its protocol
/// [`CallError`].
#[must_use]
pub fn map_convert_error(err: ConvertError, base_url: Option<&str>) -> CallError {
    match err {
        ConvertError::LimitExceeded { limit, .. } => limit_exceeded_error(base_url, limit),
        ConvertError::EncodingUnresolved { content_type } => CallError::new(
            &CONVERT_ENCODING_UNRESOLVED,
            format!(
                "Could not determine character encoding for `{content_type}` offline without guessing."
            ),
            &ConvertEncodingUnresolvedDetails {
                content_type,
                fix: "Pass an explicit WHATWG `encoding` label (for example `windows-1252` or `shift_jis`)."
                    .to_owned(),
            },
        ),
        ConvertError::Unsupported {
            content_type,
            reason,
            fix,
        } => CallError::new(
            &CONVERT_FORMAT_UNSUPPORTED,
            fix.clone(),
            &ConvertFormatUnsupportedDetails {
                content_type,
                reason,
                fix,
            },
        ),
        ConvertError::Invalid {
            reason,
            detail,
            fix,
        } => CallError::new(
            &CONVERT_INPUT_INVALID,
            detail.clone(),
            &ConvertInputInvalidDetails {
                reason,
                detail,
                fix,
            },
        ),
        ConvertError::PassageInvalid(details) => {
            CallError::new(&PASSAGE_INVALID, details.message.clone(), &details)
        }
    }
}
