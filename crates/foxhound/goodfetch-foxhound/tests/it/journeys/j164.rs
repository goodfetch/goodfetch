//! J-164, "Archive a crawl as WARC and replay it as a recording", on the
//! `sdk-rust` surface (ADRs 0063, 0069, 0105 and 0122; spec #582,
//! ticket #1072): runs a catalog crawl with `warc.enabled` turned on so
//! Foxhound writes a WARC 1.1 archive, then runs the same crawl offline with
//! the written WARC file as its Response recording in `replay` mode, asserting
//! identical committed Records, oracle verification on both runs, zero requests
//! to the Proving ground during replay, and zero misses in the replay report.
#![expect(
    clippy::disallowed_methods,
    reason = "reads the WARC folder written by the engine outside any async worker"
)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::TryStreamExt as _;
use goodfetch_foxhound::settings::{
    Settings, crawl as crawl_settings, egress, fetch, network, politeness, warc,
};
use goodfetch_foxhound::{
    ConnectOptions, Crawl, CrawlExtraction, CrawlRunReport, EngineChoice, Foxhound, Recording,
    RecordingMode, RunId, Seed,
};
use goodfetch_protocol::foxhound::crawl::{CODE_FREE_DATASET, CODE_FREE_LABEL};
use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_test_support::{
    DAEMON_DEADLINE, Daemon, JourneyRun, ProvingGround, ReceivedRequests, real_time_runtime,
};
use serde_json::{Value, json};

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");
const TASK: &str = "catalog/1";

fn live_crawl_settings(proving_ground: &ProvingGround) -> Settings {
    let resolve: BTreeMap<String, Vec<String>> = proving_ground
        .description()
        .resolve
        .iter()
        .map(|(host, address)| (host.clone(), vec![address.clone()]))
        .collect();
    let hosts: Vec<String> = resolve.keys().cloned().collect();
    Settings::new()
        .set(fetch::TIER, fetch::Tier::Http)
        .set(politeness::domain::CONCURRENCY, 1)
        .set(politeness::domain::DELAY, Some(Duration::ZERO))
        .set(politeness::backoff::ENABLED, false)
        .set(crawl_settings::handler::CONCURRENCY, 1)
        .set(warc::ENABLED, true)
        .set(network::RESOLVE, resolve)
        .set(egress::PRIVATE_RANGES, hosts)
}

fn replay_crawl_settings() -> Settings {
    Settings::new()
        .set(fetch::TIER, fetch::Tier::Http)
        .set(politeness::domain::CONCURRENCY, 1)
        .set(politeness::domain::DELAY, Some(Duration::ZERO))
        .set(politeness::backoff::ENABLED, false)
        .set(crawl_settings::handler::CONCURRENCY, 1)
        .set(warc::ENABLED, false)
        .set(network::RESOLVE, BTreeMap::new())
}

fn catalog_extraction() -> CrawlExtraction {
    serde_json::from_value(json!({
        "formats": { "markdown": true },
        "follow": "scope",
        "fields": {
            "id": { "locator": { "kind": "css", "selector": "article.product .id" } },
            "name": { "locator": { "kind": "css", "selector": "article.product .name" } },
            "price": {
                "locator": { "kind": "css", "selector": "article.product .price" },
                "attribute": "data-price",
            },
        },
    }))
    .expect("catalog CrawlExtraction deserializes")
}

fn canonical_records(records: &[Value]) -> Vec<Value> {
    let mut normalized: Vec<Value> = records
        .iter()
        .map(|record| {
            let mut copy = record.clone();
            if let Some(map) = copy.as_object_mut() {
                map.remove("fetched_at");
            }
            copy
        })
        .collect();
    normalized.sort_by(|left, right| {
        let left_url = left.get("url").and_then(Value::as_str).unwrap_or("");
        let right_url = right.get("url").and_then(Value::as_str).unwrap_or("");
        left_url.cmp(right_url)
    });
    normalized
}

fn extract_products(records: &[Value]) -> Vec<Value> {
    records
        .iter()
        .filter_map(|record| {
            let id = record.get("id")?.as_str()?;
            let name = record.get("name")?.as_str()?;
            let price = record.get("price")?.as_str()?;
            Some(json!({ "id": id, "name": name, "price": price }))
        })
        .collect()
}

fn find_warc_file(warc_dir: &Path) -> PathBuf {
    let mut files: Vec<PathBuf> = std::fs::read_dir(warc_dir)
        .expect("WARC folder is readable")
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.to_ascii_lowercase().ends_with(".warc.gz")
                        || Path::new(name)
                            .extension()
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("warc"))
                })
        })
        .collect();
    files.sort();
    files
        .into_iter()
        .next()
        .unwrap_or_else(|| panic!("expected a WARC file in {}", warc_dir.display()))
}

fn total_requests<C>(run: &JourneyRun<C>) -> usize {
    let observations = run
        .proving_ground()
        .expect("J-164 has a Proving ground")
        .observations()
        .expect("Proving ground observations are readable");
    ReceivedRequests::of(&observations).every().count()
}

