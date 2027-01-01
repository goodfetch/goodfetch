//! End-to-end CLI tests for the Collie `browser-cdp` Layer 1 brick family
//! (#4167), parameterized with `rstest` named cases.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use goodfetch_bench::adapter::{AdapterTrialOutput, AdapterTrialSpec};
use goodfetch_bench::chrome::{
    CHROME_BIN_ENV, CanonicalChrome, inject_canonical_chrome_env,
    inject_expected_chrome_version_spec, resolve_canonical_chrome,
};
use goodfetch_bench::compare::collie::{
    COLLIE_ACTION_TIMEOUT_MS, COLLIE_GUARD_OFF_ARM, COLLIE_GUARD_ON_ARM, COLLIE_SCENARIO_NAME,
    CollieGuardMode, collie_actionability_tasks, collie_smoke_actionability_tasks,
    verify_collie_same_work,
};
use goodfetch_bench::competitor::{
    CompileAxis, GuaranteeAxis, LifecycleKind, default_registry_dir, default_workspace_root,
    load_competitor_dir, resolve_executable_on_path,
};
use goodfetch_bench::proving_ground::ProvingGroundHandle;
use goodfetch_bench::schema::TrialMode;
use goodfetch_bench::types::ExecutionClass;
use goodfetch_bench::validate::{ValidateRequest, validate_competitor};
#[cfg(target_os = "linux")]
use goodfetch_bench::witness::rendered::BrowserLifetimeCondition;
use goodfetch_engine::browser_cache::{BuildPlatform, Platform};
use goodfetch_test_support::{BrowserCacheError, OracleSubmission, ROUTES, TestEnv, ToolStatus};
use rstest::rstest;
use serde_json::json;
use tempfile::TempDir;

use crate::common::private_chrome_cache;
use crate::{bench_bin, run_and_parse, run_wall_and_parse};

#[rstest]
#[case::c1_encode_decode("browser-cdp/c1-encode-decode", 16)]
#[case::c2_isolated_world("browser-cdp/c2-isolated-world", 24)]
#[case::c3_guard_check("browser-cdp/c3-guard-check", 16)]
#[case::c5_fetch_vs_relay("browser-cdp/c5-fetch-vs-relay", 16)]
#[case::c7_page_spare_reuse("browser-cdp/c7-page-spare-reuse", 16)]
#[case::pool_recycle("browser-cdp/pool-recycle", 8)]
fn browser_cdp_brick_runs_real_goodfetch_cdp_in_counted_mode(
    #[case] target: &str,
    #[case] scale: u64,
) {
    let scale_str = scale.to_string();
    let counted = run_and_parse(&[
        "micro",
        target,
        "--mode",
        "counted",
        "--allow-dev-slot",
        "--skip-valgrind",
        "--scale",
        &scale_str,
    ]);
    assert_eq!(counted.execution_class, ExecutionClass::DevIsolated);
    assert!(!counted.publishable);
    assert_eq!(counted.trials.len(), 1);
    assert_eq!(counted.trials[0].mode, TrialMode::Counted);
    assert_eq!(counted.trials[0].units_completed, scale);

    let work = &counted.trials[0]
        .counted
        .as_ref()
        .expect("counted")
        .counted_work;
    assert!(
        work.value()
            .and_then(|m| m.get("C1.encodes"))
            .copied()
            .unwrap_or(0)
            > 0,
        "{target} must drive real goodfetch-cdp::Connection producing C1.encodes: {work:?}"
    );

    if target == "browser-cdp/c2-isolated-world" {
        assert_eq!(
            counted.trials[0]
                .extra
                .get("worlds_per_document")
                .and_then(serde_json::Value::as_u64),
            Some(1)
        );
    }
    if target == "browser-cdp/pool-recycle" {
        assert_eq!(
            counted.trials[0]
                .extra
                .get("browsers_recycled")
                .and_then(serde_json::Value::as_u64),
            Some(scale)
        );
    }
}

