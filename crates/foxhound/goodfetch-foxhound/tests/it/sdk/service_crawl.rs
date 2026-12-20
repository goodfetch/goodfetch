//! A crawl inside a service (spec #611, issue #1504; ADRs 0049, 0078, 0080,
//! 0093 and 0102): one shared `Foxhound` connection for the service's life, a
//! fresh `Crawl` and `Run` per call with isolated Frontier, Dataset and
//! Session, caller disconnect ending `serve()` and stopping the Run at a
//! Checkpoint (plus a `goodfetch::client` warning when a running Rust
//! `CrawlRun` is dropped unclosed), per-call `timeout` and `limits`, and
//! closing a Daemon connection leaving the Daemon and its Runs alive while
//! closing a Linked connection stops the engine.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
#[cfg(unix)]
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_foxhound::settings::{
    Settings, crawl as crawl_settings, egress, fetch, network, politeness, timeout,
};
use goodfetch_foxhound::{
    ConnectOptions, Crawl, CrawlContext, CrawlDeclaration, CrawlRunReport, EngineChoice,
    EngineKind, ErrorCode, FieldLocator, FieldTransform, Foxhound, Label, Limits, PageField, RunId,
    Seed, UsageKind, ValueField, blocking,
};
use goodfetch_protocol::connection::StoppedBy;
use goodfetch_protocol::daemon::{DaemonParams, DaemonState, STATUS as DAEMON_STATUS};
use goodfetch_protocol::result_document::{OracleAnswer, OracleOutcome};
use goodfetch_protocol::run::{
    Completeness, Lifecycle, RUN_FINISH, RUN_LIST, RunFinishParams, RunList, RunListParams,
    StartedAs, StopReason,
};
use goodfetch_test_support::{
    BROWSERS_PATH_VARIABLE, DAEMON_DEADLINE, Daemon, ProvingGround, TestEnv, ToolStatus,
    browser_cache, capturing, real_time_runtime,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc, watch};
use tracing::Level;
use tracing::subscriber::with_default;

use super::catalog::{
    PRODUCT_TASK, Product, ProductPage, SEED, TASK as LISTING_TASK, crawl_listing, product_fields,
    products_json,
};
use super::crawl::options;

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");

#[derive(Debug, Deserialize)]
struct CookieEcho {
    text: Option<String>,
}

fn cookie_echo_fields() -> BTreeMap<String, PageField> {
    BTreeMap::from([(
        "text".to_owned(),
        PageField::Value(ValueField {
            locator: FieldLocator::Css {
                selector: "main".to_owned(),
            },
            fallbacks: Vec::new(),
            attribute: None,
            matched: None,
            transform: FieldTransform::Text,
        }),
    )])
}

/// Minimal HTTP settings resolving only the hosts these tests visit
/// (`1.catalog.test`, `2.catalog.test`, `cache.test`), keeping `hello` compact
/// for Daemon connections as well as Linked ones.
fn service_site_settings(site: &ProvingGround) -> Settings {
    let needed = ["1.catalog.test", "2.catalog.test", "cache.test"];
    let resolve: BTreeMap<String, Vec<String>> = site
        .description()
        .resolve
        .iter()
        .filter(|(host, _)| needed.contains(&host.as_str()))
        .map(|(host, address)| (host.clone(), vec![address.clone()]))
        .collect();
    let hosts: Vec<String> = resolve.keys().cloned().collect();
    Settings::new()
        .set(network::RESOLVE, resolve)
        .set(egress::PRIVATE_RANGES, hosts)
        .set(fetch::TIER, fetch::Tier::Http)
        .set(politeness::domain::DELAY, Some(Duration::ZERO))
        .set(politeness::domain::CONCURRENCY, 2)
}

fn fast_service_options(env: &TestEnv, site: &ProvingGround) -> ConnectOptions {
    super::options(env).settings(service_site_settings(site))
}

fn browser_service_options(env: &TestEnv, site: &ProvingGround) -> ConnectOptions {
    let mut env_os = env.env_os();
    let cache = browser_cache(env).expect("Playwright's Chrome for Testing is installed");
    env_os.insert(
        OsString::from(BROWSERS_PATH_VARIABLE),
        cache.into_os_string(),
    );
    ConnectOptions::default()
        .environment(env_os)
        .settings(service_site_settings(site))
}

