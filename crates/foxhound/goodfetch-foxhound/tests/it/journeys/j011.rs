//! J-011, "Extract fields and page metadata (JSON-LD, Open Graph) from product
//! pages into Records", on the `sdk-rust`, `mcp-stdio` and `mcp-http` surfaces
//! (ADRs 0025, 0063, 0069, 0070, 0103, 0104, 0123 and 0147): drives
//! `goodfetch-foxhound` across all six `extraction/*` Proving ground tasks —
//! schema.org JSON-LD and Open Graph metadata (`extraction/1`), hidden JSON API
//! loaded by script (`extraction/2`), churning class names (`extraction/3`),
//! six layout variants (`extraction/4`), a 2,000-product huge page
//! (`extraction/5`), and locale-formatted regional prices (`extraction/6`) —
//! and verifies every task's Records with the oracle.

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use futures_util::TryStreamExt as _;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::tls::{CertificateExceptions, SharedTrust, Trust};
use goodfetch_foxhound::settings::{
    Settings, crawl as crawl_settings, egress, fetch, network, politeness,
};
use goodfetch_foxhound::{
    ConnectOptions, Crawl, CrawlContext, CrawlRequestOutcome, Dataset, EngineChoice, FieldLocator,
    FieldMatch, FieldTransform, Foxhound, ListField, OutcomeKind, PageField, RowsField, RunId,
    Seed, ValueField,
};
use goodfetch_protocol::foxhound::crawl::{CODE_FREE_DATASET, CODE_FREE_LABEL};
use goodfetch_protocol::page::route::UrlMatcher;
use goodfetch_protocol::page::{Asked, FormatsRequest};
use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_protocol::run::Lifecycle;
use goodfetch_test_support::{
    BROWSERS_PATH_VARIABLE, JourneyRun, Process, ProvingGround, StrictStdout, TestEnv,
    cli as command_line, real_time_runtime,
};
use rmcp::ServiceExt as _;
use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_util::task::TaskTracker;

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct MetadataProduct {
    id: String,
    name: String,
    price: String,
    currency: String,
    brand: String,
    gtin: String,
    rating: String,
    description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct BasicProduct {
    id: String,
    name: String,
    price: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RegionalProduct {
    id: String,
    language: String,
    currency: String,
    price: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsonLdProduct {
    sku: String,
    name: String,
    gtin13: String,
    brand: JsonLdBrand,
    aggregate_rating: JsonLdRating,
    offers: JsonLdOffers,
}

#[derive(Debug, Deserialize)]
struct JsonLdBrand {
    name: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsonLdRating {
    rating_value: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsonLdOffers {
    price: String,
    price_currency: String,
}

#[derive(Debug, Deserialize)]
struct HiddenApiPage {
    products: Vec<BasicProduct>,
    next: Option<String>,
}

fn resolve_map(proving_ground: &ProvingGround) -> BTreeMap<String, Vec<String>> {
    proving_ground
        .description()
        .resolve
        .iter()
        .map(|(host, address)| (host.clone(), vec![address.clone()]))
        .collect()
}

fn http_settings(proving_ground: &ProvingGround) -> Settings {
    let resolve = resolve_map(proving_ground);
    let hosts: Vec<String> = resolve.keys().cloned().collect();
    Settings::new()
        .set(network::RESOLVE, resolve)
        .set(egress::PRIVATE_RANGES, hosts)
        .set(fetch::TIER, fetch::Tier::Http)
        .set(politeness::domain::DELAY, Some(Duration::ZERO))
        .set(politeness::domain::CONCURRENCY, 4)
        .set(crawl_settings::handler::CONCURRENCY, 4)
        .set(crawl_settings::retry::MAX, 0)
}

fn browser_api_settings(proving_ground: &ProvingGround) -> Settings {
    let resolve = resolve_map(proving_ground);
    let hosts: Vec<String> = resolve.keys().cloned().collect();
    Settings::new()
        .set(network::RESOLVE, resolve)
        .set(egress::PRIVATE_RANGES, hosts)
        .set(fetch::TIER, fetch::Tier::Browser)
        .set(
            fetch::kept_responses::URLS,
            vec!["**/api/products/*".into()],
        )
        .set(politeness::domain::DELAY, Some(Duration::ZERO))
        .set(politeness::domain::CONCURRENCY, 1)
        .set(crawl_settings::handler::CONCURRENCY, 1)
        .set(crawl_settings::retry::MAX, 0)
}

fn css(selector: &str) -> FieldLocator {
    FieldLocator::Css {
        selector: selector.to_owned(),
    }
}

fn xpath(selector: &str) -> FieldLocator {
    FieldLocator::Xpath {
        selector: selector.to_owned(),
    }
}

fn value_field(locator: FieldLocator) -> ValueField {
    ValueField {
        locator,
        fallbacks: Vec::new(),
        attribute: None,
        matched: None,
        transform: FieldTransform::Text,
    }
}

fn regex_match(pattern: &str) -> FieldMatch {
    FieldMatch {
        pattern: pattern.to_owned(),
        group: 1,
    }
}

fn require_string(values: &serde_json::Map<String, Value>, field: &str) -> Result<String, String> {
    match values.get(field).and_then(Value::as_str) {
        Some(value) if !value.is_empty() => Ok(value.to_owned()),
        other => Err(format!(
            "expected non-empty string field `{field}`, got {other:?}"
        )),
    }
}

fn string_list(
    values: &serde_json::Map<String, Value>,
    field: &str,
) -> Result<Vec<String>, String> {
    let Some(items) = values.get(field).and_then(Value::as_array) else {
        return Err(format!(
            "expected array field `{field}`, got {:?}",
            values.get(field)
        ));
    };
    Ok(items
        .iter()
        .filter_map(Value::as_str)
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect())
}

fn currency_decimals(currency: &str) -> usize {
    match currency {
        "JPY" => 0,
        _ => 2,
    }
}

/// Formats a JSON number returned by `FieldTransform::Number` into a plain
/// decimal string with the currency's fixed minor-unit digits, avoiding
/// binary floating-point rounding drift.
fn format_plain_decimal(value: &Value, decimals: usize) -> Result<String, String> {
    let Some(number) = value.as_number() else {
        return Err(format!("expected JSON number for price, got {value}"));
    };
    let raw = number.to_string();
    let (whole, frac) = raw.split_once('.').unwrap_or((raw.as_str(), ""));
    if decimals == 0 {
        return Ok(whole.to_owned());
    }
    let mut padded = String::with_capacity(decimals);
    for ch in frac.chars().take(decimals) {
        padded.push(ch);
    }
    while padded.len() < decimals {
        padded.push('0');
    }
    Ok(format!("{whole}.{padded}"))
}

fn first_path_segment(url: &str) -> Option<&str> {
    let after_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    let path = after_scheme
        .split_once('/')
        .map(|(_, path)| path)
        .unwrap_or_default();
    let path = path.split(['?', '#']).next().unwrap_or(path);
    path.split('/').find(|segment| !segment.is_empty())
}

async fn run_and_collect<T>(
    foxhound: &Foxhound,
    crawl: &Crawl<'_>,
    dataset: &Dataset<T>,
    run_id: &str,
    seeds: impl IntoIterator<Item = Seed>,
    settings: Settings,
) -> Vec<T>
where
    T: DeserializeOwned + Send + Sync + 'static,
{
    let started = foxhound
        .start_crawl(crawl, seeds)
        .run_id(&RunId::parse(run_id).unwrap())
        .settings(settings)
        .await
        .unwrap();
    let report = crawl.serve(&started).await.unwrap();
    assert_eq!(report.report.lifecycle, Lifecycle::Finished, "{report:?}");

    let outcomes: Vec<CrawlRequestOutcome> = started.outcomes().try_collect().await.unwrap();
    let failed: Vec<&CrawlRequestOutcome> = outcomes
        .iter()
        .filter(|outcome| {
            outcome.ending.kind() != OutcomeKind::Succeeded || !outcome.errors.is_empty()
        })
        .collect();
    assert!(
        failed.is_empty(),
        "unexpected failed outcomes in {run_id}: {failed:?}"
    );

    started
        .records(dataset)
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .into_iter()
        .map(|record| record.value)
        .collect()
}

async fn crawl_metadata_products(
    foxhound: &Foxhound,
    proving_ground: &ProvingGround,
) -> Vec<MetadataProduct> {
    let start = proving_ground.start_url("extraction/1").unwrap();
    let mut crawl = Crawl::new();
    let index_label = crawl.label::<()>("index").unwrap();
    let product_label = crawl.label::<()>("product").unwrap();
    let products = crawl
        .dataset::<MetadataProduct>("metadata-products")
        .unwrap();

    let product_for_index = product_label.clone();
    crawl
        .handle(&index_label, move |ctx: CrawlContext<()>| {
            let product_for_index = product_for_index.clone();
            async move {
                let links = ctx.page()?.locator("ul.products a");
                ctx.enqueue_links(&links, &product_for_index, ()).await?;
                Ok(())
            }
        })
        .unwrap();

    let products_handle = products.clone();
    crawl
        .handle(&product_label, move |ctx: CrawlContext<()>| {
            let products_handle = products_handle.clone();
            async move {
                let mut id_field = value_field(css("article.product"));
                id_field.matched = Some(regex_match(r"SKU:\s*(X-\d+)"));
                let mut price_field = value_field(css("article.product"));
                price_field.matched = Some(regex_match(r"Price:\s*\$([0-9]+\.[0-9]{2})"));
                let fields = BTreeMap::from([
                    ("id".to_owned(), PageField::Value(id_field)),
                    (
                        "name".to_owned(),
                        PageField::Value(value_field(css("article.product h1"))),
                    ),
                    ("price".to_owned(), PageField::Value(price_field)),
                ]);
                let read = ctx.page()?.read(fields).await?;
                let text_id = require_string(&read.values, "id")?;
                let text_name = require_string(&read.values, "name")?;
                let text_price = require_string(&read.values, "price")?;

                let formats = ctx
                    .page()?
                    .formats(FormatsRequest {
                        metadata: Some(Asked),
                        ..Default::default()
                    })
                    .await?
                    .into_inner();
                let metadata = formats
                    .metadata
                    .ok_or("page.formats(metadata) returned no metadata")?;
                let raw_ld = metadata
                    .json_ld
                    .first()
                    .ok_or("product page returned no JSON-LD block")?;
                let ld: JsonLdProduct = serde_json::from_value(raw_ld.clone())?;
                let og_title = metadata
                    .open_graph
                    .iter()
                    .find(|tag| tag.property == "og:title")
                    .map(|tag| tag.content.as_str());
                let og_description = metadata
                    .open_graph
                    .iter()
                    .find(|tag| tag.property == "og:description")
                    .map(|tag| tag.content.clone())
                    .filter(|desc| !desc.is_empty())
                    .ok_or("missing og:description metadata")?;

                assert_eq!(text_id, ld.sku);
                assert_eq!(text_name, ld.name);
                assert_eq!(text_price, ld.offers.price);
                assert_eq!(og_title, Some(text_name.as_str()));

                ctx.push(
                    &products_handle,
                    &MetadataProduct {
                        id: text_id,
                        name: text_name,
                        price: text_price,
                        currency: ld.offers.price_currency,
                        brand: ld.brand.name,
                        gtin: ld.gtin13,
                        rating: ld.aggregate_rating.rating_value,
                        description: og_description,
                    },
                )
                .await?;
                Ok(())
            }
        })
        .unwrap();

    run_and_collect(
        foxhound,
        &crawl,
        &products,
        "j011-extraction-1",
        [Seed::new(&start, &index_label, ())],
        http_settings(proving_ground),
    )
    .await
}

async fn crawl_hidden_api_products(
    foxhound: &Foxhound,
    proving_ground: &ProvingGround,
) -> Vec<BasicProduct> {
    let start = proving_ground.start_url("extraction/2").unwrap();
    let mut crawl = Crawl::new();
    let shop_label = crawl.label::<()>("shop").unwrap();
    let products = crawl
        .dataset::<BasicProduct>("hidden-api-products")
        .unwrap();

    let products_handle = products.clone();
    crawl
        .handle(&shop_label, move |ctx: CrawlContext<()>| {
            let products_handle = products_handle.clone();
            async move {
                let mut next_path = Some("/api/products/1".to_owned());
                while let Some(path) = next_path {
                    let response = ctx
                        .kept_response(UrlMatcher::Glob {
                            pattern: format!("**{path}"),
                        })
                        .timeout(Duration::from_secs(15))
                        .await?;
                    let page: HiddenApiPage = response.json().await?;
                    for product in &page.products {
                        ctx.push(&products_handle, product).await?;
                    }
                    next_path = page.next;
                }
                Ok(())
            }
        })
        .unwrap();

    run_and_collect(
        foxhound,
        &crawl,
        &products,
        "j011-extraction-2",
        [Seed::new(&start, &shop_label, ())],
        browser_api_settings(proving_ground),
    )
    .await
}

async fn crawl_churn_products(
    foxhound: &Foxhound,
    proving_ground: &ProvingGround,
) -> Vec<BasicProduct> {
    let start = proving_ground.start_url("extraction/3").unwrap();
    let mut crawl = Crawl::new();
    let index_label = crawl.label::<()>("index").unwrap();
    let product_label = crawl.label::<()>("product").unwrap();
    let products = crawl.dataset::<BasicProduct>("churn-products").unwrap();

    let product_for_index = product_label.clone();
    crawl
        .handle(&index_label, move |ctx: CrawlContext<()>| {
            let product_for_index = product_for_index.clone();
            async move {
                let links = ctx.page()?.locator("main a[href^='/churn/']");
                ctx.enqueue_links(&links, &product_for_index, ()).await?;
                Ok(())
            }
        })
        .unwrap();

    let products_handle = products.clone();
    crawl
        .handle(&product_label, move |ctx: CrawlContext<()>| {
            let products_handle = products_handle.clone();
            async move {
                let mut price_field =
                    value_field(xpath("//div[span[1][normalize-space()='Price']]/span[2]"));
                price_field.matched = Some(regex_match(r"\$([0-9]+\.[0-9]{2})"));
                let fields = BTreeMap::from([
                    (
                        "name".to_owned(),
                        PageField::Value(value_field(css("main h2"))),
                    ),
                    (
                        "id".to_owned(),
                        PageField::Value(value_field(xpath(
                            "//div[span[1][normalize-space()='SKU']]/span[2]",
                        ))),
                    ),
                    ("price".to_owned(), PageField::Value(price_field)),
                ]);
                let read = ctx.page()?.read(fields).await?;
                ctx.push(
                    &products_handle,
                    &BasicProduct {
                        id: require_string(&read.values, "id")?,
                        name: require_string(&read.values, "name")?,
                        price: require_string(&read.values, "price")?,
                    },
                )
                .await?;
                Ok(())
            }
        })
        .unwrap();

    run_and_collect(
        foxhound,
        &crawl,
        &products,
        "j011-extraction-3",
        [Seed::new(&start, &index_label, ())],
        http_settings(proving_ground),
    )
    .await
}

async fn crawl_variant_products(
    foxhound: &Foxhound,
    proving_ground: &ProvingGround,
) -> Vec<BasicProduct> {
    let start = proving_ground.start_url("extraction/4").unwrap();
    let mut crawl = Crawl::new();
    let index_label = crawl.label::<()>("index").unwrap();
    let product_label = crawl.label::<()>("product").unwrap();
    let products = crawl.dataset::<BasicProduct>("variant-products").unwrap();

    let product_for_index = product_label.clone();
    crawl
        .handle(&index_label, move |ctx: CrawlContext<()>| {
            let product_for_index = product_for_index.clone();
            async move {
                let links = ctx.page()?.locator("ul.products a");
                ctx.enqueue_links(&links, &product_for_index, ()).await?;
                Ok(())
            }
        })
        .unwrap();

    let products_handle = products.clone();
    crawl
        .handle(&product_label, move |ctx: CrawlContext<()>| {
            let products_handle = products_handle.clone();
            async move {
                let name_field = ValueField {
                    locator: css("main h1"),
                    fallbacks: vec![
                        css("main h2"),
                        xpath("//tr[th[normalize-space()='Name']]/td"),
                        xpath("//dt[normalize-space()='Name']/following-sibling::dd[1]"),
                    ],
                    attribute: None,
                    matched: None,
                    transform: FieldTransform::Text,
                };
                let id_field = ValueField {
                    locator: xpath("//tr[th[normalize-space()='SKU']]/td"),
                    fallbacks: vec![
                        xpath("//dt[normalize-space()='SKU']/following-sibling::dd[1]"),
                        xpath("//p[starts-with(normalize-space(), 'SKU:')]"),
                    ],
                    attribute: None,
                    matched: Some(regex_match(r"(X-\d+)")),
                    transform: FieldTransform::Text,
                };
                let price_field = ValueField {
                    locator: xpath("//tr[th[normalize-space()='Price']]/td"),
                    fallbacks: vec![
                        xpath("//dt[normalize-space()='Price']/following-sibling::dd[1]"),
                        xpath("//p[starts-with(normalize-space(), 'Price:')]"),
                    ],
                    attribute: None,
                    matched: Some(regex_match(r"\$([0-9]+\.[0-9]{2})")),
                    transform: FieldTransform::Text,
                };
                let fields = BTreeMap::from([
                    ("name".to_owned(), PageField::Value(name_field)),
                    ("id".to_owned(), PageField::Value(id_field)),
                    ("price".to_owned(), PageField::Value(price_field)),
                ]);
                let read = ctx.page()?.read(fields).await?;
                ctx.push(
                    &products_handle,
                    &BasicProduct {
                        id: require_string(&read.values, "id")?,
                        name: require_string(&read.values, "name")?,
                        price: require_string(&read.values, "price")?,
                    },
                )
                .await?;
                Ok(())
            }
        })
        .unwrap();

    run_and_collect(
        foxhound,
        &crawl,
        &products,
        "j011-extraction-4",
        [Seed::new(&start, &index_label, ())],
        http_settings(proving_ground),
    )
    .await
}

async fn crawl_huge_page(foxhound: &Foxhound, proving_ground: &ProvingGround) -> Vec<BasicProduct> {
    let start = proving_ground.start_url("extraction/5").unwrap();
    let mut crawl = Crawl::new();
    let huge_label = crawl.label::<()>("huge").unwrap();
    let products = crawl.dataset::<BasicProduct>("huge-products").unwrap();

    let products_handle = products.clone();
    crawl
        .handle(&huge_label, move |ctx: CrawlContext<()>| {
            let products_handle = products_handle.clone();
            async move {
                let mut id_field = value_field(xpath("."));
                id_field.attribute = Some("data-id".to_owned());
                let mut price_field = value_field(css("td.price"));
                price_field.matched = Some(regex_match(r"\$([0-9]+\.[0-9]{2})"));
                let rows_field = RowsField {
                    rows: css("table.products tr.product"),
                    fields: BTreeMap::from([
                        ("id".to_owned(), id_field),
                        ("name".to_owned(), value_field(css("td.name"))),
                        ("price".to_owned(), price_field),
                    ]),
                };
                let read = ctx
                    .page()?
                    .read(BTreeMap::from([(
                        "products".to_owned(),
                        PageField::Rows(rows_field),
                    )]))
                    .await?;
                let rows: Vec<BasicProduct> = serde_json::from_value(
                    read.values
                        .get("products")
                        .cloned()
                        .ok_or("missing `products` rows field")?,
                )?;
                for product in &rows {
                    ctx.push(&products_handle, product).await?;
                }
                Ok(())
            }
        })
        .unwrap();

    run_and_collect(
        foxhound,
        &crawl,
        &products,
        "j011-extraction-5",
        [Seed::new(&start, &huge_label, ())],
        http_settings(proving_ground),
    )
    .await
}

async fn crawl_regional_pages(
    foxhound: &Foxhound,
    proving_ground: &ProvingGround,
) -> Vec<RegionalProduct> {
    let start = proving_ground.start_url("extraction/6").unwrap();
    let mut crawl = Crawl::new();
    let regional_label = crawl.label::<()>("regional").unwrap();
    let products = crawl
        .dataset::<RegionalProduct>("regional-products")
        .unwrap();

    let label_for_handler = regional_label.clone();
    let products_handle = products.clone();
    crawl
        .handle(&regional_label, move |ctx: CrawlContext<()>| {
            let label_for_handler = label_for_handler.clone();
            let products_handle = products_handle.clone();
            async move {
                let formats = ctx
                    .page()?
                    .formats(FormatsRequest {
                        metadata: Some(Asked),
                        ..Default::default()
                    })
                    .await?
                    .into_inner();
                let language = formats
                    .metadata
                    .and_then(|meta| meta.lang)
                    .filter(|lang| !lang.is_empty())
                    .ok_or_else(|| format!("missing html lang attribute on {}", ctx.url()))?;

                let mut alternates_field = value_field(css("link[rel='alternate'][href]"));
                alternates_field.attribute = Some("href".to_owned());
                let mut currency_field = value_field(css("meta[itemprop='priceCurrency']"));
                currency_field.attribute = Some("content".to_owned());
                let mut price_field = value_field(css("span.price"));
                price_field.transform = FieldTransform::Number {
                    locale: language.clone(),
                };
                let fields = BTreeMap::from([
                    (
                        "alternates".to_owned(),
                        PageField::List(ListField {
                            list: alternates_field,
                        }),
                    ),
                    ("currency".to_owned(), PageField::Value(currency_field)),
                    ("price".to_owned(), PageField::Value(price_field)),
                ]);
                let read = ctx.page()?.read(fields).await?;
                for alternate_url in string_list(&read.values, "alternates")? {
                    ctx.enqueue(alternate_url, &label_for_handler, ()).await?;
                }

                let region_id = first_path_segment(ctx.url())
                    .ok_or_else(|| format!("regional URL had no region segment: {}", ctx.url()))?
                    .to_owned();
                let currency = require_string(&read.values, "currency")?;
                let raw_price = read
                    .values
                    .get("price")
                    .ok_or("missing parsed regional price")?;
                let price = format_plain_decimal(raw_price, currency_decimals(&currency))?;

                ctx.push(
                    &products_handle,
                    &RegionalProduct {
                        id: region_id,
                        language,
                        currency,
                        price,
                    },
                )
                .await?;
                Ok(())
            }
        })
        .unwrap();

    run_and_collect(
        foxhound,
        &crawl,
        &products,
        "j011-extraction-6",
        [Seed::new(&start, &regional_label, ())],
        http_settings(proving_ground),
    )
    .await
}

/// Covers: `row:CO-14`, `row:CO-19`, `row:data-extraction-quality`
#[test]
fn sdk_rust() {
    let mut run = JourneyRun::start(
        "J-011",
        "sdk-rust",
        Path::new(FOXHOUND),
        ResultDocument::journey,
    )
    .expect("J-011's sdk-rust variant starts");
    run.surface_package("goodfetch-foxhound", env!("CARGO_PKG_VERSION"));
    run.env()
        .user_configuration("daemon.idle_timeout = 60000\n");
    let cache = run
        .installed_browser_cache()
        .expect("Chrome for Testing is installed");
    let browsers_path = cache.to_string_lossy().into_owned();
    let runtime = real_time_runtime();

    let started_daemon = run
        .cli()
        .env(BROWSERS_PATH_VARIABLE, &browsers_path)
        .args(["daemon", "start", "--json"])
        .run()
        .expect("J-011's Foxhound Daemon starts");
    assert_eq!(started_daemon.exit, Some(0), "{started_daemon:?}");

    let options = ConnectOptions::default()
        .engine(EngineChoice::Daemon)
        .environment(run.env().env_os());
    let foxhound = runtime
        .block_on(Foxhound::connect(options))
        .expect("J-011 connects to Foxhound Daemon");

    let mut metadata_records: Vec<MetadataProduct> = Vec::new();
    let mut hidden_api_records: Vec<BasicProduct> = Vec::new();
    let mut churn_records: Vec<BasicProduct> = Vec::new();
    let mut variant_records: Vec<BasicProduct> = Vec::new();
    let mut huge_records: Vec<BasicProduct> = Vec::new();
    let mut regional_records: Vec<RegionalProduct> = Vec::new();

    let body = catch_unwind(AssertUnwindSafe(|| {
        run.step(
            "Crawl the product pages, extracting each product's fields from its text, its JSON-LD and its Open Graph metadata",
            |run| {
                let proving_ground = run.proving_ground().expect("J-011 has a Proving ground");
                metadata_records =
                    runtime.block_on(crawl_metadata_products(&foxhound, proving_ground));
            },
        );
        run.step(
            "Extract the products the shop's script loads from its API",
            |run| {
                let proving_ground = run.proving_ground().expect("J-011 has a Proving ground");
                hidden_api_records =
                    runtime.block_on(crawl_hidden_api_products(&foxhound, proving_ground));
            },
        );
        run.step(
            "Crawl the product pages whose class names churn, and those whose layout changes, extracting the same fields from each",
            |run| {
                let proving_ground = run.proving_ground().expect("J-011 has a Proving ground");
                churn_records = runtime.block_on(crawl_churn_products(&foxhound, proving_ground));
                variant_records =
                    runtime.block_on(crawl_variant_products(&foxhound, proving_ground));
            },
        );
        run.step("Extract every product of the huge page", |run| {
            let proving_ground = run.proving_ground().expect("J-011 has a Proving ground");
            huge_records = runtime.block_on(crawl_huge_page(&foxhound, proving_ground));
        });
        run.step(
            "Crawl the product's regional pages, extracting each region's price as a plain decimal",
            |run| {
                let proving_ground = run.proving_ground().expect("J-011 has a Proving ground");
                regional_records =
                    runtime.block_on(crawl_regional_pages(&foxhound, proving_ground));
            },
        );

        run.expect_task(
            "The oracle verifies the Records of the pages with metadata",
            &json!({ "status": "success", "records": metadata_records }),
        );
        run.expect_task(
            "The oracle verifies the Records of the products the hidden API serves",
            &json!({ "status": "success", "records": hidden_api_records }),
        );
        run.expect_task(
            "The oracle verifies the Records of the pages whose class names churn",
            &json!({ "status": "success", "records": churn_records }),
        );
        run.expect_task(
            "The oracle verifies the Records of the pages whose layout changes",
            &json!({ "status": "success", "records": variant_records }),
        );
        run.expect_task(
            "The oracle verifies the Records of the huge page",
            &json!({ "status": "success", "records": huge_records }),
        );
        run.expect_task(
            "The oracle verifies the Records of the regional pages",
            &json!({ "status": "success", "records": regional_records }),
        );
    }));

    let _ = runtime.block_on(foxhound.close());
    let _ = command_line(run.env(), FOXHOUND)
        .args(["daemon", "stop"])
        .run();

    if let Err(payload) = body {
        resume_unwind(payload);
    }

    run.finish()
        .expect("J-011's sdk-rust document is written")
        .assert_proved();
}

#[derive(Clone, Copy, Debug)]
enum McpTransport {
    Stdio,
    Http,
}

impl McpTransport {
    fn surface(self) -> &'static str {
        match self {
            Self::Stdio => "mcp-stdio",
            Self::Http => "mcp-http",
        }
    }
}

/// Ensures a spawned MCP child process is stopped and reaped on unwind or
/// early error so `TestEnv::drop` never observes leaked child processes.
struct ReapOnDrop(Option<Process>);

impl ReapOnDrop {
    fn new(process: Process) -> Self {
        Self(Some(process))
    }

    fn as_process(&self) -> &Process {
        self.0.as_ref().expect("process still owned")
    }

    fn into_inner(mut self) -> Process {
        self.0.take().expect("process still owned")
    }
}

impl Drop for ReapOnDrop {
    fn drop(&mut self) {
        if let Some(process) = self.0.take() {
            let _ = process.interrupt_and_wait(Duration::from_secs(2));
        }
    }
}

enum McpChild {
    Stdio {
        process: ReapOnDrop,
        tasks: TaskTracker,
        strict_error: Arc<goodfetch_engine::sync::Mutex<Option<String>>>,
    },
    Http {
        process: ReapOnDrop,
        stdout_reader: BufReader<std::process::ChildStdout>,
    },
}

struct McpSession {
    client: Option<RunningService<RoleClient, ()>>,
    child: Option<McpChild>,
}

impl McpSession {
    fn start(
        transport: McpTransport,
        env: &TestEnv,
        engine: &Path,
        browsers_path: &str,
        runtime: &tokio::runtime::Runtime,
    ) -> Self {
        let (client, child) = match transport {
            McpTransport::Stdio => runtime.block_on(start_mcp_stdio(env, engine, browsers_path)),
            McpTransport::Http => start_mcp_http(env, engine, browsers_path, runtime),
        };
        let peer_info = client
            .peer_info()
            .expect("MCP initialize reports peer info");
        let server_info = peer_info
            .server_info
            .as_ref()
            .expect("MCP initialize reports serverInfo");
        assert_eq!(server_info.name, "goodfetch-foxhound");
        assert_eq!(server_info.version, env!("CARGO_PKG_VERSION"));
        assert!(
            peer_info
                .instructions
                .as_deref()
                .is_some_and(|instructions| instructions.contains("`crawl`")),
            "default Foxhound MCP profile must be `crawl`: {peer_info:?}"
        );
        Self {
            client: Some(client),
            child: Some(child),
        }
    }

    fn client(&self) -> &RunningService<RoleClient, ()> {
        self.client.as_ref().expect("MCP client open")
    }

    fn stop(mut self, runtime: &tokio::runtime::Runtime) -> Result<(), String> {
        let client = self.client.take();
        let child = self.child.take();
        runtime.block_on(async move {
            if let Some(client) = client {
                let _ = client.cancel().await;
            }
            match child {
                Some(McpChild::Stdio {
                    process,
                    tasks,
                    strict_error,
                }) => {
                    let process = process.into_inner();
                    if tokio::time::timeout(Duration::from_secs(5), tasks.wait())
                        .await
                        .is_err()
                    {
                        let _ = process.interrupt_and_wait(Duration::from_secs(2));
                        let _ = tokio::time::timeout(Duration::from_secs(3), tasks.wait()).await;
                    } else if !matches!(process.wait_within(Duration::from_secs(3)), Ok(Some(_))) {
                        let _ = process.stop();
                    }
                    if let Some(err) = strict_error.lock().take() {
                        return Err(format!("MCP stdio StrictStdout violation: {err}"));
                    }
                    Ok(())
                }
                Some(McpChild::Http {
                    process,
                    mut stdout_reader,
                }) => {
                    let process = process.into_inner();
                    let _ = process.interrupt_and_wait(Duration::from_secs(3));
                    let mut trailing = String::new();
                    let _ = stdout_reader.read_to_string(&mut trailing);
                    if !trailing.is_empty() {
                        return Err(format!(
                            "unexpected trailing bytes on MCP HTTP stdout: {trailing:?}"
                        ));
                    }
                    Ok(())
                }
                None => Ok(()),
            }
        })
    }
}

async fn start_mcp_stdio(
    env: &TestEnv,
    engine: &Path,
    browsers_path: &str,
) -> (RunningService<RoleClient, ()>, McpChild) {
    let mut cmd = env.process_command(engine);
    cmd.env(BROWSERS_PATH_VARIABLE, browsers_path)
        .args(["mcp", "--attached"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let process = ReapOnDrop::new(env.spawn(&mut cmd).expect("spawn goodfetch-foxhound mcp"));
    let mut strict = StrictStdout::of(process.as_process())
        .expect("MCP stdio stdout and stderr are piped")
        .within(Duration::from_secs(60));
    let mut child_stdin = process
        .as_process()
        .child()
        .stdin
        .take()
        .expect("MCP stdio stdin piped");

    let (client_read, mut proxy_write) = tokio::io::duplex(256 * 1024);
    let (mut proxy_read, client_write) = tokio::io::duplex(256 * 1024);
    #[expect(
        clippy::disallowed_methods,
        reason = "test harness channel collecting finite observations"
    )]
    let (line_tx, mut line_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let (stdin_tx, stdin_rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let strict_error: Arc<goodfetch_engine::sync::Mutex<Option<String>>> =
        Arc::new(goodfetch_engine::sync::Mutex::new(None));
    let strict_error_reader = Arc::clone(&strict_error);

    let tasks = TaskTracker::new();
    tasks.spawn_blocking(move || {
        loop {
            if strict.is_quiet_for(Duration::from_millis(250)) {
                continue;
            }
            match strict.try_next() {
                Ok(Some(value)) => {
                    let mut line = serde_json::to_string(&value)
                        .expect("StrictStdout JSON-RPC value serializes");
                    line.push('\n');
                    let _ = line_tx.send(line);
                }
                Ok(None) => break,
                Err(err) => {
                    *strict_error_reader.lock() = Some(err.to_string());
                    break;
                }
            }
        }
    });
    tasks.spawn(async move {
        while let Some(line) = line_rx.recv().await {
            if proxy_write.write_all(line.as_bytes()).await.is_err() {
                break;
            }
        }
    });
    tasks.spawn(async move {
        let mut buf = [0_u8; 8192];
        loop {
            match proxy_read.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if stdin_tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    tasks.spawn_blocking(move || {
        while let Ok(chunk) = stdin_rx.recv() {
            if child_stdin.write_all(&chunk).is_err() || child_stdin.flush().is_err() {
                break;
            }
        }
    });
    tasks.close();

    match ().serve((client_read, client_write)).await {
        Ok(client) => (
            client,
            McpChild::Stdio {
                process,
                tasks,
                strict_error,
            },
        ),
        Err(serve_err) => {
            let process = process.into_inner();
            let _ = process.interrupt_and_wait(Duration::from_secs(2));
            let _ = tokio::time::timeout(Duration::from_secs(5), tasks.wait()).await;
            if let Some(strict_msg) = strict_error.lock().take() {
                panic!(
                    "MCP stdio StrictStdout violation during initialize ({serve_err}): {strict_msg}"
                );
            }
            panic!("rmcp stdio client initialized: {serve_err}");
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "Journey test spawns the shipped MCP HTTP server and connects with a loopback Streamable HTTP client"
)]
fn start_mcp_http(
    env: &TestEnv,
    engine: &Path,
    browsers_path: &str,
    runtime: &tokio::runtime::Runtime,
) -> (RunningService<RoleClient, ()>, McpChild) {
    let mut cmd = env.process_command(engine);
    cmd.env(BROWSERS_PATH_VARIABLE, browsers_path)
        .args(["mcp", "--http", "127.0.0.1:0", "--attached"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let process = ReapOnDrop::new(env.spawn(&mut cmd).unwrap());
    let mut stdout_reader = BufReader::new(process.as_process().child().stdout.take().unwrap());
    let mut first_line = String::new();
    let read = stdout_reader.read_line(&mut first_line).unwrap();
    assert!(read > 0, "mcp --http must print startup record on stdout");
    let startup: Value = serde_json::from_str(first_line.trim()).unwrap_or_else(|err| {
        panic!("invalid MCP HTTP startup JSON ({err}): {first_line:?}");
    });
    let url = startup["address"].as_str().expect("address").to_owned();
    let token = startup["token"].as_str().expect("token").to_owned();
    assert!(
        url.starts_with("http://127.0.0.1:") && url.ends_with("/mcp"),
        "unexpected MCP HTTP address: {url}"
    );
    assert!(
        !token.is_empty(),
        "MCP HTTP startup token must be non-empty"
    );

    let client = runtime.block_on(async {
        let tls = SharedTrust::new(
            Trust::default(),
            CertificateExceptions::default(),
            Clock::system(),
        )
        .client_config(None);
        let http = reqwest::Client::builder()
            .tls_backend_preconfigured(tls)
            .no_proxy()
            .timeout(Duration::from_secs(60))
            .build()
            .unwrap();
        let transport = StreamableHttpClientTransport::with_client(
            http,
            StreamableHttpClientTransportConfig::with_uri(url).auth_header(token),
        );
        ().serve(transport)
            .await
            .expect("rmcp Streamable HTTP client initialized")
    });
    (
        client,
        McpChild::Http {
            process,
            stdout_reader,
        },
    )
}

async fn mcp_call_tool(
    client: &RunningService<RoleClient, ()>,
    name: &'static str,
    arguments: Value,
) -> CallToolResult {
    let args = arguments.as_object().cloned().unwrap_or_else(Map::new);
    let result = client
        .call_tool(CallToolRequestParams::new(name).with_arguments(args))
        .await
        .unwrap_or_else(|err| panic!("MCP tool `{name}` call failed: {err}"));
    assert_ne!(
        result.is_error,
        Some(true),
        "MCP tool `{name}` returned error: {result:?}"
    );
    result
}

async fn mcp_call_structured(
    client: &RunningService<RoleClient, ()>,
    name: &'static str,
    arguments: Value,
) -> Value {
    let reply = mcp_call_tool(client, name, arguments).await;
    reply
        .structured_content
        .unwrap_or_else(|| panic!("MCP tool `{name}` returned no structuredContent"))
}

async fn mcp_read_all_records(
    client: &RunningService<RoleClient, ()>,
    run_id: &str,
    dataset: &str,
) -> Vec<Value> {
    let mut records = Vec::new();
    let mut after: Option<u64> = None;
    loop {
        let mut args = json!({ "run_id": run_id, "dataset": dataset });
        if let Some(cursor) = after {
            args["after"] = json!(cursor);
        }
        let payload = mcp_call_structured(client, "run_records", args).await;
        let page = payload["records"]
            .as_array()
            .expect("run_records structuredContent.records");
        records.extend(page.iter().cloned());
        if payload.get("truncated").and_then(Value::as_bool) == Some(true) {
            let last = payload["last"]
                .as_u64()
                .expect("truncated run_records includes last");
            assert!(
                after.is_none_or(|prev| last > prev),
                "run_records cursor did not advance: {payload}"
            );
            after = Some(last);
        } else {
            break;
        }
    }
    records
}

async fn mcp_read_all_outcomes(
    client: &RunningService<RoleClient, ()>,
    run_id: &str,
) -> Vec<Value> {
    let mut outcomes = Vec::new();
    let mut after: Option<u64> = None;
    loop {
        let mut args = json!({ "run_id": run_id });
        if let Some(cursor) = after {
            args["after"] = json!(cursor);
        }
        let payload = mcp_call_structured(client, "run_outcomes", args).await;
        let page = payload["outcomes"]
            .as_array()
            .expect("run_outcomes structuredContent.outcomes");
        outcomes.extend(page.iter().cloned());
        if payload["ended"].as_bool() == Some(true) {
            break;
        }
        let next = payload["next"]
            .as_u64()
            .expect("run_outcomes includes next cursor");
        after = Some(next);
    }
    outcomes
}

async fn mcp_run_crawl_and_collect(
    client: &RunningService<RoleClient, ()>,
    run_id: &str,
    dataset: &str,
    start_args: Value,
) -> (Vec<Value>, Vec<Value>) {
    let started = mcp_call_structured(client, "crawl_start", start_args).await;
    assert_eq!(started["run_id"].as_str(), Some(run_id), "{started}");

    let finished = mcp_call_structured(client, "run_finish", json!({ "run_id": run_id })).await;
    assert_eq!(
        finished["lifecycle"].as_str(),
        Some("finished"),
        "crawl `{run_id}` did not finish cleanly: {finished}"
    );

    let outcomes = mcp_read_all_outcomes(client, run_id).await;
    let failed: Vec<&Value> = outcomes
        .iter()
        .filter(|outcome| {
            outcome["kind"].as_str() != Some("succeeded")
                || outcome["errors"]
                    .as_array()
                    .is_some_and(|errors| !errors.is_empty())
        })
        .collect();
    assert!(
        failed.is_empty(),
        "unexpected failed outcomes in {run_id}: {failed:?}"
    );

    let records = mcp_read_all_records(client, run_id, dataset).await;
    (records, outcomes)
}

async fn mcp_crawl_metadata_products(
    client: &RunningService<RoleClient, ()>,
    proving_ground: &ProvingGround,
) -> Vec<MetadataProduct> {
    let start = proving_ground.start_url("extraction/1").unwrap();
    let (records, _) = mcp_run_crawl_and_collect(
        client,
        "j011-mcp-extraction-1",
        CODE_FREE_DATASET,
        json!({
            "run_id": "j011-mcp-extraction-1",
            "seeds": [{ "url": start, "label": CODE_FREE_LABEL }],
            "extraction": {
                "formats": { "metadata": true },
                "follow": "scope",
                "fields": {
                    "id": {
                        "locator": { "kind": "css", "selector": "article.product" },
                        "match": { "pattern": r"SKU:\s*(X-\d+)", "group": 1 },
                    },
                    "name": {
                        "locator": { "kind": "css", "selector": "article.product h1" },
                    },
                    "price": {
                        "locator": { "kind": "css", "selector": "article.product" },
                        "match": { "pattern": r"Price:\s*\$([0-9]+\.[0-9]{2})", "group": 1 },
                    },
                },
            },
            "settings": { "fetch": { "tier": "http" } },
        }),
    )
    .await;

    let mut products = Vec::new();
    for record in records {
        let value = &record["value"];
        let Some(text_id) = value["id"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        let text_name = value["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .expect("product record carries name");
        let text_price = value["price"]
            .as_str()
            .filter(|s| !s.is_empty())
            .expect("product record carries price");

        let metadata = &value["metadata"];
        let raw_ld = metadata["json_ld"]
            .as_array()
            .and_then(|blocks| blocks.first())
            .expect("product page returned JSON-LD block");
        let ld: JsonLdProduct = serde_json::from_value(raw_ld.clone()).unwrap();
        let open_graph = metadata["open_graph"]
            .as_array()
            .expect("product page returned open_graph metadata");
        let og_title = open_graph
            .iter()
            .find(|tag| tag["property"].as_str() == Some("og:title"))
            .and_then(|tag| tag["content"].as_str());
        let og_description = open_graph
            .iter()
            .find(|tag| tag["property"].as_str() == Some("og:description"))
            .and_then(|tag| tag["content"].as_str())
            .filter(|desc| !desc.is_empty())
            .expect("missing og:description metadata");

        assert_eq!(text_id, ld.sku);
        assert_eq!(text_name, ld.name);
        assert_eq!(text_price, ld.offers.price);
        assert_eq!(og_title, Some(text_name));

        products.push(MetadataProduct {
            id: text_id.to_owned(),
            name: text_name.to_owned(),
            price: text_price.to_owned(),
            currency: ld.offers.price_currency,
            brand: ld.brand.name,
            gtin: ld.gtin13,
            rating: ld.aggregate_rating.rating_value,
            description: og_description.to_owned(),
        });
    }
    products
}

async fn mcp_extract_hidden_api_products(
    client: &RunningService<RoleClient, ()>,
    proving_ground: &ProvingGround,
) -> Vec<BasicProduct> {
    let start = proving_ground.start_url("extraction/2").unwrap();
    let started = mcp_call_structured(client, "run_start", json!({})).await;
    let run_id = started["run_id"]
        .as_str()
        .expect("run_start returns run_id")
        .to_owned();
    let session = mcp_call_structured(client, "run_new_session", json!({ "run_id": run_id })).await;
    let session_id = session["session_id"]
        .as_str()
        .expect("run_new_session returns session_id")
        .to_owned();
    let opened = mcp_call_structured(
        client,
        "session_new_page",
        json!({ "session_id": session_id }),
    )
    .await;
    let page_id = opened["page_id"]
        .as_str()
        .expect("session_new_page returns page_id")
        .to_owned();

    let _ = mcp_call_structured(
        client,
        "page_goto",
        json!({ "page_id": page_id, "url": start }),
    )
    .await;

    // Wait via the engine's locator actionability guard until `/shop`'s script
    // finishes fetching both `/api/products/*` pages and renders the 12th item.
    let _ = mcp_call_structured(
        client,
        "locator_scroll_into_view_if_needed",
        json!({
            "locator": {
                "page_id": page_id,
                "selector": "ul#products li.product:nth-child(12)",
            },
        }),
    )
    .await;

    let read = mcp_call_structured(
        client,
        "page_read",
        json!({
            "page_id": page_id,
            "fields": {
                "products": {
                    "rows": { "kind": "css", "selector": "ul#products li.product" },
                    "fields": {
                        "id": {
                            "locator": { "kind": "xpath", "selector": "." },
                            "attribute": "data-id",
                        },
                        "name": {
                            "locator": { "kind": "xpath", "selector": "." },
                            "match": { "pattern": r"^(.+):\s*\$[0-9]+\.[0-9]{2}$", "group": 1 },
                        },
                        "price": {
                            "locator": { "kind": "xpath", "selector": "." },
                            "match": { "pattern": r"\$([0-9]+\.[0-9]{2})$", "group": 1 },
                        },
                    },
                },
            },
        }),
    )
    .await;

    let _ = mcp_call_structured(client, "page_close", json!({ "page_id": page_id })).await;
    let _ = mcp_call_structured(client, "session_close", json!({ "session_id": session_id })).await;
    let _ = mcp_call_structured(client, "run_finish", json!({ "run_id": run_id })).await;

    serde_json::from_value(read["values"]["products"].clone())
        .expect("page_read products rows deserialize into BasicProduct list")
}

async fn mcp_crawl_churn_products(
    client: &RunningService<RoleClient, ()>,
    proving_ground: &ProvingGround,
) -> Vec<BasicProduct> {
    let start = proving_ground.start_url("extraction/3").unwrap();
    let (records, _) = mcp_run_crawl_and_collect(
        client,
        "j011-mcp-extraction-3",
        "churn-products",
        json!({
            "run_id": "j011-mcp-extraction-3",
            "seeds": [{ "url": start, "label": "index" }],
            "declaration": {
                "labels": [
                    {
                        "name": "index",
                        "follow": [
                            { "links": "main a[href^='/churn/']", "label": "product" },
                        ],
                    },
                    {
                        "name": "product",
                        "extract": [{
                            "dataset": "churn-products",
                            "fields": {
                                "id": {
                                    "locator": {
                                        "kind": "xpath",
                                        "selector": "//div[span[1][normalize-space()='SKU']]/span[2]",
                                    },
                                },
                                "name": {
                                    "locator": { "kind": "css", "selector": "main h2" },
                                },
                                "price": {
                                    "locator": {
                                        "kind": "xpath",
                                        "selector": "//div[span[1][normalize-space()='Price']]/span[2]",
                                    },
                                    "match": { "pattern": r"\$([0-9]+\.[0-9]{2})", "group": 1 },
                                },
                            },
                        }],
                    },
                ],
                "datasets": [{ "name": "churn-products" }],
            },
            "settings": { "fetch": { "tier": "http" } },
        }),
    )
    .await;

    records
        .into_iter()
        .map(|record| serde_json::from_value(record["value"].clone()).unwrap())
        .collect()
}

async fn mcp_crawl_variant_products(
    client: &RunningService<RoleClient, ()>,
    proving_ground: &ProvingGround,
) -> Vec<BasicProduct> {
    let start = proving_ground.start_url("extraction/4").unwrap();
    let (records, _) = mcp_run_crawl_and_collect(
        client,
        "j011-mcp-extraction-4",
        "variant-products",
        json!({
            "run_id": "j011-mcp-extraction-4",
            "seeds": [{ "url": start, "label": "index" }],
            "declaration": {
                "labels": [
                    {
                        "name": "index",
                        "follow": [
                            { "links": "ul.products a", "label": "product" },
                        ],
                    },
                    {
                        "name": "product",
                        "extract": [{
                            "dataset": "variant-products",
                            "fields": {
                                "name": {
                                    "locator": { "kind": "css", "selector": "main h1" },
                                    "fallbacks": [
                                        { "kind": "css", "selector": "main h2" },
                                        { "kind": "xpath", "selector": "//tr[th[normalize-space()='Name']]/td" },
                                        { "kind": "xpath", "selector": "//dt[normalize-space()='Name']/following-sibling::dd[1]" },
                                    ],
                                },
                                "id": {
                                    "locator": { "kind": "xpath", "selector": "//tr[th[normalize-space()='SKU']]/td" },
                                    "fallbacks": [
                                        { "kind": "xpath", "selector": "//dt[normalize-space()='SKU']/following-sibling::dd[1]" },
                                        { "kind": "xpath", "selector": "//p[starts-with(normalize-space(), 'SKU:')]" },
                                    ],
                                    "match": { "pattern": r"(X-\d+)", "group": 1 },
                                },
                                "price": {
                                    "locator": { "kind": "xpath", "selector": "//tr[th[normalize-space()='Price']]/td" },
                                    "fallbacks": [
                                        { "kind": "xpath", "selector": "//dt[normalize-space()='Price']/following-sibling::dd[1]" },
                                        { "kind": "xpath", "selector": "//p[starts-with(normalize-space(), 'Price:')]" },
                                    ],
                                    "match": { "pattern": r"\$([0-9]+\.[0-9]{2})", "group": 1 },
                                },
                            },
                        }],
                    },
                ],
                "datasets": [{ "name": "variant-products" }],
            },
            "settings": { "fetch": { "tier": "http" } },
        }),
    )
    .await;

    records
        .into_iter()
        .map(|record| serde_json::from_value(record["value"].clone()).unwrap())
        .collect()
}

async fn mcp_crawl_huge_page(
    client: &RunningService<RoleClient, ()>,
    proving_ground: &ProvingGround,
) -> Vec<BasicProduct> {
    let start = proving_ground.start_url("extraction/5").unwrap();
    let (records, _) = mcp_run_crawl_and_collect(
        client,
        "j011-mcp-extraction-5",
        "huge-products",
        json!({
            "run_id": "j011-mcp-extraction-5",
            "seeds": [{ "url": start, "label": "huge" }],
            "declaration": {
                "labels": [{
                    "name": "huge",
                    "extract": [{
                        "dataset": "huge-products",
                        "fields": {
                            "products": {
                                "rows": { "kind": "css", "selector": "table.products tr.product" },
                                "fields": {
                                    "id": {
                                        "locator": { "kind": "xpath", "selector": "." },
                                        "attribute": "data-id",
                                    },
                                    "name": {
                                        "locator": { "kind": "css", "selector": "td.name" },
                                    },
                                    "price": {
                                        "locator": { "kind": "css", "selector": "td.price" },
                                        "match": { "pattern": r"\$([0-9]+\.[0-9]{2})", "group": 1 },
                                    },
                                },
                            },
                        },
                    }],
                }],
                "datasets": [{ "name": "huge-products" }],
            },
            "settings": { "fetch": { "tier": "http" } },
        }),
    )
    .await;

    assert_eq!(
        records.len(),
        1,
        "huge page crawl should commit one Record holding all rows"
    );
    serde_json::from_value(records[0]["value"]["products"].clone())
        .expect("huge page products rows deserialize into BasicProduct list")
}

async fn mcp_crawl_regional_pages(
    client: &RunningService<RoleClient, ()>,
    proving_ground: &ProvingGround,
) -> Vec<RegionalProduct> {
    let start = proving_ground.start_url("extraction/6").unwrap();
    let regional_extract = |locale: &str| {
        json!([{
            "dataset": "regional-products",
            "fields": {
                "language": {
                    "locator": { "kind": "css", "selector": "html" },
                    "attribute": "lang",
                },
                "currency": {
                    "locator": { "kind": "css", "selector": "meta[itemprop='priceCurrency']" },
                    "attribute": "content",
                },
                "price": {
                    "locator": { "kind": "css", "selector": "span.price" },
                    "transform": { "kind": "number", "locale": locale },
                },
            },
        }])
    };
    let (records, outcomes) = mcp_run_crawl_and_collect(
        client,
        "j011-mcp-extraction-6",
        "regional-products",
        json!({
            "run_id": "j011-mcp-extraction-6",
            "seeds": [{ "url": start, "label": "us" }],
            "declaration": {
                "labels": [
                    {
                        "name": "us",
                        "follow": [
                            { "links": "link[rel='alternate'][hreflang='de-DE'][href]", "label": "de" },
                            { "links": "link[rel='alternate'][hreflang='fr-FR'][href]", "label": "fr" },
                            { "links": "link[rel='alternate'][hreflang='ja-JP'][href]", "label": "jp" },
                            { "links": "link[rel='alternate'][hreflang='en-IN'][href]", "label": "in" },
                        ],
                        "extract": regional_extract("en-US"),
                    },
                    { "name": "de", "extract": regional_extract("de-DE") },
                    { "name": "fr", "extract": regional_extract("fr-FR") },
                    { "name": "jp", "extract": regional_extract("ja-JP") },
                    { "name": "in", "extract": regional_extract("en-IN") },
                ],
                "datasets": [{ "name": "regional-products" }],
            },
            "settings": { "fetch": { "tier": "http" } },
        }),
    )
    .await;

    let urls_by_request: BTreeMap<String, String> = outcomes
        .iter()
        .filter_map(|outcome| {
            let id = outcome["request"]["id"].as_str()?;
            let url = outcome["request"]["url"].as_str()?;
            Some((id.to_owned(), url.to_owned()))
        })
        .collect();

    records
        .into_iter()
        .map(|record| {
            let request_id = record["provenance"]["request_id"]
                .as_str()
                .expect("record carries provenance.request_id");
            let url = urls_by_request
                .get(request_id)
                .unwrap_or_else(|| panic!("missing outcome URL for request `{request_id}`"));
            let region_id = first_path_segment(url)
                .unwrap_or_else(|| panic!("regional URL had no region segment: {url}"))
                .to_owned();
            let values = record["value"]
                .as_object()
                .expect("regional record value is an object");
            let language = require_string(values, "language").unwrap();
            let currency = require_string(values, "currency").unwrap();
            let raw_price = values
                .get("price")
                .expect("regional record carries parsed numeric price");
            let price = format_plain_decimal(raw_price, currency_decimals(&currency)).unwrap();
            RegionalProduct {
                id: region_id,
                language,
                currency,
                price,
            }
        })
        .collect()
}

fn run_mcp_journey(transport: McpTransport) {
    let surface = transport.surface();
    let mut run = JourneyRun::start(
        "J-011",
        surface,
        Path::new(FOXHOUND),
        ResultDocument::journey,
    )
    .unwrap_or_else(|err| panic!("J-011's {surface} variant starts: {err}"));
    let cache = run
        .installed_browser_cache()
        .expect("Chrome for Testing is installed");
    let browsers_path = cache.to_string_lossy().into_owned();
    let runtime = real_time_runtime();

    let mut session: Option<McpSession> = None;
    let mut metadata_records: Vec<MetadataProduct> = Vec::new();
    let mut hidden_api_records: Vec<BasicProduct> = Vec::new();
    let mut churn_records: Vec<BasicProduct> = Vec::new();
    let mut variant_records: Vec<BasicProduct> = Vec::new();
    let mut huge_records: Vec<BasicProduct> = Vec::new();
    let mut regional_records: Vec<RegionalProduct> = Vec::new();

    run.step(
        "Crawl the product pages, extracting each product's fields from its text, its JSON-LD and its Open Graph metadata",
        |run| {
            let proving_ground = run.proving_ground().expect("J-011 has a Proving ground");
            run.env().user_configuration(&format!(
                "{}politeness.domain.delay = 0\npoliteness.domain.concurrency = 4\ncrawl.handler.concurrency = 4\ncrawl.retry.max = 0\n",
                proving_ground.description().reaching()
            ));
            run.env().log_level("trace");
            let started = McpSession::start(
                transport,
                run.env(),
                run.engine(),
                &browsers_path,
                &runtime,
            );
            session = Some(started);
            let client = session.as_ref().expect("MCP session started").client();
            metadata_records =
                runtime.block_on(mcp_crawl_metadata_products(client, proving_ground));
        },
    );
    run.step(
        "Extract the products the shop's script loads from its API",
        |run| {
            let proving_ground = run.proving_ground().expect("J-011 has a Proving ground");
            let client = session.as_ref().expect("MCP session started").client();
            hidden_api_records =
                runtime.block_on(mcp_extract_hidden_api_products(client, proving_ground));
        },
    );
    run.step(
        "Crawl the product pages whose class names churn, and those whose layout changes, extracting the same fields from each",
        |run| {
            let proving_ground = run.proving_ground().expect("J-011 has a Proving ground");
            let client = session.as_ref().expect("MCP session started").client();
            churn_records = runtime.block_on(mcp_crawl_churn_products(client, proving_ground));
            variant_records = runtime.block_on(mcp_crawl_variant_products(client, proving_ground));
        },
    );
    run.step("Extract every product of the huge page", |run| {
        let proving_ground = run.proving_ground().expect("J-011 has a Proving ground");
        let client = session.as_ref().expect("MCP session started").client();
        huge_records = runtime.block_on(mcp_crawl_huge_page(client, proving_ground));
    });
    run.step(
        "Crawl the product's regional pages, extracting each region's price as a plain decimal",
        |run| {
            let proving_ground = run.proving_ground().expect("J-011 has a Proving ground");
            let client = session.as_ref().expect("MCP session started").client();
            regional_records = runtime.block_on(mcp_crawl_regional_pages(client, proving_ground));
            let active = session.take().expect("MCP session started");
            active
                .stop(&runtime)
                .unwrap_or_else(|err| panic!("MCP session teardown failed: {err}"));
        },
    );

    // If an earlier step failed before Step 5 took ownership, stop and reap the
    // MCP server here so `run.finish()` writes the failed result document
    // cleanly without leaving a live child process behind.
    if let Some(active) = session.take() {
        let _ = active.stop(&runtime);
    }

    run.expect_task(
        "The oracle verifies the Records of the pages with metadata",
        &json!({ "status": "success", "records": metadata_records }),
    );
    run.expect_task(
        "The oracle verifies the Records of the products the hidden API serves",
        &json!({ "status": "success", "records": hidden_api_records }),
    );
    run.expect_task(
        "The oracle verifies the Records of the pages whose class names churn",
        &json!({ "status": "success", "records": churn_records }),
    );
    run.expect_task(
        "The oracle verifies the Records of the pages whose layout changes",
        &json!({ "status": "success", "records": variant_records }),
    );
    run.expect_task(
        "The oracle verifies the Records of the huge page",
        &json!({ "status": "success", "records": huge_records }),
    );
    run.expect_task(
        "The oracle verifies the Records of the regional pages",
        &json!({ "status": "success", "records": regional_records }),
    );

    run.finish()
        .unwrap_or_else(|err| panic!("J-011's {surface} document is written: {err}"))
        .assert_proved();
}

/// J-011 on `mcp-stdio`: drives `goodfetch-foxhound mcp` over stdio across all
/// six `extraction/*` Proving ground tasks and verifies every task's Records
/// with the oracle.
///
/// Covers: `row:CO-14`, `row:CO-19`, `row:data-extraction-quality`, `mcp-profile:crawl`
#[test]
fn mcp_stdio() {
    run_mcp_journey(McpTransport::Stdio);
}

/// J-011 on `mcp-http`: drives `goodfetch-foxhound mcp --http` over Streamable
/// HTTP across all six `extraction/*` Proving ground tasks and verifies every
/// task's Records with the oracle.
///
/// Covers: `row:CO-14`, `row:CO-19`, `row:data-extraction-quality`, `mcp-profile:crawl`
#[test]
fn mcp_http() {
    run_mcp_journey(McpTransport::Http);
}
