//! The version of the Clean-up rules each Run holds to (spec #577, ticket
//! #714; ADR 0047), through Collie's executable: chosen at the Run's start
//! from the embedded part, the daily channel or the Filter lists' own URLs,
//! its digest recorded in run state and kept by a resume, named in the Run
//! trace's Provenance with its date and the release that applied it, and
//! warned of in the Run report when it is older than 14 days or not the one
//! asked for. The daily channel's registry and the lists' authors are
//! local HTTPS stand-ins that `network.resolve` maps their hosts to, their
//! certificate authority trusted through `tls.trusted_cas` in user
//! configuration: no test reaches the internet.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "the tests read and write the homes' files, and run the sources' stand-in on a thread, outside any engine (ADR 0062)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "the sources' stand-in listens and keeps its table outside the engine (ADR 0060)"
)]

pub(crate) mod stand_in;

use std::path::{Path, PathBuf};

use goodfetch_engine::run_state::run_row;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::formats::CLEAN_UP_RULES;
use goodfetch_protocol::home::{RUN_FILE, RUN_TRACE_PROVENANCE};
#[cfg(unix)]
use goodfetch_protocol::page::PageOpened;
use goodfetch_protocol::run::warning::CLEAN_UP_RULES_STALE;
use goodfetch_test_client::HomeLayout;
#[cfg(unix)]
use goodfetch_test_support::browser_cache;
use goodfetch_test_support::{ProvingGround, TestEnv};
use rusqlite::Connection;
use serde_json::{Map, Value, json};
use sha2::Digest as _;

use self::stand_in::{StandIn, channel, manifest_path};
use crate::COLLIE;
#[cfg(unix)]
use crate::page::{BROWSER_DEADLINE, opened};
use goodfetch_test_client::{Attached, hello};

/// The digest of the embedded part, as the clean-up crate's build gives it.
const EMBEDDED: &str = goodfetch_clean_up_rules::rules::EMBEDDED_DIGEST;

/// The warnings of a Run report, `warnings`, without the one the Run
/// carries while it holds to Clean-up rules older than 14 days: every Run
/// that holds to the embedded part carries it from 14 days after the part's
/// date on, and a test of the executable runs on the real calendar, which
/// no build lets it set (TESTING.md › Time). A test that is not about the
/// Clean-up rules compares the rest, so its outcome never depends on the
/// date it runs on; the rule itself is proven in-process on any "now"
/// (`clean_up_versions`' tests) and here with a pinned old version.
pub(crate) fn calendar_free(warnings: &[Value]) -> Vec<Value> {
    warnings
        .iter()
        .filter(|warning| warning["code"] != json!(CLEAN_UP_RULES_STALE))
        .cloned()
        .collect()
}

/// The folder of the Run `run_id` in the Goodfetch home `home`.
fn run_folder(home: &Path, run_id: &str) -> PathBuf {
    HomeLayout::of(home).run_folder(run_id)
}

/// The Clean-up rules digest the run state of `run_id` records.
fn recorded_digest(home: &Path, run_id: &str) -> Option<String> {
    run_row::clean_up_digest(&Connection::open(run_folder(home, run_id).join(RUN_FILE)).unwrap())
        .unwrap()
}

/// The Provenance entries of the Run `run_id` that name its Clean-up rules.
fn rules_provenance(home: &Path, run_id: &str) -> Vec<Value> {
    std::fs::read_to_string(run_folder(home, run_id).join(RUN_TRACE_PROVENANCE))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|entry| entry["action"] == json!("clean_up_rules"))
        .collect()
}

/// Starts and finishes the Run `run_id` on a new Attached engine with
/// `settings`, and answers its Run report.
fn start_and_finish(env: &TestEnv, run_id: &str, settings: &Value) -> Value {
    let mut engine = Attached::start(env, COLLIE);
    engine.send(&hello(Product::Collie));
    let _ = engine.next();
    let started = engine.ask(
        1,
        "run.start",
        &json!({ "run_id": run_id, "settings": settings }),
    );
    assert!(started.get("result").is_some(), "{started}");
    let report = engine.ask(2, "run.finish", &json!({ "run_id": run_id }));
    let _ = engine.finish();
    report["result"].clone()
}

