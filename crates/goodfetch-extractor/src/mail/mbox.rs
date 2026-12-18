//! Bounded `.mbox` mailbox parser with strict `From ` envelope framing
//! (spec #4755, #4858).

use encoding_rs::Encoding;

use super::ParsedMessage;
use super::eml::parse_eml_message;
use crate::bounded_io::{
    ExpansionBudget, checked_capacity, limit_exceeded_error, unreadable_document_error,
};
use crate::convert_error::ConvertError;

/// Parses a Unix `.mbox` file into ordered [`ParsedMessage`] records using
/// strict `O(N)` `From ` envelope framing, enforcing message count and
/// per-message size limits through `budget`.
pub(super) fn parse_mbox_messages(
    bytes: &[u8],
    parent: &str,
    forced_encoding: Option<&'static Encoding>,
    budget: &mut ExpansionBudget,
) -> Result<Vec<ParsedMessage>, ConvertError> {
    let frames = split_mbox_frames(bytes, budget.limits().max_entries)?;
    if frames.is_empty() {
        return Err(unreadable_document_error(
            "mbox input contains no valid `From ` message envelopes".to_owned(),
        ));
    }

    let max_member = budget.limits().max_member_bytes;
    let mut messages = Vec::with_capacity(checked_capacity(
        frames.len(),
        budget.limits().max_prealloc_bytes / 64,
    ));

    for (idx, frame) in frames.into_iter().enumerate() {
        budget.reserve_entry()?;

        let position = idx + 1;
        if frame.body.len() > max_member {
            return Err(limit_exceeded_error(format!(
                "mbox message #{position} ({} bytes) exceeded per-member limit ({max_member} bytes)",
                frame.body.len()
            )));
        }

        let unescaped = unescape_mboxrd_from_lines(frame.body);
        let msg_origin = format!("{parent}#message/{position}");
        let parsed = parse_eml_message(
            &unescaped,
            parent,
            position,
            &msg_origin,
            Some(frame.envelope),
            forced_encoding,
            budget,
        )?;
        messages.push(parsed);
    }

    Ok(messages)
}

struct MboxFrame<'a> {
    envelope: String,
    body: &'a [u8],
}

/// Strictly `O(N)` single-pass scanner that splits `bytes` on `From ` envelope
/// lines while guaranteeing forward cursor progress on every iteration.
fn split_mbox_frames(bytes: &[u8], max_entries: usize) -> Result<Vec<MboxFrame<'_>>, ConvertError> {
    let mut cursor = 0usize;

    // Skip leading blank lines before the first `From ` envelope.
    while cursor < bytes.len() {
        let (line, next_cursor) = next_line(bytes, cursor);
        if !trim_cr(line).is_empty() {
            break;
        }
        cursor = next_cursor;
    }

    if cursor >= bytes.len() {
        return Err(unreadable_document_error("mbox input is empty".to_owned()));
    }

    let (first_line, mut next_cursor) = next_line(bytes, cursor);
    let first_trimmed = trim_cr(first_line);
    if !is_mbox_envelope_line(first_trimmed) {
        return Err(unreadable_document_error(
            "mbox input must begin with a valid `From <sender> <timestamp>` envelope line"
                .to_owned(),
        ));
    }

    let mut frames = Vec::new();
    let mut current_envelope = String::from_utf8_lossy(first_trimmed).into_owned();
    let mut current_body_start = next_cursor;
    let mut previous_line_was_blank = false;

    while next_cursor < bytes.len() {
        let line_start = next_cursor;
        let (line, after_line) = next_line(bytes, line_start);
        let trimmed = trim_cr(line);

        if (previous_line_was_blank || line_start == current_body_start)
            && is_mbox_envelope_line(trimmed)
        {
            if frames.len() >= max_entries {
                return Err(limit_exceeded_error(format!(
                    "mbox message count exceeded entry limit ({max_entries})"
                )));
            }
            let body = strip_trailing_line_break(&bytes[current_body_start..line_start]);
            frames.push(MboxFrame {
                envelope: current_envelope,
                body,
            });
            current_envelope = String::from_utf8_lossy(trimmed).into_owned();
            current_body_start = after_line;
            previous_line_was_blank = false;
        } else {
            previous_line_was_blank = trimmed.is_empty();
        }

        // Guaranteed forward progress: `next_line` always advances past `line_start`.
        next_cursor = after_line;
    }

    if frames.len() >= max_entries {
        return Err(limit_exceeded_error(format!(
            "mbox message count exceeded entry limit ({max_entries})"
        )));
    }
    let final_body = strip_trailing_line_break(&bytes[current_body_start..]);
    frames.push(MboxFrame {
        envelope: current_envelope,
        body: final_body,
    });

    Ok(frames)
}

/// Validates a strict Unix mbox `From ` envelope separator line: starts with
/// `"From "`, followed by a non-whitespace sender token and at least one
/// following space + timestamp/date token (RFC 4155).
fn is_mbox_envelope_line(line: &[u8]) -> bool {
    let Some(rest) = line.strip_prefix(b"From ") else {
        return false;
    };
    let rest = rest.trim_ascii_start();
    let Some(space_pos) = rest.iter().position(|&b| b == b' ' || b == b'\t') else {
        return false;
    };
    let sender = &rest[..space_pos];
    let after_sender = rest[space_pos..].trim_ascii();
    !sender.is_empty() && !after_sender.is_empty()
}

/// Advances one line starting at `cursor` (`cursor < bytes.len()`), returning
/// `(line_without_lf, next_cursor)` with strict `next_cursor > cursor`.
fn next_line(bytes: &[u8], cursor: usize) -> (&[u8], usize) {
    match bytes[cursor..].iter().position(|&b| b == b'\n') {
        Some(rel) => (&bytes[cursor..cursor + rel], cursor + rel + 1),
        None => (&bytes[cursor..], bytes.len()),
    }
}

fn trim_cr(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\r").unwrap_or(line)
}

fn strip_trailing_line_break(slice: &[u8]) -> &[u8] {
    if let Some(stripped) = slice.strip_suffix(b"\r\n") {
        stripped
    } else if let Some(stripped) = slice.strip_suffix(b"\n") {
        stripped
    } else {
        slice
    }
}

/// Unescapes `mboxrd` `>*From ` lines inside a message body in one `O(N)` pass.
fn unescape_mboxrd_from_lines(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len());
    let mut cursor = 0usize;
    while cursor < body.len() {
        let (line, next_cursor) = next_line(body, cursor);
        let gt_count = line.iter().take_while(|&&b| b == b'>').count();
        if gt_count > 0 && line[gt_count..].starts_with(b"From ") {
            out.extend_from_slice(&line[1..]);
        } else {
            out.extend_from_slice(line);
        }
        if next_cursor <= body.len() && next_cursor > cursor + line.len() {
            out.push(b'\n');
        }
        cursor = next_cursor;
    }
    out
}
