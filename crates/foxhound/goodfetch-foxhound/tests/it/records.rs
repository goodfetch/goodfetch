//! Run conformance cases of `run.records` on Foxhound's executable over
//! stdio (spec #581's seam: the protocol; ADRs 0008 and 0103): a reader
//! reads a Dataset's committed Records from the first, each in a `$/record`
//! notification under the credits it grants, follows the Run live and
//! answers once the Run ended and every Record is read; `after` resumes a
//! reader from the last number it handled, so a reader that disconnects
//! and reconnects sees each Record once; and a reader that grants no
//! credit never holds the crawl back, which commits and ends without it;
//! `through` bounds a reader of a live Run, which answers once it read
//! through that number.
//! Each crawl's handler answers with one Record of `pages` per request,
//! so no call of its own interleaves with the reader's notifications.

#![expect(
    clippy::disallowed_methods,
    reason = "integration tests directly edit run-state SQLite rows"
)]

use std::collections::{BTreeMap, VecDeque};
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
use goodfetch_test_client::{Attached, Hello, HomeLayout};
use goodfetch_test_support::TestEnv;
use jiff::Timestamp;
use rusqlite::Connection;
use secrecy::SecretString;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use crate::site::Site;

/// An Attached engine and what it sent, sorted: each reader's Records by
/// its call's id, each reply by its id, and the crawl requests not yet
/// answered.
struct Session {
    engine: Attached,
    records: BTreeMap<String, Vec<Value>>,
    replies: BTreeMap<String, Value>,
    requests: VecDeque<Value>,
}

impl Session {
    fn new(engine: Attached) -> Self {
        Self {
            engine,
            records: BTreeMap::new(),
            replies: BTreeMap::new(),
            requests: VecDeque::new(),
        }
    }

    /// Sends the call `id`.
    fn send(&mut self, id: &str, method: &str, params: &Value) {
        self.engine
            .send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
    }

    /// Starts a crawl `run_id` of `pages` seeds declaring `pages`, one
    /// request at a time, and waits for its start's answer.
    fn crawl(&mut self, site: &Site, run_id: &str, pages: usize) {
        let seeds: Vec<Value> = (1..=pages)
            .map(|page| json!({ "url": site.page(&format!("/{page}")), "label": "page" }))
            .collect();
        self.send(
            "start",
            "crawl.start",
            &json!({
                "run_id": run_id,
                "seeds": seeds,
                "datasets": [{ "name": "pages" }],
                "settings": { "crawl": { "handler": { "concurrency": 1 } } },
                "labels": { "page": {} },
            }),
        );
        self.until(|session| session.replies.contains_key("start"));
        assert_eq!(
            self.replies["start"]["result"]["run_id"],
            json!(run_id),
            "{}",
            self.replies["start"]
        );
    }

    /// Opens the reader `id` of `pages` on `run_id`, after `after` when
    /// given.
    fn read(&mut self, id: &str, run_id: &str, after: Option<u64>) {
        let mut params = json!({ "run_id": run_id, "dataset": "pages" });
        if let Some(after) = after {
            params["after"] = json!(after);
        }
        self.send(id, "run.records", &params);
    }

    /// Grants the reader `id` `credits` more Records.
    fn credit(&mut self, id: &str, credits: u32) {
        self.engine.send(&json!({
            "jsonrpc": "2.0", "method": "$/credit", "params": { "id": id, "credits": credits },
        }));
    }

    /// Cancels the call `id`.
    fn cancel(&mut self, id: &str) {
        self.engine
            .send(&json!({ "jsonrpc": "2.0", "method": "$/cancel", "params": { "id": id } }));
    }

    /// Reads the engine's messages until `done` holds.
    fn until(&mut self, done: impl Fn(&Self) -> bool) {
        while !done(self) {
            let message = self.engine.next().expect("the engine closed");
            if message["method"] == "crawl_request.handle" {
                self.requests.push_back(message);
            } else if message["method"] == "$/record" {
                let id = message["params"]["id"].as_str().unwrap().to_owned();
                self.records
                    .entry(id)
                    .or_default()
                    .push(message["params"]["record"].clone());
            } else if let Some(id) = message["id"].as_str() {
                self.replies.insert(id.to_owned(), message);
            }
        }
    }

    /// Waits for the next crawl request, pushes one Record of `pages` naming
    /// its URL via `crawl_request.push`, and replies `{}`.
    fn answer_next(&mut self) {
        self.until(|session| !session.requests.is_empty());
        let request = self.requests.pop_front().unwrap();
        let params = &request["params"];
        let url = params["crawl_request"]["url"].clone();
        let push_id = format!("push-{}", request["id"]);
        self.send(
            &push_id,
            "crawl_request.push",
            &json!({
                "run_id": params["run_id"],
                "crawl_request_id": params["crawl_request"]["id"],
                "lease_epoch": params["lease_epoch"],
                "dataset": "pages",
                "records": [{ "url": url }],
            }),
        );
        self.until(|session| session.replies.contains_key(&push_id));
        let pushed = self.replies.remove(&push_id).unwrap();
        assert!(pushed.get("result").is_some(), "{pushed}");
        self.engine.send(&json!({
            "jsonrpc": "2.0", "id": request["id"],
            "result": {},
        }));
    }

    /// How many Records the reader `id` has read.
    fn read_by(&self, id: &str) -> usize {
        self.records.get(id).map_or(0, Vec::len)
    }

