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
