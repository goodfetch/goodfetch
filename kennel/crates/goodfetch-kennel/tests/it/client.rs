//! The Client against the Scripted engine as the Daemon, over a real
//! socket, and against the runtime files a Daemon leaves in the home.
#![expect(
    clippy::disallowed_methods,
    reason = "the tests write a home's files on the test thread, outside any runtime"
)]

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::path::Path;
use std::time::Duration;

use goodfetch_kennel::client::{
    self, CONNECTION_LOST, Call, CallFailure, ConnectionChange, DaemonEvent, DaemonIdentity,
    Generation, Listing, NO_DAEMON, Query, Refusal, Report, SeedsAdded, SeedsToAdd, UsageRead,
    Wanted,
};
use goodfetch_kennel::home::Home;
use goodfetch_protocol::catalog::{Product, ProtocolVersion};
use goodfetch_protocol::connection::{DaemonEndpoint, ProductVersion};
use goodfetch_protocol::daemon::{DaemonHealth, DaemonRuntimeFile, DaemonToken, Unready};
use goodfetch_protocol::foxhound::crawl::{RequestSeed, Seed};
use goodfetch_protocol::foxhound::frontier::HttpMethod;
use goodfetch_protocol::foxhound::sql_tab::DatasetQueryParams;
use goodfetch_protocol::home::DaemonFile;
use goodfetch_protocol::needs_you::{
    NeedsYouAllowConsentDomainParams, NeedsYouDenyWallDomainParams, NeedsYouDismissParams,
    NeedsYouRemoveRefetchDomainParams,
};
use goodfetch_protocol::run::{Lifecycle, RunAbortParams, RunId, RunListParams, RunParams};
use goodfetch_protocol::usage::UsageRaiseParams;
use tokio::runtime::Runtime;
use tokio::sync::{mpsc, watch};

use crate::support::{ScriptedDaemon, next, reports, runtime, script};
use crate::tools::scripted_engine;

const TOKEN: &str = "kennel-test-token";

/// A health poll period no test waits for.
/// The generation `count` reads after the first.
fn generation(count: u64) -> Generation {
    (0..count).fold(Generation::default(), |generation, _| generation.next())
}

pub(crate) const NEVER: Duration = Duration::from_secs(3600);

/// A Kennel's Client following the Daemon of a home; dropping it stops
/// the Client, which closes its Connection.
pub(crate) struct Following {
    runtime: Runtime,
    reports: mpsc::Receiver<Report>,
    keep_daemon_alive: watch::Sender<bool>,
    wanted: watch::Sender<Wanted>,
    calls: mpsc::Sender<Call>,
    _look_again: mpsc::Sender<()>,
}

impl Following {
    /// Follows the Daemon of `home`, with the keep-alive setting
    /// `keep_daemon_alive` and a health poll every `health_every`.
    pub(crate) fn start(home: &Home, keep_daemon_alive: bool, health_every: Duration) -> Self {
        Self::start_with(
            home,
            keep_daemon_alive,
            health_every,
            NEVER,
            Wanted::default(),
        )
    }

    /// Follows the Daemon of `home`, checking for a missing home every
    /// `home_every`.
    fn with_home_every(home: &Home, home_every: Duration) -> Self {
        Self::start_with(home, false, NEVER, home_every, Wanted::default())
    }

    /// Follows the Daemon of `home`, asked first for `wanted`.
    fn wanting(
        home: &Home,
        keep_daemon_alive: bool,
        health_every: Duration,
        wanted: Wanted,
    ) -> Self {
        Self::start_with(home, keep_daemon_alive, health_every, NEVER, wanted)
    }

    fn start_with(
        home: &Home,
        keep_daemon_alive: bool,
        health_every: Duration,
        home_every: Duration,
        wanted: Wanted,
    ) -> Self {
        let runtime = runtime();
        let (tasks, report, reports) = reports(&runtime);
        let (look_again_sender, look_again) = mpsc::channel(1);
        let (keep_alive_sender, keep_alive) = watch::channel(keep_daemon_alive);
        let (wanted_sender, wanted) = watch::channel(wanted);
        let (calls_sender, calls) = mpsc::channel(16);
        tasks.spawn(client::follow(
            tasks.clone(),
            client::Follow {
                home: home.clone(),
                look_again,
                keep_daemon_alive: keep_alive,
                health_every,
                home_every,
                wanted,
                calls,
            },
            report,
        ));
        Self {
            runtime,
            reports,
            keep_daemon_alive: keep_alive_sender,
            wanted: wanted_sender,
            calls: calls_sender,
            _look_again: look_again_sender,
        }
    }

    /// Makes `call` through the Client.
    pub(crate) fn call(&self, call: Call) {
        self.calls.try_send(call).unwrap();
    }

    /// The next answer to a call, past the subscription's events.
    pub(crate) fn next_answer(&mut self) -> (Call, Result<(), CallFailure>) {
        loop {
            match self.next_report() {
                Report::Answered(call, answer) => return (call, answer),
                Report::Events(_) => {}
                other => panic!("a call's answer, not {other:?}"),
            }
        }
    }