#[test]
fn browser_cdp_c7_runs_in_wall_mode_and_discloses_chrome_status() {
    let Some(wall) = run_wall_and_parse(&[
        "micro",
        "browser-cdp/c7-page-spare-reuse",
        "--mode",
        "wall",
        "--allow-dev-slot",
        "--quiet-cores",
        "0,1",
        "--allow-invalidated-artifact",
        "--scale",
        "4",
    ]) else {
        return;
    };
    assert_eq!(wall.execution_class, ExecutionClass::DevIsolated);
    assert!(wall.trials[0].wall.as_ref().expect("wall metrics").wall_ns > 0);
    assert!(
        wall.trials[0].extra.contains_key("chrome_available"),
        "wall mode must explicitly disclose whether pinned Chrome for Testing was used"
    );
}

#[rstest]
#[case::matched(GuaranteeAxis::Matched)]
#[case::default_axis(GuaranteeAxis::Default)]
fn foxhound_rendered_scenario_passes_live_validate_against_proving_ground(
    #[case] guarantee_axis: GuaranteeAxis,
) {
    // Cleanly skip on platforms without a pinned Chrome for Testing build
    // (such as linux-arm64 and musl Release suite cells).
    if Platform::current()
        .build_platform()
        .and_then(BuildPlatform::chrome_for_testing_executable)
        .is_none()
    {
        return;
    }

    let env = TestEnv::new();
    let isolated_browsers_path = match private_chrome_cache(&env) {
        Ok(root) => root,
        Err(BrowserCacheError::NoBuild) => return,
        Err(BrowserCacheError::NotInstalled(path)) => {
            crate::skip_or_fail_missing_tool(
                "foxhound rendered validate",
                &format!(
                    "Playwright Chrome for Testing not installed at {}",
                    path.display()
                ),
            );
            return;
        }
        Err(err) => panic!("failed to stage isolated pinned browser cache: {err}"),
    };

    let ws = default_workspace_root();
    let registry = default_registry_dir(&ws);
    let mut req = ValidateRequest::for_target("foxhound");
    req.workspace_root = Some(ws);
    req.registry_dir = Some(registry);
    req.smoke_pages = 5;
    req.guarantee_axis = guarantee_axis;
    req.scenario_filter = Some("rendered".to_owned());
    req.trial_timeout = Duration::from_secs(60);
    req.browsers_path = Some(isolated_browsers_path);

    let report = validate_competitor(&req).expect("foxhound rendered validate run");
    assert!(
        report.passed,
        "foxhound rendered ({guarantee_axis:?}) validate failed:\nviolations={:?}\nscenarios={:#?}",
        report.violations, report.scenarios
    );
    assert_eq!(
        report.scenarios.len(),
        2,
        "expected both cold and warm lifecycles for rendered: {:#?}",
        report.scenarios
    );
    let check_lifecycle = |lifecycle, expected_jobs: u32| {
        let scenario = report
            .scenarios
            .iter()
            .find(|scenario| scenario.lifecycle == lifecycle)
            .expect("rendered lifecycle");
        assert_eq!(scenario.scenario, "rendered");
        assert_eq!(scenario.jobs_checked, expected_jobs);
        let json = serde_json::to_value(scenario).unwrap();
        let jobs = json["jobs"]
            .as_array()
            .expect("each probe has its own evidence");
        assert_eq!(jobs.len(), expected_jobs as usize);
        for job in jobs {
            let evidence = &job["rendered_lifetime"];
            assert!(
                evidence["driver_process"]["pid"]
                    .as_u64()
                    .is_some_and(|pid| pid != 0)
            );
            assert_eq!(evidence["browser_lifetime"], "fresh_per_job");
            assert_eq!(evidence["sandbox"]["state"], "full");
            assert_eq!(job["expected_pages"], 5);
            assert!(
                job["traffic"]["total_requests"]
                    .as_u64()
                    .is_some_and(|count| count >= 5)
            );
        }
        assert!(scenario.same_work_ok);
        assert!(scenario.oracle_ok);
        assert!(scenario.guarantees_ok);
        assert_eq!(scenario.surviving_children, 0);
        assert!(scenario.observed_pages >= 5);
    };
    check_lifecycle(LifecycleKind::Cold, 1);
    check_lifecycle(LifecycleKind::Warm, 2);
}

