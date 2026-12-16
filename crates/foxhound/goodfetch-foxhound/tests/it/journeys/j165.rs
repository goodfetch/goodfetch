//! J-165, "Archive a crawl as WARC and replay it as a recording",
//! on the `sdk-rust` surface (ADRs 0063, 0069, 0105 and 0122;
//! spec #582, ticket #1072).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::TryStreamExt as _;
use goodfetch_foxhound::settings::{
    Settings, consent, crawl as crawl_settings, egress, fetch, network, politeness, warc,
};
use goodfetch_foxhound::{
    ConnectOptions, Crawl, CrawlContext, Dataset, EngineChoice, FieldLocator, FieldTransform,
    Foxhound, LabelDeclaration, ListField, PageField, Recording, RecordingMode, RunId, Seed,
    ValueField,
};
use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_protocol::run::Lifecycle;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{
    DAEMON_DEADLINE, Daemon, JourneyRun, ProvingGround, browser_cache_in_home, real_time_runtime,
};
use serde::{Deserialize, Serialize};

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");
const LIVE_RUN_ID: &str = "warc-archive-live";
const REPLAY_RUN_ID: &str = "warc-archive-replay";

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct ArchivedRecord {
    source: String,
    id: String,
    text: String,
}

#[derive(Debug, Deserialize)]
struct ItemListPage {
    items: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct HeadingPage {
    heading: String,
}

fn item_list_fields() -> BTreeMap<String, PageField> {
    BTreeMap::from([(
        "items".to_owned(),
        PageField::List(ListField {
            list: ValueField {
                locator: FieldLocator::Css {
                    selector: "li.product, li.item".to_owned(),
                },
                fallbacks: Vec::new(),
                attribute: None,
                matched: None,
                transform: FieldTransform::Text,
            },
        }),
    )])
}

fn heading_fields() -> BTreeMap<String, PageField> {
    BTreeMap::from([(
        "heading".to_owned(),
        PageField::Value(ValueField {
            locator: FieldLocator::Css {
                selector: "h1".to_owned(),
            },
            fallbacks: Vec::new(),
            attribute: None,
            matched: None,
            transform: FieldTransform::Text,
        }),
    )])
}

fn live_settings_for(proving_ground: &ProvingGround) -> Settings {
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
        .set(consent::HANDLING, consent::Handling::Off)
        .set(politeness::domain::CONCURRENCY, 1)
        .set(politeness::domain::DELAY, Some(Duration::ZERO))
        .set(politeness::backoff::ENABLED, false)
        .set(crawl_settings::handler::CONCURRENCY, 1)
        .set(crawl_settings::retry::MAX, 0)
        .set(warc::ENABLED, true)
        .set(warc::CONTENT, warc::Content::All)
        .set(warc::COMPRESSION, warc::Compression::Gzip)
}

fn replay_settings() -> Settings {
    // Omit `network.resolve` on replay per ADR 0105 (`replays_url`).
    Settings::new()
        .set(consent::HANDLING, consent::Handling::Off)
        .set(politeness::domain::CONCURRENCY, 1)
        .set(politeness::domain::DELAY, Some(Duration::ZERO))
        .set(politeness::backoff::ENABLED, false)
        .set(crawl_settings::handler::CONCURRENCY, 1)
        .set(crawl_settings::retry::MAX, 0)
        .set(warc::ENABLED, false)
}

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous Journey test locating the live Run's written WARC file"
)]
fn find_single_warc(home: &Path, run_id: &str) -> PathBuf {
    let warc_dir = HomeLayout::of(home).run_folder(run_id).join("warc");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&warc_dir)
        .unwrap_or_else(|error| panic!("reading WARC dir {}: {error}", warc_dir.display()))
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    Path::new(name)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("warc"))
                        || name.to_ascii_lowercase().ends_with(".warc.gz")
                })
        })
        .collect();
    files.sort();
    assert_eq!(
        files.len(),
        1,
        "expected 1 WARC file in {}, found {files:?}",
        warc_dir.display()
    );
    files.remove(0)
}

fn canonical(records: &[ArchivedRecord]) -> Vec<ArchivedRecord> {
    let mut sorted = records.to_vec();
    sorted.sort();
    sorted
}