    /// The next report.
    fn next_report(&mut self) -> Report {
        self.runtime.block_on(next(&mut self.reports))
    }

    /// The next report, which is a change of the Connection.
    fn next_change(&mut self) -> ConnectionChange {
        match self.next_report() {
            Report::Connection(change) => change,
            other => panic!("a change of the Connection, not {other:?}"),
        }
    }

    /// The next `count` reports, each a change of the Connection.
    pub(crate) fn next(&mut self, count: usize) -> Vec<ConnectionChange> {
        (0..count).map(|_| self.next_change()).collect()
    }

    /// Every report the Client sends during `duration`.
    fn collect_for(&mut self, duration: Duration) -> Vec<Report> {
        self.runtime.block_on(async {
            let mut seen = Vec::new();
            let sleep = tokio::time::sleep(duration);
            tokio::pin!(sleep);
            loop {
                tokio::select! {
                    () = &mut sleep => return seen,
                    report = self.reports.recv() => match report {
                        Some(report) => seen.push(report),
                        None => return seen,
                    },
                }
            }
        })
    }

    /// The reports up to the first that is not `NoDaemon`, which a Daemon
    /// that stops may cause more than once, as each change of its files
    /// makes the Client look again.
    fn next_but_no_daemon(&mut self) -> ConnectionChange {
        loop {
            let seen = self.next_change();
            if seen != ConnectionChange::NoDaemon {
                return seen;
            }
        }
    }
}

fn run_id(run: &str) -> RunId {
    RunId::parse(run).unwrap()
}

/// Follows the Daemon of `home` and returns its first `count` reports.
fn first_reports(home: &Home, count: usize) -> Vec<ConnectionChange> {
    Following::start(home, false, NEVER).next(count)
}

fn foxhound_0_4_1() -> ConnectionChange {
    ConnectionChange::Connected(DaemonIdentity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse("0.4.1").unwrap(),
    })
}

fn collie_0_4_2() -> ConnectionChange {
    ConnectionChange::Connected(DaemonIdentity {
        product: Product::Collie,
        product_version: ProductVersion::parse("0.4.2").unwrap(),
    })
}

#[test]
fn with_the_keep_alive_setting_on_hello_asks_the_daemon_to_stay_alive() {
    let engine = scripted_engine();
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path());
    let daemon = ScriptedDaemon::start(
        &engine,
        &home,
        &script("hello-keeping-the-daemon-alive.json"),
        TOKEN,
    );

    let mut kennel = Following::start(&home, true, NEVER);
    let seen = kennel.next(1);
    drop(kennel);

    assert_eq!(seen, [foxhound_0_4_1()]);
    assert!(
        daemon.ended().success(),
        "the Daemon saw the hello with the keep-alive flag"
    );
}

#[test]
fn turning_the_keep_alive_setting_on_reconnects_with_the_flag() {
    let engine = scripted_engine();
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path());
    let observed = ScriptedDaemon::start_as(
        &engine,
        &home,
        &script("hello-accepted-by-foxhound.json"),
        TOKEN,
        "0.4.1",
    );
    let mut kennel = Following::start(&home, false, NEVER);
    let first = kennel.next(1);
    // An older major's Daemon, which the Kennel reaches only once the
    // newer one is gone: the Kennel stays with the newest.
    let kept_alive = ScriptedDaemon::start(
        &engine,
        &home,
        &script("hello-keeping-the-daemon-alive.json"),
        TOKEN,
    );

    kennel.keep_daemon_alive.send_replace(true);

    assert_eq!(first, [foxhound_0_4_1()]);
    assert!(
        observed.ended().success(),
        "the Kennel left the Daemon it reached without the flag"
    );
    assert_eq!(kennel.next_but_no_daemon(), foxhound_0_4_1());
    drop(kennel);
    assert!(
        kept_alive.ended().success(),
        "the Kennel said hello again with the flag"
    );
}

#[test]
fn a_daemon_that_starts_while_none_runs_is_reached() {
    let engine = scripted_engine();
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path());
    let mut kennel = Following::start(&home, false, NEVER);
    let before = kennel.next(1);

    let daemon = ScriptedDaemon::start(
        &engine,
        &home,
        &script("hello-accepted-by-foxhound.json"),
        TOKEN,
    );

    assert_eq!(before, [ConnectionChange::NoDaemon]);
    assert_eq!(kennel.next_but_no_daemon(), foxhound_0_4_1());
    drop(kennel);
    assert!(daemon.ended().success());
}

#[test]
fn a_daemon_that_starts_after_the_home_is_created_is_reached() {
    let engine = scripted_engine();
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path().join("goodfetch"));
    let mut kennel = Following::with_home_every(&home, Duration::from_millis(50));
    let before = kennel.next(1);

    fs::create_dir(home.path()).unwrap();
    let daemon = ScriptedDaemon::start(
        &engine,
        &home,
        &script("hello-accepted-by-foxhound.json"),
        TOKEN,
    );

    assert_eq!(before, [ConnectionChange::NoDaemon]);
    assert_eq!(kennel.next_but_no_daemon(), foxhound_0_4_1());
    drop(kennel);
    assert!(daemon.ended().success());
}

