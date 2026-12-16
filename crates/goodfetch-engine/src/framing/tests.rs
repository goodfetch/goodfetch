use goodfetch_protocol::jsonrpc::{ProtocolFailure, RequestId};
use rstest::rstest;
use serde::Deserialize;
use serde_json::value::RawValue;

use super::{DecodeError, Frame, Framer, Incoming, MAX_DEPTH};

fn decode(line: &[u8]) -> Result<Incoming, DecodeError> {
    super::decode(line.to_vec())
}

fn frames(chunks: &[&[u8]], limit: usize) -> Vec<Frame> {
    let mut framer = Framer::new(limit);
    let mut cut = Vec::new();
    for chunk in chunks {
        framer.feed(chunk, &mut cut);
    }
    cut.extend(framer.finish());
    cut
}

#[test]
fn lines_split_across_chunks_come_out_whole_in_order() {
    let cut = frames(&[b"{\"a\":1}\n{\"b\"", b":2}\n\n  \n{\"c\":3}"], 64);

    assert_eq!(
        cut,
        [
            Frame::Line(b"{\"a\":1}".to_vec()),
            Frame::Line(b"{\"b\":2}".to_vec()),
            Frame::Line(b"{\"c\":3}".to_vec()),
        ]
    );
}

#[test]
fn a_line_past_the_limit_is_one_too_large_frame_and_the_next_line_reads() {
    let cut = frames(&[b"0123456789", b"0123456789\n{}\n"], 16);

    assert_eq!(cut, [Frame::TooLarge, Frame::Line(b"{}".to_vec())]);
}

#[test]
fn a_first_line_past_the_opening_limit_is_too_large() {
    let mut framer = Framer::opening(8, 64);
    let mut cut = Vec::new();

    framer.feed(b"0123456789\n", &mut cut);

    assert_eq!(cut, [Frame::TooLarge]);
}

#[test]
fn lines_after_the_first_read_up_to_the_whole_limit() {
    let mut framer = Framer::opening(8, 64);
    let mut cut = Vec::new();

    framer.feed(b"\n  \n{\"a\":1}\n0123456789abcdef\n", &mut cut);

    assert_eq!(
        cut,
        [
            Frame::Line(b"{\"a\":1}".to_vec()),
            Frame::Line(b"0123456789abcdef".to_vec()),
        ]
    );
}

#[test]
fn the_framer_says_it_is_skipping_a_line_past_its_limit_before_the_line_ends() {
    let mut framer = Framer::opening(8, 64);
    let mut cut = Vec::new();

    framer.feed(b"0123", &mut cut);
    let before = framer.skipping();
    framer.feed(b"456789", &mut cut);

    assert!(!before);
    assert!(framer.skipping());
    assert_eq!(cut, Vec::<Frame>::new());
}

#[test]
fn a_line_at_the_limit_reads() {
    let cut = frames(&[b"0123456789abcdef\n"], 16);

    assert_eq!(cut, [Frame::Line(b"0123456789abcdef".to_vec())]);
}

#[rstest]
#[case::request(
    br#"{"jsonrpc":"2.0","id":1,"method":"engine.info","params":{}}"#,
    "request"
)]
#[case::notification(
    br#"{"jsonrpc":"2.0","method":"$/cancel","params":{"id":1}}"#,
    "notification"
)]
#[case::reply(br#"{"jsonrpc":"2.0","id":7,"result":{"records":[]}}"#, "reply")]
#[case::failure(
    br#"{"jsonrpc":"2.0","id":7,"error":{"code":-32001,"message":"no","data":{"code":"handler_failed","retryable":true}}}"#,
    "reply"
)]
fn a_message_decodes_as_its_kind(#[case] line: &[u8], #[case] kind: &str) {
    let decoded = decode(line).unwrap();

    let decoded_kind = match decoded {
        Incoming::Request { .. } => "request",
        Incoming::Notification(_) => "notification",
        Incoming::Reply { .. } => "reply",
    };
    assert_eq!(decoded_kind, kind);
}