fn collie_smoke_spec(
    pg: &ProvingGroundHandle,
    expected_pages: u64,
    plan_json: serde_json::Value,
    mode: CollieGuardMode,
) -> AdapterTrialSpec {
    let mut extra = BTreeMap::new();
    extra.insert("guard_mode".to_owned(), json!(mode.label()));
    extra.insert("force".to_owned(), json!(mode.force()));
    extra.insert(
        "action_timeout_ms".to_owned(),
        json!(COLLIE_ACTION_TIMEOUT_MS),
    );
    extra.insert("plan".to_owned(), plan_json);
    AdapterTrialSpec {
        scenario: COLLIE_SCENARIO_NAME.to_owned(),
        seed_url: pg.url("1.actionability.test", "/"),
        proving_ground_addr: pg.address().to_string(),
        expected_pages,
        concurrency: 1,
        compile_axis: CompileAxis::Base,
        guarantee_axis: GuaranteeAxis::Matched,
        profile_name: "base-matched".to_owned(),
        respect_robots: false,
        render_js: true,
        extract_main_content: false,
        timeout_ms: u64::try_from(Duration::from_secs(60).as_millis()).unwrap_or(60_000),
        extra,
    }
}

fn resolve_staged_canonical_chrome(isolated_browsers_path: &Path) -> CanonicalChrome {
    resolve_canonical_chrome(Some(isolated_browsers_path), None)
        .expect("staged isolated browser cache must resolve canonical Chrome")
}

fn apply_staged_chrome_env_and_spec(
    cmd: &mut std::process::Command,
    spec: &mut AdapterTrialSpec,
    isolated_browsers_path: &Path,
) {
    let chrome = resolve_staged_canonical_chrome(isolated_browsers_path);
    inject_expected_chrome_version_spec(&mut spec.extra, &chrome);
    let mut env = BTreeMap::new();
    env.insert(
        "GOODFETCH_BROWSERS_PATH".to_owned(),
        isolated_browsers_path.to_string_lossy().into_owned(),
    );
    inject_canonical_chrome_env(&mut env, &chrome);
    cmd.envs(&env);
}

