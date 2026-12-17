//! Scoped per-Record field evidence, ordered Value transform outcomes, and
//! observation context on localized field evidence (Spec #4879: #4898, #4899,
//! #4900; ADRs 0103, 0123, 0138 and 0147).

use std::collections::{BTreeMap, BTreeSet};

use goodfetch_counted_work::Row;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::tasks::BlockingPolicy;
use goodfetch_engine::transport::{self, Network};
use goodfetch_engine::{Channel, Dependencies, Engine, Identity};
use goodfetch_memory_site::{MemorySite, Page};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{ProductVersion, Surface};
use goodfetch_test_client::{Hello, HomeLayout};
use goodfetch_test_support::{Canaries, Output, SecretKind, TestEnv};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use crate::run_file;

const KEY_VARIABLE: &str = "GF_TEST_RUN_KEY";

fn css(selector: &str) -> Value {
    json!({ "kind": "css", "selector": selector })
}

struct RpcClient {
    lines: tokio::io::Lines<BufReader<transport::ConnectionReader>>,
    writer: transport::ConnectionWriter,
    next_id: u64,
}

impl RpcClient {
    async fn connect(dialer: transport::InMemoryDialer, version: ProductVersion) -> Self {
        let (reader, mut writer) = dialer.connect().await.unwrap().split();
        let mut lines = BufReader::new(reader).lines();
        let hello = Hello::needing(Product::Foxhound)
            .id("hello")
            .surface(Surface::Rust)
            .with(|params| params.product_version = version)
            .message();
        writer
            .write_all(hello.to_string().as_bytes())
            .await
            .unwrap();
        writer.write_all(b"\n").await.unwrap();
        let line = lines.next_line().await.unwrap().unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert!(reply.get("result").is_some(), "hello failed: {reply}");
        Self {
            lines,
            writer,
            next_id: 1,
        }
    }

    async fn send(&mut self, message: &Value) {
        self.writer
            .write_all(message.to_string().as_bytes())
            .await
            .unwrap();
        self.writer.write_all(b"\n").await.unwrap();
    }

    async fn call(&mut self, method: &str, params: &Value) -> Value {
        let id = format!("c{}", self.next_id);
        self.next_id += 1;
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .await;
        while let Some(line) = self.lines.next_line().await.unwrap() {
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["id"].as_str() == Some(id.as_str()) {
                return message;
            }
        }
        panic!("engine closed before answering {method}");
    }

    async fn read_records(&mut self, run_id: &str, dataset: &str) -> Vec<Value> {
        let id = format!("rec{}", self.next_id);
        self.next_id += 1;
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "run.records",
            "params": { "run_id": run_id, "dataset": dataset },
        }))
        .await;
        self.send(&json!({
            "jsonrpc": "2.0",
            "method": "$/credit",
            "params": { "id": id, "credits": 1000 },
        }))
        .await;
        let mut records = Vec::new();
        while let Some(line) = self.lines.next_line().await.unwrap() {
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["method"] == "$/record" {
                records.push(message["params"]["record"].clone());
            } else if message["id"].as_str() == Some(id.as_str()) {
                assert!(
                    message.get("result").is_some(),
                    "run.records failed: {message}"
                );
                return records;
            }
        }
        panic!("engine closed before run.records finished");
    }

    async fn finish_and_close(mut self) {
        self.writer.shutdown().await.unwrap();
        while let Ok(Some(_)) = self.lines.next_line().await {}
    }
}

fn price_fields() -> Value {
    json!({
        "sku": {
            "locator": css(".sku"),
            "match": { "pattern": "SKU: (\\S+)" },
        },
        "label": { "locator": css(".price-label") },
        "price": {
            "locator": css(".price"),
            "transform": { "kind": "number", "locale": "de-DE" },
        },
        "discount": {
            "locator": css(".bad-discount"),
            "transform": { "kind": "number", "locale": "de-DE" },
        },
        "offers": {
            "rows": css(".offer"),
            "fields": {
                "seller": { "locator": css(".seller") },
                "amount": {
                    "locator": css(".amount"),
                    "transform": { "kind": "number", "locale": "de-DE" },
                },
            },
        },
    })
}

fn contact_fields() -> Value {
    json!({
        "sku": {
            "locator": css(".sku"),
            "match": { "pattern": "SKU: (\\S+)" },
        },
        "email": { "locator": css(".contact-email") },
        "secret_note": { "locator": css(".contact-secret") },
        "secret_code": {
            "locator": css(".contact-secret-num"),
            "transform": { "kind": "number", "locale": "de-DE" },
        },
        "fax": { "locator": css(".missing-fax") },
    })
}

