//! Streaming PDF content-stream operand tokenizer and zero-decompression
//! inline-image skipper (spec #4755 / #4853).

use super::ParseBudget;
use super::preflight::{is_pdf_delim, is_pdf_ws, scan_regular_token_end, skip_ws_and_comments};
use super::stream::limit_exceeded_error;
use crate::convert_error::ConvertError;

/// Maximum operands accumulated for a single content-stream operator (including
/// elements inside operand arrays).
const MAX_PDF_OPERANDS_PER_OP: usize = 16_384;

/// Maximum nesting depth for arrays or dictionaries inside a content stream.
const MAX_CONTENT_NESTING_DEPTH: usize = 8;

/// Compact content-stream operand parsed incrementally without buffering a full
/// `lopdf::content::Content` AST.
pub(super) enum ContentOperand {
    Number(f64),
    Name(Vec<u8>),
    String(Vec<u8>),
    Array(Vec<ContentOperand>),
    Other,
}

impl ContentOperand {
    pub(super) fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Number(v) if v.is_finite() => Some(*v),
            _ => None,
        }
    }

    pub(super) fn as_name(&self) -> Option<&[u8]> {
        match self {
            Self::Name(name) => Some(name.as_slice()),
            _ => None,
        }
    }
}

pub(super) fn push_operand(
    operands: &mut Vec<ContentOperand>,
    op_operand_count: &mut usize,
    operand: ContentOperand,
) -> Result<(), ConvertError> {
    if *op_operand_count >= MAX_PDF_OPERANDS_PER_OP {
        return Err(limit_exceeded_error(format!(
            "PDF content-stream operator exceeded {MAX_PDF_OPERANDS_PER_OP} operands"
        )));
    }
    *op_operand_count += 1;
    operands.push(operand);
    Ok(())
}

pub(super) fn parse_array(
    bytes: &[u8],
    start: usize,
    depth: usize,
    budget: &mut ParseBudget,
    op_operand_count: &mut usize,
) -> Result<(Vec<ContentOperand>, usize), ConvertError> {
    if depth > MAX_CONTENT_NESTING_DEPTH {
        return Err(limit_exceeded_error(format!(
            "PDF content-stream array nesting exceeded {MAX_CONTENT_NESTING_DEPTH}"
        )));
    }
    let mut items = Vec::new();
    let mut pos = start + 1;
    let len = bytes.len();

    while pos < len {
        pos = skip_ws_and_comments(bytes, pos);
        if pos >= len {
            break;
        }
        match bytes[pos] {
            b']' => {
                budget.charge_tokens(1)?;
                return Ok((items, pos + 1));
            }
            b'(' => {
                budget.charge_tokens(1)?;
                let (raw, next) = parse_literal_string(bytes, pos);
                pos = next;
                push_operand(&mut items, op_operand_count, ContentOperand::String(raw))?;
            }
            b'<' if pos + 1 < len && bytes[pos + 1] == b'<' => {
                pos = skip_inline_dict(bytes, pos, budget)?;
                push_operand(&mut items, op_operand_count, ContentOperand::Other)?;
            }
            b'<' => {
                budget.charge_tokens(1)?;
                let (raw, next) = parse_hex_string(bytes, pos);
                pos = next;
                push_operand(&mut items, op_operand_count, ContentOperand::String(raw))?;
            }
            b'[' => {
                budget.charge_tokens(1)?;
                let (nested, next) = parse_array(bytes, pos, depth + 1, budget, op_operand_count)?;
                pos = next;
                push_operand(&mut items, op_operand_count, ContentOperand::Array(nested))?;
            }
            b'/' => {
                budget.charge_tokens(1)?;
                let (name, next) = parse_name(bytes, pos);
                pos = next;
                push_operand(&mut items, op_operand_count, ContentOperand::Name(name))?;
            }
            b'>' | b')' | b'{' | b'}' => {
                budget.charge_tokens(1)?;
                pos += 1;
            }
            _ => {
                budget.charge_tokens(1)?;
                let tok_start = pos;
                pos = scan_regular_token_end(bytes, pos);
                let token = &bytes[tok_start..pos];
                let opnd = match parse_pdf_number(token) {
                    Some(n) if n.is_finite() => ContentOperand::Number(n),
                    _ => ContentOperand::Other,
                };
                push_operand(&mut items, op_operand_count, opnd)?;
            }
        }
    }
    Ok((items, pos))
}

