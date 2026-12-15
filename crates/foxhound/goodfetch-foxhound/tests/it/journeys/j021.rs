//! J-021, "Feed a keep-alive run new work until it is let finish", on the
//! `sdk-rust` surface (ADRs 0063, 0093 and 0102): starts a keep-alive crawl of
//! the catalog through `goodfetch-foxhound` with nothing admitted to do, proves
//! deterministically (zero wall-clock sleeps) that it stays `running` and
//! `idle` while waiting for work, feeds it the catalog's first listing page via
//! `add_seed()`, confirms it processes the added work while staying `running`,
//! lets it finish with `finish()`, and verifies every Record of `catalog/1`
//! against the oracle.

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::Path;
use std::time::Duration;

use futures_util::TryStreamExt as _;
use goodfetch_foxhound::settings::{
    Settings, crawl as crawl_settings, egress, fetch, network, politeness,
};
use goodfetch_foxhound::{
    ConnectOptions, Crawl, CrawlExtraction, CrawlRun, CrawlRunProgress, CrawlRunReport,
    EngineChoice, Enqueued, Foxhound, NotAddedReason, RunId, Seed, StartedAs,
};
use goodfetch_protocol::foxhound::crawl::{CODE_FREE_DATASET, CODE_FREE_LABEL};
use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_protocol::run::{Completeness, Lifecycle, ProgressMessage};
use goodfetch_test_support::{
    DAEMON_DEADLINE, Daemon, JourneyRun, ProvingGround, real_time_runtime,
};
use serde_json::{Value, json};

use crate::journeys::j005::{fields_read, products};

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");
const RUN_ID: &str = "keep-alive-catalog";
const IDLE_PROGRESS_MESSAGE: &str = "waiting for work";

fn keep_alive_settings(proving_ground: &ProvingGround) -> Settings {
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
        .set(politeness::domain::CONCURRENCY, 4)
        .set(politeness::domain::DELAY, Some(Duration::ZERO))
        .set(crawl_settings::KEEP_ALIVE, true)
}

async fn read_next_progress_matching(
    stream: &mut goodfetch_foxhound::EventStream<goodfetch_foxhound::Answer<CrawlRunProgress>>,
    predicate: impl Fn(&CrawlRunProgress) -> bool,
    ended_message: &str,
) -> CrawlRunProgress {
    while let Some(answer) = stream.try_next().await.unwrap() {
        let snapshot = answer.into_inner();
        assert!(
            !snapshot.progress.last,
            "{ended_message}: {:?}",
            snapshot.progress.lifecycle
        );
        if predicate(&snapshot) {
            return snapshot;
        }
    }
    panic!("progress stream ended early: {ended_message}");
}

