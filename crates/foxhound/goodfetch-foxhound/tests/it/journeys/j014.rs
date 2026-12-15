//! J-014, "Pause a Crawl, restart the Daemon and resume it", on the `cli`
//! surface (ADRs 0063, 0075 and 0094): a person starts a code-free crawl of
//! the Proving ground's catalog on the Daemon with Foxhound's shipped
//! executable, pauses it once some Records are committed, restarts the
//! Daemon, checks the crawl is still paused and resumes it by its Run ID,
//! then reads its Records once it finishes.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_test_support::{JourneyRun, cli as command_line};
use serde_json::{Value, json};

use crate::journeys::j001::json_of;
use crate::journeys::j005::{
    RUN, dataset, first_records, numbers, products, resume_crawl, resumed_on, start_crawl,
};

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");

/// How many Records the person reads before pausing the crawl.
const BEFORE_THE_PAUSE: usize = 3;

/// The stop reason of a Run its pause stopped.
fn paused_for() -> Value {
    json!({ "kind": "pause" })
}

/// Covers: `story:3-35`, `row:RT-11`
#[test]
fn cli() {
    let mut run = JourneyRun::start("J-014", "cli", Path::new(FOXHOUND), ResultDocument::journey)
        .expect("J-014's cli variant starts");
    run.env()
        .user_configuration("daemon.idle_timeout = 60000\n");
    let mut settings = PathBuf::new();
    let mut started = Value::Null;
    let mut before: Vec<Value> = Vec::new();
    let mut pause_exit = None;
    let mut paused = Value::Null;
    let mut restarted = Value::Null;
    let mut after_the_restart = Value::Null;
    let mut resumed = Value::Null;
    let mut ended = Value::Null;
    let mut committed: Vec<Value> = Vec::new();

    run.step("Start a Crawl of the catalog on the Daemon", |run| {
        started = json_of(run.engine(), run.env(), &["daemon", "start", "--json"]);
        settings = start_crawl(run);
    });
    run.step(
        "Pause the Crawl once it has committed some Records",
        |run| {
            before = first_records(run, BEFORE_THE_PAUSE);
            let output = command_line(run.env(), run.engine())
                .args(["run", "pause", RUN, "--json"])
                .run()
                .unwrap();
            pause_exit = output.exit;
            paused = serde_json::from_str(&output.stdout)
                .unwrap_or_else(|error| panic!("{error}: {}{}", output.stdout, output.stderr));
        },
    );
    run.step("Restart the Daemon", |run| {
        restarted = json_of(run.engine(), run.env(), &["daemon", "restart", "--json"]);
    });
    run.step("Resume the Crawl by its Run ID and let it finish", |run| {
        after_the_restart = json_of(run.engine(), run.env(), &["run", "progress", RUN, "--json"]);
        resumed = resume_crawl(run, &settings);
        ended = json_of(run.engine(), run.env(), &["run", "report", RUN, "--json"]);
        committed = dataset(run);
    });

    run.check(
        "The pause stopped the Crawl as resumable, with its Checkpoint, and returned its Run report",
        |_| {
            // `20`: the Run ended `stopped`, resumable by its Run ID.
            assert_eq!(
                (
                    pause_exit,
                    &paused["run_id"],
                    &paused["lifecycle"],
                    &paused["stop_reason"],
                    &paused["checkpoint"]["run_id"],
                ),
                (Some(20), &json!(RUN), &json!("stopped"), &paused_for(), &json!(RUN)),
                "{paused}"
            );
        },
    );
    run.check(
        "After the restart the Crawl was still paused, and resuming it reached the same run rather than a new one",
        |_| {
            assert!(
                started["pid"].is_u64()
                    && restarted["pid"].is_u64()
                    && restarted["pid"] != started["pid"],
                "{started} {restarted}"
            );
            assert_eq!(
                (
                    &after_the_restart["lifecycle"],
                    &after_the_restart["stop_reason"],
                    &resumed,
                    &ended["run_id"],
                    &ended["lifecycle"],
                ),
                (
                    &json!("stopped"),
                    &paused_for(),
                    &resumed_on(RUN),
                    &json!(RUN),
                    &json!("finished"),
                ),
                "{after_the_restart} {resumed} {ended}"
            );
        },
    );
    run.check(
        "No Record is in the Crawl's Dataset twice, across the pause and the resume",
        |_| {
            let ids: BTreeSet<String> = products(&committed)
                .iter()
                .map(|product| product["id"].to_string())
                .collect();
            let expected: Vec<Value> = (1..=committed.len()).map(|number| json!(number)).collect();
            assert_eq!(
                (
                    !before.is_empty()
                        && before.len() < committed.len()
                        && committed.starts_with(&before),
                    numbers(&committed),
                    ids.len(),
                ),
                (true, expected, products(&committed).len()),
                "{before:?}"
            );
        },
    );
    run.expect_task(
        "The oracle verifies the resumed Crawl's Records",
        &json!({ "status": "success", "records": products(&committed) }),
    );
    // The Daemon the person restarted stops before the home goes.
    let _ = command_line(run.env(), FOXHOUND)
        .args(["daemon", "stop"])
        .run();
    run.finish()
        .expect("J-014's document is written")
        .assert_proved();
}

