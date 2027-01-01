//! Exercise the public first-party drivers after a worker finishes its last RPC.
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::process::Command;

use goodfetch_bench::adapter::{AdapterTrialOutput, AdapterTrialSpec, WarmMessageOut};
use goodfetch_bench::chrome::EXPECTED_CHROME_VERSION_SPEC_KEY;
use goodfetch_bench::competitor::GuaranteeAxis;
use goodfetch_engine::browser_cache::{BuildPlatform, INSTALLED_BROWSER_LINK, Platform};
use goodfetch_protocol::settings::BROWSERS_PATH_VARIABLE;
use goodfetch_test_support::{CHROME_FOR_TESTING_BUILD, TestEnv, lay_out_browser_entry};
use serde_json::json;

use crate::common::engine_script::{
    ARTICLE, Exchange, RAW, cold, crawl_for, handled, hello, scripted_driver, warm,
};

#[cfg(target_os = "linux")]
mod cold_output;

const COLLIE: &str = "__competitor-collie";
const FOXHOUND: &str = "__competitor-foxhound";

fn extraction(env: &TestEnv, replace: bool) -> (Command, AdapterTrialSpec) {
    let mut greeting = hello();
    greeting.1["result"]["product"] = json!("collie");
    let [_, finish, _] = crawl_for("collie-extraction");
    let script = [
        greeting,
        (
            "run.start",
            json!({"result":{
                "run_id":"collie-extraction", "started_as":"new", "lifecycle":"running","needs":"collie"
            }}),
        ),
        ("run.new_page", json!({"result":{"page_id":"page-1"}})),
        (
            "page.goto",
            json!({"result":{"response":{"url":ARTICLE,"status":200}}}),
        ),
        (
            "page.read",
            json!({"result":{"url":ARTICLE,"values":{"title":"Article","paragraphs":["A","B","C"]}}}),
        ),
        finish,
    ];
    let (driver, mut spec) = browser_driver(env, "extraction", ARTICLE, &script, replace);
    spec.extract_main_content = true;
    (driver, spec)
}

fn browser_driver(
    env: &TestEnv,
    scenario: &str,
    seed: &str,
    script: &[Exchange],
    replace: bool,
) -> (Command, AdapterTrialSpec) {
    let (mut driver, mut spec) = scripted_driver(env, scenario, seed, script, 0);
    let cache = env.folder().join("browsers");
    let entry = lay_out_browser_entry(&cache, CHROME_FOR_TESTING_BUILD, "2026-01-05T09:00:00Z");
    let chrome = match Platform::current()
        .build_platform()
        .and_then(BuildPlatform::chrome_for_testing_executable)
    {
        Some(rel) => entry.join("files").join(rel),
        None => cache.join(INSTALLED_BROWSER_LINK),
    };
    fs::create_dir_all(chrome.parent().unwrap()).unwrap();
    let version = format!("Google Chrome for Testing {CHROME_FOR_TESTING_BUILD}");
    driver
        .env("PROBE_VERSION", &version)
        .env("PROBE_LOG", env.folder().join("probes"));
    fs::write(&chrome, include_bytes!("../../fixtures/chrome_probe.py")).unwrap();
    fs::set_permissions(&chrome, fs::Permissions::from_mode(0o700)).unwrap();
    if replace {
        fs::copy(&chrome, chrome.with_extension("next")).unwrap();
    }
    driver.env(BROWSERS_PATH_VARIABLE, cache);
    spec.extra
        .insert(EXPECTED_CHROME_VERSION_SPEC_KEY.into(), json!(version));
    (driver, spec)
}

