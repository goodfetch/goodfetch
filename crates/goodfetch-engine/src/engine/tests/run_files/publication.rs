//! Saved-file publication boundary tests for Attached `checkpoint.save_as`
//! and `trace.save_as` (#4917, ADR 0116, ADR 0140).

#[cfg(unix)]
use std::path::{Path, PathBuf};

use goodfetch_counted_work::Row;
use goodfetch_protocol::catalog::{
    Operation, OperationClass, OperationKind, Product, Reach, Stability, schema_of,
};
use goodfetch_protocol::run::RunId;
use goodfetch_test_support::TestEnv;
#[cfg(unix)]
use rstest::rstest;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::super::run::call;
use super::super::{attached_on, engine_with, hello};
use super::hidden_in;
use crate::call_error::CallError;
use crate::composition::{CallContext, Contribution, Handler};
use crate::engine::Engine;
use crate::metrics::Metrics;
#[cfg(unix)]
use crate::run_files::{SaveError, Saving};

const RECORD_TRACE: Operation = Operation {
    name: "test.record_trace",
    description: "Appends one provenance entry to a live Run's trace.",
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

fn collie_engine() -> Engine {
    let contribution = Contribution::new("test-publication-trace").with_handler(Handler::new(
        &RECORD_TRACE,
        |params: Value, context: CallContext| async move {
            let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
            let run = context.runs().live(run_id).await.unwrap();
            run.trace
                .provenance(json!({ "action": "publication_test" }))
                .await
                .unwrap();
            Ok::<Value, CallError>(json!({ "recorded": true }))
        },
    ));
    engine_with(Product::Collie, Some(contribution))
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[cfg(unix)]
struct RestoreMode {
    dir: PathBuf,
}

#[cfg(unix)]
impl Drop for RestoreMode {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700));
    }
}

#[cfg(unix)]
fn is_root(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata(dir).unwrap().uid() == 0
}

/// Starts a Collie Run, takes a Checkpoint and a Run trace copy, finishes the
/// Run, and returns `(checkpoint_location, trace_location)`.
async fn checkpoint_and_trace(client: &mut super::super::Client, run_id: &str) -> (String, String) {
    client.send(&[hello("collie", "0.1")]).await;
    client.next().await;
    call(
        client,
        1,
        "run.start",
        json!({ "run_id": run_id, "settings": { "trace": { "keep": "always" } } }),
    )
    .await;
    call(client, 2, "test.record_trace", json!({ "run_id": run_id })).await;
    let checkpoint = call(client, 3, "run.checkpoint", json!({ "run_id": run_id })).await;
    assert!(checkpoint.get("result").is_some(), "{checkpoint}");
    call(client, 4, "run.finish", json!({ "run_id": run_id })).await;
    let trace = call(client, 5, "run.trace", json!({ "run_id": run_id })).await;
    assert!(trace.get("result").is_some(), "{trace}");
    (
        checkpoint["result"]["location"]
            .as_str()
            .unwrap()
            .to_owned(),
        trace["result"]["trace"]["location"]
            .as_str()
            .unwrap()
            .to_owned(),
    )
}

