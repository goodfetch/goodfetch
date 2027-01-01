//! End-to-end Run trace Timeline integration tests on Collie's executable,
//! each running against its own Collie Daemon on loopback port 0 and its own
//! Goodfetch home (`#374`, `#1026`; ADRs 0031, 0099, 0102, 0116, 0140):
//! CDP-only action/frame/DOM/console/network/Effect capture with zero JS/DOM
//! injection or `Runtime.enable`, HAR 1.2 synthesis in `run.trace`, SQLite
//! `trace_segments` + `trace_meta` indexing, `trace.keep: never` `no_trace`
//! marks on both `RunReport` and `run.timeline`, `run timeline --step --out`
//! CLI artifact extraction (including trailing `/` and `.`), and Rust SDK
//! `RunView::timeline` / `RunTrace::step_artifact` streaming.
#![expect(
    clippy::disallowed_methods,
    reason = "integration test opens SQLite, reads extracted files, and polls live Timeline steps on its own thread"
)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{Cursor, Read as _};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use goodfetch_collie::{Collie, ConnectOptions, TimelineKind};
use goodfetch_protocol::run::RunId;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{DaemonEndpoint, ProvingGround, TestEnv, browser_cache, cli};
use rusqlite::Connection;
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use zip::ZipArchive;

use crate::COLLIE;
use crate::daemon_run::{ANY_PORT, Foreground, opened as open_daemon, token, took_a_free_port};
use crate::page::{allow_private, opened};
#[cfg(unix)]
use crate::page::{probe_reports, traced_methods};

/// The Proving ground's seed for Run trace Timeline tests.
const SEED: u64 = 1026;

/// CDP side effects `/cdp-probe` must never report (including script and DOM
/// self-scan checks).
#[cfg(unix)]
const TIMELINE_PROBE_SIDE_EFFECTS: &[&str] = &[
    "runtime_enable",
    "automation_bindings",
    "injected_scripts",
    "injected_dom",
];

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn proving_ground_settings(proving_ground: &ProvingGround, extra: Map<String, Value>) -> Value {
    let mut resolve: Map<String, Value> = proving_ground
        .description()
        .resolve
        .iter()
        .map(|(host, address)| (host.clone(), json!([address])))
        .collect();
    if let Some(Value::Object(own)) = extra
        .get("network")
        .and_then(|network| network.get("resolve"))
    {
        resolve.extend(own.clone());
    }
    let mut settings = extra;
    allow_private(&mut settings, resolve.keys());
    settings
        .entry("network")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .expect("test `network` settings are an object")
        .insert("resolve".to_owned(), Value::Object(resolve));
    Value::Object(settings)
}

fn daemon_env(env: &TestEnv, address: SocketAddr) -> BTreeMap<OsString, OsString> {
    let mut vars: BTreeMap<OsString, OsString> = env
        .env()
        .iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect();
    vars.insert("GOODFETCH_URL".into(), format!("ws://{address}").into());
    vars.insert("GOODFETCH_TOKEN".into(), token(env).into());
    vars
}

async fn open_rust_sdk(env: &TestEnv, address: SocketAddr) -> Collie {
    Collie::connect(ConnectOptions::default().environment(daemon_env(env, address)))
        .await
        .unwrap()
}

async fn collect_stream(mut stream: goodfetch_collie_client::EventStream<Vec<u8>>) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        out.extend_from_slice(&chunk.unwrap());
    }
    out
}

fn has_no_trace_warning(report: &Value) -> bool {
    report["warnings"].as_array().is_some_and(|warnings| {
        warnings.iter().any(|warning| {
            warning["code"] == json!("no_trace") && warning["details"]["reason"] == json!("never")
        })
    })
}

