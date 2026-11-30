//! Foxhound's Rust SDK logging (ADR 0078; issue 1505): library records,
//! resume/ended-run logs, pressed-harder `weakened` warnings and re-emitted
//! Attached-engine stderr go to the program's `tracing` subscriber under
//! `goodfetch::` targets, never to standard output (`StrictStdout`, #361);
//! with no subscriber nothing is installed or written; and on a Daemon the
//! per-connection level read at `connect()` filters the engine's `$/log`
//! events.
#![expect(
    clippy::disallowed_types,
    reason = "integration tests coordinate crawl stops with standard synchronization primitives"
)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{Cursor, Write as _};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_collie_client::logging::{self, engine_log_level};
use goodfetch_collie_client::transport::{AttachedEngine, Endpoint, Network};
use goodfetch_collie_client::{ClientConnection, ConnectionRuntime};
use goodfetch_foxhound::settings::{
    Settings, egress, fetch, network, politeness, site_preferences,
};
use goodfetch_foxhound::{
    ConnectOptions, Crawl, CrawlContext, EngineChoice, Foxhound, RunId, Seed,
};
use goodfetch_protocol::catalog::{PROTOCOL_VERSION, Product};
use goodfetch_protocol::connection::{HelloParams, ProductVersion, Surface};
use goodfetch_protocol::log::LogLevel;
use goodfetch_protocol::run::{Lifecycle, StartedAs};
use goodfetch_test_support::{
    CapturedLog, ProvingGround, StrictStdout, TestEnv, capturing, cli, real_time_runtime,
    run_host_test,
};
use serde_json::{Value, json};
use tokio::sync::{Notify, oneshot};
use tracing::Level;
use tracing::subscriber::with_default;

/// The Proving ground's seed for these tests.
const SEED: u64 = 1505;

/// Foxhound's executable, for Daemon and Attached-engine checks.
const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");

/// Environment variable passing the Proving ground host map JSON to a host test.
const HOST_RESOLVE: &str = "GF_TEST_1505_RESOLVE";
/// Environment variable passing the first crawl URL to a host test.
const HOST_URL_1: &str = "GF_TEST_1505_URL_1";
/// Environment variable passing the second crawl URL to a host test.
const HOST_URL_2: &str = "GF_TEST_1505_URL_2";
/// Environment variable passing the Foxhound executable path to a host test.
const HOST_FOXHOUND_BIN: &str = "GF_TEST_1505_FOXHOUND_BIN";
/// Environment variable passing the output file where a host test writes its captured logs.
const HOST_LOG_OUT: &str = "GF_TEST_1505_LOG_OUT";

/// Stops the test home's Daemon when the test ends.
struct StopsTheDaemon<'env>(&'env TestEnv);

impl Drop for StopsTheDaemon<'_> {
    fn drop(&mut self) {
        let _ = cli(self.0, FOXHOUND).args(["daemon", "stop"]).run();
    }
}

/// Builds HTTP-tier Proving ground settings from a serialized host->address map.
fn settings_from_resolve(resolve_json: &str) -> Settings {
    let raw: BTreeMap<String, String> = serde_json::from_str(resolve_json).unwrap();
    let resolve: BTreeMap<String, Vec<String>> = raw
        .into_iter()
        .map(|(host, address)| (host, vec![address]))
        .collect();
    let hosts: Vec<String> = resolve.keys().cloned().collect();
    Settings::new()
        .set(network::RESOLVE, resolve)
        .set(egress::PRIVATE_RANGES, hosts)
        .set(fetch::TIER, fetch::Tier::Http)
}

/// Asserts via `StrictStdout` (#361) that a child process wrote zero bytes to stdout.
fn assert_strict_stdout_empty(stdout: &str, stderr: &str) {
    let mut strict = StrictStdout::new(
        Cursor::new(stdout.as_bytes().to_vec()),
        Cursor::new(stderr.as_bytes().to_vec()),
    );
    let first = strict
        .try_next()
        .expect("child process stdout must never carry non-JSON-RPC log lines");
    assert_eq!(
        first, None,
        "child process stdout must stay completely empty"
    );
}