/// Public Attached `checkpoint.save_as` and `trace.save_as` write whole files
/// into missing parent directories, replace existing destinations, and verify
/// bytes through an independent destination reader.
#[test]
fn attached_checkpoint_and_trace_save_as_handle_absent_existing_and_missing_parents() {
    let env = TestEnv::new();
    let cp_path = env.folder().join("nested/checkpoints/run.ckpt");
    let trace_path = env.folder().join("nested/traces/run.trace");
    std::fs::create_dir_all(trace_path.parent().unwrap()).unwrap();
    std::fs::write(&trace_path, b"earlier trace contents that are longer").unwrap();

    let cp_asked = cp_path.display().to_string();
    let trace_asked = trace_path.display().to_string();

    let (cp_saved, trace_saved) = attached_on(&collie_engine(), &env, |mut client| async move {
        let (cp_loc, trace_loc) = checkpoint_and_trace(&mut client, "pub-basic").await;
        let cp_saved = call(
            &mut client,
            6,
            "checkpoint.save_as",
            json!({ "run_id": "pub-basic", "location": cp_loc, "path": cp_asked }),
        )
        .await;
        let trace_saved = call(
            &mut client,
            7,
            "trace.save_as",
            json!({ "run_id": "pub-basic", "location": trace_loc, "path": trace_asked }),
        )
        .await;
        (cp_saved, trace_saved)
    });

    let cp_bytes = std::fs::read(&cp_path).unwrap();
    let trace_bytes = std::fs::read(&trace_path).unwrap();
    assert_eq!(
        (
            &cp_saved["result"]["written"],
            cp_saved["result"]["size"].as_u64(),
            cp_saved["result"]["digest"].as_str(),
            hidden_in(cp_path.parent().unwrap()),
        ),
        (
            &json!(true),
            Some(u64::try_from(cp_bytes.len()).unwrap()),
            Some(sha256_hex(&cp_bytes).as_str()),
            Vec::<String>::new(),
        ),
        "{cp_saved}"
    );
    assert_eq!(
        (
            &trace_saved["result"]["written"],
            trace_saved["result"]["size"].as_u64(),
            trace_saved["result"]["digest"].as_str(),
            hidden_in(trace_path.parent().unwrap()),
        ),
        (
            &json!(true),
            Some(u64::try_from(trace_bytes.len()).unwrap()),
            Some(sha256_hex(&trace_bytes).as_str()),
            Vec::<String>::new(),
        ),
        "{trace_saved}"
    );
}

/// Public Attached `checkpoint.save_as` preserves `path_not_writable` with
/// reason, OS code, and fix remedy for directory target and non-directory parent.
#[cfg(unix)]
#[rstest]
#[case::directory_target("is_a_directory", "EISDIR", true)]
#[case::non_directory_parent("not_a_directory", "ENOTDIR", false)]
fn attached_checkpoint_save_as_refuses_bad_paths_with_remedy(
    #[case] expected_reason: &str,
    #[case] expected_os_code: &str,
    #[case] is_dir_target: bool,
) {
    let env = TestEnv::new();
    let target = if is_dir_target {
        let dir = env.folder().join("as-dir.ckpt");
        std::fs::create_dir_all(&dir).unwrap();
        dir
    } else {
        let parent_file = env.folder().join("not-a-dir");
        std::fs::write(&parent_file, b"occupied").unwrap();
        parent_file.join("out.ckpt")
    };
    let asked = target.display().to_string();
    let given = asked.clone();

    let failed = attached_on(&collie_engine(), &env, |mut client| async move {
        let (cp_loc, _) = checkpoint_and_trace(&mut client, "pub-bad-path").await;
        call(
            &mut client,
            6,
            "checkpoint.save_as",
            json!({ "run_id": "pub-bad-path", "location": cp_loc, "path": given }),
        )
        .await
    });

    let data = &failed["error"]["data"];
    assert_eq!(
        (
            &data["code"],
            &data["retryable"],
            &data["reason"],
            &data["os_code"],
            &data["path"],
        ),
        (
            &json!("path_not_writable"),
            &json!(false),
            &json!(expected_reason),
            &json!(expected_os_code),
            &json!(asked),
        ),
        "{failed}"
    );
    assert!(
        data["fix"].as_str().is_some_and(|fix| !fix.is_empty()),
        "path_not_writable must carry a remedy fix: {failed}"
    );
}

