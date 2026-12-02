//! The fingerprint of the host a gate run ran on (ADR 0135): a recorded
//! result counts only for a run on the same host, with the same tools and in
//! the same environment.

use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Command as Process;

use anyhow::{Context as _, Result, bail};
use sha2::{Digest as _, Sha256};

/// Default core reservation for `T1`/`T2` gates on Linux CCX53 (leaving 20
/// cores for the concurrent agent fleet; spec #4186, #4201).
pub(super) const DEFAULT_GATE_CORES: usize = 12;

/// Default minimum free disk space (GB) required before a gate starts (#4201).
pub(super) const DEFAULT_MIN_FREE_GB: u64 = 65;

/// Shared exclusive host lock filename coordinated with `goodfetch-bench` (#4152).
pub(super) const DEFAULT_QUIET_SHARE_LOCK_FILE: &str = "goodfetch-bench-host.lock";

/// Operating system family for gate resource isolation planning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HostOs {
    Linux,
    MacOs,
    Windows,
}

/// Physical capacity and rootless cgroup capability detected on a gate host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct HostCapacity {
    pub(super) os: HostOs,
    pub(super) total_cpus: usize,
    pub(super) total_memory_gib: u64,
    pub(super) systemd_user_cgroup_v2: bool,
}

/// Optional explicit overrides supplied via `GOODFETCH_GATE_*` variables.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct BudgetOverrides {
    pub(super) cores: Option<usize>,
    pub(super) cpus_spec: Option<String>,
    pub(super) memory_high_gib: Option<u64>,
}

/// How the gate isolates its CPU and memory footprint on the host OS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum IsolationMode {
    LinuxCgroupV2 {
        allowed_cpus: String,
        memory_high_gib: u64,
    },
    ExplicitCapsFallback {
        reason: &'static str,
    },
}

/// Computed CPU, memory, and thread/job budget for a gate run (#4201).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ResourceBudget {
    pub(super) allocated_cpus: usize,
    pub(super) allowed_cpus_spec: String,
    pub(super) memory_high_gib: u64,
    pub(super) nextest_test_threads: usize,
    pub(super) cargo_build_jobs: usize,
    pub(super) isolation: IsolationMode,
}

/// Computes the gate's dynamic CPU/RAM budget and `NEXTEST_TEST_THREADS` /
/// `CARGO_BUILD_JOBS` caps without ever blindly unsetting them (#4201).
pub(super) fn compute_budget(host: HostCapacity, overrides: BudgetOverrides) -> ResourceBudget {
    let total_cpus = host.total_cpus.max(1);
    let total_memory_gib = host.total_memory_gib.max(1);

    let requested_cores = overrides.cores.unwrap_or(DEFAULT_GATE_CORES).max(1);
    let allocated_cpus = requested_cores.min(total_cpus);
    let allowed_cpus_spec = overrides.cpus_spec.unwrap_or_else(|| {
        if allocated_cpus == 1 {
            "0".to_owned()
        } else {
            format!("0-{}", allocated_cpus - 1)
        }
    });

    let memory_high_gib = overrides.memory_high_gib.map_or_else(
        || {
            let proportional = total_memory_gib * (allocated_cpus as u64) / (total_cpus as u64);
            let floored = if total_memory_gib >= 4 {
                proportional.max(4)
            } else {
                proportional.max(1)
            };
            floored.min(total_memory_gib)
        },
        |explicit| explicit.max(1),
    );

    let ram_cap = usize::try_from((memory_high_gib / 2).max(1)).unwrap_or(usize::MAX);
    let cargo_build_jobs = allocated_cpus.min(ram_cap).max(1);
    let nextest_test_threads = allocated_cpus.min(ram_cap).max(1);

    let isolation = match host.os {
        HostOs::Linux if host.systemd_user_cgroup_v2 => IsolationMode::LinuxCgroupV2 {
            allowed_cpus: allowed_cpus_spec.clone(),
            memory_high_gib,
        },
        HostOs::Linux => IsolationMode::ExplicitCapsFallback {
            reason: "systemd-run --user --scope unavailable",
        },
        HostOs::MacOs => IsolationMode::ExplicitCapsFallback {
            reason: "macOS has no cgroup v2; using explicit thread/job caps",
        },
        HostOs::Windows => IsolationMode::ExplicitCapsFallback {
            reason: "Windows uses explicit thread/job caps",
        },
    };

    ResourceBudget {
        allocated_cpus,
        allowed_cpus_spec,
        memory_high_gib,
        nextest_test_threads,
        cargo_build_jobs,
        isolation,
    }
}