#[rstest::rstest]
#[case::browser("browser", "http://page-load.test:8080/", COLLIE, "run.start")]
#[case::extraction("extraction", ARTICLE, COLLIE, "run.start")]
#[case::rendered(
    "rendered",
    "http://rendered.localhost:8080/sites/1/1",
    FOXHOUND,
    "crawl.start"
)]
fn browser_job_deadlines_follow_the_guarantee_axis(
    #[case] scenario: &str,
    #[case] seed: &str,
    #[case] adapter: &str,
    #[case] method: &'static str,
    #[values(GuaranteeAxis::Default, GuaranteeAxis::Matched)] axis: GuaranteeAxis,
) {
    let env = TestEnv::new();
    let mut greeting = hello();
    if adapter == COLLIE {
        greeting.1["result"]["product"] = json!("collie");
    }
    let script = [
        greeting,
        (
            method,
            json!({"error":{"code":-32000, "message":"stop after settings"}}),
        ),
    ];
    let (driver, mut spec) = browser_driver(&env, scenario, seed, &script, false);
    spec.guarantee_axis = axis;
    spec.profile_name = match axis {
        GuaranteeAxis::Default => "base-default",
        GuaranteeAxis::Matched => "base-matched",
    }
    .to_owned();
    spec.timeout_ms = 90_000;
    spec.render_js = scenario != "extraction";
    spec.extract_main_content = scenario == "extraction";
    let result = cold(&env, driver, &spec, adapter);
    assert!(!result.ok);
    let error = result.error.unwrap();
    assert!(error.contains("stop after settings"), "{error}");
    let log = fs::read_to_string(env.folder().join("requests.ndjson")).unwrap();
    let start: serde_json::Value = serde_json::from_str(log.lines().nth(1).unwrap()).unwrap();
    assert_eq!(start["method"], method);
    let timeout = &start["params"]["settings"]["timeout"];
    let expected = match axis {
        GuaranteeAxis::Default => serde_json::Value::Null,
        GuaranteeAxis::Matched => json!(90_000),
    };
    assert_eq!(timeout["launch"], expected);
    assert_eq!(timeout["navigation"], expected);
}

fn assert_retained(env: &TestEnv, result: &AdapterTrialOutput, url: &str) {
    assert!(!result.ok);
    assert_eq!(result.pages_fetched, 1);
    assert_eq!(result.items.len(), 1);
    assert_eq!(result.items[0].url, url);
    assert!(result.delivery_timing.is_some());
    let diagnostic = result.teardown_error.as_deref().unwrap();
    assert!(diagnostic.contains("shutdown"), "{diagnostic}");
    assert!(result.error.as_deref().unwrap().contains(diagnostic));
    assert!(!env.folder().join("escaped").exists());
    let closed = fs::File::open(env.folder().join("closed")).unwrap();
    closed.try_lock().expect("the worker still holds the file");
    assert_eq!(
        fs::read_to_string(env.folder().join("closed")).unwrap(),
        "0"
    );
}

// Invoke the driver directly so a controller timeout cannot mask a missing
// RPC deadline. A Default job retains the SDK-independent native read limit.
#[rstest::rstest]
#[case::matched(GuaranteeAxis::Matched, json!({"unanswered": true}), "waiting for `hello` reply")]
#[case::native(
    GuaranteeAxis::Default,
    json!({"error":{"code":-32000, "message":"native reply"}}),
    "native reply"
)]
fn the_first_rpc_uses_the_job_profile(
    #[case] axis: GuaranteeAxis,
    #[case] response: serde_json::Value,
    #[case] expected: &str,
    #[values(false, true)] persistent: bool,
) {
    let env = TestEnv::new();
    let script = [("hello", response)];
    let (driver, mut spec) = scripted_driver(&env, "raw", RAW, &script, 0);
    spec.guarantee_axis = axis;
    spec.timeout_ms = 1;

    let detail = if persistent {
        let (replies, _) = warm(driver, &spec, FOXHOUND, &["first"]);
        let [
            WarmMessageOut::Ready { .. },
            WarmMessageOut::Error { message, .. },
        ] = replies.as_slice()
        else {
            panic!("expected failed opening: {replies:?}")
        };
        message.clone()
    } else {
        cold(&env, driver, &spec, FOXHOUND).error.unwrap()
    };
    assert!(detail.contains(expected), "{detail}");
    assert!(!env.folder().join("escaped").exists());
}

fn raw() -> Vec<Exchange> {
    let mut script = vec![hello()];
    script.extend(crawl_for("compare-layer3"));
    script
}

