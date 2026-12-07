//! The Response recording cases of the `fetch` suite (ADRs 0086 and 0105,
//! #1024): a crawl replaying a recording of a Proving ground site visits the
//! same pages (start URLs, sitemaps and discovered links) and commits the same
//! Records as the live Run with the Proving ground receiving nothing;
//! Politeness is unchanged under a Response recording (no slot, delay or
//! backoff, shared Politeness state unchanged, robots.txt read from the file);
//! and a crawl request the recording lacks ends `failed` with
//! `response_not_recorded` (not retried) and is listed in the Run report.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use goodfetch_protocol::events::CREDIT;
use goodfetch_protocol::run::{RESPONSE_NOT_RECORDED, RUN_FINISH};
use serde_json::{Value, json};

use super::{Checks, Connection, Gone, Site};
use crate::protocol::cases::response_recording::WarcBuilder;
use crate::protocol::foxhound::{CRAWL_START, RECORD, RUN_OUTCOMES, RUN_RECORDS};

/// The Proving ground multi-page task whose index links Markdown pages,
/// crawled live and replayed from a recording.
const INDEX_TASK: &str = "extraction/7";

/// The Proving ground sitemap-seed host whose robots.txt disallows `/private/`.
pub(crate) const SITEMAP_HOST: &str = "sitemap-seed.test";

/// Wall-time ceiling for the replayed Politeness case: with 5 s domain delay,
/// 5 s Crawl-delay, 10 s backoff and 10 s redirect Retry-After a live crawl
/// would exceed 25 s, while a replayed crawl waits for none of them.
const REPLAY_WALL_CEILING: Duration = Duration::from_secs(4);

/// Starts a code-free crawl under `run_id`, finishes it, and returns the
/// `run.finish` report. Clears `network.resolve` during `mode: "replay"` so
/// Proving ground hosts are answered from the recording rather than bypassed
/// as loopback hosts (ADR 0105).
fn run_code_free(
    connection: &mut Connection,
    site: &Site,
    run_id: &str,
    seeds: &Value,
    settings: &Value,
    recording: (&str, &Path),
    checks: &mut Checks,
) -> Result<Value, Gone> {
    let (mode, path) = recording;
    let mut resolved = site.mapped(settings, connection);
    if mode == "replay" {
        resolved["network"]["resolve"] = json!({});
    }
    let start_id = connection.request(
        CRAWL_START,
        &json!({
            "run_id": run_id,
            "seeds": seeds,
            "extraction": {
                "formats": { "markdown": true },
                "follow": "scope",
            },
            "settings": resolved,
            "recording": { "mode": mode, "path": path.to_string_lossy() },
        }),
    )?;
    let started = connection.answer(start_id)?.message;
    checks.check(
        format!("`crawl.start` starts `{run_id}` ({mode})"),
        started["result"]["started_as"] == json!("new"),
    );
    let finish_id = connection.request(RUN_FINISH.name, &json!({ "run_id": run_id }))?;
    let finished = connection.answer(finish_id)?.message;
    checks.check(
        format!("`{run_id}` finishes"),
        finished["result"]["lifecycle"] == json!("finished"),
    );
    Ok(finished["result"].clone())
}

/// Reads all committed Records of Dataset `pages` for `run_id` as a canonical
/// `url -> (status, markdown)` map.
fn read_pages(
    connection: &mut Connection,
    run_id: &str,
) -> Result<BTreeMap<String, (Option<u64>, String)>, Gone> {
    let id = connection.request(
        RUN_RECORDS,
        &json!({ "run_id": run_id, "dataset": "pages" }),
    )?;
    connection.notify(CREDIT, &json!({ "id": id, "credits": 256 }))?;
    let answer = connection.answer(id)?;
    let pages = answer
        .others
        .iter()
        .filter(|message| {
            message["method"] == json!(RECORD) && message["params"]["id"] == json!(id)
        })
        .map(|message| {
            let value = &message["params"]["record"]["value"];
            (
                value["url"].as_str().unwrap_or_default().to_owned(),
                (
                    value["status"].as_u64(),
                    value["markdown"].as_str().unwrap_or_default().to_owned(),
                ),
            )
        })
        .collect();
    Ok(pages)
}