    /// `run.finish` of `run_id`, once every reader in `readers` answered
    /// too.
    fn finish(&mut self, run_id: &str, readers: &[&str]) -> Value {
        self.send("finish", "run.finish", &json!({ "run_id": run_id }));
        self.until(|session| {
            session.replies.contains_key("finish")
                && readers.iter().all(|id| session.replies.contains_key(*id))
        });
        self.replies["finish"].clone()
    }

    /// The Records the reader `id` read, each with its committed time
    /// checked as RFC 3339 and left out, and its Provenance, which
    /// `provenance.rs`'s cases read, left out.
    fn records_of(&self, id: &str) -> Vec<Value> {
        self.records
            .get(id)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|mut record| {
                let committed_at = record
                    .as_object_mut()
                    .unwrap()
                    .remove("committed_at")
                    .unwrap();
                record.as_object_mut().unwrap().remove("provenance");
                assert!(
                    committed_at.as_str().is_some_and(|at| at.ends_with('Z')),
                    "{committed_at}"
                );
                record
            })
            .collect()
    }
}

/// The Record of `pages` the crawl request `n` committed as number
/// `number`, as a reader reads it, its committed time and Provenance left
/// out.
fn page(site: &Site, number: u64, n: u64) -> Value {
    let url = site.page(&format!("/{n}"));
    json!({ "number": number, "value": { "url": url }, "request_id": n.to_string(), "url": url })
}

/// A reader opened once a Record has committed reads it all the same:
/// it starts at the Dataset's first Record. It then follows the live Run,
/// sent each later Record as it commits, before the Run ends, and answers
/// once the Run ended and every Record is read.
///
/// Covers: `story:6-271`, `story:6-268`, `operation:run.records`
#[test]
fn a_reader_reads_from_the_first_record_and_follows_the_live_run_to_its_end() {
    let env = TestEnv::new();
    let site = Site::start(&env);
    let mut session = Session::new(site.engine(&env));

    session.crawl(&site, "followed", 3);
    session.answer_next();
    session.until(|session| !session.requests.is_empty());
    session.read("reader", "followed", None);
    session.credit("reader", 10);
    session.until(|session| session.read_by("reader") == 1);
    let first = session.records_of("reader");
    session.answer_next();
    session.until(|session| session.read_by("reader") == 2);
    let answered_while_live = session.replies.contains_key("reader");
    session.answer_next();
    let finished = session.finish("followed", &["reader"]);
    let read = session.records_of("reader");
    let reply = session.replies["reader"]["result"].clone();
    assert!(session.engine.finished());

    assert_eq!(
        (
            &finished["result"]["lifecycle"],
            first,
            answered_while_live,
            read,
            reply
        ),
        (
            &json!("finished"),
            vec![page(&site, 1, 1)],
            false,
            vec![page(&site, 1, 1), page(&site, 2, 2), page(&site, 3, 3)],
            json!({ "count": 3, "last": 3 }),
        )
    );
}

/// A reader that disconnects after its first Record and reconnects with
/// `after` set to that Record's number, while the crawl goes on, reads
/// every Record once; a reader on another engine, once the Run ended,
/// resumes after a number and reads to the last Record.
///
/// Covers: `story:6-271`, `operation:run.records`
#[test]
fn a_reader_that_reconnects_after_a_number_reads_each_record_once() {
    let env = TestEnv::new();
    let site = Site::start(&env);
    let mut session = Session::new(site.engine(&env));

    session.crawl(&site, "resumed", 4);
    session.read("first", "resumed", None);
    session.credit("first", 1);
    session.answer_next();
    session.answer_next();
    session.until(|session| session.read_by("first") == 1);
    let last_read = session.records_of("first")[0]["number"].as_u64().unwrap();
    session.cancel("first");
    session.until(|session| session.replies.contains_key("first"));
    session.read("again", "resumed", Some(last_read));
    session.credit("again", 10);
    session.answer_next();
    session.answer_next();
    let finished = session.finish("resumed", &["again"]);
    let mut read = session.records_of("first");
    read.extend(session.records_of("again"));
    let again = session.replies["again"]["result"].clone();
    assert!(session.engine.finished());

    let mut later = Session::new(site.engine(&env));
    later.read("ended", "resumed", Some(2));
    later.credit("ended", 10);
    later.until(|session| session.replies.contains_key("ended"));
    let ended = (
        later.records_of("ended"),
        later.replies["ended"]["result"].clone(),
    );
    assert!(later.engine.finished());

    assert_eq!(
        (&finished["result"]["lifecycle"], read, again, ended),
        (
            &json!("finished"),
            vec![
                page(&site, 1, 1),
                page(&site, 2, 2),
                page(&site, 3, 3),
                page(&site, 4, 4)
            ],
            json!({ "count": 3, "last": 4 }),
            (
                vec![page(&site, 3, 3), page(&site, 4, 4)],
                json!({ "count": 2, "last": 4 })
            ),
        )
    );
}

