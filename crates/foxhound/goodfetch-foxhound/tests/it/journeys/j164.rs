//! J-164, "Crawl static, script-rendered and scrolling pages with one handler",
//! on the `sdk-rust` surface (golden scenario 06; ADRs 0020, 0063, 0069, 0086,
//! 0093, 0110 and 0117; spec #582, ticket #1052).

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use futures_util::TryStreamExt as _;
use goodfetch_foxhound::settings::{
    Settings, browser, consent, crawl as crawl_settings, egress, fetch, network, politeness,
};
use goodfetch_foxhound::{
    ConnectOptions, Crawl, CrawlContext, CrawlRequestOutcome, Dataset, DatasetRecord, EngineChoice,
    FieldLocator, FieldTransform, Foxhound, LabelDeclaration, ListField, OutcomeKind, PageField,
    RunId, Seed, SkipReason, ValueField,
};
use goodfetch_protocol::foxhound::fetch::{FetchTier, KeptResponseUrl};
use goodfetch_protocol::foxhound::outcomes::Ending;
use goodfetch_protocol::foxhound::provenance::TierChosen;
use goodfetch_protocol::page::route::UrlMatcher;
use goodfetch_protocol::page::waits::Count;
use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_protocol::run::Lifecycle;
use goodfetch_test_support::{
    DAEMON_DEADLINE, Daemon, JourneyRun, ObservedRequest, ProvingGround, browser_cache_in_home,
    real_time_runtime,
};
use serde::{Deserialize, Serialize};

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");
const RUN: &str = "mixed-tier-scenario-06";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct QuoteRecord {
    source: String,
    id: String,
    text: String,
}

