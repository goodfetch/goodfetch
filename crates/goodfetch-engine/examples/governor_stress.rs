//! On-demand real-PID Resource governor control-loop stress benchmark
//! (Spec #4662 / ticket #4701).
//!
//! Drives [`Governor`] against [`System::os`] and [`Clock::system`] with real
//! OS child processes (self-reexec worker PIDs that touch real anonymous memory
//! pages) registered through [`RunShare::browser`] and
//! [`Governor::register_plugin`]. Exercises all three control-loop phases:
//! 1. `baseline`: live OS sampling at `GovernorLevel::Normal` at ceiling.
//! 2. `pressure`: spawning real memory-allocating child PIDs to drive real
//!    kernel PSS/footprint past `governor.pressure` and `governor.critical`,
//!    verifying multiplicative halving and admission throttling.
//! 3. `recovery`: reaping child PIDs and holding admissions at target so the
//!    controller performs additive increase back toward ceiling.
//!
//! Kept as an `[[example]]` rather than a `[[bench]]` so `xtask perf` never
//! spawns real-PID stress loops under Valgrind and fast PR merge gates remain
//! unaffected.
#![expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::disallowed_methods,
    clippy::print_stdout,
    reason = "on-demand real-PID governor benchmark spawns real child processes, measures wall-clock control loop latency, and prints JSON summary to stdout (ADR 0071)"
)]

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::governor::{Governor, System};
use goodfetch_engine::home::Home;
use goodfetch_engine::settings::{Settings, SettingsFiles};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::governor::{GovernorLevel, WorkKind};
use serde_json::{Value, json};

const MIB: u64 = 1 << 20;
const HTTP_FLOOR: u32 = 2;
const HTTP_CEILING: u32 = 32;
const PAGE_FLOOR: u32 = 1;
const PAGE_CEILING: u32 = 8;

struct Config {
    cycles: usize,
    workers: usize,
    worker_mib: u64,
    sample_interval_ms: u64,
    worker_alloc_mib: Option<u64>,
}

fn parse_args() -> Config {
    let mut cycles = 3;
    let mut workers = 2;
    let mut worker_mib = 32;
    let mut sample_interval_ms = 50;
    let mut worker_alloc_mib = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--worker-alloc-mib" => {
                let raw = args
                    .next()
                    .expect("--worker-alloc-mib requires an integer MiB count");
                worker_alloc_mib = Some(
                    raw.parse()
                        .expect("--worker-alloc-mib must be a positive integer"),
                );
            }
            "--smoke" => {
                cycles = 1;
                workers = 2;
                worker_mib = 24;
                sample_interval_ms = 50;
            }
            "--cycles" => {
                let raw = args.next().expect("--cycles requires an integer value");
                cycles = raw.parse().expect("--cycles must be a positive integer");
            }
            "--workers" => {
                let raw = args.next().expect("--workers requires an integer value");
                workers = raw.parse().expect("--workers must be a positive integer");
            }
            "--worker-mib" => {
                let raw = args.next().expect("--worker-mib requires an integer value");
                worker_mib = raw
                    .parse()
                    .expect("--worker-mib must be a positive integer");
            }
            "--sample-interval-ms" => {
                let raw = args
                    .next()
                    .expect("--sample-interval-ms requires an integer value");
                sample_interval_ms = raw
                    .parse()
                    .expect("--sample-interval-ms must be a positive integer");
            }
            other => panic!("unknown argument: {other}"),
        }
    }
    assert!(cycles > 0, "--cycles must be > 0");
    assert!(workers > 0, "--workers must be > 0");
    assert!(worker_mib > 0, "--worker-mib must be > 0");
    assert!(
        sample_interval_ms >= 20,
        "--sample-interval-ms must be >= 20"
    );
    Config {
        cycles,
        workers,
        worker_mib,
        sample_interval_ms,
        worker_alloc_mib,
    }
}

/// Self-reexec child worker mode: allocates `mib` MiB of real resident
/// anonymous pages (touching every 4 KiB page with non-zero bytes so the kernel
/// backs every page with real PSS), prints `READY`, and blocks until stdin EOF.
fn run_worker(mib: u64) {
    let bytes = usize::try_from(mib * MIB).expect("invariant: worker allocation fits in usize");
    let mut memory = vec![0_u8; bytes];
    for (idx, chunk) in memory.chunks_mut(4096).enumerate() {
        chunk[0] = ((idx & 0xFF) as u8) | 1;
    }
    std::hint::black_box(&memory);
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "READY").expect("invariant: worker writes READY");
    stdout.flush().expect("invariant: worker flushes stdout");
    let mut drain = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut drain);
    std::hint::black_box(memory);
}

