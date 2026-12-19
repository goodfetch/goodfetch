//! Counted protocol scenarios for Foxhound's Rust SDK against the real
//! `goodfetch-foxhound` binary (ADR 0071; issue 1531).
//!
//! Snapshots the wire messages (direction, kind, method, counts and redacted
//! UTF-8 byte totals) for:
//! - `connect`;
//! - `start_crawl` of golden scenario 05's two-page-type crawl and `finish()`
//!   with `records()` read;
//! - the same with `outcomes()` read;
//! - `retry_failed`;
//! - `add_seeds` of 100 seeds;
//! - `export` and `save_as`.
//!
//! The `before_request` Hook scenario's real-binary snapshot lives in
//! `hooks::protocol_counts_for_request_through_before_request_hook`.
//! Declares no story of its own (ADR 0072).
#![cfg(unix)]
#![expect(
    clippy::disallowed_types,
    reason = "integration tests coordinate real-daemon handlers across async tasks"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use futures_util::TryStreamExt as _;
use goodfetch_foxhound::settings::{
    Settings, crawl as crawl_settings, fetch, politeness, site_preferences,
};
use goodfetch_foxhound::{
    ConnectOptions, Crawl, CrawlContext, Dataset, DatasetDeclaration, EngineChoice, Enqueued,
    ExportFormat, Foxhound, Label, LabelDeclaration, RunId, Seed,
};
use goodfetch_protocol::foxhound::outcomes::OutcomeKind;
use goodfetch_protocol::run::Lifecycle;
use goodfetch_protocol::settings::HOME_VARIABLE;
use goodfetch_test_support::{
    ProvingGround, SnapshotValues, TestEnv, browser_cache_in_home, cli, real_time_runtime,
};
use serde::{Deserialize, Serialize};
use tokio_util::task::TaskTracker;

use super::crawl_context::{StopsTheDaemon, format_frames, start_unix_daemon_tap, url_authority};

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");
const SEED: u64 = 1531;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct BookRecord {
    id: String,
    title: String,
}

fn fast_http_settings() -> Settings {
    Settings::new()
        .set(fetch::TIER, fetch::Tier::Http)
        .set(crawl_settings::handler::CONCURRENCY, 1_u64)
        .set(site_preferences::RESPECT_ROBOTS_TXT, false)
        .set(politeness::domain::DELAY, Some(Duration::ZERO))
}

fn start_daemon_and_site(env: &TestEnv) -> (ProvingGround, StopsTheDaemon<'_>) {
    browser_cache_in_home(env).unwrap();
    let site = ProvingGround::start(env, SEED).unwrap();
    let config = format!(
        "daemon.idle_timeout = 60000\n{}",
        site.description().reaching()
    );
    env.user_configuration(&config);
    let stops = StopsTheDaemon(env);
    let started = cli(env, FOXHOUND)
        .args(["daemon", "start", "--json"])
        .run()
        .unwrap();
    assert_eq!(started.exit, Some(0), "{started}");
    (site, stops)
}

fn build_golden_05_crawl(book_url: String) -> (Crawl<'static>, Label<()>, Dataset<BookRecord>) {
    let mut crawl = Crawl::new();
    let listing = crawl.label::<()>(LabelDeclaration::new("listing")).unwrap();
    let book = crawl.label::<()>(LabelDeclaration::new("book")).unwrap();
    let books = crawl
        .dataset(DatasetDeclaration::<BookRecord>::new("books").key(&["id"]))
        .unwrap();
    let to_book = book.clone();
    crawl
        .handle(&listing, move |ctx: CrawlContext<()>| {
            let to_book = to_book.clone();
            let book_url = book_url.clone();
            async move {
                let _html = ctx.response().text().await?;
                let added = ctx.enqueue(&book_url, &to_book, ()).await?;
                assert!(matches!(added, Enqueued::Added { .. }));
                Ok(())
            }
        })
        .unwrap();
    let books_out = books.clone();
    crawl
        .handle(&book, move |ctx: CrawlContext<()>| {
            let books = books_out.clone();
            async move {
                let html = ctx.response().text().await?;
                let title = html
                    .split_once("<title>")
                    .and_then(|(_, rest)| rest.split_once("</title>"))
                    .map_or_else(|| "Book 1".to_owned(), |(t, _)| t.trim().to_owned());
                ctx.push(
                    &books,
                    &BookRecord {
                        id: "book-1".to_owned(),
                        title,
                    },
                )
                .await?;
                Ok(())
            }
        })
        .unwrap();
    (crawl, listing, books)
}