#[rstest]
#[case::not_json(b"{not json", ProtocolFailure::ParseError, None)]
#[case::batch(
    br#"[{"jsonrpc":"2.0","id":1,"method":"hello"}]"#,
    ProtocolFailure::InvalidRequest,
    None
)]
#[case::not_an_object(b"12", ProtocolFailure::InvalidRequest, None)]
#[case::no_method_and_no_answer(
    br#"{"jsonrpc":"2.0","id":4}"#,
    ProtocolFailure::InvalidRequest,
    Some(RequestId::Number(4))
)]
#[case::wrong_version(br#"{"jsonrpc":"1.0","id":"x","method":"hello"}"#, ProtocolFailure::InvalidRequest, Some(RequestId::Text("x".into())))]
#[case::no_version(
    br#"{"id":2,"method":"hello"}"#,
    ProtocolFailure::InvalidRequest,
    Some(RequestId::Number(2))
)]
#[case::unknown_member(
    br#"{"jsonrpc":"2.0","id":2,"method":"hello","extra":1}"#,
    ProtocolFailure::InvalidRequest,
    Some(RequestId::Number(2))
)]
#[case::notification_with_a_result(
    br#"{"jsonrpc":"2.0","method":"$/credit","result":1}"#,
    ProtocolFailure::InvalidRequest,
    None
)]
#[case::method_no_string(
    br#"{"jsonrpc":"2.0","id":2,"method":7}"#,
    ProtocolFailure::InvalidRequest,
    Some(RequestId::Number(2))
)]
#[case::id_no_number_or_string(
    br#"{"jsonrpc":"2.0","id":null,"method":"hello"}"#,
    ProtocolFailure::InvalidRequest,
    None
)]
fn a_line_that_is_no_message_answers_its_protocol_failure(
    #[case] line: &[u8],
    #[case] failure: ProtocolFailure,
    #[case] id: Option<RequestId>,
) {
    let error = decode(line).unwrap_err();

    assert_eq!((error.failure, error.id), (failure, id));
}

/// An id reads as a whole number or as a string, a string of digits as a
/// string; any other id reads as none.
#[rstest]
#[case::a_number("7", Some(RequestId::Number(7)))]
#[case::a_negative_number("-3", Some(RequestId::Number(-3)))]
#[case::a_string("\"x\"", Some(RequestId::Text("x".into())))]
#[case::a_string_of_digits("\"7\"", Some(RequestId::Text("7".into())))]
#[case::a_string_with_an_escape("\"a\x5cu0062\"", Some(RequestId::Text("ab".into())))]
#[case::a_decimal("1.5", None)]
#[case::a_number_past_i64("9223372036854775808", None)]
#[case::a_boolean("true", None)]
fn an_id_reads_as_a_number_or_a_string(#[case] id: &str, #[case] read: Option<RequestId>) {
    let line = format!(r#"{{"jsonrpc":"1.0","id":{id},"method":"hello"}}"#);

    assert_eq!(decode(line.as_bytes()).unwrap_err().id, read);
}

/// A Client's failure that names no Error code reads as the handler's own
/// failure, `handler_failed`, which a retry may not help.
#[test]
fn a_failure_reply_without_an_error_code_reads_as_the_handlers_own() {
    let decoded = decode(br#"{"jsonrpc":"2.0","id":3,"error":{"code":-1,"message":"boom"}}"#);

    let Ok(Incoming::Reply {
        id,
        answer: Err(error),
    }) = decoded
    else {
        panic!("not a failure reply: {decoded:?}");
    };
    assert_eq!(
        (id, error.data.code.as_str(), error.data.retryable),
        (RequestId::Number(3), "handler_failed", false)
    );
}

/// A request's method and params are read from where they are in its line,
/// an escaped method included, and `null` params are none.
#[rstest]
#[case::params(
    br#"{"jsonrpc":"2.0","id":1,"method":"page.goto","params": {"url":"a"} }"#,
    "page.goto",
    Some(r#"{"url":"a"}"#)
)]
#[case::escaped_method(
    br#"{"params":[1],"method":"page.\u0067oto","id":1,"jsonrpc":"2.0"}"#,
    "page.goto",
    Some("[1]")
)]
#[case::null_params(
    br#"{"jsonrpc":"2.0","id":1,"method":"engine.info","params":null}"#,
    "engine.info",
    None
)]
#[case::last_member_wins(br#"{"jsonrpc":"2.0","id":1,"method":"a","method":"b"}"#, "b", None)]
fn a_request_reads_its_method_and_params_from_its_line(
    #[case] line: &[u8],
    #[case] method: &str,
    #[case] params: Option<&str>,
) {
    let Ok(Incoming::Request { id, call }) = decode(line) else {
        panic!("no request");
    };

    assert_eq!(
        (id, call.method(), call.params()),
        (RequestId::Number(1), method, params)
    );
}

