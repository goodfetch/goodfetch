//! The Response cache's upkeep cases of the `http` tier (ADRs 0001, 0016
//! and 0046), crawls of `cache.test` and the scope hosts under
//! `cache.mode: revalidate` (or `replay` for domain erasure) as `cached`'s
//! are, a page's next crawl telling whether the cache still holds it: handed
//! the site's first answer with no request, or reaching the site.
//! `run.discard` deletes the discarded Run's entries and no other Run's;
//! `cache.verify` lists an entry whose body file was changed on disk;
//! `cache.clear` deletes the entries its filters keep, those of a partition
//! or of a domain, every other entry still served; and `run.erase` of a
//! domain deletes that domain's and its subdomains' entries (leaving zero
//! canary bytes on disk) while suffix-sharing non-subdomain hosts and other
//! domains stay served.

use std::collections::VecDeque;
use std::path::Path;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::Surface;
use goodfetch_protocol::home::RESPONSE_CACHE;
use goodfetch_protocol::response_cache::{CACHE_CLEAR, CACHE_STATS, CACHE_VERIFY};
use goodfetch_protocol::run::RUN_FINISH;
use serde_json::{Value, json};

use super::super::received;
use super::bounded::body_files;
use super::cached::{HOST, crawl, crawl_seed, is_answer, requests_for, settings};
use super::{Checks, Connection, Gone, Site};
use crate::canaries;
use crate::protocol::cases::consent::walls::major_of;
use crate::protocol::cases::reset::discard as discard_run;
use crate::protocol::foxhound::{CRAWL_REQUEST_HANDLE, CRAWL_START, RUN_ERASE};
use crate::protocol::hello_as;
use crate::protocol::target::{DEADLINE, EngineTarget};

/// Another domain than the cache host, and its page the site sends fresh
/// for an hour, the query naming the case that crawls it.
const OTHER_HOST: &str = "scope.test";
const OTHER_PAGE: &str = "/cached?upkeep=domain-clear";

/// Crawls `path` under `revalidate` as the Run `run_id`, and answers
/// whether it was handed the site's answer `answer`, the site having seen
/// as many requests for it: the `answer`th reached the site.
fn crawled(
    connection: &mut Connection,
    site: &Site,
    (run_id, path): (&str, &str),
    answer: u64,
    checks: &mut Checks,
) -> Result<bool, Gone> {
    let markdown = crawl(
        connection,
        site,
        run_id,
        path,
        &settings(Some("revalidate")),
        checks,
    )?;
    let requests = requests_for(site, path).len();
    Ok(is_answer(&markdown, answer, path) && u64::try_from(requests) == Ok(answer))
}

/// Crawls `path`, not yet in the cache, as the Run `run_id`, checking
/// that its first crawl reached the site and stored it.
fn stored(
    connection: &mut Connection,
    site: &Site,
    (run_id, path): (&str, &str),
    checks: &mut Checks,
) -> Result<(), Gone> {
    let first = crawled(connection, site, (run_id, path), 1, checks)?;
    checks.check(format!("`{path}` is stored by its first crawl"), first);
    Ok(())
}

/// Crawls [`OTHER_PAGE`] under `revalidate` as the Run `run_id`, and
/// answers how many requests for it the site has received.
fn crawled_elsewhere(
    connection: &mut Connection,
    site: &Site,
    run_id: &str,
    checks: &mut Checks,
) -> Result<usize, Gone> {
    let seed = json!({ "url": site.named_url(OTHER_HOST, OTHER_PAGE), "label": "page" });
    let revalidate = settings(Some("revalidate"));
    crawl_seed(connection, site, run_id, &seed, &revalidate, checks)?;
    Ok(received(site, OTHER_HOST, OTHER_PAGE))
}

/// Asks `operation` with `params`, answering its result: a failed check
/// naming the operation when it answers an error.
fn asked(
    connection: &mut Connection,
    operation: &str,
    params: &Value,
    checks: &mut Checks,
) -> Result<Value, Gone> {
    let id = connection.request(operation, params)?;
    let message = connection.answer(id)?.message;
    checks.answered(operation, &message);
    Ok(message["result"].clone())
}