#[cfg(unix)]
#[expect(
    clippy::disallowed_methods,
    reason = "integration test resource census inspects OS processes via ps outside production code"
)]
pub(crate) fn browser_processes(env: &TestEnv) -> Vec<(u32, String)> {
    let name = env.folder().file_name().unwrap().to_string_lossy();
    let marker = name.rsplit(' ').next().unwrap().to_owned();
    let listed = Command::new("ps")
        .args(["-axww", "-o", "pid=,args="])
        .output()
        .unwrap();
    String::from_utf8_lossy(&listed.stdout)
        .lines()
        .filter(|line| line.contains(&marker) && line.contains("--user-data-dir="))
        .map(|line| {
            let (pid, args) = line.trim_start().split_once(' ').unwrap();
            (pid.parse().unwrap(), args.trim_start().to_owned())
        })
        .collect()
}

struct CookieBarrier {
    cookie_set: Arc<Notify>,
    peer_done: Arc<Notify>,
}

struct NotifyOnDrop(Arc<Notify>);

impl Drop for NotifyOnDrop {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

struct FlagOnDrop(watch::Sender<bool>);

impl Drop for FlagOnDrop {
    fn drop(&mut self) {
        let _ = self.0.send(true);
    }
}

fn attach_cookie_probe(
    crawl: &mut Crawl<'static>,
    cookie_tx: Option<mpsc::UnboundedSender<String>>,
    cookie_set: Option<Arc<Notify>>,
) -> Label<()> {
    let cookie = crawl.label::<()>("cookie").unwrap();
    crawl
        .handle(&cookie, move |ctx: CrawlContext<()>| {
            let cookie_tx = cookie_tx.clone();
            let cookie_set = cookie_set.clone();
            async move {
                let read = ctx
                    .page()?
                    .read(cookie_echo_fields())
                    .typed::<CookieEcho>()
                    .await?;
                let text = read.values.text.unwrap_or_default();
                let observed_set = text.contains("Cookie: visitor=call-one.");
                if let Some(tx) = cookie_tx {
                    let _ = tx.send(text);
                }
                if let Some(notify) = cookie_set
                    && observed_set
                {
                    notify.notify_one();
                }
                Ok(())
            }
        })
        .unwrap();
    cookie
}

fn listing_crawl(
    cookie_tx: Option<mpsc::UnboundedSender<String>>,
    barrier: Option<Arc<CookieBarrier>>,
) -> (Crawl<'static>, Label<()>, Label<()>) {
    let mut crawl = Crawl::new();
    let listing = crawl.label::<()>("listing").unwrap();
    let cookie = attach_cookie_probe(
        &mut crawl,
        cookie_tx,
        barrier.as_ref().map(|b| Arc::clone(&b.cookie_set)),
    );
    let products = crawl.dataset::<Product>("products").unwrap();
    let next = listing.clone();
    let hold_for_peer = barrier.map(|b| Arc::clone(&b.peer_done));
    crawl
        .handle(&listing, move |ctx: CrawlContext<()>| {
            let next = next.clone();
            let products = products.clone();
            let hold_for_peer = hold_for_peer.clone();
            async move {
                if ctx.url().ends_with("/catalog/1")
                    && let Some(peer_done) = hold_for_peer
                {
                    // Hold Call 1's Run and Session live on `1.catalog.test` while
                    // Call 2 runs against `cache.test` without blocking `cache.test`'s
                    // domain permit.
                    peer_done.notified().await;
                }
                crawl_listing(&ctx, &next, &products).await.map(drop)
            }
        })
        .unwrap();
    (crawl, listing, cookie)
}

fn product_crawl(
    cookie_tx: Option<mpsc::UnboundedSender<String>>,
) -> (Crawl<'static>, Label<()>, Label<()>) {
    let mut crawl = Crawl::new();
    let product = crawl.label::<()>("product").unwrap();
    let cookie = attach_cookie_probe(&mut crawl, cookie_tx, None);
    let products = crawl.dataset::<Value>("products").unwrap();
    crawl
        .handle(&product, move |ctx: CrawlContext<()>| {
            let products = products.clone();
            async move {
                let read = ctx
                    .page()?
                    .read(product_fields())
                    .typed::<ProductPage>()
                    .await?;
                let record = json!({
                    "id": read.values.id.ok_or("missing product id")?,
                    "name": read.values.name.ok_or("missing product name")?,
                    "price": read.values.price.ok_or("missing product price")?,
                });
                ctx.push(&products, &record).await?;
                Ok(())
            }
        })
        .unwrap();
    (crawl, product, cookie)
}

async fn collect_products(run: &goodfetch_foxhound::CrawlRun) -> Vec<Value> {
    let mut records = Vec::new();
    let mut stream = run.records(&products_json());
    while let Some(record) = stream.next().await {
        records.push(record.unwrap().value);
    }
    records
}

fn drain_strings(rx: &mut mpsc::UnboundedReceiver<String>) -> Vec<String> {
    let mut out = Vec::new();
    while let Ok(text) = rx.try_recv() {
        out.push(text);
    }
    out
}

fn judge(site: &ProvingGround, task: &str, records: &[Value]) -> OracleAnswer {
    let answer = site
        .judge_records(task, ToolStatus::Success, records)
        .unwrap();
    serde_json::from_value(answer).unwrap()
}

async fn live_runs_on(foxhound: &Foxhound) -> usize {
    let listed: RunList = foxhound
        .as_ref()
        .call(RUN_LIST.name, &RunListParams::default())
        .await
        .unwrap();
    listed
        .runs
        .into_iter()
        .filter(|row| row.lifecycle == Lifecycle::Running)
        .count()
}

async fn run_service_call(
    foxhound: &Foxhound,
    kind: &str,
    target_url: &str,
    cookie_url: &str,
    barrier: Option<Arc<CookieBarrier>>,
) -> (CrawlRunReport, Vec<Value>, Vec<String>) {
    #[expect(
        clippy::disallowed_methods,
        reason = "test harness channel collecting finite observations"
    )]
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (crawl, label, cookie) = if kind == "listing" {
        listing_crawl(Some(tx), barrier)
    } else {
        product_crawl(Some(tx))
    };
    let run = foxhound
        .start_crawl(
            &crawl,
            [
                Seed::new(target_url, &label, ()),
                Seed::new(cookie_url, &cookie, ()),
            ],
        )
        .await
        .unwrap();
    let report = crawl.serve(&run).await.unwrap();
    let records = collect_products(&run).await;
    run.run().close().await.unwrap();
    (report, records, drain_strings(&mut rx))
}

