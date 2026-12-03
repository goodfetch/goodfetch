//! The Frontier's learned rules on Foxhound's executable over stdio (spec
//! #581's seam: the protocol against the Proving ground; ADR 0005): a
//! crawl under `fetch.tier: http`, whose engine fetches each page and
//! learns from its page signature, against the Proving ground's `learning`
//! pages, each threshold met on one path and one short of it on another.
//! The handler reads each page's links from `page.formats` and enqueues
//! them, as a program does. The Run report lists every rule with its
//! evidence and the URLs it merged, and its Completeness says what a trap
//! or an offset left unvouched for.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use std::collections::BTreeMap;

use goodfetch_test_support::{ProvingGround, TestEnv, cli};
use serde_json::{Value, json};

use crate::attached;
use crate::frontier::{Inside, crawl_with};

/// The Proving ground's seed.
const SEED: u64 = 851;

/// What a crawl showed: the answer to each URL's first enqueue, `added`
/// or the reason it was not; how many pages the engine fetched on each host and
/// handed a handler; and the Run report.
struct Crawled {
    answers: BTreeMap<String, String>,
    fetched: BTreeMap<String, usize>,
    handled: Vec<String>,
    report: Value,
}

/// The links of a page's Markdown, in order: each `](url)`.
fn links(markdown: &str) -> Vec<String> {
    markdown
        .match_indices("](")
        .filter_map(|(at, _)| {
            let rest = &markdown[at + 2..];
            rest.find(')').map(|end| rest[..end].to_owned())
        })
        .collect()
}

/// Crawls `seeds` (paths on hosts of the `learning` family, as
/// `(host, path)`) under `fetch.tier: http`: each handler reads its page's
/// links from `page.formats` and enqueues every one.
fn crawl(
    env: &TestEnv,
    proving_ground: &ProvingGround,
    run_id: &str,
    seeds: &[(&str, &str)],
) -> Crawled {
    crawl_under(env, proving_ground, run_id, seeds, json!({}))
}

/// [`crawl`], with the settings `own` beside its own.
fn crawl_under(
    env: &TestEnv,
    proving_ground: &ProvingGround,
    run_id: &str,
    seeds: &[(&str, &str)],
    own: Value,
) -> Crawled {
    crawl_keying(env, proving_ground, run_id, seeds, own, None)
}

/// [`crawl_under`], its handler declaring a key of its own, the link's
/// URL, for each link that ends with `keyed`: a request the learned rules
/// never merge (ADR 0120).
fn crawl_keying(
    env: &TestEnv,
    proving_ground: &ProvingGround,
    run_id: &str,
    seeds: &[(&str, &str)],
    own: Value,
    keyed: Option<&str>,
) -> Crawled {
    let ip = proving_ground.address().ip().to_string();
    let mut resolve = serde_json::Map::new();
    let seeds: Vec<Value> = seeds
        .iter()
        .map(|(host, path)| {
            resolve.insert((*host).to_owned(), json!([ip]));
            json!({ "url": proving_ground.url(host, path), "label": "page" })
        })
        .collect();
    // The `www.` host the `/forms/` pages link.
    resolve.insert("www.learning.test".to_owned(), json!([ip]));
    // Each attempt's outcome is a batch of its own, whose end teaches what
    // its page noted: a rule is learned one batch late (ADR 0142's note of
    // 2026-11-10), after the handler that noted it, before the next page.
    let mut settings = json!({
        "fetch": { "tier": "http" },
        "egress": { "private_ranges": resolve.keys().collect::<Vec<_>>() },
        "network": { "resolve": resolve },
        "run_state": { "batch": { "per_attempt": true } },
    });
    if let (Some(settings), Value::Object(own)) = (settings.as_object_mut(), own) {
        settings.extend(own);
    }
    let mut engine = attached(env);

    let mut answers = BTreeMap::new();
    let mut fetched: BTreeMap<String, usize> = BTreeMap::new();
    let mut handled = Vec::new();
    let report = crawl_with(
        &mut engine,
        run_id,
        &seeds,
        &settings,
        &mut |inside: &mut Inside<'_>, handle: &Value| {
            let url = handle["crawl_request"]["url"].as_str().unwrap();
            let host = url.trim_start_matches("http://").split(':').next().unwrap();
            *fetched.entry(host.to_owned()).or_default() += 1;
            handled.push(url.to_owned());
            let read = inside.call(
                "page.formats",
                &json!({ "page_id": handle["page_id"], "formats": { "markdown": true } }),
            );
            let markdown = read["result"]["markdown"].as_str().unwrap_or_default();
            for href in links(markdown) {
                let answer = if keyed.is_some_and(|keyed| href.ends_with(keyed)) {
                    let reply = inside.call(
                        "crawl_request.enqueue",
                        &json!({
                            "run_id": handle["run_id"],
                            "crawl_request_id": handle["crawl_request"]["id"],
                            "lease_epoch": handle["lease_epoch"],
                            "url": href,
                            "label": "page",
                            "key": href,
                        }),
                    );
                    reply["result"].clone()
                } else {
                    inside.enqueue(handle, &href, "page", None)
                };
                let said = answer
                    .get("reason")
                    .unwrap_or(&answer["kind"])
                    .as_str()
                    .unwrap()
                    .to_owned();
                answers.entry(href).or_insert(said);
            }
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());
    assert_eq!(report["result"]["lifecycle"], "finished", "{report}");
    Crawled {
        answers,
        fetched,
        handled,
        report: report["result"].clone(),
    }
}

