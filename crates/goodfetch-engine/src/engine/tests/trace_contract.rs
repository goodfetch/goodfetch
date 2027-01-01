//! Registered `run-trace` archive contract and fail-closed post-restart
//! masking verification over the engine's JSON-RPC seam (ticket #1048,
//! ADRs 0031, 0066, 0102 and 0116).

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use data_encoding::{BASE64, HEXLOWER};
use goodfetch_protocol::catalog::{
    Operation, OperationClass, OperationKind, Product, Reach, Stability, schema_of,
};
use goodfetch_protocol::home::RUN_FILE;
use goodfetch_protocol::page::events::PAGE_REQUEST_FAILED;
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::run_trace::{RunTimelineResult, TimelineKind, TraceGapReason};
use goodfetch_test_support::{Canaries, SecretKind, TestEnv};
use rusqlite::Connection;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::daemon::{connect, daemon, hello_with, the_pick};
use super::{Client, attached_with, dependencies, engine_with, hello};
use crate::call_error::CallError;
use crate::composition::{CallContext, Contribution, Handler};
use crate::engine::Dependencies;
use crate::run_trace::{
    ArchiveTimelineRead, NetworkTraceDetail, RequestLog, StoredArtifact, TimelineRecord,
    read_archive_manifest, read_archive_step_artifact, read_archive_timeline,
};

const KEY_VARIABLE: &str = "GF_TEST_TRACE_CONTRACT_KEY";

const RECORD_EVIDENCE: Operation = Operation {
    name: "test.record_trace_contract_evidence",
    description: "Records Timeline steps (with frame, DOM snapshot, network, console, effect), a request log entry, and a low-storage gap carrying a text to verify masking.",
    class: OperationClass::Effect,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<Value>,
    result: schema_of::<Value>,
    events: &[],
    cancellable: false,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
};

