//! J-003, "Crawl a JavaScript-rendered site with browser rendering, with
//! screenshots and a PDF of each page", on the `cli` surface (ADRs 0063, 0069
//! and 0085): a person crawls the Proving ground's `rendered/1` infinite feed
//! through Foxhound's shipped executable with browser rendering, scrolls the
//! feed to its end so all 24 AJAX items load, reads each item's `name` from
//! its open shadow root, its `price` loaded by AJAX, and its `description`
//! from its same-origin iframe, keeps a PNG screenshot and a PDF of every
//! rendered page, exports the Dataset through Foxhound's CLI, and verifies
//! the Records with the oracle.
#![expect(
    clippy::disallowed_methods,
    reason = "the person's steps write screenshot and PDF artifacts and read the exported dataset outside any async worker"
)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::TryStreamExt as _;
use goodfetch_collie_client::Page;
use goodfetch_foxhound::settings::{
    Settings, browser, crawl as crawl_settings, egress, fetch, network, politeness,
};
use goodfetch_foxhound::{
    BoxError, ConnectOptions, Crawl, CrawlContext, CrawlRun, Dataset, EngineChoice, ExportFormat,
    Foxhound, LabelDeclaration, RunId, Seed,
};
use goodfetch_protocol::page::emulation::Viewport;
use goodfetch_protocol::page::functions::ListEnded;
use goodfetch_protocol::page::waits::Count;
use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_test_support::{
    DAEMON_DEADLINE, Daemon, JourneyRun, ProvingGround, browser_cache_in_home, cli as command_line,
    real_time_runtime,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");

/// The crawl's Run ID.
const RUN: &str = "rendered-feed";

/// The Proving ground task J-003 crawls.
const TASK: &str = "rendered/1";

/// Expected number of rendered pages: 1 feed page + 24 item pages.
const EXPECTED_PAGES: usize = 25;

/// PNG file magic bytes.
const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// PDF file magic bytes.
const PDF_MAGIC: &[u8; 5] = b"%PDF-";

/// One item record matching `rendered/1`'s oracle schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ItemRecord {
    id: String,
    name: String,
    price: String,
    description: String,
}

type ArtifactSender = UnboundedSender<(String, (Vec<u8>, Vec<u8>))>;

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
        .set(fetch::TIER, fetch::Tier::Browser)
        .set(
            browser::VIEWPORT,
            Some(Viewport {
                width: 1280,
                height: 800,
            }),
        )
        .set(politeness::domain::DELAY, Some(Duration::ZERO))
        .set(politeness::domain::CONCURRENCY, 2)
        .set(crawl_settings::handler::CONCURRENCY, 2)
        .set(crawl_settings::retry::MAX, 0)
}

/// Captures a PNG screenshot and a PDF of `page` through a raw CDP session.
async fn capture_artifacts(page: &Page) -> Result<(Vec<u8>, Vec<u8>), BoxError> {
    let cdp = page.new_cdp_session().await?;
    let captured = async {
        let png_result = cdp
            .send("Page.captureScreenshot")
            .params(json!({ "format": "png" }))
            .await?;
        let pdf_result = cdp.send("Page.printToPDF").params(json!({})).await?;
        let png_b64 = png_result["data"]
            .as_str()
            .ok_or("Page.captureScreenshot returned no base64 data")?;
        let pdf_b64 = pdf_result["data"]
            .as_str()
            .ok_or("Page.printToPDF returned no base64 data")?;
        let png = data_encoding::BASE64.decode(png_b64.as_bytes())?;
        let pdf = data_encoding::BASE64.decode(pdf_b64.as_bytes())?;
        Ok((png, pdf))
    }
    .await;
    let _ = cdp.close().await;
    captured
}