/// Two concurrent service calls on one shared `Foxhound` connection targeting
/// different `catalog` categories (`catalog/1` and `catalog/2`), followed by a
/// third call, each declare a per-call `Crawl` and return their own
/// oracle-verified Records with distinct Run IDs and isolated Frontiers,
/// Datasets and HTTP Sessions.
///
/// Covers: story:11-1120
#[test]
fn concurrent_service_calls_share_one_connection_with_isolated_runs() {
    let env = TestEnv::new();
    let site = ProvingGround::start(&env, SEED).unwrap();
    let listing_url = site.start_url(LISTING_TASK).unwrap();
    let product_url = site.start_url(PRODUCT_TASK).unwrap();
    let set_cookie = site.url("cache.test", "/cookie/call-one");
    let check_two = site.url("cache.test", "/vary/call-two");
    let check_three = site.url("cache.test", "/vary/call-three");

    let ((r1, recs1, c1), (r2, recs2, c2), (r3, recs3, c3), live_after) = real_time_runtime()
        .block_on(async {
            let foxhound = Foxhound::connect(fast_service_options(&env, &site))
                .await
                .unwrap();
            let cookie_set = Arc::new(Notify::new());
            let peer_done = Arc::new(Notify::new());
            let barrier = Arc::new(CookieBarrier {
                cookie_set: Arc::clone(&cookie_set),
                peer_done: Arc::clone(&peer_done),
            });
            let (first, second) = tokio::join!(
                async {
                    let _release_peer = NotifyOnDrop(Arc::clone(&cookie_set));
                    run_service_call(
                        &foxhound,
                        "listing",
                        &listing_url,
                        &set_cookie,
                        Some(barrier),
                    )
                    .await
                },
                async {
                    let _release_first = NotifyOnDrop(Arc::clone(&peer_done));
                    cookie_set.notified().await;
                    run_service_call(&foxhound, "product", &product_url, &check_two, None).await
                },
            );
            let third =
                run_service_call(&foxhound, "listing", &listing_url, &check_three, None).await;
            let live_after = live_runs_on(&foxhound).await;
            foxhound.close().await.unwrap();
            (first, second, third, live_after)
        });

    assert_eq!(r1.report.lifecycle, Lifecycle::Finished);
    assert_eq!(r2.report.lifecycle, Lifecycle::Finished);
    assert_eq!(r3.report.lifecycle, Lifecycle::Finished);

    let run_ids: BTreeSet<_> = [&r1.report.run_id, &r2.report.run_id, &r3.report.run_id]
        .into_iter()
        .collect();
    assert_eq!(run_ids.len(), 3, "each call must get its own Run ID");

    assert_eq!(r1.requests.as_ref().unwrap().succeeded, 11);
    assert_eq!(r2.requests.as_ref().unwrap().succeeded, 2);
    assert_eq!(r3.requests.as_ref().unwrap().succeeded, 11);
    assert_eq!((recs1.len(), recs2.len(), recs3.len()), (100, 1, 100));

    assert_eq!(
        judge(&site, LISTING_TASK, &recs1).outcome,
        OracleOutcome::Verified
    );
    assert_eq!(
        judge(&site, PRODUCT_TASK, &recs2).outcome,
        OracleOutcome::Verified
    );
    assert_eq!(
        judge(&site, LISTING_TASK, &recs3).outcome,
        OracleOutcome::Verified
    );
    assert!(
        c1.iter()
            .any(|text| text.contains("Cookie: visitor=call-one.")),
        "{c1:?}"
    );
    assert!(
        c2.iter().any(|text| text.contains("Cookie: none.")),
        "{c2:?}"
    );
    assert!(
        c3.iter().any(|text| text.contains("Cookie: none.")),
        "{c3:?}"
    );
    assert_eq!(live_after, 0);
}