async fn record_evidence(params: Value, context: CallContext) -> Result<Value, CallError> {
    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let canary = params["canary"].as_str().unwrap();
    let live = context.runs().live(run_id).await.unwrap();

    let frame_bytes = b"\xff\xd8\xff\xe0trace-contract-frame".to_vec();
    let dom_bytes = format!(r#"{{"account":"admin","token":"{canary}"}}"#).into_bytes();

    live.trace
        .timeline_append(TimelineRecord {
            seq: 0,
            kind: TimelineKind::Action,
            timestamp: "2026-01-05T09:00:01Z".to_owned(),
            page_id: Some("page-1".to_owned()),
            name: Some("page.goto".to_owned()),
            url: Some(format!("https://example.test/login?secret={canary}")),
            duration_ms: Some(33),
            outcome: Some("ok".to_owned()),
            status: None,
            method: None,
            level: None,
            message: None,
            frame: Some(StoredArtifact::from_bytes("image/jpeg", &frame_bytes)),
            dom_snapshot: Some(StoredArtifact::from_bytes("application/json", &dom_bytes)),
            network: None,
        })
        .await
        .unwrap();

    live.trace.set_frames_stopped_for_low_storage(true);
    live.trace.note_low_storage_frame_skipped(None);
    live.trace.set_frames_stopped_for_low_storage(false);

    live.trace.mark_effect();
    live.trace
        .timeline_append(TimelineRecord {
            seq: 0,
            kind: TimelineKind::Effect,
            timestamp: "2026-01-05T09:00:02Z".to_owned(),
            page_id: Some("page-1".to_owned()),
            name: Some("place_order".to_owned()),
            url: Some("https://example.test/orders".to_owned()),
            duration_ms: Some(12),
            outcome: Some("committed".to_owned()),
            status: None,
            method: None,
            level: None,
            message: None,
            frame: None,
            dom_snapshot: None,
            network: None,
        })
        .await
        .unwrap();

    live.trace
        .timeline_append(TimelineRecord {
            seq: 0,
            kind: TimelineKind::Network,
            timestamp: "2026-01-05T09:00:03Z".to_owned(),
            page_id: Some("page-1".to_owned()),
            name: Some("response".to_owned()),
            url: Some("https://example.test/api/orders".to_owned()),
            duration_ms: Some(19),
            outcome: Some("ok".to_owned()),
            status: Some(200),
            method: Some("POST".to_owned()),
            level: None,
            message: None,
            frame: None,
            dom_snapshot: None,
            network: Some(NetworkTraceDetail {
                resource_type: Some("fetch".to_owned()),
                mime_type: Some("application/json".to_owned()),
                body_size: Some(48),
                tier: Some("browser".to_owned()),
                request_headers: vec![("authorization".to_owned(), format!("Bearer {canary}"))],
                response_headers: vec![("content-type".to_owned(), "application/json".to_owned())],
            }),
        })
        .await
        .unwrap();

    live.trace
        .timeline_append(TimelineRecord {
            seq: 0,
            kind: TimelineKind::Console,
            timestamp: "2026-01-05T09:00:04Z".to_owned(),
            page_id: Some("page-1".to_owned()),
            name: None,
            url: None,
            duration_ms: None,
            outcome: None,
            status: None,
            method: None,
            level: Some("info".to_owned()),
            message: Some(format!("debug token {canary}")),
            frame: None,
            dom_snapshot: None,
            network: None,
        })
        .await
        .unwrap();

    RequestLog::new(&live.trace)
        .record(
            &PAGE_REQUEST_FAILED,
            &json!({
                "page_id": "page-1",
                "url": format!("https://blocked.test/collect?k={canary}"),
                "method": "GET",
                "failure": { "error": { "code": "egress_refused" } }
            }),
        )
        .await
        .unwrap();

    Ok(json!({ "ok": true }))
}

fn contract_engine() -> crate::engine::Engine {
    engine_with(
        Product::Collie,
        Some(
            Contribution::new("test-trace-contract")
                .with_handler(Handler::new(&RECORD_EVIDENCE, record_evidence)),
        ),
    )
}

fn keyed_deps(env: &TestEnv, key: &str) -> Dependencies {
    let folder = env.home().join("1");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join("configuration.toml"),
        format!(
            "version = \"0.1\"\n\n[settings]\nrun_state.key_reference = \"env:{KEY_VARIABLE}\"\n"
        ),
    )
    .unwrap();
    Dependencies {
        environment: [(OsString::from(KEY_VARIABLE), OsString::from(key))].into(),
        ..dependencies(env)
    }
}

async fn open_client(client: &mut Client) {
    client.send(&[hello("collie", "0.1")]).await;
    let reply = client.next().await.unwrap();
    assert!(reply.get("result").is_some(), "hello failed: {reply}");
}

fn rpc_request(id: i64, method: &str, params: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    })
}

async fn call(client: &mut Client, id: i64, method: &str, params: Value) -> Value {
    client.send(&[rpc_request(id, method, params)]).await;
    client.next().await.unwrap()
}

/// Sends a credited streaming RPC (`trace.stream` or `trace.step_artifact`),
/// returning `(final_reply, collected_bytes, chunk_count)`.
async fn call_stream(
    client: &mut Client,
    id: i64,
    method: &str,
    params: Value,
) -> (Value, Vec<u8>, usize) {
    client
        .send(&[
            rpc_request(id, method, params),
            json!({
                "jsonrpc": "2.0",
                "method": "$/credit",
                "params": { "id": id, "credits": 64 },
            }),
        ])
        .await;
    let mut bytes = Vec::new();
    let mut chunks = 0_usize;
    loop {
        let msg = client.next().await.unwrap();
        if msg.get("method").and_then(Value::as_str) == Some("$/chunk") {
            let chunk = BASE64
                .decode(msg["params"]["data"].as_str().unwrap().as_bytes())
                .unwrap();
            bytes.extend_from_slice(&chunk);
            chunks += 1;
            continue;
        }
        return (msg, bytes, chunks);
    }
}

fn run_folder(env: &TestEnv, run_id: &str) -> PathBuf {
    env.home().join("1/runs").join(run_id)
}

fn hidden_files_in(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.starts_with('.').then_some(name)
        })
        .collect()
}