/// A Goodfetch home and a Proving ground of its own for one test.
fn ground() -> (TestEnv, ProvingGround) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    (env, proving_ground)
}

/// On a host where 3 pairs of URLs differing only by `ref` served one
/// page, `ref` is learned to have no effect: item 9 without `ref`, linked
/// after item 9 with it was fetched, is a `duplicate` and never fetched,
/// and the report lists the rule with its pairs and the URL it merged. On
/// a host of the same registrable domain with one pair, nothing is
/// learned and item 9 is fetched under both URLs.
///
/// Covers: story:6-216, story:6-310, operation:crawl_request.enqueue, setting:fetch.tier
#[test]
fn a_parameter_with_no_effect_merges_its_urls_only_on_its_host() {
    let (env, proving_ground) = ground();
    let crawled = crawl(
        &env,
        &proving_ground,
        "parameter",
        &[
            ("learning.test", "/shop/3?n=1"),
            ("shop.learning.test", "/shop/1?n=1"),
        ],
    );

    let on = |host: &str, path: &str| proving_ground.url(host, path);
    let shop = |number: u32, reference: Option<u32>| {
        let path = match reference {
            Some(reference) => format!("/shop/3?n={number}&ref={reference}"),
            None => format!("/shop/3?n={number}"),
        };
        on("learning.test", &path)
    };
    let evidence = format!(
        "3 pairs of URLs differing only by `ref` served pages of matching signatures, and no \
         pair pages of differing ones: {} and {}; {} and {}; {} and {}.",
        shop(1, None),
        shop(1, Some(1)),
        shop(2, None),
        shop(2, Some(2)),
        shop(3, None),
        shop(3, Some(3)),
    );
    assert_eq!(
        (
            crawled.answers.get(&on("learning.test", "/shop/3?n=9")),
            crawled
                .answers
                .get(&on("shop.learning.test", "/shop/1?n=9")),
            crawled.fetched.get("learning.test"),
            crawled.fetched.get("shop.learning.test"),
            &crawled.report["learned_rules"],
            &crawled.report["completeness"],
        ),
        (
            Some(&"duplicate".to_owned()),
            Some(&"added".to_owned()),
            Some(&7),
            Some(&4),
            &json!([{
                "kind": "no_effect_parameter",
                "host": "learning.test",
                "parameter": "ref",
                "evidence": evidence,
                "merged": [on("learning.test", "/shop/3?n=9")],
            }]),
            &json!("complete"),
        )
    );
}