/// Reads every committed outcome of `run_id` via `run.outcomes`.
fn read_outcomes(connection: &mut Connection, run_id: &str) -> Result<Vec<Value>, Gone> {
    let mut all = Vec::new();
    let mut after: Option<u64> = None;
    loop {
        let mut params = json!({ "run_id": run_id });
        if let Some(position) = after {
            params["after"] = json!(position);
        }
        let id = connection.request(RUN_OUTCOMES, &params)?;
        let result = connection.answer(id)?.message["result"].clone();
        if let Some(items) = result["outcomes"].as_array() {
            all.extend(items.iter().cloned());
        }
        let next = result["next"].as_u64();
        if next.is_none() || result["ended"] == json!(true) {
            break;
        }
        after = next;
    }
    Ok(all)
}

/// Path for a recording fixture under `home`'s `recordings/` directory.
#[expect(
    clippy::disallowed_methods,
    reason = "the synchronous conformance harness writes WARC fixtures on its own thread"
)]
fn recording_path(home: Option<&str>, name: &str) -> Result<PathBuf, Gone> {
    let base = home.map_or_else(std::env::temp_dir, PathBuf::from);
    let dir = base.join("recordings");
    std::fs::create_dir_all(&dir).map_err(|error| {
        Gone::Failed(format!(
            "failed to create recordings directory {}: {error}",
            dir.display()
        ))
    })?;
    Ok(dir.join(name))
}

/// Writes `bytes` to a recording fixture under `home`'s `recordings/` directory.
#[expect(
    clippy::disallowed_methods,
    reason = "the synchronous conformance harness writes WARC fixtures on its own thread"
)]
fn write_recording_fixture(home: Option<&str>, name: &str, bytes: &[u8]) -> Result<PathBuf, Gone> {
    let path = recording_path(home, name)?;
    std::fs::write(&path, bytes).map_err(|error| {
        Gone::Failed(format!(
            "failed to write recording fixture {}: {error}",
            path.display()
        ))
    })?;
    Ok(path)
}

/// Snapshots every `politeness.sqlite*` file under `home` so a test can verify
/// that shared Politeness state is untouched by a replaying crawl.
fn snapshot_politeness(home: Option<&str>) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let Some(home) = home else {
        return files;
    };
    collect_politeness(Path::new(home), &mut files);
    files
}

#[expect(
    clippy::disallowed_methods,
    reason = "the synchronous conformance harness walks the target home on its own thread"
)]
fn collect_politeness(dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_politeness(&path, out);
        } else if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("politeness.sqlite"))
            && let Ok(bytes) = std::fs::read(&path)
        {
            out.insert(path, bytes);
        }
    }
}