async fn handle_page(
    ctx: CrawlContext<()>,
    items: Dataset<ArchivedRecord>,
) -> Result<(), goodfetch_foxhound::BoxError> {
    let url = ctx.url().to_owned();
    let page = ctx.page()?;
    if ctx.label() == "browser" {
        let read = page.read(heading_fields()).typed::<HeadingPage>().await?;
        if read.values.heading.is_empty() {
            return Err("browser page has no heading".into());
        }
        ctx.push(
            &items,
            &ArchivedRecord {
                source: url.clone(),
                id: url,
                text: read.values.heading,
            },
        )
        .await?;
        return Ok(());
    }
    let read = page
        .read(item_list_fields())
        .typed::<ItemListPage>()
        .await?;
    if read.values.items.is_empty() {
        return Err("static page has no items".into());
    }
    for (index, text) in read.values.items.into_iter().enumerate() {
        ctx.push(
            &items,
            &ArchivedRecord {
                source: url.clone(),
                id: format!("{url}#{index}"),
                text,
            },
        )
        .await?;
    }
    Ok(())
}

struct BuiltCrawl {
    crawl: Crawl<'static>,
    static_label: goodfetch_foxhound::Label<()>,
    browser_label: goodfetch_foxhound::Label<()>,
    items: Dataset<ArchivedRecord>,
}

fn build_crawl() -> BuiltCrawl {
    let mut crawl = Crawl::new();
    let static_label = crawl
        .label(
            LabelDeclaration::<()>::new("static")
                .settings(Settings::new().set(fetch::TIER, fetch::Tier::Http)),
        )
        .unwrap();
    let browser_label = crawl
        .label(
            LabelDeclaration::<()>::new("browser")
                .settings(Settings::new().set(fetch::TIER, fetch::Tier::Browser)),
        )
        .unwrap();
    let items = crawl.dataset::<ArchivedRecord>("items").unwrap();

    for label in [&static_label, &browser_label] {
        let items_handle = items.clone();
        crawl
            .handle(label, move |ctx: CrawlContext<()>| {
                handle_page(ctx, items_handle.clone())
            })
            .unwrap();
    }
    BuiltCrawl {
        crawl,
        static_label,
        browser_label,
        items,
    }
}

async fn run_crawl(
    foxhound: &Foxhound,
    built: &BuiltCrawl,
    run_id: &str,
    seeds: Vec<Seed>,
    settings: Settings,
    recording: Option<Recording>,
) -> (goodfetch_foxhound::CrawlRun, Lifecycle, Vec<ArchivedRecord>) {
    let mut start = foxhound
        .start_crawl(&built.crawl, seeds)
        .run_id(&RunId::parse(run_id).unwrap())
        .settings(settings);
    if let Some(rec) = recording {
        start = start.recording(rec);
    }
    let started = start.await.unwrap();
    let report = built.crawl.serve(&started).await.unwrap();
    let mut stream = started.records(&built.items);
    let mut committed = Vec::new();
    while let Some(record) = stream.try_next().await.unwrap() {
        committed.push(record.value);
    }
    (started, report.report.lifecycle, committed)
}

struct JourneyState {
    daemon: Option<Daemon>,
    foxhound: Option<Foxhound>,
    live_run: Option<goodfetch_foxhound::CrawlRun>,
    replay_run: Option<goodfetch_foxhound::CrawlRun>,
    static_url: String,
    browser_url: String,
    live_lifecycle: Lifecycle,
    replay_lifecycle: Lifecycle,
    live_records: Vec<ArchivedRecord>,
    replay_records: Vec<ArchivedRecord>,
    warc_path: PathBuf,
    before_replay: usize,
    after_replay: usize,
}

impl Default for JourneyState {
    fn default() -> Self {
        Self {
            daemon: None,
            foxhound: None,
            live_run: None,
            replay_run: None,
            static_url: String::new(),
            browser_url: String::new(),
            live_lifecycle: Lifecycle::Running,
            replay_lifecycle: Lifecycle::Running,
            live_records: Vec::new(),
            replay_records: Vec::new(),
            warc_path: PathBuf::new(),
            before_replay: 0,
            after_replay: 0,
        }
    }
}