/// On Unix, when the destination directory allows creating and renaming files
/// (`0o300`) but refuses `open(dir, O_RDONLY)` (`EACCES`), Attached
/// `checkpoint.save_as` and `trace.save_as` have already installed the new
/// file and MUST report nonretryable `file_write_failed` with `side: "program"`,
/// `reason: "permission_denied"`, `os_code: "EACCES"`, `replaced: true`,
/// `durability: "uncertain"`, and NEVER `path_not_writable` or rollback.
#[cfg(unix)]
#[rstest]
#[case::checkpoint_save_as("checkpoint.save_as")]
#[case::trace_save_as("trace.save_as")]
fn attached_post_install_dir_open_eacces_reports_replaced_uncertain_durability(
    #[case] method: &str,
) {
    use std::os::unix::fs::PermissionsExt as _;

    let env = TestEnv::new();
    if is_root(env.folder()) {
        return;
    }
    let dir = env.folder().join("write-only-dir");
    std::fs::create_dir(&dir).unwrap();
    let dest = dir.join("saved.bin");
    std::fs::write(&dest, b"prior contents before replacement").unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o300)).unwrap();
    let guard = RestoreMode { dir: dir.clone() };

    let asked = dest.display().to_string();
    let given = asked.clone();
    let method_owned = method.to_owned();

    let (failed, source_bytes) = attached_on(&collie_engine(), &env, |mut client| async move {
        let (cp_loc, trace_loc) = checkpoint_and_trace(&mut client, "pub-eacces").await;
        let loc = if method_owned == "checkpoint.save_as" {
            cp_loc
        } else {
            trace_loc
        };
        let source_bytes = std::fs::read(&loc).unwrap();
        let failed = call(
            &mut client,
            6,
            &method_owned,
            json!({ "run_id": "pub-eacces", "location": loc, "path": given }),
        )
        .await;
        (failed, source_bytes)
    });

    drop(guard);

    let data = &failed["error"]["data"];
    let message = failed["error"]["message"].as_str().unwrap_or("");
    assert_eq!(
        (
            &data["code"],
            &data["retryable"],
            &data["side"],
            &data["reason"],
            &data["os_code"],
            &data["path"],
            &data["replaced"],
            &data["durability"],
        ),
        (
            &json!("file_write_failed"),
            &json!(false),
            &json!("program"),
            &json!("permission_denied"),
            &json!("EACCES"),
            &json!(asked),
            &json!(true),
            &json!("uncertain"),
        ),
        "{failed}"
    );
    assert!(
        !message.contains("holds what it held before"),
        "post-install failure must not claim prior bytes survived: {message}"
    );
    assert_eq!(
        std::fs::read(&dest).unwrap(),
        source_bytes,
        "independent reader must observe installed bytes"
    );
    assert_eq!(hidden_in(&dir), Vec::<String>::new());
}

/// Pre-install rename failure leaves prior bytes intact and cleans up its
/// partial sibling; post-install dir-open failure leaves an intervening writer's
/// replacement untouched without rollback or retry.
#[cfg(unix)]
#[test]
fn saving_preserves_prior_on_rename_failure_and_intervening_writer_after_install() {
    use std::os::unix::fs::PermissionsExt as _;

    let env = TestEnv::new();
    // 1. Pre-install rename failure (directory created at target before finish)
    let rename_dir = env.folder().join("rename-fail");
    std::fs::create_dir(&rename_dir).unwrap();
    let target = rename_dir.join("out.bin");
    let mut saving = Saving::create(&target).unwrap();
    saving.write(b"new-bytes").unwrap();
    std::fs::create_dir(&target).unwrap();
    let err = saving.finish().unwrap_err();
    assert!(
        matches!(
            err,
            SaveError::Path {
                reason: "is_a_directory",
                ..
            }
        ),
        "{err:?}"
    );
    assert_eq!(hidden_in(&rename_dir), Vec::<String>::new());

    // 2. Intervening writer after install with post-install dir-open failure
    if is_root(env.folder()) {
        return;
    }
    let dir = env.folder().join("race-dir");
    std::fs::create_dir(&dir).unwrap();
    let dest = dir.join("shared.bin");
    std::fs::write(&dest, b"initial").unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o300)).unwrap();
    let guard = RestoreMode { dir: dir.clone() };

    let mut writer_a = Saving::create(&dest).unwrap();
    writer_a.write(b"writer-A").unwrap();
    let err_a = writer_a.finish().unwrap_err();
    assert!(
        matches!(
            err_a,
            SaveError::ReplacedDurabilityUncertain {
                reason: "permission_denied",
                os_code: Some("EACCES"),
                ..
            }
        ),
        "{err_a:?}"
    );
    assert_eq!(std::fs::read(&dest).unwrap(), b"writer-A");

    // Another writer replaces the file before caller inspects it; Writer A never
    // rolled back and Writer B's bytes stand untouched.
    let mut writer_b = Saving::create(&dest).unwrap();
    writer_b.write(b"writer-B").unwrap();
    let _ = writer_b.finish();
    drop(guard);
    assert_eq!(std::fs::read(&dest).unwrap(), b"writer-B");
    assert_eq!(hidden_in(&dir), Vec::<String>::new());
}

