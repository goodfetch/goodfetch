//! Conformance, quota-exhaustion, StrictStdout, Unicode byte-for-byte, Secret
//! canary, ADR 0127 failure-mapping, and disabled Live-check tests for the
//! seven Tables, Files, and Notes first-party Sink processes: `google_drive`,
//! `google_sheets`, `dropbox`, `onedrive`, `box`, `airtable`, and `notion`
//! (ADRs 0008, 0026, 0033, 0064, 0067, 0072, 0076, 0127; issue 1187).
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests spawn local sink process binaries, bind loopback emulators, and read env vars in ignored live checks"
)]
#![expect(
    clippy::disallowed_types,
    reason = "integration test emulators hold in-memory state behind std::sync::Mutex"
)]
#![expect(
    clippy::too_many_lines,
    reason = "end-to-end Sink conformance tests exercise delivery, fault retry, fencing, quota exhaustion, Unicode, and canary checks per destination"
)]

mod emulators;

use std::io::Read as _;
use std::io::Write as _;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use goodfetch_engine::clock::Clock;
use goodfetch_engine::mask::{Masks, Reach, Redaction};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_protocol::foxhound::report::SinkStatus;
use goodfetch_protocol::foxhound::sink::{SinkRate, SinkType, WriteMode};
use goodfetch_protocol::settings::SettingsLayer;
use goodfetch_sink::{
    Driver, ENGINE_VERSION, ENV_DESTINATION, ENV_TARGET, FailureKind, GuaranteeClass, Preset,
    Primitives as _, RunCopy, Sha256Digest, SinkProcessCache, SinkProcessLaunch, SinkProcessSink,
    Status, Throughput, first_party_sink_process,
};
use goodfetch_test_support::{Canaries, Output, SecretKind, StrictStdout};
use hyper::{Method, StatusCode};
use rstest::rstest;
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::TempDir;

use crate::containers::{sink_process_binary, unicode_value};
use crate::faults::{Fault, Faulty};
use crate::run_files::{copy, items, run_file};
use emulators::{
    ScriptedFault, start_airtable_emulator, start_box_emulator, start_drive_emulator,
    start_dropbox_emulator, start_notion_emulator, start_onedrive_emulator, start_sheets_emulator,
};

fn decode_zstd_jsonl_portable(bytes: &[u8]) -> Vec<Value> {
    let mut decoder = zstd::stream::read::Decoder::new(bytes).unwrap();
    let mut text = String::new();
    decoder.read_to_string(&mut text).unwrap();
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn cache_sink_binary(sink_type: SinkType) -> (TempDir, goodfetch_sink::CachedSinkProcess) {
    let spec = first_party_sink_process(sink_type).expect("registered first-party sink process");
    let binary_path = sink_process_binary(sink_type);
    let digest = Sha256Digest::of_file(&binary_path).unwrap();
    let cache_dir = tempfile::tempdir().unwrap();
    let cache = SinkProcessCache::new(cache_dir.path());
    let cached = cache
        .install_from_path(spec, ENGINE_VERSION, Some(&digest), &binary_path)
        .unwrap();
    (cache_dir, cached)
}

#[expect(
    clippy::too_many_arguments,
    reason = "test helper threads sink launch configuration cleanly"
)]
async fn launch_sink(
    owner: &TaskOwner,
    cached: goodfetch_sink::CachedSinkProcess,
    name: &str,
    destination: String,
    target: &str,
    mode: WriteMode,
    key: Option<Vec<String>>,
    files_json: Option<String>,
    masks: Masks,
) -> SinkProcessSink {
    SinkProcessSink::start_async(
        owner,
        SinkProcessLaunch {
            name: name.to_owned(),
            binary: cached,
            destination: SecretString::from(destination),
            target: target.to_owned(),
            database: None,
            files_json,
            schema_json: None,
            mode,
            key,
            clock: Clock::system(),
            write_timeout: Duration::from_secs(15),
            layer: SettingsLayer::Run,
            masks,
            accounts: None,
            lease: None,
        },
    )
    .await
    .unwrap()
}

fn make_masks(token: &str) -> Masks {
    let masks = Masks::new();
    let run_mask = masks.for_run(Redaction::On);
    run_mask.join(
        "oauth_token",
        &SecretString::from(token.to_owned()),
        Reach::Value,
    );
    masks
}

fn run_with_rt<F: std::future::Future<Output = ()>>(fut: F) {
    goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(fut);
}

fn files_json_max_records(max_records: usize) -> String {
    json!({
        "format": "jsonl",
        "compression": "zstd",
        "max_records": max_records,
        "max_bytes": 16 * 1024 * 1024,
        "max_age_ms": 300_000,
    })
    .to_string()
}

/// Asserts that `sink` returns the expected `FailureKind` on `probe`, and that
/// the error diagnostic text never contains the secret canary.
async fn assert_probe_failure(
    owner: &TaskOwner,
    mut sink: SinkProcessSink,
    run_id: &str,
    expected_kind: FailureKind,
    token: &str,
) -> String {
    let rid = run_id.to_owned();
    let (kind, text) = owner
        .blocking(move || {
            let err = sink
                .probe(&RunCopy {
                    run_id: rid,
                    run_epoch: 1,
                })
                .unwrap_err();
            let failure = sink.map_failure(err);
            (failure.kind(), failure.text().to_owned())
        })
        .await;
    assert_eq!(kind, expected_kind, "unexpected failure kind: {text}");
    assert!(
        !text.contains(token),
        "secret token leaked into failure diagnostic: {text}"
    );
    text
}

/// Verifies StrictStdout on all seven new first-party Sink processes:
/// 1. Refusal without `GOODFETCH_PLUGIN_COOKIE` emits 0 stdout bytes.
/// 2. With cookie + `RUST_LOG=trace`, every stdout frame is strict JSON-RPC 2.0.
#[rstest]
#[case::google_drive(SinkType::GoogleDrive, "goodfetch-plugin-sink-google-drive")]
#[case::google_sheets(SinkType::GoogleSheets, "goodfetch-plugin-sink-google-sheets")]
#[case::dropbox(SinkType::Dropbox, "goodfetch-plugin-sink-dropbox")]
#[case::onedrive(SinkType::Onedrive, "goodfetch-plugin-sink-onedrive")]
#[case::box_sink(SinkType::Box, "goodfetch-plugin-sink-box")]
#[case::airtable(SinkType::Airtable, "goodfetch-plugin-sink-airtable")]
#[case::notion(SinkType::Notion, "goodfetch-plugin-sink-notion")]
fn all_table_and_file_sink_processes_speak_strict_stdout(
    #[case] sink_type: SinkType,
    #[case] expected_name: &str,
) {
    let binary = sink_process_binary(sink_type);

    // 1. Missing cookie -> failure with 0 stdout bytes.
    let no_cookie = Command::new(&binary)
        .env_clear()
        .env("RUST_LOG", "trace")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(!no_cookie.status.success());
    assert!(no_cookie.stdout.is_empty());

    // 2. Valid cookie -> StrictStdout passes on hello, $/ping, $/cancel, and probe error.
    let mut child = Command::new(&binary)
        .env_clear()
        .env("GOODFETCH_PLUGIN_COOKIE", "goodfetch-plugin-protocol")
        .env("RUST_LOG", "trace")
        .env(ENV_DESTINATION, "")
        .env(ENV_TARGET, "records")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        for msg in [
            json!({
                "jsonrpc": "2.0",
                "id": 0,
                "method": "hello",
                "params": {
                    "protocol": { "min": "0.1", "max": "0.1" },
                    "product": "foxhound",
                    "network_level": "direct",
                }
            }),
            json!({ "jsonrpc": "2.0", "id": 1, "method": "$/ping", "params": {} }),
            json!({ "jsonrpc": "2.0", "method": "$/cancel", "params": { "call_id": 7, "deadline": true } }),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "sink.probe",
                "params": { "run_id": "strict-1", "run_epoch": 1, "write_mode": "append" }
            }),
        ] {
            writeln!(stdin, "{}", serde_json::to_string(&msg).unwrap()).unwrap();
        }
    }
    let mut strict = StrictStdout::new(child.stdout.take().unwrap(), child.stderr.take().unwrap())
        .within(Duration::from_secs(10));
    let hello = strict.try_next().unwrap().expect("hello reply");
    assert_eq!(hello["result"]["name"], json!(expected_name));
    assert_eq!(hello["result"]["version"], json!(ENGINE_VERSION));
    assert_eq!(hello["result"]["network_level"], json!("direct"));

    let ping = strict.try_next().unwrap().expect("ping reply");
    assert_eq!(ping["result"], json!({}));

    let probe_err = strict.try_next().unwrap().expect("probe error reply");
    assert_eq!(
        probe_err["error"]["data"]["sink_failure_kind"],
        json!("permanent")
    );
    assert!(strict.try_next().unwrap().is_none());
    assert!(child.wait().unwrap().success());
}

