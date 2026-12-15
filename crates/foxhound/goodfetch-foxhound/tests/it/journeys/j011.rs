//! J-011, "Extract fields and page metadata (JSON-LD, Open Graph) from product
//! pages into Records", on the `sdk-rust` surface (ADRs 0025, 0063, 0069, 0123
//! and 0147): drives `goodfetch-foxhound` across all six `extraction/*` Proving
//! ground tasks — schema.org JSON-LD and Open Graph metadata (`extraction/1`),
//! hidden JSON API loaded by script (`extraction/2`), churning class names
//! (`extraction/3`), six layout variants (`extraction/4`), a 2,000-product huge
//! page (`extraction/5`), and locale-formatted regional prices (`extraction/6`)
//! — and verifies every task's Records with the oracle.

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::Path;
use std::time::Duration;

use futures_util::TryStreamExt as _;
use goodfetch_foxhound::settings::{
    Settings, crawl as crawl_settings, egress, fetch, network, politeness,
};
use goodfetch_foxhound::{
    ConnectOptions, Crawl, CrawlContext, CrawlRequestOutcome, Dataset, EngineChoice, FieldLocator,
    FieldMatch, FieldTransform, Foxhound, ListField, OutcomeKind, PageField, RowsField, RunId,
    Seed, ValueField,
};
use goodfetch_protocol::page::route::UrlMatcher;
use goodfetch_protocol::page::{Asked, FormatsRequest};
use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_protocol::run::Lifecycle;
use goodfetch_test_support::{
    BROWSERS_PATH_VARIABLE, JourneyRun, ProvingGround, cli as command_line, real_time_runtime,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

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