/// Registered trace, direct `run.timeline`/`trace.step_artifact`, and copied
/// archives (`trace.save_as` + `trace.stream`) retain equivalent authorized
/// evidence, declared gaps, and capture-time masking across engine restart;
/// forcing a missing mask mapping after restart fails ALL five operations
/// closed before delivering bytes or replacing an existing destination file.
///
/// Covers: `format:run-trace`
#[test]
fn trace_contract_and_post_restart_missing_mask_map_fail_closed() {
    let env = TestEnv::new();
    let mut canaries = Canaries::new(env.seed());
    let canary = canaries.plant(SecretKind::RunDataKey).value().to_owned();
    let run_id = "trace-contract-restart";

    // Epoch 1: start Run with resolved Secret canary, record full evidence + gap, finish.
    attached_with(
        &contract_engine(),
        || keyed_deps(&env, &canary),
        |mut client| {
            let canary = canary.clone();
            async move {
                open_client(&mut client).await;
                let started = call(
                    &mut client,
                    1,
                    "run.start",
                    json!({ "run_id": run_id, "settings": { "trace": { "keep": "always" } } }),
                )
                .await;
                assert!(started.get("result").is_some(), "{started}");
                let rec = call(
                    &mut client,
                    2,
                    RECORD_EVIDENCE.name,
                    json!({ "run_id": run_id, "canary": canary }),
                )
                .await;
                assert!(rec.get("result").is_some(), "{rec}");
                let fin = call(&mut client, 3, "run.finish", json!({ "run_id": run_id })).await;
                assert!(fin.get("result").is_some(), "{fin}");
            }
        },
    );

    // Engine restart #1 (fresh engine instance, Masks has zero live entries for `run_id`):
    // verify direct read (`run.timeline` + `trace.step_artifact`), `run.trace`,
    // `trace.save_as`, and `trace.stream` all succeed and return equivalent evidence.
    let saved_path = env.folder().join("exported/run-trace.zip");
    let saved_path_str = saved_path.display().to_string();

    let (direct_tl_json, direct_frame, direct_dom, trace_loc, streamed_bytes) = attached_with(
        &contract_engine(),
        || keyed_deps(&env, &canary),
        |mut client| async move {
            open_client(&mut client).await;
            let tl = call(
                &mut client,
                1,
                "run.timeline",
                json!({ "run_id": run_id, "limit": 50 }),
            )
            .await;
            assert!(tl.get("result").is_some(), "{tl}");

            let step0 = &tl["result"]["steps"][0];
            let frame_handle = step0["frame"]["handle_id"].as_str().unwrap().to_owned();
            let frame_digest = step0["frame"]["digest"].as_str().unwrap().to_owned();
            let dom_handle = step0["dom_snapshot"]["handle_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let dom_digest = step0["dom_snapshot"]["digest"].as_str().unwrap().to_owned();

            let (frame_reply, frame_bytes, frame_chunks) = call_stream(
                &mut client,
                2,
                "trace.step_artifact",
                json!({ "run_id": run_id, "handle_id": frame_handle, "digest": frame_digest }),
            )
            .await;
            assert!(frame_reply.get("result").is_some(), "{frame_reply}");
            assert!(frame_chunks >= 1);

            let (dom_reply, dom_bytes, dom_chunks) = call_stream(
                &mut client,
                3,
                "trace.step_artifact",
                json!({ "run_id": run_id, "handle_id": dom_handle, "digest": dom_digest }),
            )
            .await;
            assert!(dom_reply.get("result").is_some(), "{dom_reply}");
            assert!(dom_chunks >= 1);

            let tr = call(&mut client, 4, "run.trace", json!({ "run_id": run_id })).await;
            assert!(tr.get("result").is_some(), "{tr}");
            let location = tr["result"]["trace"]["location"]
                .as_str()
                .unwrap()
                .to_owned();

            let saved = call(
                &mut client,
                5,
                "trace.save_as",
                json!({ "run_id": run_id, "location": location, "path": saved_path_str }),
            )
            .await;
            assert_eq!(saved["result"]["written"], json!(true), "{saved}");

            let (stream_reply, stream_bytes, stream_chunks) = call_stream(
                &mut client,
                6,
                "trace.stream",
                json!({ "run_id": run_id, "location": location }),
            )
            .await;
            assert!(stream_reply.get("result").is_some(), "{stream_reply}");
            assert!(stream_chunks >= 1);

            (
                tl["result"].clone(),
                (frame_handle, frame_digest, frame_bytes),
                (dom_handle, dom_digest, dom_bytes),
                location,
                stream_bytes,
            )
        },
    );

    let saved_bytes = std::fs::read(&saved_path).unwrap();
    assert_eq!(
        saved_bytes, streamed_bytes,
        "trace.save_as and trace.stream must deliver identical registered archive bytes"
    );
    assert!(
        !saved_bytes
            .windows(canary.len())
            .any(|w| w == canary.as_bytes()),
        "saved archive must not leak raw Secret canary"
    );

    let direct_tl: RunTimelineResult = serde_json::from_value(direct_tl_json).unwrap();
    let archive_tl = read_archive_timeline(&saved_bytes, ArchiveTimelineRead::default()).unwrap();
    assert_eq!(archive_tl, direct_tl);
    assert!(
        archive_tl
            .gaps
            .iter()
            .any(|gap| gap.reason == TraceGapReason::LowStorage),
        "declared LowStorage gap must survive in both direct and archive Timelines: {archive_tl:?}"
    );
    let manifest = read_archive_manifest(&saved_bytes).unwrap();
    assert_eq!(manifest.run_id.as_str(), run_id);
    assert!(manifest.ended);

    let archive_frame = read_archive_step_artifact(&saved_bytes, &direct_frame.0, &direct_frame.1)
        .unwrap()
        .expect("archive frame handle must resolve");
    assert_eq!(archive_frame.1, direct_frame.2);
    let archive_dom = read_archive_step_artifact(&saved_bytes, &direct_dom.0, &direct_dom.1)
        .unwrap()
        .expect("archive DOM handle must resolve");
    assert_eq!(archive_dom.1, direct_dom.2);
    assert!(
        String::from_utf8_lossy(&archive_dom.1).contains("%run_state.key_reference%")
            && !String::from_utf8_lossy(&archive_dom.1).contains(&canary),
        "DOM snapshot must retain masked placeholder and zero canary"
    );

    // Force a missing mask mapping in SQLite after restart!
    let db = Connection::open(run_folder(&env, run_id).join(RUN_FILE)).unwrap();
    let deleted = db.execute("DELETE FROM trace_mask_map", []).unwrap();
    assert!(deleted >= 1, "expected attested rows in trace_mask_map");
    drop(db);

    // Plant an existing destination sentinel file so we verify fail-closed
    // refuses BEFORE touching or replacing it.
    let sentinel_dir = env.folder().join("sentinel");
    std::fs::create_dir_all(&sentinel_dir).unwrap();
    let sentinel_path = sentinel_dir.join("existing.zip");
    let sentinel_bytes = b"sentinel-must-not-be-replaced-by-unverified-trace";
    std::fs::write(&sentinel_path, sentinel_bytes).unwrap();
    let sentinel_str = sentinel_path.display().to_string();

    // Engine restart #2: ALL 5 operations must fail closed with zero bytes delivered.
    let (tl_err, art_res, trace_err, save_err, stream_res) = attached_with(
        &contract_engine(),
        || keyed_deps(&env, &canary),
        |mut client| {
            let trace_loc = trace_loc.clone();
            let frame_handle = direct_frame.0.clone();
            let frame_digest = direct_frame.1.clone();
            async move {
                open_client(&mut client).await;
                let tl_err = call(
                    &mut client,
                    1,
                    "run.timeline",
                    json!({ "run_id": run_id, "limit": 50 }),
                )
                .await;
                let art_res = call_stream(
                    &mut client,
                    2,
                    "trace.step_artifact",
                    json!({ "run_id": run_id, "handle_id": frame_handle, "digest": frame_digest }),
                )
                .await;
                let trace_err =
                    call(&mut client, 3, "run.trace", json!({ "run_id": run_id })).await;
                let save_err = call(
                    &mut client,
                    4,
                    "trace.save_as",
                    json!({ "run_id": run_id, "location": trace_loc, "path": sentinel_str }),
                )
                .await;
                let stream_res = call_stream(
                    &mut client,
                    5,
                    "trace.stream",
                    json!({ "run_id": run_id, "location": trace_loc }),
                )
                .await;
                (tl_err, art_res, trace_err, save_err, stream_res)
            }
        },
    );

    assert_eq!(
        tl_err["error"]["data"]["code"],
        json!("run_state_unavailable"),
        "run.timeline must fail closed on missing mask map: {tl_err}"
    );
    assert_eq!(
        art_res.0["error"]["data"]["code"],
        json!("run_state_unavailable"),
        "trace.step_artifact must fail closed: {}",
        art_res.0
    );
    assert_eq!(
        (art_res.1.len(), art_res.2),
        (0, 0),
        "trace.step_artifact must deliver zero bytes on fail-closed error"
    );
    assert_eq!(
        trace_err["error"]["data"]["code"],
        json!("run_state_unavailable"),
        "run.trace must fail closed on missing mask map: {trace_err}"
    );
    assert_eq!(
        save_err["error"]["data"]["code"],
        json!("run_state_unavailable"),
        "trace.save_as must fail closed on missing mask map: {save_err}"
    );
    assert_eq!(
        stream_res.0["error"]["data"]["code"],
        json!("run_state_unavailable"),
        "trace.stream must fail closed: {}",
        stream_res.0
    );
    assert_eq!(
        (stream_res.1.len(), stream_res.2),
        (0, 0),
        "trace.stream must deliver zero bytes on fail-closed error"
    );
    assert_eq!(
        std::fs::read(&sentinel_path).unwrap(),
        sentinel_bytes,
        "existing destination file must stay untouched when trace.save_as fails closed"
    );
    assert!(
        hidden_files_in(&sentinel_dir).is_empty(),
        "no .partial temp files may be created when trace.save_as fails closed"
    );
}

/// A Run with `security.redaction = false` fails closed after restart, and
/// `trace.save_as` / `trace.stream` refuse a newer-version `run-trace` archive
/// with `format_version_unsupported` before touching a destination file or
/// streaming any chunks.
///
/// Covers: `format:run-trace`
#[test]
fn redaction_off_and_newer_version_archive_refuse_before_delivery() {
    use std::io::Write as _;

    let env = TestEnv::new();
    let mut canaries = Canaries::new(env.seed());
    let canary = canaries.plant(SecretKind::RunDataKey).value().to_owned();

    // 1. Run with `security.redaction = false`: ends cleanly, then fails closed after restart.
    let unmasked_id = "trace-unmasked-off";
    attached_with(
        &contract_engine(),
        || keyed_deps(&env, &canary),
        |mut client| {
            let canary = canary.clone();
            async move {
                open_client(&mut client).await;
                call(
                    &mut client,
                    1,
                    "run.start",
                    json!({
                        "run_id": unmasked_id,
                        "settings": {
                            "trace": { "keep": "always" },
                            "security": { "redaction": false }
                        }
                    }),
                )
                .await;
                call(
                    &mut client,
                    2,
                    RECORD_EVIDENCE.name,
                    json!({ "run_id": unmasked_id, "canary": canary }),
                )
                .await;
                call(
                    &mut client,
                    3,
                    "run.finish",
                    json!({ "run_id": unmasked_id }),
                )
                .await;
            }
        },
    );

    let (tl_off, tr_off) = attached_with(
        &contract_engine(),
        || keyed_deps(&env, &canary),
        |mut client| async move {
            open_client(&mut client).await;
            let tl = call(
                &mut client,
                1,
                "run.timeline",
                json!({ "run_id": unmasked_id, "limit": 50 }),
            )
            .await;
            let tr = call(
                &mut client,
                2,
                "run.trace",
                json!({ "run_id": unmasked_id }),
            )
            .await;
            (tl, tr)
        },
    );
    assert_eq!(
        tl_off["error"]["data"]["code"],
        json!("run_state_unavailable"),
        "security.redaction=false run.timeline must fail closed: {tl_off}"
    );
    assert_eq!(
        tr_off["error"]["data"]["code"],
        json!("run_state_unavailable"),
        "security.redaction=false run.trace must fail closed: {tr_off}"
    );

    // 2. Newer-version archive in trace-copies/ refuses with format_version_unsupported.
    let newer_id = "trace-newer-ver";
    attached_with(
        &contract_engine(),
        || keyed_deps(&env, &canary),
        |mut client| {
            let canary = canary.clone();
            async move {
                open_client(&mut client).await;
                call(
                    &mut client,
                    1,
                    "run.start",
                    json!({ "run_id": newer_id, "settings": { "trace": { "keep": "always" } } }),
                )
                .await;
                call(
                    &mut client,
                    2,
                    RECORD_EVIDENCE.name,
                    json!({ "run_id": newer_id, "canary": canary }),
                )
                .await;
                call(&mut client, 3, "run.finish", json!({ "run_id": newer_id })).await;
            }
        },
    );

    let mut newer_zip = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut newer_zip);
        let opts = zip::write::SimpleFileOptions::default();
        zip.start_file("manifest.json", opts).unwrap();
        zip.write_all(br#"{"format_version":"1.0","future":true}"#)
            .unwrap();
        zip.finish().unwrap();
    }
    let newer_bytes = newer_zip.into_inner();
    let newer_digest = HEXLOWER.encode(&Sha256::digest(&newer_bytes));
    let copies_dir = run_folder(&env, newer_id).join("trace-copies");
    std::fs::create_dir_all(&copies_dir).unwrap();
    let newer_path = copies_dir.join(&newer_digest);
    std::fs::write(&newer_path, &newer_bytes).unwrap();

    let dest_sentinel = env.folder().join("newer-sentinel.zip");
    std::fs::write(&dest_sentinel, b"keep-me").unwrap();
    let dest_str = dest_sentinel.display().to_string();
    let loc_str = newer_path.display().to_string();

    let (save_newer, stream_newer) = attached_with(
        &contract_engine(),
        || keyed_deps(&env, &canary),
        |mut client| async move {
            open_client(&mut client).await;
            let save = call(
                &mut client,
                1,
                "trace.save_as",
                json!({ "run_id": newer_id, "location": loc_str, "path": dest_str }),
            )
            .await;
            let stream = call_stream(
                &mut client,
                2,
                "trace.stream",
                json!({ "run_id": newer_id, "location": loc_str }),
            )
            .await;
            (save, stream)
        },
    );

    assert_eq!(
        save_newer["error"]["data"]["code"],
        json!("format_version_unsupported"),
        "{save_newer}"
    );
    assert_eq!(
        save_newer["error"]["data"]["format"],
        json!("run-trace"),
        "{save_newer}"
    );
    assert_eq!(
        stream_newer.0["error"]["data"]["code"],
        json!("format_version_unsupported"),
        "{}",
        stream_newer.0
    );
    assert_eq!((stream_newer.1.len(), stream_newer.2), (0, 0));
    assert_eq!(std::fs::read(&dest_sentinel).unwrap(), b"keep-me");
}