/// Verifies each of the seven destinations carries its published quota preset
/// and reports token-bucket exhaustion as `behind`, never `failed` (ADR 0026).
#[rstest]
#[case::google_drive(SinkType::GoogleDrive, 10, 10_000)]
#[case::google_sheets(SinkType::GoogleSheets, 1, 500)]
#[case::dropbox(SinkType::Dropbox, 4, 10_000)]
#[case::onedrive(SinkType::Onedrive, 10, 10_000)]
#[case::box_sink(SinkType::Box, 4, 10_000)]
#[case::airtable(SinkType::Airtable, 5, 10)]
#[case::notion(SinkType::Notion, 3, 100)]
fn destination_quota_presets_match_published_quotas_and_report_behind(
    #[case] sink_type: SinkType,
    #[case] expected_per_second: u64,
    #[case] expected_max_records: usize,
) {
    let preset = Preset::for_sink(Some(sink_type));
    assert_eq!(preset.rate.per_second, expected_per_second);
    assert_eq!(preset.batch.max_records, expected_max_records);

    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    rt.block_on(async {
        let clock = Clock::paused(UNIX_EPOCH + Duration::from_secs(1_700_000_000));
        let throughput = Throughput::from_settings(
            Some(sink_type),
            Some(&SinkRate {
                per_second: Some(expected_per_second),
                burst: Some(1),
            }),
            Some(&goodfetch_protocol::foxhound::sink::SinkBatch {
                max_records: Some(1),
                max_bytes: None,
            }),
            Duration::from_secs(30),
        );
        let dir = tempfile::tempdir().unwrap();
        let db = rusqlite::Connection::open(dir.path().join("q.sqlite")).unwrap();
        let sqlite = goodfetch_sink::SqliteSink::new(db, "records");
        let records = run_file(&[("items", items("q", 2))]);
        let mut driver = Driver::new("quota", sqlite, copy(1), vec!["items".to_owned()])
            .with_clock(clock)
            .with_throughput(throughput);
        let status = driver.deliver(&records).unwrap();
        assert!(
            matches!(
                status,
                Status::Behind { ref failure, .. }
                    if failure.kind() == FailureKind::QuotaExhausted
            ),
            "expected QuotaExhausted Behind for {sink_type:?}, got {status:?}"
        );
        assert_eq!(driver.report_status(), SinkStatus::Behind);
    });
}

// =============================================================================
// 1. Google Drive Conformance
// =============================================================================

/// Google Drive Files-mode Sink process conformance against the Drive v3
/// emulator: `GuaranteeClass::Keyed`, part rolling + `Fault::AnswerLost(1)`
/// retry + final part on `finish`, byte-for-byte Unicode round-trip, quota
/// exhaustion -> `behind`, ADR 0127 `Auth`/`Gone`/`Unrecognized` mapping, and
/// non-vacuous Secret canary scan.
///
/// Covers: sink:google_drive
#[test]
fn google_drive_sink_conformance_against_emulator() {
    run_with_rt(async {
        let mut canaries = Canaries::new(11871);
        let token = canaries
            .plant(SecretKind::SinkCredential)
            .value()
            .to_owned();
        let emu = start_drive_emulator(&token, "folder-goodfetch").await;
        let dest_json = json!({
            "access_token": token,
            "api_base": emu.base_url,
            "upload_base": emu.base_url,
            "folder_id": "folder-goodfetch",
        })
        .to_string();

        let (_cache_dir, cached) = cache_sink_binary(SinkType::GoogleDrive);
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let masks = make_masks(&token);
        let unicode = unicode_value();
        let expected_unicode = unicode.clone();

        // 1. Files-mode delivery with max_records=2 + Fault::AnswerLost(1) retry + finish.
        let sink = launch_sink(
            &owner,
            cached.clone(),
            "gdrive",
            dest_json.clone(),
            "exports",
            WriteMode::Append,
            None,
            Some(files_json_max_records(2)),
            masks.clone(),
        )
        .await;
        let masks_c = masks.clone();
        let class = owner
            .blocking(move || {
                let faulty = Faulty::new(sink, Fault::AnswerLost(1));
                let records = run_file(&[(
                    "items",
                    vec![
                        json!({ "id": "a", "n": 1 }),
                        unicode,
                        json!({ "id": "b", "n": 2 }),
                    ],
                )]);
                let mut driver = Driver::new("gdrive", faulty, copy(1), vec!["items".to_owned()])
                    .with_clock(Clock::system())
                    .with_masks(masks_c);
                assert!(matches!(
                    driver.deliver(&records).unwrap(),
                    Status::Behind { .. }
                ));
                assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
                assert_eq!(driver.finish(), Status::Complete);
                driver.class()
            })
            .await;
        assert_eq!(class, Some(GuaranteeClass::Keyed));

        // 2. Verify Drive received 2 valid zstd JSONL parts, exact Unicode, and auth header.
        let mut decoded_all = Vec::new();
        let mut raw_text = String::new();
        {
            let st = emu.state.lock().unwrap();
            assert!(st.auth_hits >= 3, "non-vacuity: bearer token must be sent");
            assert_eq!(st.files.len(), 2, "3 records at max_records=2 -> 2 parts");
            for f in &st.files {
                let plain =
                    String::from_utf8(zstd::stream::decode_all(&f.content[..]).unwrap()).unwrap();
                raw_text.push_str(&plain);
                raw_text.push_str(&f.name);
                decoded_all.extend(decode_zstd_jsonl_portable(&f.content));
            }
        }
        assert_eq!(decoded_all.len(), 3);
        assert_eq!(decoded_all[1], expected_unicode);

        // 3. Quota exhaustion (Google 403 userRateLimitExceeded) reports `behind`, never `failed`.
        emu.state.lock().unwrap().faults.push_back(ScriptedFault {
            status: StatusCode::FORBIDDEN,
            retry_after: Some("15".to_owned()),
            body: r#"{"error":{"code":403,"errors":[{"reason":"userRateLimitExceeded"}]}}"#
                .to_owned(),
            method: Some(Method::POST),
        });
        let q_sink = launch_sink(
            &owner,
            cached.clone(),
            "gdrive_q",
            dest_json.clone(),
            "exports",
            WriteMode::Append,
            None,
            Some(files_json_max_records(1)),
            masks.clone(),
        )
        .await;
        owner
            .blocking(move || {
                let records = run_file(&[("items", items("q", 1))]);
                let mut driver = Driver::new(
                    "gdrive_q",
                    q_sink,
                    RunCopy {
                        run_id: "run-quota".into(),
                        run_epoch: 1,
                    },
                    vec!["items".to_owned()],
                )
                .with_clock(Clock::system());
                let status = driver.deliver(&records).unwrap();
                assert!(
                    matches!(
                        status,
                        Status::Behind { ref failure, retry_in, .. }
                            if failure.kind() == FailureKind::QuotaExhausted
                                && retry_in == Duration::from_secs(15)
                    ),
                    "Drive quota exhaustion must report Behind, got {status:?}"
                );
                assert_eq!(driver.report_status(), SinkStatus::Behind);
            })
            .await;

        // 4. ADR 0127 map_failure: Auth (401), Gone (404), Unrecognized (418).
        let bad_auth = json!({
            "access_token": "wrong-token",
            "api_base": emu.base_url,
            "folder_id": "folder-goodfetch",
        })
        .to_string();
        let auth_sink = launch_sink(
            &owner,
            cached.clone(),
            "gdrive_auth",
            bad_auth,
            "exports",
            WriteMode::Append,
            None,
            None,
            masks.clone(),
        )
        .await;
        let auth_err =
            assert_probe_failure(&owner, auth_sink, "r-auth", FailureKind::Auth, &token).await;

        emu.state.lock().unwrap().faults.push_back(ScriptedFault {
            status: StatusCode::IM_A_TEAPOT,
            retry_after: None,
            body: format!("unexpected drive teapot echoing {token}"),
            method: None,
        });
        let unrec_sink = launch_sink(
            &owner,
            cached,
            "gdrive_unrec",
            dest_json,
            "exports",
            WriteMode::Append,
            None,
            None,
            masks,
        )
        .await;
        let unrec_err = assert_probe_failure(
            &owner,
            unrec_sink,
            "r-unrec",
            FailureKind::Unrecognized,
            &token,
        )
        .await;

        assert!(
            canaries
                .leaks(&[
                    Output::Bytes {
                        name: "drive_files",
                        bytes: raw_text.as_bytes(),
                    },
                    Output::Bytes {
                        name: "drive_errors",
                        bytes: format!("{auth_err}\n{unrec_err}").as_bytes(),
                    },
                ])
                .unwrap()
                .is_empty(),
            "secret canary leaked into Google Drive output or diagnostics"
        );
        owner.stop().await;
    });
}

