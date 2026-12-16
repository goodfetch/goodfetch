//! The Daemon's health and the runtime's metrics through the engine's
//! public interface over the in-memory network (spec #213's Seam 3), on the
//! paused `Clock` (ADR 0050): `daemon.health` answers live and ready, or
//! why the Daemon cannot take a Run, as its ops listener's probes check,
//! reading the filesystems of its essential writes (run state's, the
//! install database's in the per-install layout, and the Goodfetch home's)
//! afresh;
//! and the meter the engine is given records its Clients, its Runs and its
//! drain, which the Prometheus exporter the executables use renders.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::catalog::Product;
use goodfetch_test_support::TestEnv;
use opentelemetry::metrics::MeterProvider as _;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use rstest::rstest;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::daemon::{cli_hello, daemon, draining, kennel_hello, opened, stuck, the_pick};
use super::disk_view::DiskView;
use super::layout::install_file;
use super::run::{call, run_folder};
use super::{engine, engine_with};
use crate::daemon::DaemonOptions;
use crate::engine::Engine;
use crate::metrics::{METER, Metrics};
use crate::ops::{ConfiguredBrowsers, Ops};
use crate::run_state::RunStateOptions;
use crate::run_state::install::InstallDatabase;

mod listener;

const MINUTE: Duration = Duration::from_secs(60);

/// Browsers whose installation the test fixes.
struct Browsers(bool);

impl ConfiguredBrowsers for Browsers {
    fn installed(&self) -> bool {
        self.0
    }
}

/// `options`, its configured browsers `installed` or not.
fn with_browsers(installed: bool, options: DaemonOptions) -> DaemonOptions {
    DaemonOptions {
        ops: Ops {
            listener: None,
            browsers: Some(Arc::new(Browsers(installed))),
        },
        ..options
    }
}

/// What `daemon.health` answers a Client of a Daemon run in `env` with
/// `options`.
fn health_of(env: &TestEnv, options: DaemonOptions) -> Value {
    let (_, health) = daemon(
        &engine(Product::Collie),
        env,
        options,
        |dialer| async move {
            let mut client = opened(&dialer, cli_hello()).await;
            let health = call(&mut client, 1, "daemon.health", json!({})).await;
            client.close().await;
            health["result"].clone()
        },
    );
    health
}

/// `series`, and each Counted work row `series` does not name, at 0.
fn with_counted_work<const N: usize>(series: [String; N]) -> BTreeSet<String> {
    let named = |line: &str| {
        line.rsplit_once(' ')
            .map_or(line, |(name, _)| name)
            .to_owned()
    };
    let given: BTreeSet<String> = series.iter().map(|line| named(line)).collect();
    goodfetch_counted_work::Row::ALL
        .map(|row| {
            format!(
                r#"goodfetch_counted_work_total{{shared_path="{}",work="{}"}} 0"#,
                row.path(),
                row.work()
            )
        })
        .into_iter()
        .filter(|line| !given.contains(&named(line)))
        .chain(series)
        .collect()
}

/// Covers: `story:3-102`, `story:3-104`, `operation:daemon.health`
#[test]
fn a_daemon_that_can_take_a_run_is_live_and_ready() {
    let health = health_of(&TestEnv::new(), with_browsers(true, the_pick()));

    assert_eq!(
        health,
        json!({ "live": true, "ready": true, "unready": [] })
    );
}

/// What keeps a Daemon from taking a Run.
#[derive(Clone, Copy, Debug)]
enum Fault {
    BrowsersMissing,
    RunStateNotWritable,
}

/// A live Daemon that cannot take a Run says why, as `/readyz` checks it.
///
/// Covers: `story:3-102`, `story:3-104`, `operation:daemon.health`
#[rstest]
#[case::browsers_missing(Fault::BrowsersMissing, "browsers_missing")]
#[case::run_state_not_writable(Fault::RunStateNotWritable, "run_state_not_writable")]
fn a_daemon_that_cannot_take_a_run_is_live_and_not_ready_and_says_why(
    #[case] fault: Fault,
    #[case] reason: &str,
) {
    let env = TestEnv::new();
    let installed = match fault {
        Fault::BrowsersMissing => false,
        Fault::RunStateNotWritable => {
            // A file where the run folders go: no Run can be written there.
            let runs = run_folder(&env, "any").parent().unwrap().to_owned();
            std::fs::create_dir_all(runs.parent().unwrap()).unwrap();
            std::fs::write(&runs, "not a folder").unwrap();
            true
        }
    };

    let health = health_of(&env, with_browsers(installed, the_pick()));

    assert_eq!(
        health,
        json!({ "live": true, "ready": false, "unready": [reason] })
    );
}