fn run_collie_smoke_mode(
    pg: &ProvingGroundHandle,
    browsers_path: &Path,
    expected_pages: u64,
    plan_json: &serde_json::Value,
    mode: CollieGuardMode,
) -> AdapterTrialOutput {
    pg.reset_observations().expect("reset observations");
    let tmp = TempDir::new().expect("temp dir");
    let spec_path = tmp.path().join("spec.json");
    let out_path = tmp.path().join("out.json");
    let mut spec = collie_smoke_spec(pg, expected_pages, plan_json.clone(), mode);
    let mut cmd = std::process::Command::new(bench_bin());
    cmd.args([
        "__competitor-collie",
        "--spec",
        spec_path.to_str().expect("utf-8"),
        "--out",
        out_path.to_str().expect("utf-8"),
    ]);
    apply_staged_chrome_env_and_spec(&mut cmd, &mut spec, browsers_path);
    std::fs::write(&spec_path, serde_json::to_vec_pretty(&spec).expect("spec")).expect("write");
    let output = cmd.output().expect("spawn __competitor-collie");
    assert!(
        output.status.success(),
        "__competitor-collie ({mode:?}) failed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&std::fs::read(&out_path).expect("read out")).expect("decode")
}

fn resolve_staged_chrome_bin(isolated_browsers_path: &Path) -> PathBuf {
    resolve_staged_canonical_chrome(isolated_browsers_path).executable
}

fn run_playwright_smoke_mode(
    pg: &ProvingGroundHandle,
    adapter_path: &Path,
    browsers_path: &Path,
    chrome_bin: &Path,
    expected_pages: u64,
    plan_json: &serde_json::Value,
    mode: CollieGuardMode,
) -> AdapterTrialOutput {
    pg.reset_observations().expect("reset observations");
    let tmp = TempDir::new().expect("temp dir");
    let spec_path = tmp.path().join("spec.json");
    let out_path = tmp.path().join("out.json");
    let spec = collie_smoke_spec(pg, expected_pages, plan_json.clone(), mode);
    std::fs::write(&spec_path, serde_json::to_vec_pretty(&spec).expect("spec")).expect("write");
    let output = std::process::Command::new("node")
        .arg(adapter_path)
        .args([
            "--spec",
            spec_path.to_str().expect("utf-8"),
            "--out",
            out_path.to_str().expect("utf-8"),
        ])
        .env("GOODFETCH_BROWSERS_PATH", browsers_path)
        .env(CHROME_BIN_ENV, chrome_bin)
        .output()
        .expect("spawn playwright adapter.mjs");
    assert!(
        output.status.success(),
        "playwright ({mode:?}) failed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&std::fs::read(&out_path).expect("read pw out")).expect("decode")
}

fn verify_live_playwright_pair(
    pg: &ProvingGroundHandle,
    isolated_browsers_path: &Path,
    expected_pages: u64,
    plan_json: &serde_json::Value,
) {
    if resolve_executable_on_path("node").is_none() {
        return;
    }
    let ws = default_workspace_root();
    let pw = load_competitor_dir(&default_registry_dir(&ws).join("playwright"), &ws)
        .expect("load playwright manifest");
    if !pw.dir.join("node_modules").is_dir() {
        return;
    }
    let chrome_bin = resolve_staged_chrome_bin(isolated_browsers_path);
    let adapter = pw.dir.join("adapter.mjs");
    let pw_on = run_playwright_smoke_mode(
        pg,
        &adapter,
        isolated_browsers_path,
        &chrome_bin,
        expected_pages,
        plan_json,
        CollieGuardMode::GuardOn,
    );
    let pw_off = run_playwright_smoke_mode(
        pg,
        &adapter,
        isolated_browsers_path,
        &chrome_bin,
        expected_pages,
        plan_json,
        CollieGuardMode::GuardOff,
    );
    let pw_on_sum = pw_on.collie_actions.as_ref().expect("pw_on collie_actions");
    let pw_off_sum = pw_off
        .collie_actions
        .as_ref()
        .expect("pw_off collie_actions");
    assert_eq!(pw_on_sum.actionability_pages_ran, expected_pages);
    assert_eq!(pw_off_sum.actionability_pages_ran, expected_pages);
    assert!(pw_on_sum.actionability_pages_right > pw_off_sum.actionability_pages_right);
}

fn stage_isolated_chrome_cache(env: &TestEnv) -> Option<PathBuf> {
    Platform::current()
        .build_platform()
        .and_then(BuildPlatform::chrome_for_testing_executable)?;
    match private_chrome_cache(env) {
        Ok(root) => Some(root),
        Err(BrowserCacheError::NoBuild) => None,
        Err(BrowserCacheError::NotInstalled(path)) => {
            crate::skip_or_fail_missing_tool(
                "collie guard-off live smoke",
                &format!("Chrome for Testing not installed at {}", path.display()),
            );
            None
        }
        Err(err) => panic!("failed to stage isolated pinned browser cache: {err}"),
    }
}

#[cfg(target_os = "linux")]
fn assert_plain_page_loaded(jobs: &[AdapterTrialOutput; 2], seed_url: &str) {
    for job in jobs {
        let [item] = job.items.as_slice() else {
            panic!("expected the loaded page");
        };
        assert_eq!(item.url, seed_url);
        assert_eq!(item.status, 200);
        assert_eq!(item.script_marker.as_deref(), Some("page-load-ready-plain"));
        assert!(
            item.main_text
                .as_deref()
                .expect("rendered text")
                .contains("page-load-ready-plain")
        );
    }
}

#[cfg(target_os = "linux")]
fn assert_rendered_tree_loaded(jobs: &[AdapterTrialOutput; 2], seed_url: &str) {
    use goodfetch_bench::types::SessionReuseScope;

    let origin = seed_url.strip_suffix("/sites/5/1").expect("tree root");
    let [first, second] = jobs.each_ref().map(|job| {
        assert_eq!(
            job.rendered_lifetime.as_ref().unwrap().session_reuse,
            SessionReuseScope::SharedWithinJob
        );
        let mut pages = job
            .items
            .iter()
            .map(|item| {
                let path = item.url.strip_prefix(origin).expect("rendered site");
                let marker = item.script_marker.as_deref().expect("DOM marker");
                (path, marker)
            })
            .collect::<Vec<_>>();
        pages.sort_unstable();
        assert_eq!(
            pages,
            [
                ("/sites/5/1", "rendered:5:1:S-0000001"),
                ("/sites/5/2", "rendered:5:2:S-0000002"),
                ("/sites/5/3", "rendered:5:3:S-0000003"),
                ("/sites/5/4", "rendered:5:4:S-0000004"),
                ("/sites/5/5", "rendered:5:5:S-0000005"),
            ]
        );
        let mut contexts = job.items.iter().map(|item| {
            item.rendered_page
                .as_ref()
                .unwrap()
                .public_context_marker
                .as_deref()
                .expect("public storage proof")
        });
        let context = contexts.next().unwrap();
        assert!(context.starts_with("public-"), "{context}");
        assert!(contexts.all(|observed| observed == context));
        context
    });
    assert_ne!(first, second);
}

#[cfg(target_os = "linux")]
#[rstest]
#[case::collie(
    "collie",
    "browser",
    |pg: &ProvingGroundHandle| pg.url("page-load.test", "/plain"),
    1,
    1,
    BrowserLifetimeCondition::DriverWarmFreshEnginePerJob,
    assert_plain_page_loaded
)]
#[case::foxhound(
    "foxhound",
    "rendered",
    |pg: &ProvingGroundHandle| pg.url("rendered.localhost", "/sites/5/1"),
    5,
    3,
    BrowserLifetimeCondition::EngineWarmFreshBrowserPerJob,
    assert_rendered_tree_loaded
)]
fn live_warm_first_party_browser_lifetimes(
    #[case] arm: &str,
    #[case] scenario: &str,
    #[case] seed_url: fn(&ProvingGroundHandle) -> String,
    #[case] expected_pages: u64,
    #[case] concurrency: u32,
    #[case] lifetime_condition: BrowserLifetimeCondition,
    #[case] assert_pages: fn(&[AdapterTrialOutput; 2], &str),
) {
    use goodfetch_bench::adapter::{WARM_PROTOCOL_VERSION, WarmMessageOut};
    use goodfetch_bench::types::{SandboxCondition, ViewportSize};
    use goodfetch_bench::witness::rendered::verify_lifecycle_sequence;
    use std::process::Stdio;

    let env = TestEnv::new();
    let Some(cache) = stage_isolated_chrome_cache(&env) else {
        return;
    };
    let pg = ProvingGroundHandle::start(4144, None).expect("start proving ground");
    let mut spec = AdapterTrialSpec {
        scenario: scenario.to_owned(),
        seed_url: seed_url(&pg),
        proving_ground_addr: pg.address().to_string(),
        expected_pages,
        concurrency,
        compile_axis: CompileAxis::Base,
        guarantee_axis: GuaranteeAxis::Matched,
        profile_name: "base-matched".to_owned(),
        respect_robots: false,
        render_js: true,
        extract_main_content: false,
        timeout_ms: 30_000,
        extra: BTreeMap::from([("require_sandbox".to_owned(), json!(false))]),
    };
    let mut cmd = std::process::Command::new(bench_bin());
    apply_staged_chrome_env_and_spec(&mut cmd, &mut spec, &cache);
    let mut child = cmd
        .arg(format!("__competitor-{arm}"))
        .arg("--warm")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("warm worker");
    let mut stdin = child.stdin.take().unwrap();
    for id in ["one", "two"] {
        writeln!(stdin, "{}", json!({"type":"run", "id":id, "spec":spec})).unwrap();
    }
    writeln!(stdin, "{}", json!({"type":"quit"})).unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let stdout = std::str::from_utf8(&output.stdout).unwrap();
    let mut replies = stdout
        .lines()
        .map(|line| serde_json::from_str::<WarmMessageOut>(line).unwrap());
    assert!(matches!(
        replies.next(),
        Some(WarmMessageOut::Ready {
            protocol: WARM_PROTOCOL_VERSION,
            ..
        })
    ));
    let jobs = ["one", "two"].map(|expected_id| {
        let WarmMessageOut::Done { id, result } = replies.next().expect("warm job") else {
            panic!("expected a completed job");
        };
        assert_eq!(id, expected_id);
        assert!(result.ok, "{arm}: {:?}", result.error);
        assert!(result.browser_launched);
        assert_eq!(result.pages_fetched, expected_pages);
        let timing = result.delivery_timing.as_ref().expect("delivery timing");
        assert!(timing.first_result_ms.is_some());
        for item in &result.items {
            let page = item.rendered_page.as_ref().expect("observed page identity");
            assert_eq!(page.account.as_deref(), Some("public"));
            assert_eq!(
                page.viewport,
                Some(ViewportSize {
                    width: 1280,
                    height: 720
                })
            );
            assert_eq!(page.sandbox, Some(SandboxCondition::Disabled));
        }
        *result
    });
    assert!(replies.next().is_none());
    assert_pages(&jobs, &spec.seed_url);
    let lifetimes = jobs.each_ref().map(|job| {
        let lifetime = job
            .rendered_lifetime
            .as_ref()
            .expect("measured browser lifetime");
        assert_eq!(lifetime.sandbox, SandboxCondition::Disabled);
        assert!(lifetime.chrome_version.is_some());
        lifetime
    });
    let verdict = verify_lifecycle_sequence(LifecycleKind::Warm, &lifetimes, lifetime_condition);
    assert!(verdict.ok, "{:?}", verdict.violations);
}