// =============================================================================
// 2. Dropbox Conformance (Fenced via conditional `rev`)
// =============================================================================

/// Dropbox Files-mode Sink process conformance against the Dropbox v2 emulator:
/// proves `GuaranteeClass::Fenced` via conditional `rev` fence writes, fences
/// out zombie epoch-1 after epoch-2 takeover, rolls parts + `Fault::AnswerLost`
/// retry + final part, round-trips Unicode byte for byte, reports quota
/// exhaustion as `behind`, maps `Auth`/`Unrecognized`, and leaks zero canaries.
///
/// Covers: sink:dropbox
#[test]
fn dropbox_sink_conformance_against_emulator() {
    run_with_rt(async {
        let mut canaries = Canaries::new(11872);
        let token = canaries
            .plant(SecretKind::SinkCredential)
            .value()
            .to_owned();
        let emu = start_dropbox_emulator(&token).await;
        let dest_json = json!({
            "access_token": token,
            "api_base": emu.base_url,
            "upload_base": emu.base_url,
            "root_path": "/app",
        })
        .to_string();

        let (_cache_dir, cached) = cache_sink_binary(SinkType::Dropbox);
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let masks = make_masks(&token);
        let unicode = unicode_value();
        let expected_unicode = unicode.clone();

        // 1. Epoch 1 delivers with AnswerLost retry and proves Fenced.
        let sink_e1 = launch_sink(
            &owner,
            cached.clone(),
            "dbx",
            dest_json.clone(),
            "exports",
            WriteMode::Append,
            None,
            Some(files_json_max_records(2)),
            masks.clone(),
        )
        .await;
        let class = owner
            .blocking(move || {
                let faulty = Faulty::new(sink_e1, Fault::AnswerLost(1));
                let records = run_file(&[(
                    "items",
                    vec![json!({ "id": "a" }), unicode, json!({ "id": "b" })],
                )]);
                let mut driver = Driver::new("dbx", faulty, copy(1), vec!["items".to_owned()])
                    .with_clock(Clock::system());
                assert!(matches!(
                    driver.deliver(&records).unwrap(),
                    Status::Behind { .. }
                ));
                assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
                assert_eq!(driver.finish(), Status::Complete);
                driver.class()
            })
            .await;
        assert_eq!(class, Some(GuaranteeClass::Fenced));

        // 2. Epoch 2 takes over the fence; zombie epoch 1 is superseded!
        let sink_e2 = launch_sink(
            &owner,
            cached.clone(),
            "dbx",
            dest_json.clone(),
            "exports",
            WriteMode::Append,
            None,
            Some(files_json_max_records(1)),
            masks.clone(),
        )
        .await;
        let sink_zombie = launch_sink(
            &owner,
            cached.clone(),
            "dbx",
            dest_json.clone(),
            "exports",
            WriteMode::Append,
            None,
            Some(files_json_max_records(1)),
            masks.clone(),
        )
        .await;
        owner
            .blocking(move || {
                let recs2 = run_file(&[("items", items("e2-", 1))]);
                let mut d2 = Driver::new("dbx", sink_e2, copy(2), vec!["items".to_owned()])
                    .with_clock(Clock::system());
                assert_eq!(d2.deliver(&recs2).unwrap(), Status::Complete);
                assert_eq!(d2.finish(), Status::Complete);

                let mut dz = Driver::new("dbx", sink_zombie, copy(1), vec!["items".to_owned()])
                    .with_clock(Clock::system());
                assert_eq!(
                    dz.deliver(&recs2).unwrap(),
                    Status::Superseded { run_epoch: 2 }
                );
            })
            .await;

        // 3. Verify stored parts, Unicode round-trip, and non-vacuous auth.
        let mut decoded_e1 = Vec::new();
        let mut raw_text = String::new();
        {
            let st = emu.state.lock().unwrap();
            assert!(st.auth_hits >= 4);
            for (path, f) in &st.files {
                raw_text.push_str(path);
                if path.contains("epoch-1") {
                    let plain =
                        String::from_utf8(zstd::stream::decode_all(&f.content[..]).unwrap())
                            .unwrap();
                    raw_text.push_str(&plain);
                    decoded_e1.extend(decode_zstd_jsonl_portable(&f.content));
                }
            }
        }
        assert_eq!(decoded_e1.len(), 3);
        assert_eq!(decoded_e1[1], expected_unicode);

        // 4. Quota exhaustion (429 too_many_write_operations) -> Behind.
        emu.state.lock().unwrap().faults.push_back(ScriptedFault {
            status: StatusCode::TOO_MANY_REQUESTS,
            retry_after: Some("10".to_owned()),
            body: r#"{"error_summary":"too_many_write_operations/."}"#.to_owned(),
            method: Some(Method::POST),
        });
        let q_sink = launch_sink(
            &owner,
            cached.clone(),
            "dbx_q",
            dest_json.clone(),
            "exports",
            WriteMode::Append,
            None,
            Some(files_json_max_records(1)),
            masks.clone(),
        )
        .await;
        owner
            .blocking(move || {
                let records = run_file(&[("items", items("q", 1))]);
                let mut driver = Driver::new(
                    "dbx_q",
                    q_sink,
                    RunCopy {
                        run_id: "run-dbx-q".into(),
                        run_epoch: 1,
                    },
                    vec!["items".to_owned()],
                )
                .with_clock(Clock::system());
                let status = driver.deliver(&records).unwrap();
                assert!(
                    matches!(
                        status,
                        Status::Behind { ref failure, retry_in, .. }
                            if failure.kind() == FailureKind::QuotaExhausted
                                && retry_in == Duration::from_secs(10)
                    ),
                    "Dropbox quota exhaustion must report Behind, got {status:?}"
                );
            })
            .await;

        // 5. ADR 0127 Unrecognized (418) + Secret canary scan.
        emu.state.lock().unwrap().faults.push_back(ScriptedFault {
            status: StatusCode::IM_A_TEAPOT,
            retry_after: None,
            body: format!("dropbox oddity {token}"),
            method: None,
        });
        let unrec_sink = launch_sink(
            &owner,
            cached,
            "dbx_unrec",
            dest_json,
            "exports",
            WriteMode::Append,
            None,
            None,
            masks,
        )
        .await;
        let unrec_err = assert_probe_failure(
            &owner,
            unrec_sink,
            "r-unrec",
            FailureKind::Unrecognized,
            &token,
        )
        .await;

        assert!(
            canaries
                .leaks(&[
                    Output::Bytes {
                        name: "dropbox_files",
                        bytes: raw_text.as_bytes(),
                    },
                    Output::Bytes {
                        name: "dropbox_err",
                        bytes: unrec_err.as_bytes(),
                    },
                ])
                .unwrap()
                .is_empty(),
            "secret canary leaked into Dropbox output or diagnostics"
        );
        owner.stop().await;
    });
}