async fn assert_clean_serve_drop_emits_no_warning(foxhound: &Foxhound, product_url: &str) {
    let (crawl, product, _) = product_crawl(None);
    let run = foxhound
        .start_crawl(&crawl, [Seed::new(product_url, &product, ())])
        .await
        .unwrap();
    let report = crawl.serve(&run).await.unwrap();
    assert_eq!(report.report.lifecycle, Lifecycle::Finished);
    let (clean_sub, clean_log) = capturing(&[("goodfetch::client", Level::WARN)]);
    with_default(clean_sub, || drop(run));
    let warnings = String::from_utf8(clean_log.written()).unwrap();
    assert!(
        warnings.trim().is_empty(),
        "a CrawlRun dropped after serve() finished must not warn: {warnings}"
    );
}

async fn disconnect_and_resume(
    #[cfg(unix)] env: &TestEnv,
    foxhound: &Foxhound,
    listing_url: &str,
) -> (CrawlRunReport, StartedAs, CrawlRunReport, bool) {
    let entered_second = Arc::new(Notify::new());
    let entered_second_tx = Arc::clone(&entered_second);
    let (handler_dropped_tx, handler_dropped_rx) = watch::channel(false);
    let mut slow_crawl = Crawl::new();
    let listing = slow_crawl.label::<()>("listing").unwrap();
    let products = slow_crawl.dataset::<Product>("products").unwrap();
    let next = listing.clone();
    slow_crawl
        .handle(&listing, move |ctx: CrawlContext<()>| {
            let next = next.clone();
            let products = products.clone();
            let entered = Arc::clone(&entered_second_tx);
            let dropped = handler_dropped_tx.clone();
            async move {
                if ctx.url().ends_with("/catalog/2") {
                    let _dropped_guard = FlagOnDrop(dropped);
                    entered.notify_one();
                    let _ = ctx.page()?.wait_for_function("() => false").await?;
                    return Ok(());
                }
                crawl_listing(&ctx, &next, &products).await.map(drop)
            }
        })
        .unwrap();

    let disconnect_id = RunId::parse("service-disconnect").unwrap();
    let browser_settings = Settings::new()
        .set(fetch::TIER, fetch::Tier::Browser)
        .set(crawl_settings::handler::CONCURRENCY, 1);
    let run = foxhound
        .start_crawl(&slow_crawl, [Seed::new(listing_url, &listing, ())])
        .run_id(&disconnect_id)
        .settings(browser_settings)
        .await
        .unwrap();
    {
        let serve = slow_crawl.serve(&run);
        tokio::pin!(serve);
        tokio::select! {
            biased;
            () = entered_second.notified() => {
                #[cfg(unix)]
                assert!(
                    !browser_processes(env).is_empty(),
                    "browser-tier disconnect must have a live browser process before close"
                );
            }
            result = &mut serve => panic!("slow crawl finished unexpectedly: {result:?}"),
        }
    }
    let dropped_on_disconnect = *handler_dropped_rx.borrow();
    run.run().close().await.unwrap();
    let stopped = foxhound
        .open_crawl_run(&disconnect_id)
        .unwrap()
        .report()
        .await
        .unwrap()
        .into_inner();
    #[cfg(unix)]
    assert!(
        browser_processes(env).is_empty(),
        "closing the disconnected browser Run must leave no browser processes: {:?}",
        browser_processes(env)
    );

    let (resume_crawl, resume_listing, _) = listing_crawl(None, None);
    let resumed = foxhound
        .start_crawl(&resume_crawl, [Seed::new(listing_url, &resume_listing, ())])
        .run_id(&disconnect_id)
        .await
        .unwrap();
    let resumed_as = resumed.started_as();
    let resumed_report = resume_crawl.serve(&resumed).await.unwrap();
    resumed.run().close().await.unwrap();
    (stopped, resumed_as, resumed_report, dropped_on_disconnect)
}

