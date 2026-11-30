//! J-005, "Resume a Crawl after the Daemon is killed, with no Record
//! delivered twice", on the `cli` surface (ADRs 0060, 0063, 0075 and
//! 0094): a person starts the Daemon with Foxhound's shipped executable,
//! starts a code-free crawl of the Proving ground's catalog on it, reads its
//! Records as they arrive, kills the Daemon (`kill -9`, `TerminateProcess`
//! on Windows) once some are committed, starts the Daemon again, resumes
//! the crawl by its Run ID and reads its Records after the last one read,
//! until it finishes.
#![expect(
    clippy::disallowed_methods,
    reason = "the person's steps write the settings and fields files, read the Records as a process prints them, kill the Daemon and time stop() against timeout.close"
)]

use std::collections::BTreeSet;
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_test_support::{JourneyRun, TestEnv, cli as command_line};
use serde_json::{Value, json};

use crate::fetch_tiers::settings;
use crate::journeys::j001::{json_of, wait_until_stopped};

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");

/// The person's crawl.
pub(crate) const RUN: &str = "catalog";

/// How many Records the person reads before killing the Daemon.
const BEFORE_THE_KILL: usize = 3;

/// The fields each product's Record holds, read from its product page.
const PRODUCT_FIELDS: [&str; 3] = ["id", "name", "price"];

/// The named fields the crawl reads from each page, as `--fields` takes
/// them: each product's ID, name and price from its product page.
pub(crate) fn fields_read() -> Value {
    json!({
        "id": { "locator": { "kind": "css", "selector": "article.product .id" } },
        "name": { "locator": { "kind": "css", "selector": "article.product .name" } },
        "price": {
            "locator": { "kind": "css", "selector": "article.product .price" },
            "attribute": "data-price",
        },
    })
}

/// The settings file of the crawl's `crawl start`: over HTTP, one page at
/// a time, 200 ms apart, so the person acts while most of the catalog is
/// still to crawl.
pub(crate) fn crawl_settings(run: &JourneyRun<impl Sized>) -> PathBuf {
    let proving_ground = run
        .proving_ground()
        .expect("the Journey has a Proving ground");
    let path = run.env().folder().join("settings.json");
    let more = json!({
        "fetch": { "tier": "http" },
        "politeness": { "domain": { "concurrency": 1, "delay": 200 } },
    });
    std::fs::write(&path, settings(proving_ground, &more).to_string()).unwrap();
    path
}

/// Starts the person's code-free crawl of the catalog under [`RUN`], on
/// the running Daemon, as `crawl start` does: its pages as Markdown, its
/// links followed within its scope, and each product's fields read. It
/// returns the crawl's settings file, which its resume takes again: a
/// resume takes the settings of its own call, and the Proving ground's
/// hosts are reached through them.
pub(crate) fn start_crawl(run: &JourneyRun<impl Sized>) -> PathBuf {
    let proving_ground = run
        .proving_ground()
        .expect("the Journey has a Proving ground");
    let settings = crawl_settings(run);
    let fields = run.env().folder().join("fields.json");
    std::fs::write(&fields, fields_read().to_string()).unwrap();
    let start = proving_ground.start_url("catalog/1").unwrap();
    let started = command_line(run.env(), run.engine())
        .args(["crawl", "start", &start, "--run-id", RUN])
        .args(["--format", "markdown", "--links", "scope"])
        .args(["--fields", fields.to_str().unwrap()])
        .args(["--settings", settings.to_str().unwrap(), "--json"])
        .json("RunId")
        .unwrap();
    assert_eq!(started.documents[0], RUN, "{}", started.output);
    settings
}

/// Resumes the crawl by its Run ID with `run resume`, given its settings
/// file again, and returns what it printed.
pub(crate) fn resume_crawl(run: &JourneyRun<impl Sized>, settings: &Path) -> Value {
    json_of(
        run.engine(),
        run.env(),
        &[
            "run",
            "resume",
            RUN,
            "--settings",
            settings.to_str().unwrap(),
            "--json",
        ],
    )
}

/// The first `count` Records of the crawl's Dataset, read as they arrive
/// by `run records --follow`, which the person then interrupts.
pub(crate) fn first_records(run: &JourneyRun<impl Sized>, count: usize) -> Vec<Value> {
    let mut command = run.env().process_command(run.engine());
    command
        .args(["run", "records", RUN, "--dataset", "pages", "--follow"])
        .arg("--json")
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let reader = run.env().spawn(&mut command).unwrap();
    let stdout = reader.child().stdout.take().unwrap();
    let records: Vec<Value> = BufReader::new(stdout)
        .lines()
        .take(count)
        .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap()["record"].clone())
        .collect();
    let mut child = reader.child();
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(records.len(), count, "{records:?}");
    records
}