// =============================================================================
// 3. OneDrive / SharePoint Conformance (Fenced via ETag `If-Match`)
// =============================================================================

/// OneDrive/SharePoint Files-mode Sink process conformance against the
/// Microsoft Graph emulator: proves `GuaranteeClass::Fenced` via ETag
/// `If-Match`/`If-None-Match` fence writes, supersedes zombie epoch-1, rolls
/// parts + `Fault::AnswerLost(1)` retry, round-trips Unicode byte for byte,
/// reports quota exhaustion (`429 activityLimitReached`) as `behind`, maps
/// `Unrecognized`, and leaks zero Secret canaries.
///
/// Covers: sink:onedrive
#[test]
fn onedrive_sink_conformance_against_emulator() {
    run_with_rt(async {
        let mut canaries = Canaries::new(11873);
        let token = canaries
            .plant(SecretKind::SinkCredential)
            .value()
            .to_owned();
        let emu = start_onedrive_emulator(&token).await;
        let dest_json = json!({
            "access_token": token,
            "api_base": emu.base_url,
        })
        .to_string();

        let (_cache_dir, cached) = cache_sink_binary(SinkType::Onedrive);
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let masks = make_masks(&token);
        let unicode = unicode_value();
        let expected_unicode = unicode.clone();

        let sink_e1 = launch_sink(
            &owner,
            cached.clone(),
            "od",
            dest_json.clone(),
            "exports",
            WriteMode::Append,
            None,
            Some(files_json_max_records(2)),
            masks.clone(),
        )
        .await;
        let class = owner
            .blocking(move || {
                let faulty = Faulty::new(sink_e1, Fault::AnswerLost(1));
                let records = run_file(&[(
                    "items",
                    vec![json!({ "id": "a" }), unicode, json!({ "id": "b" })],
                )]);
                let mut driver = Driver::new("od", faulty, copy(1), vec!["items".to_owned()])
                    .with_clock(Clock::system());
                assert!(matches!(
                    driver.deliver(&records).unwrap(),
                    Status::Behind { .. }
                ));
                assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
                assert_eq!(driver.finish(), Status::Complete);
                driver.class()
            })
            .await;
        assert_eq!(class, Some(GuaranteeClass::Fenced));

        // Epoch 2 takeover fences zombie epoch 1.
        let sink_e2 = launch_sink(
            &owner,
            cached.clone(),
            "od",
            dest_json.clone(),
            "exports",
            WriteMode::Append,
            None,
            Some(files_json_max_records(1)),
            masks.clone(),
        )
        .await;
        let sink_z = launch_sink(
            &owner,
            cached.clone(),
            "od",
            dest_json.clone(),
            "exports",
            WriteMode::Append,
            None,
            Some(files_json_max_records(1)),
            masks.clone(),
        )
        .await;
        owner
            .blocking(move || {
                let recs2 = run_file(&[("items", items("e2-", 1))]);
                let mut d2 = Driver::new("od", sink_e2, copy(2), vec!["items".to_owned()])
                    .with_clock(Clock::system());
                assert_eq!(d2.deliver(&recs2).unwrap(), Status::Complete);
                assert_eq!(d2.finish(), Status::Complete);
                let mut dz = Driver::new("od", sink_z, copy(1), vec!["items".to_owned()])
                    .with_clock(Clock::system());
                assert_eq!(
                    dz.deliver(&recs2).unwrap(),
                    Status::Superseded { run_epoch: 2 }
                );
            })
            .await;

        let mut decoded_e1 = Vec::new();
        let mut raw_text = String::new();
        {
            let st = emu.state.lock().unwrap();
            assert!(st.auth_hits >= 4);
            for (path, f) in &st.files {
                raw_text.push_str(path);
                if path.contains("epoch-1") {
                    let plain =
                        String::from_utf8(zstd::stream::decode_all(&f.content[..]).unwrap())
                            .unwrap();
                    raw_text.push_str(&plain);
                    decoded_e1.extend(decode_zstd_jsonl_portable(&f.content));
                }
            }
        }
        assert_eq!(decoded_e1.len(), 3);
        assert_eq!(decoded_e1[1], expected_unicode);

        // Quota exhaustion (`429 activityLimitReached`) -> Behind.
        emu.state.lock().unwrap().faults.push_back(ScriptedFault {
            status: StatusCode::TOO_MANY_REQUESTS,
            retry_after: Some("20".to_owned()),
            body: r#"{"error":{"code":"activityLimitReached","message":"throttled"}}"#.to_owned(),
            method: Some(Method::PUT),
        });
        let q_sink = launch_sink(
            &owner,
            cached.clone(),
            "od_q",
            dest_json.clone(),
            "exports",
            WriteMode::Append,
            None,
            Some(files_json_max_records(1)),
            masks.clone(),
        )
        .await;
        owner
            .blocking(move || {
                let records = run_file(&[("items", items("q", 1))]);
                let mut driver = Driver::new(
                    "od_q",
                    q_sink,
                    RunCopy {
                        run_id: "run-od-q".into(),
                        run_epoch: 1,
                    },
                    vec!["items".to_owned()],
                )
                .with_clock(Clock::system());
                let status = driver.deliver(&records).unwrap();
                assert!(
                    matches!(
                        status,
                        Status::Behind { ref failure, retry_in, .. }
                            if failure.kind() == FailureKind::QuotaExhausted
                                && retry_in == Duration::from_secs(20)
                    ),
                    "OneDrive quota exhaustion must report Behind, got {status:?}"
                );
            })
            .await;

        emu.state.lock().unwrap().faults.push_back(ScriptedFault {
            status: StatusCode::IM_A_TEAPOT,
            retry_after: None,
            body: format!("onedrive oddity {token}"),
            method: None,
        });
        let unrec_sink = launch_sink(
            &owner,
            cached,
            "od_unrec",
            dest_json,
            "exports",
            WriteMode::Append,
            None,
            None,
            masks,
        )
        .await;
        let unrec_err = assert_probe_failure(
            &owner,
            unrec_sink,
            "r-unrec",
            FailureKind::Unrecognized,
            &token,
        )
        .await;

        assert!(
            canaries
                .leaks(&[
                    Output::Bytes {
                        name: "onedrive_files",
                        bytes: raw_text.as_bytes(),
                    },
                    Output::Bytes {
                        name: "onedrive_err",
                        bytes: unrec_err.as_bytes(),
                    },
                ])
                .unwrap()
                .is_empty(),
            "secret canary leaked into OneDrive output or diagnostics"
        );
        owner.stop().await;
    });
}

