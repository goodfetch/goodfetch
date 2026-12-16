//! Scalar text extraction from a committed Record's masked JSON text for the
//! `record_search` FTS5 index (ADRs 0138 and 0140).
//!
//! Walks valid JSON iteratively in depth-first order and joins every string
//! (with JSON escapes decoded) and number value with a single ASCII space.
//! Object keys, `null`, `true`, and `false` are excluded. Returns `None` when
//! no scalar string or number is present (bound as SQL `NULL`), and `Some("")`
//! when a single empty string `""` is present.
//!
//! Numbers are emitted verbatim as their raw JSON slices rather than parsed
//! through `f64` or SQLite's `%!.17g` formatter, avoiding float formatting
//! artifacts and preserving the exact digits written in the Record for FTS5
//! full-text search.

/// Inline container-nesting depth stored inside [`SearchTextScratch`] before
/// spilling to the reusable overflow `Vec`.
const INLINE_STACK_CAPACITY: u32 = u64::BITS;

#[derive(Clone, Copy, Debug)]
enum JsonContainer {
    Object,
    Array,
}

#[derive(Debug, Default)]
struct ContainerStack {
    /// Bit `i` (for `0 <= i < inline_len`) is `1` for `Array` and `0` for `Object`.
    inline_bits: u64,
    inline_len: u32,
    overflow: Vec<JsonContainer>,
}

impl ContainerStack {
    #[inline]
    fn clear(&mut self) {
        self.inline_len = 0;
        self.overflow.clear();
    }

    #[inline]
    fn push(&mut self, container: JsonContainer) {
        if self.inline_len < INLINE_STACK_CAPACITY {
            let bit = 1_u64 << self.inline_len;
            match container {
                JsonContainer::Array => self.inline_bits |= bit,
                JsonContainer::Object => self.inline_bits &= !bit,
            }
            self.inline_len += 1;
        } else {
            self.overflow.push(container);
        }
    }

    #[inline]
    fn last(&self) -> Option<JsonContainer> {
        if let Some(&container) = self.overflow.last() {
            Some(container)
        } else if self.inline_len > 0 {
            let is_array = (self.inline_bits & (1_u64 << (self.inline_len - 1))) != 0;
            Some(if is_array {
                JsonContainer::Array
            } else {
                JsonContainer::Object
            })
        } else {
            None
        }
    }

    #[inline]
    fn pop(&mut self) {
        if self.overflow.pop().is_none() {
            self.inline_len = self.inline_len.saturating_sub(1);
        }
    }
}

/// Reusable scratch buffers for [`extract_search_text`], hoisted across Records
/// in a commit loop so extracting a Record performs zero heap allocations once
/// warmed (and zero stack allocations even on a single-Record commit up to 64
/// levels of nesting).
#[derive(Debug, Default)]
pub(super) struct SearchTextScratch {
    out: String,
    stack: ContainerStack,
}

impl SearchTextScratch {
    fn clear(&mut self) {
        self.out.clear();
        self.stack.clear();
    }
}

/// Extracts every scalar string and number value from valid JSON `json` in
/// depth-first order, separated by a single ASCII space, into `scratch`.
///
/// Object keys, `null`, `true`, and `false` are excluded; returns `None` when
/// no scalar string or number is present (matching SQL `NULL`), and `Some("")`
/// when a single empty string `""` is present. Numbers are copied verbatim as
/// their raw JSON slices rather than parsed and reformatted as floats.
pub(super) fn extract_search_text<'a>(
    json: &str,
    scratch: &'a mut SearchTextScratch,
) -> Option<&'a str> {
    scratch.clear();
    let bytes = json.as_bytes();
    let (mut pos, mut found) = (0, false);
    loop {
        skip_json_ws(bytes, &mut pos);
        match bytes.get(pos).copied() {
            Some(b'{') => {
                pos += 1;
                skip_json_ws(bytes, &mut pos);
                if bytes.get(pos) == Some(&b'}') {
                    pos += 1;
                } else {
                    scratch.stack.push(JsonContainer::Object);
                    skip_object_key_and_colon(bytes, &mut pos);
                    continue;
                }
            }
            Some(b'[') => {
                pos += 1;
                skip_json_ws(bytes, &mut pos);
                if bytes.get(pos) == Some(&b']') {
                    pos += 1;
                } else {
                    scratch.stack.push(JsonContainer::Array);
                    continue;
                }
            }
            Some(b'"') => {
                if found {
                    scratch.out.push(' ');
                } else {
                    if scratch.out.capacity() == 0 {
                        scratch.out.reserve(json.len());
                    }
                    found = true;
                }
                decode_json_string(json, &mut pos, &mut scratch.out);
            }
            Some(b'-' | b'0'..=b'9') => {
                if found {
                    scratch.out.push(' ');
                } else {
                    if scratch.out.capacity() == 0 {
                        scratch.out.reserve(json.len());
                    }
                    found = true;
                }
                copy_json_number(json, &mut pos, &mut scratch.out);
            }
            Some(b't' | b'n') => pos = pos.saturating_add(4),
            Some(b'f') => pos = pos.saturating_add(5),
            _ => break,
        }
        if !advance_json_containers(bytes, &mut pos, &mut scratch.stack) {
            break;
        }
    }
    found.then_some(scratch.out.as_str())
}