fn sdk_settings(
    proving_ground: &goodfetch_test_support::ProvingGround,
    delay: std::time::Duration,
) -> goodfetch_foxhound::settings::Settings {
    use std::collections::BTreeMap;

    use goodfetch_foxhound::settings::{Settings, egress, fetch, network, politeness};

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
        .set(politeness::domain::DELAY, Some(delay))
}

/// Covers: `story:3-35`, `row:RT-11`
#[test]
fn sdk_rust() {
    use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
    use std::time::Duration;

    use futures_util::TryStreamExt as _;
    use goodfetch_foxhound::{
        ConnectOptions, Crawl, CrawlExtraction, CrawlRun, CrawlRunProgress, CrawlRunReport,
        EngineChoice, Foxhound, RunId, RunReport, Seed, StartedAs,
    };
    use goodfetch_protocol::foxhound::crawl::{CODE_FREE_DATASET, CODE_FREE_LABEL};
    use goodfetch_protocol::run::{Lifecycle, StopReason};
    use goodfetch_test_support::real_time_runtime;

    use crate::journeys::j005::fields_read;

    let mut run = JourneyRun::start(
        "J-014",
        "sdk-rust",
        Path::new(FOXHOUND),
        ResultDocument::journey,
    )
    .expect("J-014's sdk-rust variant starts");
    run.surface_package("goodfetch-foxhound", env!("CARGO_PKG_VERSION"));
    run.env()
        .user_configuration("daemon.idle_timeout = 60000\n");

    let runtime = real_time_runtime();
    let run_id = RunId::parse(RUN).unwrap();
    let pages = Crawl::new().dataset::<Value>(CODE_FREE_DATASET).unwrap();
    let extraction: CrawlExtraction = serde_json::from_value(json!({
        "formats": { "markdown": true },
        "follow": "scope",
        "fields": fields_read(),
    }))
    .unwrap();

    let mut started_daemon = Value::Null;
    let mut restarted_daemon = Value::Null;
    let mut first_client: Option<Foxhound> = None;
    let mut first_run: Option<CrawlRun> = None;
    let mut second_client: Option<Foxhound> = None;
    let mut resumed_run: Option<CrawlRun> = None;
    let mut before: Vec<Value> = Vec::new();
    let mut paused_report: Option<RunReport> = None;
    let mut after_restart: Option<CrawlRunProgress> = None;
    let mut resumed_as = StartedAs::New;
    let mut finished_report: Option<CrawlRunReport> = None;
    let mut committed: Vec<Value> = Vec::new();

    let body = catch_unwind(AssertUnwindSafe(|| {
        run.step("Start a Crawl of the catalog on the Daemon", |run| {
            started_daemon = json_of(run.engine(), run.env(), &["daemon", "start", "--json"]);
            let proving_ground = run.proving_ground().expect("J-014 has a Proving ground");
            let start = proving_ground.start_url("catalog/1").unwrap();
            let settings = sdk_settings(proving_ground, Duration::from_millis(200));
            let options = ConnectOptions::default()
                .engine(EngineChoice::Daemon)
                .environment(run.env().env_os());
            let (foxhound, started) = runtime.block_on(async {
                let foxhound = Foxhound::connect(options).await.unwrap();
                let started = foxhound
                    .start_crawl(extraction.clone(), [Seed::named(&start, CODE_FREE_LABEL)])
                    .run_id(&run_id)
                    .settings(settings)
                    .await
                    .unwrap();
                (foxhound, started)
            });
            assert_eq!(started.started_as(), StartedAs::New);
            first_client = Some(foxhound);
            first_run = Some(started);
        });

        run.step("Pause the Crawl once it has committed some Records", |_| {
            let started = first_run.as_ref().expect("initial crawl started");
            let (collected, paused) = runtime.block_on(async {
                let mut stream = started.records(&pages);
                let mut items = Vec::new();
                while let Some(record) = stream.try_next().await.unwrap() {
                    items.push(json!({
                        "number": record.number,
                        "url": record.url,
                        "value": record.value,
                    }));
                    if items.len() >= BEFORE_THE_PAUSE {
                        break;
                    }
                }
                drop(stream);
                let paused = started.run().pause().await.unwrap().into_inner();
                (items, paused)
            });
            assert_eq!(collected.len(), BEFORE_THE_PAUSE, "{collected:?}");
            before = collected;
            paused_report = Some(paused);
            drop(first_run.take());
            if let Some(client) = first_client.take() {
                runtime.block_on(client.close()).unwrap();
            }
        });

        run.step("Restart the Daemon", |run| {
            restarted_daemon = json_of(run.engine(), run.env(), &["daemon", "restart", "--json"]);
        });

        run.step("Resume the Crawl by its Run ID and let it finish", |run| {
            let proving_ground = run.proving_ground().expect("J-014 has a Proving ground");
            let start = proving_ground.start_url("catalog/1").unwrap();
            let settings = sdk_settings(proving_ground, Duration::ZERO);
            let options = ConnectOptions::default()
                .engine(EngineChoice::Daemon)
                .environment(run.env().env_os());
            let (foxhound, snapshot, resumed, ended, all_committed) = runtime.block_on(async {
                let foxhound = Foxhound::connect(options).await.unwrap();
                let view = foxhound.open_crawl_run(&run_id).unwrap();
                let mut progress_stream = view.progress();
                let snapshot = progress_stream
                    .try_next()
                    .await
                    .unwrap()
                    .expect("paused run progress snapshot")
                    .into_inner();
                drop(progress_stream);
                view.close();

                let resumed = foxhound
                    .start_crawl(extraction.clone(), [Seed::named(&start, CODE_FREE_LABEL)])
                    .run_id(&run_id)
                    .settings(settings)
                    .await
                    .unwrap();
                let ended = resumed.finish().await.unwrap().into_inner();
                let mut stream = resumed.records(&pages);
                let mut all = Vec::new();
                while let Some(record) = stream.try_next().await.unwrap() {
                    all.push(json!({
                        "number": record.number,
                        "url": record.url,
                        "value": record.value,
                    }));
                }
                (foxhound, snapshot, resumed, ended, all)
            });
            resumed_as = resumed.started_as();
            after_restart = Some(snapshot);
            finished_report = Some(ended);
            committed = all_committed;
            resumed_run = Some(resumed);
            second_client = Some(foxhound);
        });

        run.check(
            "The pause stopped the Crawl as resumable, with its Checkpoint, and returned its Run report",
            |_| {
                let paused = paused_report.as_ref().expect("pause returned a RunReport");
                assert_eq!(
                    (
                        &paused.run_id,
                        paused.lifecycle,
                        paused.stop_reason.as_ref(),
                        paused.checkpoint.as_ref().map(|c| &c.run_id),
                    ),
                    (
                        &run_id,
                        Lifecycle::Stopped,
                        Some(&StopReason::Pause),
                        Some(&run_id),
                    ),
                    "{paused:?}"
                );
            },
        );

        run.check(
            "After the restart the Crawl was still paused, and resuming it reached the same run rather than a new one",
            |_| {
                assert!(
                    started_daemon["pid"].is_u64()
                        && restarted_daemon["pid"].is_u64()
                        && restarted_daemon["pid"] != started_daemon["pid"],
                    "{started_daemon} {restarted_daemon}"
                );
                let snapshot = after_restart.as_ref().expect("post-restart progress");
                let ended = finished_report.as_ref().expect("finished report");
                assert_eq!(
                    (
                        &snapshot.progress.run_id,
                        snapshot.progress.lifecycle,
                        snapshot.progress.stop_reason.as_ref(),
                        resumed_as,
                        &ended.report.run_id,
                        ended.report.lifecycle,
                    ),
                    (
                        &run_id,
                        Lifecycle::Stopped,
                        Some(&StopReason::Pause),
                        StartedAs::Resumed,
                        &run_id,
                        Lifecycle::Finished,
                    ),
                    "{snapshot:?} {ended:?}"
                );
            },
        );

        run.check(
            "No Record is in the Crawl's Dataset twice, across the pause and the resume",
            |_| {
                let urls: BTreeSet<&str> = committed
                    .iter()
                    .filter_map(|record| record["url"].as_str())
                    .collect();
                let product_list = products(&committed);
                let ids: BTreeSet<String> = product_list
                    .iter()
                    .map(|product| product["id"].to_string())
                    .collect();
                let expected: Vec<Value> = (1..=committed.len()).map(|n| json!(n)).collect();
                assert_eq!(
                    (
                        !before.is_empty()
                            && before.len() < committed.len()
                            && committed.starts_with(&before),
                        numbers(&committed),
                        urls.len(),
                        ids.len(),
                    ),
                    (true, expected, committed.len(), product_list.len()),
                    "{before:?}"
                );
            },
        );

        run.expect_task(
            "The oracle verifies the resumed Crawl's Records",
            &json!({ "status": "success", "records": products(&committed) }),
        );
    }));

    drop(resumed_run.take());
    if let Some(client) = second_client.take() {
        let _ = runtime.block_on(client.close());
    }
    drop(first_run.take());
    if let Some(client) = first_client.take() {
        let _ = runtime.block_on(client.close());
    }
    let _ = command_line(run.env(), FOXHOUND)
        .args(["daemon", "stop"])
        .run();

    if let Err(payload) = body {
        resume_unwind(payload);
    }

    run.finish()
        .expect("J-014's sdk-rust document is written")
        .assert_proved();
}