#[cfg(target_os = "linux")]
#[test]
fn live_collie_matched_text_excludes_the_nested_ad() {
    let env = TestEnv::new();
    let Some(cache) = stage_isolated_chrome_cache(&env) else {
        return;
    };
    let pg = ProvingGroundHandle::start(4144, None).expect("start proving ground");
    let mut spec = AdapterTrialSpec {
        scenario: "extraction".to_owned(),
        seed_url: pg.url("article.localhost", "/sites/3/1"),
        proving_ground_addr: pg.address().to_string(),
        expected_pages: 3,
        concurrency: 1,
        compile_axis: CompileAxis::Base,
        guarantee_axis: GuaranteeAxis::Matched,
        profile_name: "base-matched".to_owned(),
        respect_robots: false,
        render_js: true,
        extract_main_content: true,
        timeout_ms: 30_000,
        extra: BTreeMap::from([("require_sandbox".to_owned(), json!(false))]),
    };
    let mut cmd = std::process::Command::new(bench_bin());
    apply_staged_chrome_env_and_spec(&mut cmd, &mut spec, &cache);
    let spec_file = env.folder().join("spec.json");
    let out = env.folder().join("out.json");
    std::fs::write(&spec_file, serde_json::to_vec(&spec).unwrap()).unwrap();
    let status = cmd
        .args(["__competitor-collie", "--spec"])
        .arg(spec_file)
        .arg("--out")
        .arg(&out)
        .status()
        .unwrap();
    assert!(status.success());
    let result: AdapterTrialOutput = serde_json::from_slice(&std::fs::read(out).unwrap()).unwrap();
    assert!(result.ok, "{:?}", result.error);
    let answers = pg
        .get_json::<goodfetch_test_support::ArticleAnswers>(&format!(
            "{}/3",
            ROUTES.article_answers
        ))
        .unwrap();
    let report = goodfetch_bench::witness::snapshot::verify_article_delivery(
        &result.items,
        &answers,
        3,
        Some(goodfetch_bench::witness::snapshot::ExtractionFormat::Text),
        &spec.seed_url,
    );
    assert!(report.ok, "{:?}", report.failure_reason);
    assert!(result.delivery_timing.unwrap().first_result_ms.is_some());
}

