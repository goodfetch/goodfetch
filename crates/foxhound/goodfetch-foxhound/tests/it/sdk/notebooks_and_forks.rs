//! Plain-script execution and pre-fork `connection_forked` for Foxhound's Rust
//! SDK (spec #611, issue #1506; ADRs 0078, 0081):
//! - A plain standalone Rust program with no web framework runs the catalog
//!   crawl through both async [`Foxhound`] and [`blocking::Foxhound`]
//!   (`story:11-1124`).
//! - A forked child that uses its parent's [`Foxhound`], [`blocking::Foxhound`]
//!   or [`CrawlRun`] fails at once with `connection_forked` and a `fix` telling
//!   it to connect in the child process, while opening its own connection works
//!   and the parent finishes cleanly (`story:11-1125`).
#![cfg_attr(
    unix,
    expect(
        unsafe_code,
        reason = "the fork test forks its own process with `libc::fork` and ends the child with `libc::_exit` (STYLE.md, `unsafe`)"
    )
)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use goodfetch_foxhound::settings::{Settings, egress, fetch, network, politeness};
use goodfetch_foxhound::{
    ConnectOptions, Crawl, CrawlContext, FieldLocator, FieldTransform, Foxhound, PageField, Seed,
    ValueField, blocking,
};
use goodfetch_protocol::result_document::{OracleAnswer, OracleOutcome};
use goodfetch_protocol::run::Lifecycle;
use goodfetch_test_support::{
    ProvingGround, TestEnv, ToolStatus, real_time_runtime, run_host_test,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::catalog::{Product, crawl_listing, products_json};

const SEED: u64 = 1506;
const LISTING_TASK: &str = "catalog/1";
const PRODUCT_TASK: &str = "catalog/2";

const HOST_RESOLVE: &str = "GF_TEST_1506_RESOLVE";
const HOST_LISTING_URL: &str = "GF_TEST_1506_LISTING_URL";
const HOST_PRODUCT_URL: &str = "GF_TEST_1506_PRODUCT_URL";
const HOST_OUT: &str = "GF_TEST_1506_OUT";

#[derive(Debug, Deserialize, Serialize)]
struct ProductPage {
    id: Option<String>,
    name: Option<String>,
    price: Option<String>,
}

fn product_fields() -> BTreeMap<String, PageField> {
    let text = |selector: &str, attribute: Option<&str>| {
        PageField::Value(ValueField {
            locator: FieldLocator::Css {
                selector: selector.to_owned(),
            },
            fallbacks: Vec::new(),
            attribute: attribute.map(str::to_owned),
            matched: None,
            transform: FieldTransform::Text,
        })
    };
    BTreeMap::from([
        ("id".to_owned(), text("article.product", Some("data-id"))),
        ("name".to_owned(), text("article.product h1.name", None)),
        (
            "price".to_owned(),
            text("article.product span.price", Some("data-price")),
        ),
    ])
}

fn settings_from_resolve(raw: &BTreeMap<String, String>) -> Settings {
    let needed = ["1.catalog.test", "2.catalog.test"];
    let resolve: BTreeMap<String, Vec<String>> = raw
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

/// Runs the catalog crawl from a plain standalone Rust program with no web
/// framework (both async `Foxhound` and `blocking::Foxhound`) and checks both
/// Datasets against the Proving ground oracle.
/// Covers: story:11-1124
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "reads the child host test's JSON output file outside any async runtime"
)]
fn plain_script_runs_catalog_crawl_with_no_framework() {
    let env = TestEnv::new();
    let site = ProvingGround::start(&env, SEED).unwrap();
    let listing_url = site.start_url(LISTING_TASK).unwrap();
    let product_url = site.start_url(PRODUCT_TASK).unwrap();
    let resolve_json = serde_json::to_string(&site.description().resolve).unwrap();
    let out_file = env.folder().join("rust-plain-script.json");

    let host = run_host_test(
        &env,
        "sdk::notebooks_and_forks::plain_script_crawl_host",
        &[
            (HOST_RESOLVE, resolve_json.as_ref()),
            (HOST_LISTING_URL, listing_url.as_ref()),
            (HOST_PRODUCT_URL, product_url.as_ref()),
            (HOST_OUT, out_file.as_os_str()),
        ],
    )
    .unwrap();
    assert!(
        host.status.success(),
        "plain script host failed: stdout={:?} stderr={:?}",
        host.stdout,
        host.stderr
    );

    let parsed: Value = serde_json::from_str(&std::fs::read_to_string(&out_file).unwrap()).unwrap();
    assert_eq!(parsed["async_lifecycle"], "finished");
    assert_eq!(parsed["blocking_lifecycle"], "finished");

    let async_records = parsed["async_records"].as_array().unwrap();
    assert_eq!(async_records.len(), 100);
    let async_answer: OracleAnswer = serde_json::from_value(
        site.judge_records(LISTING_TASK, ToolStatus::Success, async_records)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        async_answer.outcome,
        OracleOutcome::Verified,
        "{async_answer:?}"
    );

    let blocking_records = parsed["blocking_records"].as_array().unwrap();
    assert_eq!(blocking_records.len(), 1);
    let blocking_answer: OracleAnswer = serde_json::from_value(
        site.judge_records(PRODUCT_TASK, ToolStatus::Success, blocking_records)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        blocking_answer.outcome,
        OracleOutcome::Verified,
        "{blocking_answer:?}"
    );
}