/// Lines in `log` whose content contains `needle`.
fn lines_with(log: &CapturedLog, needle: &str) -> Vec<String> {
    String::from_utf8(log.written())
        .unwrap()
        .lines()
        .filter(|line| line.contains(needle))
        .map(str::to_owned)
        .collect()
}

/// Runs a Foxhound crawl in a child process with a custom `tracing` subscriber
/// listening only on `goodfetch::` targets, verifying that library records,
/// resume/ended-run logs, pressed-harder `weakened` warnings and re-emitted
/// engine stderr all reach the subscriber while stdout stays completely empty
/// (`StrictStdout`, #361).
/// Covers: story:11-1122
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "reads the temporary log file written by the child host test"
)]
fn crawl_delivers_library_records_resume_ended_weakened_and_engine_stderr_with_strict_stdout_empty()
{
    let env = TestEnv::new();
    let site = ProvingGround::start(&env, SEED).unwrap();
    let url1 = site.url("sitemap-seed.test", "/books/1");
    let url2 = site.url("sitemap-seed.test", "/books/2");
    let resolve_json = serde_json::to_string(&site.description().resolve).unwrap();
    let log_out = env.folder().join("captured-goodfetch.log");

    let host = run_host_test(
        &env,
        "sdk::logging::custom_logger_crawl_host",
        &[
            (HOST_RESOLVE, resolve_json.as_ref()),
            (HOST_URL_1, url1.as_ref()),
            (HOST_URL_2, url2.as_ref()),
            (HOST_FOXHOUND_BIN, FOXHOUND.as_ref()),
            (HOST_LOG_OUT, log_out.as_os_str()),
        ],
    )
    .unwrap();

    assert!(
        host.status.success(),
        "child host test failed: stdout={:?}, stderr={:?}",
        host.stdout,
        host.stderr
    );
    assert_strict_stdout_empty(&host.stdout, &host.stderr);
    assert_eq!(host.stderr, "", "custom-logger host must not write stderr");

    let captured = std::fs::read_to_string(&log_out).unwrap();
    assert!(
        captured.contains("INFO goodfetch::client: connect() reached its engine"),
        "expected connect info under goodfetch::client:\n{captured}"
    );
    assert!(
        captured.contains("INFO goodfetch::client::run:")
            && captured.contains(r#"started_as="resumed""#),
        "expected resumed info under goodfetch::client::run:\n{captured}"
    );
    assert!(
        captured.contains("WARN goodfetch::client::run:")
            && captured.contains(r#"started_as="ended""#),
        "expected ended warning under goodfetch::client::run:\n{captured}"
    );
    assert!(
        captured.contains("WARN goodfetch::controls:")
            && captured.contains("politeness.domain.concurrency")
            && captured.contains("site_preferences.respect_robots_txt"),
        "expected pressed-harder weakened warnings under goodfetch::controls:\n{captured}"
    );
    assert!(
        captured.contains("WARN goodfetch::client:")
            && captured.contains("the Attached engine wrote to its stderr"),
        "expected re-emitted engine stderr warning under goodfetch::client:\n{captured}"
    );
}

/// Runs the stop -> resume -> ended crawl cycle on `foxhound` with pressed-harder settings.
async fn run_stop_resume_ended_crawl(
    foxhound: &Foxhound,
    run_id: &RunId,
    url1: &str,
    url2: &str,
    pressed: &Settings,
) {
    // 1. Start with pressed-harder settings, stop mid-crawl so we can resume.
    let entered = Arc::new(Notify::new());
    let entered_h = Arc::clone(&entered);
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let release_rx = Arc::new(tokio::sync::Mutex::new(Some(release_rx)));
    let release_h = Arc::clone(&release_rx);
    let url2_enqueue = url2.to_owned();

    let mut crawl1 = Crawl::new();
    let first1 = crawl1.label::<()>("first").unwrap();
    let second1 = crawl1.label::<()>("second").unwrap();
    let second1_h = second1.clone();
    crawl1
        .handle(&first1, move |ctx: CrawlContext<()>| {
            let entered = Arc::clone(&entered_h);
            let release_rx = Arc::clone(&release_h);
            let url2 = url2_enqueue.clone();
            let second = second1_h.clone();
            async move {
                ctx.enqueue(&url2, &second, ()).await.unwrap();
                entered.notify_one();
                if let Some(rx) = release_rx.lock().await.take() {
                    let _ = rx.await;
                }
                Ok(())
            }
        })
        .unwrap();
    crawl1
        .handle(&second1, |_ctx: CrawlContext<()>| async { Ok(()) })
        .unwrap();

    let run1 = foxhound
        .start_crawl(&crawl1, [Seed::new(url1, &first1, ())])
        .run_id(run_id)
        .settings(pressed.clone())
        .await
        .unwrap();
    assert_eq!(run1.started_as(), StartedAs::New);

    let serve_fut = crawl1.serve(&run1);
    let stop_fut = async {
        entered.notified().await;
        let stop_call = run1.stop();
        let _ = release_tx.send(());
        stop_call.await.unwrap()
    };
    let (serve_report, stop_report) = tokio::join!(serve_fut, stop_fut);
    assert_eq!(serve_report.unwrap().report.lifecycle, Lifecycle::Stopped);
    assert_eq!(stop_report.report.lifecycle, Lifecycle::Stopped);
    run1.run().close().await.unwrap();

    // 2. Resume the stopped crawl -> logs `started_as="resumed"` at INFO.
    let mut crawl2 = Crawl::new();
    let first2 = crawl2.label::<()>("first").unwrap();
    let second2 = crawl2.label::<()>("second").unwrap();
    crawl2
        .handle(&first2, |_ctx: CrawlContext<()>| async { Ok(()) })
        .unwrap();
    crawl2
        .handle(&second2, |_ctx: CrawlContext<()>| async { Ok(()) })
        .unwrap();

    let run2 = foxhound
        .start_crawl(&crawl2, [Seed::new(url1, &first2, ())])
        .run_id(run_id)
        .settings(pressed.clone())
        .await
        .unwrap();
    assert_eq!(run2.started_as(), StartedAs::Resumed);
    let finished = crawl2.serve(&run2).await.unwrap();
    assert_eq!(finished.report.lifecycle, Lifecycle::Finished);
    run2.run().close().await.unwrap();

    // 3. Start the ended crawl again -> logs `started_as="ended"` at WARN.
    let run3 = foxhound
        .start_crawl(&crawl2, [Seed::new(url1, &first2, ())])
        .run_id(run_id)
        .settings(pressed.clone())
        .await
        .unwrap();
    assert_eq!(run3.started_as(), StartedAs::Ended);
    run3.run().close().await.unwrap();
}

/// Child host test for `crawl_delivers_library_records_resume_ended_weakened_and_engine_stderr_with_strict_stdout_empty`.
#[test]
#[ignore = "run as a child by sdk::logging::crawl_delivers_library_records_resume_ended_weakened_and_engine_stderr_with_strict_stdout_empty"]
#[expect(
    clippy::disallowed_methods,
    reason = "host test reads its parent-provided environment and writes its captured log to a file"
)]
fn custom_logger_crawl_host() {
    let (subscriber, log) = capturing(&[("goodfetch", Level::INFO)]);
    tracing::subscriber::set_global_default(subscriber).unwrap();

    let environment: BTreeMap<OsString, OsString> = std::env::vars_os().collect();
    let resolve_json = std::env::var(HOST_RESOLVE).unwrap();
    let url1 = std::env::var(HOST_URL_1).unwrap();
    let url2 = std::env::var(HOST_URL_2).unwrap();
    let foxhound_bin = PathBuf::from(std::env::var(HOST_FOXHOUND_BIN).unwrap());
    let log_out = PathBuf::from(std::env::var(HOST_LOG_OUT).unwrap());

    let run_id = RunId::parse("rust-logs-crawl").unwrap();
    let pressed = Settings::new()
        .set(politeness::domain::CONCURRENCY, 2)
        .set(site_preferences::RESPECT_ROBOTS_TXT, false);

    real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(
            ConnectOptions::default()
                .environment(environment.clone())
                .settings(settings_from_resolve(&resolve_json)),
        )
        .await
        .unwrap();
        run_stop_resume_ended_crawl(&foxhound, &run_id, &url1, &url2, &pressed).await;
        foxhound.close().await.unwrap();

        // Open an Attached `goodfetch-foxhound` engine so its stderr lines
        // are piped and re-emitted under `goodfetch::client` at WARN.
        let hello = HelloParams {
            needs: Some(Product::Foxhound),
            log_level: Some(LogLevel::Info),
            ..HelloParams::new(
                Surface::Rust,
                ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap(),
            )
        };
        let (attached, _said) = ClientConnection::open(
            ConnectionRuntime::driven(tokio::runtime::Handle::current()),
            &Network::Os,
            &Endpoint::Attached(AttachedEngine {
                executable: foxhound_bin,
                environment,
            }),
            hello,
        )
        .await
        .unwrap();
        attached.start().await.unwrap().finish().await.unwrap();
        attached.close().await.unwrap();
    });

    std::fs::write(&log_out, log.written()).unwrap();
}

