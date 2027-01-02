//! Script an Attached engine or the handled consumer under an isolated driver.

use std::io::Write as _;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::process::{Command, Stdio};

use goodfetch_bench::adapter::{
    AdapterTrialOutput, AdapterTrialSpec, WarmMessageIn, WarmMessageOut,
};
use goodfetch_bench::competitor::{CompileAxis, GuaranteeAxis, resolve_executable_on_path};
use goodfetch_protocol::catalog::PROTOCOL_VERSION;
use goodfetch_protocol::connection::HelloResult;
use goodfetch_protocol::foxhound::crawl::CrawlStarted;
use goodfetch_protocol::foxhound::outcomes::CrawlRequestOutcomes;
use goodfetch_protocol::run::RunReport;
use goodfetch_test_support::TestEnv;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

pub(crate) const RAW: &str = "http://realistic.localhost:8080/sites/1/1";
pub(crate) const ARTICLE: &str = "http://article.localhost:8080/sites/1/1";

// An object is a complete reply, null closes stdout and a string omits the LF.
pub(crate) type Exchange = (&'static str, Value);

fn rpc<T: DeserializeOwned>(method: &'static str, result: Value) -> Exchange {
    let reply = json!({ "result": result });
    serde_json::from_value::<T>(result).expect("reply must match the engine contract");
    (method, reply)
}

pub(crate) fn hello() -> Exchange {
    rpc::<HelloResult>(
        "hello",
        json!({
            "protocol_version": PROTOCOL_VERSION.to_string(),
            "product": "foxhound",
            "product_version": "0.0.0",
            "engine_instance": "warm-fixture",
        }),
    )
}

pub(crate) fn crawl(run: u8) -> [Exchange; 3] {
    crawl_for(&format!("compare-layer3-warm-{run}"))
}

pub(crate) fn crawl_for(run_id: &str) -> [Exchange; 3] {
    [
        rpc::<CrawlStarted>(
            "crawl.start",
            json!({
                "run_id": run_id, "started_as": "new", "lifecycle": "running", "needs": "foxhound",
            }),
        ),
        rpc::<RunReport>(
            "run.finish",
            json!({
                "run_id": run_id, "lifecycle": "finished", "verdict": "verified",
                "completeness": "complete", "started_at": "2026-12-13T00:00:00Z",
                "ended_at": "2026-12-13T00:00:01Z", "warnings": [],
                "usage": {
                    "model": {
                        "calls": 0, "tokens": 0, "input_tokens": 0, "cache_read_tokens": 0,
                        "cache_write_tokens": 0, "output_tokens": 0, "reasoning_tokens": 0, "price": null,
                    },
                    "browser_time": 0, "proxy_bytes": 0, "requests": 1,
                    "paid_fetches": [], "other": [], "limits": [],
                },
                "requests": {"succeeded": 1, "failed": 0, "skipped": 0, "blocked": 0, "pending": 0},
                "records": [],
            }),
        ),
        rpc::<CrawlRequestOutcomes>(
            "run.outcomes",
            json!({
                "outcomes": [{
                    "position": 1, "request": {"id": "a", "url": RAW, "label": "page", "depth": 0},
                    "attempts": 1, "errors": [], "ended_at": "2026-12-13T00:00:01Z",
                    "kind": "succeeded", "records": [],
                }],
                "next": 1, "ended": true,
            }),
        ),
    ]
}

pub(crate) fn handled() -> Exchange {
    (
        "read",
        json!({
            "ok": true, "error": null, "browser_launched": false, "handled_mode": "read",
            "crawl_dispatched": true,
            "handler_calls": 1, "pages_fetched": 1, "elapsed_ms": 8.0,
            "items": [{
                "url": ARTICLE, "status": 200, "title": "Article", "format": "fields", "bytes": 0,
                "fields": {
                    "title": "Article", "name": "Book", "id": "1", "home": "/sites/1/1",
                    "home_label": "Home", "header": "Header", "nav": "Index", "footer": "Footer",
                    "first_child": null, "first_child_name": null,
                    "second_child": null, "second_child_name": null,
                    "paragraph_1": "A", "paragraph_2": "B", "paragraph_3": "C", "paragraph_4": null,
                    "paragraph_5": null, "paragraph_6": null, "paragraph_7": null, "paragraph_8": null,
                },
            }],
            "delivery_timing": {
                "first_result_ms": 7.0, "last_consumed_ms": 7.0,
                "close_completed_ms": 8.0, "steady_rate_per_sec": null,
            },
        }),
    )
}

#[cfg(target_os = "linux")]
pub(crate) fn controller_driver(
    env: &TestEnv,
) -> (
    goodfetch_bench::competitor::LoadedCompetitor,
    goodfetch_bench::competitor::ProfileMapping,
) {
    use std::path::Path;

    use goodfetch_bench::competitor::{
        default_registry_dir, default_workspace_root, load_competitor_dir,
    };

    use crate::common::driver::PYTHON;

    // The controller runs with a private PATH.
    let bin = std::env::var_os("PATH").unwrap();
    symlink(
        std::env::var_os(PYTHON).unwrap(),
        Path::new(&bin).join("python3"),
    )
    .unwrap();
    let root = env.folder();
    let workspace = default_workspace_root();
    let mut driver = load_competitor_dir(
        &default_registry_dir(&workspace).join("foxhound"),
        &workspace,
    )
    .unwrap();
    crate::bench_bin()
        .to_str()
        .unwrap()
        .clone_into(&mut driver.manifest.run_cmd.default[0]);
    let mut profile = driver
        .manifest
        .profiles
        .get(CompileAxis::Base, GuaranteeAxis::Matched)
        .unwrap()
        .clone();
    profile
        .env
        .insert("PATH".into(), root.to_str().unwrap().into());
    (driver, profile)
}

pub(crate) fn scripted_driver(
    env: &TestEnv,
    scenario: &str,
    seed: &str,
    script: &[Exchange],
    quit_code: u8,
) -> (Command, AdapterTrialSpec) {
    let dir = env.folder();
    let engine = dir.join("engine");
    let python = resolve_executable_on_path("python3").expect("python3");
    symlink(&python, dir.join("python3")).unwrap();
    std::fs::write(&engine, include_bytes!("../../fixtures/warm_session.py")).unwrap();
    std::fs::set_permissions(&engine, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(
        dir.join("session.json"),
        serde_json::to_vec(&(script, quit_code)).unwrap(),
    )
    .unwrap();
    let spec = AdapterTrialSpec {
        scenario: scenario.to_owned(),
        seed_url: seed.to_owned(),
        proving_ground_addr: "127.0.0.1:8080".to_owned(),
        expected_pages: 1,
        concurrency: 1,
        compile_axis: CompileAxis::Base,
        guarantee_axis: GuaranteeAxis::Matched,
        profile_name: "base-matched".to_owned(),
        respect_robots: false,
        render_js: false,
        extract_main_content: false,
        // Longer than the engine's default first-byte deadline.
        timeout_ms: 41_500,
        extra: [("shipped_bin".to_owned(), json!(engine))].into(),
    };
    let mut driver = env.process_command(crate::bench_bin());
    driver.env("PATH", dir);
    if scenario == "handled" {
        // Supply a local, scripted consumer on Node's stdin/stdout boundary.
        symlink(&python, dir.join("node")).expect("script runner");
        driver.env("GOODFETCH_BENCH_HANDLED_SCRIPT", &engine);
    }
    (driver, spec)
}

pub(crate) fn cold(
    env: &TestEnv,
    mut driver: Command,
    spec: &AdapterTrialSpec,
    adapter: &str,
) -> AdapterTrialOutput {
    let input = env.folder().join("spec.json");
    let output = env.folder().join("output.json");
    std::fs::write(&input, serde_json::to_vec(spec).unwrap()).unwrap();
    let status = driver
        .args([adapter, "--spec"])
        .arg(&input)
        .arg("--out")
        .arg(&output)
        .status()
        .unwrap();
    assert!(status.success());
    serde_json::from_slice(&std::fs::read(output).unwrap()).unwrap()
}

pub(crate) fn warm(
    mut driver: Command,
    spec: &AdapterTrialSpec,
    adapter: &str,
    ids: &[&str],
) -> (Vec<WarmMessageOut>, std::process::ExitStatus) {
    let mut driver = driver
        .args([adapter, "--warm"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start warm driver");
    let mut input = Vec::new();
    for &id in ids {
        let run = WarmMessageIn::Run {
            id: id.to_owned(),
            spec: spec.clone(),
        };
        serde_json::to_writer(&mut input, &run).expect("encode run");
        input.push(b'\n');
    }
    serde_json::to_writer(&mut input, &WarmMessageIn::Quit).unwrap();
    input.push(b'\n');
    driver
        .stdin
        .take()
        .expect("piped driver stdin")
        .write_all(&input)
        .expect("send runs");
    let output = driver.wait_with_output().expect("warm driver stopped");
    let replies: Vec<WarmMessageOut> = String::from_utf8(output.stdout)
        .expect("UTF-8")
        .lines()
        .map(|line| serde_json::from_str(line).expect("warm reply"))
        .collect();
    (replies, output.status)
}