/// Case 1 (`story:6-249`, `story:6-52`): a crawl replaying a recording of a
/// Proving ground site visits the same pages (start URLs, sitemaps, robots.txt
/// and discovered links) and commits the same Records as the live Run, with
/// the Proving ground receiving nothing.
pub(super) fn replays_proving_ground_crawl(
    connection: &mut Connection,
    home: Option<&str>,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let index_url = site
        .start_url(INDEX_TASK)
        .map(|url| url.replacen("https://", "http://", 1));
    checks.check(
        format!("the Proving ground serves task `{INDEX_TASK}`"),
        index_url.is_some(),
    );
    let Some(index_url) = index_url else {
        return Ok(());
    };
    let sitemap_url = site.named_url(SITEMAP_HOST, "/sitemaps/private.xml");
    let disallowed_url = site.named_url(SITEMAP_HOST, "/private/books/21");
    let seeds = json!([
        { "url": index_url, "label": "page" },
        { "sitemap": sitemap_url, "rules": [{ "pattern": "**", "label": "page" }] },
    ]);
    let warc_path = recording_path(home, "crawl-replay-proving-ground.warc")?;
    let live_settings = json!({
        "fetch": { "tier": "http" },
        "politeness": { "domain": { "delay": 0 } },
        "site_preferences": { "respect_robots_txt": true },
    });

    let live_report = run_code_free(
        connection,
        site,
        "conformance-crawl-replay-live",
        &seeds,
        &live_settings,
        ("record", &warc_path),
        checks,
    )?;
    let live_pages = read_pages(connection, "conformance-crawl-replay-live")?;
    checks.check(
        "live recording crawl visits start URLs, discovered links and sitemap entries",
        live_pages.len() >= 3 && live_pages.keys().any(|url| url.ends_with("/books/20")),
    );
    checks.check(
        "live crawl report records `mode: \"record\"`",
        live_report["recording"]["mode"] == json!("record"),
    );

    let before_replay = site.received_requests().every().count();
    let replay_settings = json!({
        "fetch": { "tier": "http" },
        "site_preferences": { "respect_robots_txt": true },
    });
    let replay_report = run_code_free(
        connection,
        site,
        "conformance-crawl-replay-offline",
        &seeds,
        &replay_settings,
        ("replay", &warc_path),
        checks,
    )?;
    let after_replay = site.received_requests().every().count();
    let replay_pages = read_pages(connection, "conformance-crawl-replay-offline")?;
    let replay_outcomes = read_outcomes(connection, "conformance-crawl-replay-offline")?;

    checks.check(
        "the Proving ground receives zero requests during the replayed crawl",
        after_replay == before_replay,
    );
    checks.check(
        "the replayed crawl visits the same pages and commits the same Records as the live Run",
        replay_pages == live_pages,
    );
    let skipped_by_robots = replay_outcomes.iter().any(|outcome| {
        outcome["request"]["url"] == json!(disallowed_url)
            && outcome["kind"] == json!("skipped")
            && outcome["reason"] == json!("robots_txt")
    });
    checks.check(
        "robots.txt from the recording skips disallowed sitemap entries",
        skipped_by_robots && !replay_pages.contains_key(&disallowed_url),
    );
    checks.check(
        "the replayed crawl's Run report carries `recording` with zero misses",
        replay_report["recording"]["mode"] == json!("replay")
            && replay_report["recording"]["responses_used"]
                .as_u64()
                .is_some_and(|n| n > 0)
            && replay_report["recording"]
                .get("misses")
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty),
    );
    Ok(())
}

/// The WARC bytes and fixture URLs for [`politeness_unchanged_and_robots_from_file`].
struct PolitenessWarc {
    bytes: Vec<u8>,
    sitemap_url: String,
    fail_url: String,
    target_url: String,
    linked_url: String,
    blocked_url: String,
    private_allowed_url: String,
}