fn advance_json_containers(bytes: &[u8], pos: &mut usize, stack: &mut ContainerStack) -> bool {
    while let Some(container) = stack.last() {
        skip_json_ws(bytes, pos);
        match (container, bytes.get(*pos)) {
            (JsonContainer::Array, Some(&b',')) => {
                *pos += 1;
                return true;
            }
            (JsonContainer::Object, Some(&b',')) => {
                *pos += 1;
                skip_json_ws(bytes, pos);
                skip_object_key_and_colon(bytes, pos);
                return true;
            }
            (JsonContainer::Array, Some(&b']')) | (JsonContainer::Object, Some(&b'}')) => {
                *pos += 1;
                stack.pop();
            }
            _ => return false,
        }
    }
    false
}

fn skip_json_ws(bytes: &[u8], pos: &mut usize) {
    while matches!(bytes.get(*pos), Some(b' ' | b'\t' | b'\n' | b'\r')) {
        *pos += 1;
    }
}

fn skip_object_key_and_colon(bytes: &[u8], pos: &mut usize) {
    if bytes.get(*pos) == Some(&b'"') {
        *pos += 1;
        while let Some(&b) = bytes.get(*pos) {
            *pos += 1;
            if b == b'"' {
                break;
            }
            if b == b'\\' && *pos < bytes.len() {
                *pos += 1;
            }
        }
    }
    skip_json_ws(bytes, pos);
    if bytes.get(*pos) == Some(&b':') {
        *pos += 1;
    }
}

fn decode_json_string(json: &str, pos: &mut usize, out: &mut String) {
    let bytes = json.as_bytes();
    let (mut i, mut chunk_start) = (*pos + 1, *pos + 1);
    while let Some(&b) = bytes.get(i) {
        if b == b'"' {
            out.push_str(&json[chunk_start..i]);
            *pos = i + 1;
            return;
        }
        if b != b'\\' {
            i += 1;
            continue;
        }
        out.push_str(&json[chunk_start..i]);
        i += 1;
        let Some(&esc) = bytes.get(i) else { break };
        i += 1;
        match esc {
            b'"' | b'\\' | b'/' => out.push(char::from(esc)),
            b'b' => out.push('\u{0008}'),
            b'f' => out.push('\u{000c}'),
            b'n' => out.push('\n'),
            b'r' => out.push('\r'),
            b't' => out.push('\t'),
            b'u' => {
                if let Some(code) = parse_hex4(bytes, i) {
                    i += 4;
                    let ch = if (0xD800..=0xDBFF).contains(&code)
                        && bytes.get(i..i + 2) == Some(b"\\u")
                        && let Some(low) = parse_hex4(bytes, i + 2)
                        && (0xDC00..=0xDFFF).contains(&low)
                    {
                        i += 6;
                        0x10000 + ((u32::from(code - 0xD800) << 10) | u32::from(low - 0xDC00))
                    } else {
                        u32::from(code)
                    };
                    out.push(char::from_u32(ch).unwrap_or(char::REPLACEMENT_CHARACTER));
                }
            }
            _ => {
                while i < bytes.len() && !json.is_char_boundary(i) {
                    i += 1;
                }
            }
        }
        chunk_start = i;
    }
    *pos = i;
}

fn parse_hex4(bytes: &[u8], start: usize) -> Option<u16> {
    let mut value = 0_u16;
    for &b in bytes.get(start..start + 4)? {
        let digit = match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            b'A'..=b'F' => b - b'A' + 10,
            _ => return None,
        };
        value = (value << 4) | u16::from(digit);
    }
    Some(value)
}

