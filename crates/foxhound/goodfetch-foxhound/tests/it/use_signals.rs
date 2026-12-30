//! Politeness conformance cases for the AI-use signals (spec #581's seam:
//! the protocol against the Proving ground; ADRs 0016, 0086 and 0093):
//! crawls under `fetch.tier: http` on Foxhound's executable against the
//! `access-policy` family. A user who honours the signals and declares a
//! Purpose a signal refuses has the request end `skipped` with
//! `use_signals`, its handler never run: never sent when its host declared
//! the refusal before it, in robots.txt's `Content-Signal` line (task 3) or
//! `TDMRep`'s well-known file (task 4); closed unhandled when its own
//! response refuses it, in a `tdm-reservation` header (task 5) or in its
//! document's markup, a `TDMRep` `<meta>` or an RSL `Link` (the
//! `markup.access-policy.test` host). A user who does not honour them, or
//! whose Purpose is `search`, has every page handled.

mod x402_wire;

use goodfetch_test_support::{ProvingGround, ReceivedRequests, TestEnv};
use rstest::rstest;
use serde_json::{Value, json};

use crate::fetch_tiers::{provenance, settings as tier_settings};
use crate::frontier::{crawl_from, crawl_with};
use crate::provenance::{push, records};

/// The Proving ground's seed.
const SEED: u64 = 883;

/// The `access-policy` family's Content-Signal task's host, whose
/// robots.txt says `Content-Signal: … ai-train=no` to every crawler.
const CONTENT_SIGNAL_HOST: &str = "3.access-policy.test";

/// The `access-policy` family's TDMRep-file task's host, whose
/// `/.well-known/tdmrep.json` reserves `/catalog*`.
const TDMREP_FILE_HOST: &str = "4.access-policy.test";

/// The `access-policy` family's TDMRep-header task's host.
const TDMREP_HOST: &str = "5.access-policy.test";

/// The `access-policy` family's named host whose pages declare their
/// signals in markup: none on page 1, a `TDMRep` `<meta>` on page 2, an RSL
/// `Link` header on page 3 and an RSL `<link>` on page 4, the license
/// prohibiting every AI use.
const MARKUP_HOST: &str = "markup.access-policy.test";

/// What one crawl gave: the paths the handler was given, each outcome's
/// path, kind and skip reason, by path, and the paths the site received
/// that are no robots.txt or signal file.
struct Crawled {
    handled: Vec<String>,
    outcomes: Vec<(String, Value, Value)>,
    sent: Vec<String>,
}

/// Crawls `paths` of `host` under `site_preferences`.
fn crawl(host: &str, paths: &[&str], site_preferences: &Value) -> Crawled {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let ip = proving_ground.address().ip().to_string();
    let settings = json!({
        "fetch": { "tier": "http" },
        "network": { "resolve": { host: [ip] } },
        "egress": { "private_ranges": [host] },
        "site_preferences": site_preferences,
    });
    let seeds: Vec<Value> = paths
        .iter()
        .map(|path| json!({ "url": proving_ground.url(host, path), "label": "page" }))
        .collect();
    let mut engine = crate::site::engine_on(&env, &proving_ground);
    let mut handled = Vec::new();
    let report = crawl_with(
        &mut engine,
        "signals",
        &seeds,
        &settings,
        &mut |_, handle| {
            handled.push(path_of(&handle["crawl_request"]["url"]));
            json!({ "result": {} })
        },
    );
    assert_eq!(report["result"]["lifecycle"], "finished", "{report}");
    let read = engine.call(
        "outcomes",
        "run.outcomes",
        &json!({ "run_id": "signals" }),
        &mut |_| None,
    );
    assert!(engine.finished());
    let mut outcomes: Vec<(String, Value, Value)> = read["result"]["outcomes"]
        .as_array()
        .unwrap_or_else(|| panic!("{read}"))
        .iter()
        .map(|outcome| {
            (
                path_of(&outcome["request"]["url"]),
                outcome["kind"].clone(),
                outcome["reason"].clone(),
            )
        })
        .collect();
    outcomes.sort_by(|a, b| a.0.cmp(&b.0));
    handled.sort();
    let observations = proving_ground.observations().unwrap();
    let mut sent: Vec<String> = ReceivedRequests::of(&observations)
        .every()
        .filter(|request| request.host == host)
        .map(|request| request.target.clone())
        .filter(|target| target.starts_with("/catalog"))
        .collect();
    sent.sort();
    sent.dedup();
    Crawled {
        handled,
        outcomes,
        sent,
    }
}