/// The codes of the warnings of the Run report `report`.
fn warning_codes(report: &Value) -> Vec<String> {
    report["warnings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|warning| warning["code"].as_str().map(str::to_owned))
        .collect()
}

/// The date of the embedded part, as its manifest gives it.
fn embedded_date() -> Value {
    serde_json::from_str::<Value>(goodfetch_clean_up_rules::rules::EMBEDDED_MANIFEST).unwrap()
        ["published_at"]
        .clone()
}

/// Covers: story:5-97, setting:clean_up.update
#[test]
fn a_run_holds_to_the_embedded_part_by_default_named_with_its_date_and_release() {
    let env = TestEnv::new();

    let report = start_and_finish(&env, "embedded", &json!({}));

    assert_eq!(
        (
            recorded_digest(env.home(), "embedded"),
            rules_provenance(env.home(), "embedded"),
            warning_codes(&report).contains(&"clean_up_rules_fallback".to_owned()),
        ),
        (
            Some(EMBEDDED.to_owned()),
            vec![json!({
                "action": "clean_up_rules",
                "digest": EMBEDDED,
                "source": "embedded",
                "published_at": embedded_date(),
                "applied_by": { "product": "collie", "product_version": "0.0.0" },
                "update": "release",
                "resumed": false,
            })],
            false,
        )
    );
}

/// The embedded part's digest is the Browser cache's digest of its files,
/// so a copy of them that a release publishes is checked as any download
/// is (ADR 0024).
/// Covers: story:5-97
#[test]
fn the_embedded_parts_digest_is_the_browser_caches_digest_of_its_files() {
    let rules = Path::new(env!("CARGO_MANIFEST_DIR")).join("../goodfetch-clean-up-rules/rules");
    let copy = tempfile::tempdir().unwrap();
    for name in [
        "manifest.json",
        "easylist.txt",
        "easyprivacy.txt",
        "fanboy-annoyance.txt",
        "brave-unbreak.txt",
    ] {
        std::fs::copy(rules.join(name), copy.path().join(name)).unwrap();
    }

    assert_eq!(
        goodfetch_engine::browser_cache::content_digest(copy.path())
            .unwrap()
            .to_string(),
        EMBEDDED
    );
}

/// The stand-in daily channel's registry.
const REGISTRY: &str = "registry.test";

/// The stand-in lists' authors.
const LISTS: &str = "lists.test";

/// The Proving ground's seed.
#[cfg(unix)]
const SEED: u64 = 714;

/// The `/ads` page of `clean-up.test`'s ad, and its tracker.
#[cfg(unix)]
const AD: &str = "/img/top-ad-sidebar.gif";
#[cfg(unix)]
const TRACKER: &str = "/js/adobe-analytics.js";

/// The files of a version of the Clean-up rules from `source`, published
/// at `published_at` and expiring at `expires_at`, whose EasyList holds
/// `ads` and EasyPrivacy `trackers`, and its digest by the Browser cache's
/// tree rule.
fn version(
    source: &str,
    published_at: jiff::Timestamp,
    expires_at: jiff::Timestamp,
    ads: &str,
    trackers: &str,
) -> (String, Vec<(&'static str, Vec<u8>)>) {
    let manifest = json!({
        "format_version": CLEAN_UP_RULES.version.to_string(),
        "source": source,
        "published_at": published_at,
        "expires_at": expires_at,
        "lists": {
            "ads": "easylist.txt",
            "trackers": "easyprivacy.txt",
            "annoyances": "fanboy-annoyance.txt",
            "unbreak": "brave-unbreak.txt",
        },
    });
    let files = vec![
        ("manifest.json", format!("{manifest:#}\n").into_bytes()),
        (
            "easylist.txt",
            format!("[Adblock Plus 2.0]\n{ads}").into_bytes(),
        ),
        (
            "easyprivacy.txt",
            format!("[Adblock Plus 2.0]\n{trackers}").into_bytes(),
        ),
        ("fanboy-annoyance.txt", b"[Adblock Plus 2.0]\n".to_vec()),
        ("brave-unbreak.txt", b"[Adblock Plus 2.0]\n".to_vec()),
    ];
    let folder = tempfile::tempdir().unwrap();
    for (name, bytes) in &files {
        std::fs::write(folder.path().join(name), bytes).unwrap();
    }
    let digest = goodfetch_engine::browser_cache::content_digest(folder.path())
        .unwrap()
        .to_string();
    (digest, files)
}

/// `days` days from now, or before it when negative.
fn days_from_now(days: i64) -> jiff::Timestamp {
    jiff::Timestamp::now()
        .checked_add(jiff::SignedDuration::from_hours(24 * days))
        .unwrap()
}

/// Writes `env`'s user configuration so that the stand-in's authority is
/// trusted for its hosts, followed by `sources`, the configuration that
/// names the Clean-up rules' sources, which only configuration sets.
fn configure(env: &TestEnv, stand_in: &StandIn, sources: &str) {
    let authority = env.folder().join("stand-in authority.pem");
    stand_in.write_authority(&authority);
    let file = format!("'{}'", authority.display());
    env.user_configuration(&format!(
        "[settings.tls.trusted_cas]\n\"{REGISTRY}\" = [{file}]\n\"{LISTS}\" = [{file}]\n{sources}"
    ));
}

/// The path the stand-in channel serves the blob of `name`, one of `files`,
/// at.
fn blob_path(files: &[(&str, Vec<u8>)], name: &str) -> String {
    let (_, bytes) = files.iter().find(|(file, _)| *file == name).unwrap();
    format!(
        "/v2/goodfetch/clean-up-rules/blobs/sha256:{:x}",
        sha2::Sha256::digest(bytes)
    )
}

/// The Run settings that map the stand-in's hosts, and the Proving
/// ground's when there is one, to loopback, beside `clean_up`.
fn settings(proving_ground: Option<&ProvingGround>, clean_up: Value) -> Map<String, Value> {
    let mut resolve: Map<String, Value> = proving_ground
        .map(|proving_ground| {
            proving_ground
                .description()
                .resolve
                .iter()
                .map(|(host, address)| (host.clone(), json!([address])))
                .collect()
        })
        .unwrap_or_default();
    for host in [REGISTRY, LISTS] {
        resolve.insert(host.to_owned(), json!(["127.0.0.1"]));
    }
    let mut settings = Map::new();
    crate::page::allow_private(&mut settings, resolve.keys());
    settings.insert("network".to_owned(), json!({ "resolve": resolve }));
    settings.insert("clean_up".to_owned(), clean_up);
    settings
}

/// Starts an Attached engine on `env` whose Browser cache is `cache`.
#[cfg(unix)]
fn engine_with_browser(env: &TestEnv, cache: &Path) -> Attached {
    let mut engine = Attached::start_with(env, COLLIE, BROWSER_DEADLINE, |command| {
        command.env(goodfetch_test_support::BROWSERS_PATH_VARIABLE, cache);
    });
    engine.send(&hello(Product::Collie));
    let _ = engine.next();
    engine
}

/// Answers `answer`'s result, failing the test with it when it has none.
pub(crate) fn result(answer: Value) -> Value {
    match answer {
        Value::Object(mut fields) if fields.contains_key("result") => fields["result"].take(),
        answer => panic!("{answer}"),
    }
}

/// Opens a page of the Run `run_id`, loads `clean-up.test`'s `/ads` page
/// on it, and answers which of its ad and tracker the Proving ground
/// received a request for during the load.
#[cfg(unix)]
fn loads(
    engine: &mut Attached,
    id: i64,
    proving_ground: &ProvingGround,
    run_id: &str,
) -> (bool, bool) {
    let page: PageOpened = opened(&engine.ask(id, "run.new_page", &json!({ "run_id": run_id })));
    loads_on(engine, id, proving_ground, &page)
}

/// Loads `clean-up.test`'s `/ads` page on `page`, and answers which of its
/// ad and tracker the Proving ground received a request for during the
/// load.
#[cfg(unix)]
fn loads_on(
    engine: &mut Attached,
    id: i64,
    proving_ground: &ProvingGround,
    page: &PageOpened,
) -> (bool, bool) {
    let before = requests(proving_ground);
    let url = proving_ground.url("clean-up.test", "/ads");
    let loaded = engine.ask(
        id + 1,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": url }),
    );
    assert_eq!(
        loaded["result"]["response"]["status"],
        json!(200),
        "{loaded}"
    );
    let after = requests(proving_ground);
    let during: Vec<&String> = after.iter().skip(before.len()).collect();
    (
        during.iter().any(|target| *target == AD),
        during.iter().any(|target| *target == TRACKER),
    )
}

/// The targets of the requests `clean-up.test` received, in order.
#[cfg(unix)]
fn requests(proving_ground: &ProvingGround) -> Vec<String> {
    proving_ground
        .received_requests()
        .unwrap()
        .of_the_case()
        .filter(|request| request.host == "clean-up.test")
        .map(|request| request.target.clone())
        .collect()
}

/// The sources and digests of the Clean-up rules Provenance entries of
/// `run_id` in `home`, with whether each was a resume.
fn held(home: &Path, run_id: &str) -> Vec<(Value, Value, Value)> {
    rules_provenance(home, run_id)
        .into_iter()
        .map(|entry| {
            (
                entry["source"].clone(),
                entry["digest"].clone(),
                entry["resumed"].clone(),
            )
        })
        .collect()
}

/// A Run pinned by `clean_up.version` to a daily version holds to it, a
/// Run pinned to another day's version in another home to its own, and a
/// Run resumed from its Checkpoint in that other home fetches its version
/// by digest and blocks exactly what it blocked before, by the Proving
/// ground's record of the requests it received.
/// Covers: story:5-97, setting:clean_up.version, setting:clean_up.channel, operation:run.resume, format:clean-up-rules
#[cfg(unix)]
#[test]
fn runs_pinned_to_two_days_versions_keep_their_own_and_a_resume_in_another_home_blocks_the_same() {
    let (first_home, second_home) = (TestEnv::new(), TestEnv::new());
    let proving_ground = ProvingGround::start(&first_home, SEED).unwrap();
    let stand_in = StandIn::start(&[REGISTRY, LISTS]);
    configure(&first_home, &stand_in, &channel_configuration(&stand_in));
    configure(&second_home, &stand_in, &channel_configuration(&stand_in));
    let (first_day, first_files) = version(
        "daily",
        days_from_now(-1),
        days_from_now(13),
        &format!("{AD}\n"),
        "",
    );
    let (second_day, second_files) = version(
        "daily",
        days_from_now(0),
        days_from_now(14),
        "",
        &format!("{TRACKER}\n"),
    );
    stand_in.publish("first", &first_day, &first_files);
    stand_in.publish("second", &second_day, &second_files);
    let pinned = |digest: &str| settings(Some(&proving_ground), json!({ "version": digest }));

    let first_cache = browser_cache(&first_home).unwrap();
    let mut first = engine_with_browser(&first_home, &first_cache);
    result(first.ask(
        1,
        "run.start",
        &json!({ "run_id": "first", "settings": pinned(&first_day) }),
    ));
    let first_before = loads(&mut first, 2, &proving_ground, "first");
    result(first.ask(4, "run.pause", &json!({ "run_id": "first" })));
    let _ = first.finish();
    let checkpoint = HomeLayout::of(first_home.home())
        .run_folder("first")
        .join("checkpoint.sqlite");

    let second_cache = browser_cache(&second_home).unwrap();
    let mut second = engine_with_browser(&second_home, &second_cache);
    result(second.ask(
        1,
        "run.start",
        &json!({ "run_id": "second", "settings": pinned(&second_day) }),
    ));
    let second_loads = loads(&mut second, 2, &proving_ground, "second");
    result(second.ask(
        4,
        "run.resume",
        &json!({ "run_id": "first", "checkpoint": checkpoint, "settings": pinned(&first_day) }),
    ));
    let first_after = loads(&mut second, 5, &proving_ground, "first");
    result(second.ask(7, "run.finish", &json!({ "run_id": "first" })));
    result(second.ask(8, "run.finish", &json!({ "run_id": "second" })));
    let _ = second.finish();

    assert_eq!(
        (
            (first_before, first_after, second_loads),
            held(first_home.home(), "first"),
            held(second_home.home(), "first"),
            held(second_home.home(), "second"),
            (
                recorded_digest(second_home.home(), "first"),
                recorded_digest(second_home.home(), "second"),
            ),
            // Fetched by its digest's tag at the start, and by the resume in
            // the home that lacked it.
            stand_in
                .asked()
                .iter()
                .filter(|path| **path == manifest_path(&first_day.replacen(':', "-", 1)))
                .count(),
        ),
        (
            ((false, true), (false, true), (true, false)),
            vec![(json!("daily"), json!(first_day), json!(false))],
            vec![(json!("daily"), json!(first_day), json!(true))],
            vec![(json!("daily"), json!(second_day), json!(false))],
            (Some(first_day.clone()), Some(second_day.clone())),
            2,
        )
    );
}

/// The user configuration that names the stand-in's daily channel.
fn channel_configuration(stand_in: &StandIn) -> String {
    format!(
        "[settings.clean_up]\nchannel = \"{}\"\n",
        channel(&stand_in.origin(REGISTRY))
    )
}

/// The user configuration that names the stand-in's four Filter lists.
fn lists_configuration(stand_in: &StandIn) -> String {
    let origin = stand_in.origin(LISTS);
    format!(
        "[settings.clean_up.lists]\nads = \"https://{origin}/easylist.txt\"\ntrackers = \"https://{origin}/easyprivacy.txt\"\nannoyances = \"https://{origin}/fanboy-annoyance.txt\"\nunbreak = \"https://{origin}/brave-unbreak.txt\"\n"
    )
}

/// `clean_up.update = upstream` fetches the Filter lists from the URLs
/// `clean_up.lists` names, drops their cookie sections, and the Run holds
/// to the version they make, by its digest, named in Provenance.
/// Covers: story:5-97, setting:clean_up.update, setting:clean_up.lists, format:clean-up-rules
#[cfg(unix)]
#[test]
fn upstream_lists_are_fetched_from_their_urls_without_their_cookie_sections() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let stand_in = StandIn::start(&[REGISTRY, LISTS]);
    configure(&env, &stand_in, &lists_configuration(&stand_in));
    stand_in.serve(
        "/easylist.txt",
        format!(
            "[Adblock Plus 2.0]\n! Expires: 4 days\n{AD}\n! *** easylist:easylist_cookie/cookie_general_block.txt ***\n{TRACKER}\n"
        )
        .into_bytes(),
    );
    for list in [
        "/easyprivacy.txt",
        "/fanboy-annoyance.txt",
        "/brave-unbreak.txt",
    ] {
        stand_in.serve(list, b"[Adblock Plus 2.0]\n! Expires: 4 days\n".to_vec());
    }
    let cache = browser_cache(&env).unwrap();
    let mut engine = engine_with_browser(&env, &cache);

    result(engine.ask(
        1,
        "run.start",
        &json!({
            "run_id": "upstream",
            "settings": settings(Some(&proving_ground), json!({ "update": "upstream" })),
        }),
    ));
    let loaded = loads(&mut engine, 2, &proving_ground, "upstream");
    result(engine.ask(4, "run.finish", &json!({ "run_id": "upstream" })));
    let _ = engine.finish();

    let recorded = recorded_digest(env.home(), "upstream");
    assert_eq!(
        (
            loaded,
            held(env.home(), "upstream"),
            recorded.as_deref() == Some(EMBEDDED),
        ),
        (
            (false, true),
            vec![(json!("upstream"), json!(recorded), json!(false))],
            false,
        )
    );
}

/// `clean_up.update = upstream` keeps each list's cookie sections as
/// removal-only rules: their network rules never block, their cosmetic
/// rules never hide on the live page, and `page.formats` removes what they
/// match and names the rule in Provenance (ADR 0047, issue 2379).
/// Covers: story:5-97, story:5-98, story:5-100, setting:clean_up.update, setting:clean_up.lists
#[cfg(unix)]
#[test]
fn upstream_lists_keep_cookie_sections_as_removal_only_rules() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let stand_in = StandIn::start(&[REGISTRY, LISTS]);
    configure(&env, &stand_in, &lists_configuration(&stand_in));
    stand_in.serve(
        "/fanboy-annoyance.txt",
        b"[Adblock Plus 2.0]\n! Expires: 4 days\n! *** easylist:easylist_cookie/easylist_cookie_general_block.txt ***\n-cookie-banner-$script\n! *** easylist:easylist_cookie/easylist_cookie_general_hide.txt ***\n##.gdpr-cookie-notice\n"
            .to_vec(),
    );
    for list in ["/easylist.txt", "/easyprivacy.txt", "/brave-unbreak.txt"] {
        stand_in.serve(list, b"[Adblock Plus 2.0]\n! Expires: 4 days\n".to_vec());
    }
    let cache = browser_cache(&env).unwrap();
    let mut engine = engine_with_browser(&env, &cache);
    let mut run_settings = settings(Some(&proving_ground), json!({ "update": "upstream" }));
    run_settings["network"]["resolve"]["consent.test"] =
        run_settings["network"]["resolve"]["clean-up.test"].clone();

    result(engine.ask(
        1,
        "run.start",
        &json!({ "run_id": "upstream-cookies", "settings": run_settings }),
    ));
    let page: PageOpened =
        opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "upstream-cookies" })));
    let page_id = page.page_id;
    result(engine.ask(
        4,
        "page.goto",
        &json!({ "page_id": page_id, "url": proving_ground.url("consent.test", "/cookie-leftover") }),
    ));
    let live = result(engine.ask(
        5,
        "page.evaluate",
        &json!({
            "page_id": page_id,
            "function": "() => { const frame = document.querySelector('.gdpr-cookie-notice iframe'); const inner = frame && frame.contentDocument && frame.contentDocument.querySelector('.gdpr-cookie-notice'); return { display: getComputedStyle(document.querySelector('.gdpr-cookie-notice')).display, frameDisplay: inner ? getComputedStyle(inner).display : null, script: window.__cookieBannerScriptLoaded === true }; }",
        }),
    ));
    let formats = result(engine.ask(
        6,
        "page.formats",
        &json!({ "page_id": page_id, "formats": { "markdown": true, "html": { "kind": "cleaned" } } }),
    ));
    result(engine.ask(7, "run.finish", &json!({ "run_id": "upstream-cookies" })));
    let _ = engine.finish();

    let markdown = formats["markdown"].as_str().unwrap_or_default();
    let cleaned = formats["html"].as_str().unwrap_or_default();
    let removed_named = crate::egress_relay::provenance(&env, "upstream-cookies", "formats")
        .iter()
        .any(|line| {
            line["removed"].as_array().is_some_and(|removed| {
                removed.iter().any(|entry| {
                    entry["rule"] == json!(".gdpr-cookie-notice")
                        && entry["list"] == json!("annoyances")
                })
            })
        });
    assert_eq!(
        (
            live["value"]["display"].as_str() != Some("none"),
            live["value"]["frameDisplay"]
                .as_str()
                .is_some_and(|d| d != "none"),
            live["value"]["script"] == json!(true),
            markdown.contains("The article's text"),
            markdown.contains("Unknown vendor cookie notice left by the runner"),
            cleaned.contains("gdpr-cookie-notice"),
            removed_named,
        ),
        (true, true, true, true, false, false, true)
    );
}