pub(super) fn skip_inline_dict(
    bytes: &[u8],
    start: usize,
    budget: &mut ParseBudget,
) -> Result<usize, ConvertError> {
    let mut pos = start + 2;
    let mut depth = 1usize;
    let len = bytes.len();
    budget.charge_tokens(1)?;

    while pos < len && depth > 0 {
        pos = skip_ws_and_comments(bytes, pos);
        if pos >= len {
            break;
        }
        budget.charge_tokens(1)?;
        match bytes[pos] {
            b'<' if pos + 1 < len && bytes[pos + 1] == b'<' => {
                depth += 1;
                if depth > MAX_CONTENT_NESTING_DEPTH {
                    return Err(limit_exceeded_error(format!(
                        "PDF content-stream dictionary nesting exceeded {MAX_CONTENT_NESTING_DEPTH}"
                    )));
                }
                pos += 2;
            }
            b'>' if pos + 1 < len && bytes[pos + 1] == b'>' => {
                depth -= 1;
                pos += 2;
            }
            b'(' => {
                let (_, next) = parse_literal_string(bytes, pos);
                pos = next;
            }
            b'<' => {
                pos += 1;
                while pos < len && bytes[pos] != b'>' {
                    pos += 1;
                }
                if pos < len {
                    pos += 1;
                }
            }
            b'/' => {
                pos = scan_regular_token_end(bytes, pos + 1);
            }
            b'[' | b']' | b'>' | b')' | b'{' | b'}' => {
                pos += 1;
            }
            _ => {
                pos = scan_regular_token_end(bytes, pos);
            }
        }
    }
    Ok(pos)
}

/// Skips an inline image `BI <dict> ID <raw payload> EI` WITHOUT decompressing
/// the image payload (eliminating `lopdf`'s 256 MiB/image `flate_length` /
/// `lzw_length` bomb).
pub(super) fn skip_inline_image_without_decompression(
    bytes: &[u8],
    mut pos: usize,
    budget: &mut ParseBudget,
) -> Result<usize, ConvertError> {
    let len = bytes.len();
    // 1. Scan inline image dictionary entries until keyword `ID`.
    while pos < len {
        pos = skip_ws_and_comments(bytes, pos);
        if pos >= len {
            return Ok(len);
        }
        budget.charge_tokens(1)?;
        match bytes[pos] {
            b'(' => {
                let (_, next) = parse_literal_string(bytes, pos);
                pos = next;
            }
            b'<' if pos + 1 < len && bytes[pos + 1] == b'<' => {
                pos = skip_inline_dict(bytes, pos, budget)?;
            }
            b'<' => {
                pos += 1;
                while pos < len && bytes[pos] != b'>' {
                    pos += 1;
                }
                if pos < len {
                    pos += 1;
                }
            }
            b'/' => {
                pos = scan_regular_token_end(bytes, pos + 1);
            }
            b'[' | b']' | b'>' | b')' | b'{' | b'}' => {
                pos += 1;
            }
            _ => {
                let start = pos;
                pos = scan_regular_token_end(bytes, pos);
                if &bytes[start..pos] == b"ID" {
                    break;
                }
            }
        }
    }

    // 2. Skip single whitespace byte following `ID` (PDF 1.7 §8.9.7).
    if pos < len && is_pdf_ws(bytes[pos]) {
        if bytes[pos] == b'\r' && pos + 1 < len && bytes[pos + 1] == b'\n' {
            pos += 2;
        } else {
            pos += 1;
        }
    }

    // 3. Scan forward for whitespace-framed `EI` without decompressing.
    let mut i = pos;
    while i + 2 <= len {
        if bytes[i] == b'E' && bytes[i + 1] == b'I' {
            let before_ok = i == pos || is_pdf_ws(bytes[i - 1]);
            let after = i + 2;
            let after_ok = after == len || is_pdf_ws(bytes[after]) || is_pdf_delim(bytes[after]);
            if before_ok && after_ok {
                return Ok(after);
            }
        }
        i += 1;
    }
    Ok(len)
}

