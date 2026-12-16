//! The Resource governor's sampling loop through `Governor`'s public interface
//! (ADR 0040): verifying how `Sampler` computes CPU and Tokio worker shares on
//! paused test clocks and on the OS clock.
#![expect(
    clippy::disallowed_methods,
    reason = "unit tests write stand-in /proc files and construct paused test Clocks (ADR 0059)"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use goodfetch_counted_work::CountedWork;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::governor::{GovernorLevel, PressureSource, SystemInfo};
use goodfetch_test_support::TestEnv;
use rstest::rstest;
use tempfile::TempDir;
use tokio::sync::watch;

use super::{Governor, System};
use crate::clock::{Clock, WallClockControl};
use crate::home::Home;
use crate::settings::{Settings, SettingsFiles};
use crate::tasks::{BlockingPolicy, TaskOwner};

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

/// A minimal stand-in `/proc` whose engine has ample memory headroom (100 MiB
/// of a 256 MiB cgroup limit) and zero CPU ticks so only Tokio worker load can
/// trip pressure unless the test updates `self/stat`.
struct ProcFixture {
    folder: TempDir,
}

impl ProcFixture {
    fn new() -> Self {
        let fixture = Self {
            folder: TempDir::new().unwrap(),
        };
        let cgroup = fixture.cgroup();
        fixture.write_proc(
            "meminfo",
            &format!(
                "MemTotal: {} kB\nMemAvailable: {} kB\n",
                8 * GIB / 1024,
                6 * GIB / 1024
            ),
        );
        fixture.write_proc(
            "pressure/memory",
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        );
        fixture.write_proc(
            "self/smaps_rollup",
            &format!(
                "Rss: {} kB\nPss: {} kB\n",
                200 * MIB / 1024,
                100 * MIB / 1024
            ),
        );
        fixture.write_proc("self/stat", "1 (engine) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0\n");
        fixture.write_proc("self/cgroup", "0::/pod.scope\n");
        fixture.write_proc(
            "self/mountinfo",
            &format!(
                "48 22 0:30 / {} rw,relatime - cgroup2 cgroup2 rw\n",
                cgroup.display()
            ),
        );
        write_file(&cgroup.join("memory.max"), "max\n");
        write_file(
            &cgroup.join("pod.scope/memory.max"),
            &format!("{}\n", 256 * MIB),
        );
        fixture
    }

    fn cgroup(&self) -> PathBuf {
        self.folder.path().join("cgroup")
    }

    fn proc_dir(&self) -> PathBuf {
        self.folder.path().join("proc")
    }

    fn write_proc(&self, relative: &str, text: &str) {
        write_file(&self.proc_dir().join(relative), text);
    }

    fn write_cgroup(&self, relative: &str, text: &str) {
        write_file(&self.cgroup().join(relative), text);
    }
}