/// Readiness caches data-directory writability for a short TTL so repeated
/// scrapes do not create a temporary file on every probe, while still
/// detecting a newly unwritable or unmounted directory once the TTL elapses.
///
/// Covers: `story:3-102`, `operation:daemon.health`
#[test]
fn readiness_caches_writability_within_ttl_and_detects_unwritable_directory_after_ttl() {
    let env = TestEnv::new();
    let runs = run_folder(&env, "any").parent().unwrap().to_owned();

    let (_, (initial, within_ttl, after_ttl)) = daemon(
        &engine(Product::Collie),
        &env,
        with_browsers(true, the_pick()),
        |dialer| {
            let runs = runs.clone();
            async move {
                let mut client = opened(&dialer, cli_hello()).await;
                let initial = call(&mut client, 1, "daemon.health", json!({})).await;
                // Simulate the data directory becoming unmounted / replaced by
                // an unwritable path after the initial ready probe succeeded.
                std::fs::remove_dir_all(&runs).unwrap();
                std::fs::write(&runs, "not a folder").unwrap();
                // Within the short cache TTL, the probe uses the cached result
                // instead of creating a temporary file on every scrape.
                let within_ttl = call(&mut client, 2, "daemon.health", json!({})).await;
                // Once the short TTL expires, the next probe re-checks the
                // directory and detects the failure promptly.
                tokio::time::sleep(Duration::from_secs(6)).await;
                let after_ttl = call(&mut client, 3, "daemon.health", json!({})).await;
                client.close().await;
                (
                    initial["result"].clone(),
                    within_ttl["result"].clone(),
                    after_ttl["result"].clone(),
                )
            }
        },
    );

    assert_eq!(
        (initial, within_ttl, after_ttl),
        (
            json!({ "live": true, "ready": true, "unready": [] }),
            json!({ "live": true, "ready": true, "unready": [] }),
            json!({ "live": true, "ready": false, "unready": ["run_state_not_writable"] }),
        )
    );
}

/// A run-state write or I/O error immediately invalidates the cached
/// writability result so the very next readiness check re-probes without
/// waiting for the TTL to expire.
///
/// Covers: `story:3-102`, `operation:daemon.health`
#[test]
fn readiness_reprobes_writability_immediately_after_a_write_or_io_error() {
    let env = TestEnv::new();
    let runs = run_folder(&env, "any").parent().unwrap().to_owned();

    let (_, (initial, start_reply, after_error)) = daemon(
        &engine(Product::Collie),
        &env,
        with_browsers(true, the_pick()),
        |dialer| {
            let runs = runs.clone();
            async move {
                let mut client = opened(&dialer, cli_hello()).await;
                let initial = call(&mut client, 1, "daemon.health", json!({})).await;
                // Make the run-state directory unwritable immediately after the
                // cache is populated.
                std::fs::remove_dir_all(&runs).unwrap();
                std::fs::write(&runs, "not a folder").unwrap();
                // Attempting to start a Run triggers a write/I/O error.
                let start_reply =
                    call(&mut client, 2, "run.start", json!({ "run_id": "ro-fail" })).await;
                // Zero elapsed time (still inside TTL): readiness must re-probe
                // immediately because of the write error.
                let after_error = call(&mut client, 3, "daemon.health", json!({})).await;
                client.close().await;
                (
                    initial["result"].clone(),
                    start_reply,
                    after_error["result"].clone(),
                )
            }
        },
    );

    assert!(
        start_reply["error"].is_object(),
        "run.start must fail when run state directory is unwritable: {start_reply}"
    );
    assert_eq!(
        (initial, after_error),
        (
            json!({ "live": true, "ready": true, "unready": [] }),
            json!({ "live": true, "ready": false, "unready": ["run_state_not_writable"] }),
        )
    );
}

