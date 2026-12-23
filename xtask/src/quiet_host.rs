//! Shared unified quiet-share host lock and calm-host probe used by `xtask
//! targets startup`, `xtask rss measure`, and `xtask pgo validate` (#4446).
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous: host lock and calm-host probes use blocking std::fs, std::env, std::process::Command, and std::time::Instant (STYLE.md)"
)]

use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, bail};

use crate::output;

/// Default filename for the exclusive host benchmark lock, shared with
/// `goodfetch-bench` and `ci/gate-host.sh` (#4152, #4446).
pub(crate) const DEFAULT_LOCK_FILE: &str = "goodfetch-bench-host.lock";

/// Environment variable overriding the shared quiet-share host lock path.
pub(crate) const QUIET_SHARE_LOCK_ENV: &str = "GOODFETCH_QUIET_SHARE_LOCK";

/// Environment variable set by an outer launcher that already holds the
/// shared quiet-share host lock.
pub(crate) const QUIET_SHARE_LOCK_HELD_ENV: &str = "GOODFETCH_QUIET_SHARE_LOCK_HELD";

/// Caller options for acquiring the unified quiet-share host lock and running
/// the calm-host probe before timed or resident-memory measurements (#4446).
#[derive(Clone, Debug, Default)]
pub(crate) struct QuietHostOptions {
    /// Explicit non-publishable dev override (`--allow-dev-slot`): still
    /// acquires the exclusive host lock, but warns instead of aborting when
    /// the host calm probe reports ambient load.
    pub(crate) allow_dev_slot: bool,
    /// Optional explicit lock file override (takes precedence over
    /// `GOODFETCH_QUIET_SHARE_LOCK` and `<git-common-dir>`).
    pub(crate) lock_path: Option<PathBuf>,
}

/// RAII guard for the OS-backed exclusive host lock.
///
/// Drops immediately on exit, error, or panic so no stale lock persists.
#[derive(Debug)]
pub(crate) struct HostLockGuard {
    held: Option<HeldLock>,
}

#[derive(Debug)]
struct HeldLock {
    file: File,
    holder_path: PathBuf,
}

impl Drop for HostLockGuard {
    fn drop(&mut self) {
        if let Some(held) = self.held.take() {
            let _ = std::fs::remove_file(&held.holder_path);
            let _ = held.file.unlock();
        }
    }
}

impl HostLockGuard {
    fn inherited() -> Self {
        Self { held: None }
    }

    /// Acquires an OS-backed non-blocking exclusive host lock at `path`,
    /// failing closed with companion `.holder` metadata when already held.
    pub(crate) fn acquire(path: &Path, owner_label: &str) -> Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating host lock directory `{}`", parent.display()))?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .with_context(|| format!("opening host lock file `{}`", path.display()))?;
        let holder_path = holder_metadata_path(path);
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                let holder = read_holder_info(&holder_path);
                bail!(
                    "exclusive host lock at `{}` is already held ({holder})",
                    path.display()
                );
            }
            Err(TryLockError::Error(source)) => {
                return Err(source).with_context(|| {
                    format!("acquiring exclusive host lock `{}`", path.display())
                });
            }
        }
        let metadata = format!("pid={} owner={owner_label}\n", std::process::id());
        if let Err(source) = std::fs::write(&holder_path, metadata.as_bytes()) {
            let _ = file.unlock();
            return Err(source).with_context(|| {
                format!(
                    "recording lock holder metadata in `{}`",
                    holder_path.display()
                )
            });
        }
        Ok(Self {
            held: Some(HeldLock { file, holder_path }),
        })
    }
}