/// What `run resume` prints once it resumed the crawl `run` in the same
/// Run: running again, as Foxhound's.
pub(crate) fn resumed_on(run: &str) -> Value {
    json!({ "run_id": run, "started_as": "resumed", "lifecycle": "running", "needs": "foxhound" })
}

/// The ID of the process the home's Daemon runs as, from `daemon status`.
fn daemon_pid(env: &TestEnv, engine: &Path) -> Value {
    let status = command_line(env, engine)
        .args(["daemon", "status", "--json"])
        .json("DaemonStatus")
        .unwrap();
    status.documents[0]["pid"].clone()
}

/// Kills the process `pid` as `kill -9` does, `TerminateProcess` on
/// Windows.
fn kill(pid: &Value) {
    let pid = pid.as_u64().expect("the Daemon runs").to_string();
    #[cfg(unix)]
    let status = std::process::Command::new("kill")
        .args(["-KILL", &pid])
        .status()
        .unwrap();
    #[cfg(windows)]
    let status = std::process::Command::new("taskkill")
        .args(["/F", "/PID", &pid])
        .status()
        .unwrap();
    assert!(status.success(), "the Daemon {pid} was not killed");
}

/// The Records of the crawl's Dataset, each as `run records` reads it.
pub(crate) fn dataset(run: &JourneyRun<impl Sized>) -> Vec<Value> {
    let read = command_line(run.env(), run.engine())
        .args(["run", "records", RUN, "--dataset", "pages", "--json"])
        .json_array("RecordRead")
        .unwrap();
    read.documents[0]
        .as_array()
        .unwrap()
        .iter()
        .map(|read| read["record"].clone())
        .collect()
}

/// The products of `records`, each its [`PRODUCT_FIELDS`]; a listing
/// page's Record holds no product ID.
pub(crate) fn products(records: &[Value]) -> Vec<Value> {
    records
        .iter()
        .filter(|record| record["value"]["id"].is_string())
        .map(|record| {
            PRODUCT_FIELDS
                .iter()
                .map(|field| ((*field).to_owned(), record["value"][*field].clone()))
                .collect::<serde_json::Map<String, Value>>()
                .into()
        })
        .collect()
}

/// The numbers of `records`, in their order.
pub(crate) fn numbers(records: &[Value]) -> Vec<Value> {
    records
        .iter()
        .map(|record| record["number"].clone())
        .collect()
}

/// Covers: story:3-23, row:RT-10, row:RT-11, row:durability-resume
#[test]
fn cli() {
    let mut run = JourneyRun::start("J-005", "cli", Path::new(FOXHOUND), ResultDocument::journey)
        .expect("J-005's cli variant starts");
    run.env()
        .user_configuration("daemon.idle_timeout = 60000\n");
    let mut pids: Vec<Value> = Vec::new();
    let mut settings = PathBuf::new();
    let mut before: Vec<Value> = Vec::new();
    let mut resumed = Value::Null;
    let mut after: Vec<Value> = Vec::new();
    let mut committed: Vec<Value> = Vec::new();

    run.step("Start the Daemon", |run| {
        let started = json_of(run.engine(), run.env(), &["daemon", "start", "--json"]);
        pids.push(started["pid"].clone());
    });
    run.step(
        "Start a Crawl of the catalog on the Daemon, reading its Records as they arrive",
        |run| {
            settings = start_crawl(run);
            before = first_records(run, BEFORE_THE_KILL);
        },
    );
    run.step(
        "Kill the Daemon (`kill -9`) once the Crawl has committed some Records",
        |run| {
            let pid = daemon_pid(run.env(), run.engine());
            assert_eq!(pid, pids[0], "the Daemon the person started still runs");
            kill(&pid);
            wait_until_stopped(run.env());
        },
    );
    run.step(
        "Start the Daemon again and resume the Crawl by its Run ID",
        |run| {
            let started = json_of(run.engine(), run.env(), &["daemon", "start", "--json"]);
            pids.push(started["pid"].clone());
            resumed = resume_crawl(run, &settings);
        },
    );
    run.step("Read the Crawl's Records until it finishes", |run| {
        let last = before
            .last()
            .map(|record| record["number"].to_string())
            .expect("Records were read before the kill");
        let read = command_line(run.env(), run.engine())
            .args(["run", "records", RUN, "--dataset", "pages", "--follow"])
            .args(["--after", &last, "--json"])
            .json_lines("RecordRead")
            .unwrap();
        after = read
            .documents
            .iter()
            .map(|read| read["record"].clone())
            .collect();
        let ended = command_line(run.env(), run.engine())
            .args(["run", "outcomes", RUN, "--follow", "--json"])
            .json_lines("CrawlRequestOutcome")
            .unwrap();
        assert!(!ended.documents.is_empty(), "{}", ended.output);
        committed = dataset(run);
    });

    run.check(
        "The kill lost none of the Records the Crawl committed before it: the Crawl resumed from its own state",
        |_| {
            assert_eq!(
                (
                    &committed[..before.len().min(committed.len())],
                    pids[0] != pids[1] && pids[1].is_u64(),
                    &resumed,
                ),
                (&before[..], true, &resumed_on(RUN)),
                "{pids:?}"
            );
        },
    );
    run.check(
        "No Record was delivered twice, across the kill and the resume",
        |_| {
            let delivered: Vec<Value> = before.iter().chain(&after).cloned().collect();
            let expected: Vec<Value> = (1..=committed.len()).map(|number| json!(number)).collect();
            let ids: BTreeSet<String> = products(&committed)
                .iter()
                .map(|product| product["id"].to_string())
                .collect();
            assert_eq!(
                (numbers(&delivered), &delivered, ids.len()),
                (expected, &committed, products(&committed).len()),
            );
        },
    );
    run.expect_task(
        "The oracle verifies the resumed Crawl's Records",
        &json!({ "status": "success", "records": products(&committed) }),
    );
    // The Daemon the person started again stops before the home goes.
    let _ = command_line(run.env(), FOXHOUND)
        .args(["daemon", "stop"])
        .run();
    run.finish()
        .expect("J-005's document is written")
        .assert_proved();
}