fn step_live_crawl<C>(
    run: &JourneyRun<C>,
    runtime: &tokio::runtime::Runtime,
    built: &BuiltCrawl,
    state: &mut JourneyState,
) {
    let proving_ground = run.proving_ground().expect("J-165 has a Proving ground");
    state.static_url = proving_ground.url("catalog.test", "/catalog/1");
    state.browser_url = proving_ground.url("tiers.test", "/pictured/1");
    let seeds = vec![
        Seed::new(&state.static_url, &built.static_label, ()),
        Seed::new(&state.browser_url, &built.browser_label, ()),
    ];
    state.daemon = Some(
        Daemon::start_program(run.env(), run.engine(), DAEMON_DEADLINE)
            .expect("J-165's Foxhound Daemon starts"),
    );
    let options = ConnectOptions::default()
        .engine(EngineChoice::Daemon)
        .environment(run.env().env_os());
    let settings = live_settings_for(proving_ground);
    let (foxhound, started, lifecycle, committed) = runtime.block_on(async {
        let foxhound = Foxhound::connect(options).await.unwrap();
        let (started, lifecycle, committed) =
            run_crawl(&foxhound, built, LIVE_RUN_ID, seeds, settings, None).await;
        (foxhound, started, lifecycle, committed)
    });
    state.live_lifecycle = lifecycle;
    state.live_records = committed;
    state.warc_path = find_single_warc(run.env().home(), LIVE_RUN_ID);
    state.before_replay = proving_ground.received_requests().unwrap().every().count();
    state.foxhound = Some(foxhound);
    state.live_run = Some(started);
}

fn step_replay_crawl<C>(
    run: &JourneyRun<C>,
    runtime: &tokio::runtime::Runtime,
    built: &BuiltCrawl,
    state: &mut JourneyState,
) {
    let proving_ground = run.proving_ground().expect("J-165 has a Proving ground");
    let foxhound = state.foxhound.as_ref().expect("foxhound connected");
    let seeds = vec![
        Seed::new(&state.static_url, &built.static_label, ()),
        Seed::new(&state.browser_url, &built.browser_label, ()),
    ];
    let recording = Recording {
        mode: RecordingMode::Replay,
        path: state.warc_path.display().to_string(),
    };
    let (started, lifecycle, committed) = runtime.block_on(run_crawl(
        foxhound,
        built,
        REPLAY_RUN_ID,
        seeds,
        replay_settings(),
        Some(recording),
    ));
    state.replay_lifecycle = lifecycle;
    state.replay_records = committed;
    state.after_replay = proving_ground.received_requests().unwrap().every().count();
    state.replay_run = Some(started);
}

#[test]
fn sdk_rust() {
    let mut run = JourneyRun::start(
        "J-165",
        "sdk-rust",
        Path::new(FOXHOUND),
        ResultDocument::journey,
    )
    .expect("J-165's sdk-rust variant starts");
    run.surface_package("goodfetch-foxhound", env!("CARGO_PKG_VERSION"));
    browser_cache_in_home(run.env()).expect("Playwright's Chrome for Testing is installed");
    let runtime = real_time_runtime();
    let built = build_crawl();
    let mut state = JourneyState::default();

    run.step(
        "Run a crawl against Proving ground pages with `warc.enabled` set to true and collect its committed Records and written WARC file",
        |run| step_live_crawl(run, &runtime, &built, &mut state),
    );

    run.step(
        "Run the same crawl again with that WARC file as its Response recording in `replay` mode and collect its committed Records and the Proving ground's observed requests",
        |run| step_replay_crawl(run, &runtime, &built, &mut state),
    );

    run.check(
        "Both the live crawl and the replayed crawl finish and commit the exact same Records",
        |_| {
            assert_eq!(state.live_lifecycle, Lifecycle::Finished);
            assert_eq!(state.replay_lifecycle, Lifecycle::Finished);
            assert!(
                state
                    .live_records
                    .iter()
                    .any(|r| r.source == state.static_url)
            );
            assert!(
                state
                    .live_records
                    .iter()
                    .any(|r| r.source == state.browser_url)
            );
            assert_eq!(
                canonical(&state.replay_records),
                canonical(&state.live_records)
            );
        },
    );

    run.check(
        "The Proving ground received requests during the live crawl and zero requests during replay",
        |_| {
            assert!(state.before_replay > 0);
            assert_eq!(state.after_replay, state.before_replay);
        },
    );

    drop(state.replay_run.take());
    drop(state.live_run.take());
    if let Some(foxhound) = state.foxhound.take() {
        let _ = runtime.block_on(foxhound.close());
    }
    drop(state.daemon);
    run.finish()
        .expect("J-165's document is written")
        .assert_proved();
}