fn product_page_html(secret: &str) -> String {
    format!(
        "<!doctype html><html><head><title>Scoped</title></head><body>\
         <p class=\"sku\">SKU: DK-4898 (active)</p>\
         <p class=\"price-label\">Spring Sale</p>\
         <span class=\"price\">1.099,98 €</span>\
         <span class=\"bad-discount\">not-a-number</span>\
         <div class=\"offer\"><span class=\"seller\">North</span><span class=\"amount\">49,50 €</span></div>\
         <div class=\"offer\"><span class=\"seller\">South</span></div>\
         <p class=\"contact-email\">alice@vendor.test</p>\
         <p class=\"contact-secret\">token {secret}</p>\
         <p class=\"contact-secret-num\">bad-{secret}</p>\
         </body></html>"
    )
}

struct ScopedOutcome {
    report: Value,
    by_dataset: BTreeMap<String, Vec<Value>>,
    sqlite_rows: Vec<(String, String, String)>,
    projected_page: Option<Value>,
    refused_view: Option<Value>,
    parses: u64,
    env: TestEnv,
}

#[expect(
    clippy::disallowed_methods,
    reason = "in-memory integration test inspects its own SQLite run file and exports after engine exit"
)]
fn read_sqlite_rows(env: &TestEnv, run_id: &str) -> Vec<(String, String, String)> {
    let conn = run_file(env, run_id);
    let mut stmt = conn
        .prepare("SELECT dataset, data, provenance FROM records ORDER BY dataset, number")
        .unwrap();
    stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

async fn drive_scoped_client(
    dialer: transport::InMemoryDialer,
    version: ProductVersion,
    run_id: &str,
    declaration: &Value,
    keeps_records: bool,
    read_datasets: &[&str],
) -> (
    Value,
    BTreeMap<String, Vec<Value>>,
    Option<Value>,
    Option<Value>,
) {
    let mut client = RpcClient::connect(dialer, version).await;
    let started = client
        .call(
            "crawl.start",
            &json!({
                "run_id": run_id,
                "seeds": [{ "url": "https://shop.test/item", "label": "product" }],
                "datasets": [],
                "declaration": declaration,
                "settings": {
                    "dataset": { "records": keeps_records },
                    "fetch": { "tier": "http" },
                    "politeness": { "domain": { "delay": 0 } },
                    "crawl": { "handler": { "concurrency": 1 } },
                    "frontier": { "learning": false },
                },
            }),
        )
        .await;
    assert!(
        started.get("result").is_some(),
        "crawl.start failed: {started}"
    );
    let finished = client
        .call("run.finish", &json!({ "run_id": run_id }))
        .await;
    assert!(
        finished.get("result").is_some(),
        "run.finish failed: {finished}"
    );
    let report = finished["result"].clone();

    let mut by_dataset = BTreeMap::new();
    for &ds in read_datasets {
        let recs = client.read_records(run_id, ds).await;
        by_dataset.insert(ds.to_owned(), recs);
    }
    let projected_page = if read_datasets.contains(&"prices") {
        Some(
            client
                .call(
                    "dataset.page",
                    &json!({
                        "run_id": run_id,
                        "dataset": "prices",
                        "columns": ["sku", "price"],
                    }),
                )
                .await,
        )
    } else {
        None
    };
    let refused_view = if read_datasets.is_empty() {
        None
    } else {
        Some(
            client
                .call(
                    "dataset.page",
                    &json!({
                        "run_id": run_id,
                        "dataset": "secret_other",
                    }),
                )
                .await,
        )
    };
    client.finish_and_close().await;
    (report, by_dataset, projected_page, refused_view)
}

#[expect(
    clippy::disallowed_methods,
    reason = "in-memory integration test runs on deterministic test Clock and Entropy (ADR 0059)"
)]
fn run_scoped_scenario(
    run_id: &str,
    declaration: &Value,
    keeps_records: bool,
    secret: &str,
    read_datasets: &[&str],
) -> ScopedOutcome {
    let env = TestEnv::new();
    env.user_configuration(&format!(
        "run_state.key_reference = \"env:{KEY_VARIABLE}\"\n"
    ));
    let html = product_page_html(secret);
    let tiers = MemorySite::new(move |_| Page::html(html.clone())).tiers();
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let version = ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap();
    let identity = Identity {
        product: Product::Foxhound,
        product_version: version.clone(),
        channel: Channel::CratesIo,
    };
    let composition = goodfetch_foxhound::composition_with(tiers);
    let engine = Engine::new(identity, &composition)
        .unwrap()
        .with_metrics(metrics);
    let mut environment = BTreeMap::new();
    environment.insert(
        std::ffi::OsString::from(KEY_VARIABLE),
        std::ffi::OsString::from(secret),
    );

    let (report, by_dataset, projected_page, refused_view) = goodfetch_test_support::runtime()
        .block_on(async {
            let dependencies = Dependencies {
                environment,
                keychain: goodfetch_engine::secrets::Keychain::absent(),
                home: Home::new(env.home().to_owned()),
                clock: Clock::paused(env.start_time()),
                entropy: Entropy::seeded(env.seed()),
                blocking: BlockingPolicy::Inline,
                run_state_location: RunStateLocation::PerMajor,
                run_state: RunStateOptions::default(),
                politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
            };
            let (network, dialer) = transport::in_memory();
            let (served, done) = tokio::join!(
                engine.run_attached(Network::InMemory(network), dependencies),
                drive_scoped_client(
                    dialer,
                    version,
                    run_id,
                    declaration,
                    keeps_records,
                    read_datasets,
                ),
            );
            served.unwrap();
            done
        });

    let sqlite_rows = read_sqlite_rows(&env, run_id);
    ScopedOutcome {
        report,
        by_dataset,
        sqlite_rows,
        projected_page,
        refused_view,
        parses: work.read(Row::PageParses),
        env,
    }
}

