//! The fingerprint of the host a gate run ran on (ADR 0135): a recorded
//! result counts only for a run on the same host, with the same tools and in
//! the same environment.
//!
//! Size: one self-contained host-identity concern (quiet-share lock probing
//! and backoff, host/tool/dpkg probes, tracked environment filtering, and
//! deterministic host-fingerprint hashing and diffing).

use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use sha2::{Digest as _, Sha256};

#[cfg(test)]
pub(super) use super::budget::{
    BudgetOverrides, BudgetProfile, CoTenantDemand, DEFAULT_CEILING_PCT, DEFAULT_FLOOR_PCT,
    DEFAULT_RESERVE_PCT, ElasticPolicy, compute_budget, compute_budget_for_profile,
    detect_host_capacity, mirror_slot_job_budget, restore_slot_job_budget,
};
pub(super) use super::budget::{
    DEFAULT_MIN_FREE_GB, HostCapacity, HostOs, IsolationMode, ResourceBudget,
};

/// Maximum number of 250 ms retries (5 s total) when the shared `quiet share`
/// host lock is contended with no `.holder` file (transient `LOCK_SH`
/// housekeeping sweep; `#4527` `X-42`).
const QUIET_SHARE_BACKOFF_RETRIES: usize = 20;
const QUIET_SHARE_BACKOFF_STEP: Duration = Duration::from_millis(250);

/// Checks that the shared `quiet share` host lock (`#4152`) is not currently
/// held by a benchmark or competing gate, retrying with bounded backoff up to
/// 5 s (`20 × 250 ms`) when `.holder` is absent (transient `LOCK_SH`
/// housekeeping; `#4527` `X-42`) and failing closed immediately with companion
/// `.holder` metadata when an active holder record is present.
pub(super) fn check_quiet_share_lock(lock_path: &Path) -> Result<()> {
    check_quiet_share_lock_with_backoff(
        lock_path,
        QUIET_SHARE_BACKOFF_RETRIES,
        QUIET_SHARE_BACKOFF_STEP,
    )
}