/// Resolves the unified quiet-share host lock path matching `goodfetch-bench`
/// and `ci/gate-host.sh`:
/// 1. Explicit `explicit` path if provided and non-empty;
/// 2. `GOODFETCH_QUIET_SHARE_LOCK` if set and non-empty;
/// 3. `<git-common-dir>/goodfetch-bench-host.lock` inside a Git repository;
/// 4. `<fallback_dir>/goodfetch-bench-host.lock` outside a Git repository.
pub(crate) fn resolve_lock_path(
    explicit: Option<&Path>,
    env_override: Option<&OsStr>,
    git_common_dir: Option<&Path>,
    fallback_dir: &Path,
) -> PathBuf {
    if let Some(path) = explicit
        && !path.as_os_str().is_empty()
    {
        return path.to_path_buf();
    }
    if let Some(raw) = env_override
        && !raw.is_empty()
        && !raw.to_string_lossy().trim().is_empty()
    {
        return PathBuf::from(raw);
    }
    if let Some(common) = git_common_dir
        && !common.as_os_str().is_empty()
    {
        return common.join(DEFAULT_LOCK_FILE);
    }
    fallback_dir.join(DEFAULT_LOCK_FILE)
}

/// Acquires the unified quiet-share host lock and evaluates a calm-host probe
/// before timed or resident-memory measurements (#4446).
pub(crate) fn acquire_quiet_host(
    root: &Path,
    owner_label: &str,
    options: &QuietHostOptions,
) -> Result<HostLockGuard> {
    let lock_already_held = is_truthy_env(std::env::var_os(QUIET_SHARE_LOCK_HELD_ENV).as_deref());
    let guard = if lock_already_held {
        HostLockGuard::inherited()
    } else {
        let env_override = std::env::var_os(QUIET_SHARE_LOCK_ENV);
        let git_common = git_common_dir(root);
        let fallback = std::env::temp_dir();
        let lock_path = resolve_lock_path(
            options.lock_path.as_deref(),
            env_override.as_deref(),
            git_common.as_deref(),
            &fallback,
        );
        HostLockGuard::acquire(&lock_path, owner_label)?
    };

    if let Some(probe) = sample_host_calm() {
        let breaches = evaluate_calm_probe(&probe, &CalmThresholds::default());
        if !breaches.is_empty() {
            let detail = breaches.join("; ");
            if options.allow_dev_slot {
                output::error(&format!(
                    "warning: --allow-dev-slot override active while host is not calm ({detail}); measurements are non-publishable"
                ));
            } else {
                drop(guard);
                bail!(
                    "invalidated_host: {detail} (stop concurrent builds/tests or pass --allow-dev-slot for non-publishable dev iteration)"
                );
            }
        }
    }

    Ok(guard)
}

/// Calm-host thresholds matching `goodfetch-bench::gate::QuietThresholds`
/// (`docs/testing/benchmarking-host-contract.md`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct CalmThresholds {
    pub(crate) min_cpu_idle_percent: f64,
    pub(crate) max_cpu_psi_some_avg10: f64,
    pub(crate) max_memory_psi_some_avg10: f64,
    pub(crate) min_memory_available_percent: f64,
    pub(crate) max_io_psi_some_avg10: f64,
    pub(crate) max_disk_busy_percent: f64,
}

impl Default for CalmThresholds {
    fn default() -> Self {
        Self {
            min_cpu_idle_percent: 90.0,
            max_cpu_psi_some_avg10: 2.0,
            max_memory_psi_some_avg10: 1.0,
            min_memory_available_percent: 15.0,
            max_io_psi_some_avg10: 2.0,
            max_disk_busy_percent: 10.0,
        }
    }
}

/// Pure host-calm snapshot evaluated before starting timed/RSS measurements.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct HostCalmProbe {
    pub(crate) cpu_idle_percent: Option<f64>,
    pub(crate) cpu_psi_some_avg10: Option<f64>,
    pub(crate) memory_psi_some_avg10: Option<f64>,
    pub(crate) memory_available_percent: Option<f64>,
    pub(crate) io_psi_some_avg10: Option<f64>,
    pub(crate) disk_busy_percent: Option<f64>,
    pub(crate) thermal_throttled: bool,
}