/// A reader given `through` on a live Run answers once it sent every
/// Record numbered through it, without waiting for the Run's end: through
/// what is committed at once, and through a number not committed yet once
/// that Record commits.
///
/// Covers: `story:6-271`, `operation:run.records`
#[test]
fn a_reader_given_through_answers_once_it_read_through_that_number_while_the_run_is_live() {
    let env = TestEnv::new();
    let site = Site::start(&env);
    let mut session = Session::new(site.engine(&env));

    session.crawl(&site, "bounded", 4);
    session.answer_next();
    session.answer_next();
    session.until(|session| !session.requests.is_empty());
    session.send(
        "committed",
        "run.records",
        &json!({ "run_id": "bounded", "dataset": "pages", "through": 2 }),
    );
    session.credit("committed", 10);
    session.until(|session| session.replies.contains_key("committed"));
    session.send(
        "ahead",
        "run.records",
        &json!({ "run_id": "bounded", "dataset": "pages", "after": 2, "through": 3 }),
    );
    session.credit("ahead", 10);
    session.answer_next();
    session.until(|session| session.replies.contains_key("ahead"));
    session.answer_next();
    let finished = session.finish("bounded", &[]);
    let read = (session.records_of("committed"), session.records_of("ahead"));
    let replies = (
        session.replies["committed"]["result"].clone(),
        session.replies["ahead"]["result"].clone(),
    );
    assert!(session.engine.finished());

    assert_eq!(
        (&finished["result"]["lifecycle"], read, replies),
        (
            &json!("finished"),
            (
                vec![page(&site, 1, 1), page(&site, 2, 2)],
                vec![page(&site, 3, 3)]
            ),
            (
                json!({ "count": 2, "last": 2 }),
                json!({ "count": 1, "last": 3 })
            ),
        )
    );
}

/// A reader that grants no credit holds nothing back: the crawl sends its
/// every request, commits every Record and ends while the reader has read
/// none; once it grants credits it reads them all and answers.
///
/// Covers: `story:6-271`, `operation:run.records`
#[test]
fn a_reader_that_grants_no_credit_never_holds_the_crawl_back() {
    const PAGES: u64 = 20;
    let env = TestEnv::new();
    let site = Site::start(&env);
    let mut session = Session::new(site.engine(&env));

    session.crawl(&site, "lagged", 20);
    session.read("stalled", "lagged", None);
    for _ in 0..PAGES {
        session.answer_next();
    }
    session.send("finish", "run.finish", &json!({ "run_id": "lagged" }));
    session.until(|session| session.replies.contains_key("finish"));
    let while_stalled = (
        session.replies["finish"]["result"]["lifecycle"].clone(),
        session.read_by("stalled"),
        session.replies.contains_key("stalled"),
    );
    session.credit("stalled", 100);
    session.until(|session| session.replies.contains_key("stalled"));
    let read = session.records_of("stalled");
    let reply = session.replies["stalled"]["result"].clone();
    assert!(session.engine.finished());

    assert_eq!(
        (while_stalled, read, reply),
        (
            (json!("finished"), 0, false),
            (1..=PAGES).map(|n| page(&site, n, n)).collect::<Vec<_>>(),
            json!({ "count": PAGES, "last": PAGES }),
        )
    );
}

/// A reader of a Dataset the crawl does not declare fails with
/// `dataset_unknown`, naming the Datasets it declares.
///
/// Covers: `story:6-271`, `operation:run.records`, `error:dataset_unknown`
#[test]
fn a_reader_of_a_dataset_the_crawl_does_not_declare_fails_with_dataset_unknown() {
    let env = TestEnv::new();
    let site = Site::start(&env);
    let mut session = Session::new(site.engine(&env));

    session.crawl(&site, "declared", 1);
    session.answer_next();
    session.finish("declared", &[]);
    session.send(
        "unknown",
        "run.records",
        &json!({ "run_id": "declared", "dataset": "books" }),
    );
    session.until(|session| session.replies.contains_key("unknown"));
    let error = session.replies["unknown"]["error"]["data"].clone();
    assert!(session.engine.finished());

    assert_eq!(
        (&error["code"], &error["dataset"], &error["declared"]),
        (
            &json!("dataset_unknown"),
            &json!("books"),
            &json!(["pages"])
        )
    );
}

/// A reader on another engine than the one whose writer works the Run, as
/// a reader on the Daemon of a Run an Attached engine crawls, follows it
/// live too: while that engine holds the Run's writer lock, it is sent
/// each Record as it commits, and it answers only once the Run ended and
/// every Record is read (ADRs 0102 and 0103).
///
/// Covers: `story:6-271`, `operation:run.records`
#[test]
fn a_reader_on_another_engine_follows_the_live_run_its_writer_works() {
    let env = TestEnv::new();
    let site = Site::start(&env);
    let mut writer = Session::new(site.engine(&env));
    let mut reader = Session::new(site.engine(&env));

    writer.crawl(&site, "elsewhere", 3);
    writer.answer_next();
    writer.until(|session| !session.requests.is_empty());
    reader.read("reader", "elsewhere", None);
    reader.credit("reader", 10);
    reader.until(|session| session.read_by("reader") == 1);
    writer.answer_next();
    reader
        .until(|session| session.read_by("reader") == 2 || session.replies.contains_key("reader"));
    let answered_while_live = reader.replies.contains_key("reader");
    writer.answer_next();
    let finished = writer.finish("elsewhere", &[]);
    reader.until(|session| session.replies.contains_key("reader"));
    let read = reader.records_of("reader");
    let reply = reader.replies["reader"]["result"].clone();
    assert!(writer.engine.finished());
    assert!(reader.engine.finished());

    assert_eq!(
        (
            &finished["result"]["lifecycle"],
            answered_while_live,
            read,
            reply
        ),
        (
            &json!("finished"),
            false,
            vec![page(&site, 1, 1), page(&site, 2, 2), page(&site, 3, 3)],
            json!({ "count": 3, "last": 3 }),
        )
    );
}