/// On the stall, three pairs of items that read alike teach that `ref` has
/// no effect while item 7 under `ref` is still pending, so the rule ends
/// it, and item 7 then finds its link to item 1 under `ref` a `duplicate`.
/// Item 8 under `ref`, enqueued under a key of its own, which no rule
/// merges, reads otherwise than item 8: the contradicting pair stops the
/// rule, item 7 under `ref` is pending again and fetched, and its link to
/// item 1 under `ref` is added and fetched. The report lists the stopped
/// rule with its pair and what it had merged, and the Run, which got
/// every URL back, is `complete`.
///
/// Covers: story:6-218, story:6-310, operation:crawl_request.enqueue
#[test]
fn a_stopped_rule_gives_back_what_it_merged() {
    let (env, proving_ground) = ground();
    let crawled = crawl_keying(
        &env,
        &proving_ground,
        "stall",
        &[("learning.test", "/stall")],
        json!({}),
        Some("n=8&ref=8"),
    );

    let on = |query: &str| proving_ground.url("learning.test", &format!("/stall?{query}"));
    let handled = |query: &str| crawled.handled.contains(&on(query));
    let rule = &crawled.report["learned_rules"][0];
    assert_eq!(
        (
            crawled.answers.get(&on("n=1&ref=5")),
            handled("n=7&ref=7"),
            handled("n=1&ref=5"),
            crawled.fetched.get("learning.test"),
            &rule["parameter"],
            &rule["contradiction"],
            &rule["merged"],
            &crawled.report["requests"]["by_skip_reason"],
            &crawled.report["completeness"],
        ),
        (
            Some(&"duplicate".to_owned()),
            true,
            true,
            Some(&12),
            &json!("ref"),
            &json!(format!(
                "{} and {}, both fetched and neither redirected, served pages of differing \
                 signatures.",
                on("n=8"),
                on("n=8&ref=8"),
            )),
            &json!([on("n=7&ref=7"), on("n=1&ref=5")]),
            // No request is left `skipped`: the report lists no skip reason.
            &Value::Null,
            &json!("complete"),
        )
    );
}

/// With `frontier.learning` off, the pairs that teach `ref` above teach
/// nothing: item 9 under `ref` is added and fetched again, the report
/// lists no rule and says why in its warnings and `weakened`, and the
/// Audit log records the setting once (ADR 0138).
///
/// Covers: story:6-216, setting:frontier.learning
#[test]
fn with_learning_off_no_rule_is_learned_and_the_report_says_so() {
    let (env, proving_ground) = ground();
    let crawled = crawl_under(
        &env,
        &proving_ground,
        "unlearned",
        &[("learning.test", "/shop/3?n=1")],
        json!({ "frontier": { "learning": false } }),
    );

    let on = |path: &str| proving_ground.url("learning.test", path);
    let warnings: Vec<&Value> = crawled.report["warnings"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|warning| &warning["code"])
        .filter(|code| !code.as_str().is_some_and(crate::on_the_calendar))
        .collect();
    let weakened: Vec<&Value> = crawled.report["weakened"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|weakened| weakened["key"] == "frontier.learning")
        .map(|weakened| &weakened["value"])
        .collect();
    let exported = cli(&env, env!("CARGO_BIN_EXE_goodfetch-foxhound"))
        .args(["audit", "export"])
        .run()
        .unwrap();
    let audited: Vec<Value> = exported
        .stdout
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|entry| entry["kind"] == "learning_switched_off")
        .map(|entry| entry["details"].clone())
        .collect();
    assert_eq!(
        (
            crawled.answers.get(&on("/shop/3?n=9")),
            &crawled.report["learned_rules"],
            warnings,
            weakened,
            audited,
        ),
        (
            Some(&"added".to_owned()),
            &json!([]),
            vec![&json!("learning_off")],
            vec![&json!(false)],
            vec![json!({ "setting": "frontier.learning", "value": false, "default": true })],
        )
    );
}

