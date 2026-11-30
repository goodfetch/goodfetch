//! What an attempt staged, on Foxhound's executable over stdio (spec
//! #581's seam: the protocol; ADRs 0093, 0103 and 0106): the enqueues, the
//! seeds added through the handler's `ctx.run`, the Records pushed through
//! `crawl_request.push` and the Key-value store writes made through it are
//! staged with the attempt and commit together, or are discarded together,
//! so a failed attempt leaves no stray link, seed, Record or key, and the
//! retried attempt's commit is the one that counts. Between `effect.open`
//! and `effect.close` of an attempt, every call that would stage an output
//! with that attempt fails with `effect_staging_refused`, and after
//! `effect.close` the same calls stage and commit as before.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{ProvingGround, TestEnv};
use serde_json::{Value, json};

use crate::frontier::{Inside, added, crawl_declaring, crawl_under, enqueue_params};
use crate::run_file;
use crate::site::Site;

/// The attempt `handle` gave, as a handler's `ctx.run` names it.
pub(crate) fn attempt_of(handle: &Value) -> Value {
    json!({
        "crawl_request_id": handle["crawl_request"]["id"],
        "lease_epoch": handle["lease_epoch"],
    })
}

/// The result of `reply`, else its Error code.
fn answer_of(reply: &Value) -> Value {
    reply
        .get("result")
        .unwrap_or_else(|| &reply["error"]["data"]["code"])
        .clone()
}

/// What one attempt of the seed stages: an enqueue of `/b`, a seed `/s`
/// added through its `ctx.run`, the key `progress` set to the attempt's
/// number and the key `first` set then deleted; and what reading the key
/// `progress` through the attempt answers once it is set.
fn stage(site: &Site, inside: &mut Inside<'_>, handle: &Value) -> Vec<Value> {
    let run_id = &handle["run_id"];
    let attempt = attempt_of(handle);
    let enqueued = inside.enqueue(handle, &site.page("/b"), "page", None);
    let seeded = inside.call(
        "run.add_seed",
        &json!({
            "run_id": run_id,
            "seed": { "url": site.page("/s"), "label": "page" },
            "attempt": attempt,
        }),
    );
    let set = inside.call(
        "key_value_store.set",
        &json!({ "run_id": run_id, "key": "progress", "value": handle["attempt"], "attempt": attempt }),
    );
    let read = inside.call(
        "key_value_store.get",
        &json!({ "run_id": run_id, "key": "progress", "attempt": attempt }),
    );
    inside.call(
        "key_value_store.set",
        &json!({ "run_id": run_id, "key": "first", "value": true, "attempt": attempt }),
    );
    let deleted = inside.call(
        "key_value_store.delete",
        &json!({ "run_id": run_id, "key": "first", "attempt": attempt }),
    );
    vec![
        enqueued,
        answer_of(&seeded),
        answer_of(&set),
        answer_of(&read),
        answer_of(&deleted),
    ]
}