/// A Run that `clean_up.version` pins to a daily version older than 14
/// days, and past its expiry, holds to it, and its Run report warns that
/// its rules are stale.
/// Covers: story:5-97, setting:clean_up.version, setting:clean_up.channel, format:clean-up-rules
#[test]
fn a_run_pinned_to_a_version_older_than_14_days_holds_to_it_with_a_stale_warning() {
    let env = TestEnv::new();
    let stand_in = StandIn::start(&[REGISTRY, LISTS]);
    configure(&env, &stand_in, &channel_configuration(&stand_in));
    let (old, files) = version("daily", days_from_now(-20), days_from_now(-6), "", "");
    stand_in.publish("an-old-tag", &old, &files);
    let pinned = json!({ "version": old });

    let report = start_and_finish(&env, "pinned", &Value::Object(settings(None, pinned)));

    let warnings = warning_codes(&report);
    assert_eq!(
        (
            recorded_digest(env.home(), "pinned"),
            held(env.home(), "pinned"),
            warnings.contains(&"clean_up_rules_stale".to_owned()),
            warnings.contains(&"clean_up_rules_fallback".to_owned()),
        ),
        (
            Some(old.clone()),
            vec![(json!("daily"), json!(old), json!(false))],
            true,
            false,
        )
    );
}

