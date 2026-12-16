use goodfetch_protocol::jsonrpc::{RequestId, Version};
use rstest::rstest;
use serde::{Serialize, Serializer};
use serde_json::json;

use super::{request_line, success_line};

#[derive(Serialize)]
struct ReferenceSuccess<'a, R> {
    jsonrpc: Version,
    id: &'a RequestId,
    result: &'a R,
}

#[derive(Serialize)]
struct ReferenceRequest<'a, P> {
    jsonrpc: Version,
    id: &'a RequestId,
    method: &'a str,
    params: &'a P,
}

struct FailingSerialize;

impl Serialize for FailingSerialize {
    fn serialize<S: Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
        Err(serde::ser::Error::custom("cannot serialize"))
    }
}

#[rstest]
#[case::zero(RequestId::Number(0))]
#[case::one(RequestId::Number(1))]
#[case::negative_one(RequestId::Number(-1))]
#[case::positive(RequestId::Number(42))]
#[case::negative(RequestId::Number(-987_654_321))]
#[case::i64_max(RequestId::Number(i64::MAX))]
#[case::i64_min(RequestId::Number(i64::MIN))]
#[case::empty_text(RequestId::Text(String::new()))]
#[case::plain_text(RequestId::Text("req-1".to_owned()))]
#[case::escaped_text(RequestId::Text("a\"b\\c\n\u{0001}é🚀".to_owned()))]
fn success_line_matches_serde_json_byte_for_byte(#[case] id: RequestId) {
    let result = json!({"product": "collie", "version": "0.0.0", "ok": true});
    let actual = success_line(&id, &result).unwrap();
    let mut expected = serde_json::to_vec(&ReferenceSuccess {
        jsonrpc: Version,
        id: &id,
        result: &result,
    })
    .unwrap();
    expected.push(b'\n');

    assert_eq!(actual, expected);
}

#[rstest]
#[case::zero(RequestId::Number(0), "engine.info")]
#[case::i64_min(RequestId::Number(i64::MIN), "page.goto")]
#[case::i64_max(RequestId::Number(i64::MAX), "plugin_record.handle")]
#[case::escaped_text_and_method(
    RequestId::Text("id\"\\1\t".to_owned()),
    "method\"\\name\n"
)]
fn request_line_matches_serde_json_byte_for_byte(#[case] id: RequestId, #[case] method: &str) {
    let params = json!({"url": "https://example.test/", "count": 3});
    let actual = request_line(&id, method, &params).unwrap();
    let mut expected = serde_json::to_vec(&ReferenceRequest {
        jsonrpc: Version,
        id: &id,
        method,
        params: &params,
    })
    .unwrap();
    expected.push(b'\n');

    assert_eq!(actual, expected);
}

#[test]
fn success_line_and_request_line_propagate_serialization_errors() {
    let id = RequestId::Number(7);

    assert!(success_line(&id, &FailingSerialize).is_err());
    assert!(request_line(&id, "engine.info", &FailingSerialize).is_err());
}