#[test]
fn once_the_home_exists_no_further_look_comes_from_the_timer() {
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path().join("goodfetch"));
    let period = Duration::from_millis(50);
    let mut kennel = Following::with_home_every(&home, period);
    assert_eq!(kennel.next(1), [ConnectionChange::NoDaemon]);

    // While the home still does not exist, each tick only checks that the
    // folder exists and does not trigger a Daemon look.
    assert_eq!(
        kennel.collect_for(period * 3).len(),
        0,
        "no Daemon look is reported while the home stays missing"
    );

    // Once the home exists, the watch is set and the Client looks once.
    fs::create_dir(home.path()).unwrap();
    assert_eq!(kennel.next(1), [ConnectionChange::NoDaemon]);

    // Over several further periods, the timer is stopped and causes no look.
    let after_home_exists = kennel.collect_for(period * 6);
    assert_eq!(
        after_home_exists.len(),
        0,
        "once the home exists, no further look comes from the timer: {after_home_exists:?}"
    );

    // From then on, file notifications make the Client look again.
    let major = dead_daemons_runtime_file(home.path(), "0.1");
    File::create(major.join(DaemonFile::ServingLock.name())).unwrap();
    assert_eq!(kennel.next(1), [ConnectionChange::NoDaemon]);
}

#[test]
fn a_daemon_that_starts_after_an_empty_home_is_deleted_and_recreated_is_reached() {
    let engine = scripted_engine();
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path().join("goodfetch"));
    fs::create_dir(home.path()).unwrap();
    let mut kennel = Following::with_home_every(&home, Duration::from_millis(50));
    assert_eq!(kennel.next(1), [ConnectionChange::NoDaemon]);

    fs::remove_dir_all(home.path()).unwrap();
    assert_eq!(kennel.next(1), [ConnectionChange::NoDaemon]);

    fs::create_dir(home.path()).unwrap();
    assert_eq!(kennel.next(1), [ConnectionChange::NoDaemon]);

    let daemon = ScriptedDaemon::start(
        &engine,
        &home,
        &script("hello-accepted-by-foxhound.json"),
        TOKEN,
    );

    assert_eq!(kennel.next_but_no_daemon(), foxhound_0_4_1());
    drop(kennel);
    assert!(daemon.ended().success());
}

#[test]
fn a_daemon_that_starts_after_a_populated_home_is_deleted_and_recreated_is_reached() {
    let engine = scripted_engine();
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path().join("goodfetch"));
    let major = dead_daemons_runtime_file(home.path(), "0.4");
    File::create(major.join(DaemonFile::ServingLock.name())).unwrap();
    let period = Duration::from_millis(50);
    let mut kennel = Following::with_home_every(&home, period);
    assert_eq!(kennel.next(1), [ConnectionChange::NoDaemon]);

    fs::remove_dir_all(home.path()).unwrap();
    assert_eq!(kennel.next(1), [ConnectionChange::NoDaemon]);
    for report in kennel.collect_for(period * 2) {
        assert!(
            matches!(report, Report::Connection(ConnectionChange::NoDaemon)),
            "only NoDaemon while home is missing, not {report:?}"
        );
    }

    fs::create_dir(home.path()).unwrap();
    let daemon = ScriptedDaemon::start(
        &engine,
        &home,
        &script("hello-accepted-by-foxhound.json"),
        TOKEN,
    );

    assert_eq!(kennel.next_but_no_daemon(), foxhound_0_4_1());
    drop(kennel);
    assert!(daemon.ended().success());
}

#[test]
fn a_daemon_that_starts_after_the_home_is_replaced_in_place_is_reached() {
    let engine = scripted_engine();
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path().join("goodfetch"));
    fs::create_dir(home.path()).unwrap();

    #[cfg(unix)]
    let mut kennel = Following::start(&home, false, NEVER);
    #[cfg(not(unix))]
    let mut kennel = Following::with_home_every(&home, Duration::from_millis(50));
    assert_eq!(kennel.next(1), [ConnectionChange::NoDaemon]);

    #[cfg(unix)]
    {
        // Atomic POSIX rename over an empty directory swaps the inode with
        // no non-existence gap, so no missing-home timer is needed.
        let replacement = folder.path().join("replacement");
        fs::create_dir(&replacement).unwrap();
        fs::rename(&replacement, home.path()).unwrap();
    }
    #[cfg(not(unix))]
    {
        fs::rename(home.path(), folder.path().join("moved")).unwrap();
        fs::create_dir(home.path()).unwrap();
    }
    assert_eq!(kennel.next(1), [ConnectionChange::NoDaemon]);

    let daemon = ScriptedDaemon::start(
        &engine,
        &home,
        &script("hello-accepted-by-foxhound.json"),
        TOKEN,
    );

    assert_eq!(kennel.next_but_no_daemon(), foxhound_0_4_1());
    drop(kennel);
    assert!(daemon.ended().success());
}