/// A reply's result is read where it is, into the type its reader asks for.
#[test]
fn a_reply_reads_its_result_from_its_line() {
    let Ok(Incoming::Reply {
        answer: Ok(result), ..
    }) = decode(br#"{"jsonrpc":"2.0","id":7,"result":{"records":[1, 2]}}"#)
    else {
        panic!("no result");
    };

    assert_eq!(result.json(), r#"{"records":[1, 2]}"#);
    assert_eq!(
        result.read::<serde_json::Value>().unwrap(),
        serde_json::json!({ "records": [1, 2] })
    );
}

/// A reply's result read into a type that keeps a raw JSON value, as a
/// handler's answer keeps each Record's data: the value is its text,
/// its fields in the order written, which a parsed `Value` would sort.
#[test]
fn a_raw_value_in_a_reply_keeps_its_fields_in_the_order_written() {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Answer {
        records: Vec<Kept>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Kept {
        dataset: String,
        data: Box<RawValue>,
    }

    let Ok(Incoming::Reply {
        answer: Ok(result), ..
    }) = decode(
        br#"{"jsonrpc":"2.0","id":7,"result":{"records":[{"dataset":"books","data":{"title":"Dune","price":9}}]}}"#,
    )
    else {
        panic!("no result");
    };

    let answer = result.read::<Answer>().unwrap();
    let kept = &answer.records[0];

    assert_eq!(
        (kept.dataset.as_str(), kept.data.get()),
        ("books", r#"{"title":"Dune","price":9}"#)
    );
}

#[test]
fn nesting_past_the_limit_is_too_deep() {
    let line = format!("{}{}", "[".repeat(MAX_DEPTH + 1), "]".repeat(MAX_DEPTH + 1));

    assert_eq!(
        decode(line.as_bytes()).unwrap_err().failure,
        ProtocolFailure::MessageTooDeep
    );
}

#[test]
fn brackets_inside_strings_are_no_nesting() {
    let line = format!(
        r#"{{"jsonrpc":"2.0","method":"m","params":{{"text":"{}\"{}"}}}}"#,
        "[".repeat(MAX_DEPTH * 2),
        "{".repeat(MAX_DEPTH * 2)
    );

    assert!(decode(line.as_bytes()).is_ok());
}

#[test]
fn nesting_at_the_exact_limit_decodes() {
    // Envelope object is depth 1, params array adds MAX_DEPTH - 1 levels -> total MAX_DEPTH.
    let nested = format!(
        "{}1{}",
        "[".repeat(MAX_DEPTH - 1),
        "]".repeat(MAX_DEPTH - 1)
    );
    let line = format!(r#"{{"jsonrpc":"2.0","id":1,"method":"m","params":{nested}}}"#);

    assert!(decode(line.as_bytes()).is_ok());
}

#[test]
fn invalid_utf8_is_parse_error_and_deep_invalid_utf8_is_too_deep() {
    let invalid_utf8 = b"{\"jsonrpc\":\"2.0\",\"method\":\"\xff\"}";
    assert_eq!(
        decode(invalid_utf8).unwrap_err().failure,
        ProtocolFailure::ParseError
    );

    let mut deep_invalid_utf8 = vec![b'['; MAX_DEPTH + 1];
    deep_invalid_utf8.push(0xff);
    assert_eq!(
        decode(&deep_invalid_utf8).unwrap_err().failure,
        ProtocolFailure::MessageTooDeep
    );
}

#[rstest]
#[case::unescaped_control_char(b"{\"jsonrpc\":\"2.0\",\"method\":\"a\x01b\"}")]
#[case::invalid_escape(br#"{"jsonrpc":"2.0","method":"a\qb"}"#)]
#[case::truncated_unicode_escape(br#"{"jsonrpc":"2.0","method":"a\u123"}"#)]
#[case::trailing_tokens(br#"{"jsonrpc":"2.0","method":"m"} extra"#)]
#[case::leading_zero_number(br#"{"jsonrpc":"2.0","id":01,"method":"m"}"#)]
#[case::trailing_comma_in_params(br#"{"jsonrpc":"2.0","id":1,"method":"m","params":[1,]}"#)]
fn malformed_json_in_envelope_or_params_is_parse_error(#[case] line: &[u8]) {
    assert_eq!(
        decode(line).unwrap_err().failure,
        ProtocolFailure::ParseError
    );
}

#[rstest]
#[case::lone_high_surrogate(br#"{"jsonrpc":"2.0","method":"a\uD800b"}"#)]
#[case::lone_low_surrogate(br#"{"jsonrpc":"2.0","method":"a\uDC00b"}"#)]
fn lone_surrogate_in_method_is_invalid_request(#[case] line: &[u8]) {
    assert_eq!(
        decode(line).unwrap_err().failure,
        ProtocolFailure::InvalidRequest
    );
}

#[test]
fn valid_surrogate_pair_in_method_decodes() {
    let Ok(Incoming::Notification(call)) =
        decode(br#"{"jsonrpc":"2.0","method":"hi\uD83D\uDE00"}"#)
    else {
        panic!("expected notification");
    };
    assert_eq!(call.method(), "hi\u{1F600}");
}

#[rstest]
#[case::lone_high_surrogate(br#""\uD800""#)]
#[case::lone_low_surrogate(br#""\uDC00""#)]
fn lone_surrogate_in_top_level_scalar_string_is_parse_error(#[case] line: &[u8]) {
    assert_eq!(
        decode(line).unwrap_err().failure,
        ProtocolFailure::ParseError
    );
}

#[test]
fn lone_surrogate_inside_raw_params_keeps_raw_value_parity() {
    let Ok(Incoming::Notification(call)) =
        decode(br#"{"jsonrpc":"2.0","method":"test","params":{"s":"\uD800"}}"#)
    else {
        panic!("expected notification with raw params preserved");
    };
    assert_eq!(call.method(), "test");
}

#[test]
fn string_scan_rejects_every_control_byte_at_every_eight_byte_lane_offset() {
    let utf8_prefix = "éééé"; // 8 bytes of multi-byte UTF-8 (high bit set)
    for offset in 0..8_usize {
        let pad = "a".repeat(offset);
        for byte in 0_u8..0x20 {
            let mut short_line = Vec::new();
            short_line.extend_from_slice(br#"{"jsonrpc":"2.0","method":"m","params":{"s":""#);
            short_line.extend_from_slice(pad.as_bytes());
            short_line.push(byte);
            short_line.extend_from_slice(br#"tail"}}"#);
            assert_eq!(
                decode(&short_line).unwrap_err().failure,
                ProtocolFailure::ParseError,
                "short control byte 0x{byte:02x} at offset {offset}"
            );

            let mut utf8_line = Vec::new();
            utf8_line.extend_from_slice(br#"{"jsonrpc":"2.0","method":"m","params":{"s":""#);
            utf8_line.extend_from_slice(utf8_prefix.as_bytes());
            utf8_line.extend_from_slice(pad.as_bytes());
            utf8_line.push(byte);
            utf8_line.extend_from_slice(br#""}}"#);
            assert_eq!(
                decode(&utf8_line).unwrap_err().failure,
                ProtocolFailure::ParseError,
                "utf8-prefixed control byte 0x{byte:02x} at offset {offset}"
            );
        }
    }
}

#[test]
fn string_scan_accepts_long_utf8_and_escaped_strings_across_lane_offsets_and_chunks() {
    let escaped_body = "é—🚀\x7f\\\"\\\\\\/\\b\\f\\n\\r\\t\\u0041\\uD83D\\uDE00end";
    for offset in 0..16_usize {
        let pad = "x".repeat(offset);
        let params = format!(r#"{{"s":"{pad}{escaped_body}{pad}"}}"#);
        let line = format!(
            r#"{{"jsonrpc":"2.0","id":{},"method":"engine.info","params":{params}}}"#,
            offset + 1
        );
        let raw = format!("{line}\n");
        let split = (offset + 5).min(raw.len());
        let cut = frames(&[&raw.as_bytes()[..split], &raw.as_bytes()[split..]], 4096);
        assert_eq!(cut.len(), 1);
        let Frame::Line(framed) = &cut[0] else {
            panic!("expected Frame::Line");
        };
        let Ok(Incoming::Request { id, call }) = super::decode(framed.clone()) else {
            panic!("expected decoded request at offset {offset}");
        };
        assert_eq!(id, RequestId::Number(i64::try_from(offset + 1).unwrap()));
        assert_eq!(call.method(), "engine.info");
        assert_eq!(call.params(), Some(params.as_str()));
    }
}

#[rstest]
#[case::zero("0", Some(RequestId::Number(0)))]
#[case::negative_zero("-0", None)]
#[case::one("1", Some(RequestId::Number(1)))]
#[case::max_eighteen_digits("999999999999999999", Some(RequestId::Number(999_999_999_999_999_999)))]
#[case::i64_max("9223372036854775807", Some(RequestId::Number(i64::MAX)))]
#[case::i64_min("-9223372036854775808", Some(RequestId::Number(i64::MIN)))]
#[case::below_i64_min("-9223372036854775809", None)]
#[case::zero_float("0.0", None)]
#[case::one_float("1.0", None)]
#[case::scientific_integer("1e2", None)]
#[case::empty_string(r#""""#, Some(RequestId::Text(String::new())))]
#[case::object("{}", None)]
#[case::array("[]", None)]
#[case::null("null", None)]
#[case::false_bool("false", None)]
fn request_id_handles_integer_boundaries_and_non_integer_values(
    #[case] id: &str,
    #[case] expected: Option<RequestId>,
) {
    let line = format!(r#"{{"jsonrpc":"1.0","id":{id},"method":"hello"}}"#);

    assert_eq!(decode(line.as_bytes()).unwrap_err().id, expected);
}

#[test]
fn empty_and_nested_containers_enforce_exact_max_depth() {
    let exact_empty_object = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"m","params":{}{{}}{}}}"#,
        "[".repeat(MAX_DEPTH - 2),
        "]".repeat(MAX_DEPTH - 2),
    );
    assert!(decode(exact_empty_object.as_bytes()).is_ok());

    let too_deep_empty_object = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"m","params":{}{{}}{}}}"#,
        "[".repeat(MAX_DEPTH - 1),
        "]".repeat(MAX_DEPTH - 1),
    );
    assert_eq!(
        decode(too_deep_empty_object.as_bytes())
            .unwrap_err()
            .failure,
        ProtocolFailure::MessageTooDeep
    );

    let exact_empty_array = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"m","params":{}[]{} }}"#,
        r#"{"a":"#.repeat(MAX_DEPTH - 2),
        "}".repeat(MAX_DEPTH - 2),
    );
    assert!(decode(exact_empty_array.as_bytes()).is_ok());

    let too_deep_empty_array = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"m","params":{}[]{} }}"#,
        r#"{"a":"#.repeat(MAX_DEPTH - 1),
        "}".repeat(MAX_DEPTH - 1),
    );
    assert_eq!(
        decode(too_deep_empty_array.as_bytes()).unwrap_err().failure,
        ProtocolFailure::MessageTooDeep
    );
}

#[test]
fn escaped_jsonrpc_version_and_whitespace_scalars_decode() {
    let line = b" \t\r{\"jsonrpc\" : \"2\\u002e0\" , \"id\" : 42 , \"method\" : \"m\" , \"params\" : { \"a\" : true , \"b\" : false , \"c\" : null , \"d\" : -0.5e+2 , \"e\" : {} , \"f\" : [] } }\t ";
    let Ok(Incoming::Request { id, call }) = decode(line) else {
        panic!("expected decoded request");
    };
    assert_eq!(id, RequestId::Number(42));
    assert_eq!(call.method(), "m");
    assert!(call.params().is_some());
}

#[rstest]
#[case::unterminated_string(br#"{"jsonrpc":"2.0","method":"unterminated"#)]
#[case::trailing_backslash_eof(br#"{"jsonrpc":"2.0","method":"abc\"#)]
#[case::invalid_unicode_hex(br#"{"jsonrpc":"2.0","method":"\u123g"}"#)]
#[case::tail_control_char(b"{\"a\":\"\x00\"}")]
#[case::leading_plus(br#"{"jsonrpc":"2.0","id":1,"method":"m","params":+1}"#)]
#[case::bare_minus(br#"{"jsonrpc":"2.0","id":-,"method":"m"}"#)]
#[case::trailing_dot(br#"{"jsonrpc":"2.0","id":1.,"method":"m"}"#)]
#[case::empty_exponent(br#"{"jsonrpc":"2.0","id":1e+,"method":"m"}"#)]
fn malformed_strings_and_numbers_are_parse_error(#[case] line: &[u8]) {
    assert_eq!(
        decode(line).unwrap_err().failure,
        ProtocolFailure::ParseError
    );
}

#[rstest]
#[case::space(" ")]
#[case::bang("!")]
#[case::hash("#")]
#[case::utf8_two_byte("é")]
#[case::utf8_four_byte("🚀")]
fn scan_string_accepts_space_bang_and_utf8_across_swar_lanes_and_chunk_boundaries(
    #[case] marker: &str,
) {
    for lane in 0..=16_usize {
        let prefix = "a".repeat(lane);
        let value = format!("{prefix}{marker}tail{marker}end");
        let params = format!(r#"{{"s":"{value}"}}"#);
        let mid_line =
            format!(r#"{{"jsonrpc":"2.0","id":1,"method":"{value}","params":{params}}}"#);
        let Ok(Incoming::Request { id, call }) = decode(mid_line.as_bytes()) else {
            panic!("expected request at lane {lane} for marker {marker:?}");
        };
        assert_eq!(id, RequestId::Number(1));
        assert_eq!(call.method(), value);
        assert_eq!(call.params(), Some(params.as_str()));

        // Place the string at the end of the line so its closing quote exercises `scan_string_tail`.
        let tail_value = format!("{prefix}{marker}");
        let tail_line = format!(r#"{{"jsonrpc":"2.0","method":"{tail_value}"}}"#);
        let Ok(Incoming::Notification(tail_call)) = decode(tail_line.as_bytes()) else {
            panic!("expected notification at lane {lane} for marker {marker:?}");
        };
        assert_eq!(tail_call.method(), tail_value);
    }
}

#[rstest]
#[case::space_then_quote(" ", r#"\""#, "\"")]
#[case::space_then_backslash(" ", r"\\", "\\")]
#[case::space_then_newline(" ", r"\n", "\n")]
#[case::space_then_unicode(" ", r"\u0041", "A")]
#[case::space_then_surrogate_pair(" ", r"\uD83D\uDE00", "\u{1F600}")]
#[case::bang_then_quote("!", r#"\""#, "\"")]
#[case::bang_then_backslash("!", r"\\", "\\")]
#[case::bang_then_unicode("!", r"\u0021", "!")]
fn scan_string_handles_escapes_after_space_and_bang_across_swar_lanes(
    #[case] trigger: &str,
    #[case] escaped_wire: &str,
    #[case] decoded_char: &str,
) {
    for lane in 0..=16_usize {
        let prefix = "x".repeat(lane);
        let gap = "y".repeat(lane % 9);
        let wire_method = format!("{prefix}{trigger}{gap}{escaped_wire}z");
        let expected_method = format!("{prefix}{trigger}{gap}{decoded_char}z");
        let params = format!(r#"{{"s":"{wire_method}"}}"#);
        let line =
            format!(r#"{{"jsonrpc":"2.0","id":7,"method":"{wire_method}","params":{params}}}"#);
        let Ok(Incoming::Request { id, call }) = decode(line.as_bytes()) else {
            panic!("expected decoded request at lane {lane}");
        };
        assert_eq!(id, RequestId::Number(7));
        assert_eq!(call.method(), expected_method);
        assert_eq!(call.params(), Some(params.as_str()));
    }
}

#[rstest]
#[case::nul_after_space(b' ', b"\x00")]
#[case::lf_after_space(b' ', b"\n")]
#[case::us_after_space(b' ', b"\x1f")]
#[case::nul_after_bang(b'!', b"\x00")]
#[case::tab_after_bang(b'!', b"\t")]
#[case::us_after_bang(b'!', b"\x1f")]
#[case::bad_escape_after_space(b' ', br"\q")]
#[case::bad_unicode_after_bang(b'!', br"\u123g")]
#[case::eof_backslash_after_space(b' ', br"\")]
fn scan_string_rejects_control_chars_and_bad_escapes_after_space_or_bang_across_lanes(
    #[case] trigger: u8,
    #[case] bad_bytes: &[u8],
) {
    for lane in 0..=16_usize {
        let prefix = "a".repeat(lane);
        let gap = "é".repeat(lane % 5);
        let mut line = Vec::new();
        line.extend_from_slice(br#"{"jsonrpc":"2.0","method":"m","params":{"s":""#);
        line.extend_from_slice(prefix.as_bytes());
        line.push(trigger);
        line.extend_from_slice(gap.as_bytes());
        line.extend_from_slice(bad_bytes);
        line.extend_from_slice(br#""}}"#);
        assert_eq!(
            decode(&line).unwrap_err().failure,
            ProtocolFailure::ParseError,
            "expected ParseError at lane {lane} after 0x{trigger:02x}"
        );
    }
}

#[test]
fn scan_string_fast_path_closes_at_every_swar_lane_and_escaped_quote_does_not_close() {
    for len in 0..=24_usize {
        let plain = "#".repeat(len);
        let params = format!(r#"{{"k":"{plain}"}}"#);
        let line = format!(r#"{{"jsonrpc":"2.0","id":1,"method":"{plain}","params":{params}}}"#);
        let Ok(Incoming::Request { call, .. }) = decode(line.as_bytes()) else {
            panic!("expected plain string of len {len} to decode");
        };
        assert_eq!(call.method(), plain);
        assert_eq!(call.params(), Some(params.as_str()));

        let escaped_quote_wire = format!(r#"{plain}\"after"#);
        let escaped_quote_expected = format!(r#"{plain}"after"#);
        let escaped_line = format!(r#"{{"jsonrpc":"2.0","method":"{escaped_quote_wire}"}}"#);
        let Ok(Incoming::Notification(escaped_call)) = decode(escaped_line.as_bytes()) else {
            panic!("expected escaped quote at len {len} to decode");
        };
        assert_eq!(escaped_call.method(), escaped_quote_expected);
    }
}

mod json_rpc_framing {
    goodfetch_test_support::fuzz_replay!(super::super::fuzz_framing, "fuzz/json_rpc_framing");
}
