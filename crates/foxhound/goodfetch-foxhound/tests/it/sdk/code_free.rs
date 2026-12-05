//! A code-free crawl from the Rust SDK (spec #611's #1514; ADR 0093), on
//! the linked engine: `start_crawl` takes a reviewed `CrawlDeclaration`,
//! whose seeds name their Labels by name, the engine handles every request
//! itself, and the program reads the declared Dataset by its name with the
//! raw call `dataset.page`, as the TypeScript and Python SDKs do.

use std::collections::BTreeMap;
use std::time::Duration;

use goodfetch_foxhound::settings::{
    Settings, crawl as crawl_settings, egress, fetch, network, politeness,
};
use goodfetch_foxhound::{
    Crawl, CrawlDeclaration, CrawlExtraction, CrawlRunReport, EngineChoice, ErrorCode, Foxhound,
    RunId, Seed,
};
use goodfetch_protocol::foxhound::crawl::{CODE_FREE_DATASET, CODE_FREE_LABEL};
use goodfetch_protocol::result_document::OracleOutcome;
use goodfetch_protocol::run::{DetachUnsupportedDetails, Lifecycle, RUN_FINISH, RunFinishParams};
use goodfetch_test_support::{Daemon, ProvingGround, TestEnv, ToolStatus, real_time_runtime};
use serde_json::{Value, json};

use super::catalog::{SEED, TASK, judged};
use super::crawl::options;
use super::seeds::{SITEMAP_HOST, SITEMAPS};

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");

/// The catalog crawled as data, as the engine's own test declares it:
/// each listing page follows its Next link as a listing and each
/// product's link as a product, and each product page extracts its ID,
/// name and price into the Dataset `products`, keyed by ID, with no delay
/// between requests.
fn catalog() -> CrawlDeclaration {
    let css = |selector: &str| json!({ "kind": "css", "selector": selector });
    serde_json::from_value(json!({
        "labels": [
            {
                "name": "listing",
                "follow": [
                    { "links": "a[rel=next]", "label": "listing" },
                    { "links": "li.product a", "label": "product" },
                ],
            },
            {
                "name": "product",
                "extract": [{
                    "dataset": "products",
                    "fields": {
                        "id": { "locator": css(".id") },
                        "name": { "locator": css("h1.name") },
                        "price": { "locator": css(".price"), "attribute": "data-price" },
                    },
                }],
            },
        ],
        "datasets": [{ "name": "products", "key": ["id"] }],
        "settings": { "politeness": { "domain": { "delay": 0 } } },
    }))
    .unwrap()
}

/// A program starts the catalog's declaration with no handler, its seed
/// naming the Label `listing`, waits for the Run to finish, and reads
/// `products` by its name; the oracle verifies the Records.
///
/// Covers: story:11-1069
#[test]
fn a_program_starts_a_declared_crawl_and_reads_its_dataset_by_name() {
    let env = TestEnv::new();
    let site = ProvingGround::start(&env, SEED).unwrap();
    let start = site.start_url(TASK).unwrap();
    let (lifecycle, records) = real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(options(&env, &site)).await.unwrap();
        let run = foxhound
            .start_crawl(catalog(), [Seed::named(&start, "listing")])
            .run_id(&RunId::parse("catalog").unwrap())
            .await
            .unwrap();
        let report = run.finish().await.unwrap().into_inner();
        let page: Value = foxhound
            .call("dataset.page")
            .params(json!({ "run_id": "catalog", "dataset": "products", "limit": 1000 }))
            .await
            .unwrap();
        foxhound.close().await.unwrap();
        let records: Vec<Value> = page["records"]
            .as_array()
            .unwrap()
            .iter()
            .map(|record| record["value"].clone())
            .collect();
        (report.report.lifecycle, records)
    });

    let answer = judged(&site, ToolStatus::Success, &records);
    assert_eq!(
        (lifecycle, answer.outcome),
        (Lifecycle::Finished, OracleOutcome::Verified),
        "{answer:?}"
    );
}

/// A program starts a `CrawlExtraction` from its seed alone, naming the
/// engine's Label `page`, and reads one Record of the page from the
/// Dataset `pages`, the page's Markdown in it.
///
/// Covers: story:11-1069
#[test]
fn a_program_starts_an_extraction_and_reads_its_pages() {
    let env = TestEnv::new();
    let site = ProvingGround::start(&env, SEED).unwrap();
    let start = site.start_url(TASK).unwrap();
    let extraction: CrawlExtraction =
        serde_json::from_value(json!({ "formats": { "markdown": true }, "follow": "none" }))
            .unwrap();
    let (lifecycle, records) = real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(options(&env, &site)).await.unwrap();
        let run = foxhound
            .start_crawl(extraction, [Seed::named(&start, CODE_FREE_LABEL)])
            .run_id(&RunId::parse("extraction").unwrap())
            .await
            .unwrap();
        let report = run.finish().await.unwrap().into_inner();
        let page: Value = foxhound
            .call("dataset.page")
            .params(json!({ "run_id": "extraction", "dataset": CODE_FREE_DATASET }))
            .await
            .unwrap();
        foxhound.close().await.unwrap();
        (
            report.report.lifecycle,
            page["records"].as_array().unwrap().clone(),
        )
    });

    let pages: Vec<(&str, bool)> = records
        .iter()
        .map(|record| {
            let markdown = record["value"]["markdown"].as_str().unwrap_or_default();
            (
                record["value"]["url"].as_str().unwrap(),
                !markdown.is_empty(),
            )
        })
        .collect();
    assert_eq!(
        (lifecycle, pages),
        (Lifecycle::Finished, vec![(start.as_str(), true)])
    );
}