#[test]
fn a_daemon_that_starts_after_its_major_folder_is_deleted_and_recreated_is_reached() {
    let engine = scripted_engine();
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path().join("goodfetch"));
    let major = home.path().join("0.4");
    fs::create_dir_all(&major).unwrap();
    let mut kennel = Following::start(&home, false, NEVER);
    assert_eq!(kennel.next(1), [ConnectionChange::NoDaemon]);

    fs::remove_dir(&major).unwrap();
    fs::create_dir(&major).unwrap();
    assert_eq!(kennel.next(1), [ConnectionChange::NoDaemon]);

    let daemon = ScriptedDaemon::start_as(
        &engine,
        &home,
        &script("hello-accepted-by-foxhound.json"),
        TOKEN,
        "0.4.1",
    );

    assert_eq!(kennel.next_but_no_daemon(), foxhound_0_4_1());
    drop(kennel);
    assert!(daemon.ended().success());
}

#[cfg(unix)]
#[test]
fn a_newer_daemon_started_after_the_home_is_moved_and_recreated_while_connected_is_reached() {
    let engine = scripted_engine();
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path().join("goodfetch"));
    fs::create_dir(home.path()).unwrap();
    // Different per-major folder (`0.0`) from `newer` (`0.4`) so `older`'s
    // exit cleanup does not unlink `newer`'s files at the recreated `home`.
    let older = ScriptedDaemon::start(
        &engine,
        &home,
        &script("hello-accepted-by-foxhound.json"),
        TOKEN,
    );
    let period = Duration::from_millis(50);
    let mut kennel = Following::with_home_every(&home, period);
    assert_eq!(kennel.next(1), [foxhound_0_4_1()]);

    fs::rename(home.path(), folder.path().join("moved")).unwrap();
    assert_eq!(
        kennel.collect_for(period * 3).len(),
        0,
        "moving the home away keeps the existing Connection without spurious reports"
    );

    fs::create_dir(home.path()).unwrap();
    let newer = ScriptedDaemon::start_as(
        &engine,
        &home,
        &script("hello-accepted-by-collie.json"),
        TOKEN,
        "0.4.2",
    );

    assert_eq!(kennel.next_but_no_daemon(), collie_0_4_2());
    assert!(
        older.ended().success(),
        "the Kennel closed its Connection to the older Daemon"
    );
    drop(kennel);
    assert!(newer.ended().success());
}

#[test]
fn a_daemon_of_a_newer_major_that_starts_is_reached_in_place_of_the_one_reached() {
    let engine = scripted_engine();
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path());
    let older = ScriptedDaemon::start(
        &engine,
        &home,
        &script("hello-accepted-by-foxhound.json"),
        TOKEN,
    );
    let mut kennel = Following::start(&home, false, NEVER);
    let first = kennel.next(1);

    let newer = ScriptedDaemon::start_as(
        &engine,
        &home,
        &script("hello-accepted-by-collie.json"),
        TOKEN,
        "0.4.2",
    );

    assert_eq!(first, [foxhound_0_4_1()]);
    assert_eq!(kennel.next_but_no_daemon(), collie_0_4_2());
    assert!(
        older.ended().success(),
        "the Kennel closed its Connection to the older Daemon"
    );
    drop(kennel);
    assert!(newer.ended().success());
}

#[test]
fn after_a_handover_refusal_the_kennel_reaches_the_pick_once_it_runs() {
    let engine = scripted_engine();
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path());
    let handing_over = ScriptedDaemon::start(
        &engine,
        &home,
        &script("hello-refused-handing-over.json"),
        TOKEN,
    );
    let mut kennel = Following::start(&home, false, NEVER);
    let refused = kennel.next(1);
    assert!(handing_over.ended().success());

    let pick = ScriptedDaemon::start(
        &engine,
        &home,
        &script("hello-accepted-by-collie.json"),
        TOKEN,
    );

    assert_eq!(refused, [ConnectionChange::Refused(Refusal::HandOver)]);
    assert_eq!(kennel.next_but_no_daemon(), collie_0_4_2());
    drop(kennel);
    assert!(pick.ended().success());
}

#[test]
fn the_daemons_health_is_polled_and_reported() {
    let engine = scripted_engine();
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path());
    let daemon = ScriptedDaemon::start(
        &engine,
        &home,
        &script("daemon-health-draining-then-closed.json"),
        TOKEN,
    );

    let seen = Following::start(&home, false, Duration::from_millis(100)).next(3);

    assert_eq!(
        seen,
        [
            foxhound_0_4_1(),
            ConnectionChange::Health(DaemonHealth {
                live: true,
                ready: false,
                unready: vec![Unready::Draining],
            }),
            ConnectionChange::NoDaemon,
        ]
    );
    assert!(daemon.ended().success());
}

#[test]
fn a_runtime_file_written_while_no_daemon_runs_makes_the_client_look_again() {
    let folder = tempfile::tempdir().unwrap();
    let mut kennel = Following::start(&Home::new(folder.path()), false, NEVER);
    let before = kennel.next(1);

    // A runtime file in a per-major folder that did not exist when the
    // Client started, whose serving lock nobody holds.
    let major = dead_daemons_runtime_file(folder.path(), "0.1");
    File::create(major.join(DaemonFile::ServingLock.name())).unwrap();

    assert_eq!(before, [ConnectionChange::NoDaemon]);
    assert_eq!(kennel.next(1), [ConnectionChange::NoDaemon]);
}