/// Starts the Run `run_id` with `settings` on a new Attached engine of
/// `env`, and answers `run.start`'s whole answer.
fn start(env: &TestEnv, run_id: &str, settings: &Value) -> Value {
    let mut engine = Attached::start(env, COLLIE);
    engine.send(&hello(Product::Collie));
    let _ = engine.next();
    let answer = engine.ask(
        1,
        "run.start",
        &json!({ "run_id": run_id, "settings": settings }),
    );
    let _ = engine.finish();
    answer
}

/// The Error code of `answer`, and its `failure`, when it failed.
fn refused(answer: &Value) -> (Value, Value) {
    let data = &answer["error"]["data"];
    (data["code"].clone(), data["failure"].clone())
}

/// `clean_up.update = daily` is refused when the Run starts, as
/// `capability_unavailable` naming the setting, until the engine checks the
/// channel's signature.
/// Covers: story:5-97, setting:clean_up.update, error:capability_unavailable
#[test]
fn what_the_engine_cannot_do_yet_is_refused_when_the_run_starts() {
    let env = TestEnv::new();
    let answer = start(&env, "daily", &json!({ "clean_up": { "update": "daily" } }));
    let data = &answer["error"]["data"];

    assert_eq!(
        (data["code"].clone(), data["key"].clone()),
        (json!("capability_unavailable"), json!("clean_up.update"))
    );
}

/// The Clean-up rules' sources are set only by Operator policy and user
/// and project configuration: a run's `clean_up.channel` or
/// `clean_up.lists` is `setting_locked`, so a Recipe or an agent cannot
/// point the engine's fetches at another host.
/// Covers: setting:clean_up.channel, setting:clean_up.lists, error:setting_locked
#[test]
fn a_runs_own_clean_up_sources_are_setting_locked() {
    let env = TestEnv::new();

    let answers: Vec<Value> = [
        json!({ "clean_up": { "channel": "elsewhere.test/rules" } }),
        json!({ "clean_up": { "lists": { "ads": "https://elsewhere.test/ads.txt" } } }),
    ]
    .iter()
    .enumerate()
    .map(|(index, settings)| {
        start(&env, &format!("locked-{index}"), settings)["error"]["data"]["code"].clone()
    })
    .collect();

    assert_eq!(
        answers,
        vec![json!("setting_locked"), json!("setting_locked")]
    );
}

/// A `clean_up.version` the engine cannot have refuses the start, and no
/// Run, and no version, is recorded: a value that is no digest is
/// `setting_invalid`; one the channel does not serve, one whose file is
/// not the bytes its digest names, one the channel serves as files of
/// another digest, and one `egress.offline` keeps from being fetched are
/// the Browser cache's download refusals.
/// Covers: story:5-97, setting:clean_up.version, setting:clean_up.channel, error:setting_invalid, error:artifact_download_failed, error:artifact_unavailable_offline
#[test]
fn a_pinned_version_the_engine_cannot_have_refuses_the_start() {
    let env = TestEnv::new();
    let stand_in = StandIn::start(&[REGISTRY, LISTS]);
    configure(&env, &stand_in, &channel_configuration(&stand_in));
    let (absent, _) = version(
        "daily",
        days_from_now(-1),
        days_from_now(13),
        "/absent\n",
        "",
    );
    let (tampered, tampered_files) = version(
        "daily",
        days_from_now(-1),
        days_from_now(13),
        "/tampered\n",
        "",
    );
    stand_in.publish("tampered", &tampered, &tampered_files);
    stand_in.serve(
        &blob_path(&tampered_files, "easylist.txt"),
        b"[Adblock Plus 2.0]\n/swapped\n".to_vec(),
    );
    let (named, _) = version(
        "daily",
        days_from_now(-1),
        days_from_now(13),
        "/named\n",
        "",
    );
    let (served, served_files) = version(
        "daily",
        days_from_now(-1),
        days_from_now(13),
        "/served\n",
        "",
    );
    stand_in.publish("served", &served, &served_files);
    stand_in.serve(
        &manifest_path(&named.replacen(':', "-", 1)),
        stand_in.served(&manifest_path("served")).unwrap(),
    );
    let pinned = |digest: &str| Value::Object(settings(None, json!({ "version": digest })));
    let mut offline = settings(None, json!({ "version": absent }));
    offline.insert("egress".to_owned(), json!({ "offline": true }));

    let answers = [
        ("malformed", pinned("sha256:not-hex")),
        ("absent", pinned(&absent)),
        ("tampered", pinned(&tampered)),
        ("other", pinned(&named)),
        ("offline", Value::Object(offline)),
    ]
    .map(|(run_id, settings)| {
        let answer = start(&env, run_id, &settings);
        (refused(&answer), run_folder(env.home(), run_id).exists())
    });

    assert_eq!(
        answers,
        [
            ((json!("setting_invalid"), Value::Null), false),
            (
                (json!("artifact_download_failed"), json!("http_status")),
                false
            ),
            (
                (json!("artifact_download_failed"), json!("digest_mismatch")),
                false
            ),
            (
                (json!("artifact_download_failed"), json!("digest_mismatch")),
                false
            ),
            ((json!("artifact_unavailable_offline"), Value::Null), false),
        ]
    );
}

/// The daily channel's manifest is JSON from outside: a pinned version whose
/// manifest nests past `network.max_json_depth` refuses the start naming the
/// setting, and no Run is recorded; a Run that lowers the setting below a
/// manifest it would read refuses that one too.
/// Covers: story:5-97, setting:clean_up.version, setting:network.max_json_depth, error:response_limit_exceeded
#[test]
fn a_pinned_versions_manifest_past_the_json_depth_refuses_the_start() {
    let env = TestEnv::new();
    let stand_in = StandIn::start(&[REGISTRY, LISTS]);
    configure(&env, &stand_in, &channel_configuration(&stand_in));
    let (deep, _) = version("daily", days_from_now(-1), days_from_now(13), "/deep\n", "");
    let (open, close) = ("[".repeat(129), "]".repeat(129));
    stand_in.serve(
        &manifest_path(&deep.replacen(':', "-", 1)),
        format!("{open}{close}").into_bytes(),
    );
    let (served, served_files) = version(
        "daily",
        days_from_now(-1),
        days_from_now(13),
        "/served\n",
        "",
    );
    stand_in.publish("served", &served, &served_files);
    let mut lowered = settings(None, json!({ "version": served }));
    lowered["network"]["max_json_depth"] = json!(1);

    let answers = [
        (
            "deep",
            Value::Object(settings(None, json!({ "version": deep }))),
        ),
        ("lowered", Value::Object(lowered)),
    ]
    .map(|(run_id, settings)| {
        let answer = start(&env, run_id, &settings);
        (
            answer["error"]["data"]["code"].clone(),
            answer["error"]["data"]["setting"].clone(),
            run_folder(env.home(), run_id).exists(),
        )
    });

    let refused = (
        json!("response_limit_exceeded"),
        json!("network.max_json_depth"),
        false,
    );
    assert_eq!(answers, [refused.clone(), refused]);
}