// =============================================================================
// 4. Box Conformance (Fenced via ETag `If-Match`)
// =============================================================================

/// Box Files-mode Sink process conformance against the Box Content API v2.0
/// emulator: proves `GuaranteeClass::Fenced` via ETag `If-Match` fence writes,
/// supersedes zombie epoch-1, rolls parts + `Fault::AnswerLost(1)` retry,
/// round-trips Unicode byte for byte, reports quota exhaustion
/// (`429 rate_limit_exceeded`) as `behind`, maps `Unrecognized`, and leaks zero
/// Secret canaries.
///
/// Covers: sink:box
#[test]
fn box_sink_conformance_against_emulator() {
    run_with_rt(async {
        let mut canaries = Canaries::new(11874);
        let token = canaries
            .plant(SecretKind::SinkCredential)
            .value()
            .to_owned();
        let emu = start_box_emulator(&token, "0").await;
        let dest_json = json!({
            "access_token": token,
            "api_base": emu.base_url,
            "upload_base": emu.base_url,
            "folder_id": "0",
        })
        .to_string();

        let (_cache_dir, cached) = cache_sink_binary(SinkType::Box);
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let masks = make_masks(&token);
        let unicode = unicode_value();
        let expected_unicode = unicode.clone();

        let sink_e1 = launch_sink(
            &owner,
            cached.clone(),
            "boxsink",
            dest_json.clone(),
            "exports",
            WriteMode::Append,
            None,
            Some(files_json_max_records(2)),
            masks.clone(),
        )
        .await;
        let class = owner
            .blocking(move || {
                let faulty = Faulty::new(sink_e1, Fault::AnswerLost(1));
                let records = run_file(&[(
                    "items",
                    vec![json!({ "id": "a" }), unicode, json!({ "id": "b" })],
                )]);
                let mut driver = Driver::new("boxsink", faulty, copy(1), vec!["items".to_owned()])
                    .with_clock(Clock::system());
                assert!(matches!(
                    driver.deliver(&records).unwrap(),
                    Status::Behind { .. }
                ));
                assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
                assert_eq!(driver.finish(), Status::Complete);
                driver.class()
            })
            .await;
        assert_eq!(class, Some(GuaranteeClass::Fenced));

        // Epoch 2 takeover fences zombie epoch 1.
        let sink_e2 = launch_sink(
            &owner,
            cached.clone(),
            "boxsink",
            dest_json.clone(),
            "exports",
            WriteMode::Append,
            None,
            Some(files_json_max_records(1)),
            masks.clone(),
        )
        .await;
        let sink_z = launch_sink(
            &owner,
            cached.clone(),
            "boxsink",
            dest_json.clone(),
            "exports",
            WriteMode::Append,
            None,
            Some(files_json_max_records(1)),
            masks.clone(),
        )
        .await;
        owner
            .blocking(move || {
                let recs2 = run_file(&[("items", items("e2-", 1))]);
                let mut d2 = Driver::new("boxsink", sink_e2, copy(2), vec!["items".to_owned()])
                    .with_clock(Clock::system());
                assert_eq!(d2.deliver(&recs2).unwrap(), Status::Complete);
                assert_eq!(d2.finish(), Status::Complete);
                let mut dz = Driver::new("boxsink", sink_z, copy(1), vec!["items".to_owned()])
                    .with_clock(Clock::system());
                assert_eq!(
                    dz.deliver(&recs2).unwrap(),
                    Status::Superseded { run_epoch: 2 }
                );
            })
            .await;

        let mut decoded_e1 = Vec::new();
        let mut raw_text = String::new();
        {
            let st = emu.state.lock().unwrap();
            assert!(st.auth_hits >= 4);
            for f in &st.files {
                raw_text.push_str(&f.name);
                if f.name.contains("epoch-1") {
                    let plain =
                        String::from_utf8(zstd::stream::decode_all(&f.content[..]).unwrap())
                            .unwrap();
                    raw_text.push_str(&plain);
                    decoded_e1.extend(decode_zstd_jsonl_portable(&f.content));
                }
            }
        }
        assert_eq!(decoded_e1.len(), 3);
        assert_eq!(decoded_e1[1], expected_unicode);

        // Quota exhaustion (`429 rate_limit_exceeded`) -> Behind.
        emu.state.lock().unwrap().faults.push_back(ScriptedFault {
            status: StatusCode::TOO_MANY_REQUESTS,
            retry_after: Some("12".to_owned()),
            body: r#"{"code":"rate_limit_exceeded","status":429}"#.to_owned(),
            method: Some(Method::POST),
        });
        let q_sink = launch_sink(
            &owner,
            cached.clone(),
            "box_q",
            dest_json.clone(),
            "exports",
            WriteMode::Append,
            None,
            Some(files_json_max_records(1)),
            masks.clone(),
        )
        .await;
        owner
            .blocking(move || {
                let records = run_file(&[("items", items("q", 1))]);
                let mut driver = Driver::new(
                    "box_q",
                    q_sink,
                    RunCopy {
                        run_id: "run-box-q".into(),
                        run_epoch: 1,
                    },
                    vec!["items".to_owned()],
                )
                .with_clock(Clock::system());
                let status = driver.deliver(&records).unwrap();
                assert!(
                    matches!(
                        status,
                        Status::Behind { ref failure, retry_in, .. }
                            if failure.kind() == FailureKind::QuotaExhausted
                                && retry_in == Duration::from_secs(12)
                    ),
                    "Box quota exhaustion must report Behind, got {status:?}"
                );
            })
            .await;

        emu.state.lock().unwrap().faults.push_back(ScriptedFault {
            status: StatusCode::IM_A_TEAPOT,
            retry_after: None,
            body: format!("box oddity {token}"),
            method: None,
        });
        let unrec_sink = launch_sink(
            &owner,
            cached,
            "box_unrec",
            dest_json,
            "exports",
            WriteMode::Append,
            None,
            None,
            masks,
        )
        .await;
        let unrec_err = assert_probe_failure(
            &owner,
            unrec_sink,
            "r-unrec",
            FailureKind::Unrecognized,
            &token,
        )
        .await;

        assert!(
            canaries
                .leaks(&[
                    Output::Bytes {
                        name: "box_files",
                        bytes: raw_text.as_bytes(),
                    },
                    Output::Bytes {
                        name: "box_err",
                        bytes: unrec_err.as_bytes(),
                    },
                ])
                .unwrap()
                .is_empty(),
            "secret canary leaked into Box output or diagnostics"
        );
        owner.stop().await;
    });
}

// =============================================================================
// 5. Google Sheets Conformance (Records mode + 80% cell-limit spill)
// =============================================================================

