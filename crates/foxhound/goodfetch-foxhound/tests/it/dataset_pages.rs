//! `dataset.list` and `dataset.page` on Foxhound's executable over stdio
//! (spec #593's seam: the protocol, with a test program as the Client; ADRs
//! 0031 and 0103): a crawl's Datasets listed with their schema, their key
//! and their committed, dropped and rejected counts, and a Dataset's
//! Records paged by key, filtered, sorted and narrowed to columns in the
//! engine, a page never repeating or skipping a Record while the crawl
//! commits more.

#![expect(
    clippy::disallowed_methods,
    reason = "integration tests directly edit run-state SQLite rows"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::accounts::{AccountsStore, TokenScope};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::daemon::{DaemonEnd, DaemonOptions, Drain, Holds};
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::ops::Ops;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::tasks::BlockingPolicy;
use goodfetch_engine::transport::{
    self, ConnectionReader, ConnectionWriter, InMemoryDialer, Network,
};
use goodfetch_engine::{Channel, Dependencies, Engine, Identity};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{HELLO, ProductVersion, Surface};
use goodfetch_protocol::daemon::DaemonEndpoint;
use goodfetch_protocol::foxhound::dataset_view::DATASET_PAGE;
use goodfetch_test_client::{Hello, HomeLayout};
use goodfetch_test_support::TestEnv;
use jiff::Timestamp;
use rusqlite::Connection;
use secrecy::SecretString;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use crate::frontier::{Inside, crawl_from};
use crate::site::Site;

/// The Datasets the crawls declare: `books`, with a schema requiring
/// `title` and `isbn` and keyed by `isbn`, and `notes`, with neither.
fn declared() -> Value {
    json!([
        {
            "name": "books",
            "schema": {
                "type": "object",
                "required": ["title", "isbn"],
                "properties": {
                    "title": { "type": "string" },
                    "isbn": { "type": "string" },
                    "price": { "type": "number" },
                },
            },
            "key": ["isbn"],
        },
        { "name": "notes" },
    ])
}

/// `ctx.push(dataset, record)` from the attempt `handle` gave: its reply.
fn push(inside: &mut Inside<'_>, handle: &Value, dataset: &str, data: &Value) -> Value {
    inside.call(
        "crawl_request.push",
        &json!({
            "run_id": handle["run_id"],
            "crawl_request_id": handle["crawl_request"]["id"],
            "lease_epoch": handle["lease_epoch"],
            "dataset": dataset,
            "records": [data],
        }),
    )
}

/// The seeds `/1` to `/n` of `site`.
fn seeds(site: &Site, n: u64) -> Value {
    (1..=n)
        .map(|page| json!({ "url": site.page(&format!("/{page}")), "label": "page" }))
        .collect()
}

/// Settings under which each attempt's Records are committed as it ends: at
/// `batch` a reader sees a Record only once its batch is written, and these
/// tests read while the crawl commits (ADR 0142).
fn at_full() -> Value {
    json!({ "run_state": { "durability": "full" } })
}