#[test]
fn a_kennel_says_hello_as_the_kennel_surface_reads_the_daemons_product_and_subscribes() {
    let engine = scripted_engine();
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path());
    let daemon = ScriptedDaemon::start(
        &engine,
        &home,
        &script("hello-accepted-by-foxhound.json"),
        TOKEN,
    );

    let seen = first_reports(&home, 1);

    assert_eq!(seen, [foxhound_0_4_1()]);
    assert!(
        daemon.ended().success(),
        "the Daemon saw the hello and the subscription it expected"
    );
}

#[test]
fn the_subscriptions_resync_and_axes_reach_the_kennel_as_typed_events() {
    let engine = scripted_engine();
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path());
    let daemon = ScriptedDaemon::start(
        &engine,
        &home,
        &script("events-resync-then-axes.json"),
        TOKEN,
    );
    let mut kennel = Following::start(&home, false, NEVER);
    kennel.next(1);

    let Report::Events(batch) = kennel.next_report() else {
        panic!("a batch of events");
    };

    let (events, _applied) = batch.into_parts();
    let [DaemonEvent::Resync(resync), DaemonEvent::RunAxes(axes)] = events.as_slice() else {
        panic!("a resync, then a Run's axes: {events:?}");
    };
    assert_eq!(resync.runs[0].run_id, run_id("shop-crawl"));
    assert_eq!(
        (&axes.run_id, axes.lifecycle),
        (&run_id("shop-crawl"), Lifecycle::Failed)
    );
    assert_eq!(kennel.next(1), [ConnectionChange::NoDaemon]);
    assert!(daemon.ended().success());
}

#[test]
fn the_kennel_renews_half_its_credits_once_it_has_applied_the_events_they_took() {
    let engine = scripted_engine();
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path());
    let daemon = ScriptedDaemon::start(
        &engine,
        &home,
        &script("credits-renewed-as-events-are-applied.json"),
        TOKEN,
    );
    let mut kennel = Following::start(&home, false, NEVER);
    kennel.next(1);
    let mut sizes = Vec::new();

    for _ in 0..2 {
        let Report::Events(batch) = kennel.next_report() else {
            panic!("a batch of events");
        };
        sizes.push(batch.events.len());
        // Dropping the batch once its events are applied gives their
        // credits back.
        drop(batch);
    }

    assert_eq!(sizes, [31, 1]);
    assert_eq!(kennel.next(1), [ConnectionChange::NoDaemon]);
    assert!(
        daemon.ended().success(),
        "the Daemon saw one renewal of 32 credits"
    );
}

#[test]
fn asked_for_the_live_runs_rows_the_kennel_reads_the_running_runs_of_the_run_index() {
    let engine = scripted_engine();
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path());
    let daemon = ScriptedDaemon::start(&engine, &home, &script("live-runs-read.json"), TOKEN);
    let mut kennel = Following::start(&home, false, NEVER);
    kennel.next(1);

    kennel.wanted.send_modify(|wanted| wanted.live_runs.bump());

    let Report::LiveRuns(rows) = kennel.next_report() else {
        panic!("the live Runs' rows");
    };
    assert_eq!(rows[0].run_id, run_id("shop-crawl"));
    assert_eq!(kennel.next(1), [ConnectionChange::NoDaemon]);
    assert!(daemon.ended().success());
}

#[test]
fn a_runs_progress_is_followed_while_the_view_wants_it_and_its_read_cancelled_after() {
    let engine = scripted_engine();
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path());
    let daemon = ScriptedDaemon::start(
        &engine,
        &home,
        &script("progress-followed-then-cancelled.json"),
        TOKEN,
    );
    let wanted = Wanted {
        progress: BTreeSet::from([run_id("shop-crawl")]),
        ..Wanted::default()
    };
    let mut kennel = Following::wanting(&home, false, NEVER, wanted);
    kennel.next(1);
    let Report::Progress(progress) = kennel.next_report() else {
        panic!("the Run's progress");
    };

    kennel.wanted.send_modify(|wanted| wanted.progress.clear());

    assert_eq!(
        (&progress.run_id, progress.position),
        (&run_id("shop-crawl"), 5)
    );
    assert_eq!(kennel.next(1), [ConnectionChange::NoDaemon]);
    assert!(
        daemon.ended().success(),
        "the Daemon saw the read followed with after, then cancelled"
    );
}

#[test]
fn a_daemon_that_closes_the_connection_is_reported_gone() {
    let engine = scripted_engine();
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path());
    let _daemon = ScriptedDaemon::start(
        &engine,
        &home,
        &script("hello-accepted-then-closed.json"),
        TOKEN,
    );

    let seen = first_reports(&home, 2);

    assert!(
        matches!(seen[0], ConnectionChange::Connected(_)),
        "{seen:?}"
    );
    assert_eq!(seen[1], ConnectionChange::NoDaemon);
}