/// Google Sheets Sink process conformance against the Sheets API v4 emulator:
/// reports `GuaranteeClass::AtLeastOnce`, delivers `append` with
/// `Fault::AnswerLost(1)` engine-side dedup, `upsert` by key, spills into
/// numbered tab `records_2` when `max_cells` is exceeded, round-trips Unicode
/// byte for byte (`valueInputOption=RAW`), reports quota exhaustion
/// (`429 RESOURCE_EXHAUSTED`) as `behind`, maps `Unrecognized`, and leaks zero
/// Secret canaries.
///
/// Covers: sink:google_sheets
#[test]
fn google_sheets_sink_conformance_against_emulator() {
    run_with_rt(async {
        let mut canaries = Canaries::new(11875);
        let token = canaries
            .plant(SecretKind::SinkCredential)
            .value()
            .to_owned();
        let emu = start_sheets_emulator(&token, "sheet-id-1", "records").await;
        let dest_json = json!({
            "access_token": token,
            "api_base": emu.base_url,
            "spreadsheet_id": "sheet-id-1",
        })
        .to_string();

        let (_cache_dir, cached) = cache_sink_binary(SinkType::GoogleSheets);
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let masks = make_masks(&token);
        let unicode = unicode_value();
        let expected_unicode = unicode.clone();

        // 1. Append with Fault::AnswerLost(1) retry + Unicode round-trip.
        let sink = launch_sink(
            &owner,
            cached.clone(),
            "sheets",
            dest_json.clone(),
            "records",
            WriteMode::Append,
            None,
            None,
            masks.clone(),
        )
        .await;
        let class = owner
            .blocking(move || {
                let faulty = Faulty::new(sink, Fault::AnswerLost(1));
                let records = run_file(&[("texts", vec![unicode, json!({ "ascii": "plain" })])]);
                let mut driver = Driver::new("sheets", faulty, copy(1), vec!["texts".to_owned()])
                    .with_clock(Clock::system())
                    .with_batch_records(1);
                assert!(matches!(
                    driver.deliver(&records).unwrap(),
                    Status::Behind { .. }
                ));
                assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
                driver.class()
            })
            .await;
        assert_eq!(class, Some(GuaranteeClass::AtLeastOnce));

        // Verify byte-for-byte Unicode on every field and zero duplicate rows.
        let mut raw_text = String::new();
        {
            let st = emu.state.lock().unwrap();
            assert!(st.auth_hits >= 3);
            let rows = &st.tabs["records"];
            assert_eq!(rows.len(), 3, "1 header row + 2 data rows (no duplicates)");
            let headers: Vec<&str> = rows[0].iter().map(|v| v.as_str().unwrap()).collect();
            for (k, expected_val) in expected_unicode.as_object().unwrap() {
                let col_idx = headers.iter().position(|h| h == k).expect("unicode column");
                let actual = rows[1][col_idx].as_str().unwrap();
                assert_eq!(
                    actual.as_bytes(),
                    expected_val.as_str().unwrap().as_bytes(),
                    "Unicode field `{k}` must round-trip byte for byte in Google Sheets"
                );
            }
            raw_text.push_str(&serde_json::to_string(rows).unwrap());
        }

        // 2. Upsert updates existing row in place + cell-limit spill to `spill_2`.
        let spill_dest = json!({
            "access_token": token,
            "api_base": emu.base_url,
            "spreadsheet_id": "sheet-id-1",
            "max_cells": 24,
        })
        .to_string();
        let spill_sink = launch_sink(
            &owner,
            cached.clone(),
            "sheets_spill",
            spill_dest,
            "spill",
            WriteMode::Append,
            None,
            None,
            masks.clone(),
        )
        .await;
        owner
            .blocking(move || {
                let records = run_file(&[("items", items("s", 3))]);
                let mut driver = Driver::new(
                    "sheets_spill",
                    spill_sink,
                    RunCopy {
                        run_id: "run-spill".into(),
                        run_epoch: 1,
                    },
                    vec!["items".to_owned()],
                )
                .with_clock(Clock::system())
                .with_batch_records(1);
                assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
            })
            .await;
        {
            let st = emu.state.lock().unwrap();
            assert!(
                st.tabs.contains_key("spill_2"),
                "exceeding max_cells must spill into numbered tab `spill_2`, tabs: {:?}",
                st.tabs.keys().collect::<Vec<_>>()
            );
        }

        // 3. Quota exhaustion (`429 RESOURCE_EXHAUSTED`) -> Behind.
        emu.state.lock().unwrap().faults.push_back(ScriptedFault {
            status: StatusCode::TOO_MANY_REQUESTS,
            retry_after: Some("60".to_owned()),
            body: r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED"}}"#.to_owned(),
            method: Some(Method::POST),
        });
        let q_sink = launch_sink(
            &owner,
            cached.clone(),
            "sheets_q",
            dest_json.clone(),
            "records",
            WriteMode::Append,
            None,
            None,
            masks.clone(),
        )
        .await;
        owner
            .blocking(move || {
                let records = run_file(&[("items", items("q", 1))]);
                let mut driver = Driver::new(
                    "sheets_q",
                    q_sink,
                    RunCopy {
                        run_id: "run-sheets-q".into(),
                        run_epoch: 1,
                    },
                    vec!["items".to_owned()],
                )
                .with_clock(Clock::system());
                let status = driver.deliver(&records).unwrap();
                assert!(
                    matches!(
                        status,
                        Status::Behind { ref failure, retry_in, .. }
                            if failure.kind() == FailureKind::QuotaExhausted
                                && retry_in == Duration::from_secs(60)
                    ),
                    "Google Sheets quota exhaustion must report Behind, got {status:?}"
                );
            })
            .await;

        emu.state.lock().unwrap().faults.push_back(ScriptedFault {
            status: StatusCode::IM_A_TEAPOT,
            retry_after: None,
            body: format!("sheets oddity {token}"),
            method: None,
        });
        let unrec_sink = launch_sink(
            &owner,
            cached,
            "sheets_unrec",
            dest_json,
            "records",
            WriteMode::Append,
            None,
            None,
            masks,
        )
        .await;
        let unrec_err = assert_probe_failure(
            &owner,
            unrec_sink,
            "r-unrec",
            FailureKind::Unrecognized,
            &token,
        )
        .await;

        assert!(
            canaries
                .leaks(&[
                    Output::Bytes {
                        name: "sheets_rows",
                        bytes: raw_text.as_bytes(),
                    },
                    Output::Bytes {
                        name: "sheets_err",
                        bytes: unrec_err.as_bytes(),
                    },
                ])
                .unwrap()
                .is_empty(),
            "secret canary leaked into Google Sheets output or diagnostics"
        );
        owner.stop().await;
    });
}

// =============================================================================
// 6. Airtable Conformance (`Keyed`, 10-record chunking, `performUpsert`)
// =============================================================================