/// Whether `damaged`, a list `cache.verify` answers, names `url` as stored
/// by the Run `run_id` in the public partition, its body `changed`.
fn names_changed(damaged: &Value, url: &str, run_id: &str) -> bool {
    damaged.as_array().is_some_and(|damaged| {
        damaged.iter().any(|entry| {
            entry["url"] == json!(url)
                && entry["run_id"] == json!(run_id)
                && entry["partition"] == json!("public")
                && entry["problem"] == json!("changed")
        })
    })
}

/// Changes, in the body files the Response cache in `major` keeps, the one
/// holding `text`, keeping its length; answers whether one did.
#[expect(
    clippy::disallowed_methods,
    reason = "the harness is synchronous and runs no async worker"
)]
fn tamper(major: &Path, text: &str) -> std::io::Result<bool> {
    for file in body_files(major)? {
        let body = std::fs::read(&file)?;
        let Some(at) = body
            .windows(text.len())
            .position(|window| window == text.as_bytes())
        else {
            continue;
        };
        let mut changed = body;
        changed[at..at + text.len()].fill(b'X');
        std::fs::write(&file, changed)?;
        return Ok(true);
    }
    Ok(false)
}

/// Two Runs each store a page under `revalidate`; once `run.discard`
/// discarded the first, its page's next crawl reaches the site, while the
/// other Run's page is still served.
pub(super) fn discard(
    connection: &mut Connection,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let (gone, kept) = ("/fresh/discarded", "/fresh/kept-past-a-discard");
    let discarded = "conformance-cache-discarded";
    stored(connection, site, (discarded, gone), checks)?;
    stored(
        connection,
        site,
        ("conformance-cache-not-discarded", kept),
        checks,
    )?;
    discard_run(connection, discarded, checks)?;
    let again = crawled(
        connection,
        site,
        ("conformance-cache-discarded-after", gone),
        2,
        checks,
    )?;
    checks.check(
        "the discarded Run's page is no longer served: its next crawl reaches the site",
        again,
    );
    let still = crawled(
        connection,
        site,
        ("conformance-cache-not-discarded-after", kept),
        1,
        checks,
    )?;
    checks.check("the other Run's page is still served", still);
    Ok(())
}

/// A page stored under `revalidate` has its body file changed on disk,
/// its length kept; `cache.verify` then lists its entry, and it alone, as
/// `changed`. Once `cache.clear` of its Run deleted it, `cache.verify`
/// lists nothing damaged.
pub(super) fn verify(
    connection: &mut Connection,
    home: Option<&str>,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let (run_id, path) = ("conformance-cache-tampered", "/fresh/tampered");
    stored(connection, site, (run_id, path), checks)?;
    let before = asked(connection, CACHE_VERIFY.name, &json!({}), checks)?;
    checks.check(
        "before any change, `cache.verify` lists no damaged entry",
        before["damaged"] == json!([]),
    );
    let Some(major) = home.and_then(|home| major_of(home, run_id)) else {
        checks.check("the engine's per-major folder is found", false);
        return Ok(());
    };
    let changed = checks.needs(
        "the page's body file is read and changed",
        tamper(&major, &format!("Answer 1 of {path}.")),
    );
    checks.check(
        "the cache holds a body file with the page's text",
        changed == Some(true),
    );
    let after = asked(connection, CACHE_VERIFY.name, &json!({}), checks)?;
    checks.check(
        "`cache.verify` lists the page's entry, its Run and partition named, its body `changed`",
        names_changed(&after["damaged"], &site.named_url(HOST, path), run_id),
    );
    checks.check(
        "`cache.verify` lists no other entry",
        after["damaged"].as_array().map(Vec::len) == Some(1),
    );
    let cleared = asked(
        connection,
        CACHE_CLEAR.name,
        &json!({ "run_id": run_id }),
        checks,
    )?;
    checks.check(
        "`cache.clear` of the page's Run deletes its one entry and body file",
        cleared["entries"] == json!(1) && cleared["bodies"] == json!(1),
    );
    let last = asked(connection, CACHE_VERIFY.name, &json!({}), checks)?;
    checks.check(
        "once it is cleared, `cache.verify` lists no damaged entry",
        last["damaged"] == json!([]),
    );
    Ok(())
}