/// A storage failure, including one while checking a conditional update
/// or writing an ended Run, must invalidate the cached writability probe so
/// `/readyz` / `daemon.health` re-probes immediately instead of returning a
/// stale `ready: true` for up to `WRITABILITY_CACHE_TTL` (spec #4662, #4700).
///
/// Covers: `story:3-102`, `operation:daemon.health`
#[rstest]
#[case::run_storage_failed("run_storage_failed")]
#[case::edit_with_checkpoint("edit_with_checkpoint")]
#[case::update_ended("update_ended")]
#[case::update_ended_if("update_ended_if")]
fn readiness_reprobes_immediately_after_storage_failed_or_edit_unavailable(
    #[case] kind: &'static str,
) {
    use goodfetch_protocol::catalog::{
        Operation, OperationClass, OperationKind, PROTOCOL_VERSION, Reach, Stability, schema_of,
    };
    use goodfetch_protocol::run::RunId;

    use crate::{CallContext, CallError, Contribution, Handler};

    static TRIGGER: Operation = Operation {
        name: "test.trigger_writability_invalidation",
        description: "Triggers a run-state storage or edit failure.",
        class: OperationClass::Read,
        kind: OperationKind::RoundTrip,
        reach: Reach::AllSurfaces,
        params: schema_of::<Value>,
        result: schema_of::<Value>,
        events: &[],
        cancellable: false,
        input: None,
        bound: None,
        stability: Stability::Experimental,
        deprecated: None,
        arrived_in: PROTOCOL_VERSION,
    };

    let env = TestEnv::new();
    let runs = run_folder(&env, "any").parent().unwrap().to_owned();
    let runs_for_handler = runs.clone();
    let contribution = Contribution::new("test").with_handler(Handler::new(
        &TRIGGER,
        move |params: Value, context: CallContext| {
            let runs_dir = runs_for_handler.clone();
            async move {
                let kind = params["kind"].as_str().unwrap_or_default();
                let run_id = RunId::parse(params["run_id"].as_str().unwrap_or_default()).unwrap();
                match kind {
                    "run_storage_failed" => {
                        context.runs().run_storage_failed(run_id, runs_dir).await;
                    }
                    "edit_with_checkpoint" => {
                        let res = context
                            .runs()
                            .edit_with_checkpoint(
                                run_id,
                                |_| {
                                    Err::<(), _>(rusqlite::Error::SqliteFailure(
                                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_IOERR),
                                        Some("simulated storage I/O error".to_owned()),
                                    ))
                                },
                                |_, ()| Ok(0),
                                |_, ()| Ok(()),
                            )
                            .await;
                        assert!(
                            matches!(res, Err(crate::runs::RunError::Unavailable { .. })),
                            "expected RunError::Unavailable from edit_with_checkpoint, got {res:?}"
                        );
                    }
                    "update_ended" => {
                        let res = context
                            .runs()
                            .update_ended(run_id, |_| {
                                Err::<(), _>(rusqlite::Error::SqliteFailure(
                                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_IOERR),
                                    Some("simulated storage I/O error".to_owned()),
                                ))
                            })
                            .await;
                        assert!(
                            matches!(res, Err(crate::runs::RunError::Unavailable { .. })),
                            "expected RunError::Unavailable from update_ended, got {res:?}"
                        );
                    }
                    "update_ended_if" => {
                        // SQLite must refuse a write through the check's
                        // read-only connection before a new epoch is taken.
                        let runs = context.runs();
                        let epoch = runs.progress(run_id.clone(), None).await.unwrap().epoch;
                        let folder = runs_dir.join(run_id.as_str());
                        let result = runs
                            .update_ended_if(
                                run_id.clone(),
                                move |db| {
                                    assert_eq!(
                                        crate::runs::test_writer(&folder).unwrap(),
                                        crate::runs::Writer::Live
                                    );
                                    db.execute("UPDATE run SET epoch = epoch", []).map(|_| true)
                                },
                                |_| -> rusqlite::Result<()> { unreachable!("the check must fail") },
                            )
                            .await;
                        assert!(matches!(
                            result,
                            Err(crate::runs::RunError::Unavailable { .. })
                        ));
                        assert_eq!(runs.progress(run_id, None).await.unwrap().epoch, epoch);
                    }
                    other => panic!("unexpected kind {other}"),
                }
                Ok::<_, CallError>(json!({}))
            }
        },
    ));

    let (_, (initial, after_error)) = daemon(
        &engine_with(Product::Collie, Some(contribution)),
        &env,
        with_browsers(true, the_pick()),
        |dialer| {
            let runs = runs.clone();
            async move {
                let mut client = opened(&dialer, cli_hello()).await;
                let started = call(&mut client, 1, "run.start", json!({ "run_id": "t1" })).await;
                assert!(started["result"].is_object(), "run.start: {started}");
                if kind != "run_storage_failed" {
                    let ended = call(&mut client, 2, "run.finish", json!({ "run_id": "t1" })).await;
                    assert!(ended["result"].is_object(), "run.finish: {ended}");
                }
                // Populate the 5 s writability cache with ready=true.
                let initial = call(&mut client, 3, "daemon.health", json!({})).await;
                let triggered = call(
                    &mut client,
                    4,
                    TRIGGER.name,
                    json!({ "kind": kind, "run_id": "t1" }),
                )
                .await;
                assert!(triggered["result"].is_object(), "trigger: {triggered}");
                // Break the run-state folder while still at zero elapsed time
                // (inside WRITABILITY_CACHE_TTL): readiness must re-probe
                // immediately because the trigger bumped the invalidation epoch.
                std::fs::remove_dir_all(&runs).unwrap();
                std::fs::write(&runs, "not a folder").unwrap();
                let after_error = call(&mut client, 5, "daemon.health", json!({})).await;
                client.close().await;
                (initial["result"].clone(), after_error["result"].clone())
            }
        },
    );

    assert_eq!(
        (initial, after_error),
        (
            json!({ "live": true, "ready": true, "unready": [] }),
            json!({ "live": true, "ready": false, "unready": ["run_state_not_writable"] }),
        ),
        "writability cache was not invalidated by {kind}"
    );
}