/// Detects the current host's OS, logical CPU count, and physical memory for
/// `xtask gate host-check`.
pub(super) fn detect_host_capacity() -> HostCapacity {
    let os = if cfg!(target_os = "linux") {
        HostOs::Linux
    } else if cfg!(target_os = "macos") {
        HostOs::MacOs
    } else {
        HostOs::Windows
    };
    let total_cpus = std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get);
    let total_memory_gib = detect_memory_gib(os).unwrap_or(8);
    let systemd_user_cgroup_v2 = os == HostOs::Linux
        && Process::new("systemd-run")
            .args([
                "--user",
                "--scope",
                "--quiet",
                "-p",
                "MemoryAccounting=yes",
                "--",
                "true",
            ])
            .status()
            .is_ok_and(|status| status.success());
    HostCapacity {
        os,
        total_cpus,
        total_memory_gib,
        systemd_user_cgroup_v2,
    }
}

fn detect_memory_gib(os: HostOs) -> Option<u64> {
    match os {
        HostOs::Linux => {
            let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
            let kib: u64 = meminfo
                .lines()
                .find_map(|line| line.strip_prefix("MemTotal:"))?
                .split_whitespace()
                .next()?
                .parse()
                .ok()?;
            Some((kib / 1_048_576).max(1))
        }
        HostOs::MacOs => {
            let output = Process::new("sysctl")
                .args(["-n", "hw.memsize"])
                .output()
                .ok()?;
            let bytes: u64 = String::from_utf8_lossy(&output.stdout)
                .trim()
                .parse()
                .ok()?;
            Some((bytes / 1_073_741_824).max(1))
        }
        HostOs::Windows => None,
    }
}

/// Renders a [`ResourceBudget`] as `key=value` lines.
pub(super) fn render_budget(budget: &ResourceBudget) -> String {
    let isolation = match &budget.isolation {
        IsolationMode::LinuxCgroupV2 { .. } => "linux-cgroup-v2",
        IsolationMode::ExplicitCapsFallback { .. } => "explicit-caps-fallback",
    };
    format!(
        "allocated_cpus={}\nallowed_cpus={}\nmemory_high_gib={}\nnextest_test_threads={}\ncargo_build_jobs={}\nmin_free_gb={}\nisolation={isolation}",
        budget.allocated_cpus,
        budget.allowed_cpus_spec,
        budget.memory_high_gib,
        budget.nextest_test_threads,
        budget.cargo_build_jobs,
        DEFAULT_MIN_FREE_GB,
    )
}

/// Checks non-blockingly that the shared `quiet share` host lock (`#4152`) is
/// not currently held by a benchmark or competing gate, failing closed with
/// companion `.holder` metadata when contended.
pub(super) fn check_quiet_share_lock(lock_path: &Path) -> Result<()> {
    if !lock_path.exists() {
        return Ok(());
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(lock_path)
        .with_context(|| format!("opening quiet-share host lock `{}`", lock_path.display()))?;
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            Ok(())
        }
        Err(TryLockError::WouldBlock) => {
            let holder = read_quiet_share_holder(lock_path);
            bail!(
                "the shared quiet-share host lock (`{}`) is held ({holder})",
                lock_path.display()
            );
        }
        Err(TryLockError::Error(source)) => Err(source)
            .with_context(|| format!("probing quiet-share lock `{}`", lock_path.display())),
    }
}