fn sdk_settings(
    proving_ground: &goodfetch_test_support::ProvingGround,
) -> goodfetch_foxhound::settings::Settings {
    use goodfetch_foxhound::settings::{Settings, egress, fetch, network, politeness};
    use std::collections::BTreeMap;
    use std::time::Duration;

    let resolve: BTreeMap<String, Vec<String>> = proving_ground
        .description()
        .resolve
        .iter()
        .map(|(host, address)| (host.clone(), vec![address.clone()]))
        .collect();
    let hosts: Vec<String> = resolve.keys().cloned().collect();
    Settings::new()
        .set(network::RESOLVE, resolve)
        .set(egress::PRIVATE_RANGES, hosts)
        .set(fetch::TIER, fetch::Tier::Http)
        .set(politeness::domain::CONCURRENCY, 1)
        .set(politeness::domain::DELAY, Some(Duration::from_millis(200)))
}

async fn check_story_1088_refusals(
    foxhound: &goodfetch_foxhound::Foxhound,
    proving_ground: &goodfetch_test_support::ProvingGround,
) {
    use std::sync::Arc;

    use goodfetch_foxhound::settings::{
        Settings, crawl as crawl_settings, egress, fetch, network, run_state,
    };
    use goodfetch_foxhound::{Crawl, CrawlContext, Error, ErrorCode, RunId, Seed, error_code};
    use goodfetch_protocol::run::{Lifecycle, RunConflictDetails, StartInput};
    use goodfetch_protocol::settings::SettingNotApplicableDetails;
    use tokio::sync::Notify;

    let first_url = proving_ground.start_url("catalog/1").unwrap();
    let second_url = format!("{first_url}?page=2");
    let origin = first_url
        .split_once("/catalog")
        .map_or(first_url.as_str(), |(base, _)| base);

    let resolve: std::collections::BTreeMap<String, Vec<String>> = proving_ground
        .description()
        .resolve
        .iter()
        .map(|(host, address)| (host.clone(), vec![address.clone()]))
        .collect();
    let hosts: Vec<String> = resolve.keys().cloned().collect();
    let scoped = Settings::new()
        .set(network::RESOLVE, resolve)
        .set(egress::PRIVATE_RANGES, hosts)
        .set(fetch::TIER, fetch::Tier::Http)
        .set(run_state::DURABILITY, run_state::Durability::Full)
        .set(crawl_settings::handler::CONCURRENCY, 1)
        .set(crawl_settings::scope::INCLUDE, vec![format!("{origin}/**")]);

    let run_id = RunId::parse("j005-story-1088").unwrap();
    let second_entered = Arc::new(Notify::new());
    let second_entered_tx = Arc::clone(&second_entered);

    let mut crawl = Crawl::new();
    let first = crawl.label::<()>("first").unwrap();
    let second = crawl.label::<()>("second").unwrap();
    let second_for_first = second.clone();
    let second_url_for_first = second_url.clone();
    crawl
        .handle(&first, move |ctx: CrawlContext<()>| {
            let second_for_first = second_for_first.clone();
            let second_url_for_first = second_url_for_first.clone();
            async move {
                ctx.enqueue(second_url_for_first, &second_for_first, ())
                    .await?;
                Ok(())
            }
        })
        .unwrap();
    crawl
        .handle(&second, move |_ctx: CrawlContext<()>| {
            let second_entered_tx = Arc::clone(&second_entered_tx);
            async move {
                second_entered_tx.notify_one();
                std::future::pending::<()>().await;
                Ok(())
            }
        })
        .unwrap();

    let live = foxhound
        .start_crawl(&crawl, [Seed::new(&first_url, &first, ())])
        .run_id(&run_id)
        .settings(scoped.clone())
        .await
        .unwrap();

    tokio::select! {
        served = crawl.serve(&live) => panic!("crawl ended before stop: {served:?}"),
        () = second_entered.notified() => {}
    }
    let stopped = live.stop().await.unwrap().into_inner();
    assert_eq!(stopped.report.lifecycle, Lifecycle::Stopped);

    // 1. Undeclared Label -> label_unknown
    let mut missing_label = Crawl::new();
    let ml_first = missing_label.label::<()>("first").unwrap();
    missing_label
        .handle(&ml_first, |_ctx: CrawlContext<()>| async { Ok(()) })
        .unwrap();
    let label_err: Error = foxhound
        .start_crawl(&missing_label, [Seed::new(&first_url, &ml_first, ())])
        .run_id(&run_id)
        .settings(scoped.clone())
        .await
        .unwrap_err();
    assert_eq!(label_err.code(), error_code::LABEL_UNKNOWN);

    // 2. Changed seeds -> run_conflict
    let seed_err: Error = foxhound
        .start_crawl(&crawl, [Seed::new(&second_url, &first, ())])
        .run_id(&run_id)
        .settings(scoped.clone())
        .await
        .unwrap_err();
    assert_eq!(seed_err.code(), ErrorCode::RUN_CONFLICT);
    let seed_details: RunConflictDetails = seed_err.details().unwrap();
    assert!(seed_details.differences.contains(&StartInput::Seeds));

    // 3. Changed Plan file -> run_conflict
    let plan_id = RunId::parse("j005-plan-conflict").unwrap();
    let plan_run = foxhound
        .start()
        .run_id(&plan_id)
        .plan("a.plan.json")
        .await
        .unwrap();
    plan_run.stop().await.unwrap();
    let plan_err: Error = foxhound
        .start()
        .run_id(&plan_id)
        .plan("b.plan.json")
        .await
        .unwrap_err();
    assert_eq!(plan_err.code(), ErrorCode::RUN_CONFLICT);
    let plan_details: RunConflictDetails = plan_err.details().unwrap();
    assert!(plan_details.differences.contains(&StartInput::Plan));

    // 4. Changed fixed keys (crawl.keep_url_fragment and crawl.scope.include) -> setting_not_applicable
    let fragment_err: Error = foxhound
        .start_crawl(&crawl, [Seed::new(&first_url, &first, ())])
        .run_id(&run_id)
        .settings(
            scoped
                .clone()
                .set(fetch::TIER, fetch::Tier::Auto)
                .set(crawl_settings::KEEP_URL_FRAGMENT, true),
        )
        .await
        .unwrap_err();
    assert_eq!(fragment_err.code(), ErrorCode::SETTING_NOT_APPLICABLE);
    let fragment_details: SettingNotApplicableDetails = fragment_err.details().unwrap();
    assert_eq!(fragment_details.key, "crawl.keep_url_fragment");
    assert_eq!(fragment_details.fix, "a new Run");

    let scope_err: Error = foxhound
        .start_crawl(&crawl, [Seed::new(&first_url, &first, ())])
        .run_id(&run_id)
        .settings(scoped.set(
            crawl_settings::scope::INCLUDE,
            vec!["https://other.test/**".to_owned()],
        ))
        .await
        .unwrap_err();
    assert_eq!(scope_err.code(), ErrorCode::SETTING_NOT_APPLICABLE);
    let scope_details: SettingNotApplicableDetails = scope_err.details().unwrap();
    assert_eq!(scope_details.key, "crawl.scope.include");
    assert_eq!(scope_details.fix, "a new Run");
}