const MB: u64 = 1_000_000;

/// Where a Daemon's storage readiness tests put the filesystems: the
/// Goodfetch home, its per-major folder, which holds the install database,
/// and the run folders, each on a filesystem of its own.
#[derive(Clone, Copy, Debug)]
enum Critical {
    /// The per-major folder's filesystem, in the per-install layout.
    InstallDatabase,
    /// The Goodfetch home's, in the per-run layout.
    Home,
}

/// A Daemon whose essential writes are on a filesystem at `critical` is
/// not ready, and its start of a Run is refused, naming that folder,
/// wherever the run folders are (ADRs 0050 and 0122): in the per-install
/// layout the filesystem of the install database, which holds run state,
/// and in either layout the Goodfetch home's, which holds the Usage ledger
/// and the Politeness file, without which no Run goes on.
///
/// Covers: `story:3-102`, `story:3-104`, `operation:daemon.health`, `setting:storage.critical_free`
#[rstest]
#[case::install_database(Critical::InstallDatabase)]
#[case::home(Critical::Home)]
fn a_daemon_whose_essential_writes_are_on_a_critical_filesystem_is_not_ready(
    #[case] critical: Critical,
) {
    let env = TestEnv::new();
    // One sample a minute: the Daemon stays through its idle timeout on the
    // paused clock, and each sample is real work a loaded host pays for.
    let folder = env.home().join("1");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join("configuration.toml"),
        "version = \"0.1\"\n\n[settings]\ngovernor.sample_interval = 60000\n\
         storage.low_free = 2000000\nstorage.critical_free = 1000000\n",
    )
    .unwrap();
    let view = DiskView::default();
    let (home, per_major) = (env.home().to_owned(), env.home().join("1"));
    let runs = per_major.join("runs");
    let (critical_folder, install) = match critical {
        Critical::InstallDatabase => {
            view.mount(&home, 100 * MB, 50 * MB);
            view.mount(&per_major, 100 * MB, MB / 2);
            std::fs::create_dir_all(&runs).unwrap();
            let install =
                InstallDatabase::open(&install_file(&env), &runs, &RunStateOptions::default())
                    .unwrap();
            (per_major.clone(), Some(install))
        }
        Critical::Home => {
            view.mount(&home, 100 * MB, MB / 2);
            view.mount(&per_major, 100 * MB, 50 * MB);
            (home.clone(), None)
        }
    };
    view.mount(&runs, 100 * MB, 50 * MB);
    let options = DaemonOptions {
        install,
        ..the_pick()
    };

    let (_, (health, started)) = daemon(
        &engine(Product::Collie).with_governor(view.system()),
        &env,
        options,
        |dialer| async move {
            let mut client = opened(&dialer, cli_hello()).await;
            tokio::time::sleep(Duration::from_secs(61)).await;
            let health = call(&mut client, 1, "daemon.health", json!({})).await;
            let started = call(&mut client, 2, "run.start", json!({ "run_id": "refused" })).await;
            if started["result"].is_object() {
                // A start this test expects refused, finished all the same.
                call(&mut client, 3, "run.finish", json!({ "run_id": "refused" })).await;
            }
            client.close().await;
            (health["result"].clone(), started)
        },
    );

    assert_eq!(
        (
            health,
            &started["error"]["data"]["code"],
            &started["error"]["data"]["path"],
        ),
        (
            json!({ "live": true, "ready": false, "unready": ["storage_critical"] }),
            &json!("resources_exhausted"),
            &json!(critical_folder.display().to_string()),
        ),
        "{started}"
    );
}