/// Quality register check on `E1` across three credited Daemon saves
/// (`checkpoint.save_as` returning `written: false` via `$/credit` + `$/chunk`)
/// and three disabled control calls (`engine.info`): `E1.encodes <= 1`,
/// `E1.decodes <= 1`, `E1.deep_copies == 0`, `E1.store_reads == 0` per message.
#[test]
fn daemon_credited_saves_preserve_e1_counted_work_limits() {
    let env = TestEnv::new();
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let engine = collie_engine().with_metrics(metrics);

    let (save_deltas, control_deltas) =
        super::super::layout::per_install_on(&engine, &env, |mut talk| {
            let work = work.clone();
            async move {
                talk.ok(1, "run.start", json!({ "run_id": "daemon-e1" }))
                    .await;
                let cp = talk
                    .ok(2, "run.checkpoint", json!({ "run_id": "daemon-e1" }))
                    .await;
                let cp_loc = cp["location"].as_str().unwrap().to_owned();

                let mut save_deltas = Vec::new();
                for idx in 0..3 {
                    let call_id = 10 + i64::from(idx);
                    let before = (
                        work.read(Row::MessageEncodes),
                        work.read(Row::MessageDecodes),
                        work.read(Row::MessageDeepCopies),
                        work.read(Row::MessageStoreReads),
                    );
                    let client = talk.client();
                    client
                        .send(&[
                            json!({
                                "jsonrpc": "2.0",
                                "id": call_id,
                                "method": "checkpoint.save_as",
                                "params": { "run_id": "daemon-e1", "location": cp_loc },
                            }),
                            json!({
                                "jsonrpc": "2.0",
                                "method": "$/credit",
                                "params": { "id": call_id, "credits": 16 },
                            }),
                        ])
                        .await;
                    let mut messages_dispatched: u64 = 2;
                    let mut chunks = 0_u64;
                    let reply = loop {
                        let msg = client.next().await.unwrap();
                        if msg.get("method").and_then(Value::as_str) == Some("$/chunk") {
                            chunks += 1;
                            client
                                .send(&[json!({
                                    "jsonrpc": "2.0",
                                    "method": "$/credit",
                                    "params": { "id": call_id, "credits": 1 },
                                })])
                                .await;
                            messages_dispatched += 1;
                            continue;
                        }
                        if msg.get("id").and_then(Value::as_i64) == Some(call_id) {
                            break msg;
                        }
                    };
                    assert_eq!(reply["result"]["written"], json!(false), "{reply}");
                    assert!(chunks >= 1, "expected credited chunks from Daemon");
                    save_deltas.push((
                        messages_dispatched,
                        chunks,
                        work.read(Row::MessageEncodes) - before.0,
                        work.read(Row::MessageDecodes) - before.1,
                        work.read(Row::MessageDeepCopies) - before.2,
                        work.read(Row::MessageStoreReads) - before.3,
                    ));
                }

                let mut control_deltas = Vec::new();
                for idx in 0..3 {
                    let before = (
                        work.read(Row::MessageEncodes),
                        work.read(Row::MessageDecodes),
                        work.read(Row::MessageDeepCopies),
                        work.read(Row::MessageStoreReads),
                    );
                    let reply = talk
                        .reply(
                            20 + i64::from(idx),
                            "engine.info",
                            Value::Object(serde_json::Map::default()),
                        )
                        .await;
                    assert!(reply.get("result").is_some(), "{reply}");
                    control_deltas.push((
                        1_u64,
                        0_u64,
                        work.read(Row::MessageEncodes) - before.0,
                        work.read(Row::MessageDecodes) - before.1,
                        work.read(Row::MessageDeepCopies) - before.2,
                        work.read(Row::MessageStoreReads) - before.3,
                    ));
                }
                (save_deltas, control_deltas)
            }
        });

    for (dispatched, chunks, encodes, decodes, deep_copies, store_reads) in
        save_deltas.iter().chain(&control_deltas)
    {
        // Outgoing frames: 1 reply + `chunks` notifications (`<= 1` encode each).
        assert!(
            *encodes <= 1 + *chunks,
            "E1.encodes exceeded 1/frame: {save_deltas:?} / {control_deltas:?}"
        );
        // Incoming frames: request + `$/credit` notifications (`<= 1` decode each).
        assert!(
            *decodes <= *dispatched,
            "E1.decodes exceeded 1/frame: {save_deltas:?} / {control_deltas:?}"
        );
        assert_eq!(
            *deep_copies, 0,
            "E1.deep_copies exceeded 0: {save_deltas:?} / {control_deltas:?}"
        );
        assert_eq!(
            *store_reads, 0,
            "E1.store_reads exceeded 0: {save_deltas:?} / {control_deltas:?}"
        );
    }
}