/// The URL of each work item the run file holds, in order.
#[expect(
    clippy::disallowed_methods,
    reason = "the test's own SQLite read, on no Shared path (ADR 0138)"
)]
pub(crate) fn work_items(env: &TestEnv, run_id: &str) -> Vec<String> {
    run_file(env, run_id)
        .prepare("SELECT url FROM work_items ORDER BY position")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// Each key the run file's Key-value store holds, with its value.
#[expect(
    clippy::disallowed_methods,
    reason = "the test's own SQLite read, on no Shared path (ADR 0138)"
)]
pub(crate) fn keys(env: &TestEnv, run_id: &str) -> Vec<(String, String)> {
    run_file(env, run_id)
        .prepare("SELECT key, value FROM key_values ORDER BY key")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// Pushes one Record naming the attempt's page via `crawl_request.push` and
/// returns the empty handler answer.
pub(crate) fn record_the_page(inside: &mut crate::frontier::Inside<'_>, handle: &Value) -> Value {
    inside.push(
        handle,
        "pages",
        json!({ "page": handle["crawl_request"]["url"] }),
    );
    json!({ "result": {} })
}

/// A crawl conformance case (ADR 0093): the first attempt of the seed
/// enqueues a link, adds a seed and writes keys through its context, then
/// fails retryably; none of it stays, so the retried attempt's enqueue and
/// seed are added again, each fetched once, and its keys are the ones the
/// run file holds. A read through the attempt sees what it staged.
///
/// Covers: story:6-236, operation:crawl_request.enqueue, operation:run.add_seed, operation:key_value_store.set, operation:key_value_store.get, operation:key_value_store.delete
#[test]
fn a_failed_attempts_enqueues_seeds_and_keys_are_discarded_and_its_retry_commits_its_own() {
    let env = TestEnv::new();
    let site = Site::start(&env);
    let seed = site.page("/a");
    let mut engine = site.engine(&env);
    let mut staged = Vec::new();
    let mut handled = Vec::new();

    crawl_under(
        &mut engine,
        "retried",
        &[json!({ "url": seed, "label": "page" })],
        &json!({ "retry": { "max": 2 } }),
        &mut |inside, handle| {
            handled.push(handle["crawl_request"]["url"].clone());
            if handle["crawl_request"]["url"] != seed {
                return record_the_page(inside, handle);
            }
            staged.push(stage(&site, inside, handle));
            if handle["attempt"] == 1 {
                json!({ "error": { "code": -32003, "message": "try again", "data": { "code": "retry_requested", "retryable": true } } })
            } else {
                record_the_page(inside, handle)
            }
        },
    );
    assert!(engine.finished());

    let deleted = json!({ "existed": true });
    assert_eq!(
        (
            staged,
            handled,
            work_items(&env, "retried"),
            keys(&env, "retried")
        ),
        (
            vec![
                vec![
                    added("2", &site.page("/b")),
                    added("3", &site.page("/s")),
                    json!({}),
                    json!({ "value": 1 }),
                    deleted.clone(),
                ],
                vec![
                    added("4", &site.page("/b")),
                    added("5", &site.page("/s")),
                    json!({}),
                    json!({ "value": 2 }),
                    deleted,
                ],
            ],
            vec![
                json!(seed),
                json!(seed),
                json!(site.page("/b")),
                json!(site.page("/s")),
            ],
            vec![seed.clone(), site.page("/b"), site.page("/s"),],
            vec![("progress".to_owned(), "2".to_owned())],
        )
    );
}

/// Base64 of 1 MiB and 2 bytes of `a`, past what a key's row holds inline,
/// so the store keeps them as a file of the Run's folder.
fn kept_bytes() -> String {
    "YWFh".repeat(349_526)
}

/// A crawl conformance case (ADR 0093): Key-value store bytes written
/// through a handler's `ctx.run`, inline or kept as a file, are staged with
/// the attempt as its JSON values are: a read through the attempt sees
/// them, the failed attempt leaves neither its row nor its kept file, and
/// the retried attempt's bytes are the ones the run file holds.
///
/// Covers: story:6-236, operation:key_value_store.set_bytes, operation:key_value_store.get_bytes
#[test]
fn a_failed_attempts_bytes_inline_or_kept_are_discarded_and_its_retry_commits_its_own() {
    let env = TestEnv::new();
    let site = Site::start(&env);
    let seed = site.page("/a");
    let mut engine = site.engine(&env);
    let mut read = Vec::new();

    crawl_under(
        &mut engine,
        "bytes",
        &[json!({ "url": seed, "label": "page" })],
        &json!({ "retry": { "max": 2 } }),
        &mut |inside, handle| {
            let (run_id, attempt) = (&handle["run_id"], attempt_of(handle));
            let small = if handle["attempt"] == 1 {
                "Zmlyc3Q="
            } else {
                "c2Vjb25k"
            };
            inside.call(
                "key_value_store.set_bytes",
                &json!({ "run_id": run_id, "key": "small", "content": small, "content_type": "text/plain", "attempt": attempt }),
            );
            if handle["attempt"] == 1 {
                inside.call(
                    "key_value_store.set_bytes",
                    &json!({ "run_id": run_id, "key": "big", "content": kept_bytes(), "content_type": "text/plain", "attempt": attempt }),
                );
            }
            let got = inside.call(
                "key_value_store.get_bytes",
                &json!({ "run_id": run_id, "key": "small", "attempt": attempt }),
            );
            read.push(answer_of(&got)["bytes"]["content"].clone());
            if handle["attempt"] == 1 {
                json!({ "error": { "code": -32003, "message": "try again", "data": { "code": "retry_requested", "retryable": true } } })
            } else {
                record_the_page(inside, handle)
            }
        },
    );
    assert!(engine.finished());

    #[expect(
        clippy::disallowed_methods,
        reason = "the test's own SQLite read, on no Shared path (ADR 0138)"
    )]
    let rows: Vec<(String, Option<Vec<u8>>, Option<i64>)> = run_file(&env, "bytes")
        .prepare("SELECT key, content, file FROM key_values ORDER BY key")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let kept = HomeLayout::of(env.home()).run_folder("bytes").join("files");
    #[expect(
        clippy::disallowed_methods,
        reason = "the test lists the run folder's kept files on its own thread, never an async worker"
    )]
    let files = std::fs::read_dir(&kept).map_or(0, Iterator::count);
    assert_eq!(
        (read, rows, files),
        (
            vec![json!("Zmlyc3Q="), json!("c2Vjb25k")],
            vec![("small".to_owned(), Some(b"second".to_vec()), None)],
            0
        )
    );
}