/// Whether `message` is a `$/log` warn notification from `goodfetch::controls`
/// naming `politeness.domain.concurrency`.
fn is_politeness_weakened_log(message: &Value) -> bool {
    if message.get("method").and_then(Value::as_str) != Some("$/log") {
        return false;
    }
    let params = &message["params"];
    params.get("level").and_then(Value::as_str) == Some("warn")
        && params.get("target").and_then(Value::as_str) == Some("goodfetch::controls")
        && params
            .get("message")
            .and_then(Value::as_str)
            .is_some_and(|m| m.contains("politeness.domain.concurrency"))
}

/// Starts `goodfetch-foxhound attached-engine` at `trace` logging wrapped in
/// `StrictStdout::of(&process)` (#361): every line on stdout is valid JSON-RPC,
/// the `weakened` warning arrives as a `$/log` notification, and trace logs
/// stay on stderr alone.
/// Covers: story:11-1122
#[test]
fn attached_foxhound_engine_stdout_passes_strict_stdout_at_trace_during_crawl() {
    let env = TestEnv::new();
    env.user_configuration("log.level = \"trace\"\n");
    let site = ProvingGround::start(&env, SEED).unwrap();
    let url = site.url("sitemap-seed.test", "/books/1");
    let resolve: BTreeMap<String, Vec<String>> = site
        .description()
        .resolve
        .iter()
        .map(|(host, address)| (host.clone(), vec![address.clone()]))
        .collect();
    let hosts: Vec<String> = resolve.keys().cloned().collect();

    let mut command = env.process_command(FOXHOUND);
    command.arg("attached-engine").stderr(Stdio::piped());
    let process = env.spawn(&mut command).unwrap();
    let mut stdin = process.child().stdin.take().unwrap();
    let mut strict = StrictStdout::of(&process).unwrap();

    let send = |stdin: &mut std::process::ChildStdin, value: &Value| {
        writeln!(stdin, "{value}").unwrap();
        stdin.flush().unwrap();
    };
    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "hello",
            "params": {
                "protocol_version": PROTOCOL_VERSION,
                "product_version": env!("CARGO_PKG_VERSION"),
                "surface": "rust",
                "needs": "foxhound",
                "log_level": "warn",
            }
        }),
    );

    let (mut saw_hello, mut saw_weakened_log, mut saw_finish) = (false, false, false);
    let mut run_id: Option<String> = None;
    for message in &mut strict {
        if is_politeness_weakened_log(&message) {
            saw_weakened_log = true;
            continue;
        }
        if message.get("id") == Some(&json!(1)) {
            assert!(message.get("result").is_some(), "{message}");
            saw_hello = true;
            send(
                &mut stdin,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "crawl.start",
                    "params": {
                        "declaration": { "labels": [{ "name": "page" }] },
                        "seeds": [{ "url": url, "label": "page" }],
                        "settings": {
                            "fetch": { "tier": "http" },
                            "network": { "resolve": resolve },
                            "egress": { "private_ranges": hosts },
                            "politeness": { "domain": { "concurrency": 2 } },
                        },
                    }
                }),
            );
        } else if message.get("id") == Some(&json!(2)) {
            let id = message["result"]["run_id"]
                .as_str()
                .expect("crawl.start must return run_id")
                .to_owned();
            run_id = Some(id.clone());
            send(
                &mut stdin,
                &json!({ "jsonrpc": "2.0", "id": 3, "method": "run.finish", "params": { "run_id": id } }),
            );
        } else if message.get("id") == Some(&json!(3)) {
            assert!(message.get("result").is_some(), "{message}");
            saw_finish = true;
            break;
        }
    }

    drop(stdin);
    for message in &mut strict {
        if is_politeness_weakened_log(&message) {
            saw_weakened_log = true;
        }
    }
    let stderr = strict.stderr_to_end();
    let status = process.wait_within(Duration::from_secs(10)).unwrap();
    assert!(status.is_some_and(|s| s.success()), "stderr:\n{stderr}");
    assert!(saw_hello && run_id.is_some() && saw_finish);
    assert!(
        saw_weakened_log,
        "expected $/log warn for goodfetch::controls; stderr:\n{stderr}"
    );
    assert!(
        !stderr.is_empty(),
        "trace-level Attached engine should write trace logs to stderr, never stdout"
    );
}