/// The path of `url`.
fn path_of(url: &Value) -> String {
    let rest = url.as_str().unwrap().split_once("://").unwrap().1;
    rest[rest.find('/').unwrap()..].to_owned()
}

/// `paths` as owned strings.
fn owned(paths: &[&str]) -> Vec<String> {
    paths.iter().map(|path| (*path).to_owned()).collect()
}

/// With the signals honoured and the Purpose `ai-input`, the page whose
/// response reserves its text and data mining rights ends `skipped` with
/// `use_signals`, and its handler is never run.
///
/// Covers: `setting:site_preferences.respect_use_signals`, `setting:site_preferences.purpose`
#[test]
fn a_page_whose_tdmrep_header_refuses_the_purpose_ends_skipped_with_use_signals() {
    let crawled = crawl(
        TDMREP_HOST,
        &["/catalog/1", "/catalog/2"],
        &json!({ "respect_use_signals": true, "purpose": "ai-input" }),
    );

    assert_eq!(
        (crawled.handled, crawled.outcomes),
        (
            owned(&["/catalog/1"]),
            vec![
                ("/catalog/1".to_owned(), json!("succeeded"), Value::Null),
                (
                    "/catalog/2".to_owned(),
                    json!("skipped"),
                    json!("use_signals")
                ),
            ],
        )
    );
}

/// With the signals honoured and the Purpose `ai-train`, a request whose
/// host's robots.txt says `Content-Signal: ai-train=no` is never sent: it
/// ends `skipped` with `use_signals`, its handler never run.
///
/// Covers: `setting:site_preferences.respect_use_signals`, `setting:site_preferences.purpose`
#[test]
fn a_request_whose_robots_txt_content_signal_refuses_the_purpose_ends_skipped_unsent() {
    let crawled = crawl(
        CONTENT_SIGNAL_HOST,
        &["/catalog/1"],
        &json!({ "respect_use_signals": true, "purpose": "ai-train" }),
    );

    assert_eq!(
        (crawled.handled, crawled.outcomes, crawled.sent),
        (
            Vec::<String>::new(),
            vec![(
                "/catalog/1".to_owned(),
                json!("skipped"),
                json!("use_signals")
            )],
            Vec::<String>::new(),
        )
    );
}

/// With the signals honoured and the Purpose `collect`, text and data
/// mining, a request under a location the host's
/// `/.well-known/tdmrep.json` reserves is fetched so a page-level
/// `tdm-reservation: 0` override (HTTP header or `<meta>`) could opt it
/// back in, and when none does it ends `skipped` with `use_signals`, its
/// handler never run.
///
/// Covers: `setting:site_preferences.respect_use_signals`, `setting:site_preferences.purpose`
#[test]
fn a_request_whose_tdmrep_file_reserves_it_ends_skipped_unsent() {
    let crawled = crawl(
        TDMREP_FILE_HOST,
        &["/catalog/1"],
        &json!({ "respect_use_signals": true, "purpose": "collect" }),
    );

    assert_eq!(
        (crawled.handled, crawled.outcomes, crawled.sent),
        (
            Vec::<String>::new(),
            vec![(
                "/catalog/1".to_owned(),
                json!("skipped"),
                json!("use_signals")
            )],
            owned(&["/catalog/1"]),
        )
    );
}