struct MemoryWorker {
    child: Child,
    pid: u32,
}

impl MemoryWorker {
    fn spawn(exe: &Path, mib: u64) -> Self {
        let mut child = Command::new(exe)
            .args(["--worker-alloc-mib", &mib.to_string()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("invariant: real-PID memory worker spawns");
        let pid = child.id();
        let stdout = child
            .stdout
            .take()
            .expect("invariant: worker stdout is piped");
        let mut line = String::new();
        BufReader::new(stdout)
            .read_line(&mut line)
            .expect("invariant: worker reports READY");
        assert_eq!(
            line.trim(),
            "READY",
            "worker pid {pid} failed to become READY"
        );
        Self { child, pid }
    }

    fn stop(mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

impl Drop for MemoryWorker {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn write_config(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().expect("invariant: config file has parent"))
        .expect("invariant: temp folder writable");
    std::fs::write(path, text).expect("invariant: config file writable");
}

fn quantile_ms(sorted: &[f64], numerator: usize, denominator: usize) -> f64 {
    let last = sorted.len().saturating_sub(1);
    sorted[(last * numerator) / denominator]
}

fn summarize_ms(mut samples: Vec<f64>) -> Value {
    if samples.is_empty() {
        return json!({
            "samples": 0,
            "min_ms": Value::Null,
            "p50_ms": Value::Null,
            "p95_ms": Value::Null,
            "p99_ms": Value::Null,
            "max_ms": Value::Null,
            "mean_ms": Value::Null,
        });
    }
    samples.sort_by(f64::total_cmp);
    let count = samples.len();
    let total: f64 = samples.iter().copied().sum();
    json!({
        "samples": count,
        "min_ms": samples[0],
        "p50_ms": quantile_ms(&samples, 50, 100),
        "p95_ms": quantile_ms(&samples, 95, 100),
        "p99_ms": quantile_ms(&samples, 99, 100),
        "max_ms": samples[count - 1],
        "mean_ms": total / (count as f64),
    })
}

async fn measure_baseline_used(home: &Path, version: &ProductVersion) -> u64 {
    let files = SettingsFiles::of(&Home::new(home.join("probe")), version);
    write_config(
        files.user_configuration(),
        "version = \"0.1\"\n\n[settings]\ngovernor.sample_interval = 50\ngovernor.host_memory = false\n",
    );
    let owner = TaskOwner::root(BlockingPolicy::Threads);
    let settings = Settings::new(files, Product::Collie, owner.child());
    let governor = Governor::start(
        System::os(),
        settings,
        Clock::system(),
        &owner,
        CountedWork::default(),
    );
    let mut rx = governor.system_info();
    let info = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            rx.changed()
                .await
                .expect("invariant: probe governor emits sample");
            if let Some(sample) = rx.borrow_and_update().clone() {
                return sample;
            }
        }
    })
    .await
    .expect("probe governor timed out");
    owner.stop().await;
    info.memory.used
}

struct StressStats {
    sample_intervals_ms: Vec<f64>,
    pressure_detect_ms: Vec<f64>,
    recovery_ms: Vec<f64>,
    total_samples: u64,
    peak_used_bytes: u64,
    peak_browsers_bytes: u64,
    min_http_target: u32,
    max_recovered_http_target: u32,
    last_sample_at: Instant,
}

async fn run_pressure_phase(
    info_rx: &mut tokio::sync::watch::Receiver<Option<goodfetch_protocol::governor::SystemInfo>>,
    share: &goodfetch_engine::governor::RunShare,
    allowance_bytes: u64,
    stats: &mut StressStats,
) -> u32 {
    let t_pressure = Instant::now();
    let mut saw_pressure = false;
    let mut throttled_target = HTTP_CEILING;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        info_rx
            .changed()
            .await
            .expect("invariant: governor continues sampling under pressure");
        let now = Instant::now();
        stats
            .sample_intervals_ms
            .push((now - stats.last_sample_at).as_secs_f64() * 1_000.0);
        stats.last_sample_at = now;
        stats.total_samples += 1;

        let Some(sample) = info_rx.borrow_and_update().clone() else {
            continue;
        };
        stats.peak_used_bytes = stats.peak_used_bytes.max(sample.memory.used);
        stats.peak_browsers_bytes = stats.peak_browsers_bytes.max(sample.memory.browsers);
        stats.min_http_target = stats.min_http_target.min(sample.concurrency.http.target);
        throttled_target = sample.concurrency.http.target;

        if matches!(
            sample.level,
            GovernorLevel::Pressure | GovernorLevel::Critical
        ) && sample.concurrency.http.target <= HTTP_CEILING / 2
        {
            if !saw_pressure {
                stats
                    .pressure_detect_ms
                    .push(t_pressure.elapsed().as_secs_f64() * 1_000.0);
                saw_pressure = true;
            }
            let mut held = Vec::new();
            while let Some(permit) = share.try_admit(WorkKind::Http) {
                held.push(permit);
            }
            assert!(
                held.len() <= usize::try_from(HTTP_FLOOR).unwrap_or(usize::MAX),
                "under memory pressure admissions ({}) must not exceed floor ({HTTP_FLOOR})",
                held.len()
            );
            drop(held);
            if sample.concurrency.http.target <= HTTP_FLOOR * 2 {
                break;
            }
        }
    }
    assert!(
        saw_pressure,
        "governor failed to enter Pressure/Critical under real-PID load (peak_used={}, allowance={allowance_bytes})",
        stats.peak_used_bytes
    );
    throttled_target
}