// Hold a duplicate after the worker exits. The driver has to return its
// already-read diagnostic even though it cannot receive EOF on stderr.
#[cfg(target_os = "linux")]
fn with_stderr_writer<T>(env: &TestEnv, run: impl FnOnce() -> T) -> T {
    use std::io::{Read as _, Write as _};
    use std::os::fd::AsRawFd as _;

    let (mut reader, sender) = std::io::pipe().unwrap();
    let mut gate = fs::File::create_new(env.folder().join("hold-stderr")).unwrap();
    gate.lock().unwrap();
    write!(
        gate,
        "/proc/{}/fd/{}",
        std::process::id(),
        sender.as_raw_fd()
    )
    .unwrap();
    std::thread::scope(|scope| {
        let writer = scope.spawn(move || {
            let mut pid = [0; 4];
            reader.read_exact(&mut pid).unwrap();
            let pid = u32::from_be_bytes(pid);
            let handle = fs::OpenOptions::new()
                .write(true)
                .open(format!("/proc/{pid}/fd/2"))
                .unwrap();
            // The fixture can exit as soon as we have the duplicate.
            drop(gate);
            handle
        });
        let result = run();
        // Wake the reader even if the worker exited before sending its PID.
        drop(sender);
        drop(writer.join().unwrap());
        result
    })
}

#[cfg(target_os = "linux")]
#[rstest::rstest]
#[case::clean(0)]
#[case::failed(17)]
fn a_warm_exit_is_observable_even_while_another_stderr_writer_is_open(#[case] code: u8) {
    use std::time::Duration;

    use goodfetch_bench::PageCacheMode;
    use goodfetch_bench::adapter::{AdapterError, WarmAdapterSession};
    use goodfetch_bench::session::native_backend;

    use crate::common::driver::python_controller;
    use crate::common::engine_script::{controller_driver, crawl};

    python_controller(|| {
        let env = TestEnv::new();
        let (driver, profile) = controller_driver(&env);
        let mut script = vec![hello()];
        script.extend(crawl(1));
        script.extend(crawl(2));
        let (_, spec) = scripted_driver(&env, "raw", RAW, &script, code);
        let backend = native_backend();
        let mut session = WarmAdapterSession::start(
            backend.as_ref(),
            &driver,
            &profile,
            &[],
            PageCacheMode::Unchanged,
            Duration::from_secs(10),
        )
        .unwrap();
        for job in ["first", "second"] {
            let execution = session.run_trial(backend.as_ref(), job, &spec).unwrap();
            let output = execution.output.unwrap();
            assert!(output.ok, "{output:?}");
            assert_eq!(output.pages_fetched, 1);
            assert_eq!(output.items[0].url, RAW);
        }

        let close = with_stderr_writer(&env, || session.close());
        if code == 0 {
            assert_eq!(close.unwrap(), 0);
        } else {
            let Err(AdapterError::Protocol { detail, .. }) = close else {
                panic!("expected failed quit without survivors, got {close:?}");
            };
            assert!(detail.contains("17"), "{detail}");
            assert!(detail.contains("late-failure"), "{detail}");
            assert!(!detail.contains("discarded-prefix"));
        }
    });
}

#[cfg(target_os = "linux")]
#[rstest::rstest]
#[case::attached("raw", RAW, raw())]
#[case::handled("handled", ARTICLE, vec![handled()])]
fn late_exit_keeps_the_stderr_suffix_while_another_writer_is_open(
    #[case] scenario: &str,
    #[case] url: &str,
    #[case] script: Vec<Exchange>,
) {
    let env = TestEnv::new();
    let (driver, spec) = scripted_driver(&env, scenario, url, &script, 17);
    let result = with_stderr_writer(&env, || cold(&env, driver, &spec, FOXHOUND));
    assert!(!result.ok);
    assert_eq!(result.pages_fetched, 1);
    assert_eq!(result.items[0].url, url);
    let detail = result.teardown_error.unwrap();
    assert!(detail.contains("17"), "{detail}");
    assert!(detail.contains("late-failure"), "{detail}");
    assert!(!detail.contains("discarded-prefix"));
    assert!(result.error.unwrap().contains(&detail));
}