async fn handle_feed(
    ctx: CrawlContext<()>,
    item_label: goodfetch_foxhound::Label<()>,
    artifacts: ArtifactSender,
) -> Result<(), BoxError> {
    let page = ctx.page()?;
    page.locator("li.item")
        .wait_for_count(Count {
            min: Some(1),
            max: None,
        })
        .await?;
    let collected = page
        .locator("li.item")
        .scroll_collect(
            r"(el) => {
                const id = el.dataset.id;
                const link = el.querySelector('a');
                if (!id || !link) return null;
                return { key: id, value: link.href };
            }",
        )
        .await?;
    if collected.ended != ListEnded::EndOfList {
        return Err(format!(
            "expected scroll_collect to reach end_of_list, got {:?}",
            collected.ended
        )
        .into());
    }
    for row in &collected.rows {
        let url = row
            .as_str()
            .ok_or("scroll_collect row value was not a URL string")?;
        ctx.enqueue(url, &item_label, ()).await?;
    }
    let captured = capture_artifacts(page).await?;
    artifacts
        .send(("feed".to_owned(), captured))
        .map_err(|_| "artifacts receiver was dropped")?;
    Ok(())
}

async fn handle_item(
    ctx: CrawlContext<()>,
    items: Dataset<ItemRecord>,
    artifacts: ArtifactSender,
) -> Result<(), BoxError> {
    let page = ctx.page()?;
    let id = ctx
        .url()
        .rsplit('/')
        .next()
        .filter(|segment| !segment.is_empty())
        .ok_or("item URL had no ID segment")?
        .to_owned();

    // Wait for `<item-card>` open shadow root `h1.name`, AJAX `.price[data-price]`,
    // and same-origin iframe `.description` to finish rendering.
    page.locator("h1.name").wait_for().await?;
    page.locator(".price[data-price]").wait_for().await?;
    page.wait_for_function(
        r"() => {
            const desc = document.querySelector('iframe.details')?.contentDocument?.querySelector('.description')?.textContent;
            return desc && desc.length > 0 ? true : false;
        }",
    )
    .await?;

    let name = page
        .locator("h1.name")
        .evaluate_all("(els) => els[0]?.textContent ?? ''")
        .await?
        .and_then(|value| value.as_str().map(str::to_owned))
        .filter(|text| !text.is_empty())
        .ok_or("shadow root h1.name was empty")?;
    let price = page
        .locator(".price")
        .evaluate_all("(els) => els[0]?.dataset.price ?? ''")
        .await?
        .and_then(|value| value.as_str().map(str::to_owned))
        .filter(|text| !text.is_empty())
        .ok_or(".price[data-price] was empty")?;
    let description = page
        .evaluate(
            r"() => document.querySelector('iframe.details')?.contentDocument?.querySelector('.description')?.textContent ?? ''",
        )
        .await?
        .and_then(|value| value.as_str().map(str::to_owned))
        .filter(|text| !text.is_empty())
        .ok_or("iframe .description was empty")?;

    ctx.push(
        &items,
        &ItemRecord {
            id: id.clone(),
            name,
            price,
            description,
        },
    )
    .await?;
    let captured = capture_artifacts(page).await?;
    artifacts
        .send((id, captured))
        .map_err(|_| "artifacts receiver was dropped")?;
    Ok(())
}

