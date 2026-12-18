//! Bounded RFC 5322 / MIME `.eml` parser (`mailparse 0.19.0`; spec #4755,
//! #4858; ADR 0119).

use encoding_rs::Encoding;
use goodfetch_encoding::sniff;
use mailparse::body::Body;
use mailparse::{DispositionType, MailHeaderMap, ParsedMail, parse_mail as raw_parse_mail};

use super::{
    AttachmentDisposition, AttachmentOutcome, AttachmentRefusalReason, MailAttachment,
    MessageHeaders, ParsedMessage, format_attachment_origin,
};
use crate::bounded_io::{
    ExpansionBudget, decode_text_bytes_for, limit_exceeded_error, sanitize_archive_path,
    unreadable_document_error,
};
use crate::convert_error::ConvertError;

/// Parses one RFC 5322 / MIME message into headers, decoded plain/HTML bodies,
/// and ordered attachments under `budget`.
pub(super) fn parse_eml_message(
    bytes: &[u8],
    parent: &str,
    position: usize,
    message_origin: &str,
    envelope_from: Option<String>,
    forced_encoding: Option<&'static Encoding>,
    budget: &mut ExpansionBudget,
) -> Result<ParsedMessage, ConvertError> {
    if bytes.is_empty() {
        return Err(unreadable_document_error(
            "email message input is empty".to_owned(),
        ));
    }

    let parsed = raw_parse_mail(bytes)
        .map_err(|err| unreadable_document_error(format!("invalid RFC 5322 email: {err}")))?;

    let headers = extract_headers(&parsed);
    let mut state = EmlWalkState {
        message_origin,
        forced_encoding,
        plain_parts: Vec::new(),
        html_parts: Vec::new(),
        attachments: Vec::new(),
    };
    walk_mime_part(&parsed, &mut state, budget)?;

    let plain_body = join_non_empty(state.plain_parts);
    let html_body = join_non_empty(state.html_parts);

    Ok(ParsedMessage {
        parent: parent.to_owned(),
        position,
        origin: message_origin.to_owned(),
        envelope_from,
        headers,
        plain_body,
        html_body,
        attachments: state.attachments,
    })
}

struct EmlWalkState<'a> {
    message_origin: &'a str,
    forced_encoding: Option<&'static Encoding>,
    plain_parts: Vec<String>,
    html_parts: Vec<String>,
    attachments: Vec<MailAttachment>,
}

fn walk_mime_part(
    part: &ParsedMail<'_>,
    state: &mut EmlWalkState<'_>,
    budget: &mut ExpansionBudget,
) -> Result<(), ConvertError> {
    budget.reserve_entry()?;

    if !part.subparts.is_empty() {
        let mut depth_guard = budget.enter_depth()?;
        for subpart in &part.subparts {
            walk_mime_part(subpart, state, &mut depth_guard)?;
        }
        return Ok(());
    }

    let mime = part.ctype.mimetype.trim().to_ascii_lowercase();
    if mime.starts_with("multipart/") {
        return Ok(());
    }
    let disposition = part.get_content_disposition();
    let declared_filename = extract_part_filename(part, &disposition.params);
    let is_explicit_attachment = disposition.disposition == DispositionType::Attachment;
    let is_embedded_message = mime == "message/rfc822";

    let is_body_part = !is_explicit_attachment
        && declared_filename.is_none()
        && matches!(mime.as_str(), "text/plain" | "text/html");

    if is_body_part {
        let decoded_bytes = decode_part_transfer_bytes(part, budget)?;
        let declared_charset = part.ctype.params.get("charset").map(String::as_str);
        let decoded_text = decode_text_bytes_for(
            &decoded_bytes,
            &mime,
            state.forced_encoding,
            declared_charset,
        )?;
        if mime == "text/plain" {
            state.plain_parts.push(decoded_text.text);
        } else {
            state.html_parts.push(decoded_text.text);
        }
        return Ok(());
    }

    let position = state.attachments.len() + 1;
    let att_disposition = if is_embedded_message {
        AttachmentDisposition::EmbeddedMessage
    } else if is_explicit_attachment {
        AttachmentDisposition::Attachment
    } else {
        AttachmentDisposition::Inline
    };

    let attachment = build_eml_attachment(
        part,
        state.message_origin,
        position,
        &mime,
        att_disposition,
        declared_filename,
        budget,
    )?;
    state.attachments.push(attachment);
    Ok(())
}