/// Child host test for `plain_script_runs_catalog_crawl_with_no_framework`:
/// runs async and blocking Foxhound crawls with no web framework.
#[test]
#[ignore = "run as a child by sdk::notebooks_and_forks::plain_script_runs_catalog_crawl_with_no_framework"]
#[expect(
    clippy::disallowed_methods,
    reason = "host test reads its parent-provided environment and writes its JSON result file"
)]
fn plain_script_crawl_host() {
    let environment: BTreeMap<OsString, OsString> = std::env::vars_os().collect();
    let resolve: BTreeMap<String, String> =
        serde_json::from_str(&std::env::var(HOST_RESOLVE).unwrap()).unwrap();
    let listing_url = std::env::var(HOST_LISTING_URL).unwrap();
    let product_url = std::env::var(HOST_PRODUCT_URL).unwrap();
    let out_file = PathBuf::from(std::env::var(HOST_OUT).unwrap());

    let settings = settings_from_resolve(&resolve);
    let connect_options = ConnectOptions::default()
        .environment(environment)
        .settings(settings.clone());

    // 1. Plain async Rust script (single-threaded Tokio runtime, no web framework).
    let (async_lifecycle, async_records) = real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(connect_options.clone()).await.unwrap();
        let mut crawl = Crawl::new();
        let listing = crawl.label::<()>("listing").unwrap();
        let products = crawl.dataset::<Product>("products").unwrap();
        let listing_h = listing.clone();
        let products_h = products.clone();
        crawl
            .handle(&listing, move |ctx: CrawlContext<()>| {
                let listing = listing_h.clone();
                let products = products_h.clone();
                async move { crawl_listing(&ctx, &listing, &products).await.map(drop) }
            })
            .unwrap();

        let run = foxhound
            .start_crawl(&crawl, [Seed::new(&listing_url, &listing, ())])
            .settings(settings.clone())
            .await
            .unwrap();
        let report = crawl.serve(&run).await.unwrap();
        let mut records = Vec::new();
        let mut read = run.records(&products_json());
        while let Some(record) = read.next().await {
            records.push(record.unwrap().value);
        }
        run.run().close().await.unwrap();
        foxhound.close().await.unwrap();
        (report.report.lifecycle, records)
    });

    // 2. Plain blocking Rust script (no async runtime at all).
    let blocking_foxhound = blocking::Foxhound::connect(connect_options).unwrap();
    let mut blocking_crawl = blocking::Crawl::new();
    let product = blocking_crawl.label::<()>("product").unwrap();
    let blocking_products = blocking_crawl.dataset::<ProductPage>("products").unwrap();
    let products_b = blocking_products.clone();
    blocking_crawl
        .handle(&product, move |ctx: blocking::CrawlContext<()>| {
            let read = ctx
                .page()?
                .read(product_fields())
                .typed::<ProductPage>()
                .send()?;
            ctx.push(&products_b, &read.values)?;
            Ok(())
        })
        .unwrap();

    let blocking_run = blocking_foxhound
        .start_crawl(&blocking_crawl, [Seed::new(&product_url, &product, ())])
        .settings(settings)
        .send()
        .unwrap();
    let blocking_report = blocking_crawl.serve(&blocking_run).unwrap();
    let blocking_records: Vec<Value> = blocking_run
        .records(&products_json())
        .map(|item| item.unwrap().value)
        .collect();
    blocking_run.run().close().unwrap();
    blocking_foxhound.close().unwrap();

    let payload = json!({
        "async_lifecycle": if async_lifecycle == Lifecycle::Finished { "finished" } else { "other" },
        "async_records": async_records,
        "blocking_lifecycle": if blocking_report.report.lifecycle == Lifecycle::Finished { "finished" } else { "other" },
        "blocking_records": blocking_records,
    });
    std::fs::write(&out_file, payload.to_string()).unwrap();
}

