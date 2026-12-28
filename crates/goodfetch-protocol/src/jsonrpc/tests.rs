use rstest::rstest;
use serde_json::{Value, json};

use super::{Message, RequestId, RequestMeta};

#[rstest]
#[case::request(json!({"jsonrpc": "2.0", "id": 1, "method": "engine.info", "params": {}}), "request")]
#[case::request_with_a_text_id(json!({"jsonrpc": "2.0", "id": "a", "method": "hello"}), "request")]
#[case::notification(json!({"jsonrpc": "2.0", "method": "$/cancel", "params": {"id": 1}}), "notification")]
#[case::response(json!({"jsonrpc": "2.0", "id": 1, "result": {}}), "response")]
#[case::error(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "m", "data": {"code": "parse_error", "retryable": false}}}), "error")]
fn each_message_reads_as_its_kind(#[case] message: Value, #[case] kind: &str) {
    let read: Message = serde_json::from_value(message).unwrap();

    let read_kind = match read {
        Message::Request(_) => "request",
        Message::Notification(_) => "notification",
        Message::Response(_) => "response",
        Message::Error(_) => "error",
    };
    assert_eq!(read_kind, kind);
}

#[rstest]
#[case::another_version(json!({"jsonrpc": "1.0", "id": 1, "method": "hello"}))]
#[case::unknown_member(json!({"jsonrpc": "2.0", "id": 1, "method": "hello", "extra": 1}))]
#[case::object_id(json!({"jsonrpc": "2.0", "id": {}, "method": "hello"}))]
#[case::batch(json!([{"jsonrpc": "2.0", "id": 1, "method": "hello"}]))]
fn a_message_outside_the_protocol_is_refused(#[case] message: Value) {
    assert!(serde_json::from_value::<Message>(message).is_err());
}

#[test]
fn an_error_keeps_its_details_beside_its_code() {
    let read: Message = serde_json::from_value(json!({
        "jsonrpc": "2.0",
        "id": 7,
        "error": {"code": -32006, "message": "m", "data": {"code": "not_in_product", "retryable": false, "fix": "f"}},
    }))
    .unwrap();

    let Message::Error(error) = read else {
        panic!("not an error: {read:?}");
    };
    assert_eq!(error.id, Some(RequestId::Number(7)));
    assert_eq!(error.error.data.code, "not_in_product");
    assert_eq!(error.error.data.details["fix"], json!("f"));
}

#[rstest]
#[case::response_with_sibling_keys(
    br#"{"jsonrpc":"2.0","id":0,"result":{"kindwe":"sample-store","$serde_json::private::RawValue":"  1","version":"1.0.0"}}"#
)]
#[case::response_with_only_sentinel_key(
    br#"{"jsonrpc":"2.0","id":0,"result":{"$serde_json::private::RawValue":"  1"}}"#
)]
#[case::request_params_with_sentinel_key(
    br#"{"jsonrpc":"2.0","id":1,"method":"m","params":{"a":1,"$serde_json::private::RawValue":"true"}}"#
)]
#[case::notification_params_with_nested_sentinel_key(
    br#"{"jsonrpc":"2.0","method":"$/n","params":{"items":[{"$serde_json::private::RawValue":"1","k":"v"}]}}"#
)]
#[case::error_details_with_sentinel_key(
    br#"{"jsonrpc":"2.0","id":2,"error":{"code":-32000,"message":"m","data":{"code":"c","retryable":false,"nested":{"a":1,"$serde_json::private::RawValue":"1"}}}}"#
)]
fn a_message_with_the_raw_value_sentinel_key_round_trips_unchanged(#[case] raw: &[u8]) {
    let first: Message = serde_json::from_slice(raw).unwrap();
    let written = serde_json::to_vec(&first).unwrap();
    let second: Message = serde_json::from_slice(&written).unwrap();

    assert_eq!(second, first);
    if let Message::Response(response) = &second {
        assert!(
            response
                .result
                .as_object()
                .is_some_and(|map| map.get("$serde_json::private::RawValue") == Some(&json!("  1"))),
            "sentinel key must stay an object entry, got {:?}",
            response.result
        );
    }
}

#[test]
fn explicit_null_params_on_request_or_notification_deserialize_as_none() {
    let request: Message =
        serde_json::from_str(r#"{"jsonrpc":"2.0","id":1,"method":"m","params":null}"#).unwrap();
    let notification: Message =
        serde_json::from_str(r#"{"jsonrpc":"2.0","method":"$/n","params":null}"#).unwrap();

    assert!(matches!(request, Message::Request(r) if r.params.is_none()));
    assert!(matches!(notification, Message::Notification(n) if n.params.is_none()));
}

#[test]
fn request_meta_round_trips_acting_for_model_and_omits_false() {
    let default_meta = RequestMeta::default();
    let encoded_default = serde_json::to_value(&default_meta).unwrap();
    assert_eq!(encoded_default, json!({}));

    let model_meta = RequestMeta {
        raw: true,
        form: Some(crate::catalog::Form::Tool),
        acting_for_model: true,
        ..RequestMeta::default()
    };
    let encoded = serde_json::to_value(&model_meta).unwrap();
    assert_eq!(
        encoded,
        json!({ "raw": true, "form": "tool", "acting_for_model": true })
    );
    let decoded: RequestMeta = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, model_meta);
}