/// The calendar's months, alike and paging on without end, close as a
/// trap once 100 of them after the first brought no new page and no URL
/// outside it: `month(101)` is admitted and fetched before the HTTP run
/// commits (issue #1775), then `month(102)` is refused with `trap_path`,
/// and the Run is `unverified`, naming the count. The agenda's 100 months,
/// one short of it, close nothing, and the Run is `complete`.
///
/// Covers: story:6-216, story:6-310, operation:crawl_request.enqueue
#[test]
fn a_calendar_trap_closes_after_a_hundred_months_and_leaves_the_run_unverified() {
    let no_delay = json!({ "politeness": { "domain": { "delay": 0 } } });
    let (env, proving_ground) = ground();
    let calendar = crawl_under(
        &env,
        &proving_ground,
        "calendar",
        &[("learning.test", "/calendar/2026/01")],
        no_delay.clone(),
    );
    let (agenda_env, agenda_ground) = ground();
    let agenda = crawl_under(
        &agenda_env,
        &agenda_ground,
        "agenda",
        &[("learning.test", "/agenda/2026/01")],
        no_delay,
    );

    let month = |index: u32| {
        proving_ground.url(
            "learning.test",
            &format!("/calendar/{}/{:02}", 2026 + index / 12, index % 12 + 1),
        )
    };
    let refused: Vec<&String> = calendar
        .answers
        .iter()
        .filter(|(_, answer)| *answer == "trap_path")
        .map(|(url, _)| url)
        .collect();
    assert_eq!(
        (
            refused,
            calendar.fetched.get("learning.test"),
            &calendar.report["learned_rules"],
            &calendar.report["completeness"],
            &calendar.report["completeness_reasons"],
        ),
        (
            // HTTP Frontier lessons are noted only when the HTTP run commits
            // (after its handler returns, issue #1775), so `month(100)`'s
            // handler admits `month(101)` before the trap closes at batch end,
            // and `month(101)`'s handler's enqueue of `month(102)` is refused.
            vec![&month(102)],
            Some(&103),
            &json!([{
                "kind": "trap_path",
                "host": "learning.test",
                "path": "/calendar/{number}/{number}",
                "evidence": format!(
                    "100 pages under `/calendar/{{number}}/{{number}}` in a row, from {} to {}, \
                     brought no new page signature and no URL outside it.",
                    month(1),
                    month(100)
                ),
                "merged": [month(102)],
            }]),
            &json!("unverified"),
            &json!([{
                "code": "trap_path",
                "message": "A learned trap refused 1 URL the crawl would otherwise have admitted.",
                "count": 1,
            }]),
        )
    );
    assert_eq!(
        (
            agenda.fetched.get("learning.test"),
            &agenda.report["learned_rules"],
            &agenda.report["completeness"],
        ),
        (Some(&101), &json!([]), &json!("complete"))
    );
}

/// A listing paged by `offset` whose pages each link a cursor of their
/// own is read through the cursor once three pages showed it: the offset
/// URLs not yet fetched are `duplicate`, the Proving ground serves each
/// row's page once, and the Run is `unverified`, its reason counting the
/// offset URLs the cursor refused. The same rows paged by offset alone
/// leave the Run `unverified`, and two pages of it, one short of an
/// offset, do not.
///
/// Covers: story:6-216, story:6-310, operation:crawl_request.enqueue
#[test]
fn an_offset_listing_gives_way_to_its_cursor() {
    let (env, proving_ground) = ground();
    let feed = crawl(
        &env,
        &proving_ground,
        "feed",
        &[("learning.test", "/feed?offset=0")],
    );
    let list = crawl(
        &env,
        &proving_ground,
        "list",
        &[("learning.test", "/list?offset=0")],
    );
    let pair = crawl(
        &env,
        &proving_ground,
        "pair",
        &[("learning.test", "/pair?offset=0")],
    );

    let feed_url = |query: &str| proving_ground.url("learning.test", &format!("/feed?{query}"));
    let not_added: Vec<&String> = feed
        .answers
        .iter()
        .filter(|(_, answer)| *answer == "duplicate")
        .map(|(url, _)| url)
        .filter(|url| url.contains("offset="))
        .collect();
    let rule = &feed.report["learned_rules"][0];
    assert_eq!(
        (
            not_added,
            &rule["kind"],
            &rule["path"],
            &rule["parameter"],
            &rule["evidence"],
            &rule["merged"],
            &feed.report["completeness"],
            &feed.report["completeness_reasons"],
        ),
        (
            vec![&feed_url("offset=100")],
            &json!("cursor_pagination"),
            &json!("/feed"),
            &json!("offset"),
            &json!(format!(
                "`offset` steps by 20 on {} ({}, {}, {}), and three of its pages each link \
                 one value of `after` of their own: {} links {}, {} links {}, and {} links {}.",
                proving_ground.url("learning.test", "/feed"),
                feed_url("offset=0"),
                feed_url("offset=20"),
                feed_url("offset=40"),
                feed_url("offset=20"),
                feed_url("after=r40"),
                feed_url("offset=40"),
                feed_url("after=r60"),
                feed_url("offset=60"),
                feed_url("after=r80"),
            )),
            &json!([feed_url("offset=100")]),
            &json!("unverified"),
            &json!([{
                "code": "cursor_pagination",
                "message": "A learned cursor refused 1 offset URL of a listing the crawl pages \
                            by its cursor instead.",
                "count": 1,
            }]),
        )
    );
    assert_eq!(
        (
            &list.report["learned_rules"],
            &list.report["completeness"],
            &list.report["completeness_reasons"][0]["code"],
            &pair.report["learned_rules"],
            &pair.report["completeness"],
        ),
        (
            &json!([]),
            &json!("unverified"),
            &json!("offset_pagination"),
            &json!([]),
            &json!("complete"),
        )
    );
}