#[derive(Debug, Deserialize)]
struct QuoteListPage {
    items: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct HeadingPage {
    heading: String,
}

#[derive(Debug, Deserialize)]
struct FeedApiPage {
    items: Vec<FeedApiItem>,
}

#[derive(Debug, Deserialize)]
struct FeedApiItem {
    id: String,
    name: String,
}

fn quote_list_fields() -> BTreeMap<String, PageField> {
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

fn settings_for(proving_ground: &ProvingGround) -> Settings {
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
        .set(fetch::TIER, fetch::Tier::Auto)
        .set(fetch::HTTP_FROM, fetch::HttpFrom::Learned)
        .set(
            browser::BLOCK_RESOURCES,
            vec![
                browser::BlockResourcesItem::Image,
                browser::BlockResourcesItem::Font,
            ],
        )
        .set(consent::HANDLING, consent::Handling::Off)
        .set(politeness::domain::CONCURRENCY, 1)
        .set(politeness::domain::DELAY, Some(Duration::ZERO))
        .set(politeness::backoff::ENABLED, false)
        .set(crawl_settings::handler::CONCURRENCY, 1)
        .set(crawl_settings::retry::MAX, 0)
}

/// The single handler registered on every Label of the mixed crawl (ADR 0093):
/// reads kept JSON on scrolling pages, reads headings on pictured browser
/// pages, and waits for quotes/items on static, script-rendered and empty pages
/// so script-rendered pages escalate and empty pages never succeed.
async fn handle_page(
    ctx: CrawlContext<()>,
    quotes: Dataset<QuoteRecord>,
) -> Result<(), goodfetch_foxhound::BoxError> {
    let url = ctx.url().to_owned();
    match ctx.label() {
        "scroll" | "scroll_api" => {
            let response = ctx
                .kept_response(UrlMatcher::Glob {
                    pattern: "**/api/feed/1".to_owned(),
                })
                .timeout(Duration::from_secs(15))
                .await?;
            let page: FeedApiPage = response.json().await?;
            if page.items.is_empty() {
                return Err("scrolling feed returned no items".into());
            }
            for item in page.items {
                ctx.push(
                    &quotes,
                    &QuoteRecord {
                        source: url.clone(),
                        id: item.id,
                        text: item.name,
                    },
                )
                .await?;
            }
            Ok(())
        }
        "pictured" => {
            let read = ctx
                .page()?
                .read(heading_fields())
                .typed::<HeadingPage>()
                .await?;
            ctx.push(
                &quotes,
                &QuoteRecord {
                    source: url.clone(),
                    id: url,
                    text: read.values.heading,
                },
            )
            .await?;
            Ok(())
        }
        _ => {
            let page = ctx.page()?;
            page.locator("li.product, li.item")
                .wait_for_count(Count {
                    min: Some(1),
                    max: None,
                })
                .timeout(Duration::from_secs(3))
                .await?;
            let read = page
                .read(quote_list_fields())
                .typed::<QuoteListPage>()
                .await?;
            if read.values.items.is_empty() {
                return Err("page has no quotes".into());
            }
            for (index, text) in read.values.items.into_iter().enumerate() {
                ctx.push(
                    &quotes,
                    &QuoteRecord {
                        source: url.clone(),
                        id: format!("{url}#{index}"),
                        text,
                    },
                )
                .await?;
            }
            Ok(())
        }
    }
}

fn host_of(request: &ObservedRequest) -> &str {
    request.host.split(':').next().unwrap_or(&request.host)
}

#[test]
fn sdk_rust() {
    let mut run = JourneyRun::start(
        "J-164",
        "sdk-rust",
        Path::new(FOXHOUND),
        ResultDocument::journey,
    )
    .expect("J-164's sdk-rust variant starts");
    run.surface_package("goodfetch-foxhound", env!("CARGO_PKG_VERSION"));
    browser_cache_in_home(run.env()).expect("Playwright's Chrome for Testing is installed");
    let runtime = real_time_runtime();

    let mut daemon_handle: Option<Daemon> = None;
    let mut foxhound_handle: Option<Foxhound> = None;
    let mut crawl_run: Option<goodfetch_foxhound::CrawlRun> = None;
    let mut lifecycle = Lifecycle::Running;
    let mut records: Vec<DatasetRecord<QuoteRecord>> = Vec::new();
    let mut outcomes: Vec<CrawlRequestOutcome> = Vec::new();
    let mut observed: Vec<ObservedRequest> = Vec::new();

    let mut static_urls: Vec<String> = Vec::new();
    let mut mixed_learned_static_url = String::new();
    let mut script_rendered_urls: Vec<String> = Vec::new();
    let mut pictured_url = String::new();
    let mut scroll_browser_url = String::new();
    let mut scroll_api_learned_url = String::new();
    let mut empty_url = String::new();
    let mut robots_disallowed_url = String::new();

    let mut crawl = Crawl::new();
    let static_label = crawl
        .label(
            LabelDeclaration::<()>::new("static")
                .settings(Settings::new().set(fetch::TIER, fetch::Tier::Http)),
        )
        .unwrap();
    let mixed_label = crawl.label::<()>("mixed").unwrap();
    let pictured_label = crawl
        .label(
            LabelDeclaration::<()>::new("pictured")
                .settings(Settings::new().set(fetch::TIER, fetch::Tier::Browser)),
        )
        .unwrap();
    let scroll_label = crawl
        .label(LabelDeclaration::<()>::new("scroll").settings(
            Settings::new().set(fetch::TIER, fetch::Tier::Browser).set(
                fetch::kept_responses::URLS,
                vec![KeptResponseUrl::Glob("**/api/feed/*".to_owned())],
            ),
        ))
        .unwrap();
    let scroll_api_label = crawl
        .label(
            LabelDeclaration::<()>::new("scroll_api").settings(Settings::new().set(
                fetch::kept_responses::URLS,
                vec![KeptResponseUrl::Glob("**/api/feed/*".to_owned())],
            )),
        )
        .unwrap();
    let quotes = crawl.dataset::<QuoteRecord>("quotes").unwrap();

    for label in [
        &static_label,
        &mixed_label,
        &pictured_label,
        &scroll_label,
        &scroll_api_label,
    ] {
        let quotes_handle = quotes.clone();
        crawl
            .handle(label, move |ctx: CrawlContext<()>| {
                handle_page(ctx, quotes_handle.clone())
            })
            .unwrap();
    }

    run.step(
        "Run one mixed-tier crawl with a single handler over static, script-rendered, pictured, scrolling, empty and robots-disallowed Proving ground pages with `browser.block_resources` blocking images and fonts",
        |run| {
            let proving_ground = run.proving_ground().expect("J-164 has a Proving ground");
            static_urls = vec![
                proving_ground.url("catalog.test", "/catalog/1"),
                proving_ground.url("catalog.test", "/catalog/2"),
            ];
            let mixed_samples = [
                proving_ground.url("tiers.test", "/mixed/1"),
                proving_ground.url("tiers.test", "/mixed/3"),
                proving_ground.url("tiers.test", "/mixed/5"),
            ];
            mixed_learned_static_url = proving_ground.url("tiers.test", "/mixed/7");
            script_rendered_urls = vec![
                proving_ground.url("tiers.test", "/mixed/2"),
                proving_ground.url("tiers.test", "/mixed/4"),
            ];
            pictured_url = proving_ground.url("tiers.test", "/pictured/1");
            scroll_browser_url = proving_ground.url("1.rendered.test", "/feed");
            let scroll_api_samples = [
                proving_ground.url("rendered.test", "/feed?n=1"),
                proving_ground.url("rendered.test", "/feed?n=2"),
                proving_ground.url("rendered.test", "/feed?n=3"),
            ];
            scroll_api_learned_url = proving_ground.url("rendered.test", "/feed?n=4");
            empty_url = proving_ground.url("tiers.test", "/states");
            robots_disallowed_url = proving_ground.url("tokens.access-policy.test", "/foxhound/1");

            let mut seeds = Vec::new();
            for url in &static_urls {
                seeds.push(Seed::new(url, &static_label, ()));
            }
            for url in &mixed_samples {
                seeds.push(Seed::new(url, &mixed_label, ()));
            }
            seeds.push(Seed::new(&mixed_learned_static_url, &mixed_label, ()));
            for url in &script_rendered_urls {
                seeds.push(Seed::new(url, &mixed_label, ()));
            }
            seeds.push(Seed::new(&empty_url, &mixed_label, ()));
            seeds.push(Seed::new(&robots_disallowed_url, &mixed_label, ()));
            seeds.push(Seed::new(&pictured_url, &pictured_label, ()));
            seeds.push(Seed::new(&scroll_browser_url, &scroll_label, ()));
            for url in &scroll_api_samples {
                seeds.push(Seed::new(url, &scroll_api_label, ()));
            }
            seeds.push(Seed::new(&scroll_api_learned_url, &scroll_api_label, ()));

            let settings = settings_for(proving_ground);
            let started_daemon = Daemon::start_program(run.env(), run.engine(), DAEMON_DEADLINE)
                .expect("J-164's Foxhound Daemon starts");
            daemon_handle = Some(started_daemon);
            let options = ConnectOptions::default()
                .engine(EngineChoice::Daemon)
                .environment(run.env().env_os());
            let (foxhound, started, report) = runtime.block_on(async {
                let foxhound = Foxhound::connect(options).await.unwrap();
                let started = foxhound
                    .start_crawl(&crawl, seeds)
                    .run_id(&RunId::parse(RUN).unwrap())
                    .settings(settings)
                    .await
                    .unwrap();
                let report = crawl.serve(&started).await.unwrap();
                (foxhound, started, report)
            });
            lifecycle = report.report.lifecycle;
            foxhound_handle = Some(foxhound);
            crawl_run = Some(started);
        },
    );

    run.step(
        "Read the Run's committed Records with Provenance, request outcomes and the Proving ground's observed requests",
        |run| {
            let started = crawl_run.as_ref().expect("crawl started");
            let proving_ground = run.proving_ground().expect("J-164 has a Proving ground");
            let (committed, ended) = runtime.block_on(async {
                let mut record_stream = started.records(&quotes);
                let mut committed = Vec::new();
                while let Some(record) = record_stream.try_next().await.unwrap() {
                    committed.push(record);
                }
                let mut outcome_stream = started.outcomes();
                let mut ended = Vec::new();
                while let Some(outcome) = outcome_stream.try_next().await.unwrap() {
                    ended.push(outcome);
                }
                (committed, ended)
            });
            records = committed;
            outcomes = ended;
            observed = proving_ground
                .received_requests()
                .unwrap()
                .of_the_case()
                .cloned()
                .collect();
        },
    );

    run.check(
        "Each static page's Provenance says `http` (forced on the static Label and compared after sampling on the mixed Label)",
        |_| {
            assert_eq!(lifecycle, Lifecycle::Finished);
            for url in &static_urls {
                let page_records: Vec<_> =
                    records.iter().filter(|r| r.value.source == *url).collect();
                assert!(
                    !page_records.is_empty(),
                    "static page {url} must commit Records"
                );
                for record in page_records {
                    let tier = record
                        .provenance
                        .tier
                        .as_ref()
                        .expect("static record carries tier provenance");
                    assert_eq!(tier.tier, FetchTier::Http, "static page {url}");
                    assert_eq!(tier.chosen, TierChosen::Forced, "static page {url}");
                }
            }
            let learned_records: Vec<_> = records
                .iter()
                .filter(|r| r.value.source == mixed_learned_static_url)
                .collect();
            assert!(
                !learned_records.is_empty(),
                "learned static page {mixed_learned_static_url} must commit Records"
            );
            for record in learned_records {
                let tier = record
                    .provenance
                    .tier
                    .as_ref()
                    .expect("learned static record carries tier provenance");
                assert_eq!(tier.tier, FetchTier::Http);
                assert_eq!(tier.chosen, TierChosen::Compared);
            }
        },
    );

    run.check(
        "Each script-rendered page escalated to `browser` without counting a retry",
        |_| {
            for url in &script_rendered_urls {
                let page_records: Vec<_> =
                    records.iter().filter(|r| r.value.source == *url).collect();
                assert!(
                    !page_records.is_empty(),
                    "script-rendered page {url} must commit Records"
                );
                for record in page_records {
                    let tier = record
                        .provenance
                        .tier
                        .as_ref()
                        .expect("script-rendered record carries tier provenance");
                    assert_eq!(tier.tier, FetchTier::Browser, "script-rendered {url}");
                    assert_eq!(tier.chosen, TierChosen::Escalation, "script-rendered {url}");
                }
                let outcome = outcomes
                    .iter()
                    .find(|o| o.request.url == *url)
                    .unwrap_or_else(|| panic!("outcome for {url}"));
                assert_eq!(outcome.ending.kind(), OutcomeKind::Succeeded);
                assert_eq!(
                    outcome.attempts, 1,
                    "escalation on {url} must not count a retry"
                );
                assert!(
                    outcome.errors.is_empty(),
                    "escalation on {url} must record no failed attempts: {:?}",
                    outcome.errors
                );
            }
        },
    );

    run.check(
        "The scrolling page's first JSON call is read from a kept response with the Proving ground receiving the page and the call once each, on `browser` and once learned onto `discovered_api`",
        |_| {
            let scroll_browser_records: Vec<_> = records
                .iter()
                .filter(|r| r.value.source == scroll_browser_url)
                .collect();
            assert_eq!(scroll_browser_records.len(), 6);
            for record in &scroll_browser_records {
                let tier = record
                    .provenance
                    .tier
                    .as_ref()
                    .expect("scroll browser record carries tier provenance");
                assert_eq!(tier.tier, FetchTier::Browser);
            }
            let rendered_one: Vec<&str> = observed
                .iter()
                .filter(|req| host_of(req) == "1.rendered.test")
                .map(|req| req.target.as_str())
                .collect();
            assert_eq!(
                rendered_one,
                vec!["/feed", "/api/feed/1"],
                "browser scrolling page must receive the page and its first JSON call once each"
            );

            let scroll_api_records: Vec<_> = records
                .iter()
                .filter(|r| r.value.source == scroll_api_learned_url)
                .collect();
            assert_eq!(scroll_api_records.len(), 6);
            for record in &scroll_api_records {
                let tier = record
                    .provenance
                    .tier
                    .as_ref()
                    .expect("scroll_api record carries tier provenance");
                assert_eq!(tier.tier, FetchTier::DiscoveredApi);
                assert_eq!(tier.chosen, TierChosen::Compared);
            }
            let rendered_all: Vec<&str> = observed
                .iter()
                .filter(|req| host_of(req) == "rendered.test")
                .map(|req| req.target.as_str())
                .collect();
            let fourth_pos = rendered_all
                .iter()
                .rposition(|target| *target == "/feed?n=4")
                .expect("rendered.test received /feed?n=4");
            assert_eq!(
                &rendered_all[fourth_pos..],
                &["/feed?n=4", "/api/feed/1"],
                "discovered_api scrolling page must receive the page and its first JSON call once each"
            );
        },
    );

    run.check("No image or font is requested by a browser page", |_| {
        let pictured_records: Vec<_> = records
            .iter()
            .filter(|r| r.value.source == pictured_url)
            .collect();
        assert_eq!(pictured_records.len(), 1);
        assert_eq!(
            pictured_records[0]
                .provenance
                .tier
                .as_ref()
                .map(|t| t.tier.clone()),
            Some(FetchTier::Browser)
        );
        let leaked_assets: Vec<String> = observed
            .iter()
            .filter(|req| {
                let ext = Path::new(&req.target).extension();
                req.target.starts_with("/images/")
                    || req.target.starts_with("/fonts/")
                    || ext.is_some_and(|e| e.eq_ignore_ascii_case("gif"))
                    || ext.is_some_and(|e| e.eq_ignore_ascii_case("woff2"))
            })
            .map(|req| format!("{}{}", host_of(req), req.target))
            .collect();
        assert!(
            leaked_assets.is_empty(),
            "browser.block_resources must block images and fonts: {leaked_assets:?}"
        );
    });

    run.check(
        "A page with no quote never ends `succeeded`, and a robots-disallowed path for `goodfetch-foxhound` is skipped without reaching the site",
        |_| {
            let empty_outcome = outcomes
                .iter()
                .find(|o| o.request.url == empty_url)
                .expect("outcome for empty page");
            assert_ne!(
                empty_outcome.ending.kind(),
                OutcomeKind::Succeeded,
                "a page with no quote must never end succeeded"
            );
            assert_eq!(empty_outcome.ending.kind(), OutcomeKind::Failed);
            assert!(
                records.iter().all(|r| r.value.source != empty_url),
                "empty page must commit no Records"
            );

            let robots_outcome = outcomes
                .iter()
                .find(|o| o.request.url == robots_disallowed_url)
                .expect("outcome for robots-disallowed page");
            assert!(
                matches!(
                    robots_outcome.ending,
                    Ending::Skipped {
                        reason: SkipReason::RobotsTxt,
                        ..
                    }
                ),
                "robots-disallowed page must be skipped with robots_txt: {:?}",
                robots_outcome.ending
            );
            let disallowed_hits: Vec<_> = observed
                .iter()
                .filter(|req| {
                    host_of(req) == "tokens.access-policy.test" && req.target == "/foxhound/1"
                })
                .collect();
            assert!(
                disallowed_hits.is_empty(),
                "robots-disallowed path must never reach the Proving ground: {disallowed_hits:?}"
            );
        },
    );

    drop(crawl_run.take());
    if let Some(foxhound) = foxhound_handle.take() {
        let _ = runtime.block_on(foxhound.close());
    }
    drop(daemon_handle);
    run.finish()
        .expect("J-164's document is written")
        .assert_proved();
}