/// Quality register check on `E1` across three public Attached saves and three
/// disabled control calls (`engine.info`): `E1.encodes <= 1`, `E1.decodes <= 1`,
/// `E1.deep_copies == 0`, `E1.store_reads == 0` per dispatched message.
#[test]
fn attached_saves_preserve_e1_counted_work_limits() {
    let env = TestEnv::new();
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let engine = collie_engine().with_metrics(metrics);
    let paths: Vec<String> = (0..3)
        .map(|i| {
            env.folder()
                .join(format!("e1-{i}.ckpt"))
                .display()
                .to_string()
        })
        .collect();

    let (save_deltas, control_deltas) = attached_on(&engine, &env, |mut client| {
        let work = work.clone();
        async move {
            let (cp_loc, _) = checkpoint_and_trace(&mut client, "pub-e1").await;

            let mut save_deltas = Vec::new();
            for (idx, path) in paths.into_iter().enumerate() {
                let before = (
                    work.read(Row::MessageEncodes),
                    work.read(Row::MessageDecodes),
                    work.read(Row::MessageDeepCopies),
                    work.read(Row::MessageStoreReads),
                );
                let reply = call(
                    &mut client,
                    10 + i64::try_from(idx).unwrap(),
                    "checkpoint.save_as",
                    json!({ "run_id": "pub-e1", "location": cp_loc, "path": path }),
                )
                .await;
                assert!(reply.get("result").is_some(), "{reply}");
                save_deltas.push((
                    work.read(Row::MessageEncodes) - before.0,
                    work.read(Row::MessageDecodes) - before.1,
                    work.read(Row::MessageDeepCopies) - before.2,
                    work.read(Row::MessageStoreReads) - before.3,
                ));
            }

            let mut control_deltas = Vec::new();
            for idx in 0..3 {
                let before = (
                    work.read(Row::MessageEncodes),
                    work.read(Row::MessageDecodes),
                    work.read(Row::MessageDeepCopies),
                    work.read(Row::MessageStoreReads),
                );
                let reply = call(
                    &mut client,
                    20 + i64::from(idx),
                    "engine.info",
                    Value::Object(serde_json::Map::default()),
                )
                .await;
                assert!(reply.get("result").is_some(), "{reply}");
                control_deltas.push((
                    work.read(Row::MessageEncodes) - before.0,
                    work.read(Row::MessageDecodes) - before.1,
                    work.read(Row::MessageDeepCopies) - before.2,
                    work.read(Row::MessageStoreReads) - before.3,
                ));
            }
            (save_deltas, control_deltas)
        }
    });

    for (encodes, decodes, deep_copies, store_reads) in save_deltas.iter().chain(&control_deltas) {
        assert!(
            *encodes <= 1,
            "E1.encodes exceeded 1: {save_deltas:?} / {control_deltas:?}"
        );
        assert!(
            *decodes <= 1,
            "E1.decodes exceeded 1: {save_deltas:?} / {control_deltas:?}"
        );
        assert_eq!(
            *deep_copies, 0,
            "E1.deep_copies exceeded 0: {save_deltas:?} / {control_deltas:?}"
        );
        assert_eq!(
            *store_reads, 0,
            "E1.store_reads exceeded 0: {save_deltas:?} / {control_deltas:?}"
        );
    }
}