/// The reasons the Clean-up rules entries of `run_id`'s Provenance give for
/// a fallback.
fn fallback_reasons(home: &Path, run_id: &str) -> Vec<Value> {
    rules_provenance(home, run_id)
        .iter()
        .map(|entry| entry["fallback"]["reason"].clone())
        .collect()
}

/// When the Filter lists' authors refuse them, or do not answer within
/// `clean_up.fetch_timeout`, a new Run holds to the embedded part instead,
/// at once, and its Run report and Provenance say why.
/// Covers: story:5-97, setting:clean_up.update, setting:clean_up.lists, setting:clean_up.fetch_timeout
#[test]
fn upstream_lists_refused_or_stalled_fall_back_to_the_embedded_part_with_a_warning() {
    let env = TestEnv::new();
    let stand_in = StandIn::start(&[REGISTRY, LISTS]);
    configure(&env, &stand_in, &lists_configuration(&stand_in));
    let upstream = json!({ "update": "upstream", "fetch_timeout": 1000 });

    let refused = start_and_finish(
        &env,
        "refused",
        &Value::Object(settings(None, upstream.clone())),
    );
    stand_in.stall("/easylist.txt");
    let started = std::time::Instant::now();
    let stalled = start_and_finish(&env, "stalled", &Value::Object(settings(None, upstream)));
    let waited = started.elapsed();

    assert_eq!(
        (
            [refused, stalled].map(|report| {
                warning_codes(&report).contains(&"clean_up_rules_fallback".to_owned())
            }),
            [
                recorded_digest(env.home(), "refused"),
                recorded_digest(env.home(), "stalled"),
            ],
            [
                fallback_reasons(env.home(), "refused"),
                fallback_reasons(env.home(), "stalled"),
            ],
            waited < std::time::Duration::from_secs(20),
        ),
        (
            [true, true],
            [Some(EMBEDDED.to_owned()), Some(EMBEDDED.to_owned())],
            [vec![json!("refused")], vec![json!("timed_out")]],
            true,
        )
    );
}

/// A Filter lists' author is trusted only under the certificate
/// authorities `tls.trusted_cas` lists for its own domain, as a site is
/// (ADR 0042): with the stand-in's authority listed for the daily
/// channel's registry alone, no list is asked for and a new Run holds to
/// the embedded part, while with it listed for the lists' domain too, the
/// Run holds to the lists it fetched.
/// Covers: story:5-97, setting:tls.trusted_cas, setting:clean_up.update, setting:clean_up.lists
#[test]
fn upstream_lists_are_trusted_only_under_the_authorities_listed_for_their_own_domain() {
    let (elsewhere, own) = (TestEnv::new(), TestEnv::new());
    let stand_in = StandIn::start(&[REGISTRY, LISTS]);
    for list in [
        "/easylist.txt",
        "/easyprivacy.txt",
        "/fanboy-annoyance.txt",
        "/brave-unbreak.txt",
    ] {
        stand_in.serve(list, b"[Adblock Plus 2.0]\n! Expires: 4 days\n".to_vec());
    }
    let authority = elsewhere.folder().join("stand-in authority.pem");
    stand_in.write_authority(&authority);
    elsewhere.user_configuration(&format!(
        "[settings.tls.trusted_cas]\n\"{REGISTRY}\" = ['{}']\n{}",
        authority.display(),
        lists_configuration(&stand_in)
    ));
    configure(&own, &stand_in, &lists_configuration(&stand_in));
    let upstream = Value::Object(settings(None, json!({ "update": "upstream" })));

    let refused = start_and_finish(&elsewhere, "elsewhere", &upstream);
    let asked_while_refused = stand_in.asked();
    let fetched = start_and_finish(&own, "own", &upstream);

    assert_eq!(
        (
            asked_while_refused,
            fallback_reasons(elsewhere.home(), "elsewhere"),
            held(own.home(), "own")
                .into_iter()
                .map(|(source, _, _)| source)
                .collect::<Vec<_>>(),
            [refused, fetched].map(|report| {
                warning_codes(&report).contains(&"clean_up_rules_fallback".to_owned())
            }),
        ),
        (
            Vec::<String>::new(),
            vec![json!("unreachable")],
            vec![json!("upstream")],
            [true, false],
        )
    );
}

/// A Run whose version's files go from the Browser cache before its first
/// page loads blocks with the embedded part, and Provenance and the Run
/// report say so, naming the version it recorded. A Run whose own settings
/// turn a Filter list on loads its lists as it starts (ADR 0047's note of
/// 2026-11-16, #2688), so this Run turns every list off and its Session
/// turns them on: the lists load on that Session's first page, after the
/// files went.
/// Covers: story:5-97, setting:clean_up.version, format:clean-up-rules
#[cfg(unix)]
#[test]
fn a_version_whose_files_went_before_the_first_page_falls_back_with_a_warning() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let stand_in = StandIn::start(&[REGISTRY, LISTS]);
    configure(&env, &stand_in, &channel_configuration(&stand_in));
    let (pinned, files) = version("daily", days_from_now(-1), days_from_now(13), "", "");
    stand_in.publish("pinned", &pinned, &files);
    let cache = browser_cache(&env).unwrap();
    let mut engine = engine_with_browser(&env, &cache);
    let mut run_settings = settings(Some(&proving_ground), json!({ "version": pinned }));
    run_settings.insert(
        "filter_lists".to_owned(),
        json!({ "ads": false, "trackers": false, "annoyances": false }),
    );
    result(engine.ask(
        1,
        "run.start",
        &json!({ "run_id": "gone", "settings": run_settings }),
    ));
    let session = result(engine.ask(
        2,
        "run.new_session",
        &json!({
            "run_id": "gone",
            "settings": { "filter_lists": { "ads": true, "trackers": true } },
        }),
    ));
    std::fs::remove_dir_all(cache.join("clean_up_rules")).unwrap();

    let page = opened(&engine.ask(
        3,
        "session.new_page",
        &json!({ "session_id": session["session_id"] }),
    ));
    let loaded = loads_on(&mut engine, 4, &proving_ground, &page);
    let report = result(engine.ask(6, "run.finish", &json!({ "run_id": "gone" })));
    let _ = engine.finish();

    let entries = rules_provenance(env.home(), "gone");
    assert_eq!(
        (
            loaded,
            entries
                .iter()
                .map(|entry| (
                    entry["digest"].clone(),
                    entry["fallback"]["reason"].clone(),
                    entry["recorded"].clone(),
                ))
                .collect::<Vec<_>>(),
            warning_codes(&report).contains(&"clean_up_rules_fallback".to_owned()),
        ),
        (
            (false, false),
            vec![
                (json!(pinned), Value::Null, Value::Null),
                (json!(EMBEDDED), json!("not_loaded"), json!(pinned)),
            ],
            true,
        )
    );
}

/// Every Provenance entry of `run_id` in `home` whose `action` is `action`.
#[cfg(unix)]
fn provenance_action(home: &Path, run_id: &str, action: &str) -> Vec<Value> {
    std::fs::read_to_string(run_folder(home, run_id).join(RUN_TRACE_PROVENANCE))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|entry| entry["action"] == json!(action))
        .collect()
}