#[cfg(unix)]
mod unix_fork {
    use std::future::{Future as _, IntoFuture};
    use std::path::Path;
    use std::pin::pin;
    use std::sync::Arc;
    use std::task::{Context, Poll, Waker};
    use std::time::Duration;

    use goodfetch_foxhound::{
        ConnectOptions, Crawl, CrawlContext, Error, Foxhound, Seed, blocking,
    };
    use goodfetch_protocol::run::Lifecycle;
    use goodfetch_test_support::{ProvingGround, TestEnv, real_time_runtime};
    use serde_json::{Value, json};
    use tokio::sync::Notify;

    use super::{PRODUCT_TASK, ProductPage, SEED, product_fields, settings_from_resolve};

    const PATIENCE: Duration = Duration::from_secs(60);
    const FIX: &str = "Connect in the child process: a Connection and every Run, Session or page under it belong to the process that opened them.";

    fn forked(operation: Option<&str>) -> Value {
        json!({
            "code": "connection_forked",
            "group": "Program",
            "retryable": false,
            "operation": operation,
            "fix": FIX,
        })
    }

    fn failure(used: Result<(), Error>) -> Value {
        match used {
            Ok(()) => json!("succeeded"),
            Err(error) => json!({
                "code": error.code().as_str(),
                "group": format!("{:?}", error.group()),
                "retryable": error.retryable(),
                "operation": error.operation(),
                "fix": error.fix(),
            }),
        }
    }