async fn run_recovery_phase(
    info_rx: &mut tokio::sync::watch::Receiver<Option<goodfetch_protocol::governor::SystemInfo>>,
    share: &goodfetch_engine::governor::RunShare,
    throttled_target: u32,
    stats: &mut StressStats,
) {
    let t_recovery = Instant::now();
    let mut recovered_target = throttled_target;
    let mut recorded_recovery = false;
    let mut partial_recovery_ms: Option<f64> = None;
    let recovery_deadline = Instant::now() + Duration::from_secs(10);
    let mut permits = Vec::new();
    while Instant::now() < recovery_deadline {
        while let Some(permit) = share.try_admit(WorkKind::Http) {
            permits.push(permit);
        }
        info_rx
            .changed()
            .await
            .expect("invariant: governor continues sampling during recovery");
        let now = Instant::now();
        stats
            .sample_intervals_ms
            .push((now - stats.last_sample_at).as_secs_f64() * 1_000.0);
        stats.last_sample_at = now;
        stats.total_samples += 1;

        let Some(sample) = info_rx.borrow_and_update().clone() else {
            continue;
        };
        recovered_target = sample.concurrency.http.target;
        if sample.level == GovernorLevel::Normal && recovered_target > throttled_target {
            stats.max_recovered_http_target = stats.max_recovered_http_target.max(recovered_target);
            partial_recovery_ms = Some(t_recovery.elapsed().as_secs_f64() * 1_000.0);
            if recovered_target >= (throttled_target + 4).min(HTTP_CEILING) {
                stats
                    .recovery_ms
                    .push(t_recovery.elapsed().as_secs_f64() * 1_000.0);
                recorded_recovery = true;
                break;
            }
        }
    }
    drop(permits);
    if !recorded_recovery && let Some(elapsed_ms) = partial_recovery_ms {
        stats.recovery_ms.push(elapsed_ms);
    }
    assert!(
        recovered_target > throttled_target,
        "governor failed to recover target via additive increase (throttled={throttled_target}, recovered={recovered_target})"
    );
}

async fn wait_first_sample(
    info_rx: &mut tokio::sync::watch::Receiver<Option<goodfetch_protocol::governor::SystemInfo>>,
) -> goodfetch_protocol::governor::SystemInfo {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            info_rx
                .changed()
                .await
                .expect("invariant: governor emits first sample");
            if let Some(sample) = info_rx.borrow_and_update().clone() {
                return sample;
            }
        }
    })
    .await
    .expect("governor timed out on first sample")
}

fn read_e4_counts(work: &CountedWork) -> [u64; 4] {
    [
        work.read(Row::GovernorConfigurationReads),
        work.read(Row::GovernorMeminfoOpens),
        work.read(Row::GovernorStaticOpens),
        work.read(Row::GovernorProcessReads),
    ]
}

fn build_report(
    config: &Config,
    baseline_used: u64,
    allowance_bytes: u64,
    stats: StressStats,
    delta_counts: [u64; 4],
) -> Value {
    json!({
        "benchmark": "governor-stress",
        "cycles": config.cycles,
        "workers_per_cycle": config.workers,
        "worker_alloc_mib": config.worker_mib,
        "sample_interval_ms": config.sample_interval_ms,
        "baseline_used_bytes": baseline_used,
        "allowance_bytes": allowance_bytes,
        "peak_used_bytes": stats.peak_used_bytes,
        "peak_browsers_bytes": stats.peak_browsers_bytes,
        "total_samples": stats.total_samples,
        "min_http_target": stats.min_http_target,
        "max_recovered_http_target": stats.max_recovered_http_target,
        "e4_counted_work_delta": {
            "configuration_reads": delta_counts[0],
            "meminfo_opens": delta_counts[1],
            "static_opens": delta_counts[2],
            "process_reads": delta_counts[3],
        },
        "sample_interval_observed": summarize_ms(stats.sample_intervals_ms),
        "pressure_detection": summarize_ms(stats.pressure_detect_ms),
        "additive_recovery": summarize_ms(stats.recovery_ms),
    })
}