/// With `frontier.learning` off, the listing whose pages link a cursor is
/// paged by its offset to its end: admission keeps no evidence of the
/// offset or the cursor, so no offset URL is a `duplicate`, the report
/// lists no rule beside its `learning_off` warning, and nothing of the
/// learned rules leaves the Run short of `complete`.
///
/// Covers: story:6-216, setting:frontier.learning
#[test]
fn with_learning_off_an_offset_listing_is_paged_to_its_end() {
    let (env, proving_ground) = ground();
    let feed = crawl_under(
        &env,
        &proving_ground,
        "unlearned-feed",
        &[("learning.test", "/feed?offset=0")],
        json!({ "frontier": { "learning": false } }),
    );

    let offsets: Vec<&String> = feed
        .answers
        .iter()
        .filter(|(url, _)| url.contains("offset="))
        .map(|(_, answer)| answer)
        .collect();
    let warned = feed.report["warnings"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|warning| warning["code"] == "learning_off");
    assert_eq!(
        (
            offsets,
            &feed.report["learned_rules"],
            warned,
            &feed.report["completeness"],
        ),
        (
            vec![&"added".to_owned(); 9],
            &json!([]),
            true,
            &json!("complete"),
        )
    );
}

/// The URL identity conformance cases of learned forms (ADR 0120) on the
/// Proving ground's `/forms/` pages: two pairs of a guide with and without
/// its trailing slash teach that form, and the third guide's slashed URL,
/// still pending, ends `skipped` with `duplicate` and is never handed a
/// handler; three docs pages naming their folder as `rel=canonical` teach
/// the `index.html` form one batch late (ADR 0142's note of 2026-11-10),
/// ending the folders already pending, and merging the third folder, which
/// the page that taught the form enqueued `added` before its lesson, before
/// it is fetched; news pages whose canonical names the section's index
/// teach nothing and are each fetched; and pages that read otherwise
/// on `www.` and on the bare host are both kept. The report lists each
/// `equivalent_form` rule with its evidence and the URLs it merged.
///
/// Covers: story:6-217, story:6-219, story:6-222, story:6-310, operation:crawl_request.enqueue, setting:fetch.tier
#[test]
fn equivalent_forms_merge_only_on_evidence() {
    let (env, proving_ground) = ground();
    let crawled = crawl(
        &env,
        &proving_ground,
        "forms",
        &[("learning.test", "/forms/")],
    );

    let on = |path: &str| proving_ground.url("learning.test", path);
    let on_www = |path: &str| proving_ground.url("www.learning.test", path);
    let handled = |url: &str| crawled.handled.iter().any(|handled| handled == url);
    let skipped = crawled.report["requests"]["by_skip_reason"].clone();
    assert_eq!(
        (
            handled(&on("/forms/slash/3")),
            handled(&on("/forms/slash/3/")),
            handled(&on("/forms/docs/1/")),
            handled(&on("/forms/docs/2/")),
            crawled.answers.get(&on("/forms/docs/3/")),
            handled(&on("/forms/docs/3/")),
            [1, 2, 3].map(|page| handled(&on(&format!("/forms/news/{page}")))),
            [1, 2, 3].map(|page| {
                let path = format!("/forms/split/{page}");
                (handled(&on(&path)), handled(&on_www(&path)))
            }),
            skipped,
        ),
        (
            true,
            false,
            false,
            false,
            Some(&"added".to_owned()),
            false,
            [true; 3],
            [(true, true); 3],
            // All four merged URLs (`/forms/slash/3/`, `/forms/docs/{1,2,3}/`)
            // were admitted before their teaching HTTP run committed (issue
            // #1775) and merged `skipped` with `duplicate` at batch end.
            json!([{ "name": "duplicate", "count": 4 }]),
        )
    );
    assert_eq!(
        crawled.report["learned_rules"],
        json!([
            {
                "kind": "equivalent_form",
                "host": "learning.test",
                "form": "trailing_slash",
                "evidence": format!(
                    "2 pairs of URLs differing only by a trailing slash served pages of matching \
                     signatures, and no pair pages of differing ones: {} and {}; {} and {}.",
                    on("/forms/slash/1"),
                    on("/forms/slash/1/"),
                    on("/forms/slash/2"),
                    on("/forms/slash/2/"),
                ),
                "merged": [on("/forms/slash/3/")],
            },
            {
                "kind": "equivalent_form",
                "host": "learning.test",
                "form": "index_html",
                "evidence": format!(
                    "3 pages named as their `rel=canonical` their own URL but for `index.html`: \
                     {} names {}; {} names {}; {} names {}.",
                    on("/forms/docs/1/index.html"),
                    on("/forms/docs/1/"),
                    on("/forms/docs/2/index.html"),
                    on("/forms/docs/2/"),
                    on("/forms/docs/3/index.html"),
                    on("/forms/docs/3/"),
                ),
                "merged": [on("/forms/docs/1/"), on("/forms/docs/2/"), on("/forms/docs/3/")],
            },
        ])
    );
}