#[test]
fn protocol_counts_connect() {
    let env = TestEnv::new();
    let (_site, _stops) = start_daemon_and_site(&env);
    let values = SnapshotValues::of(&env).with_executable(env!("CARGO_PKG_VERSION"), "unknown");

    let summary = real_time_runtime().block_on(async {
        let tracker = TaskTracker::new();
        let (tap_home, frames) = start_unix_daemon_tap(&env, "fh-connect", &tracker, values);
        let mut tap_env = env.env_os();
        tap_env.insert(HOME_VARIABLE.into(), tap_home.into_os_string());

        let foxhound = Foxhound::connect(
            ConnectOptions::default()
                .engine(EngineChoice::Daemon)
                .environment(tap_env),
        )
        .await
        .unwrap();
        foxhound.close().await.unwrap();

        tracker.close();
        tracker.wait().await;

        format_frames(&frames.lock().unwrap())
    });

    insta::assert_snapshot!("protocol_counts_connect", summary);
}

#[test]
fn protocol_counts_start_crawl_records() {
    let env = TestEnv::new();
    let (site, _stops) = start_daemon_and_site(&env);
    let listing_url = site.url("sitemap-seed.test", "/books/1");
    let book_url = site.url("sitemap-seed.test", "/books/2");
    let values = SnapshotValues::of(&env)
        .with_executable(env!("CARGO_PKG_VERSION"), "unknown")
        .with_path(url_authority(&listing_url), "sitemap-seed.test:[PORT]");

    let summary = real_time_runtime().block_on(async {
        let tracker = TaskTracker::new();
        let (tap_home, frames) = start_unix_daemon_tap(&env, "fh-records", &tracker, values);
        let mut tap_env = env.env_os();
        tap_env.insert(HOME_VARIABLE.into(), tap_home.into_os_string());

        let (crawl, listing, books) = build_golden_05_crawl(book_url);
        let foxhound = Foxhound::connect(
            ConnectOptions::default()
                .engine(EngineChoice::Daemon)
                .environment(tap_env)
                .settings(fast_http_settings()),
        )
        .await
        .unwrap();
        let run_id = RunId::parse("counted-golden-05-records").unwrap();
        let run = foxhound
            .start_crawl(&crawl, [Seed::new(&listing_url, &listing, ())])
            .run_id(&run_id)
            .await
            .unwrap();
        let report = crawl.serve(&run).await.unwrap();
        assert_eq!(report.report.lifecycle, Lifecycle::Finished);
        let mut collected = Vec::new();
        let mut stream = run.records(&books);
        while let Some(item) = stream.next().await {
            collected.push(item.unwrap().value);
        }
        assert_eq!(collected.len(), 1);
        foxhound.close().await.unwrap();

        tracker.close();
        tracker.wait().await;

        format_frames(&frames.lock().unwrap())
    });

    insta::assert_snapshot!("protocol_counts_start_crawl_records", summary);
}

#[test]
fn protocol_counts_start_crawl_outcomes() {
    let env = TestEnv::new();
    let (site, _stops) = start_daemon_and_site(&env);
    let listing_url = site.url("sitemap-seed.test", "/books/1");
    let book_url = site.url("sitemap-seed.test", "/books/2");
    let values = SnapshotValues::of(&env)
        .with_executable(env!("CARGO_PKG_VERSION"), "unknown")
        .with_path(url_authority(&listing_url), "sitemap-seed.test:[PORT]");

    let summary = real_time_runtime().block_on(async {
        let tracker = TaskTracker::new();
        let (tap_home, frames) = start_unix_daemon_tap(&env, "fh-outcomes", &tracker, values);
        let mut tap_env = env.env_os();
        tap_env.insert(HOME_VARIABLE.into(), tap_home.into_os_string());

        let (crawl, listing, books) = build_golden_05_crawl(book_url);
        let foxhound = Foxhound::connect(
            ConnectOptions::default()
                .engine(EngineChoice::Daemon)
                .environment(tap_env)
                .settings(fast_http_settings()),
        )
        .await
        .unwrap();
        let run_id = RunId::parse("counted-golden-05-outcomes").unwrap();
        let run = foxhound
            .start_crawl(&crawl, [Seed::new(&listing_url, &listing, ())])
            .run_id(&run_id)
            .await
            .unwrap();
        let report = crawl.serve(&run).await.unwrap();
        assert_eq!(report.report.lifecycle, Lifecycle::Finished);
        let mut collected = Vec::new();
        let mut records = run.records(&books);
        while let Some(item) = records.next().await {
            collected.push(item.unwrap().value);
        }
        assert_eq!(collected.len(), 1);
        let outcomes: Vec<_> = run.outcomes().try_collect().await.unwrap();
        assert_eq!(outcomes.len(), 2);
        assert!(
            outcomes
                .iter()
                .all(|o| o.ending.kind() == OutcomeKind::Succeeded)
        );
        foxhound.close().await.unwrap();

        tracker.close();
        tracker.wait().await;

        format_frames(&frames.lock().unwrap())
    });

    insta::assert_snapshot!("protocol_counts_start_crawl_outcomes", summary);
}