/// A code-free crawl's sitemap seed names its rules' Labels by name: an
/// extraction seeded from a sitemap index, whose rule gives each book the
/// engine's Label `page`, reads one Record of each book and none of the
/// entries no rule matches.
///
/// Covers: story:11-1069
#[test]
fn a_program_seeds_an_extraction_from_a_sitemap_naming_its_label() {
    let env = TestEnv::new();
    let site = ProvingGround::start(&env, SITEMAPS).unwrap();
    let url = |path: &str| site.url(SITEMAP_HOST, path);
    let extraction: CrawlExtraction =
        serde_json::from_value(json!({ "formats": { "markdown": true }, "follow": "none" }))
            .unwrap();
    let (lifecycle, records) = real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(options(&env, &site)).await.unwrap();
        let run = foxhound
            .start_crawl(
                extraction,
                [Seed::named_sitemap(
                    url("/sitemap-index.xml"),
                    [("**/books/*", CODE_FREE_LABEL)],
                )],
            )
            .run_id(&RunId::parse("sitemap-extraction").unwrap())
            .await
            .unwrap();
        let report = run.finish().await.unwrap().into_inner();
        let page: Value = foxhound
            .call("dataset.page")
            .params(json!({ "run_id": "sitemap-extraction", "dataset": CODE_FREE_DATASET }))
            .await
            .unwrap();
        foxhound.close().await.unwrap();
        (
            report.report.lifecycle,
            page["records"].as_array().unwrap().clone(),
        )
    });

    let mut pages: Vec<&str> = records
        .iter()
        .map(|record| record["value"]["url"].as_str().unwrap())
        .collect();
    pages.sort_unstable();
    assert_eq!(
        (lifecycle, pages),
        (
            Lifecycle::Finished,
            vec![
                url("/books/1").as_str(),
                url("/books/2").as_str(),
                url("/books/3").as_str(),
            ]
        )
    );
}

/// The linked engine ends with its Connection, so a detached code-free
/// crawl is refused with `detach_unsupported`.
///
/// Covers: story:11-1069
#[test]
fn a_detached_code_free_crawl_is_refused_on_an_engine_that_is_no_daemon() {
    let env = TestEnv::new();
    let refused = real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(super::options(&env)).await.unwrap();
        let refused = foxhound
            .start_crawl(catalog(), [Seed::named("https://shop.test/", "listing")])
            .detached()
            .await
            .unwrap_err();
        foxhound.close().await.unwrap();
        refused
    });

    assert_eq!(refused.code().as_str(), "detach_unsupported", "{refused}");
}

/// A code-free crawl's seed names its Label by name: a request seed or a
/// sitemap seed holding a `Label`, of a crawl the program declares, is
/// refused with `invalid_params` before anything is sent.
///
/// Covers: story:11-1069
#[test]
fn a_code_free_seed_holding_a_label_is_refused() {
    let env = TestEnv::new();
    let listing = Crawl::new().label::<()>("listing").unwrap();
    let refused = real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(super::options(&env)).await.unwrap();
        let mut refused = Vec::new();
        for seed in [
            Seed::new("https://shop.test/", &listing, ()),
            Seed::sitemap("https://shop.test/sitemap.xml", [("**", &listing)]),
        ] {
            let error = foxhound.start_crawl(catalog(), [seed]).await.unwrap_err();
            refused.push(error.code().as_str().to_owned());
        }
        foxhound.close().await.unwrap();
        refused
    });

    assert_eq!(refused, ["invalid_params", "invalid_params"]);
}

fn daemon_site_settings(site: &ProvingGround) -> Settings {
    let needed = ["1.catalog.test", "2.catalog.test"];
    let resolve: BTreeMap<String, Vec<String>> = site
        .description()
        .resolve
        .iter()
        .filter(|(host, _)| needed.contains(&host.as_str()))
        .map(|(host, address)| (host.clone(), vec![address.clone()]))
        .collect();
    let hosts: Vec<String> = resolve.keys().cloned().collect();
    Settings::new()
        .set(network::RESOLVE, resolve)
        .set(egress::PRIVATE_RANGES, hosts)
        .set(fetch::TIER, fetch::Tier::Http)
        .set(politeness::domain::DELAY, Some(Duration::ZERO))
}