async fn check_third_start_already_ended(
    foxhound: &goodfetch_foxhound::Foxhound,
    proving_ground: &goodfetch_test_support::ProvingGround,
    extraction: &goodfetch_foxhound::CrawlExtraction,
) {
    use goodfetch_foxhound::{RunId, Seed, StartedAs};
    use goodfetch_protocol::foxhound::crawl::CODE_FREE_LABEL;
    use goodfetch_protocol::run::{Lifecycle, NothingDone};

    let start = proving_ground.start_url("catalog/1").unwrap();
    let settings = sdk_settings(proving_ground);
    let third = foxhound
        .start_crawl(extraction.clone(), [Seed::named(&start, CODE_FREE_LABEL)])
        .run_id(&RunId::parse(RUN).unwrap())
        .settings(settings)
        .await
        .unwrap();
    assert_eq!(third.started_as(), StartedAs::Ended);
    let report = third.finish().await.unwrap().into_inner();
    assert_eq!(report.report.lifecycle, Lifecycle::Finished);
    assert_eq!(
        report.report.nothing_done,
        Some(NothingDone::AlreadyEnded {
            ended_at: report.report.ended_at,
        })
    );
}

#[expect(
    clippy::too_many_lines,
    reason = "sets up one catalog crawl, runs its initial pass with one failure, retries failed requests and verifies counts and Records"
)]
#[expect(
    clippy::disallowed_types,
    reason = "integration tests count handler invocations on the real runtime, not under loom"
)]
async fn check_retry_failed_on_catalog(
    foxhound: &goodfetch_foxhound::Foxhound,
    proving_ground: &goodfetch_test_support::ProvingGround,
) {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use futures_util::TryStreamExt as _;
    use goodfetch_foxhound::settings::{
        Settings, crawl as crawl_settings, egress, fetch, network, politeness,
    };
    use goodfetch_foxhound::{
        Crawl, CrawlContext, CrawlRequestOutcome, FieldLocator, FieldTransform, OutcomeKind,
        PageField, RunId, Seed, ValueField,
    };
    use goodfetch_protocol::run::Lifecycle;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct CatalogProduct {
        id: String,
        name: String,
        price: String,
    }

    let start_url = proving_ground.start_url("catalog/1").unwrap();
    let origin = start_url
        .split_once("/catalog")
        .map_or(start_url.as_str(), |(base, _)| base);
    let first_url = format!("{origin}/products/P-0001");
    let second_url = format!("{origin}/products/P-0002");

    let build_settings = |retry_max: u64| {
        let resolve: BTreeMap<String, Vec<String>> = proving_ground
            .description()
            .resolve
            .iter()
            .map(|(host, address)| (host.clone(), vec![address.clone()]))
            .collect();
        let hosts: Vec<String> = resolve.keys().cloned().collect();
        Settings::new()
            .set(network::RESOLVE, resolve)
            .set(egress::PRIVATE_RANGES, hosts)
            .set(fetch::TIER, fetch::Tier::Http)
            .set(politeness::domain::DELAY, Some(Duration::ZERO))
            .set(crawl_settings::handler::CONCURRENCY, 1)
            .set(crawl_settings::retry::MAX, retry_max)
    };

    let product_fields = || {
        let value_field = |selector: &str, attribute: Option<&str>| {
            PageField::Value(ValueField {
                locator: FieldLocator::Css {
                    selector: selector.to_owned(),
                },
                fallbacks: Vec::new(),
                attribute: attribute.map(str::to_owned),
                matched: None,
                transform: FieldTransform::Text,
            })
        };
        BTreeMap::from([
            ("id".to_owned(), value_field("article.product .id", None)),
            (
                "name".to_owned(),
                value_field("article.product .name", None),
            ),
            (
                "price".to_owned(),
                value_field("article.product .price", Some("data-price")),
            ),
        ])
    };

    let p1_calls = Arc::new(AtomicUsize::new(0));
    let p2_calls = Arc::new(AtomicUsize::new(0));
    let fail_second_once = Arc::new(AtomicBool::new(true));

    let mut crawl = Crawl::new();
    let product = crawl.label::<()>("product").unwrap();
    let products_ds = crawl.dataset::<CatalogProduct>("products").unwrap();
    let products_handle = products_ds.clone();
    let p1_counter = Arc::clone(&p1_calls);
    let p2_counter = Arc::clone(&p2_calls);
    let fail_once = Arc::clone(&fail_second_once);
    crawl
        .handle(&product, move |ctx: CrawlContext<()>| {
            let products_handle = products_handle.clone();
            let p1_counter = Arc::clone(&p1_counter);
            let p2_counter = Arc::clone(&p2_counter);
            let fail_once = Arc::clone(&fail_once);
            async move {
                let read = ctx
                    .page()?
                    .read(product_fields())
                    .typed::<CatalogProduct>()
                    .await?;
                if read.values.id == "P-0001" {
                    p1_counter.fetch_add(1, Ordering::SeqCst);
                } else if read.values.id == "P-0002" {
                    p2_counter.fetch_add(1, Ordering::SeqCst);
                    if fail_once.swap(false, Ordering::SeqCst) {
                        return Err("transient failure on P-0002".into());
                    }
                }
                ctx.push(&products_handle, &read.values).await?;
                Ok(())
            }
        })
        .unwrap();

    let run_id = RunId::parse("j005-retry-failed").unwrap();
    let started = foxhound
        .start_crawl(
            &crawl,
            [
                Seed::new(&first_url, &product, ()),
                Seed::new(&second_url, &product, ()),
            ],
        )
        .run_id(&run_id)
        .settings(build_settings(0))
        .await
        .unwrap();
    let initial_report = crawl.serve(&started).await.unwrap();
    assert_eq!(initial_report.report.lifecycle, Lifecycle::Finished);

    let initial_outcomes: Vec<CrawlRequestOutcome> =
        started.outcomes().try_collect().await.unwrap();
    let initial_succeeded_ids: BTreeSet<String> = initial_outcomes
        .iter()
        .filter(|o| o.ending.kind() == OutcomeKind::Succeeded)
        .map(|o| o.request.id.clone())
        .collect();
    let last_before_position = initial_outcomes.last().map_or(0, |o| o.position);
    assert_eq!(initial_succeeded_ids.len(), 1, "{initial_outcomes:?}");

    let failed_before = started.failed_requests().await.unwrap();
    assert_eq!(failed_before.len(), 1, "{failed_before:?}");
    assert!(
        failed_before[0].request.url.ends_with("/products/P-0002"),
        "{failed_before:?}"
    );
    let failed_ids: BTreeSet<String> = failed_before.iter().map(|o| o.request.id.clone()).collect();

    let readmitted = started
        .retry_failed()
        .settings(build_settings(1))
        .await
        .unwrap();
    assert_eq!(readmitted, failed_before.len() as u64);

    let after_report = crawl.serve(&started).await.unwrap();
    assert_eq!(after_report.report.lifecycle, Lifecycle::Finished);

    let after_outcomes: Vec<CrawlRequestOutcome> = started
        .outcomes()
        .after(last_before_position)
        .try_collect()
        .await
        .unwrap();
    let after_ids: BTreeSet<String> = after_outcomes
        .iter()
        .map(|o| o.request.id.clone())
        .collect();
    let retried_succeeded: BTreeSet<String> = after_outcomes
        .iter()
        .filter(|o| o.ending.kind() == OutcomeKind::Succeeded)
        .map(|o| o.request.id.clone())
        .collect();
    assert!(
        initial_succeeded_ids.is_disjoint(&after_ids),
        "already-succeeded requests must not be re-admitted: {after_ids:?}"
    );
    assert_eq!(retried_succeeded, failed_ids);
    assert_eq!(p1_calls.load(Ordering::SeqCst), 1);
    assert_eq!(p2_calls.load(Ordering::SeqCst), 2);

    let records: Vec<CatalogProduct> = started
        .records(&products_ds)
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .into_iter()
        .map(|record| record.value)
        .collect();
    let record_ids: BTreeSet<&str> = records.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(records.len(), 2, "{records:?}");
    assert_eq!(record_ids, BTreeSet::from(["P-0001", "P-0002"]));
    let failed_after = started.failed_requests().await.unwrap();
    assert!(failed_after.is_empty(), "{failed_after:?}");
    assert_eq!(
        started
            .retry_failed()
            .settings(build_settings(1))
            .await
            .unwrap(),
        0
    );
}