fn build_eml_attachment(
    part: &ParsedMail<'_>,
    message_origin: &str,
    position: usize,
    declared_mime: &str,
    disposition: AttachmentDisposition,
    raw_filename: Option<String>,
    budget: &mut ExpansionBudget,
) -> Result<MailAttachment, ConvertError> {
    let normalized_filename = match raw_filename.as_deref() {
        Some(raw) => match sanitize_archive_path(raw) {
            Ok(clean) => Some(clean),
            Err(err) => {
                let origin = format_attachment_origin(message_origin, position, raw);
                return Ok(MailAttachment {
                    parent: message_origin.to_owned(),
                    position,
                    origin,
                    raw_filename,
                    normalized_filename: None,
                    content_type: declared_mime.to_owned(),
                    disposition,
                    size_bytes: 0,
                    outcome: AttachmentOutcome::Refused {
                        reason: AttachmentRefusalReason::PathTraversal,
                        detail: err.to_string(),
                    },
                });
            }
        },
        None => None,
    };

    let fallback_name = format!("attachment-{position}");
    let display_name = normalized_filename.as_deref().unwrap_or(&fallback_name);
    let origin = format_attachment_origin(message_origin, position, display_name);

    let decoded = match decode_part_transfer_bytes_or_refuse(part, budget)? {
        Ok(bytes) => bytes,
        Err((reason, detail)) => {
            return Ok(MailAttachment {
                parent: message_origin.to_owned(),
                position,
                origin,
                raw_filename,
                normalized_filename,
                content_type: declared_mime.to_owned(),
                disposition,
                size_bytes: 0,
                outcome: AttachmentOutcome::Refused { reason, detail },
            });
        }
    };

    let content_type = if declared_mime.is_empty()
        || declared_mime == "application/octet-stream"
        || declared_mime == "unknown/unknown"
    {
        let sniffed = sniff(&decoded, normalized_filename.as_deref().unwrap_or(""));
        if sniffed == "application/octet-stream" && !declared_mime.is_empty() {
            declared_mime.to_owned()
        } else {
            sniffed.to_owned()
        }
    } else {
        declared_mime.to_owned()
    };

    let size_bytes = decoded.len();
    Ok(MailAttachment {
        parent: message_origin.to_owned(),
        position,
        origin,
        raw_filename,
        normalized_filename,
        content_type,
        disposition,
        size_bytes,
        outcome: AttachmentOutcome::Extracted { bytes: decoded },
    })
}

fn decode_part_transfer_bytes(
    part: &ParsedMail<'_>,
    budget: &mut ExpansionBudget,
) -> Result<Vec<u8>, ConvertError> {
    match decode_part_transfer_bytes_or_refuse(part, budget)? {
        Ok(bytes) => Ok(bytes),
        Err((_, detail)) => Err(unreadable_document_error(detail)),
    }
}