#[test]
fn protocol_counts_retry_failed() {
    let env = TestEnv::new();
    let (site, _stops) = start_daemon_and_site(&env);
    let url = site.url("sitemap-seed.test", "/books/1");
    let values = SnapshotValues::of(&env)
        .with_executable(env!("CARGO_PKG_VERSION"), "unknown")
        .with_path(url_authority(&url), "sitemap-seed.test:[PORT]");

    let summary = real_time_runtime().block_on(async {
        let tracker = TaskTracker::new();
        let (tap_home, frames) = start_unix_daemon_tap(&env, "fh-retry", &tracker, values);
        let mut tap_env = env.env_os();
        tap_env.insert(HOME_VARIABLE.into(), tap_home.into_os_string());

        let attempts = Arc::new(AtomicU32::new(0));
        let attempts_in = Arc::clone(&attempts);
        let mut crawl = Crawl::new();
        let page = crawl.label::<()>(LabelDeclaration::new("page")).unwrap();
        crawl
            .handle(&page, move |_ctx: CrawlContext<()>| {
                let attempts = Arc::clone(&attempts_in);
                async move {
                    if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                        return Err(std::io::Error::other("transient failure").into());
                    }
                    Ok(())
                }
            })
            .unwrap();

        let foxhound = Foxhound::connect(
            ConnectOptions::default()
                .engine(EngineChoice::Daemon)
                .environment(tap_env)
                .settings(fast_http_settings().set(crawl_settings::retry::MAX, 0_u64)),
        )
        .await
        .unwrap();
        let run_id = RunId::parse("counted-retry-failed").unwrap();
        let run = foxhound
            .start_crawl(&crawl, [Seed::new(&url, &page, ())])
            .run_id(&run_id)
            .await
            .unwrap();
        let first = crawl.serve(&run).await.unwrap();
        assert_eq!(first.report.lifecycle, Lifecycle::Finished);
        let readmitted = run.retry_failed().await.unwrap();
        assert_eq!(readmitted, 1);
        let second = crawl.serve(&run).await.unwrap();
        assert_eq!(second.report.lifecycle, Lifecycle::Finished);
        foxhound.close().await.unwrap();

        tracker.close();
        tracker.wait().await;

        format_frames(&frames.lock().unwrap())
    });

    insta::assert_snapshot!("protocol_counts_retry_failed", summary);
}