/// Caller disconnect drops the `serve()` future, leaving scope closes the Run
/// at a resumable Checkpoint with zero lingering live Runs, browser processes
/// or tasks and no false drop warnings; dropping an unclosed running Rust
/// `CrawlRun` logs a `WARN` under `goodfetch::client` without blocking and
/// aborts the Run.
///
/// Covers: story:11-1121
#[test]
fn caller_disconnect_stops_run_at_checkpoint_and_unclosed_drop_warns() {
    let env = TestEnv::new();
    env.fail_on_processes_from_home();
    let site = ProvingGround::start(&env, SEED).unwrap();
    let product_url = site.start_url(PRODUCT_TASK).unwrap();
    let listing_url = site.start_url(LISTING_TASK).unwrap();

    let (
        stopped,
        resumed_as,
        resumed_report,
        dropped_on_disconnect,
        drop_warnings,
        dropped_report,
        live_after,
    ) = real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(browser_service_options(&env, &site))
            .await
            .unwrap();

        assert_clean_serve_drop_emits_no_warning(&foxhound, &product_url).await;
        let (stopped, resumed_as, resumed_report, dropped_on_disconnect) = disconnect_and_resume(
            #[cfg(unix)]
            &env,
            &foxhound,
            &listing_url,
        )
        .await;

        let dropped_id = RunId::parse("service-dropped-unclosed").unwrap();
        let (drop_sub, drop_log) = capturing(&[("goodfetch::client", Level::WARN)]);
        let keep_alive = Settings::new().set(crawl_settings::KEEP_ALIVE, true);
        let (keep_crawl, keep_label, _) = product_crawl(None);
        let unclosed = foxhound
            .start_crawl(&keep_crawl, [Seed::new(&product_url, &keep_label, ())])
            .run_id(&dropped_id)
            .settings(keep_alive)
            .await
            .unwrap();
        with_default(drop_sub, || drop(unclosed));
        let drop_warnings = String::from_utf8(drop_log.written()).unwrap();

        let dropped_report = foxhound
            .open_crawl_run(&dropped_id)
            .unwrap()
            .report()
            .await
            .unwrap()
            .into_inner();
        let live_after = live_runs_on(&foxhound).await;
        foxhound.close().await.unwrap();
        (
            stopped,
            resumed_as,
            resumed_report,
            dropped_on_disconnect,
            drop_warnings,
            dropped_report,
            live_after,
        )
    });

    assert!(
        dropped_on_disconnect,
        "dropping serve() must drop the in-flight handler future"
    );
    assert_eq!(stopped.report.lifecycle, Lifecycle::Stopped);
    assert_eq!(stopped.report.completeness, Completeness::Incomplete);
    assert!(
        matches!(
            stopped.report.stop_reason,
            Some(StopReason::Abort {
                by: StoppedBy::Client,
                ..
            })
        ),
        "{:?}",
        stopped.report.stop_reason
    );
    assert_eq!(resumed_as, StartedAs::Resumed);
    assert_eq!(resumed_report.report.lifecycle, Lifecycle::Finished);
    assert_eq!(resumed_report.report.completeness, Completeness::Complete);
    assert!(
        drop_warnings.lines().any(|line| {
            line.contains("WARN")
                && line.contains("goodfetch::client")
                && line.contains("service-dropped-unclosed")
        }),
        "dropping an unclosed running CrawlRun must log a goodfetch::client WARN: {drop_warnings}"
    );
    assert_eq!(dropped_report.report.lifecycle, Lifecycle::Stopped);
    assert_eq!(dropped_report.report.completeness, Completeness::Incomplete);
    assert_eq!(live_after, 0);
    #[cfg(unix)]
    assert!(
        browser_processes(&env).is_empty(),
        "end-of-case census must find zero browser processes: {:?}",
        browser_processes(&env)
    );
}