/// Covers: `story:12-65`, `story:12-69`, `story:12-74`, `story:12-146`, `format:run-trace`, `operation:run.timeline`, `operation:run.trace`, `operation:trace.stream`, `operation:trace.step_artifact`, `setting:trace.keep`, `setting:trace.frame_interval`, `command:run.timeline`
#[test]
fn browser_run_records_timeline_without_runtime_enable_streams_artifacts_and_cli_extracts_step_files()
 {
    let env = TestEnv::new();
    env.user_configuration(&format!("daemon.address = \"{ANY_PORT}\"\n"));
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    let mut daemon = Foreground::start(
        &env,
        COLLIE,
        &[("GOODFETCH_BROWSERS_PATH", cache.to_str().unwrap())],
    );
    let endpoint = daemon.serving();
    assert!(took_a_free_port(&endpoint), "{endpoint:?}");
    let DaemonEndpoint::Tcp(address) = endpoint else {
        panic!("foreground Daemon listens on TCP");
    };
    let mut client = open_daemon(&env, &endpoint);

    let mut extra = Map::new();
    extra.insert("browser".to_owned(), json!({ "cdp_command_log": true }));
    extra.insert(
        "trace".to_owned(),
        json!({ "keep": "always", "frame_interval": 150 }),
    );
    let started = client.call(
        1,
        "run.start",
        &json!({
            "run_id": "timeline",
            "settings": proving_ground_settings(&proving_ground, extra),
        }),
    );
    assert!(started.get("result").is_some(), "{started}");

    let page = opened(&client.call(2, "run.new_page", &json!({ "run_id": "timeline" })));

    // 1. Navigate to `/cdp-probe`: proves zero `Runtime.enable` and zero page
    //    script or DOM injection even with Timeline capture active.
    let probe_url = proving_ground.url("access.test", "/cdp-probe");
    let went_probe = client.call(
        3,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": probe_url }),
    );
    assert_eq!(
        went_probe["result"]["response"]["status"],
        json!(200),
        "{went_probe}"
    );
    #[cfg(unix)]
    {
        let reports = probe_reports(&proving_ground);
        assert!(
            reports.contains(&("ran".to_owned(), "content".to_owned())),
            "{reports:?}"
        );
        let side_effects: Vec<String> = reports
            .iter()
            .filter(|(check, observed)| {
                check == "cdp" && TIMELINE_PROBE_SIDE_EFFECTS.contains(&observed.as_str())
            })
            .map(|(_, observed)| observed.clone())
            .collect();
        assert_eq!(
            side_effects,
            Vec::<String>::new(),
            "Timeline capture leaked CDP or DOM/script side effects: {side_effects:?}"
        );
    }

    // 2. Navigate to `/page-events`: proves real pinned Chromium console capture
    //    via `Console.enable` (no `Runtime.enable`) and browser network capture.
    let events_url = proving_ground.url("access.test", "/page-events");
    let went_events = client.call(
        4,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": events_url }),
    );
    assert_eq!(
        went_events["result"]["response"]["status"],
        json!(200),
        "{went_events}"
    );

    // Wait for periodic frame tick, console messages, and `/page-events/data.json`
    // network step on the live Run.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut call_id = 10_i64;
    let mut saw_frame = false;
    let mut saw_console = false;
    let mut saw_network = false;
    while Instant::now() < deadline && !(saw_frame && saw_console && saw_network) {
        let live = client.call(
            call_id,
            "run.timeline",
            &json!({ "run_id": "timeline", "limit": 500 }),
        );
        call_id += 1;
        if let Some(steps) = live["result"]["steps"].as_array() {
            saw_frame |= steps.iter().any(|s| s["kind"] == json!("frame"));
            saw_console |= steps.iter().any(|s| {
                s["kind"] == json!("console")
                    && s["message"]
                        .as_str()
                        .is_some_and(|m| m.contains("page-events warning"))
            });
            saw_network |= steps.iter().any(|s| {
                s["kind"] == json!("network")
                    && s["url"]
                        .as_str()
                        .is_some_and(|u| u.ends_with("/page-events/data.json"))
            });
        }
        if !(saw_frame && saw_console && saw_network) {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    assert!(
        saw_frame,
        "expected at least one periodic frame step under trace.frame_interval=150ms"
    );
    assert!(
        saw_console,
        "expected Console.enable to capture /page-events console messages without Runtime.enable"
    );
    assert!(
        saw_network,
        "expected browser Timeline network step for /page-events/data.json"
    );

    // 3. Navigate to `/page-events/forms` and execute guarded C3 actions
    //    (`locator.fill` + `locator.click`) submitting a search query.
    let forms_url = proving_ground.url("access.test", "/page-events/forms");
    let went_forms = client.call(
        call_id,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": forms_url }),
    );
    call_id += 1;
    assert_eq!(
        went_forms["result"]["response"]["status"],
        json!(200),
        "{went_forms}"
    );
    let filled = client.call(
        call_id,
        "locator.fill",
        &json!({
            "locator": { "page_id": page.page_id, "selector": "input[name='q']" },
            "value": "timeline-query",
        }),
    );
    call_id += 1;
    assert!(filled.get("result").is_some(), "{filled}");
    let clicked = client.call(
        call_id,
        "locator.click",
        &json!({
            "locator": { "page_id": page.page_id, "selector": "#search-submit" },
        }),
    );
    call_id += 1;
    assert!(clicked.get("result").is_some(), "{clicked}");

    // 4. Declare and close an Effect while the page is open (`PageTraceCapturer`).
    let opened_effect = client.call(
        call_id,
        "effect.open",
        &json!({ "run_id": "timeline", "key": "timeline-effect" }),
    );
    call_id += 1;
    assert_eq!(
        opened_effect["result"]["answer"],
        json!("perform"),
        "{opened_effect}"
    );
    let entry = opened_effect["result"]["entry"]
        .as_str()
        .expect("effect.open returns entry")
        .to_owned();
    let closed_effect = client.call(
        call_id,
        "effect.close",
        &json!({
            "run_id": "timeline",
            "entry": entry,
            "outcome": { "ended": "returned", "output": 1 },
        }),
    );
    call_id += 1;
    assert_eq!(
        closed_effect["result"]["judged"],
        json!("done"),
        "{closed_effect}"
    );

    let finished = client.call(call_id, "run.finish", &json!({ "run_id": "timeline" }));
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );
    drop(client);

    // Zero `Runtime.enable` across the entire Run (even with Console + guarded
    // actions + Effects + periodic frames).
    #[cfg(unix)]
    {
        let methods = traced_methods(&env, "timeline");
        assert!(methods.contains("Page.navigate"), "{methods:?}");
        assert!(methods.contains("Console.enable"), "{methods:?}");
        assert!(
            !methods.contains("Runtime.enable"),
            "Timeline capture must never enable Runtime: {methods:?}"
        );
    }

    // SQLite `trace_segments` and `trace_meta` rows committed in the Run's end transaction.
    let run_db = Connection::open(HomeLayout::of(env.home()).run_file("timeline")).unwrap();
    let segments: Vec<(i64, String, i64, i64, i64)> = run_db
        .prepare(
            "SELECT segment_id, filename, entry_count, bytes, closed
             FROM trace_segments
             ORDER BY segment_id ASC",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(!segments.is_empty(), "expected indexed trace_segments rows");
    for (segment_id, filename, entry_count, bytes, closed) in &segments {
        assert!(*segment_id >= 1);
        assert_ne!(filename, "");
        assert!(*entry_count > 0);
        assert!(*bytes > 0);
        assert_eq!(*closed, 1);
    }
    let (trace_keep, no_trace_mark): (String, Option<String>) = run_db
        .query_row(
            "SELECT trace_keep, no_trace_mark FROM trace_meta WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((trace_keep.as_str(), no_trace_mark), ("always", None));

    // Rust SDK `Collie::connect` against the port-0 Daemon: verify all 5 step
    // kinds, pagination, HAR 1.2 synthesis inside `run.trace`, and content-bound
    // `RunTrace::step_artifact` streaming for both guarded action and Effect.
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (action_step_id, sdk_frame_bytes, sdk_dom_bytes, frame_digest, dom_digest) = runtime
        .block_on(async {
            let collie = open_rust_sdk(&env, address).await;
            let run_id = RunId::parse("timeline").unwrap();
            let view = collie.open_run(&run_id).unwrap();

            let full = view.timeline().limit(500).await.unwrap().into_inner();
            assert!(full.no_trace.is_none(), "{full:?}");
            assert!(full.ended);

            assert!(
                full.steps
                    .iter()
                    .any(|step| step.kind == TimelineKind::Frame),
                "expected periodic frame step: {:?}",
                full.steps
            );
            assert!(
                full.steps.iter().any(|step| {
                    step.kind == TimelineKind::Console
                        && step
                            .message
                            .as_deref()
                            .is_some_and(|m| m.contains("page-events warning"))
                }),
                "expected Console step: {:?}",
                full.steps
            );
            assert!(
                full.steps.iter().any(|step| {
                    step.kind == TimelineKind::Network
                        && step
                            .url
                            .as_deref()
                            .is_some_and(|u| u.ends_with("/page-events/data.json"))
                }),
                "expected Network step: {:?}",
                full.steps
            );

            // Guarded C3 action (`locator.click`) captured frame + DOM snapshot.
            let action = full
                .steps
                .iter()
                .find(|step| {
                    step.kind == TimelineKind::Action
                        && step.name.as_deref() == Some("locator.click")
                })
                .expect("expected guarded locator.click action step")
                .clone();
            let frame = action
                .frame
                .clone()
                .expect("expected frame artifact on locator.click step");
            let dom = action
                .dom_snapshot
                .clone()
                .expect("expected dom_snapshot artifact on locator.click step");
            assert_eq!(frame.content_type, "image/jpeg");
            assert_eq!(dom.content_type, "application/json");

            // Declared Effect (`effect.open`) captured frame + DOM snapshot via `PageTraceCapturer`.
            let effect_step = full
                .steps
                .iter()
                .find(|step| {
                    step.kind == TimelineKind::Effect && step.name.as_deref() == Some("effect.open")
                })
                .expect("expected effect.open Effect step")
                .clone();
            let effect_frame = effect_step
                .frame
                .clone()
                .expect("expected frame artifact on effect.open step");
            let effect_dom = effect_step
                .dom_snapshot
                .clone()
                .expect("expected dom_snapshot artifact on effect.open step");

            // Paged read (`limit: 1`, then `after: next_after`).
            let page1 = view.timeline().limit(1).await.unwrap().into_inner();
            assert_eq!(page1.steps.len(), 1);
            assert!(!page1.ended);
            let cursor = page1.next_after.expect("expected next_after cursor");
            let page2 = view
                .timeline()
                .after(cursor)
                .limit(1)
                .await
                .unwrap()
                .into_inner();
            assert_eq!(page2.steps.len(), 1);
            assert!(page2.steps[0].step_id > page1.steps[0].step_id);

            let trace = view
                .trace()
                .await
                .unwrap()
                .expect("expected RunTrace for trace.keep=always");

            // Verify HAR 1.2 synthesized inside the exported `run.trace` ZIP
            // AND verify the registered `run-trace` archive read back as a
            // Timeline gives the exact same steps and handles as direct `view.timeline()`.
            let zip_bytes = collect_stream(trace.stream()).await;
            let archive_manifest =
                goodfetch_engine::run_trace::read_archive_manifest(&zip_bytes)
                    .expect("exported run.trace must carry a valid run-trace manifest");
            assert_eq!(
                archive_manifest.format_version,
                goodfetch_protocol::run_trace::RUN_TRACE_FORMAT_VERSION
            );
            assert_eq!(archive_manifest.run_id, run_id);
            assert!(archive_manifest.ended);
            let archive_timeline = goodfetch_engine::run_trace::read_archive_timeline(
                &zip_bytes,
                goodfetch_engine::run_trace::ArchiveTimelineRead {
                    after: None,
                    limit: Some(500),
                    kinds: None,
                },
            )
            .expect("exported run.trace archive must read back as a Timeline");
            assert_eq!(
                archive_timeline, full,
                "trace obtained by run.trace() and read as a Timeline must yield the same steps, handles, and gaps as direct run.timeline()"
            );

            let mut archive = ZipArchive::new(Cursor::new(&zip_bytes)).expect("valid trace ZIP");
            let mut har_text = String::new();
            archive
                .by_name("trace.har")
                .expect("trace.har must be synthesized in trace ZIP")
                .read_to_string(&mut har_text)
                .unwrap();
            let har: Value = serde_json::from_str(&har_text).expect("valid HAR 1.2 JSON");
            assert_eq!(har["log"]["version"], json!("1.2"));
            let har_entries = har["log"]["entries"]
                .as_array()
                .expect("HAR log.entries array");
            assert!(
                har_entries.iter().any(|e| {
                    e["request"]["url"]
                        .as_str()
                        .is_some_and(|u| u.ends_with("/page-events/data.json"))
                        && e["response"]["status"] == json!(200)
                }),
                "expected /page-events/data.json in trace.har: {har}"
            );
            assert!(
                har_entries.iter().any(|e| {
                    e["request"]["url"]
                        .as_str()
                        .is_some_and(|u| u.contains("/page-events/search?q=timeline-query"))
                        && e["request"]["queryString"]
                            == json!([{ "name": "q", "value": "timeline-query" }])
                }),
                "expected parsed queryString for /page-events/search in trace.har: {har}"
            );

            // Stream action step artifacts + Effect step artifacts and verify SHA-256.
            let frame_bytes =
                collect_stream(trace.step_artifact(frame.handle_id.clone(), frame.digest.clone()))
                    .await;
            let dom_bytes =
                collect_stream(trace.step_artifact(dom.handle_id.clone(), dom.digest.clone()))
                    .await;
            let eff_frame_bytes = collect_stream(
                trace.step_artifact(effect_frame.handle_id.clone(), effect_frame.digest.clone()),
            )
            .await;
            let eff_dom_bytes = collect_stream(
                trace.step_artifact(effect_dom.handle_id.clone(), effect_dom.digest.clone()),
            )
            .await;

            assert_eq!(frame_bytes.len() as u64, frame.size);
            assert!(
                frame_bytes.starts_with(&[0xff, 0xd8]),
                "frame artifact should be JPEG"
            );
            assert_eq!(sha256_hex(&frame_bytes), frame.digest);

            assert_eq!(dom_bytes.len() as u64, dom.size);
            let dom_json: Value =
                serde_json::from_slice(&dom_bytes).expect("dom_snapshot should be valid JSON");
            assert!(dom_json.is_object(), "{dom_json}");
            assert_eq!(sha256_hex(&dom_bytes), dom.digest);

            assert!(eff_frame_bytes.starts_with(&[0xff, 0xd8]));
            assert_eq!(sha256_hex(&eff_frame_bytes), effect_frame.digest);
            assert_eq!(sha256_hex(&eff_dom_bytes), effect_dom.digest);

            // Every action and Effect step artifact resolved from the `run.trace()`
            // archive matches the bytes streamed directly by `trace.step_artifact`.
            for (handle, direct_bytes) in [
                (&frame, &frame_bytes),
                (&dom, &dom_bytes),
                (&effect_frame, &eff_frame_bytes),
                (&effect_dom, &eff_dom_bytes),
            ] {
                let archive_art = goodfetch_engine::run_trace::read_archive_step_artifact(
                    &zip_bytes,
                    &handle.handle_id,
                    &handle.digest,
                )
                .expect("archive artifact read must succeed")
                .expect("archive artifact handle must resolve");
                assert_eq!(archive_art.0, handle.content_type);
                assert_eq!(archive_art.1, *direct_bytes);
                assert_eq!(archive_art.2, handle.digest);
            }

            view.close();
            collie.close().await.unwrap();
            (
                action.step_id,
                frame_bytes,
                dom_bytes,
                frame.digest,
                dom.digest,
            )
        });

    // CLI `run timeline <run> --daemon --step <N> --out <DIR>/ --json` (trailing
    // slash) and `--out .` against the live port-0 Daemon extract exact files.
    let out_dir = env.folder().join("timeline-artifacts");
    let step_arg = action_step_id.to_string();
    let out_with_slash = format!("{}/", out_dir.display());
    let output = cli(&env, COLLIE)
        .args([
            "run",
            "timeline",
            "timeline",
            "--daemon",
            "--step",
            &step_arg,
            "--out",
            &out_with_slash,
            "--json",
        ])
        .env("GOODFETCH_URL", format!("ws://{address}"))
        .env("GOODFETCH_TOKEN", token(&env))
        .run()
        .unwrap();
    assert_eq!(output.exit, Some(0), "{output}");
    let printed: Value = serde_json::from_str(&output.stdout).unwrap();
    assert_eq!(printed["steps"].as_array().map(Vec::len), Some(1));
    assert_eq!(printed["steps"][0]["step_id"], json!(action_step_id));
    let written = printed["written_files"]
        .as_array()
        .expect("expected written_files array");
    assert_eq!(written.len(), 2, "{printed}");

    let frame_file = std::fs::read(out_dir.join("frame.jpg")).unwrap();
    let dom_file = std::fs::read(out_dir.join("dom_snapshot.json")).unwrap();
    assert_eq!(frame_file, sdk_frame_bytes);
    assert_eq!(dom_file, sdk_dom_bytes);
    assert_eq!(sha256_hex(&frame_file), frame_digest);
    assert_eq!(sha256_hex(&dom_file), dom_digest);

    // Also verify `--out .` writes cleanly into the CLI working directory (`env.folder()`).
    let dot_out = cli(&env, COLLIE)
        .args([
            "run", "timeline", "timeline", "--daemon", "--step", &step_arg, "--out", ".", "--json",
        ])
        .env("GOODFETCH_URL", format!("ws://{address}"))
        .env("GOODFETCH_TOKEN", token(&env))
        .run()
        .unwrap();
    assert_eq!(dot_out.exit, Some(0), "{dot_out}");
    assert_eq!(
        std::fs::read(env.folder().join("frame.jpg")).unwrap(),
        sdk_frame_bytes
    );

    assert!(daemon.terminate());
}

/// Covers: `story:12-65`, `story:12-69`, `operation:run.timeline`, `setting:trace.keep`
#[test]
fn trace_keep_never_records_no_trace_mark_and_opens_no_trace_files() {
    let env = TestEnv::new();
    env.user_configuration(&format!("daemon.address = \"{ANY_PORT}\"\n"));
    let proving_ground = ProvingGround::start(&env, SEED + 1).unwrap();
    let cache = browser_cache(&env).unwrap();

    let mut daemon = Foreground::start(
        &env,
        COLLIE,
        &[("GOODFETCH_BROWSERS_PATH", cache.to_str().unwrap())],
    );
    let endpoint = daemon.serving();
    assert!(took_a_free_port(&endpoint), "{endpoint:?}");
    let DaemonEndpoint::Tcp(address) = endpoint else {
        panic!("foreground Daemon listens on TCP");
    };
    let mut client = open_daemon(&env, &endpoint);

    let mut extra = Map::new();
    extra.insert(
        "trace".to_owned(),
        json!({ "keep": "never", "frame_interval": 100 }),
    );
    let started = client.call(
        1,
        "run.start",
        &json!({
            "run_id": "no-trace",
            "settings": proving_ground_settings(&proving_ground, extra),
        }),
    );
    assert!(started.get("result").is_some(), "{started}");

    let page = opened(&client.call(2, "run.new_page", &json!({ "run_id": "no-trace" })));
    let url = proving_ground.url("catalog.test", "/catalog/1");
    let went = client.call(
        3,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": url }),
    );
    assert_eq!(went["result"]["response"]["status"], json!(200), "{went}");

    // Live `run.timeline` carries the `no_trace` mark immediately.
    let live_timeline = client.call(4, "run.timeline", &json!({ "run_id": "no-trace" }));
    assert_eq!(
        live_timeline["result"]["no_trace"]["mark"],
        json!("no_trace"),
        "{live_timeline}"
    );
    assert_eq!(
        live_timeline["result"]["no_trace"]["reason"],
        json!("never"),
        "{live_timeline}"
    );
    assert_eq!(live_timeline["result"]["steps"], json!([]));
    assert_eq!(live_timeline["result"]["ended"], json!(true));

    let finished = client.call(5, "run.finish", &json!({ "run_id": "no-trace" }));
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );
    assert!(
        has_no_trace_warning(&finished["result"]),
        "expected no_trace warning on finished RunReport: {finished}"
    );

    // `run.report` returns at once once the Run ended and carries the `no_trace` mark.
    let report = client.call(6, "run.report", &json!({ "run_id": "no-trace" }));
    assert!(
        has_no_trace_warning(&report["result"]),
        "expected no_trace warning on ended RunReport: {report}"
    );
    drop(client);

    // Zero trace folder or segment rows written.
    let layout = HomeLayout::of(env.home());
    assert!(
        !layout.run_folder("no-trace").join("trace").exists(),
        "trace.keep=never must not create a trace folder"
    );
    let run_db = Connection::open(layout.run_file("no-trace")).unwrap();
    let segment_count: i64 = run_db
        .query_row("SELECT COUNT(*) FROM trace_segments", [], |row| row.get(0))
        .unwrap();
    let (trace_keep, mark, reason): (String, Option<String>, Option<String>) = run_db
        .query_row(
            "SELECT trace_keep, no_trace_mark, no_trace_reason FROM trace_meta WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        (
            segment_count,
            trace_keep.as_str(),
            mark.as_deref(),
            reason.as_deref()
        ),
        (0, "never", Some("no_trace"), Some("never"))
    );

    // Rust SDK `RunView::timeline` reports `no_trace` and `RunView::trace` returns `None`.
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let collie = open_rust_sdk(&env, address).await;
        let run_id = RunId::parse("no-trace").unwrap();
        let view = collie.open_run(&run_id).unwrap();

        let timeline = view.timeline().await.unwrap().into_inner();
        let no_trace = timeline
            .no_trace
            .expect("expected no_trace mark for trace.keep=never");
        assert_eq!(no_trace.mark, "no_trace");
        assert_eq!(no_trace.reason, "never");
        assert_eq!(timeline.steps, Vec::new());
        assert!(timeline.ended);

        let trace = view.trace().await.unwrap();
        assert!(trace.is_none(), "trace.keep=never must yield None trace");

        view.close();
        collie.close().await.unwrap();
    });

    assert!(daemon.terminate());
}