fn pointer_set(items: Option<&Value>) -> BTreeSet<String> {
    items
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item["field"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

struct ExpectedScopedSets {
    price_transforms: BTreeSet<String>,
    price_unread: BTreeSet<String>,
    contact_transforms: BTreeSet<String>,
    contact_unread: BTreeSet<String>,
}

fn expected_scoped_sets() -> ExpectedScopedSets {
    ExpectedScopedSets {
        price_transforms: BTreeSet::from([
            "/discount".to_owned(),
            "/label".to_owned(),
            "/offers/0/amount".to_owned(),
            "/offers/0/seller".to_owned(),
            "/offers/1/seller".to_owned(),
            "/price".to_owned(),
            "/sku".to_owned(),
        ]),
        price_unread: BTreeSet::from(["/discount".to_owned(), "/offers/1/amount".to_owned()]),
        contact_transforms: BTreeSet::from([
            "/email".to_owned(),
            "/secret_code".to_owned(),
            "/secret_note".to_owned(),
            "/sku".to_owned(),
        ]),
        contact_unread: BTreeSet::from(["/fax".to_owned(), "/secret_code".to_owned()]),
    }
}

fn assert_forward_scoped(
    outcome: &ScopedOutcome,
    expected: &ExpectedScopedSets,
    canaries: &Canaries,
    secret: &str,
) {
    assert_eq!(
        outcome.parses, 1,
        "one observation must parse the page once (F1)"
    );
    assert_eq!(
        canaries
            .leaks(&[Output::Path(&HomeLayout::of(outcome.env.home()).runs())])
            .unwrap(),
        Vec::new(),
        "raw secret must never land anywhere in the Run folder"
    );

    let [price_rec] = outcome.by_dataset["prices"].as_slice() else {
        panic!(
            "expected 1 price record: {:?}",
            outcome.by_dataset["prices"]
        );
    };
    let [contact_rec] = outcome.by_dataset["contacts"].as_slice() else {
        panic!(
            "expected 1 contact record: {:?}",
            outcome.by_dataset["contacts"]
        );
    };

    for rec in [price_rec, contact_rec] {
        assert_eq!(rec["provenance"]["request_id"], rec["request_id"]);
        assert_eq!(rec["provenance"]["tier"]["tier"], json!("http"));
        assert_eq!(rec["provenance"]["encoding"]["encoding"], json!("UTF-8"));
        assert!(rec["provenance"]["clean_up_rules"].is_string());
        assert!(rec["provenance"].get("origin").is_none());
        assert!(rec["provenance"].get("wall").is_none());
        assert!(rec["provenance"].get("payment").is_none());
    }

    assert_eq!(
        pointer_set(price_rec["provenance"].get("value_transforms")),
        expected.price_transforms
    );
    assert_eq!(
        pointer_set(price_rec["provenance"].get("unread_fields")),
        expected.price_unread
    );
    assert_eq!(
        pointer_set(contact_rec["provenance"].get("value_transforms")),
        expected.contact_transforms
    );
    assert_eq!(
        pointer_set(contact_rec["provenance"].get("unread_fields")),
        expected.contact_unread
    );

    let price_json = price_rec.to_string();
    assert!(!price_json.contains("alice@vendor.test"), "{price_json}");
    assert!(!price_json.contains(secret), "{price_json}");
    assert!(
        !price_json.contains("%run_state.key_reference%"),
        "{price_json}"
    );
    assert_eq!(price_rec["value"]["discount"], Value::Null);
    assert_eq!(price_rec["value"]["offers"][1]["seller"], json!("South"));
    assert_eq!(price_rec["value"]["offers"][1]["amount"], Value::Null);

    let contact_json = contact_rec.to_string();
    assert!(!contact_json.contains(secret), "{contact_json}");
    assert!(
        contact_json.contains("%run_state.key_reference%"),
        "{contact_json}"
    );
    assert!(!contact_json.contains("Spring Sale"), "{contact_json}");

    let price_row = outcome
        .sqlite_rows
        .iter()
        .find(|(ds, _, _)| ds == "prices")
        .unwrap();
    assert!(!price_row.2.contains("alice@vendor.test"));
    assert!(!price_row.2.contains("%run_state.key_reference%"));
    let contact_row = outcome
        .sqlite_rows
        .iter()
        .find(|(ds, _, _)| ds == "contacts")
        .unwrap();
    assert!(!contact_row.2.contains(secret));
    assert!(contact_row.2.contains("%run_state.key_reference%"));

    let projected_rec = &outcome.projected_page.as_ref().unwrap()["result"]["records"][0];
    assert_eq!(
        pointer_set(projected_rec["provenance"].get("value_transforms")),
        BTreeSet::from(["/price".to_owned(), "/sku".to_owned()])
    );
    assert!(
        projected_rec["provenance"].get("unread_fields").is_none(),
        "unselected failed fields must not leak through column projection: {projected_rec}"
    );

    let refused = outcome.refused_view.as_ref().unwrap();
    assert_eq!(
        refused["error"]["data"]["code"],
        json!("dataset_unknown"),
        "{refused}"
    );
}

/// One crawl Label with `prices` and `contacts` extracts keeps each committed
/// Record's field evidence strictly within its own extract, retains shared
/// request facts and shared fields on every Record, masks secrets before
/// persistence, survives reversed declaration order and targeting one Dataset
/// from both extracts, scopes `dataset.page` column projections, refuses
/// undeclared views, and commits nothing when `dataset.records` is off (#4898).
///
/// Covers: `operation:crawl.start`, `operation:run.records`, `operation:dataset.page`, `setting:dataset.records`
#[test]
fn declared_record_field_evidence_stays_scoped_to_each_extract() {
    let mut canaries = Canaries::new(4898);
    let secret = canaries.plant(SecretKind::RunDataKey).value().to_owned();
    let expected = expected_scoped_sets();

    let forward_decl = json!({
        "labels": [{
            "name": "product",
            "extract": [
                { "dataset": "prices", "fields": price_fields() },
                { "dataset": "contacts", "fields": contact_fields() },
            ],
        }],
        "datasets": [{ "name": "prices" }, { "name": "contacts" }],
    });
    let forward = run_scoped_scenario(
        "scoped-forward",
        &forward_decl,
        true,
        &secret,
        &["prices", "contacts"],
    );
    assert_forward_scoped(&forward, &expected, &canaries, &secret);

    let reversed_decl = json!({
        "labels": [{
            "name": "product",
            "extract": [
                { "dataset": "contacts", "fields": contact_fields() },
                { "dataset": "prices", "fields": price_fields() },
            ],
        }],
        "datasets": [{ "name": "contacts" }, { "name": "prices" }],
    });
    let reversed = run_scoped_scenario(
        "scoped-reversed",
        &reversed_decl,
        true,
        &secret,
        &["prices", "contacts"],
    );
    assert_eq!(
        pointer_set(reversed.by_dataset["prices"][0]["provenance"].get("value_transforms")),
        expected.price_transforms
    );
    assert_eq!(
        pointer_set(reversed.by_dataset["prices"][0]["provenance"].get("unread_fields")),
        expected.price_unread
    );
    assert_eq!(
        pointer_set(reversed.by_dataset["contacts"][0]["provenance"].get("value_transforms")),
        expected.contact_transforms
    );
    assert_eq!(
        pointer_set(reversed.by_dataset["contacts"][0]["provenance"].get("unread_fields")),
        expected.contact_unread
    );

    let same_ds_decl = json!({
        "labels": [{
            "name": "product",
            "extract": [
                { "dataset": "combined", "fields": price_fields() },
                { "dataset": "combined", "fields": contact_fields() },
            ],
        }],
        "datasets": [{ "name": "combined" }],
    });
    let same_ds = run_scoped_scenario(
        "scoped-same-dataset",
        &same_ds_decl,
        true,
        &secret,
        &["combined"],
    );
    let [first, second] = same_ds.by_dataset["combined"].as_slice() else {
        panic!(
            "expected 2 records in combined: {:?}",
            same_ds.by_dataset["combined"]
        );
    };
    assert_eq!(first["number"], json!(1));
    assert_eq!(second["number"], json!(2));
    assert_eq!(
        pointer_set(first["provenance"].get("value_transforms")),
        expected.price_transforms
    );
    assert_eq!(
        pointer_set(first["provenance"].get("unread_fields")),
        expected.price_unread
    );
    assert!(!first.to_string().contains("alice@vendor.test"));
    assert!(!first.to_string().contains("%run_state.key_reference%"));
    assert_eq!(
        pointer_set(second["provenance"].get("value_transforms")),
        expected.contact_transforms
    );
    assert_eq!(
        pointer_set(second["provenance"].get("unread_fields")),
        expected.contact_unread
    );
    assert!(!second.to_string().contains("Spring Sale"));

    let disabled = run_scoped_scenario("scoped-disabled", &forward_decl, false, &secret, &[]);
    assert!(
        disabled.sqlite_rows.is_empty(),
        "records_off must commit 0 rows"
    );

    let rollback_decl = json!({
        "labels": [{
            "name": "product",
            "extract": [
                { "dataset": "prices", "fields": price_fields() },
                { "dataset": "contacts", "fields": contact_fields() },
            ],
        }],
        "datasets": [
            { "name": "prices" },
            {
                "name": "contacts",
                "schema": {
                    "type": "object",
                    "properties": { "fax": { "type": "string" } },
                    "required": ["fax"],
                },
            },
        ],
    });
    let rollback = run_scoped_scenario("scoped-rollback", &rollback_decl, true, &secret, &[]);
    assert_eq!(rollback.report["requests"]["failed"], json!(1));
    assert!(
        rollback.sqlite_rows.is_empty(),
        "rolled-back attempt must commit 0 rows: {:?}",
        rollback.sqlite_rows
    );
}

fn transform_failure_fields() -> Value {
    json!({
        "absent_el": {
            "locator": css(".no-such-element"),
            "match": { "pattern": "Price: (\\S+)" },
            "transform": { "kind": "number", "locale": "de-DE" },
        },
        "absent_attr": {
            "locator": css(".attr-host"),
            "attribute": "data-missing",
            "transform": { "kind": "number", "locale": "de-DE" },
        },
        "empty_list": {
            "list": {
                "locator": css(".no-list-items"),
                "transform": { "kind": "number", "locale": "de-DE" },
            },
        },
        "failed_match": {
            "locator": css(".failed-match"),
            "match": { "pattern": "Price: (\\S+)" },
            "transform": { "kind": "number", "locale": "de-DE" },
        },
        "matched_bad_num": {
            "locator": css(".sensitive-bad"),
            "match": { "pattern": "Price: (\\S+)" },
            "transform": { "kind": "number", "locale": "de-DE" },
        },
        "ok_neighbor": {
            "locator": css(".ok-neighbor"),
            "transform": { "kind": "number", "locale": "de-DE" },
        },
        "rows": {
            "rows": css(".row"),
            "fields": {
                "label": { "locator": css(".r-label") },
                "amount": {
                    "locator": css(".r-amount"),
                    "match": { "pattern": "Amt: (\\S+)" },
                    "transform": { "kind": "number", "locale": "de-DE" },
                },
            },
        },
    })
}

fn transform_failure_html(secret: &str) -> String {
    format!(
        "<!doctype html><html><head><title>Transforms</title></head><body>\
         <span class=\"attr-host\">42</span>\
         <p class=\"failed-match\">Call for quote</p>\
         <p class=\"sensitive-bad\">Price: bad-{secret}</p>\
         <span class=\"ok-neighbor\">1.099,98 €</span>\
         <div class=\"row\"><span class=\"r-label\">RowA</span><span class=\"r-amount\">Amt: 12,50</span></div>\
         <div class=\"row\"><span class=\"r-label\">RowB</span><span class=\"r-amount\">Amt: bad-num</span></div>\
         <div class=\"row\"><span class=\"r-label\">RowC</span></div>\
         </body></html>"
    )
}

#[expect(
    clippy::disallowed_methods,
    reason = "in-memory integration test runs on deterministic test Clock and Entropy (ADR 0059)"
)]
fn run_direct_page_read_and_caller_push(
    secret: &str,
    fields: &Value,
) -> (Value, Value, Vec<Value>, u64, TestEnv) {
    let env = TestEnv::new();
    env.user_configuration(&format!(
        "run_state.key_reference = \"env:{KEY_VARIABLE}\"\n"
    ));
    let html = transform_failure_html(secret);
    let tiers = MemorySite::new(move |_| Page::html(html.clone())).tiers();
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let version = ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap();
    let identity = Identity {
        product: Product::Foxhound,
        product_version: version.clone(),
        channel: Channel::CratesIo,
    };
    let composition = goodfetch_foxhound::composition_with(tiers);
    let engine = Engine::new(identity, &composition)
        .unwrap()
        .with_metrics(metrics);
    let mut environment = BTreeMap::new();
    environment.insert(
        std::ffi::OsString::from(KEY_VARIABLE),
        std::ffi::OsString::from(secret),
    );
    let mut twenty = serde_json::Map::new();
    for idx in 0..20 {
        twenty.insert(format!("f{idx}"), json!({ "locator": css(".ok-neighbor") }));
    }

    let (direct_read, twenty_read, caller_records) = goodfetch_test_support::runtime().block_on(
        async {
            let dependencies = Dependencies {
                environment,
                keychain: goodfetch_engine::secrets::Keychain::absent(),
                home: Home::new(env.home().to_owned()),
                clock: Clock::paused(env.start_time()),
                entropy: Entropy::seeded(env.seed()),
                blocking: BlockingPolicy::Inline,
                run_state_location: RunStateLocation::PerMajor,
                run_state: RunStateOptions::default(),
                politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
            };
            let (network, dialer) = transport::in_memory();
            let (served, done) = tokio::join!(
                engine.run_attached(Network::InMemory(network), dependencies),
                async {
                    let mut client = RpcClient::connect(dialer, version).await;
                    let started = client
                        .call(
                            "crawl.start",
                            &json!({
                                "run_id": "direct-4899",
                                "seeds": [
                                    { "url": "https://shop.test/direct", "label": "item" },
                                    { "url": "https://shop.test/aborted", "label": "item" },
                                ],
                                "datasets": [{ "name": "manual" }],
                                "labels": { "item": {} },
                                "settings": {
                                    "fetch": { "tier": "http" },
                                    "politeness": { "domain": { "delay": 0 } },
                                    "crawl": { "handler": { "concurrency": 1 } },
                                    "frontier": { "learning": false },
                                },
                            }),
                        )
                        .await;
                    assert!(
                        started.get("result").is_some(),
                        "crawl.start failed: {started}"
                    );
                    let mut direct_read = Value::Null;
                    let mut twenty_read = Value::Null;
                    let mut handled = 0;
                    while handled < 2 {
                        let line = client.lines.next_line().await.unwrap().unwrap();
                        let msg: Value = serde_json::from_str(&line).unwrap();
                        if msg["method"] != "crawl_request.handle" {
                            continue;
                        }
                        let req_id = msg["id"].clone();
                        let params = &msg["params"];
                        let url = params["crawl_request"]["url"].as_str().unwrap();
                        let page_id = params["page_id"].as_str().unwrap();
                        if url.ends_with("/direct") {
                            let one = client
                                .call(
                                    "page.read",
                                    &json!({
                                        "page_id": page_id,
                                        "fields": { "ok": { "locator": css(".ok-neighbor") } },
                                    }),
                                )
                                .await;
                            assert!(one.get("result").is_some(), "1-field read failed: {one}");
                            twenty_read = client
                                .call(
                                    "page.read",
                                    &json!({ "page_id": page_id, "fields": twenty }),
                                )
                                .await;
                            direct_read = client
                                .call(
                                    "page.read",
                                    &json!({ "page_id": page_id, "fields": fields }),
                                )
                                .await;
                            let pushed = client
                                .call(
                                    "crawl_request.push",
                                    &json!({
                                        "run_id": "direct-4899",
                                        "crawl_request_id": params["crawl_request"]["id"],
                                        "lease_epoch": params["lease_epoch"],
                                        "dataset": "manual",
                                        "records": [{ "parsed_by_caller": 1099.98 }],
                                    }),
                                )
                                .await;
                            assert!(pushed.get("result").is_some(), "push failed: {pushed}");
                            client
                                .send(&json!({ "jsonrpc": "2.0", "id": req_id, "result": {} }))
                                .await;
                        } else {
                            // Interrupted / failed handler attempt commits no Record even after pushing.
                            let _ = client
                                .call(
                                    "crawl_request.push",
                                    &json!({
                                        "run_id": "direct-4899",
                                        "crawl_request_id": params["crawl_request"]["id"],
                                        "lease_epoch": params["lease_epoch"],
                                        "dataset": "manual",
                                        "records": [{ "should_not_commit": true }],
                                    }),
                                )
                                .await;
                            client
                                .send(&json!({
                                    "jsonrpc": "2.0",
                                    "id": req_id,
                                    "error": {
                                        "code": -32001,
                                        "message": "handler interrupted",
                                        "data": { "code": "code_handler_failed", "retryable": false },
                                    },
                                }))
                                .await;
                        }
                        handled += 1;
                    }
                    let finished = client
                        .call("run.finish", &json!({ "run_id": "direct-4899" }))
                        .await;
                    assert!(
                        finished.get("result").is_some(),
                        "run.finish failed: {finished}"
                    );
                    let caller_records = client.read_records("direct-4899", "manual").await;
                    client.finish_and_close().await;
                    (direct_read, twenty_read, caller_records)
                }
            );
            served.unwrap();
            done
        },
    );
    (
        direct_read,
        twenty_read,
        caller_records,
        work.read(Row::PageParses),
        env,
    )
}