/// Continuing `run.records` reads distinguish consumed-only expiry, intentional
/// Wall exclusions, bounded ranges, truly empty Datasets, and explicit `fresh`
/// reads from unread gaps (both mid-range and tail removal).
///
/// Covers: `operation:run.records`, `error:dataset_gap`
#[test]
fn continuing_read_reports_unread_gaps_and_supports_fresh_recovery() {
    let env = TestEnv::new();
    let site = Site::start(&env);

    // 1. Truly empty Dataset: both `after: None` and `after: 0` complete cleanly.
    {
        let mut session = Session::new(site.engine(&env));
        session.crawl(&site, "empty-ds", 1);
        session.until(|s| !s.requests.is_empty());
        let req = session.requests.pop_front().unwrap();
        session
            .engine
            .send(&json!({ "jsonrpc": "2.0", "id": req["id"], "result": {} }));
        session.finish("empty-ds", &[]);
        session.send(
            "empty-initial",
            "run.records",
            &json!({ "run_id": "empty-ds", "dataset": "pages" }),
        );
        session.credit("empty-initial", 5);
        session.send(
            "empty-after-0",
            "run.records",
            &json!({ "run_id": "empty-ds", "dataset": "pages", "after": 0 }),
        );
        session.credit("empty-after-0", 5);
        session.until(|s| {
            s.replies.contains_key("empty-initial") && s.replies.contains_key("empty-after-0")
        });
        assert_eq!(
            session.replies["empty-initial"]["result"],
            json!({ "count": 0, "last": 0 })
        );
        assert_eq!(
            session.replies["empty-after-0"]["result"],
            json!({ "count": 0, "last": 0 })
        );
        assert!(session.engine.finished());
    }

    // 2. Crawl 3 committed Records into `pages`.
    {
        let mut session = Session::new(site.engine(&env));
        session.crawl(&site, "gap-cases", 3);
        for _ in 0..3 {
            session.answer_next();
        }
        let finished = session.finish("gap-cases", &[]);
        assert_eq!(finished["result"]["lifecycle"], json!("finished"));
        assert!(session.engine.finished());
    }

    let run_file = HomeLayout::of(env.home()).run_file("gap-cases");

    // 3. Expire only consumed Record 1 and mark Record 2 with a Wall marker:
    //    - `after: 1` reads 2 and 3 (consumed-only expiry is not a gap).
    //    - `after: 1, wall: false` skips Record 2 cleanly and reads 3 (Wall exclusion is not a gap).
    {
        let conn = Connection::open(&run_file).unwrap();
        conn.execute(
            "DELETE FROM records WHERE dataset = 'pages' AND number = 1",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE records SET provenance = ?1 WHERE dataset = 'pages' AND number = 2",
            [r#"{"request_id":"2","wall":{"kind":"paywall"}}"#],
        )
        .unwrap();
    }
    {
        let mut session = Session::new(site.engine(&env));
        session.send(
            "after-consumed",
            "run.records",
            &json!({ "run_id": "gap-cases", "dataset": "pages", "after": 1 }),
        );
        session.credit("after-consumed", 10);
        session.send(
            "wall-excluded",
            "run.records",
            &json!({ "run_id": "gap-cases", "dataset": "pages", "after": 1, "wall": false }),
        );
        session.credit("wall-excluded", 10);
        session.until(|s| {
            s.replies.contains_key("after-consumed") && s.replies.contains_key("wall-excluded")
        });
        assert_eq!(
            session.records_of("after-consumed"),
            vec![page(&site, 2, 2), page(&site, 3, 3)]
        );
        assert_eq!(
            session.replies["after-consumed"]["result"],
            json!({ "count": 2, "last": 3 })
        );
        assert_eq!(session.records_of("wall-excluded"), vec![page(&site, 3, 3)]);
        assert_eq!(
            session.replies["wall-excluded"]["result"],
            json!({ "count": 1, "last": 3 })
        );
        assert!(session.engine.finished());
    }

    // 4. Remove unread Record 2:
    //    - `after: 1` fails with `dataset_gap` (`after: 1`, `next_retained: 3`, `fix` present)
    //      before skipping past 2 to 3.
    //    - `after: 1, through: 2` fails with `dataset_gap`.
    //    - `after: 2, through: 3` (intact bounded range) succeeds with Record 3.
    //    - `fresh: true` reads currently retained `[3]` without retrying crawl work.
    //    - `fresh: true, after: 1` fails with `invalid_params`.
    {
        let conn = Connection::open(&run_file).unwrap();
        conn.execute(
            "DELETE FROM records WHERE dataset = 'pages' AND number = 2",
            [],
        )
        .unwrap();
    }
    {
        let mut session = Session::new(site.engine(&env));
        session.send(
            "gap-mid",
            "run.records",
            &json!({ "run_id": "gap-cases", "dataset": "pages", "after": 1 }),
        );
        session.credit("gap-mid", 10);
        session.send(
            "gap-bounded",
            "run.records",
            &json!({ "run_id": "gap-cases", "dataset": "pages", "after": 1, "through": 2 }),
        );
        session.credit("gap-bounded", 10);
        session.send(
            "intact-bounded",
            "run.records",
            &json!({ "run_id": "gap-cases", "dataset": "pages", "after": 2, "through": 3 }),
        );
        session.credit("intact-bounded", 10);
        session.send(
            "fresh-read",
            "run.records",
            &json!({ "run_id": "gap-cases", "dataset": "pages", "fresh": true }),
        );
        session.credit("fresh-read", 10);
        session.send(
            "fresh-with-after",
            "run.records",
            &json!({ "run_id": "gap-cases", "dataset": "pages", "fresh": true, "after": 1 }),
        );
        session.until(|s| {
            [
                "gap-mid",
                "gap-bounded",
                "intact-bounded",
                "fresh-read",
                "fresh-with-after",
            ]
            .iter()
            .all(|id| s.replies.contains_key(*id))
        });

        assert_eq!(session.records_of("gap-mid"), Vec::<Value>::new());
        let gap_mid = &session.replies["gap-mid"]["error"]["data"];
        assert_eq!(gap_mid["code"], json!("dataset_gap"), "{gap_mid}");
        assert_eq!(gap_mid["dataset"], json!("pages"));
        assert_eq!(gap_mid["after"], json!(1));
        assert_eq!(gap_mid["next_retained"], json!(3));
        assert!(gap_mid["fix"].as_str().is_some_and(|s| !s.is_empty()));

        assert_eq!(
            session.replies["gap-bounded"]["error"]["data"]["code"],
            json!("dataset_gap")
        );
        assert_eq!(
            session.records_of("intact-bounded"),
            vec![page(&site, 3, 3)]
        );
        assert_eq!(session.records_of("fresh-read"), vec![page(&site, 3, 3)]);
        assert_eq!(
            session.replies["fresh-read"]["result"],
            json!({ "count": 1, "last": 3 })
        );
        assert_eq!(
            session.replies["fresh-with-after"]["error"]["code"],
            json!(-32602)
        );
        assert!(session.engine.finished());
    }

    // 5. Remove the entire unread tail (Record 3):
    //    - `after: 1` fails with `dataset_gap` (`next_retained` absent), never silent empty completion.
    //    - `fresh: true` succeeds with `[]`.
    {
        let conn = Connection::open(&run_file).unwrap();
        conn.execute(
            "DELETE FROM records WHERE dataset = 'pages' AND number = 3",
            [],
        )
        .unwrap();
    }
    {
        let mut session = Session::new(site.engine(&env));
        session.send(
            "gap-tail",
            "run.records",
            &json!({ "run_id": "gap-cases", "dataset": "pages", "after": 1 }),
        );
        session.credit("gap-tail", 10);
        session.send(
            "fresh-empty",
            "run.records",
            &json!({ "run_id": "gap-cases", "dataset": "pages", "fresh": true }),
        );
        session.credit("fresh-empty", 10);
        session
            .until(|s| s.replies.contains_key("gap-tail") && s.replies.contains_key("fresh-empty"));

        let gap_tail = &session.replies["gap-tail"]["error"]["data"];
        assert_eq!(gap_tail["code"], json!("dataset_gap"), "{gap_tail}");
        assert_eq!(gap_tail["after"], json!(1));
        assert!(gap_tail.get("next_retained").is_none(), "{gap_tail}");

        assert_eq!(session.records_of("fresh-empty"), Vec::<Value>::new());
        assert_eq!(
            session.replies["fresh-empty"]["result"],
            json!({ "count": 0, "last": 0 })
        );
        assert!(session.engine.finished());
    }
}

struct RecordsDaemonAlwaysPick;

impl goodfetch_engine::daemon::Succession for RecordsDaemonAlwaysPick {
    fn is_pick(&self) -> bool {
        true
    }

    fn begin_handover(&self) -> Box<dyn Send> {
        Box::new(())
    }
}

/// A reader paused at zero credits holds no read transaction while unread
/// Records are erased; resuming after credits returns `dataset_gap` to an
/// authorized reader, and `token_not_authorized` (with no position or gap
/// details) to a reader whose Named token was revoked while paused.
///
/// Covers: `operation:run.records`, `error:dataset_gap`, `error:token_not_authorized`
#[test]
fn zero_credit_pause_detects_gap_and_reauthorizes_before_resuming() {
    const DAEMON_TOKEN: &str = "records-auth-daemon-token";
    const ACTIVE_TOKEN: &str = "records-auth-active-token";
    const REVOKED_TOKEN: &str = "records-auth-revoked-token";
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
        let mut session = Session::new(site.engine(&env));
        session.crawl(&site, "pause-auth", 3);
        for _ in 0..3 {
            session.answer_next();
        }
        let finished = session.finish("pause-auth", &[]);
        assert_eq!(finished["result"]["lifecycle"], json!("finished"));
        assert!(session.engine.finished());
    }
    let run_file = HomeLayout::of(env.home()).run_file("pause-auth");

    let accounts_path = env.home().join("0.0").join("accounts-store.sqlite");
    let accounts = AccountsStore::open(&accounts_path, None).unwrap();
    let now: Timestamp = "2026-01-05T09:00:00Z".parse().unwrap();
    accounts
        .add_scoped_named_token(
            "active-reader",
            &SecretString::from(ACTIVE_TOKEN),
            TokenScope::ReadOnly,
            now,
        )
        .unwrap();
    accounts
        .add_scoped_named_token(
            "revoked-reader",
            &SecretString::from(REVOKED_TOKEN),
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
            .listen(Path::new("records-auth-daemon.sock"))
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
            endpoint: DaemonEndpoint::Unix("records-auth-daemon.sock".into()),
            pid: 4245,
            idle_timeout: Duration::from_secs(600),
            keep_alive: false,
            holds: Holds::new(),
            succession: Arc::new(RecordsDaemonAlwaysPick),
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
            let mut active = LineClient::connect(&dialer, ACTIVE_TOKEN).await;
            let mut revoked = LineClient::connect(&dialer, REVOKED_TOKEN).await;

            // Both readers read Record 1 with 1 credit and pause at 0 credits.
            for client in [&mut active, &mut revoked] {
                client
                    .send_raw(json!({
                        "jsonrpc": "2.0",
                        "id": "stream-1",
                        "method": "run.records",
                        "params": { "run_id": "pause-auth", "dataset": "pages" },
                    }))
                    .await;
                client
                    .send_raw(json!({
                        "jsonrpc": "2.0",
                        "method": "$/credit",
                        "params": { "id": "stream-1", "credits": 1 },
                    }))
                    .await;
                let rec = client.next_json().await;
                assert_eq!(rec["method"], json!("$/record"), "{rec}");
                assert_eq!(rec["params"]["record"]["number"], json!(1), "{rec}");
            }

            // Erase unread Record 2 while both readers are paused at 0 credits
            // (must succeed cleanly with no held read transaction).
            {
                let conn = Connection::open(&run_file).unwrap();
                conn.execute(
                    "DELETE FROM records WHERE dataset = 'pages' AND number = 2",
                    [],
                )
                .unwrap();
            }

            // Revoke `revoked-reader` before granting more credits.
            revocations.mark_revoked("revoked-reader");

            // Grant credits to both: active observes `dataset_gap` (after 1, next_retained 3);
            // revoked observes `token_not_authorized` with zero gap/position leakage.
            active
                .send_raw(json!({
                    "jsonrpc": "2.0",
                    "method": "$/credit",
                    "params": { "id": "stream-1", "credits": 5 },
                }))
                .await;
            let active_reply = active.next_json().await;
            assert_eq!(
                active_reply["error"]["data"]["code"],
                json!("dataset_gap"),
                "{active_reply}"
            );
            assert_eq!(active_reply["error"]["data"]["after"], json!(1));
            assert_eq!(active_reply["error"]["data"]["next_retained"], json!(3));

            revoked
                .send_raw(json!({
                    "jsonrpc": "2.0",
                    "method": "$/credit",
                    "params": { "id": "stream-1", "credits": 5 },
                }))
                .await;
            let revoked_reply = revoked.next_json().await;
            assert_eq!(
                revoked_reply["error"]["data"]["code"],
                json!("token_not_authorized"),
                "{revoked_reply}"
            );
            assert_eq!(revoked_reply["error"]["data"]["reason"], json!("revoked"));
            assert!(
                revoked_reply["error"]["data"].get("after").is_none(),
                "revoked reader must not learn position: {revoked_reply}"
            );
            assert!(
                revoked_reply["error"]["data"]
                    .get("next_retained")
                    .is_none(),
                "revoked reader must not learn removed data details: {revoked_reply}"
            );

            // Authority check must precede `fresh && after` parameter validation.
            let revoked_invalid = revoked
                .call(
                    "revoked-fresh-after",
                    "run.records",
                    json!({
                        "run_id": "pause-auth",
                        "dataset": "pages",
                        "fresh": true,
                        "after": 1,
                    }),
                )
                .await;
            assert_eq!(
                revoked_invalid["error"]["data"]["code"],
                json!("token_not_authorized"),
                "revoked reader must fail authorization before invalid_params: {revoked_invalid}"
            );

            drop(active);
            drop(revoked);
            let mut admin = LineClient::connect(&dialer, DAEMON_TOKEN).await;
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

/// On another engine with a readable Run file, a failed writer-lock probe
/// surfaces `run_state_unavailable` across `run.records`, `run.rejected_records`,
/// and `run.outcomes` instead of silently draining; bounded/snapshot reads remain
/// independent of the lock probe; and once the lock probe works again, a paused
/// zero-credit reader lets the writer progress and confirmed writer absence
/// drains the final committed batch across all three reads (#4894).
///
/// Covers: `operation:run.records`, `operation:run.rejected_records`, `operation:run.outcomes`,
/// `error:run_state_unavailable`
#[cfg(unix)]
#[test]
fn remote_writer_probe_failure_surfaces_unavailable_and_confirmed_exit_drains() {
    use std::os::unix::fs::PermissionsExt as _;

    struct LockModeGuard(std::path::PathBuf);
    impl Drop for LockModeGuard {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o644));
        }
    }

    let env = TestEnv::new();
    let site = Site::start(&env);
    let mut writer = Session::new(site.engine(&env));
    let mut reader = Session::new(site.engine(&env));

    // Start a crawl declaring `pages` with a schema requiring `url` so each
    // handler can commit one valid Record and one rejected Record.
    let seeds: Vec<Value> = (1..=3)
        .map(|n| json!({ "url": site.page(&format!("/{n}")), "label": "page" }))
        .collect();
    writer.send(
        "start",
        "crawl.start",
        &json!({
            "run_id": "probe-fail",
            "seeds": seeds,
            "datasets": [{
                "name": "pages",
                "schema": {
                    "type": "object",
                    "required": ["url"],
                    "properties": { "url": { "type": "string" } },
                },
            }],
            "settings": {
                "crawl": { "handler": { "concurrency": 1 } },
                "run_state": { "durability": "full" },
            },
            "labels": { "page": {} },
        }),
    );
    writer.until(|s| s.replies.contains_key("start"));
    assert_eq!(
        writer.replies["start"]["result"]["run_id"],
        json!("probe-fail")
    );

    let answer_with_valid_and_rejected = |w: &mut Session| {
        w.until(|s| !s.requests.is_empty());
        let request = w.requests.pop_front().unwrap();
        let params = &request["params"];
        let url = params["crawl_request"]["url"].clone();
        let push_ok = format!("push-ok-{}", request["id"]);
        w.send(
            &push_ok,
            "crawl_request.push",
            &json!({
                "run_id": params["run_id"],
                "crawl_request_id": params["crawl_request"]["id"],
                "lease_epoch": params["lease_epoch"],
                "dataset": "pages",
                "records": [{ "url": url }],
            }),
        );
        let push_bad = format!("push-bad-{}", request["id"]);
        w.send(
            &push_bad,
            "crawl_request.push",
            &json!({
                "run_id": params["run_id"],
                "crawl_request_id": params["crawl_request"]["id"],
                "lease_epoch": params["lease_epoch"],
                "dataset": "pages",
                "records": [{ "missing_url": true }],
            }),
        );
        w.until(|s| s.replies.contains_key(&push_ok) && s.replies.contains_key(&push_bad));
        assert!(w.replies.remove(&push_ok).unwrap().get("result").is_some());
        assert_eq!(
            w.replies.remove(&push_bad).unwrap()["error"]["data"]["code"],
            json!("record_invalid")
        );
        w.engine
            .send(&json!({ "jsonrpc": "2.0", "id": request["id"], "result": {} }));
    };

    // 1. Commit request 1 while keeping the Run live (waiting on request 2).
    answer_with_valid_and_rejected(&mut writer);
    writer.until(|s| !s.requests.is_empty());

    // 2. Reader on another engine observes the first short page on all three reads.
    reader.read("follow-rec", "probe-fail", None);
    reader.credit("follow-rec", 10);
    reader.until(|s| s.read_by("follow-rec") == 1);
    assert!(
        !reader.replies.contains_key("follow-rec"),
        "following run.records must remain open while writer is live"
    );

    reader.send(
        "rej-1",
        "run.rejected_records",
        &json!({ "run_id": "probe-fail", "dataset": "pages" }),
    );
    reader.send("out-1", "run.outcomes", &json!({ "run_id": "probe-fail" }));
    reader.until(|s| s.replies.contains_key("rej-1") && s.replies.contains_key("out-1"));
    assert_eq!(reader.replies["rej-1"]["result"]["next"], json!(1));
    assert_eq!(reader.replies["rej-1"]["result"]["ended"], json!(false));
    assert_eq!(reader.replies["out-1"]["result"]["next"], json!(1));
    assert_eq!(reader.replies["out-1"]["result"]["ended"], json!(false));

    // 3. Make `run.lock` unreadable (`chmod 000`) while `run.sqlite` stays readable.
    let lock_path = HomeLayout::of(env.home())
        .run_folder("probe-fail")
        .join("run.lock");
    let lock_guard = LockModeGuard(lock_path.clone());
    std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o000)).unwrap();

    // Following `run.records`, `run.rejected_records`, and `run.outcomes` must all
    // surface `run_state_unavailable` instead of turning an uncertain probe into drain.
    reader.send(
        "rej-probe-fail",
        "run.rejected_records",
        &json!({ "run_id": "probe-fail", "dataset": "pages", "after": 1 }),
    );
    reader.send(
        "out-probe-fail",
        "run.outcomes",
        &json!({ "run_id": "probe-fail", "after": 1 }),
    );
    reader.until(|s| {
        s.replies.contains_key("follow-rec")
            && s.replies.contains_key("rej-probe-fail")
            && s.replies.contains_key("out-probe-fail")
    });
    assert_eq!(
        reader.replies["follow-rec"]["error"]["data"]["code"],
        json!("run_state_unavailable"),
        "failed lock probe on run.records must surface run_state_unavailable: {}",
        reader.replies["follow-rec"]
    );
    assert_eq!(
        reader.replies["rej-probe-fail"]["error"]["data"]["code"],
        json!("run_state_unavailable"),
        "failed lock probe on run.rejected_records must surface run_state_unavailable: {}",
        reader.replies["rej-probe-fail"]
    );
    assert_eq!(
        reader.replies["out-probe-fail"]["error"]["data"]["code"],
        json!("run_state_unavailable"),
        "failed lock probe on run.outcomes must surface run_state_unavailable: {}",
        reader.replies["out-probe-fail"]
    );

    // 4. Bounded and snapshot reads stay independent while `run.lock` is still `000`.
    reader.send(
        "bounded-rec",
        "run.records",
        &json!({ "run_id": "probe-fail", "dataset": "pages", "through": 1 }),
    );
    reader.credit("bounded-rec", 5);
    reader.send(
        "bounded-rej",
        "run.rejected_records",
        &json!({ "run_id": "probe-fail", "dataset": "pages", "through": 1 }),
    );
    reader.send(
        "snap-page",
        "dataset.page",
        &json!({ "run_id": "probe-fail", "dataset": "pages", "limit": 5 }),
    );
    reader.until(|s| {
        s.replies.contains_key("bounded-rec")
            && s.replies.contains_key("bounded-rej")
            && s.replies.contains_key("snap-page")
    });
    assert_eq!(
        reader.replies["bounded-rec"]["result"],
        json!({ "count": 1, "last": 1 }),
        "bounded run.records must ignore unreadable run.lock: {}",
        reader.replies["bounded-rec"]
    );
    assert_eq!(
        reader.replies["bounded-rej"]["result"]["ended"],
        json!(true),
        "bounded run.rejected_records must ignore unreadable run.lock: {}",
        reader.replies["bounded-rej"]
    );
    assert_eq!(
        reader.replies["snap-page"]["result"]["records"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // 5. Restore `run.lock` permissions: pause a follower at 0 credits while the
    //    active writer commits request 2 & 3 and exits cleanly, then verify
    //    confirmed absence drains the final committed batch across all three reads.
    drop(lock_guard);
    reader.read("resume-rec", "probe-fail", Some(1));
    // Writer progresses through request 2 while reader holds 0 credits.
    answer_with_valid_and_rejected(&mut writer);
    writer.until(|s| !s.requests.is_empty());
    reader.credit("resume-rec", 1);
    reader.until(|s| s.read_by("resume-rec") == 1);
    assert!(
        !reader.replies.contains_key("resume-rec"),
        "active writer must keep resumed follower live"
    );

    // Writer commits final request 3 and exits (`run.finish`).
    answer_with_valid_and_rejected(&mut writer);
    let finished = writer.finish("probe-fail", &[]);
    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert!(writer.engine.finished());

    // Grant credits to drain final Record 3 and complete cleanly; also drain
    // final rejected Records and outcomes with `ended: true`.
    reader.credit("resume-rec", 10);
    reader.send(
        "rej-drain",
        "run.rejected_records",
        &json!({ "run_id": "probe-fail", "dataset": "pages", "after": 1 }),
    );
    reader.send(
        "out-drain",
        "run.outcomes",
        &json!({ "run_id": "probe-fail", "after": 1 }),
    );
    reader.until(|s| {
        s.replies.contains_key("resume-rec")
            && s.replies.contains_key("rej-drain")
            && s.replies.contains_key("out-drain")
    });
    assert_eq!(
        reader.records_of("resume-rec"),
        vec![page(&site, 2, 2), page(&site, 3, 3)]
    );
    assert_eq!(
        reader.replies["resume-rec"]["result"],
        json!({ "count": 2, "last": 3 })
    );
    assert_eq!(
        reader.replies["rej-drain"]["result"]["records"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(reader.replies["rej-drain"]["result"]["ended"], json!(true));
    assert_eq!(
        reader.replies["out-drain"]["result"]["outcomes"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(reader.replies["out-drain"]["result"]["ended"], json!(true));
    assert!(reader.engine.finished());
}

/// Regression for R1 findings B1 & B3:
/// - Bounded `run.records { through: 5 }` on a finished 3-record crawl with
///   exact `credits = 3` completes cleanly without stalling at 0 credits.
/// - `run.records { fresh: true }` over `{1, [2 erased], 3}` paced with
///   1 credit then 5 credits delivers `[1, 3]` cleanly without `dataset_gap`.
///
/// Covers: `operation:run.records`, `error:dataset_gap`
#[test]
fn fresh_one_credit_and_bounded_exact_credits_complete_cleanly() {
    let env = TestEnv::new();
    let site = Site::start(&env);
    {
        let mut session = Session::new(site.engine(&env));
        session.crawl(&site, "exact-fresh", 3);
        for _ in 0..3 {
            session.answer_next();
        }
        let finished = session.finish("exact-fresh", &[]);
        assert_eq!(finished["result"]["lifecycle"], json!("finished"));
        assert!(session.engine.finished());
    }

    // 1. Bounded `through: 5` on dead 3-record Run with exact `credits = 3`
    //    must complete without waiting for a 4th credit.
    {
        let mut session = Session::new(site.engine(&env));
        session.send(
            "bounded-exact",
            "run.records",
            &json!({ "run_id": "exact-fresh", "dataset": "pages", "through": 5 }),
        );
        session.credit("bounded-exact", 3);
        session.until(|s| s.replies.contains_key("bounded-exact"));
        assert_eq!(
            session.records_of("bounded-exact"),
            vec![page(&site, 1, 1), page(&site, 2, 2), page(&site, 3, 3)]
        );
        assert_eq!(
            session.replies["bounded-exact"]["result"],
            json!({ "count": 3, "last": 3 })
        );
        assert!(session.engine.finished());
    }

    // 2. Delete interior Record 2 (`{1, [2 erased], 3}`): 1-credit paced
    //    `fresh: true` must deliver `[1, 3]` cleanly without `dataset_gap`.
    let run_file = HomeLayout::of(env.home()).run_file("exact-fresh");
    {
        let conn = Connection::open(&run_file).unwrap();
        conn.execute(
            "DELETE FROM records WHERE dataset = 'pages' AND number = 2",
            [],
        )
        .unwrap();
    }
    {
        let mut session = Session::new(site.engine(&env));
        session.send(
            "fresh-paced",
            "run.records",
            &json!({ "run_id": "exact-fresh", "dataset": "pages", "fresh": true }),
        );
        session.credit("fresh-paced", 1);
        session.until(|s| s.read_by("fresh-paced") == 1);
        assert!(
            !session.replies.contains_key("fresh-paced"),
            "fresh read should pause cleanly after 1 credit"
        );
        session.credit("fresh-paced", 5);
        session.until(|s| s.replies.contains_key("fresh-paced"));
        assert_eq!(
            session.records_of("fresh-paced"),
            vec![page(&site, 1, 1), page(&site, 3, 3)]
        );
        assert_eq!(
            session.replies["fresh-paced"]["result"],
            json!({ "count": 2, "last": 3 })
        );
        assert!(session.engine.finished());
    }
}