/// On a real `goodfetch-foxhound` Daemon, the per-connection level read at
/// `connect()` filters the engine's `$/log` events under `goodfetch::engine::*`.
/// Covers: story:11-1122
#[test]
fn daemon_connection_level_set_at_connect_filters_engines_logs_under_goodfetch_targets() {
    let env = TestEnv::new();
    env.user_configuration("daemon.idle_timeout = 60000\n");
    let site = ProvingGround::start(&env, SEED).unwrap();
    let url = site.url("sitemap-seed.test", "/books/1");

    let started = cli(&env, FOXHOUND).args(["daemon", "start"]).run().unwrap();
    assert_eq!(started.exit, Some(0), "{}", started.stderr);
    let _stop = StopsTheDaemon(&env);

    let runtime = real_time_runtime();
    let host_addr = site.description().resolve["sitemap-seed.test"].clone();
    let crawl_settings = || {
        Settings::new()
            .set(
                network::RESOLVE,
                BTreeMap::from([("sitemap-seed.test".to_owned(), vec![host_addr.clone()])]),
            )
            .set(egress::PRIVATE_RANGES, vec!["sitemap-seed.test".to_owned()])
            .set(fetch::TIER, fetch::Tier::Http)
            .set(politeness::domain::CONCURRENCY, 2)
    };
    let daemon_options = || {
        ConnectOptions::default()
            .environment(env.env_os())
            .engine(EngineChoice::Daemon)
    };
    let run_pressed_crawl = async |foxhound: &Foxhound, id: &str| {
        let mut crawl = Crawl::new();
        let page = crawl.label::<()>("page").unwrap();
        crawl
            .handle(&page, |_ctx: CrawlContext<()>| async { Ok(()) })
            .unwrap();
        let run_id = RunId::parse(id).unwrap();
        let run = foxhound
            .start_crawl(&crawl, [Seed::new(&url, &page, ())])
            .run_id(&run_id)
            .settings(crawl_settings())
            .await
            .unwrap();
        let report = crawl.serve(&run).await.unwrap();
        assert_eq!(report.report.lifecycle, Lifecycle::Finished);
        run.run().close().await.unwrap();
    };

    // 1. At ERROR: `connect()` asks for `error`, so `weakened` WARN and INFO
    //    engine logs are filtered out.
    let (at_error, error_log) = capturing(&[("goodfetch", Level::ERROR)]);
    with_default(at_error, || {
        assert_eq!(engine_log_level(), LogLevel::Error);
        runtime.block_on(async {
            let foxhound = Foxhound::connect(daemon_options()).await.unwrap();
            run_pressed_crawl(&foxhound, "daemon-level-error").await;
            foxhound.close().await.unwrap();
        });
    });
    assert_eq!(
        lines_with(&error_log, "WARN goodfetch::engine"),
        Vec::<String>::new(),
        "ERROR connection must not receive WARN $/log events"
    );
    assert_eq!(
        lines_with(&error_log, "INFO goodfetch::engine"),
        Vec::<String>::new(),
        "ERROR connection must not receive INFO $/log events"
    );

    // 2. At WARN: `connect()` asks for `warn`, so `goodfetch::engine::controls`
    //    WARN arrives and INFO/DEBUG engine logs are filtered out.
    let (at_warn, warn_log) = capturing(&[("goodfetch", Level::WARN)]);
    with_default(at_warn, || {
        assert_eq!(engine_log_level(), LogLevel::Warn);
        runtime.block_on(async {
            let foxhound = Foxhound::connect(daemon_options()).await.unwrap();
            run_pressed_crawl(&foxhound, "daemon-level-warn").await;
            // Give the reading task a moment to deliver trailing `$/log` events before close.
            let mut waited = 0;
            while lines_with(&warn_log, "goodfetch::engine::controls").is_empty() && waited < 200 {
                tokio::time::sleep(Duration::from_millis(10)).await;
                waited += 1;
            }
            foxhound.close().await.unwrap();
        });
    });
    let control_warns = lines_with(&warn_log, "WARN goodfetch::engine::controls:");
    assert!(
        control_warns
            .iter()
            .any(|line| line.contains("politeness.domain.concurrency")),
        "WARN connection must receive weakened warning under goodfetch::engine::controls: {control_warns:#?}"
    );
    assert_eq!(
        lines_with(&warn_log, "INFO goodfetch::engine"),
        Vec::<String>::new(),
        "WARN connection must not receive INFO $/log events"
    );
    assert_eq!(
        lines_with(&warn_log, "DEBUG goodfetch::engine"),
        Vec::<String>::new(),
        "WARN connection must not receive DEBUG $/log events"
    );

    // 3. Verify `logging::ENGINE` constant matches the relayed target prefix.
    assert!(control_warns[0].contains(logging::ENGINE));
}