#[test]
fn a_daemon_of_another_protocol_version_is_reported_with_the_version_the_kennel_needs() {
    let engine = scripted_engine();
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path());
    let daemon = ScriptedDaemon::start(
        &engine,
        &home,
        &script("hello-refused-protocol-version-unsupported.json"),
        TOKEN,
    );

    let seen = first_reports(&home, 1);

    assert_eq!(
        seen,
        [ConnectionChange::Refused(Refusal::ProtocolVersion {
            engine: ProtocolVersion { major: 0, minor: 2 },
            needs: ProtocolVersion { major: 0, minor: 1 },
        })]
    );
    assert!(daemon.ended().success());
}

#[test]
fn an_empty_home_has_no_daemon() {
    let folder = tempfile::tempdir().unwrap();

    let seen = first_reports(&Home::new(folder.path()), 1);

    assert_eq!(seen, [ConnectionChange::NoDaemon]);
}

/// Writes a runtime file into `home`'s per-major folder `major`, naming a
/// socket nothing listens on, as a dead Daemon leaves it.
fn dead_daemons_runtime_file(home: &Path, major: &str) -> std::path::PathBuf {
    let folder = home.join(major);
    fs::create_dir_all(&folder).unwrap();
    let runtime = DaemonRuntimeFile {
        endpoint: DaemonEndpoint::Unix(folder.join(DaemonFile::Socket.name())),
        token: DaemonToken::new(TOKEN),
        version: ProductVersion::parse("0.1.0").unwrap(),
        pid: 1,
    };
    fs::write(
        folder.join(DaemonFile::RuntimeFile.name()),
        serde_json::to_vec(&runtime).unwrap(),
    )
    .unwrap();
    folder
}

#[test]
fn a_runtime_file_whose_serving_lock_nobody_holds_is_no_daemon() {
    let folder = tempfile::tempdir().unwrap();
    let major = dead_daemons_runtime_file(folder.path(), "0.1");
    File::create(major.join(DaemonFile::ServingLock.name())).unwrap();

    let seen = first_reports(&Home::new(folder.path()), 1);

    assert_eq!(seen, [ConnectionChange::NoDaemon]);
}

#[test]
fn a_held_serving_lock_beside_a_socket_nothing_listens_on_is_no_daemon() {
    let folder = tempfile::tempdir().unwrap();
    let major = dead_daemons_runtime_file(folder.path(), "0.1");
    let lock = File::create(major.join(DaemonFile::ServingLock.name())).unwrap();
    lock.try_lock().unwrap();

    let seen = first_reports(&Home::new(folder.path()), 1);

    assert_eq!(seen, [ConnectionChange::NoDaemon]);
}

fn dismiss() -> Call {
    Call::Dismiss(NeedsYouDismissParams {
        item: "consent_wall:news.example".to_owned(),
    })
}

#[test]
fn each_call_a_person_makes_is_sent_to_its_operation_and_its_answer_reported() {
    let engine = scripted_engine();
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path());
    let daemon = ScriptedDaemon::start(&engine, &home, &script("needs-you-actions.json"), TOKEN);
    let mut kennel = Following::start(&home, false, NEVER);
    let reached = kennel.next(1);
    let raise = Call::RaiseLimit(
        serde_json::from_value::<UsageRaiseParams>(serde_json::json!({
            "scope": "daemon",
            "scope_id": "0.4",
            "usage_kind": "page_loads",
            "period": {"every": "day", "time_zone": "Europe/Paris"},
            "amount": 1000,
        }))
        .unwrap(),
    );
    let allow = Call::AllowConsentDomain(NeedsYouAllowConsentDomainParams {
        domain: "news.example".to_owned(),
    });
    let deny = Call::DenyWallDomain(NeedsYouDenyWallDomainParams {
        domain: "shop.example".to_owned(),
        reason: "Denied by a person from the Kennel's menu".to_owned(),
    });
    let remove = Call::RemoveRefetchDomain(NeedsYouRemoveRefetchDomainParams {
        domain: "shop.example".to_owned(),
        instead_of_star: None,
    });
    let calls = [raise, allow, deny, remove, dismiss()];

    for call in &calls {
        kennel.call(call.clone());
    }
    let answers: Vec<(Call, Result<(), CallFailure>)> =
        (0..calls.len()).map(|_| kennel.next_answer()).collect();

    assert_eq!(reached, [foxhound_0_4_1()]);
    let [raise, allow, deny, remove, dismiss] = calls;
    assert_eq!(
        answers,
        [
            (raise, Ok(())),
            (
                allow,
                Err(CallFailure {
                    code: "setting_locked".to_owned(),
                    message: "An Operator policy locks consent.domains: ask its administrator."
                        .to_owned(),
                })
            ),
            (deny, Ok(())),
            (remove, Ok(())),
            (dismiss, Ok(())),
        ]
    );
    drop(kennel);
    assert!(
        daemon.ended().success(),
        "the Daemon saw each call, with its params, in order"
    );
}

#[test]
fn a_call_made_while_no_daemon_is_reached_is_not_sent_and_fails() {
    let folder = tempfile::tempdir().unwrap();
    let mut kennel = Following::start(&Home::new(folder.path()), false, NEVER);
    let before = kennel.next(1);

    kennel.call(dismiss());

    assert_eq!(before, [ConnectionChange::NoDaemon]);
    let (call, answer) = kennel.next_answer();
    assert_eq!(call, dismiss());
    assert_eq!(answer.unwrap_err().code, NO_DAEMON);
}