/// Evaluates `document.getElementById("result").textContent` on `page_id`.
#[cfg(unix)]
fn read_result_text(
    engine: &mut Attached,
    id: i64,
    page_id: &goodfetch_protocol::page::PageId,
) -> String {
    let evaluated = result(engine.ask(
        id,
        "page.evaluate",
        &json!({
            "page_id": page_id,
            "function": "() => document.getElementById('result').textContent",
        }),
    ));
    evaluated["value"].as_str().unwrap_or_default().to_owned()
}

/// Starts a Run with `filter_lists.extra` pointing at the Proving ground's
/// `/extra-list.txt`: the Run starts and blocks `/js/extra-only.js` on
/// `/extra` while `/js/site.js` and its cookie-section URL
/// `/js/cookie-section-only.js` still load.
/// Covers: setting:filter_lists.extra
#[cfg(unix)]
#[test]
fn filter_lists_extra_fetches_proving_ground_list_and_blocks_its_rules() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let mut engine = engine_with_browser(&env, &cache);
    let extra_url = proving_ground.url("clean-up.test", "/extra-list.txt");
    let mut run_settings = settings(Some(&proving_ground), json!({}));
    run_settings.insert("filter_lists".to_owned(), json!({ "extra": [extra_url] }));
    result(engine.ask(
        1,
        "run.start",
        &json!({ "run_id": "extra-block", "settings": run_settings }),
    ));
    let page = opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "extra-block" })));
    let before = requests(&proving_ground);
    let loaded = result(engine.ask(
        3,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": proving_ground.url("clean-up.test", "/extra") }),
    ));
    assert_eq!(loaded["response"]["status"], json!(200));
    let after = requests(&proving_ground);
    let during: Vec<&String> = after.iter().skip(before.len()).collect();
    result(engine.ask(4, "run.finish", &json!({ "run_id": "extra-block" })));
    let _ = engine.finish();

    assert!(during.iter().any(|t| *t == "/js/site.js"), "{during:?}");
    assert!(
        during.iter().any(|t| *t == "/js/cookie-section-only.js"),
        "cookie section must not block: {during:?}"
    );
    assert!(
        !during.iter().any(|t| *t == "/js/extra-only.js"),
        "extra list must block /js/extra-only.js: {during:?}"
    );
}

/// `filter_lists.page_scriptlets: true` runs a built-in list's scriptlet and
/// runs an `extra` list's scriptlet ONLY when set in Operator policy, user or
/// project configuration (recording Provenance as that configuration's), never
/// when set on the Run itself; cookie-section scriptlets never run either way.
/// Covers: setting:filter_lists.page_scriptlets, setting:filter_lists.extra
#[cfg(unix)]
#[test]
fn filter_lists_page_scriptlets_runs_extra_scriptlets_only_when_configured_and_records_provenance()
{
    // 1) `filter_lists.extra` in user configuration: scriptlet runs and is attributed.
    let configured_env = TestEnv::new();
    let proving_ground = ProvingGround::start(&configured_env, SEED).unwrap();
    let extra_url = proving_ground.url("clean-up.test", "/extra-list.txt");
    configured_env.user_configuration(&format!(
        "[settings.filter_lists]\nextra = [\"{extra_url}\"]\n"
    ));
    let cache = browser_cache(&configured_env).unwrap();
    let mut engine = engine_with_browser(&configured_env, &cache);
    let mut run_settings = settings(Some(&proving_ground), json!({}));
    run_settings.insert(
        "filter_lists".to_owned(),
        json!({ "page_scriptlets": true }),
    );
    result(engine.ask(
        1,
        "run.start",
        &json!({ "run_id": "scriptlets-user", "settings": run_settings }),
    ));
    let page = opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "scriptlets-user" })));
    let goto = result(engine.ask(
        3,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": proving_ground.url("clean-up.test", "/scriptlet") }),
    ));
    assert_eq!(goto["response"]["status"], json!(200));
    let user_text = read_result_text(&mut engine, 4, &page.page_id);
    let reload = result(engine.ask(5, "page.reload", &json!({ "page_id": page.page_id })));
    assert_eq!(reload["response"]["status"], json!(200));
    let reload_text = read_result_text(&mut engine, 6, &page.page_id);
    let audit = result(engine.ask(7, "audit.export", &json!({})));
    let user_report = result(engine.ask(8, "run.finish", &json!({ "run_id": "scriptlets-user" })));
    let _ = engine.finish();

    let user_entries =
        provenance_action(configured_env.home(), "scriptlets-user", "page_scriptlets");
    assert_eq!(user_text, "extra=from_extra;cookie=none;builtin=none");
    assert_eq!(reload_text, "extra=from_extra;cookie=none;builtin=none");
    let audit_entries = audit["entries"].as_array().cloned().unwrap_or_default();
    assert!(
        audit_entries.iter().any(|entry| {
            entry["kind"] == json!("filter_list_extra_scriptlets")
                && entry["details"]["layer"] == json!("user_configuration")
        }),
        "expected filter_list_extra_scriptlets in Audit log: {audit}"
    );
    assert!(
        warning_codes(&user_report).contains(&"fingerprint_js_injection".to_owned()),
        "{user_report}"
    );
    assert!(user_entries.len() >= 2, "{user_entries:?}");
    assert_eq!(user_entries[0]["source"], json!("extra"));
    assert_eq!(
        user_entries[0]["configured_by"],
        json!("user_configuration")
    );
    assert!(
        user_entries[0]["invocations"]
            .as_array()
            .is_some_and(|list| list.iter().any(|v| v
                .as_str()
                .is_some_and(|s| s.contains("__goodfetchExtraScriptlet")))),
        "{user_entries:?}"
    );

    // 2) `filter_lists.extra` in Run settings: scriptlet does NOT run, while blocking still works.
    let run_env = TestEnv::new();
    let run_cache = browser_cache(&run_env).unwrap();
    let mut engine = engine_with_browser(&run_env, &run_cache);
    let mut run_layer_settings = settings(Some(&proving_ground), json!({}));
    run_layer_settings.insert(
        "filter_lists".to_owned(),
        json!({ "extra": [extra_url], "page_scriptlets": true }),
    );
    result(engine.ask(
        1,
        "run.start",
        &json!({ "run_id": "scriptlets-run", "settings": run_layer_settings }),
    ));
    let page = opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "scriptlets-run" })));
    let goto = result(engine.ask(
        3,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": proving_ground.url("clean-up.test", "/scriptlet") }),
    ));
    assert_eq!(goto["response"]["status"], json!(200));
    let run_text = read_result_text(&mut engine, 4, &page.page_id);
    result(engine.ask(5, "run.finish", &json!({ "run_id": "scriptlets-run" })));
    let _ = engine.finish();

    assert_eq!(run_text, "extra=none;cookie=none;builtin=none");
    assert_eq!(
        provenance_action(run_env.home(), "scriptlets-run", "page_scriptlets"),
        Vec::<Value>::new()
    );
}

/// `filter_lists.page_scriptlets: true` also runs a built-in Filter list's
/// scriptlet and records it in Provenance under `source: "filter_lists"`.
/// Covers: setting:filter_lists.page_scriptlets
#[cfg(unix)]
#[test]
fn filter_lists_page_scriptlets_runs_built_in_list_scriptlet() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let stand_in = StandIn::start(&[REGISTRY, LISTS]);
    configure(&env, &stand_in, &lists_configuration(&stand_in));
    stand_in.serve(
        "/easylist.txt",
        b"[Adblock Plus 2.0]\n! Expires: 4 days\nclean-up.test##+js(set, __goodfetchBuiltInScriptlet, from_builtin)\n".to_vec(),
    );
    for list in [
        "/easyprivacy.txt",
        "/fanboy-annoyance.txt",
        "/brave-unbreak.txt",
    ] {
        stand_in.serve(list, b"[Adblock Plus 2.0]\n! Expires: 4 days\n".to_vec());
    }
    let cache = browser_cache(&env).unwrap();
    let mut engine = engine_with_browser(&env, &cache);
    let mut run_settings = settings(Some(&proving_ground), json!({ "update": "upstream" }));
    run_settings.insert(
        "filter_lists".to_owned(),
        json!({ "page_scriptlets": true }),
    );
    result(engine.ask(
        1,
        "run.start",
        &json!({ "run_id": "scriptlets-builtin", "settings": run_settings }),
    ));
    let page = opened(&engine.ask(
        2,
        "run.new_page",
        &json!({ "run_id": "scriptlets-builtin" }),
    ));
    let goto = result(engine.ask(
        3,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": proving_ground.url("clean-up.test", "/scriptlet") }),
    ));
    assert_eq!(goto["response"]["status"], json!(200));
    let text = read_result_text(&mut engine, 4, &page.page_id);
    result(engine.ask(5, "run.finish", &json!({ "run_id": "scriptlets-builtin" })));
    let _ = engine.finish();

    let entries = provenance_action(env.home(), "scriptlets-builtin", "page_scriptlets");
    assert_eq!(text, "extra=none;cookie=none;builtin=from_builtin");
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!(entries[0]["source"], json!("filter_lists"));
}