/// A revoked Named token is refused with `token_not_authorized` before
/// `run.timeline`, `trace.step_artifact`, `run.trace`, `trace.save_as`, or
/// `trace.stream` reads or delivers any trace bytes.
///
/// Covers: `format:run-trace`
#[test]
fn revoked_named_token_is_refused_by_all_trace_operations_before_delivery() {
    use jiff::Timestamp;
    use secrecy::SecretString;

    use crate::accounts::{AccountsStore, TokenScope};

    let env = TestEnv::new();
    let accounts_path = env.home().join("accounts.sqlite");
    let store = AccountsStore::open(&accounts_path, None).unwrap();
    let token_secret = "trace-contract-operator-token-secret";
    let issued_at: Timestamp = "2026-01-05T09:00:00Z".parse().unwrap();
    store
        .add_scoped_named_token(
            "trace-operator",
            &SecretString::from(token_secret.to_owned()),
            TokenScope::Full,
            issued_at,
        )
        .unwrap();

    let revocations = store.revocations();
    let mut options = the_pick();
    options.accounts = Some(store);

    let (_, results) = daemon(&contract_engine(), &env, options, |dialer| async move {
        let mut client = connect(&dialer).await;
        client
            .send(&[hello_with(
                "collie",
                "0.1",
                "sdk_typescript",
                Some(token_secret),
            )])
            .await;
        let greeted = client.next().await.unwrap();
        assert!(greeted.get("result").is_some(), "{greeted}");

        let run_id = "auth-trace";
        let started = call(
            &mut client,
            1,
            "run.start",
            json!({ "run_id": run_id, "settings": { "trace": { "keep": "always" } } }),
        )
        .await;
        assert!(started.get("result").is_some(), "{started}");
        let rec = call(
            &mut client,
            2,
            RECORD_EVIDENCE.name,
            json!({ "run_id": run_id, "canary": "not-a-secret-here" }),
        )
        .await;
        assert!(rec.get("result").is_some(), "{rec}");
        let fin = call(&mut client, 3, "run.finish", json!({ "run_id": run_id })).await;
        assert!(fin.get("result").is_some(), "{fin}");

        let tl_ok = call(
            &mut client,
            4,
            "run.timeline",
            json!({ "run_id": run_id, "limit": 50 }),
        )
        .await;
        assert!(tl_ok.get("result").is_some(), "{tl_ok}");
        let frame_handle = tl_ok["result"]["steps"][0]["frame"]["handle_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let frame_digest = tl_ok["result"]["steps"][0]["frame"]["digest"]
            .as_str()
            .unwrap()
            .to_owned();

        let tr_ok = call(&mut client, 5, "run.trace", json!({ "run_id": run_id })).await;
        let location = tr_ok["result"]["trace"]["location"]
            .as_str()
            .unwrap()
            .to_owned();

        // Revoke the Named token immediately in-memory on this live Connection.
        revocations.mark_revoked("trace-operator");

        let tl_err = call(
            &mut client,
            6,
            "run.timeline",
            json!({ "run_id": run_id, "limit": 50 }),
        )
        .await;
        let art_res = call_stream(
            &mut client,
            7,
            "trace.step_artifact",
            json!({ "run_id": run_id, "handle_id": frame_handle, "digest": frame_digest }),
        )
        .await;
        let tr_err = call(&mut client, 8, "run.trace", json!({ "run_id": run_id })).await;
        let save_res = call_stream(
            &mut client,
            9,
            "trace.save_as",
            json!({ "run_id": run_id, "location": location }),
        )
        .await;
        let stream_res = call_stream(
            &mut client,
            10,
            "trace.stream",
            json!({ "run_id": run_id, "location": location }),
        )
        .await;

        (tl_err, art_res, tr_err, save_res, stream_res)
    });

    let (tl_err, art_res, tr_err, save_res, stream_res) = results;
    assert_eq!(
        tl_err["error"]["data"]["code"],
        json!("token_not_authorized"),
        "{tl_err}"
    );
    assert_eq!(
        art_res.0["error"]["data"]["code"],
        json!("token_not_authorized"),
        "{}",
        art_res.0
    );
    assert_eq!((art_res.1.len(), art_res.2), (0, 0));
    assert_eq!(
        tr_err["error"]["data"]["code"],
        json!("token_not_authorized"),
        "{tr_err}"
    );
    assert_eq!(
        save_res.0["error"]["data"]["code"],
        json!("token_not_authorized"),
        "{}",
        save_res.0
    );
    assert_eq!((save_res.1.len(), save_res.2), (0, 0));
    assert_eq!(
        stream_res.0["error"]["data"]["code"],
        json!("token_not_authorized"),
        "{}",
        stream_res.0
    );
    assert_eq!((stream_res.1.len(), stream_res.2), (0, 0));
}