/// A Foxhound crawl with no `tracing` subscriber installs none and writes
/// nothing to stdout (`StrictStdout`) or stderr.
/// Covers: story:11-1122
#[test]
fn unlogged_foxhound_crawl_installs_no_subscriber_and_writes_nothing() {
    let env = TestEnv::new();
    let site = ProvingGround::start(&env, SEED).unwrap();
    let url = site.url("sitemap-seed.test", "/books/1");
    let resolve_json = serde_json::to_string(&site.description().resolve).unwrap();

    let host = run_host_test(
        &env,
        "sdk::logging::unlogged_foxhound_host",
        &[
            (HOST_RESOLVE, resolve_json.as_ref()),
            (HOST_URL_1, url.as_ref()),
        ],
    )
    .unwrap();

    assert!(
        host.status.success(),
        "unlogged host failed: stdout={:?}, stderr={:?}",
        host.stdout,
        host.stderr
    );
    assert_strict_stdout_empty(&host.stdout, &host.stderr);
    assert_eq!(host.stderr, "", "unlogged host must not write stderr");
}

/// Child host test with no subscriber running a pressed-harder Foxhound crawl.
#[test]
#[ignore = "run as a child by sdk::logging::unlogged_foxhound_crawl_installs_no_subscriber_and_writes_nothing"]
#[expect(
    clippy::disallowed_methods,
    reason = "host test reads its parent-provided environment"
)]
fn unlogged_foxhound_host() {
    let environment: BTreeMap<OsString, OsString> = std::env::vars_os().collect();
    let resolve_json = std::env::var(HOST_RESOLVE).unwrap();
    let url = std::env::var(HOST_URL_1).unwrap();

    real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(
            ConnectOptions::default()
                .environment(environment)
                .settings(settings_from_resolve(&resolve_json)),
        )
        .await
        .unwrap();
        let mut crawl = Crawl::new();
        let page = crawl.label::<()>("page").unwrap();
        crawl
            .handle(&page, |_ctx: CrawlContext<()>| async { Ok(()) })
            .unwrap();
        let run = foxhound
            .start_crawl(&crawl, [Seed::new(&url, &page, ())])
            .settings(Settings::new().set(politeness::domain::CONCURRENCY, 2))
            .await
            .unwrap();
        let report = crawl.serve(&run).await.unwrap();
        assert_eq!(report.report.lifecycle, Lifecycle::Finished);
        run.run().close().await.unwrap();
        foxhound.close().await.unwrap();
    });

    assert!(
        !tracing::dispatcher::has_been_set(),
        "SDK must never install a tracing subscriber"
    );
}