/// Failed Value transforms record ordered attempted steps and reasons without
/// running steps on absence or conversions after a failed match, mask
/// sensitive failed inputs before release (`page.read`) and retention
/// (`run.records`), preserve partial indexed rows and valid neighbors, keep
/// caller-side pushes free of engine transforms, and share the page parse
/// across one and twenty fields (#4899).
///
/// Covers: `operation:page.read`, `operation:crawl.start`, `operation:run.records`
#[test]
fn failed_value_transforms_preserve_ordered_steps_masking_and_page_read_parity() {
    let mut canaries = Canaries::new(4899);
    let secret = canaries.plant(SecretKind::RunDataKey).value().to_owned();
    let fields = transform_failure_fields();

    // 1. Direct `page.read` + 1-vs-20-field shared read + caller-side push + failed attempt.
    let (direct_reply, twenty_reply, caller_records, direct_parses, direct_env) =
        run_direct_page_read_and_caller_push(&secret, &fields);
    assert_eq!(
        direct_parses, 1,
        "1-field, 20-field, and full page.read calls on one page must share a single parse (F1)"
    );
    assert_eq!(
        twenty_reply["result"]["values"].as_object().unwrap().len(),
        20
    );
    assert_eq!(
        caller_records.len(),
        1,
        "interrupted attempt must not commit"
    );
    assert_eq!(
        caller_records[0]["provenance"]["value_transforms"],
        json!([]),
        "caller-side parsing must create no engine transform"
    );

    let direct = &direct_reply["result"];
    let direct_json = direct.to_string();
    assert!(
        !direct_json.contains(&secret),
        "direct page.read must mask sensitive failed input before release: {direct_json}"
    );
    assert!(
        direct_json.contains("%run_state.key_reference%"),
        "expected masked placeholder in direct page.read: {direct_json}"
    );

    // 2. Code-free crawl committing the exact same fields & HTML -> reread Provenance matches.
    let env = TestEnv::new();
    env.user_configuration(&format!(
        "run_state.key_reference = \"env:{KEY_VARIABLE}\"\n"
    ));
    let html = transform_failure_html(&secret);
    let tiers = MemorySite::new(move |_| Page::html(html.clone())).tiers();
    let version = ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap();
    let identity = Identity {
        product: Product::Foxhound,
        product_version: version.clone(),
        channel: Channel::CratesIo,
    };
    let composition = goodfetch_foxhound::composition_with(tiers);
    let engine = Engine::new(identity, &composition).unwrap();
    let mut environment = BTreeMap::new();
    environment.insert(
        std::ffi::OsString::from(KEY_VARIABLE),
        std::ffi::OsString::from(&secret),
    );
    let decl = json!({
        "labels": [{
            "name": "product",
            "extract": [{ "dataset": "items", "fields": fields }],
        }],
        "datasets": [{ "name": "items" }],
    });
    let committed_records = goodfetch_test_support::runtime().block_on(async {
        #[expect(
            clippy::disallowed_methods,
            reason = "in-memory integration test runs on deterministic test Clock and Entropy (ADR 0059)"
        )]
        let dependencies = Dependencies {
            environment,
            keychain: goodfetch_engine::secrets::Keychain::absent(),
            home: Home::new(env.home().to_owned()),
            clock: Clock::paused(env.start_time()),
            entropy: Entropy::seeded(env.seed()),
            blocking: BlockingPolicy::Inline,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
        };
        let (network, dialer) = transport::in_memory();
        let (served, (_, by_ds, _, _)) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            drive_scoped_client(dialer, version, "cf-4899", &decl, true, &["items"]),
        );
        served.unwrap();
        by_ds
    });
    assert_eq!(
        canaries
            .leaks(&[
                Output::Path(&HomeLayout::of(env.home()).runs()),
                Output::Path(&HomeLayout::of(direct_env.home()).runs()),
            ])
            .unwrap(),
        Vec::new(),
        "raw secret must never land anywhere in either Run folder"
    );

    let [rec] = committed_records["items"].as_slice() else {
        panic!("expected 1 committed record: {:?}", committed_records);
    };
    assert_eq!(rec["value"], direct["values"]);
    assert_eq!(
        rec["provenance"]["value_transforms"],
        direct["value_transforms"]
    );
    assert_eq!(rec["provenance"]["unread_fields"], direct["unread"]);

    // Verify exact ordered steps and absence semantics.
    let expected_steps = json!([
        {
            "field": "/failed_match",
            "text": "Call for quote",
            "transform": "match",
            "outcome": "failed",
            "reason": "no_match",
        },
        {
            "field": "/matched_bad_num",
            "text": "Price: bad-%run_state.key_reference%",
            "transform": "match",
            "outcome": "succeeded",
        },
        {
            "field": "/matched_bad_num",
            "text": "bad-%run_state.key_reference%",
            "transform": "number",
            "outcome": "failed",
            "reason": "not_parsed",
            "locale": "de-DE",
        },
        {
            "field": "/ok_neighbor",
            "text": "1.099,98 €",
            "transform": "number",
            "outcome": "succeeded",
            "locale": "de-DE",
        },
        {
            "field": "/rows/0/amount",
            "text": "Amt: 12,50",
            "transform": "match",
            "outcome": "succeeded",
        },
        {
            "field": "/rows/0/amount",
            "text": "12,50",
            "transform": "number",
            "outcome": "succeeded",
            "locale": "de-DE",
        },
        {
            "field": "/rows/0/label",
            "text": "RowA",
            "transform": "text",
            "outcome": "succeeded",
        },
        {
            "field": "/rows/1/amount",
            "text": "Amt: bad-num",
            "transform": "match",
            "outcome": "succeeded",
        },
        {
            "field": "/rows/1/amount",
            "text": "bad-num",
            "transform": "number",
            "outcome": "failed",
            "reason": "not_parsed",
            "locale": "de-DE",
        },
        {
            "field": "/rows/1/label",
            "text": "RowB",
            "transform": "text",
            "outcome": "succeeded",
        },
        {
            "field": "/rows/2/label",
            "text": "RowC",
            "transform": "text",
            "outcome": "succeeded",
        },
    ]);
    assert_eq!(rec["provenance"]["value_transforms"], expected_steps);
    assert_eq!(rec["value"]["absent_el"], Value::Null);
    assert_eq!(rec["value"]["absent_attr"], Value::Null);
    assert_eq!(rec["value"]["empty_list"], json!([]));
    assert_eq!(rec["value"]["failed_match"], Value::Null);
    assert_eq!(rec["value"]["matched_bad_num"], Value::Null);
    assert_eq!(rec["value"]["ok_neighbor"], json!(1099.98));
    assert_eq!(
        rec["value"]["rows"],
        json!([
            { "amount": 12.5, "label": "RowA" },
            { "amount": null, "label": "RowB" },
            { "amount": null, "label": "RowC" },
        ])
    );
}