/// Covers: `row:RT-12`, `story:3-128`, `story:6-210`
#[test]
fn sdk_rust() {
    let mut run = JourneyRun::start(
        "J-021",
        "sdk-rust",
        Path::new(FOXHOUND),
        ResultDocument::journey,
    )
    .expect("J-021's sdk-rust variant starts");
    run.surface_package("goodfetch-foxhound", env!("CARGO_PKG_VERSION"));
    let runtime = real_time_runtime();
    let run_id = RunId::parse(RUN_ID).unwrap();
    let pages = Crawl::new().dataset::<Value>(CODE_FREE_DATASET).unwrap();
    let extraction: CrawlExtraction = serde_json::from_value(json!({
        "formats": { "markdown": true },
        "follow": "scope",
        "fields": fields_read(),
    }))
    .unwrap();

    let mut daemon_handle: Option<Daemon> = None;
    let mut foxhound_handle: Option<Foxhound> = None;
    let mut crawl_run: Option<CrawlRun> = None;
    let mut initial_seeds: Vec<Enqueued> = Vec::new();
    let mut idle_before_wait: Option<CrawlRunProgress> = None;
    let mut idle_probe: Option<Enqueued> = None;
    let mut idle_after_wait: Option<CrawlRunProgress> = None;
    let mut added_seed: Option<Enqueued> = None;
    let mut idle_after_work: Option<CrawlRunProgress> = None;
    let mut finished_report: Option<CrawlRunReport> = None;
    let mut committed: Vec<Value> = Vec::new();

    let body = catch_unwind(AssertUnwindSafe(|| {
        run.step(
            "Start a keep-alive Crawl of the catalog with no seed",
            |run| {
                let proving_ground = run.proving_ground().expect("J-021 has a Proving ground");
                let daemon = Daemon::start_program(run.env(), run.engine(), DAEMON_DEADLINE)
                    .expect("J-021's Foxhound Daemon starts");
                daemon_handle = Some(daemon);
                let options = ConnectOptions::default()
                    .engine(EngineChoice::Daemon)
                    .environment(run.env().env_os());
                let settings = keep_alive_settings(proving_ground);
                let (foxhound, started) = runtime.block_on(async {
                    let foxhound = Foxhound::connect(options).await.unwrap();
                    // `crawl.start` requires at least one seed entry in the protocol schema;
                    // a refused relative URL admits zero work so the keep-alive Frontier starts empty.
                    let started = foxhound
                        .start_crawl(
                            extraction.clone(),
                            [Seed::named("/no-initial-seed", CODE_FREE_LABEL)],
                        )
                        .run_id(&run_id)
                        .settings(settings)
                        .await
                        .unwrap();
                    (foxhound, started)
                });
                assert_eq!(started.started_as(), StartedAs::New);
                initial_seeds = started.seeds().to_vec();
                foxhound_handle = Some(foxhound);
                crawl_run = Some(started);
            },
        );

        run.step("Wait while the Crawl has nothing to do", |_| {
            let started = crawl_run.as_ref().expect("keep-alive crawl started");
            let (before, probe, after) = runtime.block_on(async {
                let mut stream = started.progress();
                let before = read_next_progress_matching(
                    &mut stream,
                    |snapshot| snapshot.idle == Some(true),
                    "keep-alive crawl ended before entering idle",
                )
                .await;
                // Round-trip through the live keep-alive intake loop after entering idle:
                // a non-keep-alive crawl closes intake (`run_not_found`) instead of answering.
                let probe = started
                    .add_seed(Seed::named("/still-no-work", CODE_FREE_LABEL))
                    .await
                    .unwrap();
                // Also bump the Run's live progress stream via `run.set_progress_message`
                // (fails with `run_not_found` if ended) and observe the later idle snapshot.
                let message = ProgressMessage::parse(IDLE_PROGRESS_MESSAGE)
                    .expect("progress message within max length");
                started.run().set_progress_message(message).await.unwrap();
                let after = read_next_progress_matching(
                    &mut stream,
                    |snapshot| {
                        snapshot
                            .progress
                            .message
                            .as_ref()
                            .map(ProgressMessage::as_str)
                            == Some(IDLE_PROGRESS_MESSAGE)
                    },
                    "keep-alive crawl ended while idle",
                )
                .await;
                (before, probe, after)
            });
            idle_before_wait = Some(before);
            idle_probe = Some(probe);
            idle_after_wait = Some(after);
        });

        run.step(
            "Add the catalog's first listing page to the Crawl as new work",
            |run| {
                let started = crawl_run.as_ref().expect("keep-alive crawl started");
                let proving_ground = run.proving_ground().expect("J-021 has a Proving ground");
                let start = proving_ground.start_url("catalog/1").unwrap();
                let (enqueued, drained) = runtime.block_on(async {
                    let enqueued = started
                        .add_seed(Seed::named(&start, CODE_FREE_LABEL))
                        .await
                        .unwrap();
                    let mut stream = started.progress();
                    let drained = read_next_progress_matching(
                        &mut stream,
                        |snapshot| {
                            snapshot
                                .requests
                                .as_ref()
                                .is_some_and(|requests| requests.succeeded > 0)
                                && snapshot.idle == Some(true)
                        },
                        "keep-alive crawl ended before finish()",
                    )
                    .await;
                    (enqueued, drained)
                });
                added_seed = Some(enqueued);
                idle_after_work = Some(drained);
            },
        );

        run.step(
            "Let the Crawl finish once its work is added, and wait for it to end",
            |_| {
                let started = crawl_run.as_ref().expect("keep-alive crawl started");
                let (report, records) = runtime.block_on(async {
                    let report = started.finish().await.unwrap().into_inner();
                    let mut stream = started.records(&pages);
                    let mut items = Vec::new();
                    while let Some(record) = stream.try_next().await.unwrap() {
                        items.push(json!({
                            "number": record.number,
                            "url": record.url,
                            "value": record.value,
                        }));
                    }
                    (report, items)
                });
                finished_report = Some(report);
                committed = records;
            },
        );

        run.check(
            "While it had nothing to do, the Crawl stayed `running` and did not end",
            |_| {
                assert_eq!(initial_seeds.len(), 1, "{initial_seeds:?}");
                assert!(
                    matches!(
                        &initial_seeds[0],
                        Enqueued::NotAdded {
                            reason: NotAddedReason::InvalidUrl,
                            ..
                        }
                    ),
                    "{initial_seeds:?}"
                );
                let before = idle_before_wait.as_ref().expect("idle before wait");
                assert_eq!(
                    (before.progress.lifecycle, before.idle, before.progress.last),
                    (Lifecycle::Running, Some(true), false),
                    "{before:?}"
                );
                assert!(
                    matches!(
                        idle_probe.as_ref(),
                        Some(Enqueued::NotAdded {
                            reason: NotAddedReason::InvalidUrl,
                            ..
                        })
                    ),
                    "{idle_probe:?}"
                );
                let after = idle_after_wait.as_ref().expect("idle after wait");
                assert_eq!(
                    (
                        after.progress.lifecycle,
                        after.idle,
                        after.progress.last,
                        after.progress.message.as_ref().map(ProgressMessage::as_str),
                    ),
                    (
                        Lifecycle::Running,
                        Some(true),
                        false,
                        Some(IDLE_PROGRESS_MESSAGE),
                    ),
                    "{after:?}"
                );
                let requests = after.requests.as_ref().expect("request counts while idle");
                assert_eq!(
                    (requests.succeeded, requests.pending, requests.handling),
                    (0, 0, 0),
                    "{requests:?}"
                );
                assert!(
                    after.progress.position > before.progress.position,
                    "expected progress position to advance while idle: before={} after={}",
                    before.progress.position,
                    after.progress.position
                );
            },
        );

        run.check(
            "The Crawl took the added work as it arrived, and ended only after it was let finish and its work was done",
            |_| {
                assert!(
                    matches!(added_seed.as_ref(), Some(Enqueued::Added { .. })),
                    "{added_seed:?}"
                );
                let drained = idle_after_work.as_ref().expect("idle after work");
                let drained_requests = drained.requests.as_ref().expect("drained request counts");
                assert_eq!(
                    (
                        drained.progress.lifecycle,
                        drained.idle,
                        drained.progress.last,
                    ),
                    (Lifecycle::Running, Some(true), false),
                    "{drained:?}"
                );
                assert!(drained_requests.succeeded > 0, "{drained_requests:?}");
                let report = finished_report.as_ref().expect("finished report");
                assert_eq!(
                    (
                        &report.report.run_id,
                        report.report.lifecycle,
                        report.report.completeness,
                        committed.len() as u64,
                    ),
                    (
                        &run_id,
                        Lifecycle::Finished,
                        Completeness::Complete,
                        drained_requests.succeeded,
                    ),
                    "{report:?}"
                );
            },
        );

        run.expect_task(
            "The oracle verifies the Crawl's Records",
            &json!({ "status": "success", "records": products(&committed) }),
        );
    }));

    drop(crawl_run.take());
    if let Some(foxhound) = foxhound_handle.take() {
        let _ = runtime.block_on(foxhound.close());
    }
    if let Some(daemon) = daemon_handle.take() {
        let _ = daemon.stop(run.env());
    }

    if let Err(payload) = body {
        resume_unwind(payload);
    }

    run.finish()
        .expect("J-021's sdk-rust document is written")
        .assert_proved();
}
