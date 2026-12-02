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
const LAUNCHER_VARIABLES: [&str; 33] = [
    "GOODFETCH_EVIDENCE_CHUNK",
    "GOODFETCH_EVIDENCE_DIR",
    "GOODFETCH_EVIDENCE_STEP",
    "GOODFETCH_GATE_CGROUP",
    "GOODFETCH_GATE_CGROUP_DIR",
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
    "GOODFETCH_GATE_TIMINGS",
    "GOODFETCH_GATE_TIMING_FILE",
    "GOODFETCH_PYTEST_WORKERS",
    "GOODFETCH_QUICK_BASE",
    "GOODFETCH_QUIET_SHARE_LOCK",
    "GOODFETCH_QUIET_SHARE_LOCK_HELD",
    "GOODFETCH_RESULTS_DIR",
    "GOODFETCH_INVENTORY_LISTING_DIR",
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
/// the test runners, the container engines, the toolchain, the toolchains
/// rustup holds with their components, the tools no package of the system holds
/// ([`TOOLS`], [`CARGO_TOOLS`]), the Python of the project's environment, the
/// ignore files Git reads outside the tree ([`named_ignore_files`]), and each
/// filtered environment variable ([`step_variables`]). A command or a file that
/// is missing counts as such. Java is asked without its performance data file:
/// when `/tmp` is full, the JVM warns on stderr that it cannot write it, naming
/// its own process ID, and each probe would then fingerprint another host (FQ50).
pub(super) fn host_fingerprint_details(
    root: &Path,
    cargo: &OsStr,
    variables: &str,
) -> HostFingerprint {
    const PROBES: [&[&str]; 11] = [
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
    ];
    let mut inputs = Vec::new();
    let mut probe = |name: String, command: &mut Process| -> String {
        let mut hasher = Sha256::new();
        let stdout = if let Ok(output) = command.current_dir(root).output() {
            hasher.update(output.status.code().unwrap_or(-1).to_le_bytes());
            hasher.update(&output.stdout);
            hasher.update(&output.stderr);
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
    for arguments in PROBES {
        let (program, rest) = arguments.split_first().unwrap_or((&"true", &[]));
        probe(format!("probe:{program}"), Process::new(program).args(rest));
    }
    for arguments in TOOLS {
        let (program, rest) = arguments.split_first().unwrap_or((&"true", &[]));
        probe(format!("tool:{program}"), Process::new(program).args(rest));
    }
    for subcommand in ["nextest"].into_iter().chain(CARGO_TOOLS) {
        probe(
            format!("cargo-tool:{subcommand}"),
            crate::child_cargo::command(cargo).args([subcommand, "--version"]),
        );
    }
    // The fuzz-target check lists itself as skipped, and passes, on a host
    // without its pinned toolchain (ci/fuzz-check.sh), and the proofs' Miri
    // fails on one without its `miri` component (ci/proofs/run.sh).
    let toolchains = probe(
        "rustup:toolchains".to_owned(),
        Process::new("rustup").args(["toolchain", "list"]),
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
        );
    }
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