/// Evaluates `probe` against `thresholds`, returning every observed breach
/// (empty means calm). Mandatory telemetry (`cpu_idle_percent`,
/// `memory_available_percent`, `disk_busy_percent`) fails closed when `None`.
pub(crate) fn evaluate_calm_probe(
    probe: &HostCalmProbe,
    thresholds: &CalmThresholds,
) -> Vec<String> {
    let mut breaches = Vec::new();
    match probe.cpu_idle_percent {
        Some(idle) if idle < thresholds.min_cpu_idle_percent => breaches.push(format!(
            "host CPU idle {idle:.1}% < {:.1}%",
            thresholds.min_cpu_idle_percent
        )),
        None => breaches.push("host CPU idle telemetry unavailable".to_owned()),
        Some(_) => {}
    }
    if let Some(cpu_psi) = probe.cpu_psi_some_avg10
        && cpu_psi > thresholds.max_cpu_psi_some_avg10
    {
        breaches.push(format!(
            "CPU PSI some avg10 {cpu_psi:.2}% > {:.2}%",
            thresholds.max_cpu_psi_some_avg10
        ));
    }
    if let Some(mem_psi) = probe.memory_psi_some_avg10
        && mem_psi > thresholds.max_memory_psi_some_avg10
    {
        breaches.push(format!(
            "memory PSI some avg10 {mem_psi:.2}% > {:.2}%",
            thresholds.max_memory_psi_some_avg10
        ));
    }
    match probe.memory_available_percent {
        Some(avail) if avail < thresholds.min_memory_available_percent => breaches.push(format!(
            "available physical memory {avail:.1}% < {:.1}%",
            thresholds.min_memory_available_percent
        )),
        None => breaches.push("available physical memory telemetry unavailable".to_owned()),
        Some(_) => {}
    }
    if let Some(io_psi) = probe.io_psi_some_avg10
        && io_psi > thresholds.max_io_psi_some_avg10
    {
        breaches.push(format!(
            "disk I/O PSI some avg10 {io_psi:.2}% > {:.2}%",
            thresholds.max_io_psi_some_avg10
        ));
    }
    match probe.disk_busy_percent {
        Some(busy) if busy > thresholds.max_disk_busy_percent => breaches.push(format!(
            "disk busy {busy:.1}% > {:.1}%",
            thresholds.max_disk_busy_percent
        )),
        None => breaches.push("disk busy telemetry unavailable".to_owned()),
        Some(_) => {}
    }
    if probe.thermal_throttled {
        breaches.push("thermal throttling detected (>= 85 C)".to_owned());
    }
    breaches
}

/// Sampling window for `/proc/stat` and `/proc/diskstats` deltas in
/// [`sample_host_calm`].
///
/// Linux `/proc/diskstats` `io_ticks` advances at kernel jiffy granularity
/// (`HZ=100` -> 10 ms, `HZ=250` -> 4 ms), so a 50 ms window quantizes 1–2
/// ticks of background journal or page-cache activity into 12%–20% disk busy
/// (> `10.0%`) on a calm host. A 500 ms window keeps single-tick quantization
/// at or below 2% without changing any [`CalmThresholds`] limit.
#[cfg(any(target_os = "linux", test))]
const HOST_CALM_SAMPLE_WINDOW: std::time::Duration = std::time::Duration::from_millis(500);

#[cfg(target_os = "linux")]
#[expect(
    clippy::unnecessary_wraps,
    reason = "same signature as non-Linux targets, which return None without /proc telemetry"
)]
fn sample_host_calm() -> Option<HostCalmProbe> {
    use std::time::Instant;

    let before_stat = std::fs::read_to_string("/proc/stat").ok();
    let before_disk = read_disk_io_ms();
    let started = Instant::now();
    std::thread::sleep(HOST_CALM_SAMPLE_WINDOW);
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let after_stat = std::fs::read_to_string("/proc/stat").ok();
    let after_disk = read_disk_io_ms();

    let cpu_idle_percent = match (
        before_stat.as_deref().and_then(parse_proc_stat_cpu),
        after_stat.as_deref().and_then(parse_proc_stat_cpu),
    ) {
        (Some(before), Some(after)) => compute_cpu_idle_percent(before, after),
        _ => None,
    };
    let disk_busy_percent = match (before_disk, after_disk) {
        (Some(before), Some(after)) => compute_disk_busy_percent(&before, &after, elapsed_ms),
        _ => None,
    };
    let cpu_psi_some_avg10 = std::fs::read_to_string("/proc/pressure/cpu")
        .ok()
        .and_then(|raw| parse_psi_some_avg10(&raw));
    let memory_psi_some_avg10 = std::fs::read_to_string("/proc/pressure/memory")
        .ok()
        .and_then(|raw| parse_psi_some_avg10(&raw));
    let io_psi_some_avg10 = std::fs::read_to_string("/proc/pressure/io")
        .ok()
        .and_then(|raw| parse_psi_some_avg10(&raw));
    let memory_available_percent = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|raw| parse_meminfo_available_percent(&raw));
    let thermal_throttled = read_max_thermal_millic().is_some_and(|temp| temp >= 85_000);

    Some(HostCalmProbe {
        cpu_idle_percent,
        cpu_psi_some_avg10,
        memory_psi_some_avg10,
        memory_available_percent,
        io_psi_some_avg10,
        disk_busy_percent,
        thermal_throttled,
    })
}