/// With the signals honoured and the Purpose `ai-train`, a document whose
/// `TDMRep` `<meta>` reserves its rights, or whose RSL license, named by
/// a `Link` header or a `<link>` element, prohibits AI use, ends `skipped`
/// with `use_signals`, unhandled; the page declaring nothing is handled.
///
/// Covers: `setting:site_preferences.respect_use_signals`, `setting:site_preferences.purpose`
#[test]
fn a_document_whose_markup_refuses_the_purpose_ends_skipped_unhandled() {
    let crawled = crawl(
        MARKUP_HOST,
        &["/catalog/1", "/catalog/2", "/catalog/3", "/catalog/4"],
        &json!({ "respect_use_signals": true, "purpose": "ai-train" }),
    );
    let skipped = |path: &str| (path.to_owned(), json!("skipped"), json!("use_signals"));

    assert_eq!(
        (crawled.handled, crawled.outcomes),
        (
            owned(&["/catalog/1"]),
            vec![
                ("/catalog/1".to_owned(), json!("succeeded"), Value::Null),
                skipped("/catalog/2"),
                skipped("/catalog/3"),
                skipped("/catalog/4"),
            ],
        )
    );
}

/// Every page of every host is sent and handled while the signals are not
/// honoured, the default, and while the Purpose is `search`, which no
/// signal is judged against (ADR 0086).
///
/// Covers: `setting:site_preferences.respect_use_signals`, `setting:site_preferences.purpose`
#[rstest]
#[case::tdmrep_header_unhonoured_for_ai_train(TDMREP_HOST, &["/catalog/1", "/catalog/2"], json!({ "purpose": "ai-train" }))]
#[case::tdmrep_header_honoured_for_search(TDMREP_HOST, &["/catalog/1", "/catalog/2"], json!({ "respect_use_signals": true }))]
#[case::content_signal_unhonoured_for_ai_train(CONTENT_SIGNAL_HOST, &["/catalog/1"], json!({ "purpose": "ai-train" }))]
#[case::content_signal_honoured_for_search(CONTENT_SIGNAL_HOST, &["/catalog/1"], json!({ "respect_use_signals": true }))]
#[case::tdmrep_file_unhonoured_for_ai_train(TDMREP_FILE_HOST, &["/catalog/1"], json!({ "purpose": "ai-train" }))]
#[case::tdmrep_file_honoured_for_search(TDMREP_FILE_HOST, &["/catalog/1"], json!({ "respect_use_signals": true }))]
#[case::markup_unhonoured_for_ai_train(MARKUP_HOST, &["/catalog/1", "/catalog/2", "/catalog/3", "/catalog/4"], json!({ "purpose": "ai-train" }))]
#[case::markup_honoured_for_search(MARKUP_HOST, &["/catalog/1", "/catalog/2", "/catalog/3", "/catalog/4"], json!({ "respect_use_signals": true }))]
fn every_page_is_handled_unless_the_signals_are_honoured_for_a_declared_purpose(
    #[case] host: &str,
    #[case] paths: &[&str],
    #[case] site_preferences: Value,
) {
    let crawled = crawl(host, paths, &site_preferences);

    assert_eq!(
        (crawled.handled, crawled.sent),
        (owned(paths), owned(paths))
    );
}

#[derive(Debug, PartialEq, Eq)]
struct ProvenanceRow {
    path: String,
    record_purpose: Value,
    record_site_preferences: Option<Value>,
    trace_purpose: Value,
    trace_site_preferences: Option<Value>,
}