/// A page stored under `revalidate` is in the public partition, which
/// `cache.stats` lists; a partition's `cache.clear` deletes nothing outside
/// its filters. `cache.clear` of a Saved identity's partition, or of the
/// public partition through a proxy exit country, deletes none of it and
/// the page is still served; `cache.clear` of the public partition,
/// narrowed to the page's Run, deletes it, and its next crawl reaches the
/// site. A crawl stores in the public partition only, so the other
/// partitions' survival is the engine's unit tests'.
pub(super) fn partition_clear(
    connection: &mut Connection,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let path = "/fresh/partitioned";
    let first = "conformance-cache-partition-1";
    stored(connection, site, (first, path), checks)?;
    let stats = asked(connection, CACHE_STATS.name, &json!({}), checks)?;
    checks.check(
        "`cache.stats` lists the public partition, with no country, language or device, holding entries",
        stats["partitions"].as_array().is_some_and(|partitions| {
            partitions.iter().any(|partition| {
                partition["partition"] == json!("public")
                    && partition["country"] == json!("")
                    && partition["language"] == json!("")
                    && partition["device"] == json!("")
                    && partition["entries"].as_u64().is_some_and(|entries| entries > 0)
            })
        }),
    );
    for (filters, what) in [
        (
            json!({ "partition": "shop-account" }),
            "a Saved identity's partition",
        ),
        (
            json!({ "partition": "public", "country": "FR" }),
            "the public partition through the exit country `FR`",
        ),
    ] {
        let cleared = asked(connection, CACHE_CLEAR.name, &filters, checks)?;
        checks.check(
            format!("`cache.clear` of {what} deletes no entry"),
            cleared["entries"] == json!(0),
        );
    }
    let still = crawled(
        connection,
        site,
        ("conformance-cache-partition-2", path),
        1,
        checks,
    )?;
    checks.check("the public partition's page is still served", still);
    let cleared = asked(
        connection,
        CACHE_CLEAR.name,
        &json!({ "partition": "public", "run_id": first }),
        checks,
    )?;
    checks.check(
        "`cache.clear` of the public partition, narrowed to the page's Run, deletes its one entry",
        cleared["entries"] == json!(1),
    );
    let again = crawled(
        connection,
        site,
        ("conformance-cache-partition-3", path),
        2,
        checks,
    )?;
    checks.check(
        "once cleared, the page's next crawl reaches the site",
        again,
    );
    Ok(())
}

/// A page of `cache.test` and one of another domain stored under
/// `revalidate`: `cache.clear` of a domain holding nothing, or of a
/// subdomain of `cache.test`, deletes none of them and the page is still
/// served; `cache.clear` of `cache.test` deletes it, with the host's other
/// entries, and its next crawl reaches the site, while the other domain's
/// page is still served.
pub(super) fn domain_clear(
    connection: &mut Connection,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let path = "/fresh/by-domain";
    stored(
        connection,
        site,
        ("conformance-cache-domain-1", path),
        checks,
    )?;
    let stored = crawled_elsewhere(connection, site, "conformance-cache-domain-other-1", checks)?;
    checks.check(
        format!("the page of `{OTHER_HOST}` reaches its site once"),
        stored == 1,
    );
    let subdomain = format!("sub.{HOST}");
    for domain in ["elsewhere.test", subdomain.as_str()] {
        let cleared = asked(
            connection,
            CACHE_CLEAR.name,
            &json!({ "domain": domain }),
            checks,
        )?;
        checks.check(
            format!("`cache.clear` of `{domain}` deletes no entry"),
            cleared["entries"] == json!(0),
        );
    }
    let still = crawled(
        connection,
        site,
        ("conformance-cache-domain-2", path),
        1,
        checks,
    )?;
    checks.check("the page of `cache.test` is still served", still);
    let before = asked(connection, CACHE_STATS.name, &json!({}), checks)?;
    let cleared = asked(
        connection,
        CACHE_CLEAR.name,
        &json!({ "domain": HOST }),
        checks,
    )?;
    let after = asked(connection, CACHE_STATS.name, &json!({}), checks)?;
    let deleted = before["entries"]
        .as_u64()
        .zip(after["entries"].as_u64())
        .and_then(|(before, after)| before.checked_sub(after));
    checks.check(
        format!(
            "`cache.clear` of `{HOST}` deletes its entries, as many as `cache.stats` no longer counts"
        ),
        deleted.is_some_and(|deleted| deleted > 0) && cleared["entries"].as_u64() == deleted,
    );
    let again = crawled(
        connection,
        site,
        ("conformance-cache-domain-3", path),
        2,
        checks,
    )?;
    checks.check(
        "once cleared, the page's next crawl reaches the site",
        again,
    );
    let kept = crawled_elsewhere(connection, site, "conformance-cache-domain-other-2", checks)?;
    checks.check(
        format!("the page of `{OTHER_HOST}` is still served: its site saw no new request"),
        kept == 1,
    );
    Ok(())
}