async fn check_stop_within_timeout_close(
    foxhound: &goodfetch_foxhound::Foxhound,
    proving_ground: &goodfetch_test_support::ProvingGround,
    extraction: &goodfetch_foxhound::CrawlExtraction,
    pages: &goodfetch_foxhound::Dataset<Value>,
) {
    use std::time::{Duration, Instant};

    use futures_util::TryStreamExt as _;
    use goodfetch_foxhound::settings::timeout;
    use goodfetch_foxhound::{RunId, Seed};
    use goodfetch_protocol::foxhound::crawl::CODE_FREE_LABEL;
    use goodfetch_protocol::run::Lifecycle;

    let close_timeout = Duration::from_secs(5);
    let start = proving_ground.start_url("catalog/1").unwrap();
    let settings = sdk_settings(proving_ground).set(timeout::CLOSE, close_timeout);
    let live = foxhound
        .start_crawl(extraction.clone(), [Seed::named(&start, CODE_FREE_LABEL)])
        .run_id(&RunId::parse("j005-stop-within-close").unwrap())
        .settings(settings)
        .await
        .unwrap();

    let mut stream = live.records(pages);
    let first = stream.try_next().await.unwrap();
    assert!(first.is_some(), "expected at least one Record before stop");
    drop(stream);

    let started_stop = Instant::now();
    let stopped = live.stop().await.unwrap().into_inner();
    let elapsed = started_stop.elapsed();

    assert_eq!(stopped.report.lifecycle, Lifecycle::Stopped);
    assert!(
        stopped.report.checkpoint.is_some(),
        "stop() must leave a resumable Checkpoint"
    );
    assert!(
        elapsed < close_timeout,
        "stop() took {elapsed:?}, exceeding timeout.close ({close_timeout:?})"
    );
}