/// Builds the WARC fixture for [`politeness_unchanged_and_robots_from_file`].
/// Its recorded `robots.txt` diverges from live `sitemap-seed.test/robots.txt`
/// in both directions: it disallows `/warc-blocked/` (allowed live) and allows
/// `/private/` (disallowed live and cached in shared `politeness.sqlite` by
/// Case 1).
fn build_politeness_warc(site: &Site) -> PolitenessWarc {
    let robots_url = site.named_url(SITEMAP_HOST, "/robots.txt");
    let sitemap_url = site.named_url(SITEMAP_HOST, "/replay-politeness-sitemap.xml");
    let fail_url = site.named_url(SITEMAP_HOST, "/replay-503");
    let redirect_url = site.named_url(SITEMAP_HOST, "/replay-redirect");
    let target_url = site.named_url(SITEMAP_HOST, "/replay-target");
    let linked_url = site.named_url(SITEMAP_HOST, "/replay-linked");
    let blocked_url = site.named_url(SITEMAP_HOST, "/warc-blocked/replay-blocked");
    let private_allowed_url = site.named_url(SITEMAP_HOST, "/private/replay-allowed");

    let mut warc = WarcBuilder::new("goodfetch-conformance/0.1");
    let date = "2026-01-10T10:00:00Z";
    let mut get = |url: &str, status: u16, headers: &[(&str, &str)], body: &[u8]| {
        warc.exchange(date, "GET", url, &[], b"", status, headers, body);
    };
    get(
        &robots_url,
        200,
        &[("Content-Type", "text/plain")],
        b"User-agent: *\nCrawl-delay: 5\nDisallow: /warc-blocked/\n",
    );
    let sitemap_xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\
         <url><loc>{fail_url}</loc></url>\
         <url><loc>{redirect_url}</loc></url>\
         <url><loc>{blocked_url}</loc></url>\
         <url><loc>{private_allowed_url}</loc></url>\
         </urlset>"
    );
    get(
        &sitemap_url,
        200,
        &[("Content-Type", "application/xml")],
        sitemap_xml.as_bytes(),
    );
    get(
        &fail_url,
        503,
        &[("Content-Type", "text/plain"), ("Retry-After", "30")],
        b"busy",
    );
    get(
        &redirect_url,
        302,
        &[("Location", &target_url), ("Retry-After", "10")],
        b"",
    );
    let target_html = format!(
        "<!doctype html><html><body><h1>Target</h1><a href=\"{linked_url}\">Next</a></body></html>"
    );
    get(
        &target_url,
        200,
        &[("Content-Type", "text/html")],
        target_html.as_bytes(),
    );
    get(
        &linked_url,
        200,
        &[("Content-Type", "text/html")],
        b"<!doctype html><html><body><h1>Linked</h1></body></html>",
    );
    get(
        &private_allowed_url,
        200,
        &[("Content-Type", "text/html")],
        b"<!doctype html><html><body><h1>Allowed By WARC</h1></body></html>",
    );
    PolitenessWarc {
        bytes: warc.finish(),
        sitemap_url,
        fail_url,
        target_url,
        linked_url,
        blocked_url,
        private_allowed_url,
    }
}

/// Case 2 (`story:6-249`): the replayed crawl's wall time does not include the
/// domain's delay, Crawl-delay, redirect Retry-After or backoff; shared
/// Politeness state is unchanged by it; and robots.txt comes from the file.
#[expect(
    clippy::disallowed_methods,
    reason = "the synchronous conformance harness measures wall time on its own thread"
)]
pub(super) fn politeness_unchanged_and_robots_from_file(
    connection: &mut Connection,
    home: Option<&str>,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let fixture = build_politeness_warc(site);
    let warc_path = write_recording_fixture(home, "crawl-replay-politeness.warc", &fixture.bytes)?;

    let politeness_before = snapshot_politeness(home);
    let requests_before = site.received_requests().every().count();
    let settings = json!({
        "fetch": { "tier": "http" },
        "crawl": { "retry": { "max": 0 } },
        "politeness": {
            "sharing": "shared",
            "domain": { "concurrency": 1, "delay": 5_000 },
            "backoff": { "enabled": true, "initial": 10_000, "max": 60_000 },
        },
        "site_preferences": { "respect_robots_txt": true },
    });

    let started = Instant::now();
    let report = run_code_free(
        connection,
        site,
        "conformance-crawl-replay-politeness",
        &json!([{
            "sitemap": fixture.sitemap_url,
            "rules": [{ "pattern": "**", "label": "page" }],
        }]),
        &settings,
        ("replay", &warc_path),
        checks,
    )?;
    let elapsed = started.elapsed();

    let requests_after = site.received_requests().every().count();
    let politeness_after = snapshot_politeness(home);
    let pages = read_pages(connection, "conformance-crawl-replay-politeness")?;
    let outcomes = read_outcomes(connection, "conformance-crawl-replay-politeness")?;

    checks.check(
        "the Proving ground receives zero requests",
        requests_after == requests_before,
    );
    checks.check(
        format!(
            "wall time ({elapsed:?}) does not include domain delay, Crawl-delay, Retry-After or backoff"
        ),
        elapsed < REPLAY_WALL_CEILING,
    );
    checks.check(
        "shared Politeness state is unchanged by the replaying crawl",
        politeness_after == politeness_before,
    );
    let blocked_skipped = outcomes.iter().any(|outcome| {
        outcome["request"]["url"] == json!(fixture.blocked_url)
            && outcome["kind"] == json!("skipped")
            && outcome["reason"] == json!("robots_txt")
    });
    let backoff_page_fetched = outcomes.iter().any(|outcome| {
        outcome["request"]["url"] == json!(fixture.fail_url)
            && outcome["kind"] == json!("failed")
            && outcome["error"]["code"] == json!("response_unavailable")
            && outcome["error"]["details"]["status"] == json!(503)
    });
    checks.check(
        "robots.txt comes from the recording (not shared Politeness) and the 503 response completes without backoff",
        blocked_skipped
            && !pages.contains_key(&fixture.blocked_url)
            && pages.contains_key(&fixture.private_allowed_url)
            && backoff_page_fetched
            && pages.contains_key(&fixture.target_url)
            && pages.contains_key(&fixture.linked_url),
    );
    checks.check(
        "replay report records zero misses",
        report["recording"]["mode"] == json!("replay")
            && report["recording"]
                .get("misses")
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty),
    );
    Ok(())
}