fn read_quiet_share_holder(lock_path: &Path) -> String {
    let mut raw = OsString::from(lock_path.as_os_str());
    raw.push(".holder");
    let holder_path = PathBuf::from(raw);
    let Ok(mut file) = File::open(&holder_path) else {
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

/// Shared `quiet share` host lock status reported by `xtask gate host-check --explain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum QuietShareLockStatus {
    Free { path: PathBuf },
    HeldByLauncher { path: PathBuf },
    HeldByOther { path: PathBuf, holder: String },
    Unavailable { path: PathBuf, reason: String },
}

/// Non-destructively probes the shared `quiet share` host lock for diagnostics.
pub(super) fn probe_quiet_share_lock(lock_path: &Path, lock_held: bool) -> QuietShareLockStatus {
    if lock_held {
        return QuietShareLockStatus::HeldByLauncher {
            path: lock_path.to_path_buf(),
        };
    }
    if let Some(parent) = lock_path.parent()
        && let Err(error) = std::fs::create_dir_all(parent)
    {
        return QuietShareLockStatus::Unavailable {
            path: lock_path.to_path_buf(),
            reason: error.to_string(),
        };
    }
    let file = match OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path)
    {
        Ok(file) => file,
        Err(error) => {
            return QuietShareLockStatus::Unavailable {
                path: lock_path.to_path_buf(),
                reason: error.to_string(),
            };
        }
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            QuietShareLockStatus::Free {
                path: lock_path.to_path_buf(),
            }
        }
        Err(TryLockError::WouldBlock) => QuietShareLockStatus::HeldByOther {
            path: lock_path.to_path_buf(),
            holder: read_quiet_share_holder(lock_path),
        },
        Err(TryLockError::Error(error)) => QuietShareLockStatus::Unavailable {
            path: lock_path.to_path_buf(),
            reason: error.to_string(),
        },
    }
}

/// Probes `mold --version` in `root`, returning its first trimmed output line
/// when available or `None` when `mold` is missing.
pub(super) fn probe_mold_version(root: &Path) -> Option<String> {
    let output = Process::new("mold")
        .arg("--version")
        .current_dir(root)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.lines().next()?.trim();
    if line.is_empty() {
        None
    } else {
        Some(line.to_owned())
    }
}

fn provenance_line(name: &str, actual: Option<&str>, tracked_default: Option<&str>) -> String {
    match (actual, tracked_default) {
        (Some(val), Some(def)) if val == def => format!("  {name}={val} (tracked-default)"),
        (Some(val), Some(def)) => format!("  {name}={val} (override; tracked-default={def})"),
        (Some(val), None) => format!("  {name}={val} (override)"),
        (None, Some(def)) => format!("  {name}=<unset> (not sourced; tracked-default={def})"),
        (None, None) => format!("  {name}=<unset> (platform-default)"),
    }
}

fn write_tracked_build_env_section(
    out: &mut String,
    host: HostCapacity,
    build_env: &crate::environment::TrackedBuildEnv,
    mold_version: Option<&str>,
) {
    use std::fmt::Write as _;

    let expected_mold_flag =
        (host.os == HostOs::Linux && cfg!(target_arch = "x86_64") && mold_version.is_some())
            .then_some("-C link-arg=-fuse-ld=mold");
    let expected_sccache_verbatim = build_env
        .rustc_wrapper
        .as_deref()
        .is_some_and(|w| w.contains("sccache"))
        .then_some("CARGO_MANIFEST_DIR,CARGO_MANIFEST_PATH,OUT_DIR,MIME_TYPES_GENERATED_PATH");

    let rows: [(&str, Option<&str>, Option<&str>); 7] = [
        (
            "CARGO_INCREMENTAL",
            build_env.cargo_incremental.as_deref(),
            Some("0"),
        ),
        (
            "CARGO_PROFILE_DEV_DEBUG",
            build_env.cargo_profile_dev_debug.as_deref(),
            Some("line-tables-only"),
        ),
        (
            "CARGO_PROFILE_TEST_DEBUG",
            build_env.cargo_profile_test_debug.as_deref(),
            Some("line-tables-only"),
        ),
        (
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS",
            build_env.linux_x86_64_rustflags.as_deref(),
            expected_mold_flag,
        ),
        (
            "SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS",
            build_env.sccache_verbatim_env_deps.as_deref(),
            expected_sccache_verbatim,
        ),
        ("RUSTC_WRAPPER", build_env.rustc_wrapper.as_deref(), None),
        ("TMPDIR", build_env.tmpdir.as_deref(), None),
    ];

    let _ = writeln!(
        out,
        "Tracked gate build environment (ci/gate-build-env.sh):"
    );
    for (name, actual, default) in rows {
        let _ = writeln!(out, "{}", provenance_line(name, actual, default));
    }
    let _ = writeln!(out);
}