/// The request number of the crawl request `handle` gave, from its URL.
fn page_of(handle: &Value) -> u64 {
    handle["crawl_request"]["url"]
        .as_str()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

/// Each Record of a `dataset.page` reply as `(number, value)`.
fn read(reply: &Value) -> Vec<(u64, Value)> {
    reply["result"]["records"]
        .as_array()
        .unwrap_or_else(|| panic!("{reply}"))
        .iter()
        .map(|record| (record["number"].as_u64().unwrap(), record["value"].clone()))
        .collect()
}

/// A crawl's Datasets are listed in the order declared, each with its
/// JSON Schema, its key and how many Records were committed, dropped and
/// rejected, while the crawl runs and once it ended.
///
/// Covers: `story:12-204`, `operation:dataset.list`
#[test]
fn a_crawls_datasets_list_their_schema_key_and_committed_dropped_and_rejected_counts() {
    let env = TestEnv::new();
    let site = Site::start(&env);
    let mut engine = site.engine(&env);
    let mut live = Value::Null;
    let report = crawl_from(
        &mut engine,
        &json!({ "run_id": "listed", "seeds": seeds(&site, 3), "datasets": declared(), "settings": at_full(), "labels": { "page": {} } }),
        &mut |inside, handle| {
            let n = page_of(handle);
            if n == 3 {
                live = inside.call("dataset.list", &json!({ "run_id": "listed" }));
            }
            let isbn = format!("isbn-{n}");
            push(
                inside,
                handle,
                "books",
                &json!({ "title": "Dune", "isbn": isbn }),
            );
            push(inside, handle, "books", &json!({ "title": "No isbn" }));
            if n == 1 {
                push(inside, handle, "notes", &json!({ "text": "one" }));
            }
            json!({ "result": {} })
        },
    );
    let ended = engine.call(
        "list",
        "dataset.list",
        &json!({ "run_id": "listed" }),
        &mut |_| None,
    );
    assert!(engine.finished());

    let books = |committed: u64, rejected: u64| {
        json!({
            "name": "books",
            "schema": declared()[0]["schema"],
            "key": ["isbn"],
            "committed": committed,
            "dropped": 0,
            "rejected": rejected,
        })
    };
    let notes = json!({ "name": "notes", "key": [], "committed": 1, "dropped": 0, "rejected": 0 });
    assert_eq!(
        (
            &report["result"]["lifecycle"],
            &live["result"],
            &ended["result"]
        ),
        (
            &json!("finished"),
            &json!({ "datasets": [books(2, 2), notes] }),
            &json!({ "datasets": [books(3, 3), notes] }),
        )
    );
}

/// Pages read while the crawl commits more Records, sorted by a field the
/// commits do not follow, read each Record committed when the first page
/// was read once, none twice and none after `through`, in the sort's
/// order; Records committed meanwhile wait for a new first page.
///
/// Covers: `story:12-205`, `operation:dataset.page`
#[test]
fn paging_by_key_under_concurrent_commits_never_repeats_or_skips_a_record() {
    let env = TestEnv::new();
    let site = Site::start(&env);
    let mut engine = site.engine(&env);
    // Each request's Record takes a rank no order of numbers follows, two of
    // them sharing one, and request 5's has none.
    let rank = |n: u64| (n * 7) % 11;
    let mut pages: Vec<Value> = Vec::new();
    let report = crawl_from(
        &mut engine,
        &json!({ "run_id": "paged", "seeds": seeds(&site, 20), "datasets": declared(), "settings": at_full(), "labels": { "page": {} } }),
        &mut |inside, handle| {
            let n = page_of(handle);
            if n >= 9
                && pages
                    .last()
                    .is_none_or(|page| page["result"].get("next").is_some())
            {
                let mut params = json!({
                    "run_id": "paged",
                    "dataset": "books",
                    "sort": { "field": "rank", "direction": "ascending" },
                    "limit": 3,
                });
                if let Some(last) = pages.last() {
                    params["after"] = last["result"]["next"].clone();
                    params["through"] = last["result"]["through"].clone();
                }
                pages.push(inside.call("dataset.page", &params));
            }
            let mut book = json!({ "title": format!("Book {n}"), "isbn": format!("{n}") });
            if n != 5 {
                book["rank"] = json!(rank(n) / 2);
            }
            push(inside, handle, "books", &book);
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());

    let through: BTreeSet<String> = pages
        .iter()
        .map(|page| page["result"]["through"].to_string())
        .collect();
    let numbers: Vec<u64> = pages
        .iter()
        .flat_map(|page| read(page).into_iter().map(|(number, _)| number))
        .collect();
    // Every page reads through the number the first page answered, the
    // Records committed before request 9's handler read it, fewer than the
    // crawl's 20: ranks
    // (n*7 % 11) / 2, request 5 having none, sorted by rank, then by number.
    let first = pages[0]["result"]["through"].as_u64().unwrap();
    assert!((1..20).contains(&first), "{}", pages[0]);
    let mut expected: Vec<(Option<u64>, u64)> = (1..=first)
        .map(|n| ((n != 5).then(|| rank(n) / 2), n))
        .collect();
    expected.sort_by_key(|&(rank, number)| (rank.is_none(), rank, number));
    assert_eq!(
        (&report["result"]["lifecycle"], through, numbers),
        (
            &json!("finished"),
            BTreeSet::from([first.to_string()]),
            expected
                .into_iter()
                .map(|(_, number)| number)
                .collect::<Vec<_>>(),
        )
    );
}

/// Filters, a descending sort and columns run in the engine: a page holds
/// only the Records that meet every field condition and the `wall`
/// filter, in the sort's order with those lacking the field last, each
/// value holding only the columns asked for. A Dataset the crawl does not
/// declare is refused with `dataset_unknown`, and a `limit` past 1000 or a
/// field holding `"` with `invalid_params`.
///
/// Covers: `story:12-205`, `operation:dataset.page`, `error:dataset_unknown`
#[test]
fn filters_sorts_and_columns_run_in_the_engine() {
    let env = TestEnv::new();
    let site = Site::start(&env);
    let mut engine = site.engine(&env);
    let books = [
        json!({ "title": "Dune", "isbn": "1", "price": 9.5, "lang": "en" }),
        json!({ "title": "Dune Messiah", "isbn": "2", "price": 12, "lang": "en" }),
        json!({ "title": "الخيميائي", "isbn": "3", "price": 7, "lang": "ar" }),
        json!({ "title": "Children of Dune", "isbn": "4", "lang": "en" }),
    ];
    let report = crawl_from(
        &mut engine,
        &json!({ "run_id": "filtered", "seeds": seeds(&site, 1), "datasets": declared(), "labels": { "page": {} } }),
        &mut |inside, handle| {
            for book in &books {
                push(inside, handle, "books", book);
            }
            json!({ "result": {} })
        },
    );
    let mut page = |params: Value| {
        let mut params = params;
        params["run_id"] = json!("filtered");
        params["dataset"] = params.get("dataset").cloned().unwrap_or(json!("books"));
        engine.call("page", "dataset.page", &params, &mut |_| None)
    };
    let contains_dune = page(json!({
        "filter": { "fields": [{ "field": "title", "op": "contains", "text": "Dune" }] },
        "sort": { "field": "price", "direction": "descending" },
        "columns": ["title", "price"],
    }));
    let english_without_wall = page(json!({
        "filter": {
            "fields": [{ "field": "lang", "op": "equals", "value": "en" }],
            "wall": "without",
        },
        "columns": ["isbn"],
    }));
    let with_wall = page(json!({ "filter": { "wall": "with" } }));
    let unknown = page(json!({ "dataset": "bokks" }));
    let too_many = page(json!({ "limit": 1001 }));
    let quoted = page(json!({ "sort": { "field": "a\"b", "direction": "ascending" } }));
    assert!(engine.finished());

    assert_eq!(
        (
            &report["result"]["lifecycle"],
            read(&contains_dune),
            &contains_dune["result"]["next"],
            read(&english_without_wall),
            read(&with_wall),
            &unknown["error"]["data"]["code"],
            &too_many["error"]["code"],
            &quoted["error"]["code"],
        ),
        (
            &json!("finished"),
            vec![
                (2, json!({ "title": "Dune Messiah", "price": 12 })),
                (1, json!({ "title": "Dune", "price": 9.5 })),
                (4, json!({ "title": "Children of Dune" })),
            ],
            &Value::Null,
            vec![
                (1, json!({ "isbn": "1" })),
                (2, json!({ "isbn": "2" })),
                (4, json!({ "isbn": "4" }))
            ],
            vec![],
            &json!("dataset_unknown"),
            &json!(-32602),
            &json!(-32602),
        )
    );
}

/// Paging across equal keys, a present JSON null, and a missing sort field
/// works in both directions with the `number` tie-breaker and ignores appends
/// above `through`. Deleting a field-sorted anchor returns
/// `dataset_position_expired` both when later rows remain and when none remain,
/// while a fresh first page succeeds, `sort: None` continues by number after
/// the consumed anchor expires, and a present last anchor still returns an
/// empty final page.
///
/// Covers: `operation:dataset.page`, `error:dataset_position_expired`
#[test]
fn sparse_null_missing_and_deleted_sort_anchors_behave_unambiguously() {
    let env = TestEnv::new();
    let site = Site::start(&env);
    let mut engine = site.engine(&env);
    let mut asc_pages: Vec<Value> = Vec::new();
    let mut desc_pages: Vec<Value> = Vec::new();
    let report = crawl_from(
        &mut engine,
        &json!({
            "run_id": "sparse-expiry",
            "seeds": seeds(&site, 2),
            "datasets": declared(),
            "settings": at_full(),
            "labels": { "page": {} },
        }),
        &mut |inside, handle| {
            let n = page_of(handle);
            if n == 1 {
                for note in [
                    json!({ "rank": 20 }),
                    json!({ "rank": 10 }),
                    json!({ "rank": 10 }),
                    json!({ "rank": null }),
                    json!({ "other": "missing" }),
                    json!({ "rank": null }),
                ] {
                    push(inside, handle, "notes", &note);
                }
            } else if n == 2 {
                // Capture first page before pushing record 7 (rank: 5), then push 7
                // and verify all remaining pages bound through=6 ignore record 7.
                let first_asc = inside.call(
                    "dataset.page",
                    &json!({
                        "run_id": "sparse-expiry",
                        "dataset": "notes",
                        "sort": { "field": "rank", "direction": "ascending" },
                        "limit": 2,
                    }),
                );
                let first_desc = inside.call(
                    "dataset.page",
                    &json!({
                        "run_id": "sparse-expiry",
                        "dataset": "notes",
                        "sort": { "field": "rank", "direction": "descending" },
                        "limit": 2,
                    }),
                );
                asc_pages.push(first_asc);
                desc_pages.push(first_desc);
                // Append above `through = 6` with rank 5 (would sort first in ASC).
                push(inside, handle, "notes", &json!({ "rank": 5 }));
            }
            json!({ "result": {} })
        },
    );
    assert_eq!(report["result"]["lifecycle"], json!("finished"));

    // Finish paging ASC and DESC within `through = 6` after record 7 committed.
    for (pages, direction) in [
        (&mut asc_pages, "ascending"),
        (&mut desc_pages, "descending"),
    ] {
        while let Some(next) = pages.last().and_then(|p| p["result"].get("next")).cloned() {
            let through = pages[0]["result"]["through"].clone();
            let reply = engine.call(
                "page",
                "dataset.page",
                &json!({
                    "run_id": "sparse-expiry",
                    "dataset": "notes",
                    "after": next,
                    "through": through,
                    "sort": { "field": "rank", "direction": direction },
                    "limit": 2,
                }),
                &mut |_| None,
            );
            pages.push(reply);
        }
    }

    let asc_numbers: Vec<u64> = asc_pages
        .iter()
        .flat_map(|p| read(p).into_iter().map(|(n, _)| n))
        .collect();
    let desc_numbers: Vec<u64> = desc_pages
        .iter()
        .flat_map(|p| read(p).into_iter().map(|(n, _)| n))
        .collect();
    assert_eq!(asc_numbers, vec![2, 3, 1, 4, 5, 6]);
    assert_eq!(desc_numbers, vec![1, 2, 3, 4, 5, 6]);

    // Delete anchor 3 (second in ASC order; later rows 1, 4, 5, 6 remain).
    let run_file = HomeLayout::of(env.home()).run_file("sparse-expiry");
    {
        let conn = Connection::open(&run_file).unwrap();
        conn.execute(
            "DELETE FROM records WHERE dataset = 'notes' AND number = 3",
            [],
        )
        .unwrap();
    }

    let expired_with_later = engine.call(
        "expired-later",
        "dataset.page",
        &json!({
            "run_id": "sparse-expiry",
            "dataset": "notes",
            "after": 3,
            "through": 6,
            "sort": { "field": "rank", "direction": "ascending" },
            "limit": 2,
        }),
        &mut |_| None,
    );
    assert_eq!(
        expired_with_later["error"]["data"]["code"],
        json!("dataset_position_expired"),
        "{expired_with_later}"
    );
    assert_eq!(
        expired_with_later["error"]["data"]["dataset"],
        json!("notes")
    );
    assert_eq!(expired_with_later["error"]["data"]["after"], json!(3));
    assert!(
        expired_with_later["error"]["data"]["fix"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "{expired_with_later}"
    );

    // Fresh first page succeeds without retaining the deleted key.
    let fresh = engine.call(
        "fresh",
        "dataset.page",
        &json!({
            "run_id": "sparse-expiry",
            "dataset": "notes",
            "through": 6,
            "sort": { "field": "rank", "direction": "ascending" },
            "limit": 2,
        }),
        &mut |_| None,
    );
    assert_eq!(
        read(&fresh).into_iter().map(|(n, _)| n).collect::<Vec<_>>(),
        vec![2, 1]
    );

    // Number-ordered continuation succeeds after only the consumed anchor expired.
    let by_number = engine.call(
        "by-number",
        "dataset.page",
        &json!({
            "run_id": "sparse-expiry",
            "dataset": "notes",
            "after": 3,
            "through": 6,
            "limit": 10,
        }),
        &mut |_| None,
    );
    assert_eq!(
        read(&by_number)
            .into_iter()
            .map(|(n, _)| n)
            .collect::<Vec<_>>(),
        vec![4, 5, 6]
    );

    // Delete anchor 6 (last row in ASC order, NO later rows remain).
    {
        let conn = Connection::open(&run_file).unwrap();
        conn.execute(
            "DELETE FROM records WHERE dataset = 'notes' AND number = 6",
            [],
        )
        .unwrap();
    }
    let expired_no_later = engine.call(
        "expired-end",
        "dataset.page",
        &json!({
            "run_id": "sparse-expiry",
            "dataset": "notes",
            "after": 6,
            "through": 6,
            "sort": { "field": "rank", "direction": "ascending" },
            "limit": 2,
        }),
        &mut |_| None,
    );
    assert_eq!(
        expired_no_later["error"]["data"]["code"],
        json!("dataset_position_expired"),
        "{expired_no_later}"
    );
    assert_eq!(expired_no_later["error"]["data"]["after"], json!(6));

    // Contrast actual end of data: anchor 5 is still present and nothing follows it.
    let actual_end = engine.call(
        "actual-end",
        "dataset.page",
        &json!({
            "run_id": "sparse-expiry",
            "dataset": "notes",
            "after": 5,
            "through": 6,
            "sort": { "field": "rank", "direction": "ascending" },
            "limit": 2,
        }),
        &mut |_| None,
    );
    assert_eq!(read(&actual_end), vec![]);
    assert!(
        actual_end["result"].get("next").is_none(),
        "actual end of data must omit `next`: {actual_end}"
    );
    assert!(engine.finished());
}

struct PageDaemonAlwaysPick;

impl goodfetch_engine::daemon::Succession for PageDaemonAlwaysPick {
    fn is_pick(&self) -> bool {
        true
    }

    fn begin_handover(&self) -> Box<dyn Send> {
        Box::new(())
    }
}

/// Revocation refuses `dataset.page` with `token_not_authorized` before
/// exposing whether a sort position exists, and `dataset.page` is cancellable
/// in flight via `$/cancel`.
///
/// Covers: `operation:dataset.page`, `error:token_not_authorized`, `error:call_cancelled`
#[test]
fn revoked_reader_refuses_dataset_page_before_position_and_cancel_works() {
    const _: () = assert!(DATASET_PAGE.cancellable, "dataset.page must be cancellable");

    const DAEMON_TOKEN: &str = "page-auth-daemon-token";
    const READER_TOKEN: &str = "page-auth-reader-token";
    const PRODUCT_VERSION: &str = env!("CARGO_PKG_VERSION");

    struct LineClient {
        lines: tokio::io::Lines<BufReader<ConnectionReader>>,
        writer: ConnectionWriter,
    }

    impl LineClient {
        async fn connect(dialer: &InMemoryDialer, token: &str) -> Self {
            let (reader, writer) = dialer.connect().await.unwrap().split();
            let mut client = Self {
                lines: BufReader::new(reader).lines(),
                writer,
            };
            let hello = Hello::needing(Product::Foxhound)
                .surface(Surface::Rust)
                .with(|params| {
                    params.product_version = ProductVersion::parse(PRODUCT_VERSION).unwrap();
                    params.token = Some(token.to_owned());
                })
                .params();
            let greeted = client.call("hello", HELLO, hello).await;
            assert!(greeted.get("result").is_some(), "hello failed: {greeted}");
            client
        }

        async fn send_raw(&mut self, value: Value) {
            let line = format!("{value}\n");
            self.writer.write_all(line.as_bytes()).await.unwrap();
            self.writer.flush().await.unwrap();
        }

        async fn next_json(&mut self) -> Value {
            let line = self
                .lines
                .next_line()
                .await
                .unwrap()
                .expect("daemon connection remained open");
            serde_json::from_str(&line).unwrap()
        }

        async fn call(&mut self, id: &str, method: &str, params: Value) -> Value {
            self.send_raw(json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params,
            }))
            .await;
            self.next_json().await
        }
    }

    let env = TestEnv::new();
    let site = Site::start(&env);
    {
        let mut engine = site.engine(&env);
        let report = crawl_from(
            &mut engine,
            &json!({
                "run_id": "page-auth",
                "seeds": seeds(&site, 1),
                "datasets": declared(),
                "settings": at_full(),
                "labels": { "page": {} },
            }),
            &mut |inside, handle| {
                push(inside, handle, "notes", &json!({ "rank": 1 }));
                push(inside, handle, "notes", &json!({ "rank": 2 }));
                json!({ "result": {} })
            },
        );
        assert_eq!(report["result"]["lifecycle"], json!("finished"));
        assert!(engine.finished());
    }

    // Delete anchor 1 so an authorized caller would observe `dataset_position_expired`.
    let run_file = HomeLayout::of(env.home()).run_file("page-auth");
    {
        let conn = Connection::open(&run_file).unwrap();
        conn.execute(
            "DELETE FROM records WHERE dataset = 'notes' AND number = 1",
            [],
        )
        .unwrap();
    }

    let accounts_path = env.home().join("1").join("accounts-store.sqlite");
    let accounts = AccountsStore::open(&accounts_path, None).unwrap();
    let now: Timestamp = "2026-01-05T09:00:00Z".parse().unwrap();
    accounts
        .add_scoped_named_token(
            "page-reader",
            &SecretString::from(READER_TOKEN),
            TokenScope::ReadOnly,
            now,
        )
        .unwrap();
    let revocations = accounts.revocations();

    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse(PRODUCT_VERSION).unwrap(),
        channel: Channel::CratesIo,
    };
    let composition = goodfetch_foxhound::composition();
    let engine = Engine::new(identity, &composition).unwrap();

    let runtime = goodfetch_test_support::real_time_runtime();
    runtime.block_on(async {
        let (network, dialer) = transport::in_memory();
        let (listener, _) = Network::InMemory(network)
            .listen(Path::new("page-auth-daemon.sock"))
            .unwrap();
        let dependencies = Dependencies {
            environment: BTreeMap::new(),
            keychain: goodfetch_engine::secrets::Keychain::absent(),
            home: Home::new(env.home().to_owned()),
            clock: Clock::system(),
            entropy: Entropy::from_os().unwrap(),
            blocking: BlockingPolicy::Threads,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
        };
        let daemon_options = DaemonOptions {
            token: DAEMON_TOKEN.to_owned(),
            endpoint: DaemonEndpoint::Unix("page-auth-daemon.sock".into()),
            pid: 4244,
            idle_timeout: Duration::from_secs(600),
            keep_alive: false,
            holds: Holds::new(),
            succession: Arc::new(PageDaemonAlwaysPick),
            drain: Drain {
                asked: None,
                grace: Duration::from_secs(30),
            },
            install: None,
            ops: Ops::default(),
            websocket: None,
            live_view: None,
            accounts: Some(accounts),
            http_listener: None,
        };

        let scenario = async {
            let mut reader = LineClient::connect(&dialer, READER_TOKEN).await;
            // Revoke before calling `dataset.page` with an expired anchor.
            revocations.mark_revoked("page-reader");
            let refused = reader
                .call(
                    "revoked-page",
                    "dataset.page",
                    json!({
                        "run_id": "page-auth",
                        "dataset": "notes",
                        "after": 1,
                        "through": 2,
                        "sort": { "field": "rank", "direction": "ascending" },
                        "limit": 2,
                    }),
                )
                .await;
            assert_eq!(
                refused["error"]["data"]["code"],
                json!("token_not_authorized"),
                "revoked reader must not learn whether position exists: {refused}"
            );
            assert_eq!(refused["error"]["data"]["reason"], json!("revoked"));
            assert!(
                refused["error"]["data"].get("after").is_none(),
                "revoked refusal must leak no position: {refused}"
            );
            assert!(
                refused["error"]["data"].get("dataset").is_none(),
                "revoked refusal must leak no dataset details: {refused}"
            );

            // Verify in-flight cancellation of `dataset.page` via `$/cancel`:
            // hold an EXCLUSIVE SQLite lock on `run.sqlite` so `dataset.page`'s
            // blocking read waits inside SQLite's busy timeout while `$/cancel`
            // aborts the call cleanly.
            let mut admin = LineClient::connect(&dialer, DAEMON_TOKEN).await;
            let lock_conn = Connection::open(&run_file).unwrap();
            lock_conn
                .execute_batch(
                    "PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE; DELETE FROM records WHERE number = -1;",
                )
                .unwrap();

            admin
                .send_raw(json!({
                    "jsonrpc": "2.0",
                    "id": "cancel-page",
                    "method": "dataset.page",
                    "params": {
                        "run_id": "page-auth",
                        "dataset": "notes",
                        "limit": 2,
                    },
                }))
                .await;
            // Synchronize deterministically on the same ordered connection:
            // `engine.info` cannot answer until the daemon has already parsed
            // and registered `cancel-page` in flight (where it blocks on
            // `lock_conn`'s EXCLUSIVE SQLite lock).
            let barrier = admin
                .call("sync-cancel-page", "engine.info", json!({}))
                .await;
            assert_eq!(barrier["id"], json!("sync-cancel-page"), "{barrier}");
            assert!(barrier.get("result").is_some(), "{barrier}");
            admin
                .send_raw(json!({
                    "jsonrpc": "2.0",
                    "method": "$/cancel",
                    "params": { "id": "cancel-page" },
                }))
                .await;
            let cancelled = admin.next_json().await;
            lock_conn
                .execute_batch("ROLLBACK; PRAGMA locking_mode = NORMAL;")
                .unwrap();
            drop(lock_conn);

            assert_eq!(cancelled["id"], json!("cancel-page"), "{cancelled}");
            assert_eq!(
                cancelled["error"]["data"]["code"],
                json!("call_cancelled"),
                "in-flight dataset.page must answer call_cancelled: {cancelled}"
            );

            drop(reader);
            let stopped = admin.call("stop-daemon", "daemon.stop", json!({})).await;
            assert!(stopped.get("error").is_none(), "{stopped}");
        };

        let (served, ()) = tokio::join!(
            engine.run_daemon(listener, dependencies, daemon_options),
            scenario
        );
        assert!(
            matches!(served, DaemonEnd::Stopped),
            "expected DaemonEnd::Stopped, got {served:?}"
        );
    });
}