#[cfg(not(target_os = "linux"))]
fn sample_host_calm() -> Option<HostCalmProbe> {
    None
}

#[cfg(any(target_os = "linux", test))]
fn compute_cpu_idle_percent(before: (u64, u64), after: (u64, u64)) -> Option<f64> {
    let total_delta = after.1.saturating_sub(before.1);
    if total_delta == 0 {
        return None;
    }
    let idle_delta = after.0.saturating_sub(before.0);
    Some((idle_delta as f64 / total_delta as f64) * 100.0)
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_stat_cpu(raw: &str) -> Option<(u64, u64)> {
    let line = raw.lines().find(|line| line.starts_with("cpu "))?;
    let values: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|token| token.parse::<u64>().ok())
        .collect();
    if values.len() < 4 {
        return None;
    }
    let idle = values[3].saturating_add(values.get(4).copied().unwrap_or(0));
    let total: u64 = values.iter().copied().sum();
    Some((idle, total))
}

#[cfg(any(target_os = "linux", test))]
fn parse_psi_some_avg10(raw: &str) -> Option<f64> {
    raw.lines().find_map(|line| {
        let rest = line.strip_prefix("some ")?;
        rest.split_whitespace().find_map(|token| {
            token
                .strip_prefix("avg10=")
                .and_then(|value| value.parse::<f64>().ok())
        })
    })
}

#[cfg(any(target_os = "linux", test))]
fn parse_meminfo_available_percent(raw: &str) -> Option<f64> {
    let mut total_kib = None;
    let mut avail_kib = None;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kib = rest
                .split_whitespace()
                .next()
                .and_then(|val| val.parse::<u64>().ok());
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail_kib = rest
                .split_whitespace()
                .next()
                .and_then(|val| val.parse::<u64>().ok());
        }
    }
    match (total_kib, avail_kib) {
        (Some(total), Some(avail)) if total > 0 => Some((avail as f64 / total as f64) * 100.0),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn read_disk_io_ms() -> Option<std::collections::BTreeMap<String, u64>> {
    let raw = std::fs::read_to_string("/proc/diskstats").ok()?;
    let mut devices = std::collections::BTreeMap::new();
    for line in raw.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() >= 13 {
            let dev = fields[2];
            if dev.starts_with("loop") || dev.starts_with("ram") {
                continue;
            }
            if let Ok(io_ms) = fields[12].parse::<u64>() {
                devices.insert(dev.to_owned(), io_ms);
            }
        }
    }
    Some(devices)
}

#[cfg(any(target_os = "linux", test))]
fn compute_disk_busy_percent(
    before: &std::collections::BTreeMap<String, u64>,
    after: &std::collections::BTreeMap<String, u64>,
    elapsed_ms: f64,
) -> Option<f64> {
    if !elapsed_ms.is_finite() || elapsed_ms <= 0.0 {
        return None;
    }
    let mut max_delta: Option<u64> = None;
    for (dev, &after_ms) in after {
        if let Some(&before_ms) = before.get(dev) {
            let delta = after_ms.saturating_sub(before_ms);
            max_delta = Some(max_delta.map_or(delta, |prev| prev.max(delta)));
        }
    }
    max_delta.map(|delta| ((delta as f64 / elapsed_ms) * 100.0).clamp(0.0, 100.0))
}