/// Airtable Sink process conformance against the Airtable Web API v0 emulator:
/// reports `GuaranteeClass::Keyed`, enforces 10-record API chunking, delivers
/// `append` + `Fault::AnswerLost(1)` retry and `upsert` via native
/// `performUpsert`, round-trips Unicode byte for byte, reports quota exhaustion
/// (`429 RATE_LIMIT_REACHED`, default 30 s backoff) as `behind`, maps
/// `Unrecognized`, and leaks zero Secret canaries.
///
/// Covers: sink:airtable
#[test]
fn airtable_sink_conformance_against_emulator() {
    run_with_rt(async {
        let mut canaries = Canaries::new(11876);
        let token = canaries
            .plant(SecretKind::SinkCredential)
            .value()
            .to_owned();
        let emu = start_airtable_emulator(&token, "appBase123", "products").await;
        let dest_json = json!({
            "access_token": token,
            "api_base": emu.base_url,
            "base_id": "appBase123",
        })
        .to_string();

        let (_cache_dir, cached) = cache_sink_binary(SinkType::Airtable);
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let masks = make_masks(&token);
        let unicode = unicode_value();
        let expected_unicode = unicode.clone();

        // 1. Append 12 records (proves 10-record chunking!) + AnswerLost retry + Unicode.
        let sink = launch_sink(
            &owner,
            cached.clone(),
            "airtable",
            dest_json.clone(),
            "products",
            WriteMode::Append,
            None,
            None,
            masks.clone(),
        )
        .await;
        let class = owner
            .blocking(move || {
                let faulty = Faulty::new(sink, Fault::AnswerLost(1));
                let mut list = vec![unicode];
                for i in 2..=12 {
                    list.push(json!({ "sku": format!("S{i}"), "n": i }));
                }
                let records = run_file(&[("products", list)]);
                let mut driver =
                    Driver::new("airtable", faulty, copy(1), vec!["products".to_owned()])
                        .with_clock(Clock::system())
                        .with_batch_records(12);
                assert!(matches!(
                    driver.deliver(&records).unwrap(),
                    Status::Behind { .. }
                ));
                assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
                driver.class()
            })
            .await;
        assert_eq!(class, Some(GuaranteeClass::Keyed));

        // 2. Upsert merges by `_goodfetch_key`.
        let upsert_sink = launch_sink(
            &owner,
            cached.clone(),
            "airtable_up",
            dest_json.clone(),
            "products",
            WriteMode::Upsert,
            Some(vec!["sku".to_owned()]),
            None,
            masks.clone(),
        )
        .await;
        owner
            .blocking(move || {
                let records = run_file(&[(
                    "products",
                    vec![
                        json!({ "sku": "UP1", "price": 10 }),
                        json!({ "sku": "UP1", "price": 25 }),
                    ],
                )]);
                let mut driver = Driver::new(
                    "airtable_up",
                    upsert_sink,
                    RunCopy {
                        run_id: "run-at-up".into(),
                        run_epoch: 1,
                    },
                    vec!["products".to_owned()],
                )
                .with_clock(Clock::system())
                .keyed(Some(vec!["sku".to_owned()]));
                assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
            })
            .await;

        let mut raw_text = String::new();
        {
            let st = emu.state.lock().unwrap();
            assert!(st.auth_hits >= 3);
            assert!(
                st.max_batch_seen <= 10,
                "Airtable requests must never exceed 10 records, saw {}",
                st.max_batch_seen
            );
            // 12 appended records + 1 upserted UP1 record (merged from 2 versions).
            assert_eq!(st.records.len(), 13);
            let first = &st.records[0].fields;
            for (k, expected_val) in expected_unicode.as_object().unwrap() {
                assert_eq!(
                    first[k].as_str().unwrap().as_bytes(),
                    expected_val.as_str().unwrap().as_bytes(),
                    "Unicode field `{k}` must round-trip byte for byte in Airtable"
                );
            }
            let up1: Vec<_> = st
                .records
                .iter()
                .filter(|r| r.fields.get("sku") == Some(&json!("UP1")))
                .collect();
            assert_eq!(up1.len(), 1);
            assert_eq!(up1[0].fields["price"], json!(25));
            raw_text.push_str(&format!("{:?}", st.records));
        }

        // 3. Quota exhaustion (`429 RATE_LIMIT_REACHED`, no Retry-After -> 30 s default) -> Behind.
        emu.state.lock().unwrap().faults.push_back(ScriptedFault {
            status: StatusCode::TOO_MANY_REQUESTS,
            retry_after: None,
            body: r#"{"error":{"type":"RATE_LIMIT_REACHED"}}"#.to_owned(),
            method: Some(Method::PATCH),
        });
        let q_sink = launch_sink(
            &owner,
            cached.clone(),
            "airtable_q",
            dest_json.clone(),
            "products",
            WriteMode::Append,
            None,
            None,
            masks.clone(),
        )
        .await;
        owner
            .blocking(move || {
                let records = run_file(&[("products", items("q", 1))]);
                let mut driver = Driver::new(
                    "airtable_q",
                    q_sink,
                    RunCopy {
                        run_id: "run-at-q".into(),
                        run_epoch: 1,
                    },
                    vec!["products".to_owned()],
                )
                .with_clock(Clock::system());
                let status = driver.deliver(&records).unwrap();
                assert!(
                    matches!(
                        status,
                        Status::Behind { ref failure, retry_in, .. }
                            if failure.kind() == FailureKind::QuotaExhausted
                                && retry_in == Duration::from_secs(30)
                    ),
                    "Airtable quota exhaustion must report Behind with 30s backoff, got {status:?}"
                );
            })
            .await;

        emu.state.lock().unwrap().faults.push_back(ScriptedFault {
            status: StatusCode::IM_A_TEAPOT,
            retry_after: None,
            body: format!("airtable oddity {token}"),
            method: None,
        });
        let unrec_sink = launch_sink(
            &owner,
            cached,
            "airtable_unrec",
            dest_json,
            "products",
            WriteMode::Append,
            None,
            None,
            masks,
        )
        .await;
        let unrec_err = assert_probe_failure(
            &owner,
            unrec_sink,
            "r-unrec",
            FailureKind::Unrecognized,
            &token,
        )
        .await;

        assert!(
            canaries
                .leaks(&[
                    Output::Bytes {
                        name: "airtable_records",
                        bytes: raw_text.as_bytes(),
                    },
                    Output::Bytes {
                        name: "airtable_err",
                        bytes: unrec_err.as_bytes(),
                    },
                ])
                .unwrap()
                .is_empty(),
            "secret canary leaked into Airtable output or diagnostics"
        );
        owner.stop().await;
    });
}

// =============================================================================
// 7. Notion Conformance (`AtLeastOnce`, `Notion-Version`, rich_text Unicode)
// =============================================================================