/// An `identified` Session with `browser.block_resources: ["image"]` receives
/// no `block_resources_visible` warning, while `standard` and `stealth`
/// Sessions with the same setting each receive one.
/// Covers: setting:browser.block_resources, setting:browser.access_mode
#[cfg(unix)]
#[test]
fn identified_session_gets_no_block_resources_visible_warning_while_standard_and_stealth_do() {
    const RFC_KEY: &str = r#"{"kty":"OKP","crv":"Ed25519","d":"n4Ni-HpISpVObnQMW0wOhCKROaIKqKtW_2ZYb2p9KcU","x":"JrQLj5P_89iXES9-vFgrIy29clF9CC_oPPsw3c5D0bs"}"#;

    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let mut engine = Attached::start_with(&env, COLLIE, BROWSER_DEADLINE, |command| {
        command
            .env(goodfetch_test_support::BROWSERS_PATH_VARIABLE, &cache)
            .env("TEST_BOT_SIGNING_KEY", RFC_KEY);
    });
    engine.send(&hello(Product::Collie));
    let _ = engine.next();

    let modes = [
        (
            "mode-identified",
            json!({
                "browser": { "access_mode": "identified", "block_resources": ["image"] },
                "identified": {
                    "signing_key": "env:TEST_BOT_SIGNING_KEY",
                    "signature_agent": "https://bot.example",
                },
            }),
        ),
        (
            "mode-standard",
            json!({
                "browser": { "access_mode": "standard", "block_resources": ["image"] },
            }),
        ),
        (
            "mode-stealth",
            json!({
                "browser": { "access_mode": "stealth", "block_resources": ["image"], "headless": true },
                "stealth": {
                    "fingerprint_method": "basic",
                    "generated_identity": false,
                    "human_input": false,
                },
            }),
        ),
    ];
    let mut id = 1_i64;
    let mut warned = Vec::new();
    for (run_id, run_settings) in modes {
        result(engine.ask(
            id,
            "run.start",
            &json!({ "run_id": run_id, "settings": run_settings }),
        ));
        id += 1;
        let _page = opened(&engine.ask(id, "run.new_page", &json!({ "run_id": run_id })));
        id += 1;
        let report = result(engine.ask(id, "run.finish", &json!({ "run_id": run_id })));
        id += 1;
        warned.push((
            run_id,
            warning_codes(&report).contains(&"block_resources_visible".to_owned()),
        ));
    }
    let _ = engine.finish();

    assert_eq!(
        warned,
        vec![
            ("mode-identified", false),
            ("mode-standard", true),
            ("mode-stealth", true),
        ]
    );
}

/// Each navigated page's Provenance (`page_blocking`) records whether blocking
/// was on, the Clean-up rules version digest, and how many requests the Filter
/// lists blocked during its load.
/// Covers: story:5-97
#[cfg(unix)]
#[test]
fn page_provenance_records_whether_blocking_was_on_and_blocked_request_count() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let mut engine = engine_with_browser(&env, &cache);
    let run_settings = settings(Some(&proving_ground), json!({}));
    result(engine.ask(
        1,
        "run.start",
        &json!({ "run_id": "prov-blocking", "settings": run_settings }),
    ));
    let on_page = opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "prov-blocking" })));
    let ads_url = proving_ground.url("clean-up.test", "/ads");
    let loaded = result(engine.ask(
        3,
        "page.goto",
        &json!({ "page_id": on_page.page_id, "url": ads_url }),
    ));
    assert_eq!(loaded["response"]["status"], json!(200));

    let off_session = result(engine.ask(
        4,
        "run.new_session",
        &json!({
            "run_id": "prov-blocking",
            "settings": {
                "filter_lists": { "ads": false, "trackers": false, "annoyances": false }
            },
        }),
    ));
    let off_page = opened(&engine.ask(
        5,
        "session.new_page",
        &json!({ "session_id": off_session["session_id"] }),
    ));
    let loaded_off = result(engine.ask(
        6,
        "page.goto",
        &json!({ "page_id": off_page.page_id, "url": ads_url }),
    ));
    assert_eq!(loaded_off["response"]["status"], json!(200));
    result(engine.ask(7, "run.finish", &json!({ "run_id": "prov-blocking" })));
    let _ = engine.finish();

    let entries = provenance_action(env.home(), "prov-blocking", "page_blocking");
    assert_eq!(entries.len(), 2, "{entries:?}");
    assert_eq!(entries[0]["blocking"], json!(true));
    assert_eq!(entries[0]["clean_up_rules"], json!(EMBEDDED));
    assert_eq!(entries[0]["blocked_requests"], json!(3));
    assert_eq!(entries[1]["blocking"], json!(false));
    assert_eq!(entries[1]["clean_up_rules"], Value::Null);
    assert_eq!(entries[1]["blocked_requests"], json!(0));
}