#[rstest::rstest]
#[case::ordinary(0, false, None)]
#[case::late_exit(17, false, Some("17"))]
#[case::stalled(0, true, Some("shutdown"))]
fn a_rejected_finish_keeps_its_own_diagnostic_and_the_worker_exit(
    #[case] exit_code: u8,
    #[case] hold: bool,
    #[case] expected_shutdown: Option<&str>,
) {
    let env = TestEnv::new();
    let [start, _, _] = crawl_for("compare-layer3");
    let script = [
        hello(),
        start,
        (
            "run.finish",
            json!({"error":{"code":-32000, "message":"fixture refused finish"}}),
        ),
    ];
    let (driver, spec) = scripted_driver(&env, "raw", RAW, &script, exit_code);
    if hold {
        fs::write(env.folder().join("hold"), "12").unwrap();
    }
    let result = cold(&env, driver, &spec, FOXHOUND);
    assert!(!result.ok);
    assert_eq!(result.pages_fetched, 0);
    assert_eq!(result.items, []);
    assert_eq!(
        result.http_client.unwrap().settings.request_timeout_ms,
        Some(41_500)
    );
    let error = result.error.unwrap();
    assert!(error.contains("fixture refused finish"), "{error}");
    if let Some(why) = expected_shutdown {
        let detail = result.teardown_error.expect("independent engine failure");
        assert!(detail.contains(why), "{detail}");
        assert!(error.contains(&detail), "{error}");
    } else {
        assert_eq!(result.teardown_error, None);
    }
    assert_eq!(
        fs::read_to_string(env.folder().join("closed")).unwrap(),
        exit_code.to_string()
    );
    assert!(!env.folder().join("escaped").exists());
}

#[rstest::rstest]
#[case::lost(serde_json::Value::Null)]
#[case::malformed(json!("{broken\n"))]
fn an_interrupted_rpc_does_not_invent_a_shutdown_failure(#[case] reply: serde_json::Value) {
    let env = TestEnv::new();
    let [start, _, _] = crawl_for("compare-layer3");
    let script = [hello(), start, ("run.finish", reply)];
    let (driver, spec) = scripted_driver(&env, "raw", RAW, &script, 0);
    let result = cold(&env, driver, &spec, FOXHOUND);
    assert!(!result.ok);
    assert!(result.error.unwrap().contains("run.finish"));
    assert_eq!(result.pages_fetched, 0);
    assert_eq!(result.teardown_error, None);
}

#[rstest::rstest]
#[case::attached("raw", RAW, raw(), None)]
#[case::consumer("handled", ARTICLE, vec![handled()], Some(1))]
fn a_worker_stalled_after_delivery_keeps_the_cold_reply(
    #[case] scenario: &str,
    #[case] url: &str,
    #[case] script: Vec<Exchange>,
    #[case] callbacks: Option<u64>,
) {
    let env = TestEnv::new();
    let (driver, spec) = scripted_driver(&env, scenario, url, &script, 0);
    fs::write(env.folder().join("hold"), "12").unwrap();
    let result = cold(&env, driver, &spec, FOXHOUND);
    assert_retained(&env, &result, url);
    assert_eq!(result.handler_calls, callbacks);
    assert_eq!(
        result.http_client.unwrap().settings.request_timeout_ms,
        Some(41_500)
    );
}

#[test]
fn a_stalled_cold_browser_keeps_its_reply_with_a_short_budget() {
    let env = TestEnv::new();
    let (driver, mut spec) = extraction(&env, false);
    spec.timeout_ms = 1_500;
    fs::write(env.folder().join("hold"), "1.5").unwrap();
    let result = cold(&env, driver, &spec, COLLIE);
    assert_retained(&env, &result, ARTICLE);
    assert!(result.browser_launched);
}