/// A crawl conformance case (ADR 0093): an attempt that fails for good,
/// with its handler's own failure, leaves none of what it staged: no work
/// item but its own, no key; the Records it never answered never commit.
///
/// Covers: story:6-236, operation:crawl_request.enqueue, operation:run.add_seed, operation:key_value_store.set
#[test]
fn an_attempt_that_fails_for_good_leaves_no_link_seed_or_key() {
    let env = TestEnv::new();
    let site = Site::start(&env);
    let seed = site.page("/a");
    let mut engine = site.engine(&env);
    let mut handled = 0;

    crawl_under(
        &mut engine,
        "failed",
        &[json!({ "url": seed, "label": "page" })],
        &json!({}),
        &mut |inside, handle| {
            handled += 1;
            stage(&site, inside, handle);
            json!({ "error": { "code": -32003, "message": "my bug", "data": { "code": "handler_failed", "retryable": false } } })
        },
    );
    assert!(engine.finished());

    assert_eq!(
        (handled, work_items(&env, "failed"), keys(&env, "failed")),
        (1, vec![seed.clone()], Vec::new())
    );
}

/// A crawl conformance case (ADR 0093): under `fetch.tier: auto`, the
/// script-rendered feed's attempt runs its handler on `http`, then again in
/// the browser, as a sample, where `http` cannot serve its wait; what the
/// `http` run staged is discarded with its answer, and the browser run's
/// commit is the one that counts. Its HTTP leaves from the browser
/// (`fetch.http_from: browser`), so no `browser_fetch` run follows.
///
/// Covers: story:6-236, operation:crawl_request.enqueue, operation:locator.wait_for_count
#[test]
fn an_escalated_attempts_first_run_leaves_none_of_what_it_staged() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 869).unwrap();
    let mut engine = crate::fetch_tiers::engine(&env);
    let feed = proving_ground.url("rendered.test", "/feed");

    let mut runs = Vec::new();
    crawl_declaring(
        &mut engine,
        "escalated",
        &[json!({ "url": feed, "label": "page" })],
        &json!({ "page": {}, "child": {} }),
        &crate::fetch_tiers::settings(
            &proving_ground,
            &json!({ "fetch": { "tier": "auto", "http_from": "browser" } }),
        ),
        &mut |inside, handle| {
            if handle["crawl_request"]["label"] != "page" {
                return json!({ "result": {} });
            }
            let tier = handle["tier"].as_str().unwrap().to_owned();
            let enqueued = inside.enqueue(handle, &format!("/feed?from={tier}"), "child", None);
            runs.push((tier, enqueued));
            let waited = inside.call(
                "locator.wait_for_count",
                &json!({
                    "locator": { "page_id": handle["page_id"], "selector": "li.item" },
                    "count": { "min": 1 },
                }),
            );
            match waited.get("error") {
                Some(error) => json!({ "error": error }),
                None => json!({ "result": {} }),
            }
        },
    );
    assert!(engine.finished());

    let from = |tier: &str| proving_ground.url("rendered.test", &format!("/feed?from={tier}"));
    assert_eq!(
        (runs, work_items(&env, "escalated")),
        (
            vec![
                ("http".to_owned(), added("2", &from("http"))),
                ("browser".to_owned(), added("3", &from("browser"))),
            ],
            vec![feed.clone(), from("browser")],
        )
    );
}

