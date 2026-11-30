use super::*;
use crate::runtime;

async fn read_nul_frame(stream: &mut DuplexStream) -> Option<Value> {
    let mut bytes = Vec::new();
    let mut byte = [0_u8; 1];
    loop {
        match stream.read(&mut byte).await {
            Ok(0) | Err(_) => return None,
            Ok(_) if byte[0] == 0 => {
                return Some(serde_json::from_slice(&bytes).unwrap());
            }
            Ok(_) => bytes.push(byte[0]),
        }
    }
}

#[test]
fn pipe_handles_chunked_and_pipelined_nul_frames_and_browser_close() {
    runtime().block_on(async {
        let (mut client, server) = tokio::io::duplex(1 << 16);
        let client_fut = async {
            // Send two pipelined frames in one write, split across a partial boundary.
            let first = json!({"id": 1, "method": "Browser.getVersion", "params": {}}).to_string();
            let second = json!({"id": 2, "method": "Target.getTargets", "params": {}}).to_string();
            let combined = format!("{first}\0{second}\0");
            let (head, tail) = combined.as_bytes().split_at(12);
            client.write_all(head).await.unwrap();
            client.write_all(tail).await.unwrap();

            let reply1 = read_nul_frame(&mut client).await.unwrap();
            let reply2 = read_nul_frame(&mut client).await.unwrap();
            assert_eq!(reply1["id"], 1);
            assert_eq!(reply1["result"]["protocolVersion"], "1.3");
            assert_eq!(reply2["id"], 2);
            assert_ne!(reply2["result"]["targetInfos"].as_array().unwrap().len(), 0);

            // Browser.close answers and closes the transport cleanly.
            let close = format!(
                "{}\0",
                json!({"id": 3, "method": "Browser.close", "params": {}})
            );
            client.write_all(close.as_bytes()).await.unwrap();
            let reply3 = read_nul_frame(&mut client).await.unwrap();
            assert_eq!(reply3["id"], 3);
            assert!(read_nul_frame(&mut client).await.is_none());
        };
        let (final_state, ()) =
            tokio::join!(CertifiedFakeCdp::new().serve_pipe(server), client_fut);
        assert_eq!(final_state.received().len(), 3);
    });
}

#[test]
fn pipe_disconnect_hook_closes_transport_without_reply() {
    runtime().block_on(async {
        let (mut client, server) = tokio::io::duplex(1 << 16);
        let hook: CdpPipeHook = Box::new(|command, _| {
            if command.method == "Target.getTargets" {
                CdpPipeAction::Disconnect
            } else {
                CdpPipeAction::Forward
            }
        });
        let client_fut = async {
            let req = format!(
                "{}\0",
                json!({"id": 7, "method": "Target.getTargets", "params": {}})
            );
            client.write_all(req.as_bytes()).await.unwrap();
            assert!(read_nul_frame(&mut client).await.is_none());
        };
        let (state, ()) = tokio::join!(
            CertifiedFakeCdp::new().serve_pipe_with(server, Some(hook), None),
            client_fut,
        );
        assert_eq!(state.received().len(), 1);
        assert_eq!(state.received()[0].method, "Target.getTargets");
    });
}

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