/// Readiness reads run state's filesystem afresh, as a start does, rather
/// than wait for the governor's next sample: a filesystem that crossed
/// `storage.critical_free` since the last sample fails it at once.
///
/// Covers: `story:3-102`, `operation:daemon.health`, `setting:storage.critical_free`
#[test]
fn readiness_reads_run_states_filesystem_afresh_between_two_samples() {
    let env = TestEnv::new();
    let folder = env.home().join("1");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join("configuration.toml"),
        "version = \"0.1\"\n\n[settings]\ngovernor.sample_interval = 3600000\n\
         storage.low_free = 2000000\nstorage.critical_free = 1000000\n",
    )
    .unwrap();
    let view = DiskView::default();
    let disk = view.mount(env.home(), 100 * MB, 50 * MB);
    let filled = view.clone();

    let (_, (before, after)) = daemon(
        &engine(Product::Collie).with_governor(view.system()),
        &env,
        the_pick(),
        |dialer| async move {
            let mut client = opened(&dialer, cli_hello()).await;
            let before = call(&mut client, 1, "daemon.health", json!({})).await;
            filled.set_free(disk, MB / 2);
            let after = call(&mut client, 2, "daemon.health", json!({})).await;
            client.close().await;
            (before["result"].clone(), after["result"].clone())
        },
    );

    assert_eq!(
        (before, after),
        (
            json!({ "live": true, "ready": true, "unready": [] }),
            json!({ "live": true, "ready": false, "unready": ["storage_critical"] }),
        )
    );
}

/// A draining Daemon is live but takes no Run (ADR 0049), so it is not
/// ready.
///
/// Covers: `story:3-102`, `operation:daemon.health`
#[test]
fn a_draining_daemon_is_live_and_not_ready() {
    let engine = engine_with(Product::Collie, Some(stuck()));
    let asked = CancellationToken::new();
    let options = with_browsers(true, draining(&asked));

    let (_, health) = daemon(&engine, &TestEnv::new(), options, |dialer| async move {
        let mut client = opened(&dialer, cli_hello()).await;
        call(&mut client, 1, "test.stuck", json!({ "run_id": "stuck" })).await;
        asked.cancel();
        // The drain began, and waits for the stuck Run.
        tokio::time::sleep(MINUTE).await;
        let health = call(&mut client, 2, "daemon.health", json!({})).await;
        while client.next().await.is_some() {}
        health["result"].clone()
    });

    assert_eq!(
        health,
        json!({ "live": true, "ready": false, "unready": ["draining"] })
    );
}

/// Every series of `registry`, as `name{label="value",…} value`.
pub(super) fn series(registry: &prometheus::Registry) -> BTreeSet<String> {
    registry
        .gather()
        .iter()
        .flat_map(|family| {
            family.get_metric().iter().map(move |metric| {
                let labels: Vec<String> = metric
                    .get_label()
                    .iter()
                    .map(|label| format!("{}=\"{}\"", label.name(), label.value()))
                    .collect();
                let value = match family.get_field_type() {
                    prometheus::proto::MetricType::COUNTER => metric.get_counter().get_value(),
                    _ => metric.get_gauge().get_value(),
                };
                format!("{}{{{}}} {value}", family.name(), labels.join(","))
            })
        })
        .collect()
}