/// Each committed Record the run file holds, in Dataset and number order.
#[expect(
    clippy::disallowed_methods,
    reason = "the test's own SQLite read, on no Shared path (ADR 0138)"
)]
fn records(env: &TestEnv, run_id: &str) -> Vec<(String, Value)> {
    run_file(env, run_id)
        .prepare("SELECT dataset, data FROM records ORDER BY dataset, number")
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                serde_json::from_str(&row.get::<_, String>(1)?).unwrap(),
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// Opens a declared Effect `key` through the attempt `handle` gave and
/// returns its Effect journal entry.
fn open_effect(inside: &mut Inside<'_>, handle: &Value, key: &str) -> String {
    let opened = inside.call(
        "effect.open",
        &json!({
            "run_id": handle["run_id"],
            "key": key,
            "attempt": attempt_of(handle),
        }),
    );
    assert_eq!(opened["result"]["answer"], json!("perform"), "{opened}");
    opened["result"]["entry"].as_str().unwrap().to_owned()
}

/// Closes the declared Effect `entry` with `outcome` and returns its result.
fn close_effect(inside: &mut Inside<'_>, handle: &Value, entry: &str, outcome: &Value) -> Value {
    let closed = inside.call(
        "effect.close",
        &json!({
            "run_id": handle["run_id"],
            "entry": entry,
            "outcome": outcome,
        }),
    );
    closed["result"].clone()
}

/// The Error code, retryable flag and presence of `fix` on a refused reply.
fn refused_in_effect(reply: &Value) -> Value {
    let data = &reply["error"]["data"];
    json!({
        "code": data["code"],
        "retryable": data["retryable"],
        "has_fix": data["fix"].as_str().is_some_and(|fix| !fix.is_empty()),
    })
}

/// Issues the four attempt-scoped staging calls — `crawl_request.enqueue`,
/// `run.add_seed` naming the attempt, `crawl_request.push`, and
/// `key_value_store.set` through the attempt — tagged with `suffix`.
fn stage_four(site: &Site, inside: &mut Inside<'_>, handle: &Value, suffix: &str) -> Vec<Value> {
    let run_id = &handle["run_id"];
    let attempt = attempt_of(handle);
    let enqueued = inside.call(
        "crawl_request.enqueue",
        &enqueue_params(handle, &site.page(&format!("/{suffix}-link")), "page"),
    );
    let seeded = inside.call(
        "run.add_seed",
        &json!({
            "run_id": run_id,
            "seed": { "url": site.page(&format!("/{suffix}-seed")), "label": "page" },
            "attempt": attempt,
        }),
    );
    let pushed = inside.call(
        "crawl_request.push",
        &json!({
            "run_id": run_id,
            "crawl_request_id": handle["crawl_request"]["id"],
            "lease_epoch": handle["lease_epoch"],
            "dataset": "pages",
            "records": [{ "from": suffix }],
        }),
    );
    let set = inside.call(
        "key_value_store.set",
        &json!({
            "run_id": run_id,
            "key": suffix,
            "value": suffix,
            "attempt": attempt,
        }),
    );
    vec![enqueued, seeded, pushed, set]
}

/// Between `effect.open` and `effect.close` of an attempt on Foxhound's
/// executable, `crawl_request.enqueue`, `run.add_seed` naming that attempt,
/// `crawl_request.push` and `key_value_store.set` through the attempt each
/// fail with `effect_staging_refused` (naming a `fix` and not retryable)
/// and commit nothing; after `effect.close`, the same four calls stage and
/// commit with the attempt as before (ADR 0106).
///
/// Covers: story:6-237, error:effect_staging_refused, operation:effect.open, operation:effect.close, operation:crawl_request.enqueue, operation:run.add_seed, operation:crawl_request.push, operation:key_value_store.set
#[test]
fn staging_inside_a_declared_effects_body_is_refused_and_commits_after_effect_close() {
    let env = TestEnv::new();
    let site = Site::start(&env);
    let seed = site.page("/a");
    let mut engine = site.engine(&env);
    let mut inside_refusals = Vec::new();
    let mut after_answers = Vec::new();
    let mut closed_judged = Value::Null;
    let mut handled = Vec::new();

    crawl_under(
        &mut engine,
        "effect-staging",
        &[json!({ "url": seed, "label": "page" })],
        &json!({}),
        &mut |inside, handle| {
            handled.push(handle["crawl_request"]["url"].clone());
            if handle["crawl_request"]["url"] != seed {
                return json!({ "result": {} });
            }
            let entry = open_effect(inside, handle, "order");
            inside_refusals = stage_four(&site, inside, handle, "inside")
                .iter()
                .map(refused_in_effect)
                .collect();
            let closed = close_effect(
                inside,
                handle,
                &entry,
                &json!({ "ended": "returned", "output": { "order": 1 } }),
            );
            closed_judged = closed["judged"].clone();
            after_answers = stage_four(&site, inside, handle, "after")
                .iter()
                .map(answer_of)
                .collect();
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());

    let refused = json!({
        "code": "effect_staging_refused",
        "retryable": false,
        "has_fix": true,
    });
    assert_eq!(
        (
            closed_judged,
            inside_refusals,
            after_answers,
            handled,
            work_items(&env, "effect-staging"),
            records(&env, "effect-staging"),
            keys(&env, "effect-staging"),
        ),
        (
            json!("done"),
            vec![refused.clone(), refused.clone(), refused.clone(), refused],
            vec![
                added("2", &site.page("/after-link")),
                added("3", &site.page("/after-seed")),
                json!({}),
                json!({}),
            ],
            vec![
                json!(seed),
                json!(site.page("/after-link")),
                json!(site.page("/after-seed")),
            ],
            vec![
                seed.clone(),
                site.page("/after-link"),
                site.page("/after-seed"),
            ],
            vec![("pages".to_owned(), json!({ "from": "after" }))],
            vec![("after".to_owned(), "\"after\"".to_owned())],
        )
    );
}

/// Nested declared Effects keep attempt staging refused after the inner
/// `effect.close` until the outer `effect.close` ends (including when the
/// outer body threw), refusing `crawl_request.enqueue`,
/// `key_value_store.set_bytes` and `key_value_store.delete` through the
/// attempt while the outer body is open and leaving prior staged writes
/// intact (ADR 0106).
///
/// Covers: story:6-237, error:effect_staging_refused, operation:effect.open, operation:effect.close, operation:crawl_request.enqueue, operation:key_value_store.set, operation:key_value_store.set_bytes, operation:key_value_store.delete
#[test]
fn nested_effect_keeps_staging_refused_until_outer_effect_closes() {
    let env = TestEnv::new();
    let site = Site::start(&env);
    let seed = site.page("/a");
    let mut engine = site.engine(&env);
    let mut still_inside_refusals = Vec::new();
    let mut outer_judged = Value::Null;
    let mut after_enqueue = Value::Null;

    crawl_under(
        &mut engine,
        "nested-effect",
        &[json!({ "url": seed, "label": "page" })],
        &json!({}),
        &mut |inside, handle| {
            if handle["crawl_request"]["url"] != seed {
                return json!({ "result": {} });
            }
            let run_id = &handle["run_id"];
            let attempt = attempt_of(handle);
            let before = inside.call(
                "key_value_store.set",
                &json!({ "run_id": run_id, "key": "kept", "value": "yes", "attempt": attempt }),
            );
            assert_eq!(answer_of(&before), json!({}));

            let outer = open_effect(inside, handle, "outer");
            let inner = open_effect(inside, handle, "inner");
            let inner_closed =
                close_effect(inside, handle, &inner, &json!({ "ended": "returned" }));
            assert_eq!(inner_closed["judged"], json!("done"));

            let enqueued = inside.call(
                "crawl_request.enqueue",
                &enqueue_params(handle, &site.page("/still-inside"), "page"),
            );
            let set_bytes = inside.call(
                "key_value_store.set_bytes",
                &json!({
                    "run_id": run_id,
                    "key": "blob",
                    "content": "aGVsbG8=",
                    "content_type": "text/plain",
                    "attempt": attempt,
                }),
            );
            let deleted = inside.call(
                "key_value_store.delete",
                &json!({ "run_id": run_id, "key": "kept", "attempt": attempt }),
            );
            still_inside_refusals = [enqueued, set_bytes, deleted]
                .iter()
                .map(refused_in_effect)
                .collect();

            let outer_closed = close_effect(inside, handle, &outer, &json!({ "ended": "threw" }));
            outer_judged = outer_closed["judged"].clone();
            after_enqueue = inside.enqueue(handle, &site.page("/after-nested"), "page", None);
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());

    let refused = json!({
        "code": "effect_staging_refused",
        "retryable": false,
        "has_fix": true,
    });
    assert_eq!(
        (
            outer_judged,
            still_inside_refusals,
            after_enqueue,
            work_items(&env, "nested-effect"),
            keys(&env, "nested-effect"),
        ),
        (
            json!("dropped"),
            vec![refused.clone(), refused.clone(), refused],
            added("2", &site.page("/after-nested")),
            vec![seed.clone(), site.page("/after-nested")],
            vec![("kept".to_owned(), "\"yes\"".to_owned())],
        )
    );
}