#[cfg(target_os = "linux")]
fn read_max_thermal_millic() -> Option<i64> {
    let entries = std::fs::read_dir("/sys/class/thermal").ok()?;
    let mut max_temp: Option<i64> = None;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with("thermal_zone") {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(entry.path().join("temp")) else {
            continue;
        };
        if let Ok(temp) = raw.trim().parse::<i64>() {
            max_temp = Some(max_temp.map_or(temp, |prev| prev.max(temp)));
        }
    }
    max_temp
}

fn git_common_dir(root: &Path) -> Option<PathBuf> {
    let output = Command::new("git")
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .current_dir(root)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let trimmed = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

fn holder_metadata_path(lock_path: &Path) -> PathBuf {
    let mut raw = OsString::from(lock_path.as_os_str());
    raw.push(".holder");
    PathBuf::from(raw)
}

fn read_holder_info(holder_path: &Path) -> String {
    let Ok(mut file) = File::open(holder_path) else {
        return "unknown holder".to_owned();
    };
    let mut text = String::new();
    if file.read_to_string(&mut text).is_ok() {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    "unknown holder".to_owned()
}

fn is_truthy_env(value: Option<&OsStr>) -> bool {
    value.is_some_and(|raw| {
        let trimmed = raw.to_string_lossy();
        let trimmed = trimmed.trim();
        !trimmed.is_empty()
            && !trimmed.eq_ignore_ascii_case("0")
            && !trimmed.eq_ignore_ascii_case("false")
            && !trimmed.eq_ignore_ascii_case("no")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_lock_guard_rejects_concurrent_holder_and_releases_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join(DEFAULT_LOCK_FILE);

        let guard = HostLockGuard::acquire(&lock_path, "xtask-rss-measure").unwrap();
        let err = HostLockGuard::acquire(&lock_path, "competing-bench")
            .expect_err("second concurrent acquire must fail closed");
        let msg = format!("{err:#}");
        assert!(msg.contains("exclusive host lock"), "{msg}");
        assert!(msg.contains("xtask-rss-measure"), "{msg}");

        drop(guard);
        let reacquired = HostLockGuard::acquire(&lock_path, "next-owner").unwrap();
        drop(reacquired);
    }

    #[test]
    fn resolve_lock_path_follows_explicit_then_env_then_git_common_then_fallback() {
        let common = Path::new("/repo/.git");
        let fallback = Path::new("/var/tmp");
        assert_eq!(
            resolve_lock_path(
                Some(Path::new("/explicit/a.lock")),
                Some(OsStr::new("/env/b.lock")),
                Some(common),
                fallback
            ),
            Path::new("/explicit/a.lock")
        );
        assert_eq!(
            resolve_lock_path(
                None,
                Some(OsStr::new("/env/b.lock")),
                Some(common),
                fallback
            ),
            Path::new("/env/b.lock")
        );
        assert_eq!(
            resolve_lock_path(None, Some(OsStr::new("   ")), Some(common), fallback),
            common.join(DEFAULT_LOCK_FILE)
        );
        assert_eq!(
            resolve_lock_path(None, None, None, fallback),
            fallback.join(DEFAULT_LOCK_FILE)
        );
    }

    #[test]
    fn evaluate_calm_probe_passes_quiet_host_and_catches_breaches_and_missing_telemetry() {
        let thresholds = CalmThresholds::default();
        let quiet = HostCalmProbe {
            cpu_idle_percent: Some(97.5),
            cpu_psi_some_avg10: Some(0.2),
            memory_psi_some_avg10: Some(0.1),
            memory_available_percent: Some(72.0),
            io_psi_some_avg10: Some(0.3),
            disk_busy_percent: Some(1.5),
            thermal_throttled: false,
        };
        assert_eq!(
            evaluate_calm_probe(&quiet, &thresholds),
            Vec::<String>::new()
        );

        let busy = HostCalmProbe {
            cpu_idle_percent: Some(55.0),
            cpu_psi_some_avg10: Some(6.0),
            memory_psi_some_avg10: Some(3.0),
            memory_available_percent: Some(8.0),
            io_psi_some_avg10: Some(4.0),
            disk_busy_percent: Some(28.0),
            thermal_throttled: true,
        };
        let breaches = evaluate_calm_probe(&busy, &thresholds);
        assert_eq!(breaches.len(), 7, "{breaches:?}");

        let missing = HostCalmProbe {
            cpu_idle_percent: None,
            cpu_psi_some_avg10: None,
            memory_psi_some_avg10: None,
            memory_available_percent: None,
            io_psi_some_avg10: None,
            disk_busy_percent: None,
            thermal_throttled: false,
        };
        let missing_breaches = evaluate_calm_probe(&missing, &thresholds);
        assert_eq!(missing_breaches.len(), 3, "{missing_breaches:?}");
    }

    #[test]
    fn linux_proc_parsers_compute_idle_memory_psi_and_disk_busy() {
        let before = parse_proc_stat_cpu("cpu  100 0 50 850 0 0 0 0\n").unwrap();
        let after = parse_proc_stat_cpu("cpu  110 0 50 940 0 0 0 0\n").unwrap();
        assert!((compute_cpu_idle_percent(before, after).unwrap() - 90.0).abs() < 1e-9);
        assert_eq!(
            parse_psi_some_avg10("some avg10=1.25 avg60=0.50\n"),
            Some(1.25)
        );
        assert!(
            (parse_meminfo_available_percent("MemTotal: 1000000 kB\nMemAvailable: 750000 kB\n")
                .unwrap()
                - 75.0)
                .abs()
                < 1e-9
        );
        let mut d_before = std::collections::BTreeMap::new();
        d_before.insert("sdb".to_owned(), 1000);
        let mut d_after = std::collections::BTreeMap::new();
        d_after.insert("sdb".to_owned(), 1025);
        assert!(
            (compute_disk_busy_percent(&d_before, &d_after, 50.0).unwrap() - 50.0).abs() < 1e-9
        );
    }

    #[test]
    fn calm_sample_window_prevents_single_jiffy_disk_busy_false_positive() {
        let window_ms = HOST_CALM_SAMPLE_WINDOW.as_secs_f64() * 1000.0;
        let thresholds = CalmThresholds::default();

        // Linux `/proc/diskstats` `io_ticks` advances in kernel jiffy steps
        // (`HZ=100` -> 10 ms, `HZ=250` -> 4 ms). One jiffy of background
        // journal/page-cache I/O during the sample window must not quantize
        // above `max_disk_busy_percent` (10.0%) on an otherwise calm host.
        let mut before = std::collections::BTreeMap::new();
        before.insert("sda".to_owned(), 1_000);
        let mut after_single_jiffy = std::collections::BTreeMap::new();
        after_single_jiffy.insert("sda".to_owned(), 1_010);

        let single_jiffy_busy =
            compute_disk_busy_percent(&before, &after_single_jiffy, window_ms).unwrap();
        let calm_probe = HostCalmProbe {
            cpu_idle_percent: Some(99.0),
            cpu_psi_some_avg10: Some(0.1),
            memory_psi_some_avg10: Some(0.0),
            memory_available_percent: Some(90.0),
            io_psi_some_avg10: Some(0.1),
            disk_busy_percent: Some(single_jiffy_busy),
            thermal_throttled: false,
        };
        assert_eq!(
            evaluate_calm_probe(&calm_probe, &thresholds),
            Vec::<String>::new(),
            "10 ms single-jiffy disk tick over {HOST_CALM_SAMPLE_WINDOW:?} quantized to {single_jiffy_busy:.1}%"
        );

        // Sustained disk load exceeding 10% over the same window still fails closed
        // without loosening `CalmThresholds::default().max_disk_busy_percent`.
        let window_whole_ms = u64::try_from(HOST_CALM_SAMPLE_WINDOW.as_millis()).unwrap();
        let sustained_io_ms = (window_whole_ms * 12).div_ceil(100);
        let mut after_sustained = std::collections::BTreeMap::new();
        after_sustained.insert("sda".to_owned(), 1_000 + sustained_io_ms);
        let sustained_busy =
            compute_disk_busy_percent(&before, &after_sustained, window_ms).unwrap();
        let busy_probe = HostCalmProbe {
            disk_busy_percent: Some(sustained_busy),
            ..calm_probe
        };
        let breaches = evaluate_calm_probe(&busy_probe, &thresholds);
        assert_eq!(breaches.len(), 1, "{breaches:?}");
        assert!(breaches[0].contains("disk busy"), "{breaches:?}");
    }
}