/// Covers: story:3-23, story:6-306, story:11-1088, row:RT-10, row:RT-11, row:durability-resume
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "a Journey variant reads as its file: each step, then each check, in order"
)]
fn sdk_rust() {
    use futures_util::TryStreamExt as _;
    use goodfetch_foxhound::{
        ConnectOptions, Crawl, CrawlExtraction, EngineChoice, Foxhound, RunId, Seed, StartedAs,
    };
    use goodfetch_protocol::foxhound::crawl::{CODE_FREE_DATASET, CODE_FREE_LABEL};
    use goodfetch_test_support::real_time_runtime;

    let mut run = JourneyRun::start(
        "J-005",
        "sdk-rust",
        Path::new(FOXHOUND),
        ResultDocument::journey,
    )
    .expect("J-005's sdk-rust variant starts");
    run.surface_package("goodfetch-foxhound", env!("CARGO_PKG_VERSION"));
    run.env()
        .user_configuration("daemon.idle_timeout = 60000\n");
    let runtime = real_time_runtime();
    let pages = Crawl::new().dataset::<Value>(CODE_FREE_DATASET).unwrap();
    let extraction: CrawlExtraction = serde_json::from_value(json!({
        "formats": { "markdown": true },
        "follow": "scope",
        "fields": fields_read(),
    }))
    .unwrap();

    let mut pids: Vec<Value> = Vec::new();
    let mut first_client: Option<Foxhound> = None;
    let mut second_client: Option<Foxhound> = None;
    let mut resumed_run: Option<goodfetch_foxhound::CrawlRun> = None;
    let mut started_as = StartedAs::New;
    let mut before: Vec<Value> = Vec::new();
    let mut after: Vec<Value> = Vec::new();
    let mut committed: Vec<Value> = Vec::new();

    run.step("Start the Daemon", |run| {
        let started = json_of(run.engine(), run.env(), &["daemon", "start", "--json"]);
        pids.push(started["pid"].clone());
    });

    run.step(
        "Start a Crawl of the catalog on the Daemon, reading its Records as they arrive",
        |run| {
            let proving_ground = run.proving_ground().expect("J-005 has a Proving ground");
            let start = proving_ground.start_url("catalog/1").unwrap();
            let settings = sdk_settings(proving_ground);
            let options = ConnectOptions::default()
                .engine(EngineChoice::Daemon)
                .environment(run.env().env_os());
            let (foxhound, records) = runtime.block_on(async {
                let foxhound = Foxhound::connect(options).await.unwrap();
                let started = foxhound
                    .start_crawl(extraction.clone(), [Seed::named(&start, CODE_FREE_LABEL)])
                    .run_id(&RunId::parse(RUN).unwrap())
                    .settings(settings)
                    .await
                    .unwrap();
                let mut stream = started.records(&pages);
                let mut collected = Vec::new();
                while let Some(record) = stream.try_next().await.unwrap() {
                    collected.push(json!({
                        "number": record.number,
                        "value": record.value,
                    }));
                    if collected.len() >= BEFORE_THE_KILL {
                        break;
                    }
                }
                (foxhound, collected)
            });
            assert_eq!(records.len(), BEFORE_THE_KILL, "{records:?}");
            before = records;
            first_client = Some(foxhound);
        },
    );

    run.step(
        "Kill the Daemon (`kill -9`) once the Crawl has committed some Records",
        |run| {
            let pid = daemon_pid(run.env(), run.engine());
            assert_eq!(pid, pids[0], "the Daemon the person started still runs");
            kill(&pid);
            wait_until_stopped(run.env());
            if let Some(client) = first_client.take() {
                let _ = runtime.block_on(client.close());
            }
        },
    );

    run.step(
        "Start the Daemon again and resume the Crawl by its Run ID",
        |run| {
            let proving_ground = run.proving_ground().expect("J-005 has a Proving ground");
            let start = proving_ground.start_url("catalog/1").unwrap();
            let settings = sdk_settings(proving_ground);
            let started = json_of(run.engine(), run.env(), &["daemon", "start", "--json"]);
            pids.push(started["pid"].clone());
            let options = ConnectOptions::default()
                .engine(EngineChoice::Daemon)
                .environment(run.env().env_os());
            let (foxhound, resumed) = runtime.block_on(async {
                let foxhound = Foxhound::connect(options).await.unwrap();
                let resumed = foxhound
                    .start_crawl(extraction.clone(), [Seed::named(&start, CODE_FREE_LABEL)])
                    .run_id(&RunId::parse(RUN).unwrap())
                    .settings(settings)
                    .await
                    .unwrap();
                (foxhound, resumed)
            });
            started_as = resumed.started_as();
            second_client = Some(foxhound);
            resumed_run = Some(resumed);
        },
    );

    run.step("Read the Crawl's Records until it finishes", |_| {
        let resumed = resumed_run.as_ref().expect("resumed crawl");
        let last = before
            .last()
            .and_then(|record| record["number"].as_u64())
            .expect("Records were read before the kill");
        let (followed_after, all_committed) = runtime.block_on(async {
            let after_fut = async {
                let mut stream = resumed.records(&pages).after(last);
                let mut items = Vec::new();
                while let Some(record) = stream.try_next().await.unwrap() {
                    items.push(json!({
                        "number": record.number,
                        "value": record.value,
                    }));
                }
                items
            };
            let finish_fut = async {
                let _ = resumed.finish().await.unwrap();
            };
            let (items, ()) = tokio::join!(after_fut, finish_fut);
            let mut all_stream = resumed.records(&pages);
            let mut all = Vec::new();
            while let Some(record) = all_stream.try_next().await.unwrap() {
                all.push(json!({
                    "number": record.number,
                    "value": record.value,
                }));
            }
            (items, all)
        });
        after = followed_after;
        committed = all_committed;
    });

    run.check(
        "The kill lost none of the Records the Crawl committed before it: the Crawl resumed from its own state",
        |_| {
            assert_eq!(
                (
                    &committed[..before.len().min(committed.len())],
                    pids[0] != pids[1] && pids[1].is_u64(),
                    started_as,
                ),
                (&before[..], true, StartedAs::Resumed),
                "{pids:?}"
            );
        },
    );

    run.check(
        "No Record was delivered twice, across the kill and the resume",
        |_| {
            let delivered: Vec<Value> = before.iter().chain(&after).cloned().collect();
            let expected: Vec<Value> = (1..=committed.len()).map(|number| json!(number)).collect();
            let ids: BTreeSet<String> = products(&committed)
                .iter()
                .map(|product| product["id"].to_string())
                .collect();
            assert_eq!(
                (numbers(&delivered), &delivered, ids.len()),
                (expected, &committed, products(&committed).len()),
            );
        },
    );

    run.expect_task(
        "The oracle verifies the resumed Crawl's Records",
        &json!({ "status": "success", "records": products(&committed) }),
    );

    run.check(
        "Resuming with an undeclared Label fails with `label_unknown`, changed seeds or a changed Plan file fail with `run_conflict`, and a changed fixed key (`crawl.keep_url_fragment` or scope) fails with `setting_not_applicable`",
        |run| {
            let proving_ground = run.proving_ground().expect("J-005 has a Proving ground");
            let client = second_client.as_ref().expect("second client connected");
            runtime.block_on(check_story_1088_refusals(client, proving_ground));
        },
    );

    run.check(
        "Starting the finished Crawl a third time under its Run ID reports `nothingDone: already_ended`",
        |run| {
            let proving_ground = run.proving_ground().expect("J-005 has a Proving ground");
            let client = second_client.as_ref().expect("second client connected");
            runtime.block_on(check_third_start_already_ended(
                client,
                proving_ground,
                &extraction,
            ));
        },
    );

    run.check(
        "`retryFailed()` re-admits only failed requests of a catalog crawl in the same Run and Dataset, answers how many, and commits no Record twice",
        |run| {
            let proving_ground = run.proving_ground().expect("J-005 has a Proving ground");
            let client = second_client.as_ref().expect("second client connected");
            runtime.block_on(check_retry_failed_on_catalog(client, proving_ground));
        },
    );

    run.check(
        "`stop()` on an active catalog crawl returns a stopped Run report within `timeout.close`",
        |run| {
            let proving_ground = run.proving_ground().expect("J-005 has a Proving ground");
            let client = second_client.as_ref().expect("second client connected");
            runtime.block_on(check_stop_within_timeout_close(
                client,
                proving_ground,
                &extraction,
                &pages,
            ));
        },
    );

    drop(resumed_run.take());
    if let Some(client) = second_client.take() {
        let _ = runtime.block_on(client.close());
    }
    let _ = command_line(run.env(), run.engine())
        .args(["daemon", "stop"])
        .run();
    run.finish()
        .expect("J-005's sdk-rust document is written")
        .assert_proved();
}