async fn run_stress_benchmark(config: &Config, exe: &Path) -> Value {
    let temp = tempfile::tempdir().expect("invariant: OS provides temp directory");
    let version = ProductVersion::parse("0.0.0").expect("invariant: valid semver");
    let baseline_used = measure_baseline_used(temp.path(), &version).await;

    let worker_total_bytes = u64::try_from(config.workers).unwrap_or(1) * config.worker_mib * MIB;
    let allowance_bytes = baseline_used + (worker_total_bytes / 2).max(8 * MIB);

    let files = SettingsFiles::of(&Home::new(temp.path().join("home")), &version);
    write_config(
        files.user_configuration(),
        &format!(
            "version = \"0.1\"\n\n[settings]\n\
             governor.sample_interval = {}\n\
             governor.memory_allowance = {allowance_bytes}\n\
             governor.pressure = 65\n\
             governor.critical = 85\n\
             governor.host_memory = false\n\
             governor.http.floor = {HTTP_FLOOR}\n\
             governor.http.ceiling = {HTTP_CEILING}\n\
             governor.browser_page.floor = {PAGE_FLOOR}\n\
             governor.browser_page.ceiling = {PAGE_CEILING}\n",
            config.sample_interval_ms
        ),
    );

    let owner = TaskOwner::root(BlockingPolicy::Threads);
    let settings = Settings::new(files, Product::Collie, owner.child());
    let work = CountedWork::default();
    let governor = Governor::start(
        System::os(),
        settings,
        Clock::system(),
        &owner,
        work.clone(),
    );
    let share = governor.join(100);
    let mut info_rx = governor.system_info();

    let initial = wait_first_sample(&mut info_rx).await;
    assert_eq!(
        initial.level,
        GovernorLevel::Normal,
        "baseline must start Normal (used={}, allowance={allowance_bytes})",
        initial.memory.used
    );
    let initial_counts = read_e4_counts(&work);

    let mut stats = StressStats {
        sample_intervals_ms: Vec::new(),
        pressure_detect_ms: Vec::with_capacity(config.cycles),
        recovery_ms: Vec::with_capacity(config.cycles),
        total_samples: 0,
        peak_used_bytes: initial.memory.used,
        peak_browsers_bytes: initial.memory.browsers,
        min_http_target: initial.concurrency.http.target,
        max_recovered_http_target: 0,
        last_sample_at: Instant::now(),
    };

    for _cycle in 0..config.cycles {
        let mut workers = Vec::with_capacity(config.workers);
        let mut browser_handles = Vec::new();
        let mut plugin_handles = Vec::new();
        for idx in 0..config.workers {
            let worker = MemoryWorker::spawn(exe, config.worker_mib);
            if idx % 2 == 0 {
                browser_handles.push(share.browser(worker.pid));
            } else {
                plugin_handles.push(governor.register_plugin(worker.pid));
            }
            workers.push(worker);
        }

        let throttled = run_pressure_phase(&mut info_rx, &share, allowance_bytes, &mut stats).await;
        drop(browser_handles);
        drop(plugin_handles);
        for worker in workers {
            worker.stop();
        }
        run_recovery_phase(&mut info_rx, &share, throttled, &mut stats).await;
    }

    let final_counts = read_e4_counts(&work);
    let delta_counts = [
        final_counts[0] - initial_counts[0],
        final_counts[1] - initial_counts[1],
        final_counts[2] - initial_counts[2],
        final_counts[3] - initial_counts[3],
    ];
    owner.stop().await;
    build_report(config, baseline_used, allowance_bytes, stats, delta_counts)
}

fn main() {
    let config = parse_args();
    if let Some(mib) = config.worker_alloc_mib {
        run_worker(mib);
        return;
    }

    let exe = std::env::current_exe().expect("invariant: current_exe resolves");
    let runtime = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("invariant: governor-stress runtime builds");

    let report = runtime.block_on(run_stress_benchmark(&config, &exe));

    println!(
        "{}",
        serde_json::to_string_pretty(&report).expect("invariant: JSON report serializes")
    );
}