fn check_blocking_timeout(env: &TestEnv, site: &ProvingGround, product_url: &str) {
    let blocking_opts = super::options(env)
        .settings(service_site_settings(site).set(timeout::RUN, Some(Duration::from_millis(100))));
    let blocking_foxhound = blocking::Foxhound::connect(blocking_opts).unwrap();
    let mut blocking_crawl = blocking::Crawl::new();
    let blocking_label = blocking_crawl.label::<()>("page").unwrap();
    blocking_crawl
        .handle(&blocking_label, |_ctx: blocking::CrawlContext<()>| Ok(()))
        .unwrap();
    let blocking_zero = blocking_foxhound
        .start_crawl(
            &blocking_crawl,
            [Seed::new(product_url, &blocking_label, ())],
        )
        .timeout(Duration::ZERO)
        .send()
        .unwrap_err();
    assert_eq!(blocking_zero.code(), ErrorCode::SETTING_INVALID);
    let null_one = site.url("cache.test", "/vary/blocking-null-1");
    let null_two = site.url("cache.test", "/vary/blocking-null-2");
    let blocking_run = blocking_foxhound
        .start_crawl(
            &blocking_crawl,
            [
                Seed::new(&null_one, &blocking_label, ()),
                Seed::new(&null_two, &blocking_label, ()),
            ],
        )
        .no_timeout()
        .settings(
            Settings::new()
                .set(politeness::domain::DELAY, Some(Duration::from_millis(150)))
                .set(politeness::domain::CONCURRENCY, 1),
        )
        .send()
        .unwrap();
    let blocking_report = blocking_crawl.serve(&blocking_run).unwrap();
    assert_eq!(blocking_report.report.lifecycle, Lifecycle::Finished);
    assert_eq!(blocking_report.report.completeness, Completeness::Complete);
    assert_eq!(blocking_report.requests.as_ref().unwrap().succeeded, 2);
    blocking_foxhound.close().unwrap();
}