fn assert_detach_unsupported(error: &goodfetch_foxhound::Error, key: &str) {
    assert_eq!(error.code(), ErrorCode::DETACH_UNSUPPORTED, "{error}");
    assert_eq!(
        error.details::<DetachUnsupportedDetails>().unwrap().key,
        key,
        "{error}"
    );
    assert!(error.fix().is_some_and(|fix| fix.contains(key)), "{error}");
}

/// On a real Foxhound Daemon, a code-free crawl detaches and outlives closing
/// its handle and Connection, while a crawl with a handler, a Hook in code, a
/// registered `fetch_backend` (via `registered`), or a `CrawlDeclaration`
/// choosing a registered `sink` fails with `detach_unsupported` whose `fix`
/// names the choosing key (ADRs 0078, 0102 and 0104; spec #611, issue #1498).
///
/// Covers: story:11-1084
#[test]
fn attached_runs_refuse_detach_naming_key_and_code_free_detaches_on_daemon() {
    let env = TestEnv::new();
    let _daemon = Daemon::start_program(&env, FOXHOUND.as_ref(), Duration::from_secs(15)).unwrap();
    let site = ProvingGround::start(&env, SEED).unwrap();
    let start = site.start_url(TASK).unwrap();
    let extraction: CrawlExtraction =
        serde_json::from_value(json!({ "formats": { "markdown": true }, "follow": "none" }))
            .unwrap();

    let finished = real_time_runtime().block_on(async {
        let site_settings = daemon_site_settings(&site);
        let daemon_opts = || {
            super::options(&env)
                .engine(EngineChoice::Daemon)
                .settings(site_settings.clone())
        };
        let client = Foxhound::connect(daemon_opts()).await.unwrap();
        let observer = Foxhound::connect(daemon_opts()).await.unwrap();

        // 1. Code-free crawl detaches and outlives closing its handle and Connection.
        let detached_id = RunId::parse("rust-attached-runs-code-free").unwrap();
        let detached_run = client
            .start_crawl(extraction.clone(), [Seed::named(&start, CODE_FREE_LABEL)])
            .run_id(&detached_id)
            .detached()
            .settings(Settings::new().set(crawl_settings::KEEP_ALIVE, true))
            .await
            .unwrap();
        drop(detached_run);

        // 2. Crawl with a handler refuses detach naming `extraction`.
        let mut handler_crawl = Crawl::new();
        let page = handler_crawl.label::<()>("page").unwrap();
        handler_crawl.handle(&page, async |_| Ok(())).unwrap();
        let handler_err = client
            .start_crawl(&handler_crawl, [Seed::new(&start, &page, ())])
            .detached()
            .await
            .unwrap_err();
        assert_detach_unsupported(&handler_err, "extraction");

        // 3. Detached crawl with a Hook in code refuses naming `hooks`.
        let hook_err: goodfetch_foxhound::Error = client
            .call("crawl.start")
            .params(json!({
                "seeds": [{ "url": start, "label": "page" }],
                "extraction": { "formats": { "markdown": true }, "follow": "none" },
                "hooks": [{ "name": "inspect", "stage": "before_request" }],
                "detached": true,
            }))
            .await
            .unwrap_err();
        assert_detach_unsupported(&hook_err, "hooks");

        // 4. Registered `fetch_backend` (via `registered`) refuses naming `fetch.backend`.
        let with_fetch = Foxhound::connect(daemon_opts().fetch_backend("own-http"))
            .await
            .unwrap();
        let fetch_err = with_fetch
            .start_crawl(extraction.clone(), [Seed::named(&start, CODE_FREE_LABEL)])
            .detached()
            .await
            .unwrap_err();
        assert_detach_unsupported(&fetch_err, "fetch.backend");
        with_fetch.close().await.unwrap();

        // 5. Registered `sink` chosen by declaration settings refuses naming `sinks.own-sink`.
        let with_sink = Foxhound::connect(daemon_opts().sink("own-sink"))
            .await
            .unwrap();
        let decl_with_sink: CrawlDeclaration = serde_json::from_value(json!({
            "labels": [{ "name": "page" }],
            "datasets": [{ "name": "pages" }],
            "settings": {
                "sinks": {
                    "own-sink": { "datasets": ["pages"], "mode": "append" }
                }
            }
        }))
        .unwrap();
        let sink_err = with_sink
            .start_crawl(decl_with_sink, [Seed::named(&start, "page")])
            .detached()
            .await
            .unwrap_err();
        assert_detach_unsupported(&sink_err, "sinks.own-sink");
        with_sink.close().await.unwrap();

        // Close starter connection; detached code-free crawl finishes cleanly on Daemon.
        client.close().await.unwrap();
        let report: CrawlRunReport = observer
            .as_ref()
            .call(
                RUN_FINISH.name,
                &RunFinishParams {
                    run_id: detached_id,
                    timeout: None,
                },
            )
            .await
            .unwrap();
        observer.close().await.unwrap();
        report
    });

    assert_eq!(finished.report.lifecycle, Lifecycle::Finished);
}