/// Crawls `path` on `host` under `replay` as `run_id`, answering how many
/// requests `site` has received for `(host, path)`.
fn crawled_replay_on(
    connection: &mut Connection,
    site: &Site,
    run_id: &str,
    host: &str,
    path: &str,
    checks: &mut Checks,
) -> Result<usize, Gone> {
    let seed = json!({ "url": site.named_url(host, path), "label": "page" });
    let replay = settings(Some("replay"));
    crawl_seed(connection, site, run_id, &seed, &replay, checks)?;
    Ok(received(site, host, path))
}

/// Crawls multiple `(host, path)` targets in one Run under `replay`, answering
/// the received request count for each target.
fn crawled_replay_multi(
    connection: &mut Connection,
    site: &Site,
    run_id: &str,
    targets: &[(&str, &str)],
    checks: &mut Checks,
) -> Result<Vec<usize>, Gone> {
    let seeds: Vec<Value> = targets
        .iter()
        .map(|(host, path)| json!({ "url": site.named_url(host, path), "label": "page" }))
        .collect();
    let replay = site.mapped(&settings(Some("replay")), connection);
    let id = connection.request(
        CRAWL_START,
        &json!({
            "run_id": run_id,
            "seeds": seeds,
            "labels": { "page": {} },
            "settings": replay,
        }),
    )?;
    let answer = connection.answer(id)?;
    checks.check(
        format!("`crawl.start` starts the new Run `{run_id}`"),
        answer.message["result"]["started_as"] == json!("new"),
    );
    let mut queued: VecDeque<Value> = answer.others.into_iter().collect();
    for _ in 0..targets.len() {
        let handle = match queued.pop_front() {
            Some(message) => message,
            None => connection.next_within(DEADLINE)?,
        };
        let asked = handle["method"] == json!(CRAWL_REQUEST_HANDLE);
        checks.check(
            format!("the handler of `{run_id}` is asked for its page"),
            asked,
        );
        if asked {
            connection.reply(&handle["id"], &json!({}))?;
        }
    }
    let finish = connection.request(RUN_FINISH.name, &json!({ "run_id": run_id }))?;
    let finished = connection.answer(finish)?.message;
    checks.check(
        format!("`{run_id}` finishes"),
        finished["result"]["lifecycle"] == json!("finished"),
    );
    Ok(targets
        .iter()
        .map(|(host, path)| received(site, host, path))
        .collect())
}

/// Crawls the five hosts (domain and suffix-sharing non-subdomain in the same
/// erased Run, plus subdomain, sister host, and other domain) under `replay`
/// and returns the received request count for each.
fn crawl_erasure_targets(
    connection: &mut Connection,
    site: &Site,
    suffix: &str,
    (domain_path, sub_path): (&str, &str),
    checks: &mut Checks,
) -> Result<(usize, usize, usize, usize, usize), Gone> {
    let shared_hits = crawled_replay_multi(
        connection,
        site,
        &format!("conformance-cache-erase-domain{suffix}"),
        &[(OTHER_HOST, domain_path), ("not-scope.test", "/suffix")],
        checks,
    )?;
    let domain_hits = shared_hits[0];
    let suffix_hits = shared_hits[1];
    let sub_hits = crawled_replay_on(
        connection,
        site,
        &format!("conformance-cache-erase-sub{suffix}"),
        "shop.scope.test",
        sub_path,
        checks,
    )?;
    let sister_hits = crawled_replay_on(
        connection,
        site,
        &format!("conformance-cache-erase-sister{suffix}"),
        "scope-sister.test",
        "/sister",
        checks,
    )?;
    let other_hits = crawled_replay_on(
        connection,
        site,
        &format!("conformance-cache-erase-other{suffix}"),
        HOST,
        "/fresh/kept-past-domain-erasure",
        checks,
    )?;
    Ok((domain_hits, sub_hits, suffix_hits, sister_hits, other_hits))
}