/// Covers: `row:SA-05`, `row:CO-15`, `row:CO-20`, `row:CO-21`, `row:SA-09`
#[test]
fn cli() {
    let mut run = JourneyRun::start("J-003", "cli", Path::new(FOXHOUND), ResultDocument::journey)
        .expect("J-003's cli variant starts");
    browser_cache_in_home(run.env()).expect("Playwright's Chrome for Testing is installed");

    let runtime = real_time_runtime();
    let (artifacts_tx, mut artifacts_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut artifact_paths: BTreeMap<String, (PathBuf, PathBuf)> = BTreeMap::new();
    let mut exported_records: Vec<Value> = Vec::new();
    let mut daemon_handle: Option<Daemon> = None;

    run.step(
        "Crawl the feed with browser rendering, scrolling each page to its end, keeping a screenshot and a PDF of each page",
        |run| {
            let proving_ground = run.proving_ground().expect("J-003 has a Proving ground");
            let start = proving_ground.start_url(TASK).unwrap();
            let settings = settings_for(proving_ground);

            let mut crawl = Crawl::new();
            let feed_label = crawl
                .label(LabelDeclaration::<()>::new("feed"))
                .unwrap();
            let item_label = crawl
                .label(LabelDeclaration::<()>::new("item"))
                .unwrap();
            let items = crawl.dataset::<ItemRecord>("items").unwrap();

            let feed_item_label = item_label.clone();
            let feed_artifacts = artifacts_tx.clone();
            crawl
                .handle(&feed_label, move |ctx| {
                    handle_feed(ctx, feed_item_label.clone(), feed_artifacts.clone())
                })
                .unwrap();

            let item_dataset = items.clone();
            let item_artifacts = artifacts_tx.clone();
            crawl
                .handle(&item_label, move |ctx| {
                    handle_item(ctx, item_dataset.clone(), item_artifacts.clone())
                })
                .unwrap();

            let started_daemon = Daemon::start_program(run.env(), run.engine(), DAEMON_DEADLINE)
                .expect("J-003's Foxhound Daemon starts");
            daemon_handle = Some(started_daemon);

            let options = ConnectOptions::default()
                .engine(EngineChoice::Daemon)
                .environment(run.env().env_os());
            runtime.block_on(async {
                let foxhound = Foxhound::connect(options).await.unwrap();
                let started = foxhound
                    .start_crawl(&crawl, [Seed::new(&start, &feed_label, ())])
                    .run_id(&RunId::parse(RUN).unwrap())
                    .settings(settings)
                    .await
                    .unwrap();
                let report = crawl.serve(&started).await.unwrap();
                assert_eq!(
                    report.report.lifecycle,
                    goodfetch_protocol::run::Lifecycle::Finished,
                    "{report:?}"
                );
                let mut stream = started.outcomes();
                let mut failed = Vec::new();
                while let Some(outcome) = stream.try_next().await.unwrap() {
                    if !outcome.errors.is_empty() {
                        failed.push(outcome);
                    }
                }
                assert!(failed.is_empty(), "crawl had failed outcomes: {failed:#?}");
                foxhound.close().await.unwrap();
            });

            // Headless non-stealth pool pages stay visible while suppressing
            // Chromium's implicit `/favicon.ico` probes in interception (#2100).
            let observed: Vec<_> = proving_ground
                .received_requests()
                .unwrap()
                .of_the_case()
                .cloned()
                .collect();
            assert!(
                !observed.is_empty(),
                "Proving ground must record requests from the crawl"
            );
            let favicon_hits: Vec<String> = observed
                .iter()
                .filter(|req| req.target == "/favicon.ico")
                .map(|req| format!("{}{}", req.host, req.target))
                .collect();
            assert!(
                favicon_hits.is_empty(),
                "headless non-stealth pool pages must suppress Chromium's implicit /favicon.ico probes: {favicon_hits:?}"
            );

            let artifacts_dir = run.env().folder().join("artifacts");
            std::fs::create_dir_all(&artifacts_dir).unwrap();
            while let Ok((name, (png, pdf))) = artifacts_rx.try_recv() {
                let png_path = artifacts_dir.join(format!("{name}.png"));
                let pdf_path = artifacts_dir.join(format!("{name}.pdf"));
                std::fs::write(&png_path, png).unwrap();
                std::fs::write(&pdf_path, pdf).unwrap();
                artifact_paths.insert(name, (png_path, pdf_path));
            }
        },
    );

    run.step("Export the crawl's Dataset", |run| {
        let out = run.env().folder().join("items.json");
        let exported = command_line(run.env(), run.engine())
            .args(["run", "export", RUN, "items", "--format", "json", "--out"])
            .arg(out.to_str().unwrap())
            .arg("--json")
            .json("Export")
            .unwrap();
        assert_eq!(
            exported.documents[0]["format"], "json",
            "{}",
            exported.output
        );
        let bytes = std::fs::read(&out).unwrap();
        exported_records = serde_json::from_slice(&bytes).unwrap();
    });

    run.expect_task(
        "The oracle verifies the crawl's Records",
        &json!({ "status": "success", "records": exported_records }),
    );
    run.check(
        "Each page the crawl rendered has its screenshot and its PDF",
        |_| {
            assert_eq!(
                artifact_paths.len(),
                EXPECTED_PAGES,
                "expected {EXPECTED_PAGES} rendered pages with screenshot and PDF, got {}",
                artifact_paths.len()
            );
            for (name, (png_path, pdf_path)) in &artifact_paths {
                let png = std::fs::read(png_path).unwrap();
                let pdf = std::fs::read(pdf_path).unwrap();
                assert!(
                    png.starts_with(PNG_MAGIC),
                    "screenshot for {name} is not a valid PNG ({} bytes)",
                    png.len()
                );
                assert!(
                    pdf.starts_with(PDF_MAGIC),
                    "PDF for {name} is not a valid PDF ({} bytes)",
                    pdf.len()
                );
            }
        },
    );

    drop(daemon_handle);
    run.finish()
        .expect("J-003's document is written")
        .assert_proved();
}

/// J-003 on `sdk-rust`: crawls the Proving ground's `rendered/1` infinite feed
/// through the Rust `goodfetch_foxhound` client against the shipped Foxhound
/// Daemon with browser rendering, scrolls the feed to its end, reads each
/// item's open shadow root `name`, AJAX `price`, and iframe `description`,
/// captures a PNG screenshot and PDF of each rendered page, and exports the
/// Dataset through `CrawlRun::export` + `Export::save_as`.
///
/// Covers: `row:SA-05`, `row:CO-15`, `row:CO-20`, `row:CO-21`, `row:SA-09`
#[test]
fn sdk_rust() {
    let mut run = JourneyRun::start(
        "J-003",
        "sdk-rust",
        Path::new(FOXHOUND),
        ResultDocument::journey,
    )
    .expect("J-003's sdk-rust variant starts");
    browser_cache_in_home(run.env()).expect("Playwright's Chrome for Testing is installed");
    run.surface_package("goodfetch-foxhound", env!("CARGO_PKG_VERSION"));

    let runtime = real_time_runtime();
    let (artifacts_tx, mut artifacts_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut artifact_paths: BTreeMap<String, (PathBuf, PathBuf)> = BTreeMap::new();
    let mut exported_records: Vec<Value> = Vec::new();
    let mut daemon_handle: Option<Daemon> = None;
    let mut foxhound_handle: Option<Foxhound> = None;
    let mut crawl_run: Option<CrawlRun> = None;
    let mut items_dataset: Option<Dataset<ItemRecord>> = None;

    run.step(
        "Crawl the feed with browser rendering, scrolling each page to its end, keeping a screenshot and a PDF of each page",
        |run| {
            let proving_ground = run.proving_ground().expect("J-003 has a Proving ground");
            let start = proving_ground.start_url(TASK).unwrap();
            let settings = settings_for(proving_ground);

            let mut crawl = Crawl::new();
            let feed_label = crawl
                .label(LabelDeclaration::<()>::new("feed"))
                .unwrap();
            let item_label = crawl
                .label(LabelDeclaration::<()>::new("item"))
                .unwrap();
            let items = crawl.dataset::<ItemRecord>("items").unwrap();

            let feed_item_label = item_label.clone();
            let feed_artifacts = artifacts_tx.clone();
            crawl
                .handle(&feed_label, move |ctx| {
                    handle_feed(ctx, feed_item_label.clone(), feed_artifacts.clone())
                })
                .unwrap();

            let item_dataset = items.clone();
            let item_artifacts = artifacts_tx.clone();
            crawl
                .handle(&item_label, move |ctx| {
                    handle_item(ctx, item_dataset.clone(), item_artifacts.clone())
                })
                .unwrap();

            let started_daemon = Daemon::start_program(run.env(), run.engine(), DAEMON_DEADLINE)
                .expect("J-003's Foxhound Daemon starts");
            daemon_handle = Some(started_daemon);

            let options = ConnectOptions::default()
                .engine(EngineChoice::Daemon)
                .environment(run.env().env_os());
            let (foxhound, started) = runtime.block_on(async {
                let foxhound = Foxhound::connect(options).await.unwrap();
                let started = foxhound
                    .start_crawl(&crawl, [Seed::new(&start, &feed_label, ())])
                    .run_id(&RunId::parse(RUN).unwrap())
                    .settings(settings)
                    .await
                    .unwrap();
                let report = crawl.serve(&started).await.unwrap();
                assert_eq!(
                    report.report.lifecycle,
                    goodfetch_protocol::run::Lifecycle::Finished,
                    "{report:?}"
                );
                let mut stream = started.outcomes();
                let mut failed = Vec::new();
                while let Some(outcome) = stream.try_next().await.unwrap() {
                    if !outcome.errors.is_empty() {
                        failed.push(outcome);
                    }
                }
                assert!(failed.is_empty(), "crawl had failed outcomes: {failed:#?}");
                (foxhound, started)
            });
            foxhound_handle = Some(foxhound);
            crawl_run = Some(started);
            items_dataset = Some(items);

            // Headless non-stealth pool pages stay visible while suppressing
            // Chromium's implicit `/favicon.ico` probes in interception (#2100).
            let observed: Vec<_> = proving_ground
                .received_requests()
                .unwrap()
                .of_the_case()
                .cloned()
                .collect();
            assert!(
                !observed.is_empty(),
                "Proving ground must record requests from the crawl"
            );
            let favicon_hits: Vec<String> = observed
                .iter()
                .filter(|req| req.target == "/favicon.ico")
                .map(|req| format!("{}{}", req.host, req.target))
                .collect();
            assert!(
                favicon_hits.is_empty(),
                "headless non-stealth pool pages must suppress Chromium's implicit /favicon.ico probes: {favicon_hits:?}"
            );

            let artifacts_dir = run.env().folder().join("artifacts");
            std::fs::create_dir_all(&artifacts_dir).unwrap();
            while let Ok((name, (png, pdf))) = artifacts_rx.try_recv() {
                let png_path = artifacts_dir.join(format!("{name}.png"));
                let pdf_path = artifacts_dir.join(format!("{name}.pdf"));
                std::fs::write(&png_path, png).unwrap();
                std::fs::write(&pdf_path, pdf).unwrap();
                artifact_paths.insert(name, (png_path, pdf_path));
            }
        },
    );

    run.step("Export the crawl's Dataset", |run| {
        let started = crawl_run.as_ref().expect("crawl started");
        let items = items_dataset.as_ref().expect("items dataset declared");
        let out = run.env().folder().join("items.json");
        let (expected_size, expected_count) = runtime.block_on(async {
            let export = started.export(items, ExportFormat::Json).await.unwrap();
            assert_eq!(export.format(), ExportFormat::Json);
            export.save_as(&out).await.unwrap();
            (export.size(), export.records())
        });
        let bytes = std::fs::read(&out).unwrap();
        assert_eq!(bytes.len() as u64, expected_size);
        exported_records = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(exported_records.len() as u64, expected_count);
    });

    drop(crawl_run.take());
    if let Some(foxhound) = foxhound_handle.take() {
        runtime.block_on(foxhound.close()).unwrap();
    }
    if let Some(daemon) = daemon_handle.take() {
        daemon
            .stop(run.env())
            .expect("J-003's Foxhound Daemon stops");
    }

    run.expect_task(
        "The oracle verifies the crawl's Records",
        &json!({ "status": "success", "records": exported_records }),
    );
    run.check(
        "Each page the crawl rendered has its screenshot and its PDF",
        |_| {
            assert_eq!(
                artifact_paths.len(),
                EXPECTED_PAGES,
                "expected {EXPECTED_PAGES} rendered pages with screenshot and PDF, got {}",
                artifact_paths.len()
            );
            for (name, (png_path, pdf_path)) in &artifact_paths {
                let png = std::fs::read(png_path).unwrap();
                let pdf = std::fs::read(pdf_path).unwrap();
                assert!(
                    png.starts_with(PNG_MAGIC),
                    "screenshot for {name} is not a valid PNG ({} bytes)",
                    png.len()
                );
                assert!(
                    pdf.starts_with(PDF_MAGIC),
                    "PDF for {name} is not a valid PDF ({} bytes)",
                    pdf.len()
                );
            }
        },
    );

    run.finish()
        .expect("J-003's sdk-rust document is written")
        .assert_proved();
}