/// `series` less what the run file and the Politeness file count, which is
/// `xtask counts`' to hold, not this test's, and less the size of the run
/// files' write-ahead logs, which the run state's own tests hold.
fn beside_the_run_file(series: BTreeSet<String>) -> BTreeSet<String> {
    series
        .into_iter()
        .filter(|line| {
            !line.starts_with("goodfetch_run_state_")
                && !line.contains(r#"shared_path="run_state""#)
                && !line.contains(r#"shared_path="politeness_permit""#)
        })
        .collect()
}

/// The runtime's instruments, the registry the Prometheus exporter the
/// executables use renders their meter into, and the meter's provider,
/// which records only while it is held.
pub(super) fn metering() -> (Metrics, prometheus::Registry, SdkMeterProvider) {
    let registry = prometheus::Registry::new();
    let exporter = opentelemetry_prometheus::exporter()
        .with_registry(registry.clone())
        .without_target_info()
        .scope_info_enabled(false)
        .build()
        .unwrap();
    let provider = SdkMeterProvider::builder().with_reader(exporter).build();
    let metrics = Metrics::new(&provider.meter(METER));
    (metrics, registry, provider)
}

/// A Collie engine recording on [`metering`]'s instruments, with their
/// registry and provider.
fn metered() -> (Engine, prometheus::Registry, SdkMeterProvider) {
    let (metrics, registry, provider) = metering();
    let engine = engine(Product::Collie).with_metrics(metrics);
    (engine, registry, provider)
}

/// The meter the engine is given records each Client while it is
/// connected, each Run while it is live and each Run's end by its three
/// axes, and whether the Daemon drains; Prometheus renders them under
/// `goodfetch_*`.
///
/// Covers: `story:3-103`
#[test]
fn the_daemon_records_its_clients_its_runs_and_its_drain_in_the_runtimes_metrics() {
    let (engine, registry, _provider) = metered();
    let asked = CancellationToken::new();
    let scraped = registry.clone();

    let (_, while_running) = daemon(
        &engine,
        &TestEnv::new(),
        draining(&asked),
        |dialer| async move {
            let mut client = opened(&dialer, cli_hello()).await;
            call(&mut client, 1, "run.start", json!({ "run_id": "finished" })).await;
            call(
                &mut client,
                2,
                "run.finish",
                json!({ "run_id": "finished" }),
            )
            .await;
            call(&mut client, 3, "run.start", json!({ "run_id": "drained" })).await;
            let while_running = series(&scraped);
            asked.cancel();
            while client.next().await.is_some() {}
            while_running
        },
    );

    // No Limit holds the Runs and no engine created the ledger, so their
    // charging reads it without creating it: no Usage charge opens it or
    // commits (#2110).
    // The Client's 4 requests, its `hello` and 3 calls, each decode their
    // params once, into their handler's type (ADR 0140's E1).
    assert_eq!(
        (
            beside_the_run_file(while_running),
            beside_the_run_file(series(&registry)),
        ),
        (
            beside_the_run_file(with_counted_work([
                r#"goodfetch_client_connected{surface="cli"} 1"#.to_owned(),
                r#"goodfetch_counted_work_total{shared_path="json_rpc_message",work="decodes"} 4"#.to_owned(),
                r#"goodfetch_counted_work_total{shared_path="json_rpc_message",work="encodes"} 7"#.to_owned(),
                "goodfetch_daemon_draining{} 0".to_owned(),
                r#"goodfetch_run_active{run_kind="collie"} 1"#.to_owned(),
                r#"goodfetch_run_ended_total{completeness="complete",lifecycle="finished",run_kind="collie",verdict="verified"} 1"#.to_owned(),
            ])),
            beside_the_run_file(with_counted_work([
                r#"goodfetch_client_connected{surface="cli"} 0"#.to_owned(),
                r#"goodfetch_counted_work_total{shared_path="json_rpc_message",work="decodes"} 4"#.to_owned(),
                r#"goodfetch_counted_work_total{shared_path="json_rpc_message",work="encodes"} 10"#.to_owned(),
                "goodfetch_daemon_draining{} 1".to_owned(),
                r#"goodfetch_run_active{run_kind="collie"} 0"#.to_owned(),
                r#"goodfetch_run_ended_total{completeness="complete",lifecycle="finished",run_kind="collie",verdict="verified"} 1"#.to_owned(),
                r#"goodfetch_run_ended_total{completeness="incomplete",lifecycle="stopped",run_kind="collie",verdict="verified"} 1"#.to_owned(),
            ])),
        )
    );
}

/// The meter counts a Kennel's Connection under its own `surface` label,
/// beside a CLI command's, while each is connected (ADR 0141).
///
/// Covers: `story:3-103`
#[test]
fn the_daemon_counts_a_kennel_under_its_own_surface_in_the_runtimes_metrics() {
    let (engine, registry, _provider) = metered();

    let (_, connected) = daemon(&engine, &TestEnv::new(), the_pick(), |dialer| async move {
        let cli = opened(&dialer, cli_hello()).await;
        let kennel = opened(&dialer, kennel_hello(false)).await;
        let connected: Vec<String> = series(&registry)
            .into_iter()
            .filter(|line| line.starts_with("goodfetch_client_connected"))
            .collect();
        drop((cli, kennel));
        connected
    });

    assert_eq!(
        connected,
        [
            r#"goodfetch_client_connected{surface="cli"} 1"#,
            r#"goodfetch_client_connected{surface="kennel"} 1"#,
        ]
    );
}