/// Renders a secret-free, human-readable diagnostic breakdown for
/// `xtask gate host-check --explain` (`H1`, spec #4334, #4338).
pub(super) fn render_host_explain(
    host: HostCapacity,
    budget: &ResourceBudget,
    build_env: &crate::environment::TrackedBuildEnv,
    mold_version: Option<&str>,
    lock_status: &QuietShareLockStatus,
) -> String {
    use std::fmt::Write as _;

    let os_name = match host.os {
        HostOs::Linux => "linux",
        HostOs::MacOs => "macos",
        HostOs::Windows => "windows",
    };
    let isolation_desc = match &budget.isolation {
        IsolationMode::LinuxCgroupV2 {
            allowed_cpus,
            memory_high_gib,
        } => format!("linux-cgroup-v2 (cpus={allowed_cpus}, memory_high={memory_high_gib}GiB)"),
        IsolationMode::ExplicitCapsFallback { reason } => {
            format!("explicit-caps-fallback ({reason})")
        }
    };
    let resolved_linker = match build_env.linux_x86_64_rustflags.as_deref() {
        Some(flags) if flags.contains("fuse-ld=mold") => {
            "mold (via CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS)"
        }
        Some(_) => "custom (via CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS)",
        None => "platform-default",
    };
    let lock_desc = match lock_status {
        QuietShareLockStatus::Free { path } => format!("free ({})", path.display()),
        QuietShareLockStatus::HeldByLauncher { path } => {
            format!("held-by-launcher (--lock-held; {})", path.display())
        }
        QuietShareLockStatus::HeldByOther { path, holder } => {
            format!("held by {holder} ({})", path.display())
        }
        QuietShareLockStatus::Unavailable { path, reason } => {
            format!("unavailable ({}: {reason})", path.display())
        }
    };

    let mut out = String::new();
    let _ = writeln!(
        out,
        "Host capacity:\n  os={os_name}\n  total_cpus={}\n  total_memory_gib={}\n  systemd_user_cgroup_v2={}\n  isolation={isolation_desc}\n",
        host.total_cpus, host.total_memory_gib, host.systemd_user_cgroup_v2
    );
    let _ = writeln!(
        out,
        "Computed gate budget:\n  allocated_cpus={}\n  allowed_cpus={}\n  memory_high_gib={}\n  nextest_test_threads={}\n  cargo_build_jobs={}\n",
        budget.allocated_cpus,
        budget.allowed_cpus_spec,
        budget.memory_high_gib,
        budget.nextest_test_threads,
        budget.cargo_build_jobs
    );

    write_tracked_build_env_section(&mut out, host, build_env, mold_version);

    let _ = writeln!(
        out,
        "Linker:\n  resolved={resolved_linker}\n  mold_version={}\n",
        mold_version.unwrap_or("missing")
    );

    let probe_names: Vec<String> = HOST_PROBES
        .iter()
        .chain(TOOLS.iter())
        .map(|args| args.join(" "))
        .collect();
    let _ = writeln!(
        out,
        "Host fingerprint inputs (secret values excluded):\n  hashed_probes={}\n  hashed_cargo_tools=nextest, {}\n  excluded_launcher_variables={}\n  excluded_step_runner_variables={}\n  excluded_concurrency_variables={}\n",
        probe_names.join(", "),
        CARGO_TOOLS.join(", "),
        LAUNCHER_VARIABLES.join(", "),
        STEP_RUNNER_VARIABLES.join(", "),
        CONCURRENCY_VARIABLES.join(", ")
    );
    let _ = write!(out, "Shared quiet-share host lock:\n  status={lock_desc}");
    out
}