#[test]
fn protocol_counts_add_seeds_100() {
    let env = TestEnv::new();
    let (site, _stops) = start_daemon_and_site(&env);
    let base_url = site.url("sitemap-seed.test", "/books/0");
    let values = SnapshotValues::of(&env)
        .with_executable(env!("CARGO_PKG_VERSION"), "unknown")
        .with_path(url_authority(&base_url), "sitemap-seed.test:[PORT]");

    let summary = real_time_runtime().block_on(async {
        let tracker = TaskTracker::new();
        let (tap_home, frames) = start_unix_daemon_tap(&env, "fh-seeds100", &tracker, values);
        let mut tap_env = env.env_os();
        tap_env.insert(HOME_VARIABLE.into(), tap_home.into_os_string());

        let entered = Arc::new(tokio::sync::Notify::new());
        let entered_in = Arc::clone(&entered);
        let release = Arc::new(tokio::sync::Notify::new());
        let release_in = Arc::clone(&release);
        let mut crawl = Crawl::new();
        let page = crawl.label::<()>(LabelDeclaration::new("page")).unwrap();
        crawl
            .handle(&page, move |_ctx: CrawlContext<()>| {
                let entered = Arc::clone(&entered_in);
                let release = Arc::clone(&release_in);
                async move {
                    entered.notify_one();
                    release.notified().await;
                    Ok(())
                }
            })
            .unwrap();

        let foxhound = Foxhound::connect(
            ConnectOptions::default()
                .engine(EngineChoice::Daemon)
                .environment(tap_env)
                .settings(
                    fast_http_settings()
                        .set(crawl_settings::KEEP_ALIVE, true)
                        .set(politeness::domain::DELAY, Some(Duration::from_secs(60))),
                ),
        )
        .await
        .unwrap();
        let run_id = RunId::parse("counted-add-seeds-100").unwrap();
        let run = foxhound
            .start_crawl(&crawl, [Seed::new(&base_url, &page, ())])
            .run_id(&run_id)
            .await
            .unwrap();
        // Drive `crawl.serve(&run)` concurrently via `tokio::join!` so the sole
        // handler slot stays occupied while `add_seeds` streams 100 seeds, then
        // release the parked handler and stop the keep-alive run cleanly. The
        // 60 s per-domain delay prevents seed #1 from dispatching between
        // handler completion and `run.stop()` arriving at the daemon.
        let (served, (answers, stop_report)) = tokio::join!(crawl.serve(&run), async {
            entered.notified().await;
            let seeds: Vec<Seed> = (1..=100)
                .map(|i| {
                    Seed::new(
                        site.url("sitemap-seed.test", &format!("/books/{i:03}")),
                        &page,
                        (),
                    )
                })
                .collect();
            let answers: Vec<Enqueued> = run
                .add_seeds(futures_util::stream::iter(seeds))
                .try_collect()
                .await
                .unwrap();
            release.notify_one();
            let stop_report = run.stop().await.unwrap().into_inner();
            (answers, stop_report)
        });
        let served = served.unwrap();
        assert_eq!(served.report.lifecycle, Lifecycle::Stopped);
        assert_eq!(stop_report.report.lifecycle, Lifecycle::Stopped);
        assert_eq!(answers.len(), 100);
        assert!(
            answers
                .iter()
                .all(|ans| matches!(ans, Enqueued::Added { .. }))
        );
        foxhound.close().await.unwrap();

        tracker.close();
        tracker.wait().await;

        format_frames(&frames.lock().unwrap())
    });

    insta::assert_snapshot!("protocol_counts_add_seeds_100", summary);
}

#[test]
fn protocol_counts_export_save_as() {
    let env = TestEnv::new();
    let (site, _stops) = start_daemon_and_site(&env);
    let listing_url = site.url("sitemap-seed.test", "/books/1");
    let book_url = site.url("sitemap-seed.test", "/books/2");
    let out_path = env.folder().join("counted-export.jsonl");
    let values = SnapshotValues::of(&env)
        .with_executable(env!("CARGO_PKG_VERSION"), "unknown")
        .with_path(url_authority(&listing_url), "sitemap-seed.test:[PORT]");

    let summary = real_time_runtime().block_on(async {
        let tracker = TaskTracker::new();
        let (tap_home, frames) = start_unix_daemon_tap(&env, "fh-export", &tracker, values);
        let mut tap_env = env.env_os();
        tap_env.insert(HOME_VARIABLE.into(), tap_home.into_os_string());

        let (crawl, listing, books) = build_golden_05_crawl(book_url);
        let foxhound = Foxhound::connect(
            ConnectOptions::default()
                .engine(EngineChoice::Daemon)
                .environment(tap_env)
                .settings(fast_http_settings()),
        )
        .await
        .unwrap();
        let run_id = RunId::parse("counted-export-save-as").unwrap();
        let run = foxhound
            .start_crawl(&crawl, [Seed::new(&listing_url, &listing, ())])
            .run_id(&run_id)
            .await
            .unwrap();
        let report = crawl.serve(&run).await.unwrap();
        assert_eq!(report.report.lifecycle, Lifecycle::Finished);
        let export = run.export(&books, ExportFormat::Jsonl).await.unwrap();
        assert_eq!(export.records(), 1);
        let saved = export.save_as(&out_path).await.unwrap();
        assert_eq!(saved.size, export.size());
        foxhound.close().await.unwrap();

        tracker.close();
        tracker.wait().await;

        format_frames(&frames.lock().unwrap())
    });

    insta::assert_snapshot!("protocol_counts_export_save_as", summary);
}