#[test]
fn live_collie_and_playwright_guard_off_smoke_verifies_provenance_unguarded_and_actionability_counts()
 {
    let env = TestEnv::new();
    let Some(isolated_browsers_path) = stage_isolated_chrome_cache(&env) else {
        return;
    };

    let pg = ProvingGroundHandle::start(2440, None).expect("start proving ground");
    let smoke_tasks = collie_smoke_actionability_tasks();
    let expected_pages = smoke_tasks.len() as u64;
    let plan_json = serde_json::to_value(&smoke_tasks).expect("serialize smoke plan");

    let collie_on = run_collie_smoke_mode(
        &pg,
        &isolated_browsers_path,
        expected_pages,
        &plan_json,
        CollieGuardMode::GuardOn,
    );
    assert!(
        collie_on.ok,
        "collie guard-on failed: {:?}",
        collie_on.error
    );
    let on_sum = collie_on
        .collie_actions
        .as_ref()
        .expect("on collie_actions");
    assert_eq!(on_sum.actionability_pages_ran, expected_pages);
    assert_eq!(on_sum.provenance_unguarded_actions, Some(0));
    assert!(
        verify_collie_same_work(
            COLLIE_GUARD_ON_ARM,
            CollieGuardMode::GuardOn,
            expected_pages,
            on_sum
        )
        .ok
    );
    assert!(
        on_sum
            .actionability_results
            .iter()
            .any(|r| r.task == "actionability/8" && r.verified)
    );

    let collie_off = run_collie_smoke_mode(
        &pg,
        &isolated_browsers_path,
        expected_pages,
        &plan_json,
        CollieGuardMode::GuardOff,
    );
    assert!(
        collie_off.ok,
        "collie guard-off failed: {:?}",
        collie_off.error
    );
    let off_sum = collie_off
        .collie_actions
        .as_ref()
        .expect("off collie_actions");
    assert_eq!(off_sum.actionability_pages_ran, expected_pages);
    assert!(off_sum.actions_succeeded > 0);
    assert!(
        off_sum
            .provenance_unguarded_actions
            .is_some_and(|n| n >= off_sum.actions_succeeded)
    );
    assert!(
        verify_collie_same_work(
            COLLIE_GUARD_OFF_ARM,
            CollieGuardMode::GuardOff,
            expected_pages,
            off_sum
        )
        .ok
    );
    assert!(
        off_sum
            .actionability_results
            .iter()
            .any(|r| r.task == "actionability/8" && !r.verified)
    );
    assert!(
        off_sum
            .actionability_results
            .iter()
            .any(|r| r.task == "actionability/9" && r.verified)
    );
    assert!(on_sum.actionability_pages_right > off_sum.actionability_pages_right);

    verify_live_playwright_pair(&pg, &isolated_browsers_path, expected_pages, &plan_json);
}