/// Real engine test (#4921 AC 3): an explicit credited `checkpoint.save_as`
/// preserves SHA-256 digest verification (#4798), and once the retained source
/// file is removed, an explicit re-request is refused without touching the
/// destination or leaving partials.
#[test]
fn real_daemon_explicit_rerequest_verifies_digest_and_refuses_removed_source() {
    let env = TestEnv::new();
    let engine = collie_engine();
    let dest = env.folder().join("saved-cp.sqlite");
    let (first_bytes, first_digest, second_err) =
        super::super::layout::per_install_on(&engine, &env, |mut talk| {
            let dest = dest.clone();
            async move {
                talk.ok(1, "run.start", json!({ "run_id": "daemon-rerequest-4921" }))
                    .await;
                let cp = talk
                    .ok(
                        2,
                        "run.checkpoint",
                        json!({ "run_id": "daemon-rerequest-4921" }),
                    )
                    .await;
                let cp_loc = cp["location"].as_str().unwrap().to_owned();
                let cp_digest = cp["digest"].as_str().unwrap().to_owned();

                // 1. Explicit credited save collects chunks and matches reported SHA-256.
                let client = talk.client();
                client
                    .send(&[
                        json!({
                            "jsonrpc": "2.0",
                            "id": 10,
                            "method": "checkpoint.save_as",
                            "params": { "run_id": "daemon-rerequest-4921", "location": cp_loc },
                        }),
                        json!({
                            "jsonrpc": "2.0",
                            "method": "$/credit",
                            "params": { "id": 10, "credits": 16 },
                        }),
                    ])
                    .await;
                let mut collected = Vec::new();
                let reply = loop {
                    let msg = client.next().await.unwrap();
                    if msg.get("method").and_then(Value::as_str) == Some("$/chunk") {
                        let b64 = msg["params"]["data"].as_str().unwrap();
                        collected.extend(data_encoding::BASE64.decode(b64.as_bytes()).unwrap());
                        client
                            .send(&[json!({
                                "jsonrpc": "2.0",
                                "method": "$/credit",
                                "params": { "id": 10, "credits": 1 },
                            })])
                            .await;
                        continue;
                    }
                    if msg.get("id").and_then(Value::as_i64) == Some(10) {
                        break msg;
                    }
                };
                assert_eq!(reply["result"]["written"], json!(false), "{reply}");
                assert_eq!(reply["result"]["digest"], json!(cp_digest));
                std::fs::write(&dest, &collected).unwrap();

                // 2. Remove the retained source file, then issue an explicit second request.
                std::fs::remove_file(&cp_loc).unwrap();
                client
                    .send(&[
                        json!({
                            "jsonrpc": "2.0",
                            "id": 11,
                            "method": "checkpoint.save_as",
                            "params": { "run_id": "daemon-rerequest-4921", "location": cp_loc },
                        }),
                        json!({
                            "jsonrpc": "2.0",
                            "method": "$/credit",
                            "params": { "id": 11, "credits": 16 },
                        }),
                    ])
                    .await;
                let second_reply = loop {
                    let msg = client.next().await.unwrap();
                    if msg.get("id").and_then(Value::as_i64) == Some(11) {
                        break msg;
                    }
                };
                (collected, cp_digest, second_reply)
            }
        });

    assert_eq!(sha256_hex(&first_bytes), first_digest);
    assert!(
        second_err.get("error").is_some(),
        "expected refusal after source removal, got {second_err}"
    );
    assert_eq!(std::fs::read(&dest).unwrap(), first_bytes);
    assert_eq!(hidden_in(env.folder()), Vec::<String>::new());
}