fn copy_json_number(json: &str, pos: &mut usize, out: &mut String) {
    let bytes = json.as_bytes();
    let start = *pos;
    while matches!(
        bytes.get(*pos),
        Some(b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E')
    ) {
        *pos += 1;
    }
    out.push_str(&json[start..*pos]);
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::{SearchTextScratch, extract_search_text};

    #[rstest::rstest]
    #[case::nested_objects_and_arrays_keep_key_order(
        r#"{"z":"first","a":{"m":"second","b":["third",4]},"k":"fifth"}"#,
        Some("first second third 4 fifth")
    )]
    #[case::scalars_include_text_integer_and_real(
        r#"{"s":"Dune","i":42,"neg":-7,"z":0,"f":12.5,"zero_f":0.0}"#,
        Some("Dune 42 -7 0 12.5 0.0")
    )]
    #[case::booleans_and_null_are_excluded(
        r#"{"a":null,"b":true,"c":false,"d":[null,true,false],"e":"kept"}"#,
        Some("kept")
    )]
    #[case::only_excluded_types_and_empty_containers_yield_none(
        r#"{"a":null,"b":true,"c":false,"d":[],"e":{}}"#,
        None
    )]
    #[case::empty_object_yields_none("{}", None)]
    #[case::empty_array_yields_none("[]", None)]
    #[case::single_empty_string_yields_empty_some(r#"{"a":""}"#, Some(""))]
    #[case::empty_strings_preserve_group_concat_separators(
        r#"{"a":"","b":"x","c":"","d":"y"}"#,
        Some(" x  y")
    )]
    #[case::root_scalar_string(r#""standalone""#, Some("standalone"))]
    #[case::root_scalar_integer("42", Some("42"))]
    #[case::root_scalar_null_yields_none("null", None)]
    #[case::keys_are_not_indexed(
        r#"{"hidden_key":"visible_value","123":456,"k\"ey":"after"}"#,
        Some("visible_value 456 after")
    )]
    #[case::unicode_and_json_escapes(
        r#"{"u":"café שלום مرحبا","e":"🚀","s":"\uD83D\uDE00","nul":"x\u0000y","esc":"a\"b\\c\/d\ne\tf\rg\bh\fi\u001fj"}"#,
        Some("café שלום مرحبا 🚀 😀 x\0y a\"b\\c/d\ne\tf\rg\u{0008}h\u{000c}i\u{001f}j")
    )]
    fn extraction_matches_sqlite_json_tree_for_strings_order_and_exclusions(
        #[case] json: &str,
        #[case] expected: Option<&str>,
    ) {
        #[expect(
            clippy::disallowed_methods,
            reason = "test opens SQLite directly to seed or inspect fixture database"
        )]
        let connection = Connection::open_in_memory().unwrap();
        let sqlite_text: Option<String> = connection
            .prepare_cached(
                "SELECT group_concat(value, ' ') FROM json_tree(?1) WHERE type IN ('text', 'integer', 'real')",
            )
            .unwrap()
            .query_row([json], |row| row.get(0))
            .unwrap();
        let mut scratch = SearchTextScratch::default();

        let extracted = extract_search_text(json, &mut scratch);

        assert_eq!(extracted, expected);
        assert_eq!(extracted, sqlite_text.as_deref());
    }

    #[test]
    fn numbers_are_emitted_as_exact_raw_json_slices_without_float_reformatting() {
        let json = "[1.2345678901234,9999999999999.9,9.387272581225e-10,1.4142135623730951,9662261702513562821,5e-324,1e-320,-0,-0.0,1.50,1e+5,9223372036854775808,-9223372036854775809]";
        let mut scratch = SearchTextScratch::default();

        let extracted = extract_search_text(json, &mut scratch);

        assert_eq!(
            extracted,
            Some(
                "1.2345678901234 9999999999999.9 9.387272581225e-10 1.4142135623730951 9662261702513562821 5e-324 1e-320 -0 -0.0 1.50 1e+5 9223372036854775808 -9223372036854775809"
            )
        );
    }

    #[rstest::rstest]
    #[case::inline_boundary(32)]
    #[case::just_past_inline_boundary(33)]
    #[case::deep_nesting(5_000)]
    fn extraction_handles_nested_json_across_inline_and_overflow_stack_without_overflow(
        #[case] pair_depth: usize,
    ) {
        let mut json = String::with_capacity(pair_depth * 7 + 48);
        json.push_str(r#"{"before":"start","nest":"#);
        for _ in 0..pair_depth {
            json.push_str(r#"{"a":["#);
        }
        json.push_str(r#""deep-leaf""#);
        for _ in 0..pair_depth {
            json.push_str("]}");
        }
        json.push_str(r#","after":"end"}"#);
        let mut scratch = SearchTextScratch::default();

        let extracted = extract_search_text(&json, &mut scratch);

        assert_eq!(extracted, Some("start deep-leaf end"));
    }

    #[test]
    fn scratch_reuses_output_allocation_and_resets_cleanly_across_records() {
        let mut scratch = SearchTextScratch::default();

        let first = extract_search_text(r#"{"a":"long-first-value-here"}"#, &mut scratch).unwrap();
        let first_ptr = first.as_ptr();
        assert_eq!(first, "long-first-value-here");

        let second = extract_search_text(r#"{"a":["tiny"]}"#, &mut scratch).unwrap();
        let second_ptr = second.as_ptr();
        assert_eq!(second, "tiny");
        assert_eq!(second_ptr, first_ptr);

        let empty = extract_search_text(r#"{"flag":true,"absent":null}"#, &mut scratch);
        assert_eq!(empty, None);

        let third = extract_search_text(r#"{"after":"fresh"}"#, &mut scratch).unwrap();
        assert_eq!(third, "fresh");
        assert_eq!(third.as_ptr(), first_ptr);
    }
}