    fn at_once<F: IntoFuture>(future: F) -> F::Output {
        let mut future = pin!(future.into_future());
        match future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("the use waits for the parent's tasks"),
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "the child writes its report, and the parent reads it, outside any async worker"
    )]
    fn in_a_forked_child(report: &Path, child: impl FnOnce() -> Value) -> Value {
        // SAFETY: the child runs only `child`, catching panics, then calls
        // `_exit` so nothing of the parent's runtime or destructors runs.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "{}", std::io::Error::last_os_error());
        if pid == 0 {
            let reported = std::panic::catch_unwind(std::panic::AssertUnwindSafe(child))
                .unwrap_or_else(|panic| {
                    let message = panic
                        .downcast_ref::<&str>()
                        .map(ToString::to_string)
                        .or_else(|| panic.downcast_ref::<String>().cloned());
                    json!({ "panicked": message })
                });
            let written = std::fs::write(report, reported.to_string());
            // SAFETY: `_exit` ends the child immediately without running parent destructors.
            unsafe { libc::_exit(i32::from(written.is_err())) }
        }
        let status = waited(pid);
        assert_eq!(status, Some(0), "the child ended with {status:?}");
        serde_json::from_str(&std::fs::read_to_string(report).unwrap()).unwrap()
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "the parent waits for its forked child on its own thread, outside any async worker"
    )]
    fn waited(pid: libc::pid_t) -> Option<i32> {
        let mut status = 0;
        let mut elapsed = Duration::ZERO;
        loop {
            // SAFETY: `status` outlives the call, which writes one `c_int`.
            let ended = unsafe { libc::waitpid(pid, &raw mut status, libc::WNOHANG) };
            assert!(ended >= 0, "{}", std::io::Error::last_os_error());
            if ended == pid {
                return libc::WIFEXITED(status).then(|| libc::WEXITSTATUS(status));
            }
            if elapsed >= PATIENCE {
                // SAFETY: `pid` is the child this test forked, not yet reaped.
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                    libc::waitpid(pid, &raw mut status, 0);
                }
                panic!("the forked child did not report within {PATIENCE:?}");
            }
            std::thread::sleep(Duration::from_millis(10));
            elapsed += Duration::from_millis(10);
        }
    }

    fn run_own_product_crawl(
        child_opts: ConnectOptions,
        product_url: &str,
        settings: &goodfetch_foxhound::settings::Settings,
    ) -> Result<Lifecycle, Error> {
        let own = blocking::Foxhound::connect(child_opts)?;
        let mut own_crawl = blocking::Crawl::new();
        let own_label = own_crawl.label::<()>("product")?;
        let own_products = own_crawl.dataset::<ProductPage>("products")?;
        let own_products_h = own_products.clone();
        own_crawl.handle(&own_label, move |ctx: blocking::CrawlContext<()>| {
            let read = ctx
                .page()?
                .read(product_fields())
                .typed::<ProductPage>()
                .send()?;
            ctx.push(&own_products_h, &read.values)?;
            Ok(())
        })?;
        let own_run = own
            .start_crawl(&own_crawl, [Seed::new(product_url, &own_label, ())])
            .settings(settings.clone())
            .send()?;
        let report = own_crawl.serve(&own_run)?;
        own_run.run().close()?;
        own.close()?;
        Ok(report.report.lifecycle)
    }

    /// A forked child that uses its parent's async `Foxhound` or `CrawlRun`
    /// fails at once with `connection_forked` and the child-process `fix`,
    /// while connecting its own `Foxhound` in the child runs a crawl cleanly
    /// and the parent finishes cleanly.
    /// Covers: story:11-1125
    #[test]
    fn forked_child_fails_connection_forked_on_foxhound_and_connects_its_own() {
        let (env, child_env) = (TestEnv::new(), TestEnv::new());
        let site = ProvingGround::start(&env, SEED).unwrap();
        let product_url = site.start_url(PRODUCT_TASK).unwrap();
        let settings = settings_from_resolve(&site.description().resolve);

        let parent_opts = ConnectOptions::default()
            .environment(env.env_os())
            .settings(settings.clone());
        let child_opts = ConnectOptions::default()
            .environment(child_env.env_os())
            .settings(settings.clone());

        let mut crawl = Crawl::new();
        let product = crawl.label::<()>("product").unwrap();
        let products = crawl.dataset::<ProductPage>("products").unwrap();
        let products_h = products.clone();
        let release = Arc::new(Notify::new());
        let release_h = Arc::clone(&release);
        crawl
            .handle(&product, move |ctx: CrawlContext<()>| {
                let products = products_h.clone();
                let release = Arc::clone(&release_h);
                async move {
                    release.notified().await;
                    let read = ctx
                        .page()?
                        .read(product_fields())
                        .typed::<ProductPage>()
                        .await?;
                    ctx.push(&products, &read.values).await?;
                    Ok(())
                }
            })
            .unwrap();

        let (foxhound, run) = real_time_runtime().block_on(async {
            let foxhound = Foxhound::connect(parent_opts).await.unwrap();
            let run = foxhound
                .start_crawl(&crawl, [Seed::new(&product_url, &product, ())])
                .settings(settings.clone())
                .await
                .unwrap();
            (foxhound, run)
        });

        let reported = in_a_forked_child(&env.folder().join("child-async.json"), || {
            let uses = [
                failure(
                    at_once(
                        foxhound
                            .start_crawl(&crawl, [Seed::new(&product_url, &product, ())])
                            .settings(settings.clone()),
                    )
                    .map(drop),
                ),
                failure(at_once(run.finish()).map(drop)),
                failure(at_once(run.run().close())),
                failure(at_once(foxhound.close())),
            ];
            let own = run_own_product_crawl(child_opts, &product_url, &settings);
            json!({ "uses": uses, "own": format!("{own:?}") })
        });

        release.notify_one();
        let parent = real_time_runtime().block_on(async {
            let report = crawl
                .serve(&run)
                .await
                .map(|report| report.report.lifecycle);
            let run_closed = run.run().close().await;
            let closed = foxhound.close().await;
            (report, run_closed, closed)
        });

        assert_eq!(
            reported,
            json!({
                "uses": [
                    forked(Some("crawl.start")),
                    forked(Some("run.finish")),
                    forked(Some("run.abort")),
                    forked(None),
                ],
                "own": "Ok(Finished)",
            })
        );
        assert!(
            matches!(parent, (Ok(Lifecycle::Finished), Ok(()), Ok(()))),
            "{parent:?}"
        );
    }

    /// The same `connection_forked` refusal on `blocking::Foxhound` and its
    /// `blocking::CrawlRun`.
    /// Covers: story:11-1125
    #[test]
    fn blocking_forked_child_fails_connection_forked_on_foxhound_and_connects_its_own() {
        let (env, child_env) = (TestEnv::new(), TestEnv::new());
        let site = ProvingGround::start(&env, SEED).unwrap();
        let product_url = site.start_url(PRODUCT_TASK).unwrap();
        let settings = settings_from_resolve(&site.description().resolve);

        let parent_opts = ConnectOptions::default()
            .environment(env.env_os())
            .settings(settings.clone());
        let child_opts = ConnectOptions::default()
            .environment(child_env.env_os())
            .settings(settings.clone());

        let mut crawl = blocking::Crawl::new();
        let product = crawl.label::<()>("product").unwrap();
        let products = crawl.dataset::<ProductPage>("products").unwrap();
        let products_h = products.clone();
        crawl
            .handle(&product, move |ctx: blocking::CrawlContext<()>| {
                let read = ctx
                    .page()?
                    .read(product_fields())
                    .typed::<ProductPage>()
                    .send()?;
                ctx.push(&products_h, &read.values)?;
                Ok(())
            })
            .unwrap();

        let foxhound = blocking::Foxhound::connect(parent_opts).unwrap();
        let run = foxhound
            .start_crawl(&crawl, [Seed::new(&product_url, &product, ())])
            .settings(settings.clone())
            .send()
            .unwrap();

        let reported = in_a_forked_child(&env.folder().join("child-blocking.json"), || {
            let uses = [
                failure(
                    foxhound
                        .start_crawl(&crawl, [Seed::new(&product_url, &product, ())])
                        .settings(settings.clone())
                        .send()
                        .map(drop),
                ),
                failure(run.finish().send().map(drop)),
                failure(run.run().close()),
                failure(foxhound.close()),
            ];
            let own = blocking::Foxhound::connect(child_opts).and_then(|own| {
                let own_run = own
                    .start_crawl(&crawl, [Seed::new(&product_url, &product, ())])
                    .settings(settings.clone())
                    .send()?;
                let report = crawl.serve(&own_run)?;
                own_run.run().close()?;
                own.close()?;
                Ok(report.report.lifecycle)
            });
            json!({ "uses": uses, "own": format!("{own:?}") })
        });

        let report = crawl.serve(&run).unwrap();
        run.run().close().unwrap();
        foxhound.close().unwrap();

        assert_eq!(
            reported,
            json!({
                "uses": [
                    forked(Some("crawl.start")),
                    forked(Some("run.finish")),
                    forked(Some("run.abort")),
                    forked(None),
                ],
                "own": "Ok(Finished)",
            })
        );
        assert_eq!(report.report.lifecycle, Lifecycle::Finished);
    }
}
