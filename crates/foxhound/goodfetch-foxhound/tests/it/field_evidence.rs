//! Scoped per-Record field evidence, ordered Value transform outcomes, and
//! observation context on localized field evidence (Spec #4879: #4898, #4899,
//! #4900; ADRs 0103, 0123, 0138 and 0147).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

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
                    "network": { "resolve": { "shop.test": ["127.0.0.1"] } },
                    "egress": { "private_ranges": ["shop.test"] },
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
                home: Home::new(env.home().to_owned())
                    .with_browsers_path(Some(env.home().join("no-browser"))),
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
                home: Home::new(env.home().to_owned())
                    .with_browsers_path(Some(env.home().join("no-browser"))),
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
                                    "network": { "resolve": { "shop.test": ["127.0.0.1"] } },
                                    "egress": { "private_ranges": ["shop.test"] },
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

#[expect(
    clippy::disallowed_methods,
    reason = "in-memory integration test runs on deterministic test Clock and Entropy (ADR 0059)"
)]
fn run_cancelled_attempt_commits_no_evidence(secret: &str) -> TestEnv {
    let env = TestEnv::new();
    env.user_configuration(&format!(
        "run_state.key_reference = \"env:{KEY_VARIABLE}\"\n"
    ));
    let html = transform_failure_html(secret);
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
        std::ffi::OsString::from(secret),
    );

    goodfetch_test_support::runtime().block_on(async {
        let dependencies = Dependencies {
            environment,
            keychain: goodfetch_engine::secrets::Keychain::absent(),
            home: Home::new(env.home().to_owned())
                .with_browsers_path(Some(env.home().join("no-browser"))),
            clock: Clock::paused(env.start_time()),
            entropy: Entropy::seeded(env.seed()),
            blocking: BlockingPolicy::Inline,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
        };
        let (network, dialer) = transport::in_memory();
        let (served, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            async {
                let mut client = RpcClient::connect(dialer, version).await;
                let started = client
                    .call(
                        "crawl.start",
                        &json!({
                            "run_id": "cancel-4899",
                            "seeds": [{ "url": "https://shop.test/cancel-me", "label": "item" }],
                            "datasets": [{ "name": "manual" }],
                            "labels": { "item": {} },
                            "settings": {
                                "fetch": { "tier": "http" },
                                "network": { "resolve": { "shop.test": ["127.0.0.1"] } },
                                "egress": { "private_ranges": ["shop.test"] },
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
                loop {
                    let line = client.lines.next_line().await.unwrap().unwrap();
                    let msg: Value = serde_json::from_str(&line).unwrap();
                    if msg["method"] != "crawl_request.handle" {
                        continue;
                    }
                    let params = &msg["params"];
                    let pushed = client
                        .call(
                            "crawl_request.push",
                            &json!({
                                "run_id": "cancel-4899",
                                "crawl_request_id": params["crawl_request"]["id"],
                                "lease_epoch": params["lease_epoch"],
                                "dataset": "manual",
                                "records": [{ "staged_secret": format!("bad-{secret}") }],
                            }),
                        )
                        .await;
                    assert!(pushed.get("result").is_some(), "push failed: {pushed}");
                    break;
                }
                client
                    .send(&json!({
                        "jsonrpc": "2.0",
                        "id": "finish-cancel",
                        "method": "run.finish",
                        "params": { "run_id": "cancel-4899" },
                    }))
                    .await;
                client
                    .send(&json!({
                        "jsonrpc": "2.0",
                        "method": "$/cancel",
                        "params": { "id": "finish-cancel" },
                    }))
                    .await;
                let cancelled = loop {
                    let line = client.lines.next_line().await.unwrap().unwrap();
                    let msg: Value = serde_json::from_str(&line).unwrap();
                    if msg["id"].as_str() == Some("finish-cancel") {
                        break msg;
                    }
                };
                assert_eq!(
                    cancelled["error"]["data"]["code"],
                    json!("call_cancelled"),
                    "explicit $/cancel must answer call_cancelled: {cancelled}"
                );
                let aborted = client
                    .call("run.abort", &json!({ "run_id": "cancel-4899" }))
                    .await;
                assert_eq!(
                    aborted["result"]["lifecycle"],
                    json!("stopped"),
                    "run.abort must stop the cancelled crawl: {aborted}"
                );
                client.finish_and_close().await;
            }
        );
        served.unwrap();
    });

    assert!(
        read_sqlite_rows(&env, "cancel-4899").is_empty(),
        "cancelled attempt must commit 0 rows"
    );
    env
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
            home: Home::new(env.home().to_owned())
                .with_browsers_path(Some(env.home().join("no-browser"))),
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
    let cancel_env = run_cancelled_attempt_commits_no_evidence(&secret);
    assert_eq!(
        canaries
            .leaks(&[
                Output::Path(&HomeLayout::of(env.home()).runs()),
                Output::Path(&HomeLayout::of(direct_env.home()).runs()),
                Output::Path(&HomeLayout::of(cancel_env.home()).runs()),
            ])
            .unwrap(),
        Vec::new(),
        "raw secret must never land anywhere in any Run folder"
    );

    let [rec] = committed_records["items"].as_slice() else {
        panic!("expected 1 committed record: {committed_records:?}");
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

fn observation_context_fields() -> Value {
    json!({
        "inv_num": {
            "locator": css(".inv-num"),
            "transform": { "kind": "number", "locale": "de-DE" },
        },
        "inv_bad_prec": {
            "locator": css(".inv-bad-prec"),
            "transform": { "kind": "number", "locale": "en-US" },
        },
        "inv_date": {
            "locator": css(".inv-date"),
            "transform": { "kind": "date", "locale": "de-DE" },
        },
        "inv_dt": {
            "locator": css(".inv-dt"),
            "transform": { "kind": "date_time", "locale": "de-DE", "time_zone": "Europe/Berlin" },
        },
        "printed_num": {
            "locator": css(".printed-num"),
            "transform": { "kind": "number", "locale": "de-DE" },
        },
        "printed_date": {
            "locator": css(".printed-date"),
            "transform": { "kind": "date", "locale": "de-DE" },
        },
        "printed_dt": {
            "locator": css(".printed-dt"),
            "transform": { "kind": "date_time", "locale": "en-US", "time_zone": "America/New_York" },
        },
        "bad_printed_date": {
            "locator": css(".bad-printed-date"),
            "transform": { "kind": "date", "locale": "de-DE" },
        },
        "no_tz_printed_dt": {
            "locator": css(".no-tz-printed-dt"),
            "transform": { "kind": "date_time", "locale": "en-US" },
        },
    })
}

fn observation_context_html(secret: &str) -> String {
    format!(
        "<!doctype html><html><head><title>Observation</title></head><body>\
         <data class=\"inv-num\" value=\"42.125\">9.999,99 €</data>\
         <data class=\"inv-bad-prec\" value=\"12345678901234567890.12\">1,00</data>\
         <time class=\"inv-date\" datetime=\"2026-02-01\">15. März 2020</time>\
         <time class=\"inv-dt\" datetime=\"2026-02-01T10:00\">15. März 2020, 08:00</time>\
         <span class=\"printed-num\">1.099,98 €</span>\
         <p class=\"printed-date\">1. Februar 2026</p>\
         <p class=\"printed-dt\">Feb 1, 2026, 3:05 PM</p>\
         <p class=\"bad-printed-date\">bad-{secret}</p>\
         <p class=\"no-tz-printed-dt\">Feb 1, 2026, 3:05 PM</p>\
         </body></html>"
    )
}

#[expect(
    clippy::disallowed_methods,
    reason = "integration test writes its own WARC fixture into TestEnv"
)]
fn write_warc_fixture(path: &std::path::Path, url: &str, html: &str, warc_date: Option<&str>) {
    let http = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\r\n{}",
        html.len(),
        html
    );
    let mut warc = String::from(
        "WARC/1.1\r\n\
         WARC-Type: response\r\n\
         WARC-Record-ID: <urn:uuid:00000000-0000-4000-8000-000000004900>\r\n",
    );
    if let Some(date) = warc_date {
        let _ = write!(warc, "WARC-Date: {date}\r\n");
    }
    let _ = write!(
        warc,
        "WARC-Target-URI: {url}\r\n\
         Content-Type: application/http; msgtype=response\r\n\
         Content-Length: {}\r\n\r\n{http}\r\n\r\n",
        http.len()
    );
    std::fs::write(path, warc).unwrap();
}

fn expected_observation_transforms(anchor: Option<&str>) -> Value {
    let with_anchor = |mut entry: Value| -> Value {
        if let Some(ts) = anchor {
            entry["anchor"] = json!(ts);
        }
        entry
    };
    json!([
        with_anchor(json!({
            "field": "/bad_printed_date",
            "text": "bad-%run_state.key_reference%",
            "transform": "date",
            "outcome": "failed",
            "reason": "not_parsed",
            "locale": "de-DE",
        })),
        {
            "field": "/inv_bad_prec",
            "text": "12345678901234567890.12",
            "transform": "number",
            "outcome": "failed",
            "reason": "not_parsed",
            "locale": "en-US",
        },
        {
            "field": "/inv_date",
            "text": "2026-02-01",
            "transform": "date",
            "outcome": "succeeded",
            "locale": "de-DE",
        },
        {
            "field": "/inv_dt",
            "text": "2026-02-01T10:00",
            "transform": "date_time",
            "outcome": "succeeded",
            "locale": "de-DE",
            "time_zone": "Europe/Berlin",
        },
        {
            "field": "/inv_num",
            "text": "42.125",
            "transform": "number",
            "outcome": "succeeded",
            "locale": "de-DE",
        },
        with_anchor(json!({
            "field": "/no_tz_printed_dt",
            "text": "Feb 1, 2026, 3:05 PM",
            "transform": "date_time",
            "outcome": "failed",
            "reason": "no_time_zone",
            "locale": "en-US",
        })),
        with_anchor(json!({
            "field": "/printed_date",
            "text": "1. Februar 2026",
            "transform": "date",
            "outcome": "succeeded",
            "locale": "de-DE",
        })),
        with_anchor(json!({
            "field": "/printed_dt",
            "text": "Feb 1, 2026, 3:05 PM",
            "transform": "date_time",
            "outcome": "succeeded",
            "locale": "en-US",
            "time_zone": "America/New_York",
        })),
        {
            "field": "/printed_num",
            "text": "1.099,98 €",
            "transform": "number",
            "outcome": "succeeded",
            "locale": "de-DE",
        },
    ])
}

#[expect(
    clippy::disallowed_methods,
    reason = "in-memory integration test runs on deterministic test Clock and Entropy (ADR 0059)"
)]
fn run_observation_crawl(
    env: &TestEnv,
    run_id: &str,
    wall_time: std::time::SystemTime,
    secret: &str,
    tiers: goodfetch_fetch_tier::FetchTiers,
    extra_crawl_params: &Value,
) -> (Vec<Value>, Value, Value, std::time::SystemTime) {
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
        std::ffi::OsString::from(secret),
    );
    let fields = observation_context_fields();
    let mut start_params = json!({
        "run_id": run_id,
        "seeds": [{ "url": "https://shop.test/item", "label": "product" }],
        "datasets": [],
        "declaration": {
            "labels": [{
                "name": "product",
                "extract": [{ "dataset": "items", "fields": fields }],
            }],
            "datasets": [{ "name": "items" }],
        },
        "settings": {
            "fetch": { "tier": "http" },
            "politeness": { "domain": { "delay": 0 } },
            "crawl": { "handler": { "concurrency": 1 } },
            "frontier": { "learning": false },
        },
    });
    // Only map `shop.test` to loopback on live in-memory crawls: under
    // `recording.mode: "replay"`, loopback `network.resolve` intentionally
    // bypasses replay to reach a local server live (ADR 0105), whereas replay
    // already answers from the archive before any DNS lookup.
    if extra_crawl_params.get("recording").is_none() {
        start_params["settings"]["network"] = json!({ "resolve": { "shop.test": ["127.0.0.1"] } });
        start_params["settings"]["egress"] = json!({ "private_ranges": ["shop.test"] });
    }
    if let Some(extra) = extra_crawl_params.as_object() {
        for (k, v) in extra {
            if k == "settings"
                && let Some(s) = v.as_object()
            {
                for (sk, sv) in s {
                    start_params["settings"][sk] = sv.clone();
                }
            } else {
                start_params[k] = v.clone();
            }
        }
    }
    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(wall_time);
        let dependencies = Dependencies {
            environment,
            keychain: goodfetch_engine::secrets::Keychain::absent(),
            home: Home::new(env.home().to_owned())
                .with_browsers_path(Some(env.home().join("no-browser"))),
            clock,
            entropy: Entropy::seeded(env.seed()),
            blocking: BlockingPolicy::Inline,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
        };
        let (network, dialer) = transport::in_memory();
        let (served, (records, projected, refused)) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            async {
                let mut client = RpcClient::connect(dialer, version).await;
                let started = client.call("crawl.start", &start_params).await;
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
                let records = client.read_records(run_id, "items").await;
                let projected = client
                    .call(
                        "dataset.page",
                        &json!({
                            "run_id": run_id,
                            "dataset": "items",
                            "columns": ["inv_num", "printed_date"],
                        }),
                    )
                    .await;
                let refused = client
                    .call(
                        "dataset.page",
                        &json!({ "run_id": run_id, "dataset": "forbidden_dataset" }),
                    )
                    .await;
                client.finish_and_close().await;
                (records, projected, refused)
            }
        );
        served.unwrap();
        (records, projected, refused, clock.wall())
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "in-memory integration test runs on deterministic test Clock and Entropy (ADR 0059)"
)]
fn run_direct_replay_page_read(
    env: &TestEnv,
    warc_path: &std::path::Path,
    wall_time: std::time::SystemTime,
    secret: &str,
) -> Value {
    let version = ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap();
    let identity = Identity {
        product: Product::Foxhound,
        product_version: version.clone(),
        channel: Channel::CratesIo,
    };
    let tiers = MemorySite::new(|_| Page::not_found()).tiers();
    let composition = goodfetch_foxhound::composition_with(tiers);
    let engine = Engine::new(identity, &composition).unwrap();
    let mut environment = BTreeMap::new();
    environment.insert(
        std::ffi::OsString::from(KEY_VARIABLE),
        std::ffi::OsString::from(secret),
    );
    let fields = observation_context_fields();
    goodfetch_test_support::runtime().block_on(async {
        let dependencies = Dependencies {
            environment,
            keychain: goodfetch_engine::secrets::Keychain::absent(),
            home: Home::new(env.home().to_owned())
                .with_browsers_path(Some(env.home().join("no-browser"))),
            clock: Clock::paused(wall_time),
            entropy: Entropy::seeded(env.seed()),
            blocking: BlockingPolicy::Inline,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
        };
        let (network, dialer) = transport::in_memory();
        let (served, read_reply) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            async {
                let mut client = RpcClient::connect(dialer, version).await;
                let started = client
                    .call(
                        "crawl.start",
                        &json!({
                            "run_id": "direct-replay-4900",
                            "seeds": [{ "url": "https://shop.test/item", "label": "item" }],
                            "datasets": [],
                            "labels": { "item": {} },
                            "recording": {
                                "mode": "replay",
                                "path": warc_path.to_str().unwrap(),
                            },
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
                let direct = loop {
                    let line = client.lines.next_line().await.unwrap().unwrap();
                    let msg: Value = serde_json::from_str(&line).unwrap();
                    if msg["method"] != "crawl_request.handle" {
                        continue;
                    }
                    let req_id = msg["id"].clone();
                    let page_id = msg["params"]["page_id"].as_str().unwrap();
                    let read = client
                        .call(
                            "page.read",
                            &json!({ "page_id": page_id, "fields": fields }),
                        )
                        .await;
                    client
                        .send(&json!({ "jsonrpc": "2.0", "id": req_id, "result": {} }))
                        .await;
                    break read;
                };
                let finished = client
                    .call("run.finish", &json!({ "run_id": "direct-replay-4900" }))
                    .await;
                assert!(
                    finished.get("result").is_some(),
                    "run.finish failed: {finished}"
                );
                client.finish_and_close().await;
                direct
            }
        );
        served.unwrap();
        read_reply
    })
}

fn assert_observation_values(values: &Value) {
    assert_eq!(values["inv_num"], json!(42.125));
    assert_eq!(values["inv_bad_prec"], Value::Null);
    assert_eq!(values["inv_date"], json!("2026-02-01"));
    assert_eq!(values["inv_dt"], json!("2026-02-01T10:00:00+01:00"));
    assert_eq!(values["printed_num"], json!(1099.98));
    assert_eq!(values["printed_date"], json!("2026-02-01"));
    assert_eq!(values["printed_dt"], json!("2026-02-01T15:05:00-05:00"));
    assert_eq!(values["bad_printed_date"], Value::Null);
    assert_eq!(values["no_tz_printed_dt"], Value::Null);
}

fn assert_dated_warc_replay(
    env: &TestEnv,
    html: &str,
    shifted_wall: std::time::SystemTime,
    secret: &str,
) {
    let recorded_iso = "2026-01-10T08:30:00Z";
    let warc_dated = env.home().join("dated.warc");
    write_warc_fixture(
        &warc_dated,
        "https://shop.test/item",
        html,
        Some("2026-01-10T08:30:00Z"),
    );
    let (dated_records, projected, refused, _) = run_observation_crawl(
        env,
        "replay-dated-4900",
        shifted_wall,
        secret,
        MemorySite::new(|_| Page::not_found()).tiers(),
        &json!({ "recording": { "mode": "replay", "path": warc_dated.to_str().unwrap() } }),
    );
    let [dated_rec] = dated_records.as_slice() else {
        panic!("expected 1 dated replay record: {dated_records:?}");
    };
    assert_observation_values(&dated_rec["value"]);
    assert_eq!(
        dated_rec["provenance"]["origin"],
        json!({ "kind": "response_recording", "recorded_at": recorded_iso })
    );
    assert!(dated_rec["provenance"].get("wall").is_none());
    assert!(dated_rec["provenance"].get("payment").is_none());
    assert_eq!(
        dated_rec["provenance"]["value_transforms"],
        expected_observation_transforms(Some(recorded_iso))
    );
    let typed_prov: goodfetch_protocol::foxhound::provenance::RecordProvenance =
        serde_json::from_value(dated_rec["provenance"].clone()).unwrap();
    assert_eq!(typed_prov.value_transforms.len(), 9);
    let projected_rec = &projected["result"]["records"][0];
    assert_eq!(
        projected_rec["value"],
        json!({ "inv_num": 42.125, "printed_date": "2026-02-01" })
    );
    assert_eq!(
        pointer_set(projected_rec["provenance"].get("value_transforms")),
        BTreeSet::from(["/inv_num".to_owned(), "/printed_date".to_owned()])
    );
    assert_eq!(
        projected_rec["provenance"]["value_transforms"][1]["anchor"],
        json!(recorded_iso)
    );
    assert_eq!(refused["error"]["data"]["code"], json!("dataset_unknown"));

    let direct_reply = run_direct_replay_page_read(env, &warc_dated, shifted_wall, secret);
    let direct_typed: goodfetch_protocol::page::read::PageRead =
        serde_json::from_value(direct_reply["result"].clone()).unwrap();
    assert_eq!(direct_reply["result"]["values"], dated_rec["value"]);
    assert_eq!(
        direct_reply["result"]["value_transforms"],
        dated_rec["provenance"]["value_transforms"]
    );
    assert_eq!(
        direct_reply["result"]["unread"],
        dated_rec["provenance"]["unread_fields"]
    );
    assert_eq!(direct_typed.value_transforms.len(), 9);
}

fn assert_undated_warc_replay(
    env: &TestEnv,
    html: &str,
    shifted_wall: std::time::SystemTime,
    secret: &str,
) {
    let warc_undated = env.home().join("undated.warc");
    write_warc_fixture(&warc_undated, "https://shop.test/item", html, None);
    let (undated_records, _, _, _) = run_observation_crawl(
        env,
        "replay-undated-4900",
        shifted_wall,
        secret,
        MemorySite::new(|_| Page::not_found()).tiers(),
        &json!({ "recording": { "mode": "replay", "path": warc_undated.to_str().unwrap() } }),
    );
    let [undated_rec] = undated_records.as_slice() else {
        panic!("expected 1 undated replay record: {undated_records:?}");
    };
    assert_observation_values(&undated_rec["value"]);
    assert!(
        undated_rec["provenance"].get("origin").is_none(),
        "undated WARC must keep origin absent: {}",
        undated_rec["provenance"]
    );
    assert!(undated_rec["provenance"].get("wall").is_none());
    assert!(undated_rec["provenance"].get("payment").is_none());
    assert_eq!(
        undated_rec["provenance"]["value_transforms"],
        expected_observation_transforms(None)
    );
}

fn assert_response_cache_hit(env: &TestEnv, html: &str, secret: &str) {
    let t1 = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_772_000_000);
    let t2 = t1 + std::time::Duration::from_hours(2);
    let t1_ts = jiff::Timestamp::try_from(t1).unwrap();
    let t2_ts = jiff::Timestamp::try_from(t2).unwrap();
    let html_seed = html.to_owned();
    let (seed_records, _, _, seed_clock_end) = run_observation_crawl(
        env,
        "cache-seed-4900",
        t1,
        secret,
        MemorySite::new(move |_| {
            Page::html(html_seed.clone()).with_header("cache-control", "public, max-age=86400")
        })
        .tiers(),
        &json!({ "settings": { "cache": { "mode": "revalidate" } } }),
    );
    let seed_end_ts = jiff::Timestamp::try_from(seed_clock_end).unwrap();
    assert_eq!(seed_records.len(), 1);
    assert!(seed_records[0]["provenance"].get("origin").is_none());
    let seed_anchor = seed_records[0]["provenance"]["value_transforms"][0]["anchor"]
        .as_str()
        .expect("live fetch must anchor localized date");
    let seed_ts: jiff::Timestamp = seed_anchor
        .parse()
        .unwrap_or_else(|err| panic!("invalid RFC 3339 anchor {seed_anchor:?}: {err}"));
    assert!(
        seed_anchor.ends_with('Z')
            && seed_anchor.starts_with("2026-02-25T")
            && seed_ts >= t1_ts
            && seed_ts <= seed_end_ts
            && seed_ts < t2_ts,
        "live fetch anchor must fall within [t1={t1_ts}, clock_end={seed_end_ts}] (< t2={t2_ts}), got {seed_anchor}"
    );
    assert_eq!(
        seed_records[0]["provenance"]["value_transforms"],
        expected_observation_transforms(Some(seed_anchor))
    );

    let (hit_records, _, _, _) = run_observation_crawl(
        env,
        "cache-hit-4900",
        t2,
        secret,
        MemorySite::new(|_| Page::not_found()).tiers(),
        &json!({ "settings": { "cache": { "mode": "revalidate" } } }),
    );
    let [hit_rec] = hit_records.as_slice() else {
        panic!("expected 1 cache-hit record: {hit_records:?}");
    };
    assert_observation_values(&hit_rec["value"]);
    assert_eq!(
        hit_rec["provenance"]["origin"]["kind"],
        json!("response_cache")
    );
    assert_eq!(
        hit_rec["provenance"]["origin"]["run_id"],
        json!("cache-seed-4900")
    );
    let cached_fetched_at = hit_rec["provenance"]["origin"]["fetched_at"]
        .as_str()
        .expect("cache origin must report fetched_at");
    let cached_ts: jiff::Timestamp = cached_fetched_at
        .parse()
        .unwrap_or_else(|err| panic!("invalid RFC 3339 fetched_at {cached_fetched_at:?}: {err}"));
    assert!(
        cached_fetched_at.ends_with('Z')
            && cached_fetched_at.starts_with("2026-02-25T")
            && cached_ts >= t1_ts
            && cached_ts <= seed_end_ts
            && cached_ts <= seed_ts
            && cached_ts < t2_ts,
        "cache fetched_at must stay within seed window [t1={t1_ts}, seed={seed_ts}] (< t2={t2_ts}), got {cached_fetched_at}"
    );
    assert!(hit_rec["provenance"].get("wall").is_none());
    assert!(hit_rec["provenance"].get("payment").is_none());
    assert_eq!(
        hit_rec["provenance"]["value_transforms"],
        expected_observation_transforms(Some(cached_fetched_at))
    );
}

/// Preserves original observation context (`anchor`, `origin`) across WARC
/// replay under a shifted wall clock, Response cache hits, and unknown
/// observation times (WARC lacking `WARC-Date` and HTTP `Date`), while keeping
/// invariant values unanchored, unavailable Wall/payment/origin facts absent,
/// sensitive failed inputs masked, and direct `page.read` / committed
/// `RecordProvenance` / SDK deserialization / projected views consistent
/// (#4900).
///
/// Covers: `operation:page.read`, `operation:crawl.start`, `operation:run.records`, `operation:dataset.page`
#[test]
fn localized_observation_context_survives_replay_cache_and_unknown_times() {
    let mut canaries = Canaries::new(4900);
    let secret = canaries.plant(SecretKind::RunDataKey).value().to_owned();
    let html = observation_context_html(&secret);
    let shifted_wall = std::time::UNIX_EPOCH + std::time::Duration::from_hours(493_404);

    let env_dated = TestEnv::new();
    env_dated.user_configuration(&format!(
        "run_state.key_reference = \"env:{KEY_VARIABLE}\"\n"
    ));
    assert_dated_warc_replay(&env_dated, &html, shifted_wall, &secret);

    let env_undated = TestEnv::new();
    env_undated.user_configuration(&format!(
        "run_state.key_reference = \"env:{KEY_VARIABLE}\"\n"
    ));
    assert_undated_warc_replay(&env_undated, &html, shifted_wall, &secret);

    let env_cache = TestEnv::new();
    env_cache.user_configuration(&format!(
        "run_state.key_reference = \"env:{KEY_VARIABLE}\"\n"
    ));
    assert_response_cache_hit(&env_cache, &html, &secret);

    assert_eq!(
        canaries
            .leaks(&[
                Output::Path(&HomeLayout::of(env_dated.home()).runs()),
                Output::Path(&HomeLayout::of(env_undated.home()).runs()),
                Output::Path(&HomeLayout::of(env_cache.home()).runs()),
            ])
            .unwrap(),
        Vec::new(),
        "raw secret must never land anywhere in any Run folder"
    );
}
