//! Engine handler for `document.convert` (spec #4755, #4852, #4853, #5152;
//! ADR 0119).
//!
//! Converts caller-supplied Base64 bytes offline on the engine's analysis pool
//! (or through a confined offline process Extractor Plugin) with zero network
//! I/O, zero browser launch, zero Run, zero index/history, and zero implicit
//! persistence. Registered only in Collie's full composition (inherited by
//! Foxhound), never in the Browser host composition (ADR 0096).

use data_encoding::BASE64;
use goodfetch_engine::plugin_convert::{
    OfflineDocument, run_offline_extractor, select_offline_extractor,
};
use goodfetch_engine::plugin_kinds::content_type_extractor::{
    is_html_content_type, settings_has_configured_plugins,
};
use goodfetch_engine::settings::Resolved;
use goodfetch_engine::{CallContext, CallError, Contribution, Handler};
use goodfetch_extractor::{
    ConvertError, ConvertInput, classify_convert_content_type, convert_bytes,
    is_builtin_document_content_type, plugin_convert_result, validate_plugin_convert_request,
};
use goodfetch_protocol::connection::{CancelledBy, cancelled_call};
use goodfetch_protocol::convert::{
    CONVERT_INPUT_INVALID, ConvertInputInvalidDetails, ConvertInvalidReason, ConvertParams,
    ConvertResult, ConvertUnsupportedReason, DOCUMENT_CONVERT,
};
use goodfetch_protocol::response_limits::{
    DEFAULT_MAX_BODY_SIZE, LimitSetting, NETWORK_MAX_BODY_SIZE, RESPONSE_LIMIT_EXCEEDED,
    ResponseLimitExceededDetails,
};

/// Contributes the `document.convert` operation handler to Collie's
/// composition (omitted from the Browser host composition per ADR 0096).
pub(crate) fn contribution() -> Contribution {
    Contribution::new("convert").with_handler(Handler::new(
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
        let (essence, _) = classify_convert_content_type(
            params.content_type.as_deref(),
            &decoded,
            params.filename.as_deref(),
        );
        let is_builtin =
            is_html_content_type(&essence) || is_builtin_document_content_type(&essence);
        if let Some(result) = try_convert_with_plugin(
            context,
            resolved,
            &essence,
            is_builtin,
            &decoded,
            decoded_len,
            &params,
        )
        .await?
        {
            return Ok(result);
        }
    }

    let (outcome, decoded) = convert_builtin(context, &params, decoded, effective_limit).await;

    if context.is_cancelled() {
        return Err(cancelled());
    }

    let base_url_for_err = params.base_url.as_deref();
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
                    essence,
                    false,
                    &decoded,
                    decoded_len,
                    &params,
                )
                .await?
            {
                return Ok(result);
            }
            Err(CallError::from_wire(
                err.into_error_object(base_url_for_err),
            ))
        }
        Err(err) => Err(CallError::from_wire(
            err.into_error_object(base_url_for_err),
        )),
    }
}

async fn convert_builtin(
    context: &CallContext,
    params: &ConvertParams,
    decoded: Vec<u8>,
    effective_limit: u64,
) -> (Result<ConvertResult, ConvertError>, Vec<u8>) {
    let work = context.engine().counted_work().clone();
    let work_for_task = work.clone();
    let content_type = params.content_type.clone();
    let filename = params.filename.clone();
    let encoding = params.encoding.clone();
    let base_url = params.base_url.clone();
    let formats = params.formats;
    let fields = params.fields.clone();
    context
        .engine()
        .task_starter()
        .analysis(&work, move || {
            let outcome = {
                let input = ConvertInput {
                    bytes: &decoded,
                    content_type: content_type.as_deref(),
                    filename: filename.as_deref(),
                    encoding: encoding.as_deref(),
                    base_url: base_url.as_deref(),
                    formats,
                    fields: &fields,
                    max_bytes: effective_limit,
                };
                convert_bytes(&input, &work_for_task)
            };
            (outcome, decoded)
        })
        .await
}

async fn try_convert_with_plugin(
    context: &CallContext,
    resolved: Option<&Resolved>,
    essence: &str,
    is_builtin: bool,
    decoded: &[u8],
    decoded_len: u64,
    params: &ConvertParams,
) -> Result<Option<ConvertResult>, CallError> {
    let Some(installed) = select_offline_extractor(
        context,
        resolved,
        essence,
        params.extractor.as_deref(),
        is_builtin,
    )
    .await?
    else {
        return Ok(None);
    };

    let (parsed_base_url, formats) = validate_plugin_convert_request(
        essence,
        params.base_url.as_deref(),
        params.formats,
        &params.fields,
    )
    .map_err(|err| CallError::from_wire(err.into_error_object(params.base_url.as_deref())))?;

    if context.is_cancelled() {
        return Err(cancelled());
    }

    let extracted = run_offline_extractor(
        context,
        resolved,
        installed,
        OfflineDocument {
            essence,
            bytes: decoded,
            base_url: parsed_base_url.as_deref(),
            filename: params.filename.as_deref(),
        },
    )
    .await?;

    let result = plugin_convert_result(
        essence,
        formats,
        &params.fields,
        parsed_base_url,
        decoded_len,
        &extracted,
    )
    .map_err(|err| CallError::from_wire(err.into_error_object(params.base_url.as_deref())))?;

    Ok(Some(result))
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