/// Covers: story:5-100, setting:consent.on_wall, setting:consent.domains, operation:audit.export, operation:session.save_identity, operation:page.pause_answer
#[cfg(unix)]
#[test]
fn consent_wall_ask_audit_and_saved_identity_drops_only_consent_items() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    // 1) `consent.domains = ["consent.test"]` records `consent_wall_accepted` in Audit log.
    env.user_configuration("[settings.consent]\ndomains = [\"consent.test\"]\n");
    let mut engine = engine_with_browser(&env, &cache);
    let mut approved_settings = settings(Some(&proving_ground), json!({}));
    approved_settings["network"]["resolve"]["consent.test"] =
        approved_settings["network"]["resolve"]["clean-up.test"].clone();
    result(engine.ask(
        1,
        "run.start",
        &json!({ "run_id": "consent-audit-approved", "settings": approved_settings }),
    ));
    let page = opened(&engine.ask(
        2,
        "run.new_page",
        &json!({ "run_id": "consent-audit-approved" }),
    ));
    let loaded = result(engine.ask(
        3,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": proving_ground.url("consent.test", "/wall") }),
    ));
    assert_eq!(loaded["response"]["status"], json!(200));
    let audit = result(engine.ask(4, "audit.export", &json!({})));
    result(engine.ask(
        5,
        "run.finish",
        &json!({ "run_id": "consent-audit-approved" }),
    ));
    let _ = engine.finish();
    assert!(
        audit["entries"]
            .as_array()
            .is_some_and(|entries| entries.iter().any(|entry| {
                entry["kind"] == json!("consent_wall_accepted")
                    && entry["details"]["domain"] == json!("consent.test")
                    && entry["details"]["layer"] == json!("user_configuration")
            })),
        "expected consent_wall_accepted Audit entry for approved domain: {audit}"
    );

    // 2) `consent.on_wall: ask` (without `consent.domains`): raises Human pause,
    // records `consent_wall_accepted` Audit entry on Done, and `session.save_identity`
    // drops ONLY consent-set cookie/localStorage while preserving pre-existing login state.
    let ask_env = TestEnv::new();
    let ask_cache = browser_cache(&ask_env).unwrap();
    let mut engine = Attached::start_with(&ask_env, COLLIE, BROWSER_DEADLINE, |command| {
        command.env(goodfetch_test_support::BROWSERS_PATH_VARIABLE, &ask_cache);
    });
    let mut cli_hello = hello(Product::Collie);
    cli_hello["params"]["surface"] = json!("cli");
    engine.send(&cli_hello);
    let _ = engine.next();
    let mut ask_settings = settings(Some(&proving_ground), json!({}));
    ask_settings["network"]["resolve"]["consent.test"] =
        ask_settings["network"]["resolve"]["clean-up.test"].clone();
    ask_settings.insert("consent".to_owned(), json!({ "on_wall": "ask" }));
    result(engine.ask(
        10,
        "run.start",
        &json!({ "run_id": "consent-ask-save", "settings": ask_settings }),
    ));
    let session = result(engine.ask(
        11,
        "run.new_session",
        &json!({ "run_id": "consent-ask-save" }),
    ));
    let session_id = session["session_id"].as_str().unwrap().to_owned();
    let page = opened(&engine.ask(12, "session.new_page", &json!({ "session_id": session_id })));
    let helper_page = opened(&engine.ask(
        120,
        "session.new_page",
        &json!({ "session_id": session_id }),
    ));

    // Seed pre-existing login cookie + localStorage on `consent.test`.
    let notice_url = proving_ground.url("consent.test", "/gpc");
    result(engine.ask(
        13,
        "page.goto",
        &json!({ "page_id": helper_page.page_id, "url": notice_url }),
    ));
    result(engine.ask(
        14,
        "session.add_cookies",
        &json!({
            "session_id": session_id,
            "cookies": [{
                "name": "session_login",
                "value": "keep_login_cookie",
                "url": notice_url,
            }]
        }),
    ));
    result(engine.ask(
        15,
        "page.evaluate",
        &json!({
            "page_id": helper_page.page_id,
            "function": "() => { localStorage.setItem('auth_token', 'keep_login_storage'); return true; }",
        }),
    ));

    // Navigate to `/wall` -> triggers `consent.on_wall: ask` Human pause.
    let wall_url = proving_ground.url("consent.test", "/wall");
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": 16,
        "method": "page.goto",
        "params": { "page_id": page.page_id, "url": wall_url },
    }));
    let mut after: Option<Value> = None;
    let mut pause_reason = None;
    for req_id in 100..132 {
        let params = match &after {
            Some(pos) => json!({ "run_id": "consent-ask-save", "after": pos }),
            None => json!({ "run_id": "consent-ask-save" }),
        };
        engine.send(&json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "run.progress",
            "params": params,
        }));
        let reply = loop {
            let msg = engine.next().unwrap();
            if msg["id"] == 16 {
                panic!("page.goto /wall ended before consent.on_wall: ask pause: {msg}");
            }
            if msg["id"] == req_id {
                break msg;
            }
        };
        if let Some(pauses) = reply["result"]["pauses"].as_array()
            && let Some(found) = pauses.iter().find(|p| p["page"] == json!(page.page_id))
        {
            pause_reason = found["reason"].as_str().map(ToOwned::to_owned);
            break;
        }
        after = reply["result"].get("position").cloned();
    }
    assert!(
        pause_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("consent.test")),
        "expected consent.on_wall: ask pause naming consent.test: {pause_reason:?}"
    );

    // Simulate person accepting consent while paused: sets consent cookie +
    // origin localStorage (via the unpaused sibling page in the same Session).
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": 200,
        "method": "session.add_cookies",
        "params": {
            "session_id": session_id,
            "cookies": [{
                "name": "consent_choice",
                "value": "accepted_all",
                "url": wall_url,
            }]
        },
    }));
    loop {
        let msg = engine.next().unwrap();
        if msg["id"] == 200 {
            assert!(msg["error"].is_null(), "add consent cookie failed: {msg}");
            break;
        }
    }
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": 201,
        "method": "page.evaluate",
        "params": {
            "page_id": helper_page.page_id,
            "function": "() => { localStorage.setItem('consent_pref', 'all'); return true; }",
        },
    }));
    loop {
        let msg = engine.next().unwrap();
        if msg["id"] == 201 {
            assert!(msg["error"].is_null(), "set consent storage failed: {msg}");
            break;
        }
    }

    // Answer Done -> `page.goto` completes and records consent diff + Audit entry.
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": 202,
        "method": "page.pause_answer",
        "params": { "page_id": page.page_id, "answer": "done" },
    }));
    let mut goto_done = None;
    let mut answer_done = false;
    while goto_done.is_none() || !answer_done {
        let msg = engine.next().unwrap();
        if msg["id"] == 202 {
            assert!(msg["error"].is_null(), "pause_answer failed: {msg}");
            answer_done = true;
        } else if msg["id"] == 16 {
            goto_done = Some(msg);
        }
    }
    assert!(
        goto_done.as_ref().unwrap()["error"].is_null(),
        "goto after ask pause Done failed: {goto_done:?}"
    );

    let ask_audit = result(engine.ask(203, "audit.export", &json!({})));
    assert!(
        ask_audit["entries"]
            .as_array()
            .is_some_and(|entries| entries.iter().any(|entry| {
                entry["kind"] == json!("consent_wall_accepted")
                    && entry["details"]["domain"] == json!("consent.test")
            })),
        "expected consent_wall_accepted Audit entry after ask pause: {ask_audit}"
    );

    // Save identity under a Run whose `consent.domains` does NOT include `consent.test`.
    result(engine.ask(
        204,
        "session.save_identity",
        &json!({ "session_id": session_id, "name": "consent-filtered" }),
    ));
    result(engine.ask(205, "run.finish", &json!({ "run_id": "consent-ask-save" })));

    // Reopen a new Session from the saved identity and inspect cookies + localStorage.
    let mut check_settings = settings(Some(&proving_ground), json!({}));
    check_settings["network"]["resolve"]["consent.test"] =
        check_settings["network"]["resolve"]["clean-up.test"].clone();
    result(engine.ask(
        206,
        "run.start",
        &json!({ "run_id": "consent-ask-verify", "settings": check_settings }),
    ));
    let restored_session = result(engine.ask(
        207,
        "run.new_session",
        &json!({
            "run_id": "consent-ask-verify",
            "source": { "kind": "saved_identity", "name": "consent-filtered" },
        }),
    ));
    let restored_id = restored_session["session_id"].as_str().unwrap().to_owned();
    let restored_page = opened(&engine.ask(
        208,
        "session.new_page",
        &json!({ "session_id": restored_id }),
    ));
    result(engine.ask(
        209,
        "page.goto",
        &json!({ "page_id": restored_page.page_id, "url": notice_url }),
    ));
    let cookies = result(engine.ask(
        210,
        "session.cookies",
        &json!({ "session_id": restored_id }),
    ));
    let storage = result(engine.ask(
        211,
        "page.evaluate",
        &json!({
            "page_id": restored_page.page_id,
            "function": "() => ({ auth: localStorage.getItem('auth_token'), consent: localStorage.getItem('consent_pref') })",
        }),
    ));
    result(engine.ask(
        212,
        "run.finish",
        &json!({ "run_id": "consent-ask-verify" }),
    ));
    let _ = engine.finish();

    let cookie_names: Vec<&str> = cookies["cookies"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["name"].as_str())
        .collect();
    assert!(
        cookie_names.contains(&"session_login"),
        "login cookie MUST survive save_identity consent filtering: {cookie_names:?}"
    );
    assert!(
        !cookie_names.contains(&"consent_choice"),
        "consent cookie MUST be dropped by save_identity filtering: {cookie_names:?}"
    );
    assert_eq!(storage["value"]["auth"], json!("keep_login_storage"));
    assert_eq!(storage["value"]["consent"], Value::Null);
}