/// Erasing a domain via `run.erase` (normalized with `host_name::key`) deletes
/// the Response cache entries of that domain and its subdomains with zero
/// canary bytes remaining on disk, while a suffix-sharing non-subdomain host
/// in the same erased Run (`not-scope.test`), sister hosts, and other domains
/// stay served (`story:6-45`, ADRs 0016 and 0046, #3887).
pub(super) fn domain_erasure(
    connection: &mut Connection,
    target: &EngineTarget,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let Ok(planted) = site.plant_canary("endpoint_token") else {
        checks.check(
            "the Proving ground plants a canary for domain erasure",
            false,
        );
        return Ok(());
    };
    let canary = planted.value;
    connection.hide_secret(&canary);
    let domain_path = format!("/cached?erase={canary}");
    let sub_path = format!("/cart?erase={canary}");
    let run_domain = "conformance-cache-erase-domain";

    let before_counts =
        crawl_erasure_targets(connection, site, "", (&domain_path, &sub_path), checks)?;
    checks.check(
        "initial crawls of the domain, its subdomain, a suffix-sharing host, a sister host, and another domain reach the site once each",
        before_counts == (1, 1, 1, 1, 1),
    );

    let cache_dir = target
        .environment
        .get("GOODFETCH_HOME")
        .and_then(|home| major_of(home, run_domain))
        .map(|major| major.join(RESPONSE_CACHE));
    if let Some(cache_dir) = &cache_dir {
        let before = checks.needs(
            "canary search runs on Response cache before domain erasure",
            canaries::held_under(cache_dir, &[("erased_domain", &canary)]),
        );
        checks.check(
            "the erased domain's canary is present in the Response cache before erasure",
            before.is_some_and(|hits| !hits.is_empty()),
        );
    } else {
        checks.check(
            "the Response cache folder is found in GOODFETCH_HOME",
            false,
        );
    }

    let mut person = connection
        .another(target)
        .map_err(|error| Gone::Failed(error.to_string()))?;
    let opened = hello_as(&mut person, Product::Foxhound, Surface::Cli).is_ok();
    checks.check("a person Connection opens for `run.erase`", opened);
    if opened {
        let erased = asked(
            &mut person,
            RUN_ERASE,
            &json!({ "run_id": run_domain, "value": "SCOPE.TEST." }),
            checks,
        )?;
        checks.check(
            "`run.erase` deletes the Response cache entries of the domain and its subdomain",
            erased["response_cache_entries"].as_u64().unwrap_or(0) >= 2,
        );
        let erased_lower = asked(
            &mut person,
            RUN_ERASE,
            &json!({ "run_id": run_domain, "value": "scope.test" }),
            checks,
        )?;
        checks.check(
            "lowercase `run.erase` of `scope.test` does not erase same-Run `not-scope.test`",
            erased_lower["response_cache_entries"].as_u64() == Some(0),
        );
    }
    connection.absorb(&mut person);
    person.close();

    if let Some(cache_dir) = &cache_dir {
        let after = checks.needs(
            "canary search runs on Response cache after domain erasure",
            canaries::held_under(cache_dir, &[("erased_domain", &canary)]),
        );
        checks.check(
            "no canary of the erased domain remains in the Response cache's files",
            after == Some(Vec::new()),
        );
    }

    let after_counts = crawl_erasure_targets(
        connection,
        site,
        "-after",
        (&domain_path, &sub_path),
        checks,
    )?;
    checks.check(
        "the erased domain and its subdomain miss the cache while the same-Run suffix-sharing host, sister host, and other domain stay served",
        after_counts == (2, 2, 1, 1, 1),
    );
    Ok(())
}