/// Covers: story:6-302
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "a Journey variant reads as its file: each step, then each check, in order"
)]
fn sdk_rust() {
    let mut run = JourneyRun::start(
        "J-164",
        "sdk-rust",
        Path::new(FOXHOUND),
        ResultDocument::journey,
    )
    .expect("J-164's sdk-rust variant starts");
    run.surface_package("goodfetch-foxhound", env!("CARGO_PKG_VERSION"));
    let runtime = real_time_runtime();

    let warc_dir = run.env().folder().join("warc-out");
    std::fs::create_dir_all(&warc_dir).expect("WARC output folder creates");
    run.env()
        .user_configuration(&format!("warc.folder = '{}'\n", warc_dir.display()));

    let started_daemon = Daemon::start_program(run.env(), run.engine(), DAEMON_DEADLINE)
        .expect("J-164's Foxhound Daemon starts");
    let options = ConnectOptions::default()
        .engine(EngineChoice::Daemon)
        .environment(run.env().env_os());
    let foxhound = runtime
        .block_on(Foxhound::connect(options))
        .expect("Rust SDK connects to Daemon");

    let pages = Crawl::new().dataset::<Value>(CODE_FREE_DATASET).unwrap();
    let extraction = catalog_extraction();
    let start_url = run
        .proving_ground()
        .expect("J-164 has a Proving ground")
        .start_url(TASK)
        .expect("catalog/1 start URL is served");

    let mut first_records: Vec<Value> = Vec::new();
    let mut replay_records: Vec<Value> = Vec::new();
    let mut replay_report: Option<CrawlRunReport> = None;
    let mut warc_file = PathBuf::new();
    let mut requests_after_first = 0usize;
    let mut requests_after_replay = 0usize;

    run.step(
        "Run a crawl of the catalog with `warc.enabled` turned on so Foxhound writes a WARC 1.1 file of its responses",
        |run| {
            let proving_ground = run.proving_ground().expect("J-164 has a Proving ground");
            let settings = live_crawl_settings(proving_ground);
            let committed = runtime.block_on(async {
                let started = foxhound
                    .start_crawl(
                        extraction.clone(),
                        [Seed::named(&start_url, CODE_FREE_LABEL)],
                    )
                    .run_id(&RunId::parse("warc-archive").unwrap())
                    .settings(settings)
                    .await
                    .expect("first crawl starts");
                let _ = started.finish().await.expect("first crawl finishes");
                let mut stream = started.records(&pages);
                let mut collected = Vec::new();
                while let Some(record) = stream.try_next().await.expect("record reads") {
                    collected.push(record.value);
                }
                collected
            });
            first_records = committed;
            warc_file = find_warc_file(&warc_dir);
            requests_after_first = total_requests(run);
        },
    );

    run.step(
        "Run the same crawl again offline with the written WARC file as its Response recording in replay mode",
        |run| {
            let recording = Recording {
                mode: RecordingMode::Replay,
                path: warc_file.to_string_lossy().into_owned(),
            };
            let (report, committed) = runtime.block_on(async {
                let started = foxhound
                    .start_crawl(
                        extraction.clone(),
                        [Seed::named(&start_url, CODE_FREE_LABEL)],
                    )
                    .run_id(&RunId::parse("warc-replay").unwrap())
                    .settings(replay_crawl_settings())
                    .recording(recording)
                    .await
                    .expect("replay crawl starts");
                let report = started.finish().await.expect("replay crawl finishes");
                let mut stream = started.records(&pages);
                let mut collected = Vec::new();
                while let Some(record) = stream.try_next().await.expect("record reads") {
                    collected.push(record.value);
                }
                (report, collected)
            });
            replay_report = Some((*report).clone());
            replay_records = committed;
            requests_after_replay = total_requests(run);
        },
    );

    run.expect_task(
        "The oracle verifies the catalog Records committed by the first crawl",
        &json!({ "status": "success", "records": extract_products(&first_records) }),
    );

    run.expect_task(
        "The oracle verifies the catalog Records committed by the replayed crawl",
        &json!({ "status": "success", "records": extract_products(&replay_records) }),
    );

    run.check(
        "The replayed crawl commits the exact same Records as the first crawl, sends the Proving ground no request, and lists no miss in its Run report",
        |_| {
            assert!(
                requests_after_first > 0,
                "first crawl must fetch from the Proving ground"
            );
            assert_eq!(
                requests_after_replay, requests_after_first,
                "replayed crawl sent requests to the Proving ground"
            );
            assert!(!first_records.is_empty(), "first crawl committed Records");
            assert_eq!(
                canonical_records(&replay_records),
                canonical_records(&first_records),
                "replayed crawl must commit the exact same Records"
            );
            let recording = replay_report
                .as_ref()
                .and_then(|report| report.report.recording.as_ref())
                .expect("replay Run report carries `recording`");
            assert_eq!(recording.mode, "replay");
            assert!(
                recording.responses_used > 0,
                "replay must answer at least one recorded response"
            );
            assert!(
                recording.misses.is_empty(),
                "replay listed misses: {:?}",
                recording.misses
            );
        },
    );

    let _ = runtime.block_on(foxhound.close());
    drop(started_daemon);
    run.finish()
        .expect("J-164's document is written")
        .assert_proved();
}