/// Per-call `timeout` and `limits` on `start_crawl` end a slow or large crawl
/// early with `stopped` + `incomplete` and the reason named (`timeout` /
/// `limit`); zero timeout is refused with `setting_invalid`.
///
/// Covers: story:11-1128
#[test]
fn per_call_timeout_and_limits_end_slow_crawl_early_as_incomplete() {
    let env = TestEnv::new();
    let site = ProvingGround::start(&env, SEED).unwrap();
    let listing_url = site.start_url(LISTING_TASK).unwrap();
    let product_url = site.start_url(PRODUCT_TASK).unwrap();

    let (zero_err, timed_out_report, limited_report, limited_records, live_after) =
        real_time_runtime().block_on(async {
            let foxhound = Foxhound::connect(fast_service_options(&env, &site))
                .await
                .unwrap();

            let (zero_crawl, zero_label, _) = product_crawl(None);
            let zero_err = foxhound
                .start_crawl(&zero_crawl, [Seed::new(&product_url, &zero_label, ())])
                .timeout(Duration::ZERO)
                .await
                .unwrap_err();

            let (slow_crawl, slow_label, _) = listing_crawl(None, None);
            let slow_run = foxhound
                .start_crawl(&slow_crawl, [Seed::new(&listing_url, &slow_label, ())])
                .timeout(Duration::from_millis(250))
                .settings(
                    Settings::new()
                        .set(politeness::domain::DELAY, Some(Duration::from_millis(200))),
                )
                .await
                .unwrap();
            let timed_out_report = slow_crawl.serve(&slow_run).await.unwrap();
            slow_run.run().close().await.unwrap();

            let (bounded_crawl, bounded_label, _) = listing_crawl(None, None);
            let bounded_run = foxhound
                .start_crawl(
                    &bounded_crawl,
                    [Seed::new(&listing_url, &bounded_label, ())],
                )
                .limits(Limits::new().count(UsageKind::REQUESTS, 2))
                .await
                .unwrap();
            let limited_report = bounded_crawl.serve(&bounded_run).await.unwrap();
            let limited_records = collect_products(&bounded_run).await;
            bounded_run.run().close().await.unwrap();

            let live_after = live_runs_on(&foxhound).await;
            foxhound.close().await.unwrap();
            (
                zero_err,
                timed_out_report,
                limited_report,
                limited_records,
                live_after,
            )
        });

    assert_eq!(zero_err.code(), ErrorCode::SETTING_INVALID, "{zero_err:?}");
    assert_eq!(timed_out_report.report.lifecycle, Lifecycle::Stopped);
    assert_eq!(
        timed_out_report.report.completeness,
        Completeness::Incomplete
    );
    assert_eq!(
        timed_out_report.report.stop_reason,
        Some(StopReason::Timeout)
    );
    assert_eq!(limited_report.report.lifecycle, Lifecycle::Stopped);
    assert_eq!(limited_report.report.completeness, Completeness::Incomplete);
    assert!(
        matches!(
            &limited_report.report.stop_reason,
            Some(StopReason::Limit(reached)) if reached.usage_kind == "requests"
        ),
        "{:?}",
        limited_report.report.stop_reason
    );
    assert!(limited_records.len() < 100);
    assert_eq!(live_after, 0);
    check_blocking_timeout(&env, &site, &product_url);
}

fn check_linked_close_stops_engine(site: &ProvingGround, product_url: &str) {
    let linked_env = TestEnv::new();
    let linked_id = RunId::parse("service-linked-run").unwrap();
    let (closed_err, after_linked_report) = real_time_runtime().block_on(async {
        let linked = Foxhound::connect(options(&linked_env, site).engine(EngineChoice::Linked))
            .await
            .unwrap();
        assert_eq!(linked.engine().kind, EngineKind::Linked);
        let keep_alive = Settings::new().set(crawl_settings::KEEP_ALIVE, true);
        let (crawl, label, _) = product_crawl(None);
        let _run = linked
            .start_crawl(&crawl, [Seed::new(product_url, &label, ())])
            .run_id(&linked_id)
            .settings(keep_alive)
            .await
            .unwrap();

        linked.close().await.unwrap();
        let closed_err = linked.start().await.unwrap_err();

        let inspector = Foxhound::connect(options(&linked_env, site).engine(EngineChoice::Linked))
            .await
            .unwrap();
        let report = inspector
            .open_crawl_run(&linked_id)
            .unwrap()
            .report()
            .await
            .unwrap()
            .into_inner();
        inspector.close().await.unwrap();
        (closed_err, report)
    });

    assert_eq!(closed_err.code(), ErrorCode::CLOSED);
    assert_eq!(after_linked_report.report.lifecycle, Lifecycle::Stopped);
    assert_eq!(
        after_linked_report.report.completeness,
        Completeness::Incomplete
    );
}

