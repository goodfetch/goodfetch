//! J-163, "Re-run only a crawl's failed requests", on the `sdk-rust` surface
//! (ADRs 0063, 0069, 0102 and 0117; spec #610, ticket #1510): runs a crawl
//! over the Proving ground's `incidents/2` shelf with `crawl.retry.max = 0` so
//! page 2 fails on its initial 503, lists failed requests with
//! `failed_requests()`, re-admits them with `retry_failed()` once the incident
//! clears, verifies the ended Run returns to `running` and finishes with every
//! Record once, and confirms a second `retry_failed()` returns 0.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use futures_util::TryStreamExt as _;
use goodfetch_foxhound::settings::{
    Settings, crawl as crawl_settings, egress, fetch, network, politeness,
};
use goodfetch_foxhound::{
    ConnectOptions, Crawl, CrawlContext, CrawlRequestOutcome, EngineChoice, FieldLocator,
    FieldTransform, Foxhound, ListField, OutcomeKind, PageField, RunId, Seed, ValueField,
};
use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_protocol::run::Lifecycle;
use goodfetch_test_support::{
    DAEMON_DEADLINE, Daemon, JourneyRun, ProvingGround, real_time_runtime,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");
const RUN: &str = "retry-failed-shelf";
const TASK: &str = "incidents/2";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ShelfItem {
    id: String,
    price: String,
}

#[derive(Debug, Deserialize)]
struct ShelfPage {
    ids: Vec<String>,
    prices: Vec<String>,
}

fn shelf_fields() -> BTreeMap<String, PageField> {
    let list_text = |selector: &str| {
        PageField::List(ListField {
            list: ValueField {
                locator: FieldLocator::Css {
                    selector: selector.to_owned(),
                },
                fallbacks: Vec::new(),
                attribute: None,
                matched: None,
                transform: FieldTransform::Text,
            },
        })
    };
    BTreeMap::from([
        ("ids".to_owned(), list_text("article .id")),
        ("prices".to_owned(), list_text("article .price")),
    ])
}

fn settings_for(proving_ground: &ProvingGround, retry_max: u64) -> Settings {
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
        .set(politeness::backoff::ENABLED, false)
        .set(crawl_settings::handler::CONCURRENCY, 1)
        .set(crawl_settings::retry::MAX, retry_max)
}

/// Covers: story:11-1079, operation:run.failed_requests, operation:run.retry_failed, operation:run.outcomes
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "a Journey variant reads as its file: each step, then each check, in order"
)]
fn sdk_rust() {
    let mut run = JourneyRun::start(
        "J-163",
        "sdk-rust",
        Path::new(FOXHOUND),
        ResultDocument::journey,
    )
    .expect("J-163's sdk-rust variant starts");
    run.surface_package("goodfetch-foxhound", env!("CARGO_PKG_VERSION"));
    let runtime = real_time_runtime();

    let mut daemon_handle: Option<Daemon> = None;
    let mut foxhound_handle: Option<Foxhound> = None;
    let mut crawl_run: Option<goodfetch_foxhound::CrawlRun> = None;
    let mut initial_lifecycle = Lifecycle::Running;
    let mut initial_succeeded_ids: BTreeSet<String> = BTreeSet::new();
    let mut last_before_position: u64 = 0;
    let mut failed_before: Vec<CrawlRequestOutcome> = Vec::new();
    let mut first_readmitted: u64 = 0;
    let mut running_lifecycle = Lifecycle::Finished;
    let mut second_readmitted: u64 = 0;
    let mut after_retry_outcomes: Vec<CrawlRequestOutcome> = Vec::new();
    let mut after_retry_lifecycle = Lifecycle::Running;
    let mut failed_after: Vec<CrawlRequestOutcome> = Vec::new();
    let mut records: Vec<ShelfItem> = Vec::new();

    let mut crawl = Crawl::new();
    let shelf = crawl.label::<()>("shelf").unwrap();
    let items = crawl.dataset::<ShelfItem>("items").unwrap();
    let next_label = shelf.clone();
    let items_handle = items.clone();
    crawl
        .handle(&shelf, move |ctx: CrawlContext<()>| {
            let next_label = next_label.clone();
            let items_handle = items_handle.clone();
            async move {
                let read = ctx
                    .page()?
                    .read(shelf_fields())
                    .typed::<ShelfPage>()
                    .await?;
                if read.values.ids.is_empty() {
                    return Err("shelf page returned no items (HTTP incident)".into());
                }
                assert_eq!(read.values.ids.len(), read.values.prices.len());
                for (id, price) in read.values.ids.into_iter().zip(read.values.prices) {
                    ctx.push(&items_handle, &ShelfItem { id, price }).await?;
                }
                let next_links = ctx.page()?.locator("a[rel='next']");
                let _ = ctx.enqueue_links(&next_links, &next_label, ()).await?;
                Ok(())
            }
        })
        .unwrap();

    run.step(
        "Run a crawl over the HTTP-incident shelf with retries disabled so the incident page fails and the Run ends with failed requests",
        |run| {
            let proving_ground = run.proving_ground().expect("J-163 has a Proving ground");
            run.env().user_configuration(&format!(
                "tls.trusted_cas.\"2.incidents.test\" = ['{}']\n",
                proving_ground.description().ca.display()
            ));
            let start = proving_ground.start_url(TASK).unwrap();
            let settings = settings_for(proving_ground, 0);
            let started_daemon =
                Daemon::start_program(run.env(), run.engine(), DAEMON_DEADLINE)
                    .expect("J-163's Foxhound Daemon starts");
            daemon_handle = Some(started_daemon);
            let options = ConnectOptions::default()
                .engine(EngineChoice::Daemon)
                .environment(run.env().env_os());
            let (foxhound, started, report, outcomes) = runtime.block_on(async {
                let foxhound = Foxhound::connect(options).await.unwrap();
                let started = foxhound
                    .start_crawl(&crawl, [Seed::new(&start, &shelf, ())])
                    .run_id(&RunId::parse(RUN).unwrap())
                    .settings(settings)
                    .await
                    .unwrap();
                let report = crawl.serve(&started).await.unwrap();
                let mut stream = started.outcomes();
                let mut outcomes = Vec::new();
                while let Some(outcome) = stream.try_next().await.unwrap() {
                    outcomes.push(outcome);
                }
                (foxhound, started, report, outcomes)
            });
            initial_lifecycle = report.report.lifecycle;
            initial_succeeded_ids = outcomes
                .iter()
                .filter(|o| o.ending.kind() == OutcomeKind::Succeeded)
                .map(|o| o.request.id.clone())
                .collect();
            last_before_position = outcomes.last().map_or(0, |outcome| outcome.position);
            foxhound_handle = Some(foxhound);
            crawl_run = Some(started);
        },
    );

    run.step(
        "List the Run's failed requests with `failedRequests()`",
        |_| {
            let started = crawl_run.as_ref().expect("crawl started");
            failed_before = runtime.block_on(async { started.failed_requests().await.unwrap() });
        },
    );

    run.step(
        "Call `retryFailed()` once the incident has cleared and read the re-admitted count, the new outcomes and the Dataset's Records as the Run returns to `running` and finishes",
        |run| {
            let proving_ground = run.proving_ground().expect("J-163 has a Proving ground");
            let retry_settings = settings_for(proving_ground, 1);
            let started = crawl_run.as_ref().expect("crawl started");
            let (readmitted, running, report, new_outcomes, committed) = runtime.block_on(async {
                let readmitted = started
                    .retry_failed()
                    .settings(retry_settings)
                    .await
                    .unwrap();
                let first_progress = started
                    .progress()
                    .try_next()
                    .await
                    .unwrap()
                    .expect("progress");
                let running = first_progress.progress.lifecycle;
                let report = crawl.serve(started).await.unwrap();
                let mut outcome_stream = started.outcomes().after(last_before_position);
                let mut new_outcomes = Vec::new();
                while let Some(outcome) = outcome_stream.try_next().await.unwrap() {
                    new_outcomes.push(outcome);
                }
                let mut record_stream = started.records(&items);
                let mut committed = Vec::new();
                while let Some(record) = record_stream.try_next().await.unwrap() {
                    committed.push(record.value);
                }
                (readmitted, running, report, new_outcomes, committed)
            });
            first_readmitted = readmitted;
            running_lifecycle = running;
            after_retry_lifecycle = report.report.lifecycle;
            after_retry_outcomes = new_outcomes;
            records = committed;
        },
    );

    run.step(
        "Call `retryFailed()` a second time once no failed requests remain",
        |run| {
            let proving_ground = run.proving_ground().expect("J-163 has a Proving ground");
            let retry_settings = settings_for(proving_ground, 1);
            let started = crawl_run.as_ref().expect("crawl started");
            let (readmitted, remaining) = runtime.block_on(async {
                let readmitted = started
                    .retry_failed()
                    .settings(retry_settings)
                    .await
                    .unwrap();
                let remaining = started.failed_requests().await.unwrap();
                (readmitted, remaining)
            });
            second_readmitted = readmitted;
            failed_after = remaining;
        },
    );

    run.check(
        "The first `retryFailed()` returns the exact count `failedRequests()` listed, returns the ended Run to `running`, and finishes the same Run and Dataset with no Record twice",
        |_| {
            let failed_ids: BTreeSet<&str> = failed_before
                .iter()
                .map(|o| o.request.id.as_str())
                .collect();
            let retried_succeeded: BTreeSet<&str> = after_retry_outcomes
                .iter()
                .filter(|o| {
                    o.position > last_before_position
                        && o.ending.kind() == OutcomeKind::Succeeded
                })
                .map(|o| o.request.id.as_str())
                .collect();
            let after_retry_ids: BTreeSet<&str> = after_retry_outcomes
                .iter()
                .map(|o| o.request.id.as_str())
                .collect();
            let re_run_succeeded: Vec<&str> = initial_succeeded_ids
                .iter()
                .map(String::as_str)
                .filter(|id| after_retry_ids.contains(id))
                .collect();
            let record_ids: BTreeSet<&str> =
                records.iter().map(|item| item.id.as_str()).collect();
            assert_eq!(initial_lifecycle, Lifecycle::Finished);
            assert!(
                !initial_succeeded_ids.is_empty(),
                "expected previously-succeeded requests before retry"
            );
            assert!(!failed_before.is_empty(), "expected failed requests before retry");
            assert_eq!(first_readmitted, failed_before.len() as u64);
            assert_eq!(running_lifecycle, Lifecycle::Running);
            assert!(
                re_run_succeeded.is_empty(),
                "previously-succeeded requests must not be re-run: {re_run_succeeded:?}"
            );
            assert!(
                failed_ids.is_subset(&retried_succeeded),
                "every failed request id {failed_ids:?} should succeed after retry: {retried_succeeded:?}"
            );
            assert_eq!(after_retry_lifecycle, Lifecycle::Finished);
            assert_ne!(records.len(), 0);
            assert_eq!(record_ids.len(), records.len(), "no Record twice");
        },
    );

    run.check(
        "The second `retryFailed()` returns 0, making the no-op visible",
        |_| {
            assert_eq!(second_readmitted, 0);
            assert!(failed_after.is_empty(), "{failed_after:?}");
        },
    );

    let oracle_records: Vec<Value> = records
        .iter()
        .map(|item| json!({ "id": item.id, "price": item.price }))
        .collect();
    run.expect_task(
        "The oracle verifies the shelf's Records",
        &json!({ "status": "success", "records": oracle_records }),
    );

    drop(crawl_run.take());
    if let Some(foxhound) = foxhound_handle.take() {
        let _ = runtime.block_on(foxhound.close());
    }
    drop(daemon_handle);
    run.finish()
        .expect("J-163's document is written")
        .assert_proved();
}
