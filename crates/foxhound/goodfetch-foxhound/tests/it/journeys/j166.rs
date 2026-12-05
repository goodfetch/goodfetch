//! J-166, "Crawl two kinds of page into a typed, keyed Dataset and read why
//! each failed or was skipped", on the `sdk-rust` surface (golden scenario 05;
//! ADRs 0063, 0075, 0082, 0093, 0102, 0103, 0116, 0117, 0120; spec #582,
//! ticket #1041).

use std::collections::BTreeMap;
use std::future::IntoFuture as _;
use std::path::Path;
use std::time::Duration;

use futures_util::TryStreamExt as _;
use goodfetch_foxhound::error_code;
use goodfetch_foxhound::settings::{
    Settings, crawl as crawl_settings, egress, fetch, network, politeness,
};
use goodfetch_foxhound::{
    ConnectOptions, Crawl, CrawlContext, CrawlRequestOutcome, CrawlRun, Dataset,
    DatasetDeclaration, DatasetRecord, EngineChoice, Enqueued, EnqueuedLink, ErrorCode,
    ExportFormat, FieldLocator, FieldTransform, Foxhound, Label, LabelDeclaration, LinkPayload,
    MatchedLink, NotAddedReason, OutcomeKind, PageField, RunId, Schema, Seed, SkipReason,
    ValueField,
};
use goodfetch_protocol::foxhound::outcomes::Ending;
use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_protocol::run::{Lifecycle, NothingDone, SeedsKept};
use goodfetch_test_support::{
    DAEMON_DEADLINE, Daemon, JourneyRun, ProvingGround, real_time_runtime,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::mpsc;

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");
const CATALOG_HOST: &str = "catalog.test";
const STATUSES_HOST: &str = "statuses.test";
const EDGE_HOST: &str = "fetch-edge.test";
const RUN_ID: &str = "catalog-dataset-scenario-05";
const NOTHING_RUN_ID: &str = "catalog-dataset-scenario-05-nothing";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
struct ListingPayload {
    #[schemars(length(min = 1))]
    category: String,
    #[schemars(range(min = 1))]
    page: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
struct ProductPayload {
    #[schemars(length(min = 1))]
    category: String,
    #[schemars(range(min = 1))]
    page: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
struct ProductRecord {
    #[schemars(length(min = 1))]
    id: String,
    #[schemars(length(min = 1))]
    name: String,
    #[schemars(length(min = 1))]
    price: String,
    #[schemars(length(min = 1))]
    category: String,
}

#[derive(Debug, Deserialize)]
struct ProductPageFields {
    id: Option<String>,
    name: Option<String>,
    price: Option<String>,
}

#[derive(Debug, Default)]
struct ListingObservations {
    added_links: usize,
    duplicate_reason: Option<NotAddedReason>,
    offsite_reason: Option<NotAddedReason>,
    bad_payload_code: Option<ErrorCode>,
}

struct CrawlSetup {
    crawl: Crawl<'static>,
    listing_label: Label<ListingPayload>,
    product_label: Label<ProductPayload>,
    backoff_label: Label<()>,
    products: Dataset<ProductRecord>,
    obs_rx: mpsc::Receiver<ListingObservations>,
}

#[derive(Default)]
struct JourneyResults {
    listing_obs: ListingObservations,
    records: Vec<DatasetRecord<ProductRecord>>,
    outcomes: Vec<CrawlRequestOutcome>,
    saw_backoff: bool,
    exported_records: Vec<ProductRecord>,
    unwritable_code: Option<ErrorCode>,
    unwritable_retryable: Option<bool>,
    export_dir_entries: Vec<String>,
    unwritable_dir_entries: Vec<String>,
    nothing_done: Option<NothingDone>,
    url_404: String,
    url_500: String,
    url_missing_field: String,
}

fn product_page_fields() -> BTreeMap<String, PageField> {
    BTreeMap::from([
        (
            "id".to_owned(),
            PageField::Value(ValueField {
                locator: FieldLocator::Css {
                    selector: "span.id".to_owned(),
                },
                fallbacks: Vec::new(),
                attribute: None,
                matched: None,
                transform: FieldTransform::Text,
            }),
        ),
        (
            "name".to_owned(),
            PageField::Value(ValueField {
                locator: FieldLocator::Css {
                    selector: "h1.name".to_owned(),
                },
                fallbacks: Vec::new(),
                attribute: None,
                matched: None,
                transform: FieldTransform::Text,
            }),
        ),
        (
            "price".to_owned(),
            PageField::Value(ValueField {
                locator: FieldLocator::Css {
                    selector: "span.price".to_owned(),
                },
                fallbacks: Vec::new(),
                attribute: Some("data-price".to_owned()),
                matched: None,
                transform: FieldTransform::Text,
            }),
        ),
    ])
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
        .set(fetch::TIER, fetch::Tier::Http)
        .set(politeness::domain::CONCURRENCY, 1_u64)
        .set(politeness::domain::DELAY, Some(Duration::ZERO))
        .set(politeness::backoff::ENABLED, true)
        .set(crawl_settings::handler::CONCURRENCY, 2_u64)
        .set(crawl_settings::retry::MAX, 1_u64)
}

async fn handle_listing(
    ctx: CrawlContext<ListingPayload>,
    product_label: Label<ProductPayload>,
    obs_tx: mpsc::Sender<ListingObservations>,
) -> Result<(), goodfetch_foxhound::BoxError> {
    let payload = ctx.payload().clone();
    let links = ctx.page()?.locator("li.product a");
    let category = payload.category.clone();
    let page = payload.page;
    let enqueued = ctx
        .enqueue_links(
            &links,
            &product_label,
            LinkPayload::with(move |_link: &MatchedLink| {
                Some(ProductPayload {
                    category: category.clone(),
                    page,
                })
            }),
        )
        .await?;
    let added_links = enqueued
        .links
        .iter()
        .filter(|entry| matches!(entry, EnqueuedLink::Added { .. }))
        .count();

    let valid_payload = ProductPayload {
        category: payload.category,
        page: payload.page,
    };
    let duplicate_reason = match ctx
        .enqueue("/products/P-0001", &product_label, valid_payload.clone())
        .await?
    {
        Enqueued::NotAdded { reason, .. } => Some(reason),
        Enqueued::Added { .. } => None,
    };
    let offsite_reason = match ctx
        .enqueue(
            "http://elsewhere.test/products/P-0001",
            &product_label,
            valid_payload.clone(),
        )
        .await?
    {
        Enqueued::NotAdded { reason, .. } => Some(reason),
        Enqueued::Added { .. } => None,
    };
    let bad_payload_code = ctx
        .enqueue(
            "/products/P-0002",
            &product_label,
            ProductPayload {
                category: String::new(),
                page: 0,
            },
        )
        .await
        .err()
        .map(|err| err.code());

    // Enqueue a 404 product page and a listing page under `product`
    // so the product handler skips it for missing fields.
    let _ = ctx
        .enqueue("/products/P-9999", &product_label, valid_payload.clone())
        .await?;
    let _ = ctx
        .enqueue("/catalog/2", &product_label, valid_payload)
        .await?;

    let _ = obs_tx
        .send(ListingObservations {
            added_links,
            duplicate_reason,
            offsite_reason,
            bad_payload_code,
        })
        .await;
    Ok(())
}

async fn handle_product(
    ctx: CrawlContext<ProductPayload>,
    products: Dataset<ProductRecord>,
) -> Result<(), goodfetch_foxhound::BoxError> {
    let read = ctx
        .page()?
        .read(product_page_fields())
        .typed::<ProductPageFields>()
        .await?;
    let (Some(id), Some(name), Some(price)) = (
        read.values.id.filter(|v| !v.trim().is_empty()),
        read.values.name.filter(|v| !v.trim().is_empty()),
        read.values.price.filter(|v| !v.trim().is_empty()),
    ) else {
        return Err(ctx.skip("missing required product field"));
    };
    ctx.push(
        &products,
        &ProductRecord {
            id: id.trim().to_owned(),
            name: name.trim().to_owned(),
            price: price.trim().to_owned(),
            category: ctx.payload().category.clone(),
        },
    )
    .await?;
    Ok(())
}

fn build_crawl() -> CrawlSetup {
    let (obs_tx, obs_rx) = mpsc::channel(1);
    let mut crawl = Crawl::new();
    let listing_label = crawl
        .label(LabelDeclaration::<ListingPayload>::new("listing").payload(&Schema::derived()))
        .expect("listing label");
    let product_label = crawl
        .label(LabelDeclaration::<ProductPayload>::new("product").payload(&Schema::derived()))
        .expect("product label");
    let backoff_label = crawl.label::<()>("backoff").expect("backoff label");
    let products: Dataset<ProductRecord> = crawl
        .dataset(
            DatasetDeclaration::<ProductRecord>::new("products")
                .schema(&Schema::derived())
                .key(&["id"]),
        )
        .expect("products dataset");

    let to_product = product_label.clone();
    crawl
        .handle(&listing_label, move |ctx| {
            handle_listing(ctx, to_product.clone(), obs_tx.clone())
        })
        .expect("listing handler");

    let dataset_handle = products.clone();
    crawl
        .handle(&product_label, move |ctx| {
            handle_product(ctx, dataset_handle.clone())
        })
        .expect("product handler");

    crawl
        .handle(&backoff_label, |_ctx: CrawlContext<()>| async { Ok(()) })
        .expect("backoff handler");

    CrawlSetup {
        crawl,
        listing_label,
        product_label,
        backoff_label,
        products,
        obs_rx,
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "test creates and inspects its own temporary export directory"
)]
async fn run_export_step(
    active_run: &CrawlRun,
    products: &Dataset<ProductRecord>,
    out_dir: &Path,
    results: &mut JourneyResults,
) {
    let json_path = out_dir.join("products.json");
    let dir_target = out_dir.join("unwritable-dir");
    std::fs::create_dir_all(&dir_target).expect("creates directory target");

    let exported = active_run
        .export(products, ExportFormat::Json)
        .await
        .expect("exports products as JSON");
    let saved = exported
        .save_as(&json_path)
        .await
        .expect("saves JSON export");
    assert_eq!(saved.sha256, exported.sha256());
    assert_eq!(saved.size, exported.size());

    let bytes = std::fs::read(&json_path).expect("reads exported JSON file");
    results.exported_records =
        serde_json::from_slice(&bytes).expect("parses exported JSON records");

    let refused = exported
        .save_as(&dir_target)
        .await
        .expect_err("saving onto a directory must fail");
    results.unwritable_code = Some(refused.code());
    results.unwritable_retryable = Some(refused.retryable());

    let mut export_dir_entries: Vec<String> = std::fs::read_dir(out_dir)
        .expect("reads export directory")
        .map(|entry| {
            entry
                .expect("reads dir entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    export_dir_entries.sort();
    results.export_dir_entries = export_dir_entries;
    results.unwritable_dir_entries = std::fs::read_dir(&dir_target)
        .expect("reads unwritable directory")
        .map(|entry| {
            entry
                .expect("reads unwritable dir entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
}

async fn run_nothing_step(foxhound: &Foxhound) -> Option<NothingDone> {
    let mut empty_crawl = Crawl::new();
    let page = empty_crawl.label::<()>("page").expect("page label");
    empty_crawl
        .handle(&page, |_ctx: CrawlContext<()>| async { Ok(()) })
        .expect("noop handler");
    let empty_run = foxhound
        .start_crawl(
            &empty_crawl,
            [Seed::new("ftp://catalog.test/catalog/1", &page, ())],
        )
        .run_id(&RunId::parse(NOTHING_RUN_ID).expect("valid nothing run id"))
        .await
        .expect("nothing crawl starts");
    let (served, finished) = tokio::join!(
        empty_crawl.serve(&empty_run),
        empty_run.finish().into_future()
    );
    let served_report = served.expect("nothing crawl serves").report;
    let finished_report = finished.expect("nothing crawl finishes").report.clone();
    assert_eq!(served_report.nothing_done, finished_report.nothing_done);
    finished_report.nothing_done
}

fn verify_dataset_and_status_checks<C>(run: &mut JourneyRun<C>, results: &JourneyResults) {
    run.check(
        "All catalog listing products commit once into the typed, keyed Dataset with the duplicate link answered `duplicate` and producing a single Record",
        |_| {
            assert_eq!(results.listing_obs.added_links, 10);
            assert_eq!(
                results.listing_obs.duplicate_reason,
                Some(NotAddedReason::Duplicate),
            );
            assert_eq!(results.records.len(), 10);
            let ids: Vec<&str> = results.records.iter().map(|r| r.value.id.as_str()).collect();
            assert_eq!(ids.iter().filter(|&&id| id == "P-0001").count(), 1);
            for i in 1..=10 {
                assert!(ids.contains(&format!("P-{i:04}").as_str()));
            }
            assert!(
                results
                    .records
                    .iter()
                    .all(|r| r.value.category == "catalog")
            );
            assert!(
                results
                    .records
                    .iter()
                    .all(|r| !r.value.name.is_empty() && !r.value.price.is_empty())
            );
        },
    );

    run.check(
        "The 404 page fails at once with `response_not_ok`, and the 500 page fails after its retries with `response_unavailable`",
        |_| {
            let outcome_404 = results
                .outcomes
                .iter()
                .find(|o| o.request.url == results.url_404)
                .expect("outcome for 404 page");
            assert_eq!(outcome_404.attempts, 1);
            let Ending::Failed { error: err_404 } = &outcome_404.ending else {
                panic!("expected Failed for 404: {outcome_404:?}");
            };
            assert_eq!(err_404.code, error_code::RESPONSE_NOT_OK.as_str());
            assert_eq!(err_404.details.get("status"), Some(&json!(404)));

            let outcome_500 = results
                .outcomes
                .iter()
                .find(|o| o.request.url == results.url_500)
                .expect("outcome for 500 page");
            assert_eq!(outcome_500.attempts, 2);
            let Ending::Failed { error: err_500 } = &outcome_500.ending else {
                panic!("expected Failed for 500: {outcome_500:?}");
            };
            assert_eq!(err_500.code, error_code::RESPONSE_UNAVAILABLE.as_str());
            assert_eq!(err_500.details.get("status"), Some(&json!(500)));
        },
    );
}

fn verify_remaining_checks<C>(run: &mut JourneyRun<C>, results: &JourneyResults) {
    run.check(
        "The 429 page backs off its domain with `progress().waiting` naming `backoff`",
        |_| {
            assert!(
                results.saw_backoff,
                "progress().waiting must report backoff for {EDGE_HOST} after 429"
            );
        },
    );

    run.check(
        "The missing-field page ends `skipped` with reason `handler`, the bad Payload is refused with `payload_invalid` at enqueue, and the off-site link is answered `out_of_scope`",
        |_| {
            let outcome_missing = results
                .outcomes
                .iter()
                .find(|o| o.request.url == results.url_missing_field)
                .expect("outcome for missing-field page");
            assert_eq!(outcome_missing.ending.kind(), OutcomeKind::Skipped);
            assert!(matches!(
                outcome_missing.ending,
                Ending::Skipped {
                    reason: SkipReason::Handler,
                    ..
                }
            ));
            assert_eq!(
                results.listing_obs.bad_payload_code,
                Some(error_code::PAYLOAD_INVALID)
            );
            assert_eq!(
                results.listing_obs.offsite_reason,
                Some(NotAddedReason::OutOfScope)
            );
        },
    );

    run.check(
        "Export writes the Dataset whole to a valid path, and an unwritable Export path raises `path_not_writable` leaving no partial file",
        |_| {
            let committed_values: Vec<ProductRecord> =
                results.records.iter().map(|r| r.value.clone()).collect();
            assert_eq!(results.exported_records, committed_values);
            assert_eq!(results.unwritable_code, Some(ErrorCode::PATH_NOT_WRITABLE));
            assert_eq!(results.unwritable_retryable, Some(false));
            assert_eq!(
                results.export_dir_entries,
                vec!["products.json".to_owned(), "unwritable-dir".to_owned()]
            );
            assert_eq!(results.unwritable_dir_entries, Vec::<String>::new());
        },
    );

    run.check("The crawl of nothing reports `nothingDone`", |_| {
        assert_eq!(
            results.nothing_done,
            Some(NothingDone::NoSeedHandled {
                seeds: vec![SeedsKept {
                    reason: "unsupported_scheme".to_owned(),
                    count: 1,
                }],
            })
        );
    });
}

async fn run_crawl_step(
    setup: &mut CrawlSetup,
    proving_ground: &ProvingGround,
    env_os: BTreeMap<std::ffi::OsString, std::ffi::OsString>,
    results: &mut JourneyResults,
) -> (Foxhound, CrawlRun) {
    let listing_url = proving_ground.url(CATALOG_HOST, "/catalog/1");
    results.url_404 = proving_ground.url(CATALOG_HOST, "/products/P-9999");
    results.url_500 = proving_ground.url(STATUSES_HOST, "/errors/500");
    results.url_missing_field = proving_ground.url(CATALOG_HOST, "/catalog/2");
    let url_429 = proving_ground.url(EDGE_HOST, "/retry-after/429/seconds");
    let url_after_429 = proving_ground.url(EDGE_HOST, "/after-429");

    let foxhound = Foxhound::connect(
        ConnectOptions::default()
            .engine(EngineChoice::Daemon)
            .environment(env_os),
    )
    .await
    .expect("Foxhound connects");
    let active_run = foxhound
        .start_crawl(
            &setup.crawl,
            [
                Seed::new(
                    &listing_url,
                    &setup.listing_label,
                    ListingPayload {
                        category: "catalog".to_owned(),
                        page: 1,
                    },
                ),
                Seed::new(
                    &results.url_500,
                    &setup.product_label,
                    ProductPayload {
                        category: "catalog".to_owned(),
                        page: 1,
                    },
                ),
                Seed::new(&url_429, &setup.backoff_label, ()),
                Seed::new(&url_after_429, &setup.backoff_label, ()),
            ],
        )
        .run_id(&RunId::parse(RUN_ID).expect("valid run id"))
        .settings(settings_for(proving_ground))
        .await
        .expect("crawl starts");

    let (served, observed_backoff) = tokio::join!(setup.crawl.serve(&active_run), async {
        let mut stream = active_run.progress();
        let mut found = false;
        while let Some(step) = stream.try_next().await.expect("progress step") {
            if let Some(groups) = &step.waiting
                && let Some(group) = groups.iter().find(|g| g.reason == "backoff")
                && group
                    .domains
                    .iter()
                    .any(|d| d.domain == EDGE_HOST && d.next_admitted_at.is_some())
            {
                found = true;
            }
            if step.progress.last {
                break;
            }
        }
        found
    });

    assert_eq!(
        served.expect("crawl serves").report.lifecycle,
        Lifecycle::Finished
    );
    results.saw_backoff = observed_backoff;
    results.listing_obs = setup.obs_rx.try_recv().expect("listing observations");
    results.records = active_run
        .records(&setup.products)
        .try_collect()
        .await
        .expect("reads Dataset records");
    results.outcomes = active_run
        .outcomes()
        .try_collect()
        .await
        .expect("reads crawl outcomes");
    (foxhound, active_run)
}

#[test]
fn sdk_rust() {
    let mut run = JourneyRun::start(
        "J-166",
        "sdk-rust",
        Path::new(FOXHOUND),
        ResultDocument::journey,
    )
    .expect("J-166's sdk-rust variant starts");
    run.surface_package("goodfetch-foxhound", env!("CARGO_PKG_VERSION"));
    let runtime = real_time_runtime();
    let mut setup = build_crawl();

    let mut daemon_handle: Option<Daemon> = None;
    let mut foxhound_handle: Option<Foxhound> = None;
    let mut crawl_run: Option<CrawlRun> = None;
    let mut results = JourneyResults::default();

    run.step(
        "Crawl Proving ground catalog listing and product pages into a typed, keyed Dataset while exercising 404, 500, 429 backoff, missing-field skip, invalid Payload, off-site link and duplicate checks",
        |ctx| {
            let proving_ground = ctx.proving_ground().expect("J-166 has a Proving ground");
            let daemon = Daemon::start_program(ctx.env(), ctx.engine(), DAEMON_DEADLINE)
                .expect("Foxhound daemon starts");
            let (foxhound, active_run) = runtime.block_on(run_crawl_step(
                &mut setup,
                proving_ground,
                ctx.env().env_os(),
                &mut results,
            ));
            crawl_run = Some(active_run);
            foxhound_handle = Some(foxhound);
            daemon_handle = Some(daemon);
        },
    );

    run.step(
        "Export the Dataset to a valid file and attempt to save it to an unwritable path",
        |ctx| {
            let active_run = crawl_run.as_ref().expect("crawl run available");
            let out_dir = ctx.env().folder().join("j166-export");
            runtime.block_on(run_export_step(
                active_run,
                &setup.products,
                &out_dir,
                &mut results,
            ));
        },
    );

    run.step(
        "Run a crawl whose seed cannot be handled and read its report",
        |_ctx| {
            let foxhound = foxhound_handle.as_ref().expect("foxhound connected");
            results.nothing_done = runtime.block_on(run_nothing_step(foxhound));
        },
    );

    verify_dataset_and_status_checks(&mut run, &results);
    verify_remaining_checks(&mut run, &results);

    drop(crawl_run.take());
    if let Some(foxhound) = foxhound_handle.take() {
        let _ = runtime.block_on(foxhound.close());
    }
    drop(daemon_handle);
    run.finish()
        .expect("J-166's document is written")
        .assert_proved();
}