/// Polls `daemon.status` until the Daemon observes `expected_clients`
/// connected clients after an asynchronous client socket close.
async fn wait_for_daemon_clients(observer: &Foxhound, expected_clients: u32) -> DaemonState {
    let mut last_state = None;
    let polled = tokio::time::timeout(DAEMON_DEADLINE, async {
        loop {
            let state: DaemonState = observer
                .as_ref()
                .call(DAEMON_STATUS.name, &DaemonParams {})
                .await
                .unwrap();
            if state.clients == expected_clients {
                return state;
            }
            last_state = Some(state);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    polled.unwrap_or_else(|_| {
        panic!(
            "daemon.status did not reach clients == {expected_clients} within {DAEMON_DEADLINE:?} (last: {last_state:?})"
        )
    })
}

/// Closing a `Foxhound` connected to a Daemon leaves the Daemon (same PID) and
/// its Runs (both a detached crawl started by the closed client and another
/// client's live Run) running; closing a Linked `Foxhound` stops its engine
/// and its live Run.
///
/// Covers: story:11-1129
#[test]
fn closing_foxhound_leaves_daemon_and_runs_alive_but_stops_linked_engine() {
    let env = TestEnv::new();
    let _daemon = Daemon::start_program(&env, FOXHOUND.as_ref(), DAEMON_DEADLINE).unwrap();
    let site = ProvingGround::start(&env, SEED).unwrap();
    let product_url = site.start_url(PRODUCT_TASK).unwrap();

    let declaration: CrawlDeclaration = serde_json::from_value(json!({
        "labels": [{ "name": "product" }],
        "datasets": [],
    }))
    .unwrap();

    let (before_state, after_close_state, detached_finished, final_state) = real_time_runtime()
        .block_on(async {
            let daemon_opts = || fast_service_options(&env, &site).engine(EngineChoice::Daemon);
            let service = Foxhound::connect(daemon_opts()).await.unwrap();
            let observer = Foxhound::connect(daemon_opts()).await.unwrap();
            assert_eq!(service.engine().kind, EngineKind::Daemon);
            assert_eq!(observer.engine().kind, EngineKind::Daemon);

            let before_state: DaemonState = observer
                .as_ref()
                .call(DAEMON_STATUS.name, &DaemonParams {})
                .await
                .unwrap();

            let detached_id = RunId::parse("service-detached-daemon").unwrap();
            let keep_alive = Settings::new().set(crawl_settings::KEEP_ALIVE, true);
            let detached_run = service
                .start_crawl(declaration.clone(), [Seed::named(&product_url, "product")])
                .run_id(&detached_id)
                .detached()
                .settings(keep_alive)
                .await
                .unwrap();
            let observer_run = observer.start().await.unwrap();

            drop(detached_run);
            service.close().await.unwrap();

            let after_close_state = wait_for_daemon_clients(&observer, 1).await;
            let detached_finished: CrawlRunReport = observer
                .as_ref()
                .call(
                    RUN_FINISH.name,
                    &RunFinishParams {
                        run_id: detached_id.clone(),
                        timeout: None,
                    },
                )
                .await
                .unwrap();
            observer_run.finish().await.unwrap();

            let final_state: DaemonState = observer
                .as_ref()
                .call(DAEMON_STATUS.name, &DaemonParams {})
                .await
                .unwrap();
            observer.close().await.unwrap();
            (
                before_state,
                after_close_state,
                detached_finished,
                final_state,
            )
        });

    assert_eq!(before_state.clients, 2);
    assert_eq!(after_close_state.pid, before_state.pid);
    assert_eq!(after_close_state.clients, 1);
    assert_eq!(after_close_state.live_runs, 2);
    assert_eq!(detached_finished.report.lifecycle, Lifecycle::Finished);
    assert_eq!(final_state.live_runs, 0);

    check_linked_close_stops_engine(&site, &product_url);
}