fn write_file(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

async fn next_sample(rx: &mut watch::Receiver<Option<SystemInfo>>) -> SystemInfo {
    rx.changed().await.unwrap();
    rx.borrow_and_update()
        .clone()
        .expect("invariant: governor sends populated samples")
}

#[derive(Clone, Copy)]
enum PausedClockKind {
    Paused,
    PausedWithJump,
}

/// On a paused `Clock`, real wall-clock worker busy time accumulated between
/// samples must not be divided by virtual elapsed time to trip Tokio pressure
/// or halve concurrency targets.
#[rstest]
#[case::paused(PausedClockKind::Paused)]
#[case::paused_with_jump(PausedClockKind::PausedWithJump)]
fn a_paused_clock_never_trips_tokio_pressure_from_wall_worker_busy_time(
    #[case] kind: PausedClockKind,
) {
    let env = TestEnv::new();
    env.user_configuration("governor.sample_interval = 1\ngovernor.host_memory = false\n");
    let proc = ProcFixture::new();

    let (virtual_elapsed_during_busy_work, busy_delta, second) = goodfetch_test_support::runtime()
        .block_on(async {
            let owner = TaskOwner::root(BlockingPolicy::Inline);
            let version = ProductVersion::parse("0.0.0").unwrap();
            let settings = Settings::new(
                SettingsFiles::of(&Home::new(env.home().to_owned()), &version),
                Product::Collie,
                owner.child(),
            );
            let control = WallClockControl::new();
            let clock = match kind {
                PausedClockKind::Paused => Clock::paused(SystemTime::UNIX_EPOCH),
                PausedClockKind::PausedWithJump => {
                    Clock::paused_with_jump(SystemTime::UNIX_EPOCH, &control)
                }
            };
            let governor = Governor::start(
                System::linux_files(proc.proc_dir()),
                settings,
                clock,
                &owner,
                CountedWork::default(),
            );
            let mut info = governor.system_info();
            let _first = next_sample(&mut info).await;

            // Burn >5x the 1 ms virtual sample interval in real wall-clock
            // worker busy time without advancing virtual time: yielding lets
            // Tokio's current_thread scheduler submit worker_total_busy_duration
            // without entering idle timer auto-advance.
            let before_virtual = clock.now();
            let metrics = tokio::runtime::Handle::current().metrics();
            let before_busy = metrics.worker_total_busy_duration(0);
            let required_busy = Duration::from_millis(5);
            let mut acc = 0_u64;
            while metrics
                .worker_total_busy_duration(0)
                .saturating_sub(before_busy)
                < required_busy
            {
                for step in 0..10_000_u64 {
                    acc = acc.wrapping_add(std::hint::black_box(step));
                }
                tokio::task::yield_now().await;
            }
            let _ = std::hint::black_box(acc);
            let virtual_elapsed_during_busy_work = clock.now().duration_since(before_virtual);
            let busy_delta = metrics
                .worker_total_busy_duration(0)
                .saturating_sub(before_busy);

            let second = next_sample(&mut info).await;
            owner.stop().await;
            (virtual_elapsed_during_busy_work, busy_delta, second)
        });

    assert_eq!(virtual_elapsed_during_busy_work, Duration::ZERO);
    assert!(
        busy_delta >= Duration::from_millis(5),
        "expected wall worker busy time >= 5 ms, observed {busy_delta:?}"
    );
    assert_eq!(
        (
            second.cpu.tokio_busy,
            second.level,
            second.pressure_source,
            second.concurrency.http.target,
            second.concurrency.browser_page.target,
            second.concurrency.model_call.target,
        ),
        (0, GovernorLevel::Normal, None, 200, 32, 16)
    );
}

/// Skipping real-wall Tokio worker sampling on a paused `Clock` keeps
/// deterministic CPU-share readings from stand-in `/proc/self/stat` intact.
#[test]
fn a_paused_clock_still_measures_cpu_busy_from_stand_in_proc_stat() {
    let env = TestEnv::new();
    env.user_configuration("governor.sample_interval = 250\ngovernor.host_memory = false\n");
    let proc = ProcFixture::new();
    // Cap CPU quota to 1 core so 25 ticks (250 ms at USER_HZ = 100) over a
    // 250 ms virtual interval yields 100 % CPU busy on any host.
    proc.write_cgroup("pod.scope/cpu.max", "100000 100000\n");

    let second = goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let version = ProductVersion::parse("0.0.0").unwrap();
        let settings = Settings::new(
            SettingsFiles::of(&Home::new(env.home().to_owned()), &version),
            Product::Collie,
            owner.child(),
        );
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let governor = Governor::start(
            System::linux_files(proc.proc_dir()),
            settings,
            clock,
            &owner,
            CountedWork::default(),
        );
        let mut info = governor.system_info();
        let _first = next_sample(&mut info).await;
        proc.write_proc("self/stat", "1 (engine) S 1 1 1 0 -1 0 0 0 0 0 25 0 0 0\n");
        let second = next_sample(&mut info).await;
        owner.stop().await;
        second
    });

    assert_eq!(
        (
            second.cpu.parallelism,
            second.cpu.busy,
            second.cpu.tokio_busy,
            second.level,
            second.pressure_source,
            second.concurrency.http.target,
            second.concurrency.browser_page.target,
            second.concurrency.model_call.target,
        ),
        (
            1,
            100,
            0,
            GovernorLevel::Pressure,
            Some(PressureSource::Cpu),
            100,
            16,
            8
        )
    );
}

/// On the production `Clock::system()`, `Sampler` continues to sample real
/// Tokio worker busy share against real monotonic elapsed time.
#[test]
fn a_system_clock_still_samples_tokio_worker_busy_share() {
    let env = TestEnv::new();
    env.user_configuration("governor.sample_interval = 1\ngovernor.host_memory = false\n");
    let proc = ProcFixture::new();

    let second = goodfetch_test_support::real_time_runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let version = ProductVersion::parse("0.0.0").unwrap();
        let settings = Settings::new(
            SettingsFiles::of(&Home::new(env.home().to_owned()), &version),
            Product::Collie,
            owner.child(),
        );
        let clock = Clock::system();
        let governor = Governor::start(
            System::linux_files(proc.proc_dir()),
            settings,
            clock,
            &owner,
            CountedWork::default(),
        );
        let mut info = governor.system_info();
        let _first = next_sample(&mut info).await;

        // Keep the single worker thread continuously busy inside one poll past
        // the 1 ms sample interval (and past Windows' 15.6 ms timer tick) so
        // real worker_total_busy_duration tracks real elapsed time closely.
        let until = clock.now() + Duration::from_millis(20);
        let mut acc = 0_u64;
        while clock.now() < until {
            for step in 0..10_000_u64 {
                acc = acc.wrapping_add(std::hint::black_box(step));
            }
        }
        let _ = std::hint::black_box(acc);

        let second = next_sample(&mut info).await;
        owner.stop().await;
        second
    });

    assert!(
        second.cpu.tokio_busy > 0,
        "expected non-zero tokio_busy on Clock::system(), got {second:?}"
    );
}