/// The variables only the gate's launchers read: `ci/merge-pr.sh`'s, before
/// any step starts, which decides whether a gate begins, those that say
/// where the record is and which layer runs (`ci/gate-records.sh`,
/// `ci/pre-merge.sh`), the host-isolation/budget knobs (`ci/gate-host.sh`),
/// the base `just quick` reads its change against, which its run's unit names
/// (`quick_runs`), and what `just merge` and the hosted tier give the plan:
/// where the hosted runs' records are, the repository they must name, the one
/// step a hosted job runs and the hosted runner's image version, which its
/// fingerprint names. And the file in which `ci/merge-pr.sh` saves the pull
/// request's performance acceptance for `just perf`, a variable `just
/// preflight` never sets (#3791): it only marks figures accepted, and fails
/// none, until M1's optimization pass (ADR 0134, as amended on 2026-10-22);
/// once a figure past its threshold fails `perf`, it changes the step's
/// verdict and leaves this list. None changes what a step runs or how beyond
/// what the key holds, so every layer fingerprints one host alike.
const LAUNCHER_VARIABLES: [&str; 27] = [
    "GOODFETCH_GATE_CGROUP",
    "GOODFETCH_GATE_CORES",
    "GOODFETCH_GATE_CPUS",
    "GOODFETCH_GATE_FAIL_FAST",
    "GOODFETCH_GATE_FULL",
    "GOODFETCH_GATE_IN_CGROUP",
    "GOODFETCH_GATE_KEY",
    "GOODFETCH_GATE_MEMORY_HIGH_GB",
    "GOODFETCH_GATE_MIN_FREE_GB",
    "GOODFETCH_GATE_RECORDS",
    "GOODFETCH_GATE_LAYER",
    "GOODFETCH_GATE_T2_CHUNK_SIZE",
    "GOODFETCH_GATE_TIMING_FILE",
    "GOODFETCH_PYTEST_WORKERS",
    "GOODFETCH_QUICK_BASE",
    "GOODFETCH_QUIET_SHARE_LOCK",
    "GOODFETCH_QUIET_SHARE_LOCK_HELD",
    "GOODFETCH_RESULTS_DIR",
    "GOODFETCH_T3_CORES",
    "GOODFETCH_T3_MEMORY_HIGH_GB",
    "GOODFETCH_T3_MODE",
    "GOODFETCH_T3_STATE",
    "GOODFETCH_GATE_HOSTED_RECORDS",
    "GOODFETCH_GATE_REPOSITORY",
    "GOODFETCH_GATE_ONLY",
    "GOODFETCH_GATE_RUNNER_IMAGE",
    "GOODFETCH_PERF_PULL_REQUEST",
];

/// The variables of the keep-going steps (`ci/keep-going.sh`), which
/// `just quick` sets for its own steps: where each step's log goes, the step
/// a nested run is started from, and the listing of the steps in place of a
/// run. None changes a step's result, and the pre-push hook asks whether a
/// run is held outside them.
const STEP_RUNNER_VARIABLES: [&str; 3] = [
    "GOODFETCH_STEPS_DIR",
    "GOODFETCH_STEP",
    "GOODFETCH_STEPS_LIST",
];

/// The parallelism variables dynamically sized by `ci/gate-host.sh` from the
/// gate's allocated core and RAM budget (`ci/pre-merge.sh`, spec #4186,
/// #4201): excluded from `host_fingerprint` so dynamic thread/job sizing does
/// not bust incremental gate-record reuse.
pub(super) const CONCURRENCY_VARIABLES: [&str; 2] = ["NEXTEST_TEST_THREADS", "CARGO_BUILD_JOBS"];

