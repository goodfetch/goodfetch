//! What every command reads from its process, which `main` alone gathers
//! (ADR 0059): the workspace's folder, the Cargo that runs `xtask`,
//! GitHub's token, whether the host has a LazyFS build, the cap on a counts
//! benchmark's Callgrind processes, the Goodfetch
//! variables a measured executable must not inherit and the bytes the
//! environment takes in a child's arguments area.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};

/// A secret token read from the process environment whose `Debug` output never
/// prints its value (STYLE.md).
pub(crate) struct SecretToken(String);

impl SecretToken {
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("[redacted]")
    }
}

/// The variable a benchmark reads its cap on the Callgrind processes it runs
/// at once from: test support's `callgrind::bounded` reads it (#2520).
pub(crate) const CALLGRIND_AT_ONCE_VARIABLE: &str = "GOODFETCH_COUNTS_CALLGRIND_AT_ONCE";

/// Non-secret tracked gate build environment variables inspected by
/// `xtask gate host-check --explain` (`H1`, spec #4334, #4338).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TrackedBuildEnv {
    pub(crate) cargo_incremental: Option<String>,
    pub(crate) cargo_profile_dev_debug: Option<String>,
    pub(crate) cargo_profile_test_debug: Option<String>,
    pub(crate) linux_x86_64_rustflags: Option<String>,
    pub(crate) sccache_verbatim_env_deps: Option<String>,
    pub(crate) rustc_wrapper: Option<String>,
    pub(crate) goodfetch_sccache: Option<String>,
    pub(crate) tmpdir: Option<String>,
}

impl TrackedBuildEnv {
    fn from_lookup(variable: &impl Fn(&str) -> Option<OsString>) -> Self {
        let string = |name: &str| variable(name).and_then(|value| value.into_string().ok());
        Self {
            cargo_incremental: string("CARGO_INCREMENTAL"),
            cargo_profile_dev_debug: string("CARGO_PROFILE_DEV_DEBUG"),
            cargo_profile_test_debug: string("CARGO_PROFILE_TEST_DEBUG"),
            linux_x86_64_rustflags: string("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS"),
            sccache_verbatim_env_deps: string("SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS"),
            rustc_wrapper: string("RUSTC_WRAPPER"),
            goodfetch_sccache: string("GOODFETCH_SCCACHE"),
            tmpdir: string("TMPDIR"),
        }
    }
}

/// Whether `xtask counts --strace` / `--deep` fails closed when `strace` is
/// absent on Linux (`GOODFETCH_COUNTS_REQUIRE_STRACE=1`, or Linux
/// `quiet-window` T3 without `--allow-partial`; `X-09`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum StraceRequirement {
    #[default]
    Optional,
    RequiredOnLinux,
}

/// Gate resume and cache bypass flags read once from the process environment
/// (`GOODFETCH_GATE_NO_RESUME`, `GOODFETCH_GATE_FULL`; ADR 0059, `#4374`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct GateCacheEnv {
    pub(crate) no_resume: bool,
    pub(crate) full: bool,
}

/// Target-pool configuration variables read from the process environment once
/// by `main` (ADR 0059; spec #4360).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TargetPoolEnv {
    pub(crate) cache_dir: Option<PathBuf>,
    pub(crate) max_slots: Option<String>,
    pub(crate) min_free_gb: Option<String>,
    pub(crate) headroom_gb: Option<String>,
    pub(crate) symlink_mode: bool,
}

impl TargetPoolEnv {
    fn from_lookup(variable: impl Fn(&str) -> Option<OsString>) -> Self {
        Self {
            cache_dir: variable("GOODFETCH_GATE_TARGET_CACHE_DIR")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            max_slots: variable("GOODFETCH_GATE_TARGET_SLOTS")
                .and_then(|value| value.into_string().ok()),
            min_free_gb: variable("GOODFETCH_GATE_MIN_FREE_GB")
                .and_then(|value| value.into_string().ok()),
            headroom_gb: variable("GOODFETCH_GATE_TARGET_SLOT_HEADROOM_GB")
                .and_then(|value| value.into_string().ok()),
            symlink_mode: variable("GOODFETCH_GATE_TARGET_SYMLINK_MODE")
                .is_some_and(|value| value == "1"),
        }
    }
}

