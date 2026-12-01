use super::*;

#[test]
fn rejects_runtime_evaluate_as_unimplemented_rather_than_faking_js() {
    let mut fake = CertifiedFakeCdp::new();
    let targets = fake.handle_raw(r#"{"id":1,"method":"Target.getTargets"}"#);
    let target_id = targets.messages[0]["result"]["targetInfos"][0]["targetId"]
        .as_str()
        .unwrap()
        .to_owned();
    let attached = fake.handle_raw(
        &json!({
            "id": 2,
            "method": "Target.attachToTarget",
            "params": { "targetId": target_id, "flatten": true }
        })
        .to_string(),
    );
    let session_id = attached
        .messages
        .iter()
        .find(|m| m.get("id") == Some(&json!(2)))
        .unwrap()["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();

    let eval = fake.handle_raw(
        &json!({
            "id": 3,
            "sessionId": session_id,
            "method": "Runtime.evaluate",
            "params": { "expression": "1 + 1" }
        })
        .to_string(),
    );
    assert_eq!(eval.messages[0]["error"]["code"], CODE_METHOD_NOT_FOUND);
}