#[test]
fn a_stalled_browser_retains_its_reply_and_blocks_a_queued_job() {
    let env = TestEnv::new();
    let (driver, spec) = extraction(&env, false);
    fs::write(env.folder().join("hold"), "12").unwrap();
    let (replies, status) = warm(driver, &spec, COLLIE, &["first", "next"]);
    assert!(status.success());
    let [
        WarmMessageOut::Ready { .. },
        WarmMessageOut::Done { id, result },
        WarmMessageOut::Error {
            id: Some(refused), ..
        },
    ] = replies.as_slice()
    else {
        panic!("expected rejection after the first job: {replies:?}");
    };
    assert_eq!(id, "first");
    assert_eq!(refused, "next");
    assert_retained(&env, result, ARTICLE);
    assert!(result.browser_launched);
}

#[rstest::rstest]
#[case::cold_matched(false, GuaranteeAxis::Matched, Some("--connect-timeout-ms=41500"))]
#[case::warm_matched(true, GuaranteeAxis::Matched, Some("--connect-timeout-ms=41500"))]
#[case::cold_default(false, GuaranteeAxis::Default, None)]
#[case::warm_default(true, GuaranteeAxis::Default, None)]
fn a_handled_client_gets_the_connection_budget_only_for_matched_jobs(
    #[case] persistent: bool,
    #[case] axis: GuaranteeAxis,
    #[case] expected: Option<&str>,
) {
    let env = TestEnv::new();
    let (driver, mut spec) = browser_driver(&env, "handled", ARTICLE, &[handled()], false);
    spec.guarantee_axis = axis;
    if axis == GuaranteeAxis::Default {
        spec.profile_name = "base-default".into();
    }
    fs::File::create_new(env.folder().join("record-args")).unwrap();

    if persistent {
        let (replies, status) = warm(driver, &spec, FOXHOUND, &["job"]);
        assert!(status.success());
        assert!(
            matches!(&replies[..], [WarmMessageOut::Ready { .. }, WarmMessageOut::Done { result, .. }] if result.ok),
            "{replies:?}"
        );
    } else {
        let reply = cold(&env, driver, &spec, FOXHOUND);
        assert!(reply.ok, "{reply:?}");
    }

    let args = fs::read_to_string(env.folder().join("client-args.json")).unwrap();
    let args: Vec<String> = serde_json::from_str(&args).unwrap();
    assert_eq!(
        args.iter()
            .find(|arg| arg.starts_with("--connect-timeout-ms"))
            .map(String::as_str),
        expected
    );
}

#[test]
fn an_active_handled_crawl_can_outlast_the_shutdown_grace() {
    let env = TestEnv::new();
    let (driver, spec) = scripted_driver(&env, "handled", ARTICLE, &[handled()], 0);
    fs::write(env.folder().join("slow"), "").unwrap();
    let result = cold(&env, driver, &spec, FOXHOUND);
    assert!(result.ok, "{result:?}");
    assert_eq!(result.handler_calls, Some(1));
    assert_eq!(result.pages_fetched, 1);
    assert!(result.teardown_error.is_none());
}

#[test]
fn a_replaced_executable_is_rejected_then_probed_again_in_the_same_driver() {
    let env = TestEnv::new();
    let (driver, spec) = extraction(&env, true);
    let (replies, status) = warm(driver, &spec, COLLIE, &["changed", "stable"]);
    assert!(status.success());
    let [
        WarmMessageOut::Ready { .. },
        WarmMessageOut::Done {
            result: changed, ..
        },
        WarmMessageOut::Done { result: stable, .. },
    ] = replies.as_slice()
    else {
        panic!("expected two complete dispositions: {replies:?}");
    };
    assert_eq!(
        fs::read_to_string(env.folder().join("probes")).unwrap(),
        "--version\n--version\n"
    );
    assert!(!changed.ok);
    assert!(
        changed
            .error
            .as_deref()
            .is_some_and(|error| error.contains("changed during version probe")),
        "{changed:?}"
    );
    assert_eq!(changed.pages_fetched, 0);
    assert!(!changed.browser_launched);
    assert!(stable.ok, "{stable:?}");
    assert_eq!(stable.pages_fetched, 1);
    assert_eq!(stable.items[0].url, ARTICLE);
    assert!(stable.browser_launched);
}