/// One redirect is evidence enough of an equivalent form (ADR 0120): a
/// crawl whose seed `/moved/old` redirects to `/moved/old/` learns the
/// trailing slash's form when its HTTP run commits (issue #1775), so of
/// the two URLs of the next page its target links, the slashed one is
/// answered `"added"` during the handler and then merged before fetch at
/// batch end.
///
/// Covers: story:6-217, operation:crawl_request.enqueue, setting:fetch.tier
#[test]
fn a_redirect_between_two_forms_teaches_the_form() {
    let (env, proving_ground) = ground();
    let crawled = crawl(
        &env,
        &proving_ground,
        "moved",
        &[("learning.test", "/moved/old")],
    );

    let on = |path: &str| proving_ground.url("learning.test", path);
    assert_eq!(
        (
            crawled.answers.get(&on("/moved/next")),
            crawled.answers.get(&on("/moved/next/")),
            crawled.handled.clone(),
            crawled.report["learned_rules"].clone(),
        ),
        (
            Some(&"added".to_owned()),
            // `/moved/old`'s redirect lesson is noted when its HTTP run commits
            // (after its handler returns, issue #1775), so `/moved/next/` is
            // answered `added` during the handler and merged before fetch at
            // batch end.
            Some(&"added".to_owned()),
            vec![on("/moved/old"), on("/moved/next")],
            json!([{
                "kind": "equivalent_form",
                "host": "learning.test",
                "form": "trailing_slash",
                "evidence": format!(
                    "{} redirected to {}, which differs from it only by a trailing slash.",
                    on("/moved/old"),
                    on("/moved/old/"),
                ),
                "merged": [on("/moved/next/")],
            }]),
        )
    );
}

/// A redirect that ends its request `skipped` with `duplicate`, its target
/// already admitted, still counts as evidence of an equivalent form (ADR
/// 0120): a crawl seeded with `/moved/old/` and then `/moved/old`, which
/// redirects to it, learns the trailing slash's form from that hop, and
/// hands no handler the redirected request.
///
/// Covers: story:6-217, setting:fetch.tier
#[test]
fn a_redirect_to_an_admitted_form_still_teaches_the_form() {
    let (env, proving_ground) = ground();
    let crawled = crawl(
        &env,
        &proving_ground,
        "moved-twice",
        &[
            ("learning.test", "/moved/old/"),
            ("learning.test", "/moved/old"),
        ],
    );

    let on = |path: &str| proving_ground.url("learning.test", path);
    // Which pending URL the rule merged depends on which seed was fetched
    // first; the rule and its evidence do not.
    let rules: Vec<Value> = crawled.report["learned_rules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|rule| {
            let mut rule = rule.clone();
            rule.as_object_mut().unwrap().remove("merged");
            rule
        })
        .collect();
    assert_eq!(
        (crawled.handled.contains(&on("/moved/old")), rules),
        (
            false,
            vec![json!({
                "kind": "equivalent_form",
                "host": "learning.test",
                "form": "trailing_slash",
                "evidence": format!(
                    "{} redirected to {}, which differs from it only by a trailing slash.",
                    on("/moved/old"),
                    on("/moved/old/"),
                ),
            })],
        )
    );
}