pub(crate) struct Environment {
    /// The names of the process's `GOODFETCH_*` variables, which a
    /// measured executable runs without, as shipped: an engine stops on one
    /// it does not know.
    pub(crate) goodfetch_variables: Vec<OsString>,
    /// The bytes the process's variables take in the area `execve` copies
    /// for a child: each name, `=`, value and NUL, and its pointer.
    pub(crate) variables_bytes: usize,
    /// The workspace's folder: the current folder.
    pub(crate) root: PathBuf,
    /// The Cargo that runs `xtask`, or the one on `PATH`.
    pub(crate) cargo: OsString,
    /// `GITHUB_TOKEN`, for GitHub's API; never taken on the command line.
    pub(crate) github_token: Option<String>,
    /// `GOODFETCH_PRIVATE_GATES_TOKEN`, the private gates App's read-only
    /// installation token (ADR 0067); never taken on the command line.
    pub(crate) private_gates_token: Option<SecretToken>,
    /// Whether `GOODFETCH_LAZYFS` names a LazyFS build, as `just
    /// lazyfs-test` sets it on Linux.
    pub(crate) lazyfs: bool,
    /// `GOODFETCH_TEST_TOOLS`, when set and non-blank: path to the test tool
    /// manifest.
    pub(crate) test_tools: Option<PathBuf>,
    /// `GOODFETCH_COUNTS_CALLGRIND_AT_ONCE`, as given: the cap on the
    /// Callgrind processes a counts benchmark runs at once (#2520).
    pub(crate) callgrind_at_once: Option<OsString>,
    /// `GOODFETCH_RELEASE_SIZE_REPORT`, when set and non-empty: the measured
    /// release size report `docs-site render` reads for `{/* release-sizes */}`
    /// (ADR 0097).
    pub(crate) release_size_report: Option<PathBuf>,
    /// `GOODFETCH_RESULTS_DIR`, when set and non-empty: persistent local JUnit
    /// history store directory (ADR 0064; spec #4186, #4203).
    pub(crate) results_dir: Option<PathBuf>,
    /// `GOODFETCH_GATE_RECORDS`, when set and non-empty: shared gate records
    /// directory (`ci/gate-records.sh`).
    pub(crate) gate_records: Option<PathBuf>,
    /// `GOODFETCH_T3_STATE`, when set and non-empty: explicit `t3-state.json`
    /// path (`ci/t3-debt.sh`).
    pub(crate) t3_state: Option<PathBuf>,
    /// `GOODFETCH_ORDER_SEED`, when set and non-empty: test order seed.
    pub(crate) order_seed: Option<String>,
    /// `GOODFETCH_DOCS_SAMPLES_EXPECTED_PRODUCTS`, when set and non-empty:
    /// expected product list for docs-samples rustdoc verification.
    pub(crate) docs_samples_expected_products: Option<String>,
    /// `GOODFETCH_STRESS_TIER`, when set and non-empty: stress tier override (`t2`/`t3`).
    pub(crate) stress_tier: Option<String>,
    /// `GOODFETCH_TEST_SEED`, when set and non-empty: `Entropy` seed.
    pub(crate) test_seed: Option<String>,
    /// `GOODFETCH_STEPS_DIR`, when set and non-empty: keep-going log directory
    /// shared with an outer runner (`ci/keep-going.sh`).
    pub(crate) steps_dir: Option<PathBuf>,
    /// `GOODFETCH_STEP`, when set and non-empty: outer keep-going step name.
    pub(crate) steps_parent: Option<String>,
    /// Whether `GOODFETCH_STEPS_LIST=1` is set (`just quick-steps`).
    pub(crate) steps_list: bool,
    /// `GOODFETCH_GATE_TIMING_FILE`, when set and non-empty: TSV timing log.
    pub(crate) gate_timing_file: Option<PathBuf>,
    /// `GOODFETCH_XTASK_BIN`, when set and non-empty: prebuilt `xtask` binary.
    pub(crate) xtask_bin: Option<PathBuf>,
    /// `GOODFETCH_GATE_CORES`, when set and valid: gate core budget override.
    pub(crate) gate_cores: Option<usize>,
    /// Gate cache & resume bypass flags (`GOODFETCH_GATE_NO_RESUME`, `GOODFETCH_GATE_FULL`).
    pub(crate) gate_cache: GateCacheEnv,
    /// Non-secret tracked gate build environment variables (`ci/gate-build-env.sh`).
    pub(crate) tracked_build_env: TrackedBuildEnv,
    /// Target-pool configuration variables (`GOODFETCH_GATE_TARGET_*`, `GOODFETCH_GATE_MIN_FREE_GB`).
    pub(crate) target_pool_env: TargetPoolEnv,
    /// Whether `CI` is set: CI runs every part, so a missing tool fails
    /// there rather than listing its part as skipped (ADR 0061).
    pub(crate) ci: bool,
    /// Strict `strace` enforcement policy for `xtask counts --strace` / `--deep` (`X-09`).
    pub(crate) strace_requirement: StraceRequirement,
    /// The folders of `PATH`, where a tool a command runs is looked for.
    pub(crate) programs: Vec<PathBuf>,
}