fn check_quiet_share_lock_with_backoff(
    lock_path: &Path,
    max_retries: usize,
    step: Duration,
) -> Result<()> {
    if !lock_path.exists() {
        return Ok(());
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(lock_path)
        .with_context(|| format!("opening quiet-share host lock `{}`", lock_path.display()))?;
    for attempt in 0..=max_retries {
        match file.try_lock() {
            Ok(()) => {
                let _ = file.unlock();
                return Ok(());
            }
            Err(TryLockError::WouldBlock) => {
                if let Some(holder) = read_quiet_share_holder_metadata(lock_path) {
                    bail!(
                        "the shared quiet-share host lock (`{}`) is held ({holder})",
                        lock_path.display()
                    );
                }
                if attempt == max_retries {
                    bail!(
                        "the shared quiet-share host lock (`{}`) is held (unknown holder)",
                        lock_path.display()
                    );
                }
                std::thread::sleep(step);
            }
            Err(TryLockError::Error(source)) => {
                return Err(source).with_context(|| {
                    format!("probing quiet-share lock `{}`", lock_path.display())
                });
            }
        }
    }
    unreachable!("loop exits on Ok, Err, or attempt == max_retries")
}

fn read_quiet_share_holder_metadata(lock_path: &Path) -> Option<String> {
    let mut raw = OsString::from(lock_path.as_os_str());
    raw.push(".holder");
    let holder_path = PathBuf::from(raw);
    let Ok(mut file) = File::open(&holder_path) else {
        return None;
    };
    let mut text = String::new();
    if file.read_to_string(&mut text).is_ok() {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    None
}

fn read_quiet_share_holder(lock_path: &Path) -> String {
    read_quiet_share_holder_metadata(lock_path).unwrap_or_else(|| "unknown holder".to_owned())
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
    if !lock_path.exists() {
        return QuietShareLockStatus::Free {
            path: lock_path.to_path_buf(),
        };
    }
    let file = match OpenOptions::new().read(true).write(true).open(lock_path) {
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
    host: &HostCapacity,
    build_env: &crate::environment::TrackedBuildEnv,
    mold_version: Option<&str>,
) {
    use std::fmt::Write as _;

    let expected_mold_flag =
        (host.os == HostOs::Linux && cfg!(target_arch = "x86_64") && mold_version.is_some())
            .then_some("-C link-arg=-fuse-ld=mold");
    let expected_sccache_verbatim = (build_env
        .rustc_wrapper
        .as_deref()
        .is_some_and(|w| w.contains("sccache"))
        || build_env
            .goodfetch_sccache
            .as_deref()
            .is_some_and(|w| w.contains("sccache")))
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
    host: &HostCapacity,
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

    let mut probe_names: Vec<String> = HOST_PROBES
        .iter()
        .chain(TOOLS.iter())
        .map(|args| args.join(" ").replace('\n', "\\n"))
        .collect();
    probe_names.insert(1, "dpkg-query -W (declared packages)".to_owned());
    let _ = writeln!(
        out,
        "Host fingerprint inputs (secret values excluded):\n  hashed_probes={}\n  hashed_cargo_tools=nextest, {}\n  excluded_launcher_variables={}\n  excluded_step_runner_variables={}\n  excluded_concurrency_variables={}\n  excluded_display_variables={}\n",
        probe_names.join(", "),
        CARGO_TOOLS.join(", "),
        LAUNCHER_VARIABLES.join(", "),
        STEP_RUNNER_VARIABLES.join(", "),
        CONCURRENCY_VARIABLES.join(", "),
        DISPLAY_VARIABLES.join(", ")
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
const LAUNCHER_VARIABLES: [&str; 50] = [
    "GOODFETCH_DOCS_SAMPLES_EXTRACTED",
    "GOODFETCH_EVIDENCE_CHUNK",
    "GOODFETCH_EVIDENCE_DIR",
    "GOODFETCH_EVIDENCE_STEP",
    "GOODFETCH_GATE_CGROUP",
    "GOODFETCH_GATE_CGROUP_DIR",
    "GOODFETCH_GATE_CEILING_PCT",
    "GOODFETCH_GATE_CO_TENANT_CORES",
    "GOODFETCH_GATE_CO_TENANT_SLOTS",
    "GOODFETCH_GATE_CO_TENANT_SLOT_PCT",
    "GOODFETCH_GATE_CORES",
    "GOODFETCH_GATE_CPUS",
    "GOODFETCH_GATE_FAIL_FAST",
    "GOODFETCH_GATE_FLOOR_PCT",
    "GOODFETCH_GATE_FULL",
    "GOODFETCH_GATE_HOST_SHELL_ONLY",
    "GOODFETCH_GATE_IN_CGROUP",
    "GOODFETCH_GATE_KEY",
    "GOODFETCH_GATE_MEMORY_HIGH_GB",
    "GOODFETCH_GATE_MIN_FREE_GB",
    "GOODFETCH_GATE_NO_RESUME",
    "GOODFETCH_GATE_RECORDS",
    "GOODFETCH_GATE_RESERVE_PCT",
    "GOODFETCH_GATE_LAYER",
    "GOODFETCH_GATE_SLOT_RUN_DIR",
    "GOODFETCH_GATE_T2_CHUNK_SIZE",
    "GOODFETCH_GATE_TARGET_CACHE_DIR",
    "GOODFETCH_GATE_TARGET_SLOTS",
    "GOODFETCH_GATE_TARGET_SLOT_HEADROOM_GB",
    "GOODFETCH_GATE_TIMINGS",
    "GOODFETCH_GATE_TIMING_FILE",
    "GOODFETCH_PYTEST_WORKERS",
    "GOODFETCH_QUICK_BASE",
    crate::quiet_host::QUIET_SHARE_LOCK_ENV,
    crate::quiet_host::QUIET_SHARE_LOCK_HELD_ENV,
    "GOODFETCH_RELAY_PUSH",
    "GOODFETCH_RESULTS_DIR",
    "GOODFETCH_T3_CORES",
    "GOODFETCH_T3_MEMORY_HIGH_GB",
    "GOODFETCH_T3_MODE",
    "GOODFETCH_T3_STATE",
    "GOODFETCH_WINDOWS_SCCACHE",
    "GOODFETCH_WINDOWS_SCCACHE_DIR",
    "GOODFETCH_WINDOWS_SCCACHE_SIZE",
    "GOODFETCH_GATE_HOSTED_RECORDS",
    "GOODFETCH_GATE_REPOSITORY",
    "GOODFETCH_GATE_ONLY",
    "GOODFETCH_GATE_RUNNER_IMAGE",
    "GOODFETCH_PERF_PULL_REQUEST",
    "GOODFETCH_XTASK_BIN",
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

/// Reserved fingerprint-invariant environment-variable prefix dedicated to gate
/// launcher orchestration and runner resource grants (`S2`, spec `#4312` / `#4329`).
///
/// Every variable under this prefix is excluded from `ci/gate-variables.sh` and
/// [`step_variables`] so changing worker grants or elastic budgets across runs
/// never invalidates incremental gate-record reuse. Exact-match semantics stay
/// unchanged for every variable outside this prefix.
pub(super) const RESERVED_RUNTIME_PREFIX: &str = "GOODFETCH_GATE_RUNTIME_";

/// Fingerprint-invariant prefix for merge-gate target-slot pool configuration
/// (`TC1`, spec `#4360` / `#4365`).
const TARGET_POOL_PREFIX: &str = "GOODFETCH_GATE_TARGET_";

/// Sub-prefix for launcher-internal orchestration variables stripped from child
/// environments before step execution so older gated commits hash to the exact
/// same host fingerprint as a matching head.
pub(super) const LAUNCHER_INTERNAL_PREFIX: &str = "GOODFETCH_GATE_RUNTIME_LAUNCHER_";

/// Sub-prefix for explicit budget-derived runner resource grants permitted by
/// the pre-merge narrowing-variable refusal guard.
#[cfg(test)]
pub(super) const RUNNER_GRANT_PREFIX: &str = "GOODFETCH_GATE_RUNTIME_GRANT_";

/// Removes every launcher-internal `GOODFETCH_GATE_RUNTIME_LAUNCHER_*` variable
/// present in `keys` from `command` before step execution.
pub(super) fn strip_launcher_internal_vars_from(
    command: &mut Process,
    keys: impl IntoIterator<Item = std::ffi::OsString>,
) {
    for key in keys {
        if key
            .to_str()
            .is_some_and(|name| name.starts_with(LAUNCHER_INTERNAL_PREFIX))
        {
            command.env_remove(key);
        }
    }
}

/// Removes every launcher-internal `GOODFETCH_GATE_RUNTIME_LAUNCHER_*` variable
/// currently present in this process's environment from `command` before step
/// execution.
pub(super) fn strip_launcher_internal_vars(command: &mut Process) {
    strip_launcher_internal_vars_from(command, std::env::vars_os().map(|(key, _)| key));
}

/// The parallelism variables dynamically sized by `ci/gate-host.sh` from the
/// gate's allocated core and RAM budget (`ci/pre-merge.sh`, spec #4186,
/// #4201): excluded from `host_fingerprint` so dynamic thread/job sizing does
/// not bust incremental gate-record reuse.
pub(super) const CONCURRENCY_VARIABLES: [&str; 2] = ["NEXTEST_TEST_THREADS", "CARGO_BUILD_JOBS"];

/// Display-only runner knobs that never affect test selection or results
/// (`#4527` `X-44`): excluded from `host_fingerprint` so setting them in
/// worktree shells does not invalidate gate-record reuse.
pub(super) const DISPLAY_VARIABLES: [&str; 1] = ["NEXTEST_NO_PAGER"];

/// The `NAME=value` lines of `variables` a step can read: the run's without
/// the launcher's own, the keep-going steps', the dynamically sized
/// concurrency variables, the display-only runner knobs, and the reserved
/// runtime prefix, so a gate started under another disk floor or core budget
/// still reuses the results of one started without it, and a run inside a step
/// fingerprints the host as one outside it does (#2090's F5, #4201, #4329,
/// #4527). A value that is a path inside `worktree`, the absolute path
/// [`worktree`] gives, is read relative to it ([`relative_to_worktree`]).
pub(super) fn step_variables(variables: &str, worktree: &Path) -> String {
    variables
        .lines()
        .filter(|line| {
            let name = line.split_once('=').map_or(*line, |(name, _)| name);
            !name.starts_with(RESERVED_RUNTIME_PREFIX)
                && !name.starts_with(TARGET_POOL_PREFIX)
                && !LAUNCHER_VARIABLES.contains(&name)
                && !STEP_RUNNER_VARIABLES.contains(&name)
                && !CONCURRENCY_VARIABLES.contains(&name)
                && !DISPLAY_VARIABLES.contains(&name)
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
    std::fs::canonicalize(root)
        .map(crate::tree::strip_verbatim_prefix)
        .with_context(|| format!("the worktree {}", root.display()))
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
    let path = Path::new(value);
    // Relative values (e.g. `NEXTEST_PROFILE=ci`, `CARGO_TARGET_DIR=target`)
    // must never be canonicalized against CWD into `<worktree>/...`.
    let inside = if !path.has_root() {
        None
    } else if let Ok(rel) = path.strip_prefix(worktree) {
        Some(rel.to_path_buf())
    } else if path.is_absolute() {
        crate::tree::strip_normalized_prefix(worktree, path)
    } else {
        None
    };
    match inside {
        Some(inside) if inside.as_os_str().is_empty() => format!("{name}=<worktree>"),
        Some(inside) => format!("{name}=<worktree>/{}", crate::tree::slashed(&inside)),
        None => line.to_owned(),
    }
}

/// System, runtime, compiler, and linker probes hashed into [`host_fingerprint`].
/// Includes `mold --version` (`H1`, spec #4334, #4338) so installing, removing,
/// or upgrading `mold` invalidates reused gate verdicts. `dpkg-query` is probed
/// separately via [`probe_dpkg_packages`] so unrelated OS package updates do
/// not bust gate records (#4387).
const HOST_PROBES: [&[&str]; 11] = [
    &["uname", "-srvm"],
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

/// Exact Debian/Ubuntu package names that Goodfetch's gate builds, links,
/// services, linters, or tests actually depend on (#4387). Unrelated system
/// packages (such as `libsqlite3-0`, `vim`, or `tzdata`) are excluded so
/// unattended OS security updates stop invalidating every gate record.
const DECLARED_DPKG_PACKAGES: &[&str] = &[
    // C/C++/LLVM/bindgen/linker toolchain and libc
    "binutils",
    "binutils-aarch64-linux-gnu",
    "binutils-mingw-w64-x86-64",
    "clang",
    "cmake",
    "g++",
    "g++-aarch64-linux-gnu",
    "gcc",
    "gcc-aarch64-linux-gnu",
    "gcc-mingw-w64-x86-64",
    "libc6",
    "libc6-dev",
    "libc6-dev-arm64-cross",
    "libclang-dev",
    "libgcc-s1",
    "libstdc++6",
    "lld",
    "make",
    "mingw-w64-x86-64-dev",
    "mold",
    "pkg-config",
    "pkgconf",
    "zlib1g",
    // OS services, confinement, networking, FUSE, and profiling
    "apparmor",
    "ca-certificates",
    "dbus",
    "dbus-daemon",
    "fuse3",
    "gnome-keyring",
    "iproute2",
    "libcap2-bin",
    "libdbus-1-3",
    "libdbus-1-dev",
    "libfuse3-dev",
    "libpam-systemd",
    "libsecret-1-0",
    "libsecret-tools",
    "libssl-dev",
    "libssl3",
    "libssl3t64",
    "lsof",
    "nftables",
    "openssl",
    "strace",
    "systemd",
    "systemd-sysv",
    "util-linux",
    "valgrind",
    "xvfb",
    // Scripting, linting, XML, and VCS tools
    "curl",
    "git",
    "jq",
    "libxml2-utils",
    "perl",
    "shellcheck",
    "xz-utils",
    // Runtimes, browsers, containers, databases, and Wine (when OS-installed)
    "chromium",
    "chromium-browser",
    "containerd",
    "containerd.io",
    "docker-ce",
    "docker.io",
    "nodejs",
    "podman",
    "postgresql",
    "python3",
    "redis-server",
    "runc",
    "valkey",
    "wine",
    "wine64",
    // Browser/Playwright system shared libraries
    "libasound2",
    "libasound2t64",
    "libatk-bridge2.0-0",
    "libatk-bridge2.0-0t64",
    "libatk1.0-0",
    "libatk1.0-0t64",
    "libatspi2.0-0",
    "libatspi2.0-0t64",
    "libcairo2",
    "libcups2",
    "libcups2t64",
    "libdrm2",
    "libexpat1",
    "libfontconfig1",
    "libgbm1",
    "libglib2.0-0",
    "libglib2.0-0t64",
    "libgtk-3-0",
    "libgtk-3-0t64",
    "libnspr4",
    "libnss3",
    "libpango-1.0-0",
    "libx11-6",
    "libx11-xcb1",
    "libxcb1",
    "libxcomposite1",
    "libxdamage1",
    "libxext6",
    "libxfixes3",
    "libxkbcommon0",
    "libxrandr2",
];

/// Versioned/ABI-suffixed Debian/Ubuntu package prefixes for declared gate
/// dependencies (such as `clang-21`, `gcc-15`, `libllvm21`, `libclang-21-dev`,
/// `libfuse3-4`, `openjdk-21-jre-headless`).
const DECLARED_DPKG_PREFIXES: &[&str] = &[
    "binutils-",
    "clang-",
    "g++-",
    "gcc-",
    "libclang-",
    "libclang1-",
    "libfuse3-",
    "libgcc-",
    "libllvm",
    "libstdc++-",
    "libxml2",
    "lld-",
    "openjdk-",
    "postgresql-",
    "python3.",
];

fn is_declared_dpkg_package(package: &str) -> bool {
    let base = package.split_once(':').map_or(package, |(name, _)| name);
    DECLARED_DPKG_PACKAGES.contains(&base)
        || DECLARED_DPKG_PREFIXES
            .iter()
            .any(|prefix| base.starts_with(prefix))
}

/// Filters `dpkg-query -W -f=${Package}=${Version}\n` output down to the
/// declared gate dependency packages in deterministic sorted order (#4387).
pub(super) fn filter_dpkg_packages(stdout: &str) -> String {
    let mut kept: Vec<&str> = stdout
        .lines()
        .filter(|line| {
            line.split_once('=')
                .is_some_and(|(pkg, _)| is_declared_dpkg_package(pkg))
        })
        .collect();
    kept.sort_unstable();
    kept.dedup();
    kept.join("\n")
}

fn probe_dpkg_packages_with(root: &Path, program: &OsStr) -> FingerprintInput {
    let mut hasher = Sha256::new();
    if let Ok(output) = Process::new(program)
        .args(["-W", "-f=${Package}=${Version}\n"])
        .current_dir(root)
        .output()
    {
        hasher.update(output.status.code().unwrap_or(-1).to_le_bytes());
        let stdout = String::from_utf8_lossy(&output.stdout);
        let filtered = filter_dpkg_packages(&stdout);
        hasher.update(filtered.as_bytes());
        hasher.update(&output.stderr);
    } else {
        hasher.update(b"missing");
    }
    FingerprintInput {
        name: "probe:dpkg-query".to_owned(),
        digest: format!("{:x}", hasher.finalize()),
    }
}

fn probe_dpkg_packages(root: &Path) -> FingerprintInput {
    probe_dpkg_packages_with(root, OsStr::new("dpkg-query"))
}

/// One hashed input that contributes to a host fingerprint (`M3`, #4319):
/// only its stable `name` and lowercase hex SHA-256 `digest` are persisted,
/// never raw environment variable values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FingerprintInput {
    pub(crate) name: String,
    pub(crate) digest: String,
}

/// The computed host fingerprint together with the ordered `(name, sha256)`
/// table it was deterministically derived from (`M3`, #4319).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct HostFingerprint {
    pub(super) fingerprint: String,
    pub(super) inputs: Vec<FingerprintInput>,
}

/// Deterministically derives the host fingerprint from its ordered
/// `(input_name, sha256_digest)` table alone (`M3`, #4319).
pub(super) fn fingerprint_from_inputs(inputs: &[FingerprintInput]) -> String {
    let mut digest = Sha256::new();
    for input in inputs {
        digest.update((input.name.len() as u64).to_le_bytes());
        digest.update(input.name.as_bytes());
        digest.update(b"=");
        digest.update(input.digest.as_bytes());
        digest.update(b"\n");
    }
    format!("{:x}", digest.finalize())
}

/// Returns the sorted input names whose SHA-256 digests differ between
/// `previous` and `current` (including added and removed inputs).
pub(super) fn diff_inputs(
    previous: &[FingerprintInput],
    current: &[FingerprintInput],
) -> Vec<String> {
    let prev_map: std::collections::BTreeMap<&str, &str> = previous
        .iter()
        .map(|entry| (entry.name.as_str(), entry.digest.as_str()))
        .collect();
    let curr_map: std::collections::BTreeMap<&str, &str> = current
        .iter()
        .map(|entry| (entry.name.as_str(), entry.digest.as_str()))
        .collect();
    let mut keys: std::collections::BTreeSet<&str> = prev_map.keys().copied().collect();
    keys.extend(curr_map.keys().copied());
    keys.into_iter()
        .filter(|key| prev_map.get(key) != curr_map.get(key))
        .map(str::to_owned)
        .collect()
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn is_env_name(candidate: &str) -> bool {
    let mut bytes = candidate.bytes();
    matches!(bytes.next(), Some(b'A'..=b'Z' | b'_'))
        && bytes.all(|byte| matches!(byte, b'A'..=b'Z' | b'0'..=b'9' | b'_'))
}

/// Hashes each filtered step environment variable individually as
/// `("env:<NAME>", sha256(value))` in deterministic sorted order, never
/// retaining raw values in any input name.
fn env_inputs(variables: &str) -> Vec<FingerprintInput> {
    let mut by_name: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    let mut last_key: Option<String> = None;
    for line in variables.lines() {
        if line.is_empty() {
            continue;
        }
        if let Some((name, value)) = line.split_once('=')
            && is_env_name(name)
        {
            let key = format!("env:{name}");
            by_name
                .entry(key.clone())
                .or_default()
                .push(value.to_owned());
            last_key = Some(key);
        } else if let Some(prev) = &last_key {
            if let Some(values) = by_name.get_mut(prev)
                && let Some(last) = values.last_mut()
            {
                last.push('\n');
                last.push_str(line);
            }
        } else {
            by_name
                .entry("env:<anonymous>".to_owned())
                .or_default()
                .push(line.to_owned());
        }
    }
    by_name
        .into_iter()
        .map(|(name, values)| {
            let mut hasher = Sha256::new();
            for (idx, value) in values.iter().enumerate() {
                if idx > 0 {
                    hasher.update([0u8]);
                }
                hasher.update(value.as_bytes());
            }
            FingerprintInput {
                name,
                digest: format!("{:x}", hasher.finalize()),
            }
        })
        .collect()
}

/// The fingerprint of this host and its ordered per-input `(name, sha256)`
/// digest table (`M3`, #4319): the kernel, the system's packages, the runtimes,
/// the test runners, the container engines, the toolchain, `mold`, the
/// toolchains rustup holds with their components, the tools no package of the
/// system holds ([`TOOLS`], [`CARGO_TOOLS`]), the Python of the project's
/// environment, the ignore files Git reads outside the tree
/// ([`named_ignore_files`]), and each filtered environment variable
/// ([`step_variables`]). A command or a file that is missing counts as such.
/// Java is asked without its performance data file: when `/tmp` is full, the
/// JVM warns on stderr that it cannot write it, naming its own process ID, and
/// each probe would then fingerprint another host (FQ50).
pub(super) fn host_fingerprint_details(
    root: &Path,
    cargo: &OsStr,
    variables: &str,
) -> HostFingerprint {
    let mut inputs = Vec::new();
    let mut probe = |name: String, command: &mut Process, include_stderr: bool| -> String {
        let mut hasher = Sha256::new();
        let stdout = if let Ok(output) = command.current_dir(root).output() {
            hasher.update(output.status.code().unwrap_or(-1).to_le_bytes());
            hasher.update(&output.stdout);
            if include_stderr {
                hasher.update(&output.stderr);
            }
            String::from_utf8_lossy(&output.stdout).into_owned()
        } else {
            hasher.update(b"missing");
            String::new()
        };
        inputs.push(FingerprintInput {
            name,
            digest: format!("{:x}", hasher.finalize()),
        });
        stdout
    };
    for arguments in HOST_PROBES {
        let (program, rest) = arguments.split_first().unwrap_or((&"true", &[]));
        // `java -version` prints its version banner to stderr; every other host
        // probe reports its version on stdout, so ignore transient stderr
        // diagnostics (such as first-run `podman --version` warnings).
        let include_stderr = *program == "java";
        probe(
            format!("probe:{program}"),
            Process::new(program).args(rest),
            include_stderr,
        );
    }
    for arguments in TOOLS {
        let (program, rest) = arguments.split_first().unwrap_or((&"true", &[]));
        probe(
            format!("tool:{program}"),
            Process::new(program).args(rest),
            true,
        );
    }
    for subcommand in ["nextest"].into_iter().chain(CARGO_TOOLS) {
        probe(
            format!("cargo-tool:{subcommand}"),
            crate::child_cargo::command(cargo).args([subcommand, "--version"]),
            true,
        );
    }
    // The fuzz-target check lists itself as skipped, and passes, on a host
    // without its pinned toolchain (ci/fuzz-check.sh), and the proofs' Miri
    // fails on one without its `miri` component (ci/proofs/run.sh).
    let toolchains = probe(
        "rustup:toolchains".to_owned(),
        Process::new("rustup").args(["toolchain", "list"]),
        true,
    );
    for toolchain in toolchains
        .lines()
        .filter_map(|line| line.split_whitespace().next())
    {
        probe(
            format!("rustup:components:{toolchain}"),
            Process::new("rustup").args([
                "component",
                "list",
                "--installed",
                "--toolchain",
                toolchain,
            ]),
            true,
        );
    }
    inputs.insert(1, probe_dpkg_packages(root));
    // Pyright, mypy and pytest run on the environment's Python, which no
    // file of the tree pins and the system's `python3` need not be.
    let mut files = vec![("file:.venv/pyvenv.cfg", Some(root.join(".venv/pyvenv.cfg")))];
    files.extend(named_ignore_files(root));
    for (name, file) in files {
        let digest = match file.and_then(|path| std::fs::read(path).ok()) {
            Some(contents) => sha256_hex(&contents),
            None => sha256_hex(b"missing"),
        };
        inputs.push(FingerprintInput {
            name: name.to_owned(),
            digest,
        });
    }
    inputs.extend(env_inputs(variables));
    let fingerprint = fingerprint_from_inputs(&inputs);
    HostFingerprint {
        fingerprint,
        inputs,
    }
}

/// Convenience wrapper returning only the deterministic host fingerprint hash.
pub(super) fn host_fingerprint(root: &Path, cargo: &OsStr, variables: &str) -> String {
    host_fingerprint_details(root, cargo, variables).fingerprint
}

/// Constructs a [`HostFingerprint`] for a hosted CI layer from its pinned
/// image, repository, runner image, and step variables.
pub(super) fn hosted_fingerprint_details(
    fingerprint: String,
    image: &str,
    repository: &str,
    runner_image: &str,
    variables: &str,
) -> HostFingerprint {
    let mut inputs = vec![
        FingerprintInput {
            name: "hosted:ci-image".to_owned(),
            digest: sha256_hex(image.as_bytes()),
        },
        FingerprintInput {
            name: "hosted:repository".to_owned(),
            digest: sha256_hex(repository.as_bytes()),
        },
        FingerprintInput {
            name: "hosted:runner-image".to_owned(),
            digest: sha256_hex(runner_image.as_bytes()),
        },
    ];
    inputs.extend(env_inputs(variables));
    HostFingerprint {
        fingerprint,
        inputs,
    }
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
fn named_ignore_files(root: &Path) -> [(&'static str, Option<PathBuf>); 2] {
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
    [
        ("file:git-info-exclude", own),
        ("file:git-global-ignore", users),
    ]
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_pool_and_windows_sccache_vars_are_excluded_from_step_variables() {
        let base = "CARGO_INCREMENTAL=0\nRUSTC_WRAPPER=/worktree/ci/compiler-cache/sccache";
        let with_pool_and_win = concat!(
            "CARGO_INCREMENTAL=0\n",
            "GOODFETCH_GATE_TARGET_CACHE_DIR=/custom/targets\n",
            "GOODFETCH_GATE_TARGET_SLOTS=3\n",
            "GOODFETCH_GATE_TARGET_SLOT_HEADROOM_GB=55\n",
            "GOODFETCH_GATE_TARGET_CUSTOM=1\n",
            "GOODFETCH_WINDOWS_SCCACHE=1\n",
            "GOODFETCH_WINDOWS_SCCACHE_DIR=/custom/sccache-win\n",
            "GOODFETCH_WINDOWS_SCCACHE_SIZE=15G\n",
            "NEXTEST_NO_PAGER=1\n",
            "RUSTC_WRAPPER=/worktree/ci/compiler-cache/sccache",
        );

        assert_eq!(
            step_variables(base, Path::new("/worktree")),
            step_variables(with_pool_and_win, Path::new("/worktree")),
        );
    }

    #[cfg(unix)]
    #[test]
    fn gate_variables_script_excludes_target_pool_and_windows_sccache_vars() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("workspace root");
        let run_script = |extra: &[(&str, &str)]| -> String {
            let mut cmd = Process::new("bash");
            cmd.arg(repo_root.join("ci/gate-variables.sh"))
                .current_dir(repo_root)
                .env_remove("NEXTEST_NO_PAGER");
            for &(k, v) in extra {
                cmd.env(k, v);
            }
            let out = cmd.output().expect("run ci/gate-variables.sh");
            assert!(out.status.success());
            String::from_utf8_lossy(&out.stdout).into_owned()
        };

        let baseline = run_script(&[]);
        let with_excluded = run_script(&[
            ("GOODFETCH_GATE_TARGET_CACHE_DIR", "/tmp/pool"),
            ("GOODFETCH_GATE_TARGET_SLOTS", "2"),
            ("GOODFETCH_GATE_TARGET_SLOT_HEADROOM_GB", "55"),
            ("GOODFETCH_WINDOWS_SCCACHE", "1"),
            ("GOODFETCH_WINDOWS_SCCACHE_DIR", "/tmp/win-sccache"),
            ("GOODFETCH_WINDOWS_SCCACHE_SIZE", "15G"),
            ("NEXTEST_NO_PAGER", "1"),
        ]);
        assert_eq!(baseline, with_excluded);
    }

    #[cfg(unix)]
    #[test]
    fn forced_cargo_incremental_zero_and_unset_sccache_incremental_match_tracked_default() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("workspace root");
        let build_env_script = repo_root.join("ci/gate-build-env.sh");
        let gate_vars_script = repo_root.join("ci/gate-variables.sh");

        let run_vars = |cmd_prefix: &str, extra: &[(&str, &str)]| -> String {
            let mut cmd = Process::new("bash");
            cmd.args([
                "-euo",
                "pipefail",
                "-c",
                &format!("{cmd_prefix} bash '{}'", gate_vars_script.display()),
            ])
            .current_dir(repo_root)
            .env_remove("CARGO_INCREMENTAL")
            .env_remove("SCCACHE_ALLOW_INCREMENTAL");
            for &(k, v) in extra {
                cmd.env(k, v);
            }
            let out = cmd.output().expect("run ci/gate-variables.sh");
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).into_owned()
        };

        let from_build_env = run_vars(&format!("source '{}';", build_env_script.display()), &[]);
        let forced_zero = run_vars(
            &format!(
                "export CARGO_INCREMENTAL=0; unset SCCACHE_ALLOW_INCREMENTAL; source '{}';",
                build_env_script.display()
            ),
            &[
                ("CARGO_INCREMENTAL", "1"),
                ("SCCACHE_ALLOW_INCREMENTAL", "1"),
            ],
        );
        let leaky_one = run_vars(
            &format!("source '{}';", build_env_script.display()),
            &[("CARGO_INCREMENTAL", "1")],
        );

        assert_eq!(
            step_variables(&from_build_env, Path::new("/worktree")),
            step_variables(&forced_zero, Path::new("/worktree")),
            "forcing CARGO_INCREMENTAL=0 and unsetting SCCACHE_ALLOW_INCREMENTAL must keep host fingerprint identical to tracked default"
        );
        assert_ne!(
            step_variables(&from_build_env, Path::new("/worktree")),
            step_variables(&leaky_one, Path::new("/worktree")),
            "CARGO_INCREMENTAL=1 must still differ from tracked default CARGO_INCREMENTAL=0"
        );
    }

    #[cfg(unix)]
    #[test]
    fn gate_variables_captures_proptest_cases_when_set_and_zero_churn_when_unset() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("workspace root");
        let run_script = |proptest_cases: Option<&str>| -> String {
            let mut cmd = Process::new("bash");
            cmd.arg(repo_root.join("ci/gate-variables.sh"))
                .current_dir(repo_root)
                .env_remove("PROPTEST_CASES");
            if let Some(val) = proptest_cases {
                cmd.env("PROPTEST_CASES", val);
            }
            let out = cmd.output().expect("run ci/gate-variables.sh");
            assert!(out.status.success());
            String::from_utf8_lossy(&out.stdout).into_owned()
        };

        let unset = run_script(None);
        assert!(
            !unset
                .lines()
                .any(|line| line.starts_with("PROPTEST_CASES=")),
            "unset PROPTEST_CASES must emit no line (zero churn): {unset}"
        );
        let set_one = run_script(Some("1"));
        assert!(
            set_one.lines().any(|line| line == "PROPTEST_CASES=1"),
            "set PROPTEST_CASES=1 must be captured: {set_one}"
        );
        assert_ne!(
            step_variables(&unset, Path::new("/worktree")),
            step_variables(&set_one, Path::new("/worktree")),
            "step_variables must preserve PROPTEST_CASES in host fingerprint"
        );
    }

    #[test]
    fn dpkg_probe_ignores_unrelated_packages_and_tracks_declared_dependencies() {
        let base_packages = concat!(
            "gcc=4:15.2.0-5ubuntu1\n",
            "libclang-21-dev=1:21.1.8-6ubuntu1\n",
            "libsqlite3-0=3.46.1-1ubuntu1\n",
            "openjdk-21-jre-headless=21.0.13.1+2-1~26.04.1\n",
            "valgrind=1:3.25.0-1ubuntu1\n",
            "vim=2:9.1.0-1ubuntu1\n",
        );
        let unrelated_bumped = concat!(
            "gcc=4:15.2.0-5ubuntu1\n",
            "libclang-21-dev=1:21.1.8-6ubuntu1\n",
            "libsqlite3-0=3.46.1-1ubuntu2\n",
            "openjdk-21-jre-headless=21.0.13.1+2-1~26.04.1\n",
            "tzdata=2026c-0ubuntu0.26.04\n",
            "valgrind=1:3.25.0-1ubuntu1\n",
            "vim=2:9.1.0-1ubuntu2\n",
        );
        let declared_bumped = concat!(
            "gcc=4:15.2.0-5ubuntu1\n",
            "libclang-21-dev=1:21.1.8-6ubuntu1\n",
            "libsqlite3-0=3.46.1-1ubuntu1\n",
            "openjdk-21-jre-headless=21.0.13.1+2-1~26.04.1\n",
            "valgrind=1:3.25.1-1ubuntu1\n",
            "vim=2:9.1.0-1ubuntu1\n",
        );

        let base_filtered = filter_dpkg_packages(base_packages);
        let unrelated_filtered = filter_dpkg_packages(unrelated_bumped);
        let declared_filtered = filter_dpkg_packages(declared_bumped);

        assert_eq!(
            base_filtered, unrelated_filtered,
            "unrelated Ubuntu package updates (libsqlite3-0, vim, tzdata) must not change dpkg fingerprint"
        );
        assert_ne!(
            base_filtered, declared_filtered,
            "updating a declared gate dependency (valgrind) must invalidate dpkg fingerprint"
        );
        assert!(
            !base_filtered.contains("libsqlite3-0"),
            "libsqlite3-0 must be excluded: {base_filtered}"
        );
        assert!(
            base_filtered.contains("gcc=4:15.2.0-5ubuntu1")
                && base_filtered.contains("libclang-21-dev=1:21.1.8-6ubuntu1")
                && base_filtered.contains("openjdk-21-jre-headless=21.0.13.1+2-1~26.04.1")
                && base_filtered.contains("valgrind=1:3.25.0-1ubuntu1"),
            "declared packages must be retained: {base_filtered}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn dpkg_probe_command_preserves_fingerprint_across_unrelated_package_changes() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let fake_dpkg = dir.path().join("dpkg-query");
        let write_fake = |packages: &str| {
            let script = format!("#!/bin/sh\ncat <<'EOF'\n{packages}EOF\n");
            std::fs::write(&fake_dpkg, script).expect("write fake dpkg-query");
            let mut perms = std::fs::metadata(&fake_dpkg).expect("meta").permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake_dpkg, perms).expect("chmod");
        };

        write_fake("libc6=2.43-2ubuntu2.7\nlibsqlite3-0=3.46.1-1\nvalgrind=1:3.25.0-1\n");
        let fp1 = probe_dpkg_packages_with(dir.path(), fake_dpkg.as_os_str());

        write_fake(
            "libc6=2.43-2ubuntu2.7\nlibsqlite3-0=3.46.1-2\nunattended-upgrades=2.12\nvalgrind=1:3.25.0-1\n",
        );
        let fp2 = probe_dpkg_packages_with(dir.path(), fake_dpkg.as_os_str());

        write_fake("libc6=2.43-2ubuntu2.8\nlibsqlite3-0=3.46.1-1\nvalgrind=1:3.25.0-1\n");
        let fp3 = probe_dpkg_packages_with(dir.path(), fake_dpkg.as_os_str());

        assert_eq!(fp1.name, "probe:dpkg-query");
        assert_eq!(
            fp1.digest, fp2.digest,
            "unrelated package updates must keep probe:dpkg-query digest identical"
        );
        assert_ne!(
            fp1.digest, fp3.digest,
            "declared libc6 update must change probe:dpkg-query digest"
        );
    }

    #[test]
    fn dpkg_filter_tracks_versioned_compilers_llvm_and_runtime_libs() {
        let packages = concat!(
            "binutils-x86-64-linux-gnu=2.45-1ubuntu1\n",
            "bubblewrap=0.11.0-1\n",
            "clang-21=1:21.1.8-6ubuntu1\n",
            "containerd.io=1.7.25-1\n",
            "docker-ce=5:28.0.0-1\n",
            "g++-15=15.2.0-16ubuntu1\n",
            "gcc-15=15.2.0-16ubuntu1\n",
            "gcc-mingw-w64-x86-64-posix=14.2.0-1\n",
            "libdbus-1-3=1.16.2-1\n",
            "libexpat1=2.7.1-1\n",
            "libfontconfig1=2.15.0-1\n",
            "libglib2.0-0t64=2.84.0-1\n",
            "libllvm21=1:21.1.8-6ubuntu1\n",
            "libnspr4=2:4.36-1\n",
            "libseccomp2=2.5.5-1\n",
            "libx11-xcb1=2:1.8.10-1\n",
            "libxext6=2:1.3.4-1\n",
            "libxml2-16=2.14.3-1\n",
            "lld-21=1:21.1.8-6ubuntu1\n",
            "postgresql-17=17.4-1\n",
            "python3.13=3.13.2-1\n",
            "zlib1g=1:1.3.dfsg-1\n",
        );

        let filtered = filter_dpkg_packages(packages);
        for expected in [
            "binutils-x86-64-linux-gnu=",
            "clang-21=",
            "containerd.io=",
            "docker-ce=",
            "g++-15=",
            "gcc-15=",
            "gcc-mingw-w64-x86-64-posix=",
            "libdbus-1-3=",
            "libexpat1=",
            "libfontconfig1=",
            "libglib2.0-0t64=",
            "libllvm21=",
            "libnspr4=",
            "libx11-xcb1=",
            "libxext6=",
            "libxml2-16=",
            "lld-21=",
            "postgresql-17=",
            "python3.13=",
            "zlib1g=",
        ] {
            assert!(
                filtered.contains(expected),
                "expected versioned/runtime dependency `{expected}` to be tracked: {filtered}"
            );
        }
        for dropped in ["bubblewrap=", "libseccomp2="] {
            assert!(
                !filtered.contains(dropped),
                "disproved non-dependency `{dropped}` must remain excluded: {filtered}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn check_quiet_share_lock_with_backoff_fails_closed_after_bound_when_lock_sh_persists() {
        use std::io::BufRead as _;
        use std::process::Stdio;

        let dir = tempfile::tempdir().expect("tempdir");
        let lock_path = dir.path().join(crate::quiet_host::DEFAULT_LOCK_FILE);
        std::fs::write(&lock_path, "").expect("create lock");

        let mut holder = Process::new("perl")
            .args([
                "-MFcntl=:flock",
                "-MTime::HiRes=usleep",
                "-e",
                "open(my $fh, '+<', $ARGV[0]) or die $!; flock($fh, LOCK_SH) or die $!; $| = 1; print \"LOCKED\\n\"; usleep(10_000_000);",
            ])
            .arg(&lock_path)
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn persistent LOCK_SH holder");

        let mut ready = String::new();
        std::io::BufReader::new(holder.stdout.take().expect("stdout"))
            .read_line(&mut ready)
            .expect("read LOCKED");
        assert_eq!(ready.trim(), "LOCKED");

        let err = check_quiet_share_lock_with_backoff(&lock_path, 3, Duration::from_millis(25))
            .expect_err("persistent LOCK_SH without .holder must fail closed after backoff");
        let _ = holder.kill();
        let _ = holder.wait();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("unknown holder"),
            "expected unknown holder in `{msg}`"
        );
        assert_eq!(QUIET_SHARE_BACKOFF_RETRIES, 20);
        assert_eq!(QUIET_SHARE_BACKOFF_STEP, Duration::from_millis(250));
    }
}