/// Decodes a MIME part's `Content-Transfer-Encoding` with strict pre-decode and
/// post-decode byte caps. Budget exhaustion returns `Err(ConvertError)`;
/// malformed Base64/QP encodings return `Ok(Err((MalformedEncoding, detail)))`
/// so attachments can record an isolated refusal without aborting siblings.
fn decode_part_transfer_bytes_or_refuse(
    part: &ParsedMail<'_>,
    budget: &mut ExpansionBudget,
) -> Result<Result<Vec<u8>, (AttachmentRefusalReason, String)>, ConvertError> {
    let max_member = budget.limits().max_member_bytes;
    let max_allowed = max_member.min(budget.remaining_bytes());
    let body = part.get_body_encoded();

    let decoded = match body {
        Body::Base64(b64) => {
            let raw_len = b64.get_raw().len();
            // Base64 expands 3 bytes to 4 bytes plus optional CRLF wrapping; cap raw input
            // before decoding so a giant invalid block cannot trigger huge allocation.
            let max_encoded = max_allowed.saturating_mul(2).saturating_add(1024);
            if raw_len > max_encoded {
                return Err(limit_exceeded_error(format!(
                    "base64 MIME part ({raw_len} encoded bytes) exceeded remaining byte cap ({max_allowed} bytes)"
                )));
            }
            match b64.get_decoded() {
                Ok(bytes) => bytes,
                Err(err) => {
                    return Ok(Err((
                        AttachmentRefusalReason::MalformedEncoding,
                        format!("invalid base64 MIME transfer encoding: {err}"),
                    )));
                }
            }
        }
        Body::QuotedPrintable(qp) => {
            let raw_len = qp.get_raw().len();
            let max_encoded = max_allowed.saturating_mul(3).saturating_add(1024);
            if raw_len > max_encoded {
                return Err(limit_exceeded_error(format!(
                    "quoted-printable MIME part ({raw_len} encoded bytes) exceeded remaining byte cap ({max_allowed} bytes)"
                )));
            }
            match qp.get_decoded() {
                Ok(bytes) => bytes,
                Err(err) => {
                    return Ok(Err((
                        AttachmentRefusalReason::MalformedEncoding,
                        format!("invalid quoted-printable MIME transfer encoding: {err}"),
                    )));
                }
            }
        }
        Body::SevenBit(raw) | Body::EightBit(raw) => {
            let slice = raw.get_raw();
            if slice.len() > max_allowed {
                return Err(limit_exceeded_error(format!(
                    "MIME part ({} bytes) exceeded remaining byte cap ({max_allowed} bytes)",
                    slice.len()
                )));
            }
            slice.to_vec()
        }
        Body::Binary(raw) => {
            let slice = raw.get_raw();
            if slice.len() > max_allowed {
                return Err(limit_exceeded_error(format!(
                    "binary MIME part ({} bytes) exceeded remaining byte cap ({max_allowed} bytes)",
                    slice.len()
                )));
            }
            slice.to_vec()
        }
    };

    if decoded.len() > max_member {
        return Err(limit_exceeded_error(format!(
            "decoded MIME part ({} bytes) exceeded per-member limit ({max_member} bytes)",
            decoded.len()
        )));
    }
    budget.reserve_bytes(decoded.len())?;
    Ok(Ok(decoded))
}

fn extract_headers(parsed: &ParsedMail<'_>) -> MessageHeaders {
    let clean = |name: &str| {
        parsed
            .headers
            .get_first_value(name)
            .map(|value| crate::whitespace::collapsed(&value))
            .filter(|value| !value.is_empty())
    };
    MessageHeaders {
        subject: clean("Subject"),
        from: clean("From"),
        to: clean("To"),
        cc: clean("Cc"),
        date: clean("Date"),
        message_id: clean("Message-ID"),
    }
}

fn extract_part_filename(
    part: &ParsedMail<'_>,
    disposition_params: &std::collections::BTreeMap<String, String>,
) -> Option<String> {
    disposition_params
        .get("filename")
        .or_else(|| part.ctype.params.get("name"))
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn join_non_empty(parts: Vec<String>) -> Option<String> {
    let filtered: Vec<String> = parts
        .into_iter()
        .filter(|part| !part.trim().is_empty())
        .collect();
    if filtered.is_empty() {
        None
    } else {
        Some(filtered.join("\n\n"))
    }
}