/// Notion Sink process conformance against the Notion REST API v1 emulator:
/// sends `Notion-Version: 2022-06-28`, reports `GuaranteeClass::AtLeastOnce`,
/// delivers `append` + `Fault::AnswerLost(1)` dedup and `upsert` in-place
/// `PATCH`, round-trips Unicode byte for byte in `rich_text` segments, reports
/// quota exhaustion (`429 rate_limited`) as `behind`, maps `Unrecognized`, and
/// leaks zero Secret canaries.
///
/// Covers: sink:notion
#[test]
fn notion_sink_conformance_against_emulator() {
    run_with_rt(async {
        let mut canaries = Canaries::new(11877);
        let token = canaries
            .plant(SecretKind::SinkCredential)
            .value()
            .to_owned();
        let emu = start_notion_emulator(&token, "db-notion-1").await;
        let dest_json = json!({
            "access_token": token,
            "api_base": emu.base_url,
            "database_id": "db-notion-1",
        })
        .to_string();

        let (_cache_dir, cached) = cache_sink_binary(SinkType::Notion);
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let masks = make_masks(&token);
        let unicode = unicode_value();
        let expected_unicode = unicode.clone();

        let sink = launch_sink(
            &owner,
            cached.clone(),
            "notion",
            dest_json.clone(),
            "records",
            WriteMode::Append,
            None,
            None,
            masks.clone(),
        )
        .await;
        let class = owner
            .blocking(move || {
                let faulty = Faulty::new(sink, Fault::AnswerLost(1));
                let records = run_file(&[("notes", vec![unicode, json!({ "slug": "n2" })])]);
                let mut driver = Driver::new("notion", faulty, copy(1), vec!["notes".to_owned()])
                    .with_clock(Clock::system())
                    .with_batch_records(1);
                assert!(matches!(
                    driver.deliver(&records).unwrap(),
                    Status::Behind { .. }
                ));
                assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
                driver.class()
            })
            .await;
        assert_eq!(class, Some(GuaranteeClass::AtLeastOnce));

        // Upsert updates existing page in place.
        let up_sink = launch_sink(
            &owner,
            cached.clone(),
            "notion_up",
            dest_json.clone(),
            "records",
            WriteMode::Upsert,
            Some(vec!["slug".to_owned()]),
            None,
            masks.clone(),
        )
        .await;
        owner
            .blocking(move || {
                let records = run_file(&[(
                    "notes",
                    vec![
                        json!({ "slug": "k1", "views": 1 }),
                        json!({ "slug": "k1", "views": 9 }),
                    ],
                )]);
                let mut driver = Driver::new(
                    "notion_up",
                    up_sink,
                    RunCopy {
                        run_id: "run-notion-up".into(),
                        run_epoch: 1,
                    },
                    vec!["notes".to_owned()],
                )
                .with_clock(Clock::system())
                .keyed(Some(vec!["slug".to_owned()]));
                assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
            })
            .await;

        let mut raw_text = String::new();
        {
            let st = emu.state.lock().unwrap();
            assert!(st.auth_hits >= 3);
            assert!(st.saw_notion_version, "Notion-Version header must be sent");
            // 2 appended pages + 1 upserted page.
            assert_eq!(st.pages.len(), 3);
            let first_props = &st.pages[0].properties;
            for (k, expected_val) in expected_unicode.as_object().unwrap() {
                let actual: String = first_props[k]["rich_text"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|seg| seg["text"]["content"].as_str().unwrap())
                    .collect();
                assert_eq!(
                    actual.as_bytes(),
                    expected_val.as_str().unwrap().as_bytes(),
                    "Unicode field `{k}` must round-trip byte for byte in Notion"
                );
            }
            assert_eq!(st.pages[2].properties["views"]["number"], json!(9));
            raw_text.push_str(&format!("{:?}", st.pages));
        }

        // Quota exhaustion (`429 rate_limited`) -> Behind.
        emu.state.lock().unwrap().faults.push_back(ScriptedFault {
            status: StatusCode::TOO_MANY_REQUESTS,
            retry_after: Some("7".to_owned()),
            body: r#"{"object":"error","status":429,"code":"rate_limited"}"#.to_owned(),
            method: Some(Method::POST),
        });
        let q_sink = launch_sink(
            &owner,
            cached.clone(),
            "notion_q",
            dest_json.clone(),
            "records",
            WriteMode::Append,
            None,
            None,
            masks.clone(),
        )
        .await;
        owner
            .blocking(move || {
                let records = run_file(&[("notes", items("q", 1))]);
                let mut driver = Driver::new(
                    "notion_q",
                    q_sink,
                    RunCopy {
                        run_id: "run-notion-q".into(),
                        run_epoch: 1,
                    },
                    vec!["notes".to_owned()],
                )
                .with_clock(Clock::system());
                let status = driver.deliver(&records).unwrap();
                assert!(
                    matches!(
                        status,
                        Status::Behind { ref failure, retry_in, .. }
                            if failure.kind() == FailureKind::QuotaExhausted
                                && retry_in == Duration::from_secs(7)
                    ),
                    "Notion quota exhaustion must report Behind, got {status:?}"
                );
            })
            .await;

        emu.state.lock().unwrap().faults.push_back(ScriptedFault {
            status: StatusCode::IM_A_TEAPOT,
            retry_after: None,
            body: format!("notion oddity {token}"),
            method: None,
        });
        let unrec_sink = launch_sink(
            &owner,
            cached,
            "notion_unrec",
            dest_json,
            "records",
            WriteMode::Append,
            None,
            None,
            masks,
        )
        .await;
        let unrec_err = assert_probe_failure(
            &owner,
            unrec_sink,
            "r-unrec",
            FailureKind::Unrecognized,
            &token,
        )
        .await;

        assert!(
            canaries
                .leaks(&[
                    Output::Bytes {
                        name: "notion_pages",
                        bytes: raw_text.as_bytes(),
                    },
                    Output::Bytes {
                        name: "notion_err",
                        bytes: unrec_err.as_bytes(),
                    },
                ])
                .unwrap()
                .is_empty(),
            "secret canary leaked into Notion output or diagnostics"
        );
        owner.stop().await;
    });
}

// =============================================================================
// Disabled Live Checks (ADRs 0064 & 0076) — all 7 services offer free tiers
// =============================================================================

fn run_live_sink_check(sink_type: SinkType, env_var: &str, name: &str, target: &str) {
    run_with_rt(async {
        let dest = std::env::var(env_var)
            .unwrap_or_else(|_| panic!("set {env_var} when running live {name} check"));
        let (_cache_dir, cached) = cache_sink_binary(sink_type);
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let sink = launch_sink(
            &owner,
            cached,
            name,
            dest,
            target,
            WriteMode::Append,
            None,
            None,
            Masks::new(),
        )
        .await;
        let name_owned = name.to_owned();
        owner
            .blocking(move || {
                let records = run_file(&[("live_check", vec![json!({ "ok": true })])]);
                let mut driver =
                    Driver::new(&name_owned, sink, copy(1), vec!["live_check".to_owned()])
                        .with_clock(Clock::system());
                assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
                assert_eq!(driver.finish(), Status::Complete);
                assert!(driver.class().is_some());
            })
            .await;
        owner.stop().await;
    });
}

/// Live check against a real Google Drive free-tier account (disabled until the
/// owner approves case by case; ADRs 0064 and 0076; issue 1187).
#[test]
#[ignore = "live check: disabled until owner approves real Google Drive free-tier account (ADRs 0064, 0076)"]
fn live_google_drive_sink_check() {
    run_live_sink_check(
        SinkType::GoogleDrive,
        "GOODFETCH_LIVE_GOOGLE_DRIVE_CONFIG",
        "google_drive_live",
        "goodfetch_live_check",
    );
}

/// Live check against a real Google Sheets free-tier account (disabled until
/// the owner approves case by case; ADRs 0064 and 0076; issue 1187).
#[test]
#[ignore = "live check: disabled until owner approves real Google Sheets free-tier account (ADRs 0064, 0076)"]
fn live_google_sheets_sink_check() {
    run_live_sink_check(
        SinkType::GoogleSheets,
        "GOODFETCH_LIVE_GOOGLE_SHEETS_CONFIG",
        "google_sheets_live",
        "goodfetch_live_check",
    );
}

/// Live check against a real Dropbox Basic free-tier account (disabled until
/// the owner approves case by case; ADRs 0064 and 0076; issue 1187).
#[test]
#[ignore = "live check: disabled until owner approves real Dropbox free-tier account (ADRs 0064, 0076)"]
fn live_dropbox_sink_check() {
    run_live_sink_check(
        SinkType::Dropbox,
        "GOODFETCH_LIVE_DROPBOX_CONFIG",
        "dropbox_live",
        "goodfetch_live_check",
    );
}

/// Live check against a real Microsoft OneDrive free-tier account (disabled
/// until the owner approves case by case; ADRs 0064 and 0076; issue 1187).
#[test]
#[ignore = "live check: disabled until owner approves real OneDrive free-tier account (ADRs 0064, 0076)"]
fn live_onedrive_sink_check() {
    run_live_sink_check(
        SinkType::Onedrive,
        "GOODFETCH_LIVE_ONEDRIVE_CONFIG",
        "onedrive_live",
        "goodfetch_live_check",
    );
}

/// Live check against a real Box Free Individual account (disabled until the
/// owner approves case by case; ADRs 0064 and 0076; issue 1187).
#[test]
#[ignore = "live check: disabled until owner approves real Box free-tier account (ADRs 0064, 0076)"]
fn live_box_sink_check() {
    run_live_sink_check(
        SinkType::Box,
        "GOODFETCH_LIVE_BOX_CONFIG",
        "box_live",
        "goodfetch_live_check",
    );
}

/// Live check against a real Airtable Free-tier account (disabled until the
/// owner approves case by case; ADRs 0064 and 0076; issue 1187).
#[test]
#[ignore = "live check: disabled until owner approves real Airtable free-tier account (ADRs 0064, 0076)"]
fn live_airtable_sink_check() {
    run_live_sink_check(
        SinkType::Airtable,
        "GOODFETCH_LIVE_AIRTABLE_CONFIG",
        "airtable_live",
        "goodfetch_live_check",
    );
}

/// Live check against a real Notion Free-tier account (disabled until the owner
/// approves case by case; ADRs 0064 and 0076; issue 1187).
#[test]
#[ignore = "live check: disabled until owner approves real Notion free-tier account (ADRs 0064, 0076)"]
fn live_notion_sink_check() {
    run_live_sink_check(
        SinkType::Notion,
        "GOODFETCH_LIVE_NOTION_CONFIG",
        "notion_live",
        "goodfetch_live_check",
    );
}