impl Environment {
    /// What `main` gathers from the process's `variables`, read once.
    pub(crate) fn of(variables: &[(OsString, OsString)]) -> Self {
        let variable = |name: &str| {
            variables
                .iter()
                .find(|(found, _)| found == name)
                .map(|(_, value)| value.clone())
        };
        Self {
            root: PathBuf::from("."),
            cargo: variable("CARGO").unwrap_or_else(|| OsString::from("cargo")),
            github_token: variable("GITHUB_TOKEN")
                .and_then(|token| token.into_string().ok())
                .filter(|token| !token.is_empty()),
            private_gates_token: variable("GOODFETCH_PRIVATE_GATES_TOKEN")
                .and_then(|token| token.into_string().ok())
                .filter(|token| !token.is_empty())
                .map(SecretToken),
            lazyfs: variable("GOODFETCH_LAZYFS").is_some(),
            test_tools: trimmed_path(variable("GOODFETCH_TEST_TOOLS")),
            callgrind_at_once: variable(CALLGRIND_AT_ONCE_VARIABLE),
            release_size_report: variable("GOODFETCH_RELEASE_SIZE_REPORT")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            results_dir: variable("GOODFETCH_RESULTS_DIR")
                .and_then(|value| value.into_string().ok())
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            gate_records: variable("GOODFETCH_GATE_RECORDS")
                .and_then(|value| value.into_string().ok())
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            t3_state: variable("GOODFETCH_T3_STATE")
                .and_then(|value| value.into_string().ok())
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            order_seed: variable("GOODFETCH_ORDER_SEED")
                .and_then(|value| value.into_string().ok())
                .filter(|value| !value.trim().is_empty()),
            docs_samples_expected_products: variable("GOODFETCH_DOCS_SAMPLES_EXPECTED_PRODUCTS")
                .and_then(|value| value.into_string().ok())
                .filter(|value| !value.is_empty()),
            stress_tier: variable("GOODFETCH_STRESS_TIER")
                .and_then(|value| value.into_string().ok())
                .filter(|value| !value.trim().is_empty()),
            test_seed: variable("GOODFETCH_TEST_SEED")
                .and_then(|value| value.into_string().ok())
                .filter(|value| !value.trim().is_empty()),
            steps_dir: variable("GOODFETCH_STEPS_DIR")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            steps_parent: variable("GOODFETCH_STEP")
                .and_then(|value| value.into_string().ok())
                .filter(|value| !value.is_empty()),
            steps_list: variable("GOODFETCH_STEPS_LIST").is_some_and(|value| value == "1"),
            gate_timing_file: variable("GOODFETCH_GATE_TIMING_FILE")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            xtask_bin: variable("GOODFETCH_XTASK_BIN")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            gate_cores: variable("GOODFETCH_GATE_CORES")
                .and_then(|value| value.into_string().ok())
                .and_then(|value| value.trim().parse::<usize>().ok())
                .filter(|cores| *cores > 0),
            gate_cache: GateCacheEnv {
                no_resume: is_truthy_flag(variable("GOODFETCH_GATE_NO_RESUME").as_deref()),
                full: variable("GOODFETCH_GATE_FULL").is_some_and(|value| !value.is_empty()),
            },
            tracked_build_env: TrackedBuildEnv::from_lookup(&variable),
            ci: variable("CI").is_some_and(|value| !value.is_empty()),
            strace_requirement: if is_truthy_flag(
                variable("GOODFETCH_COUNTS_REQUIRE_STRACE").as_deref(),
            ) || (variable("GOODFETCH_T3_MODE")
                .is_some_and(|value| value == "quiet-window")
                && !is_truthy_flag(variable("GOODFETCH_GATE_RUNTIME_T3_ALLOW_PARTIAL").as_deref()))
            {
                StraceRequirement::RequiredOnLinux
            } else {
                StraceRequirement::Optional
            },
            programs: variable("PATH")
                .map(|path| std::env::split_paths(&path).collect())
                .unwrap_or_default(),
            target_pool_env: TargetPoolEnv::from_lookup(variable),
            goodfetch_variables: variables
                .iter()
                .map(|(name, _)| name)
                .filter(|name| is_goodfetch(name))
                .cloned()
                .collect(),
            variables_bytes: variables
                .iter()
                .map(|(name, value)| name.len() + value.len() + 2 + size_of::<usize>())
                .sum(),
        }
    }

