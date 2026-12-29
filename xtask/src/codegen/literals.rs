//! Pure-ASCII string literal escaping shared across generated SDK emitters.

use std::fmt::Write as _;

/// Formats `value` as a double-quoted pure-ASCII string literal, passing any
/// non-BMP Unicode scalar (`code > 0xFFFF`) to `non_bmp` so Python and
/// TypeScript emitters share one escaper.
pub(super) fn ascii_quoted_string(value: &str, non_bmp: fn(&mut String, u32)) -> String {
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('"');
    for ch in value.chars() {
        match ch {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            c if c.is_ascii() && !c.is_ascii_control() => escaped.push(c),
            c => {
                let code = u32::from(c);
                if code <= 0xFFFF {
                    let _ = write!(escaped, "\\u{code:04x}");
                } else {
                    non_bmp(&mut escaped, code);
                }
            }
        }
    }
    escaped.push('"');
    escaped
}