fn verify_live_collie_actionability_26_default_proxy(
    pg: &ProvingGroundHandle,
    isolated_browsers_path: &Path,
    plan_json: &serde_json::Value,
) {
    pg.reset_observations().expect("reset observations");
    let tmp = TempDir::new().expect("temp dir");
    let spec_path = tmp.path().join("spec-26.json");
    let out_path = tmp.path().join("out-26.json");
    let mut spec = collie_smoke_spec(pg, 1, plan_json.clone(), CollieGuardMode::GuardOff);
    spec.compile_axis = CompileAxis::Peak;
    spec.guarantee_axis = GuaranteeAxis::Default;
    "peak-default".clone_into(&mut spec.profile_name);
    let mut cmd = std::process::Command::new(bench_bin());
    cmd.args([
        "__competitor-collie",
        "--spec",
        spec_path.to_str().expect("utf-8"),
        "--out",
        out_path.to_str().expect("utf-8"),
    ]);
    apply_staged_chrome_env_and_spec(&mut cmd, &mut spec, isolated_browsers_path);
    std::fs::write(&spec_path, serde_json::to_vec_pretty(&spec).expect("spec")).expect("write");
    let output = cmd.output().expect("spawn __competitor-collie");
    assert!(
        output.status.success(),
        "__competitor-collie (peak-default, actionability/26) failed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let collie_out: AdapterTrialOutput =
        serde_json::from_slice(&std::fs::read(&out_path).expect("read out")).expect("decode");
    assert!(collie_out.ok, "collie_out error: {:?}", collie_out.error);
    let sum = collie_out
        .collie_actions
        .as_ref()
        .expect("collie_actions summary");
    let page26 = sum
        .actionability_results
        .iter()
        .find(|r| r.task == "actionability/26")
        .expect("actionability/26 result");
    assert_eq!(page26.actions_attempted, 50);
    assert_eq!(page26.actions_succeeded, 50);
    if !page26.verified {
        let oracle_diag = pg.post_json::<OracleSubmission, serde_json::Value>(
            ROUTES.oracle,
            &OracleSubmission {
                task: "actionability/26".to_owned(),
                status: ToolStatus::Success,
                records: Vec::new(),
                files: Vec::new(),
            },
        );
        let (missing_effects, extra_effects, findings) = match oracle_diag {
            Ok((_, ref body)) => (
                body.get("missing_effects").cloned(),
                body.get("extra_effects").cloned(),
                body.get("findings").cloned(),
            ),
            Err(ref err) => (
                Some(json!(format!("oracle diagnostic failed: {err}"))),
                None,
                None,
            ),
        };
        assert!(
            page26.verified,
            "actionability/26 under Peak x Default egress proxy must verify cleanly (zero false_success), \
             got outcome={}, missing_effects={missing_effects:?}, extra_effects={extra_effects:?}, findings={findings:?}",
            page26.oracle_outcome
        );
    }
}

fn verify_live_warm_puppeteer_symmetry(
    pg: &ProvingGroundHandle,
    isolated_browsers_path: &Path,
    plan_json: serde_json::Value,
) {
    if resolve_executable_on_path("node").is_none() {
        return;
    }
    let ws = default_workspace_root();
    let pup = load_competitor_dir(&default_registry_dir(&ws).join("puppeteer-stagehand"), &ws)
        .expect("load puppeteer-stagehand manifest");
    if !pup.dir.join("node_modules").is_dir() {
        return;
    }
    let chrome_bin = resolve_staged_chrome_bin(isolated_browsers_path);
    let adapter = pup.dir.join("adapter.mjs");
    let mut child = std::process::Command::new("node")
        .arg(&adapter)
        .arg("--warm")
        .env("GOODFETCH_BROWSERS_PATH", isolated_browsers_path)
        .env(CHROME_BIN_ENV, &chrome_bin)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .spawn()
        .expect("spawn puppeteer --warm");
    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let mut reader = std::io::BufReader::new(stdout);
    let mut line = String::new();
    std::io::BufRead::read_line(&mut reader, &mut line).expect("read ready");
    let ready: serde_json::Value = serde_json::from_str(&line).expect("parse ready");
    assert_eq!(ready["type"], "ready");

    pg.reset_observations().expect("reset observations");
    let mut pup_spec = collie_smoke_spec(pg, 1, plan_json, CollieGuardMode::GuardOff);
    pup_spec.compile_axis = CompileAxis::Base;
    pup_spec.guarantee_axis = GuaranteeAxis::Matched;
    let run_msg = json!({ "type": "run", "id": "trial-1", "spec": pup_spec });
    writeln!(stdin, "{run_msg}").expect("write run");
    stdin.flush().expect("flush run");

    line.clear();
    std::io::BufRead::read_line(&mut reader, &mut line).expect("read done");
    let done: serde_json::Value = serde_json::from_str(&line).expect("parse done");
    assert_eq!(done["type"], "done");
    let pup_out: AdapterTrialOutput =
        serde_json::from_value(done["result"].clone()).expect("decode puppeteer output");
    assert!(pup_out.ok, "puppeteer error: {:?}", pup_out.error);
    let pup_page26 = pup_out
        .collie_actions
        .as_ref()
        .expect("puppeteer collie_actions")
        .actionability_results
        .iter()
        .find(|r| r.task == "actionability/26")
        .expect("puppeteer actionability/26");
    assert!(
        pup_page26.verified,
        "puppeteer actionability/26 must verify cleanly, got {}",
        pup_page26.oracle_outcome
    );

    // Before `quit`, the warm Node adapter must hold zero lingering browser
    // child processes (`browser.close()` ran at end of trial).
    #[cfg(target_os = "linux")]
    {
        let child_pid = child.id();
        let children_path = format!("/proc/{child_pid}/task/{child_pid}/children");
        if let Ok(children) = std::fs::read_to_string(&children_path) {
            assert!(
                children.trim().is_empty(),
                "puppeteer --warm retained child browser process(es) `{}` across collie trials",
                children.trim()
            );
        }
    }

    writeln!(stdin, "{}", json!({ "type": "quit" })).expect("write quit");
    stdin.flush().expect("flush quit");
    drop(stdin);
    let status = child.wait().expect("wait puppeteer --warm");
    assert!(status.success(), "puppeteer --warm exited with {status}");
}

#[test]
fn live_collie_actionability_26_default_proxy_and_warm_puppeteer_symmetry() {
    let env = TestEnv::new();
    let Some(isolated_browsers_path) = stage_isolated_chrome_cache(&env) else {
        return;
    };

    let pg = ProvingGroundHandle::start(2440, None).expect("start proving ground");
    let clicks_task: Vec<_> = collie_actionability_tasks()
        .into_iter()
        .filter(|t| t.task == "actionability/26")
        .collect();
    assert_eq!(clicks_task.len(), 1);
    let plan_json = serde_json::to_value(&clicks_task).expect("serialize actionability/26 plan");

    verify_live_collie_actionability_26_default_proxy(&pg, &isolated_browsers_path, &plan_json);
    verify_live_warm_puppeteer_symmetry(&pg, &isolated_browsers_path, plan_json);
}