/// Against Proving Ground `5.access-policy.test` (`/catalog/1` with no
/// preference headers vs `/catalog/2` with `tdm-reservation: 1`), Foxhound
/// records `purpose` and response `site_preferences` in both per-Record
/// `RecordProvenance` and `trace/provenance.jsonl` `fetch_tier` entries,
/// including with `respect_use_signals: false`, the `search` default, absent
/// headers omitting `site_preferences`, and skipped requests when honoured
/// (#4063).
///
/// Covers: `setting:site_preferences.purpose`, `setting:site_preferences.respect_use_signals`, `setting:fetch.tier`, `operation:run.records`
#[test]
fn provenance_records_purpose_and_tdm_reservation_across_use_signal_settings() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();

    let run_crawl = |run_id: &str, site_preferences: Value| -> Vec<ProvenanceRow> {
        let mut engine = crate::site::engine_on(&env, &proving_ground);
        let seeds = vec![
            json!({ "url": proving_ground.url(TDMREP_HOST, "/catalog/1"), "label": "page" }),
            json!({ "url": proving_ground.url(TDMREP_HOST, "/catalog/2"), "label": "page" }),
        ];
        let settings = tier_settings(
            &proving_ground,
            &json!({
                "fetch": { "tier": "http" },
                "politeness": { "domain": { "delay": 0 } },
                "site_preferences": site_preferences,
            }),
        );
        let finished = crawl_from(
            &mut engine,
            &json!({
                "run_id": run_id,
                "seeds": seeds,
                "settings": settings,
                "datasets": [{ "name": "pages" }],
                "labels": { "page": {} },
            }),
            &mut |inside, handle| {
                let path = path_of(&handle["crawl_request"]["url"]);
                let pushed = push(inside, handle, "pages", &json!({ "path": path }));
                assert!(pushed.get("result").is_some(), "{pushed}");
                json!({ "result": {} })
            },
        );
        assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
        let read = records(&mut engine, run_id, "pages");
        assert!(engine.finished());

        let fetch_tiers = provenance(&env, run_id, "fetch_tier");
        let mut rows: Vec<_> = read
            .into_iter()
            .map(|record| {
                let path = record["value"]["path"].as_str().unwrap().to_owned();
                let req_id = record["provenance"]["request_id"].as_str().unwrap();
                let trace = fetch_tiers
                    .iter()
                    .find(|entry| entry["crawl_request_id"] == json!(req_id))
                    .unwrap_or_else(|| {
                        panic!("missing fetch_tier trace for {req_id}: {fetch_tiers:?}")
                    });
                ProvenanceRow {
                    path,
                    record_purpose: record["provenance"]["purpose"].clone(),
                    record_site_preferences: record["provenance"].get("site_preferences").cloned(),
                    trace_purpose: trace["purpose"].clone(),
                    trace_site_preferences: trace.get("site_preferences").cloned(),
                }
            })
            .collect();
        rows.sort_by(|a, b| a.path.cmp(&b.path));
        rows
    };

    // 1. `respect_use_signals: false` with explicit `purpose: "ai-train"` handles both and records headers.
    let unhonoured = run_crawl(
        "prefs-http-unhonoured",
        json!({ "respect_use_signals": false, "purpose": "ai-train" }),
    );
    assert_eq!(
        unhonoured,
        vec![
            ProvenanceRow {
                path: "/catalog/1".to_owned(),
                record_purpose: json!("ai-train"),
                record_site_preferences: None,
                trace_purpose: json!("ai-train"),
                trace_site_preferences: None,
            },
            ProvenanceRow {
                path: "/catalog/2".to_owned(),
                record_purpose: json!("ai-train"),
                record_site_preferences: Some(json!({ "tdm_reservation": "reserved" })),
                trace_purpose: json!("ai-train"),
                trace_site_preferences: Some(json!({ "tdm_reservation": "reserved" })),
            },
        ]
    );

    // 2. `respect_use_signals: true` with default `purpose: "search"` handles both and still records headers.
    let search_honoured = run_crawl("search-honoured", json!({ "respect_use_signals": true }));
    assert_eq!(
        search_honoured,
        vec![
            ProvenanceRow {
                path: "/catalog/1".to_owned(),
                record_purpose: json!("search"),
                record_site_preferences: None,
                trace_purpose: json!("search"),
                trace_site_preferences: None,
            },
            ProvenanceRow {
                path: "/catalog/2".to_owned(),
                record_purpose: json!("search"),
                record_site_preferences: Some(json!({ "tdm_reservation": "reserved" })),
                trace_purpose: json!("search"),
                trace_site_preferences: Some(json!({ "tdm_reservation": "reserved" })),
            },
        ]
    );

    // 3. `respect_use_signals: true` with `purpose: "ai-input"` skips `/catalog/2` and records `/catalog/1`.
    let ai_input_honoured = run_crawl(
        "ai-input-honoured",
        json!({ "respect_use_signals": true, "purpose": "ai-input" }),
    );
    assert_eq!(
        ai_input_honoured,
        vec![ProvenanceRow {
            path: "/catalog/1".to_owned(),
            record_purpose: json!("ai-input"),
            record_site_preferences: None,
            trace_purpose: json!("ai-input"),
            trace_site_preferences: None,
        }]
    );
}