pub(super) fn parse_literal_string(bytes: &[u8], start: usize) -> (Vec<u8>, usize) {
    let mut out = Vec::new();
    let mut pos = start + 1;
    let len = bytes.len();
    let mut depth = 1usize;

    while pos < len && depth > 0 {
        let b = bytes[pos];
        match b {
            b'\\' => {
                pos += 1;
                if pos >= len {
                    break;
                }
                match bytes[pos] {
                    b'n' => {
                        out.push(b'\n');
                        pos += 1;
                    }
                    b'r' => {
                        out.push(b'\r');
                        pos += 1;
                    }
                    b't' => {
                        out.push(b'\t');
                        pos += 1;
                    }
                    b'b' => {
                        out.push(0x08);
                        pos += 1;
                    }
                    b'f' => {
                        out.push(0x0C);
                        pos += 1;
                    }
                    b'(' | b')' | b'\\' => {
                        out.push(bytes[pos]);
                        pos += 1;
                    }
                    b'\r' => {
                        pos += 1;
                        if pos < len && bytes[pos] == b'\n' {
                            pos += 1;
                        }
                    }
                    b'\n' => {
                        pos += 1;
                    }
                    b'0'..=b'7' => {
                        let mut val = u16::from(bytes[pos] - b'0');
                        pos += 1;
                        for _ in 0..2 {
                            if pos < len && matches!(bytes[pos], b'0'..=b'7') {
                                val = val * 8 + u16::from(bytes[pos] - b'0');
                                pos += 1;
                            } else {
                                break;
                            }
                        }
                        out.push((val & 0xFF) as u8);
                    }
                    other => {
                        out.push(other);
                        pos += 1;
                    }
                }
            }
            b'(' => {
                depth += 1;
                out.push(b'(');
                pos += 1;
            }
            b')' => {
                depth -= 1;
                if depth > 0 {
                    out.push(b')');
                }
                pos += 1;
            }
            b'\r' => {
                // Per PDF 1.7 §7.3.4.2, unescaped CR and CRLF inside literal
                // strings normalize to LF.
                out.push(b'\n');
                pos += 1;
                if pos < len && bytes[pos] == b'\n' {
                    pos += 1;
                }
            }
            _ => {
                out.push(b);
                pos += 1;
            }
        }
    }
    (out, pos)
}

pub(super) fn parse_hex_string(bytes: &[u8], start: usize) -> (Vec<u8>, usize) {
    let mut out = Vec::new();
    let mut pos = start + 1;
    let len = bytes.len();
    let mut high: Option<u8> = None;

    while pos < len {
        let b = bytes[pos];
        pos += 1;
        if b == b'>' {
            break;
        }
        if is_pdf_ws(b) {
            continue;
        }
        if let Some(nib) = hex_nibble(b) {
            if let Some(hi) = high.take() {
                out.push((hi << 4) | nib);
            } else {
                high = Some(nib);
            }
        }
    }
    if let Some(hi) = high {
        out.push(hi << 4);
    }
    (out, pos)
}

pub(super) fn parse_name(bytes: &[u8], start: usize) -> (Vec<u8>, usize) {
    let end = scan_regular_token_end(bytes, start + 1);
    let raw = &bytes[start + 1..end];
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        if raw[i] == b'#'
            && i + 2 < raw.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(raw[i + 1]), hex_nibble(raw[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(raw[i]);
        i += 1;
    }
    (out, end)
}

pub(super) fn parse_pdf_number(token: &[u8]) -> Option<f64> {
    if token.is_empty() {
        return None;
    }
    let mut idx = 0usize;
    if matches!(token[0], b'+' | b'-') {
        idx = 1;
        if idx >= token.len() {
            return None;
        }
    }
    let mut saw_digit = false;
    let mut saw_dot = false;
    for &b in &token[idx..] {
        if b.is_ascii_digit() {
            saw_digit = true;
        } else if b == b'.' && !saw_dot {
            saw_dot = true;
        } else {
            return None;
        }
    }
    if !saw_digit {
        return None;
    }
    let s = std::str::from_utf8(token).ok()?;
    s.parse::<f64>().ok()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