    /// A path given on the command line, from the workspace's folder.
    pub(crate) fn path(&self, path: &Path) -> PathBuf {
        self.root.join(path)
    }

    pub(crate) fn token(&self) -> Option<&str> {
        self.github_token.as_deref()
    }

    pub(crate) fn private_gates_token(&self) -> Option<&str> {
        self.private_gates_token.as_ref().map(SecretToken::expose)
    }

    /// Whether the program `name` is in a folder of `PATH`.
    pub(crate) fn has_program(&self, name: &str) -> bool {
        self.programs
            .iter()
            .any(|folder| folder.join(name).is_file())
    }
}

/// Parses an optional path environment variable, trimming whitespace on UTF-8
/// values and treating empty or whitespace-only values as unset.
fn trimmed_path(value: Option<OsString>) -> Option<PathBuf> {
    value.and_then(|value| match value.into_string() {
        Ok(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
        }
        Err(os) => (!os.is_empty()).then(|| PathBuf::from(os)),
    })
}

/// Whether `name` is a Goodfetch variable.
fn is_goodfetch(name: &OsStr) -> bool {
    name.to_string_lossy().starts_with("GOODFETCH_")
}

/// Whether an optional flag environment variable is set to a truthy value
/// (non-empty and not `"0"`, `"false"`, or `"no"`).
fn is_truthy_flag(value: Option<&OsStr>) -> bool {
    value.is_some_and(|raw| {
        let trimmed = raw.to_string_lossy();
        let trimmed = trimmed.trim();
        !trimmed.is_empty()
            && !trimmed.eq_ignore_ascii_case("0")
            && !trimmed.eq_ignore_ascii_case("false")
            && !trimmed.eq_ignore_ascii_case("no")
    })
}

/// Parses `MemAvailable:` from `/proc/meminfo` (KiB -> whole GiB).
pub(crate) fn parse_mem_available_gib(meminfo: &str) -> Option<u64> {
    for line in meminfo.lines() {
        if let Some(rest) = line.strip_prefix("MemAvailable:") {
            let kib: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kib / 1_048_576);
        }
    }
    None
}

/// Reads currently available host memory in whole GiB from `/proc/meminfo` on
/// Linux; returns `None` on other operating systems or if unreadable.
#[cfg_attr(
    target_os = "linux",
    expect(
        clippy::disallowed_methods,
        reason = "xtask is a synchronous CLI binary reading /proc/meminfo"
    )
)]
pub(crate) fn read_mem_available_gib() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
        parse_mem_available_gib(&meminfo)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::empty("")]
    #[case::spaces("   ")]
    #[case::tabs_and_newline("\t\n ")]
    fn goodfetch_test_tools_blank_value_is_treated_as_unset(#[case] raw: &str) {
        let env = Environment::of(&[(OsString::from("GOODFETCH_TEST_TOOLS"), OsString::from(raw))]);
        assert!(
            env.test_tools.is_none(),
            "expected blank GOODFETCH_TEST_TOOLS {raw:?} to be treated as unset, got {:?}",
            env.test_tools
        );
    }

    #[test]
    fn goodfetch_test_tools_trims_surrounding_whitespace() {
        let env = Environment::of(&[(
            OsString::from("GOODFETCH_TEST_TOOLS"),
            OsString::from("  custom/test-tools.json \n"),
        )]);
        assert_eq!(
            env.test_tools.as_deref(),
            Some(Path::new("custom/test-tools.json"))
        );
    }
}