#[test]
fn a_call_whose_connection_closes_before_its_answer_fails() {
    let engine = scripted_engine();
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path());
    let daemon = ScriptedDaemon::start(
        &engine,
        &home,
        &script("call-unanswered-then-closed.json"),
        TOKEN,
    );
    let mut kennel = Following::start(&home, false, NEVER);
    let reached = kennel.next(1);

    kennel.call(dismiss());

    assert_eq!(reached, [foxhound_0_4_1()]);
    let (call, answer) = kennel.next_answer();
    assert_eq!(call, dismiss());
    assert_eq!(answer.unwrap_err().code, CONNECTION_LOST);
    assert!(daemon.ended().success());
}

#[test]
fn a_runs_controls_are_sent_to_their_operations_and_their_answers_reported() {
    let engine = scripted_engine();
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path());
    let daemon = ScriptedDaemon::start(
        &engine,
        &home,
        &script("calls-answered-and-refused.json"),
        TOKEN,
    );
    let mut kennel = Following::start(&home, false, NEVER);
    kennel.next(1);
    let pause = Call::Pause(RunParams {
        run_id: run_id("shop-crawl"),
    });
    let abort = Call::Abort(RunAbortParams {
        run_id: run_id("shop-crawl"),
        forwarded: false,
    });

    kennel.call(pause.clone());
    let paused = kennel.next_answer();
    kennel.call(abort.clone());
    let aborted = kennel.next_answer();

    assert_eq!(paused, (pause, Ok(())));
    assert_eq!(
        aborted,
        (
            abort,
            Err(CallFailure {
                code: "run_busy".to_owned(),
                message: "Another engine holds the Run's writer lock.".to_owned(),
            })
        )
    );
    assert_eq!(kennel.next(1), [ConnectionChange::NoDaemon]);
    assert!(daemon.ended().success(), "the Daemon saw both calls");
}

#[test]
fn the_details_windows_listing_report_and_usage_reads_follow_what_it_wants() {
    let engine = scripted_engine();
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path());
    let daemon = ScriptedDaemon::start(&engine, &home, &script("details-reads.json"), TOKEN);
    let mut kennel = Following::start(&home, false, NEVER);
    kennel.next(1);

    kennel.wanted.send_modify(|wanted| {
        wanted.listing = Some(Listing {
            generation: generation(1),
            params: RunListParams {
                text: Some("shop".to_owned()),
                ..RunListParams::default()
            },
        });
    });
    let listed = kennel.next_report();
    kennel.wanted.send_modify(|wanted| {
        wanted.usage = Some(UsageRead {
            run_id: run_id("shop-crawl"),
            generation: generation(1),
        });
        wanted.report = Some(run_id("shop-crawl"));
    });
    let usage = kennel.next_report();
    // A live Run's report comes at its end: no longer wanted, its read is
    // cancelled.
    kennel
        .wanted
        .send_modify(|wanted| wanted.report = Some(run_id("old-crawl")));
    let ended = kennel.next_report();
    kennel
        .wanted
        .send_modify(|wanted| wanted.report = Some(run_id("gone-crawl")));
    let interrupted = kennel.next_report();

    let Report::Listed { generation, rows } = listed else {
        panic!("the listing's rows, not {listed:?}");
    };
    assert_eq!((generation, rows.len()), (self::generation(1), 1));
    assert_eq!(rows[0].run_id, run_id("shop-crawl"));
    let Report::RunReport {
        run_id: ended_run,
        report: Ok(report),
    } = ended
    else {
        panic!("the ended Run's report, not {ended:?}");
    };
    assert_eq!(ended_run, run_id("old-crawl"));
    assert_eq!(report.lifecycle, Lifecycle::Finished);
    let Report::RunReport {
        run_id: interrupted_run,
        report: Err(code),
    } = interrupted
    else {
        panic!("the refused report read, not {interrupted:?}");
    };
    assert_eq!(
        (interrupted_run, code.as_str()),
        (run_id("gone-crawl"), "run_interrupted")
    );
    let Report::Usage {
        run_id: used_by,
        usage,
    } = usage
    else {
        panic!("the Run's Usage, not {usage:?}");
    };
    assert_eq!((used_by, usage.requests), (run_id("shop-crawl"), 12));
    assert_eq!(kennel.next(1), [ConnectionChange::NoDaemon]);
    assert!(
        daemon.ended().success(),
        "the Daemon saw each read the window wanted, and the live Run's cancelled"
    );
}