/// Case 3 (`story:6-249`, `story:6-53`): a crawl request the recording lacks
/// (seed or discovered link) ends `failed` with `response_not_recorded`, is
/// not retried, never reaches the Proving ground, and is listed in the Run
/// report.
pub(super) fn missing_request_fails_not_recorded_and_reports(
    connection: &mut Connection,
    home: Option<&str>,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let robots_url = site.named_url(SITEMAP_HOST, "/robots.txt");
    let recorded_url = site.named_url(SITEMAP_HOST, "/replay-present");
    let missing_seed_url = site.named_url(SITEMAP_HOST, "/replay-missing-seed");
    let missing_link_url = site.named_url(SITEMAP_HOST, "/replay-missing-link");

    let mut warc = WarcBuilder::new("goodfetch-conformance/0.1");
    let date = "2026-01-10T10:00:00Z";
    warc.exchange(
        date,
        "GET",
        &robots_url,
        &[],
        b"",
        200,
        &[("Content-Type", "text/plain")],
        b"User-agent: *\nAllow: /\n",
    );
    let html = format!(
        "<!doctype html><html><body><h1>Present</h1><a href=\"{missing_link_url}\">Missing</a></body></html>"
    );
    warc.exchange(
        date,
        "GET",
        &recorded_url,
        &[],
        b"",
        200,
        &[("Content-Type", "text/html")],
        html.as_bytes(),
    );
    let warc_path = write_recording_fixture(home, "crawl-replay-missing.warc", &warc.finish())?;

    let requests_before = site.received_requests().every().count();
    let settings = json!({
        "fetch": { "tier": "http" },
        "crawl": { "retry": { "max": 2 } },
    });
    let report = run_code_free(
        connection,
        site,
        "conformance-crawl-replay-missing",
        &json!([
            { "url": recorded_url, "label": "page" },
            { "url": missing_seed_url, "label": "page" },
        ]),
        &settings,
        ("replay", &warc_path),
        checks,
    )?;
    let requests_after = site.received_requests().every().count();
    let pages = read_pages(connection, "conformance-crawl-replay-missing")?;
    let outcomes = read_outcomes(connection, "conformance-crawl-replay-missing")?;

    checks.check(
        "the Proving ground receives zero requests",
        requests_after == requests_before,
    );
    checks.check(
        "the recorded page still succeeds and commits its Record",
        pages.contains_key(&recorded_url),
    );
    let is_not_recorded_once = |url: &str| {
        outcomes.iter().any(|outcome| {
            outcome["request"]["url"] == json!(url)
                && outcome["kind"] == json!("failed")
                && outcome["error"]["code"] == json!(RESPONSE_NOT_RECORDED.name)
                && outcome["attempts"] == json!(1)
        })
    };
    checks.check(
        "missing seed and discovered link end `failed` with `response_not_recorded` without retry",
        is_not_recorded_once(&missing_seed_url) && is_not_recorded_once(&missing_link_url),
    );
    let misses = report["recording"]["misses"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    checks.check(
        "the Run report lists both missing requests in `recording.misses`",
        misses.contains(&json!(format!("GET {missing_seed_url}")))
            && misses.contains(&json!(format!("GET {missing_link_url}"))),
    );
    Ok(())
}