/// The `NAME=value` lines of `variables` a step can read: the run's without
/// the launcher's own, the keep-going steps' and the dynamically sized
/// concurrency variables, so a gate started under another disk floor or core
/// budget still reuses the results of one started without it, and a run inside
/// a step fingerprints the host as one outside it does (#2090's F5, #4201). A
/// value that is a path inside `worktree`, the absolute path [`worktree`]
/// gives, is read relative to it ([`relative_to_worktree`]).
pub(super) fn step_variables(variables: &str, worktree: &Path) -> String {
    variables
        .lines()
        .filter(|line| {
            let name = line.split_once('=').map_or(*line, |(name, _)| name);
            !LAUNCHER_VARIABLES.contains(&name)
                && !STEP_RUNNER_VARIABLES.contains(&name)
                && !CONCURRENCY_VARIABLES.contains(&name)
        })
        .map(|line| relative_to_worktree(line, worktree))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The worktree `root` names, as an absolute path with its links resolved:
/// `xtask` runs from the worktree's root, named `.`, while the justfile
/// writes the paths it gives the steps from `justfile_directory()`, the
/// absolute path of the folder the shell is in, its links resolved.
pub(super) fn worktree(root: &Path) -> Result<PathBuf> {
    std::fs::canonicalize(root).with_context(|| format!("the worktree {}", root.display()))
}

/// `line` with its value, when that is a path inside `worktree`, written
/// from the worktree as `<worktree>/…`: the justfile points `RUSTC_WRAPPER`
/// at its own worktree's `ci/compiler-cache/sccache`, so `just preflight` in
/// a spec's worktree and `just merge` in the merge-gate worktree would
/// otherwise fingerprint one host twice, and the gate would reuse none of
/// the preflight's results (#3791). The tree the path points into is the
/// key's own.
fn relative_to_worktree(line: &str, worktree: &Path) -> String {
    let Some((name, value)) = line.split_once('=') else {
        return line.to_owned();
    };
    match Path::new(value).strip_prefix(worktree) {
        Ok(inside) if inside.as_os_str().is_empty() => format!("{name}=<worktree>"),
        Ok(inside) => format!("{name}=<worktree>/{}", inside.display()),
        Err(_) => line.to_owned(),
    }
}

/// The fingerprint of this host and the tools the gate's steps run: the
/// kernel, the system's packages, the runtimes, the test runners, the
/// container engines, the toolchain, the toolchains rustup holds with their
/// components, the tools no package of the system holds ([`TOOLS`],
/// [`CARGO_TOOLS`]), the Python of the project's environment, the ignore
/// files Git reads outside the tree ([`ignore_files`]), and the run's
/// environment `variables` a step can read ([`step_variables`]). A command
/// or a file that is missing counts as such. Java is asked without its
/// performance data file: when `/tmp` is full, the JVM warns on stderr that
/// it cannot write it, naming its own process ID, and each probe would then
/// fingerprint another host (FQ50).
/// System, runtime, compiler, and linker probes hashed into [`host_fingerprint`].
/// Includes `mold --version` (`H1`, spec #4334, #4338) so installing, removing,
/// or upgrading `mold` invalidates reused gate verdicts.
const HOST_PROBES: [&[&str]; 12] = [
    &["uname", "-srvm"],
    &["dpkg-query", "-W", "-f=${Package}=${Version}\n"],
    &["node", "--version"],
    &["pnpm", "--version"],
    &["uv", "--version"],
    &["python3", "--version"],
    &["valgrind", "--version"],
    &["podman", "--version"],
    &["docker", "--version"],
    &["java", "-XX:-UsePerfData", "-version"],
    &["rustc", "-Vv"],
    &["mold", "--version"],
];

pub(super) fn host_fingerprint(root: &Path, cargo: &OsStr, variables: &str) -> String {
    let mut digest = Sha256::new();
    let mut probe = |command: &mut Process| {
        let Ok(output) = command.current_dir(root).output() else {
            digest.update(b"missing");
            return String::new();
        };
        digest.update(output.status.code().unwrap_or(-1).to_le_bytes());
        digest.update(&output.stdout);
        digest.update(&output.stderr);
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    for arguments in HOST_PROBES.into_iter().chain(TOOLS) {
        let (program, rest) = arguments.split_first().unwrap_or((&"true", &[]));
        probe(Process::new(program).args(rest));
    }
    for subcommand in ["nextest"].into_iter().chain(CARGO_TOOLS) {
        probe(crate::child_cargo::command(cargo).args([subcommand, "--version"]));
    }
    // The fuzz-target check lists itself as skipped, and passes, on a host
    // without its pinned toolchain (ci/fuzz-check.sh), and the proofs' Miri
    // fails on one without its `miri` component (ci/proofs/run.sh).
    let toolchains = probe(Process::new("rustup").args(["toolchain", "list"]));
    for toolchain in toolchains
        .lines()
        .filter_map(|line| line.split_whitespace().next())
    {
        probe(Process::new("rustup").args([
            "component",
            "list",
            "--installed",
            "--toolchain",
            toolchain,
        ]));
    }
    // Pyright, mypy and pytest run on the environment's Python, which no
    // file of the tree pins and the system's `python3` need not be.
    for file in [root.join(".venv/pyvenv.cfg")]
        .into_iter()
        .chain(ignore_files(root))
    {
        match std::fs::read(&file) {
            Ok(contents) => digest.update(contents),
            Err(_) => digest.update(b"missing"),
        }
    }
    digest.update(variables.as_bytes());
    format!("{:x}", digest.finalize())
}

/// The identity of the CI image `tree` pins: the SHA-256 of its
/// `ci/image/Containerfile`, which pins the base image by digest and each
/// tool by version and checksum, and copies nothing from the tree, as
/// `ci/vm/common.sh` tags the image by it. `None` for a tree without one.
pub(super) fn ci_image(root: &Path, tree: &str) -> Option<String> {
    let output = Process::new("git")
        .args(["show", &format!("{tree}:ci/image/Containerfile")])
        .current_dir(root)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| format!("{:x}", Sha256::digest(&output.stdout)))
}

/// The digest of the step variables a hosted job ran with, for its
/// fingerprint ([`super::plan::hosted_fingerprint`]).
pub(super) fn variables_digest(variables: &str) -> String {
    let digest = format!("{:x}", Sha256::digest(variables.as_bytes()));
    digest.get(..16).unwrap_or(&digest).to_owned()
}

/// The files outside the tree that tell Git what else to ignore: the
/// repository's own `info/exclude`, and the user's (`core.excludesFile`,
/// or Git's default beside the user's configuration). Lint's check of
/// `.gitignore` (ci/ignored-sources.sh) and the tools that skip ignored
/// files read them with the tree's own.
fn ignore_files(root: &Path) -> Vec<PathBuf> {
    let git = |arguments: &[&str]| {
        Process::new("git")
            .args(arguments)
            .current_dir(root)
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| {
                String::from_utf8_lossy(&output.stdout)
                    .trim_end()
                    .to_owned()
            })
            .filter(|line| !line.is_empty())
    };
    let own = git(&["rev-parse", "--git-path", "info/exclude"]).map(|path| root.join(path));
    let users = git(&["config", "--path", "--get", "core.excludesFile"])
        .map(PathBuf::from)
        .or_else(|| {
            let configuration = std::env::var_os("XDG_CONFIG_HOME")
                .filter(|folder| !folder.is_empty())
                .map(PathBuf::from)
                .or_else(|| {
                    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config"))
                });
            configuration.map(|folder| folder.join("git/ignore"))
        });
    own.into_iter().chain(users).collect()
}

/// The tools the steps run that the host installs outside its package
/// manager, each asked for its version: `just`, which runs every recipe, and
/// those of lint and the proofs. A step whose tool is missing lists itself as
/// skipped and passes outside CI (ci/tool.sh), so its green result holds only
/// while the tool stays missing, and a tool's verdict only for its version.
const TOOLS: [&[&str]; 6] = [
    &["just", "--version"],
    &["typos", "--version"],
    &["zizmor", "--version"],
    &["actionlint", "-version"],
    &["gitleaks", "version"],
    &["osv-scanner", "--version"],
];

/// The Cargo subcommands the steps run besides nextest, found as Cargo finds
/// them: those of lint (cargo-deny, cargo-shear, cargo-hakari), the feature
/// combinations (cargo-hack), the fuzz-target check (cargo-fuzz) and the
/// proofs (cargo-audit, cargo-insta, and the others' again).
const CARGO_TOOLS: [&str; 7] = ["deny", "shear", "hakari", "hack", "fuzz", "audit", "insta"];