#[test]
fn the_details_windows_records_and_settings_reads_follow_what_it_wants() {
    let engine = scripted_engine();
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path());
    let daemon = ScriptedDaemon::start(
        &engine,
        &home,
        &script("details-records-and-settings.json"),
        TOKEN,
    );
    let query = |count: u64, sql: &str| Query {
        generation: generation(count),
        params: DatasetQueryParams {
            sql: sql.to_owned(),
            runs: vec![run_id("shop-crawl")],
            limit: Some(50),
        },
    };
    let first = "SELECT dataset, number FROM records('shop-crawl')";
    // Wanted as the Connection opens, the first query is sent before any
    // later change of what is wanted.
    let mut kennel = Following::wanting(
        &home,
        false,
        NEVER,
        Wanted {
            records: Some(query(1, first)),
            ..Wanted::default()
        },
    );
    kennel.next(1);

    // Another page wanted before the first answered: the first query is
    // cancelled.
    kennel.wanted.send_modify(|wanted| {
        wanted.records = Some(query(
            2,
            "SELECT dataset, number FROM records('shop-crawl') OFFSET 50",
        ));
    });
    let page = kennel.next_report();
    kennel
        .wanted
        .send_modify(|wanted| wanted.explain = Some(generation(1)));
    let explained = kennel.next_report();
    kennel
        .wanted
        .send_modify(|wanted| wanted.records = Some(query(3, first)));
    let refused = kennel.next_report();

    let Report::Queried {
        generation: of_page,
        result: Ok(page),
    } = page
    else {
        panic!("the second page's Records, not {page:?}");
    };
    assert_eq!(of_page, generation(2));
    assert_eq!((page.rows.len(), page.total), (1, 1));
    let Report::Explained {
        generation: of_explained,
        result: Ok(explained),
    } = explained
    else {
        panic!("the settings in force, not {explained:?}");
    };
    assert_eq!(of_explained, generation(1));
    assert_eq!(explained.settings[0].key, "timeout.navigation");
    let Report::Queried {
        generation: of_refused,
        result: Err(failure),
    } = refused
    else {
        panic!("the refused query, not {refused:?}");
    };
    assert_eq!(of_refused, generation(3));
    assert_eq!(failure.code, "query_invalid");
    assert_eq!(kennel.next(1), [ConnectionChange::NoDaemon]);
    assert!(
        daemon.ended().success(),
        "the Daemon saw each query and the superseded one cancelled"
    );
}

#[test]
fn the_governors_readings_are_subscribed_to_only_while_wanted() {
    let engine = scripted_engine();
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path());
    let daemon = ScriptedDaemon::start(
        &engine,
        &home,
        &script("system-info-while-wanted.json"),
        TOKEN,
    );
    let mut kennel = Following::start(&home, false, NEVER);
    kennel.next(1);
    let resync = kennel.next_report();
    assert!(
        matches!(&resync, Report::Events(batch) if matches!(batch.events[..], [DaemonEvent::Resync(_)])),
        "the subscription starts with a resync, not {resync:?}"
    );
    drop(resync);

    kennel
        .wanted
        .send_modify(|wanted| wanted.system_info = true);
    // The cancelled subscription's batch is not reported: the reading is
    // the next report.
    let reading = kennel.next_report();
    kennel
        .wanted
        .send_modify(|wanted| wanted.system_info = false);

    let Report::SystemInfo(reading) = reading else {
        panic!("the governor's reading, not {reading:?}");
    };
    assert_eq!((reading.cpu.busy, reading.concurrency.http.in_use), (35, 9));
    assert_eq!(kennel.next(1), [ConnectionChange::NoDaemon]);
    assert!(
        daemon.ended().success(),
        "the Daemon saw the subscription taken again with the readings, then without"
    );
}

#[test]
fn add_seeds_streams_the_seeds_within_the_calls_credits_and_reports_its_counts() {
    let engine = scripted_engine();
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path());
    let daemon = ScriptedDaemon::start(&engine, &home, &script("add-seeds-streamed.json"), TOKEN);
    let mut kennel = Following::start(&home, false, NEVER);
    kennel.next(1);
    let seed = |url: &str| {
        Seed::Request(RequestSeed {
            url: url.to_owned(),
            label: "detail".to_owned(),
            payload: None,
            priority: 0,
            forefront: false,
            method: HttpMethod::default(),
            headers: std::collections::BTreeMap::new(),
            secret_headers: std::collections::BTreeMap::new(),
            body: None,
            key: None,
        })
    };
    let call = Call::AddSeeds(SeedsToAdd {
        run_id: run_id("shop-crawl"),
        seeds: vec![
            seed("https://shop.example/a"),
            seed("https://shop.example/b"),
            seed("not a url"),
        ],
    });

    kennel.call(call.clone());
    let counts = kennel.next_report();
    let answer = kennel.next_answer();

    let Report::SeedsAdded { run_id: to, added } = counts else {
        panic!("the seeds' counts, not {counts:?}");
    };
    assert_eq!(to, run_id("shop-crawl"));
    assert_eq!(
        added,
        SeedsAdded {
            added: 1,
            not_added: [("duplicate".to_owned(), 1), ("invalid_url".to_owned(), 1)]
                .into_iter()
                .collect(),
        }
    );
    assert_eq!(answer, (call, Ok(())));
    assert_eq!(kennel.next(1), [ConnectionChange::NoDaemon]);
    assert!(
        daemon.ended().success(),
        "the Daemon saw the seeds in batches within its credits, the last marked end"
    );
}
