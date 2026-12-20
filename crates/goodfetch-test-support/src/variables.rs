//! What test support reads from the process that runs a test (ADRs 0059 to
//! 0062): the running test's name, the seed and its `GOODFETCH_TEST_SEED`
//! override, the suite `just test` names in `GOODFETCH_TEST_SUITE`, the tool
//! manifest's path, the executables a skew job names, the folder Simulation
//! scenarios write their model traces into, the folder Journey variants
//! write their result documents into, the exercise records' folder with the
//! test's ID as nextest gives it, the way a runner declares `DnsNamespace`
//! comes up on it, the cap on the Callgrind children a counts benchmark runs
//! at once, what a Cargo a test starts needs to find its toolchain, and on
//! Windows the variables a child needs to start.
#![expect(
    clippy::disallowed_methods,
    reason = "test support reads the test's own variables, never a product's environment (ADR 0062)"
)]

use std::collections::BTreeMap;
use std::num::NonZeroUsize;

/// Overrides every test's seed (ADR 0060).
pub const SEED_VARIABLE: &str = "GOODFETCH_TEST_SEED";

/// The running suite, which `just test <suite>` sets (ADR 0061).
pub const SUITE_VARIABLE: &str = "GOODFETCH_TEST_SUITE";

/// The path of the test tool manifest, which `just test` writes.
pub const TOOLS_VARIABLE: &str = "GOODFETCH_TEST_TOOLS";

/// The Fault plan file a scenario's generator replays in place of
/// generating plans, which `just simulate <scenario> --plan <file>` sets
/// (ADR 0060).
pub const FAULT_PLAN_VARIABLE: &str = "GOODFETCH_FAULT_PLAN";

/// The folder a Simulation scenario writes its TLA+ model traces into, one
/// folder per model, which `just simulation` sets and validates with TLC
/// (ADR 0060); unset, a scenario keeps none.
pub const MODEL_TRACES_VARIABLE: &str = "GOODFETCH_MODEL_TRACES";

/// The path of the pinned LazyFS build, which `just lazyfs-test` sets
/// (ADR 0060).
pub const LAZYFS_VARIABLE: &str = "GOODFETCH_LAZYFS";

/// The folder each LazyFS test's folder is made in, in place of `/tmp`
/// (`TestEnv::for_lazyfs`): one where the operating system lets the user
/// mount a FUSE file system, with a short path for the home's Unix sockets.
pub const LAZYFS_FOLDER_VARIABLE: &str = "GOODFETCH_LAZYFS_FOLDER";

/// The executable a skew run of `just journeys --engine <path>` drives
/// (ADR 0066): when it is set, every Journey variant runs it in place of the
/// executable its test passes.
pub const ENGINE_VARIABLE: &str = "GOODFETCH_TEST_ENGINE";

/// The executable of a released minor that [`older_engine`] names, which a
/// skew job sets (ADR 0066).
///
/// [`older_engine`]: crate::older_engine
pub const OLDER_ENGINE_VARIABLE: &str = "GOODFETCH_TEST_OLDER_ENGINE";

/// The folder each Journey variant run also writes its result document
/// into, beside the test's own folder, which `just test` sets.
pub const RESULT_DOCUMENTS_VARIABLE: &str = "GOODFETCH_TEST_RESULT_DOCUMENTS";

/// The folder of the case logs, where a Rust test that runs a Client
/// conformance case appends its entry (ADR 0069), which `just test` sets.
pub const CASE_LOGS_VARIABLE: &str = "GOODFETCH_TEST_CASE_LOGS";

/// The folder of every test's exercise record, which `just test` sets
/// (ADR 0072).
pub const RECORDS_VARIABLE: &str = "GOODFETCH_TEST_RECORDS";

/// The way a runner declares `DnsNamespace` comes up on it, `user_namespace`
/// or `sudo`, so a silent fallback to the other fails (ADR 0067); unset, it
/// tries the first, then the second.
pub const DNS_NAMESPACE_VARIABLE: &str = "GOODFETCH_TEST_DNS_NAMESPACE";

/// The folder `ci/toxiproxy-fetch.sh` downloads the tests' copy of Toxiproxy
/// into, `~/.cache/goodfetch/toxiproxy` when unset.
pub const TOXIPROXY_DOWNLOADS_VARIABLE: &str = "GOODFETCH_TOXIPROXY_DOWNLOADS";

/// The variable naming the folder `ci/claude-code-fetch.sh` downloads the
/// tests' copy of Claude Code into, `~/.cache/goodfetch/claude-code` by
/// default.
pub const CLAUDE_CODE_DOWNLOADS_VARIABLE: &str = "GOODFETCH_CLAUDE_CODE_DOWNLOADS";

/// The variable naming the folder `ci/lightpanda-fetch.sh` downloads the
/// tests' copy of Lightpanda into, `~/.cache/goodfetch/lightpanda` by
/// default.
pub const LIGHTPANDA_DOWNLOADS_VARIABLE: &str = "GOODFETCH_LIGHTPANDA_DOWNLOADS";

/// The variable naming the folder `ci/chrome-for-testing-fetch.sh`
/// downloads the tests' copy of the pinned Chrome for Testing build's
/// archive into, `~/.cache/goodfetch/chrome-for-testing` by default.
pub const CHROME_FOR_TESTING_DOWNLOADS_VARIABLE: &str = "GOODFETCH_CHROME_FOR_TESTING_DOWNLOADS";

/// The variable naming the folder `ci/local-models-fetch.sh` downloads the
/// pinned local model servers (llama.cpp server, Ollama) and small CPU GGUF
/// model into, `~/.cache/goodfetch/local-models` by default (ADR 0065).
pub const LOCAL_MODELS_DOWNLOADS_VARIABLE: &str = "GOODFETCH_LOCAL_MODELS_DOWNLOADS";

/// The most Callgrind children a counts benchmark runs at once, below its
/// own bound of half the cores, at most eight: `xtask counts
/// --callgrind-at-once` sets it, or the host's environment does (#2520).
pub const CALLGRIND_AT_ONCE_VARIABLE: &str = "GOODFETCH_COUNTS_CALLGRIND_AT_ONCE";

/// Set under a mutation run (`ci/mutants.sh`) so a failed test removes its
/// folder on teardown instead of keeping it and printing
/// `goodfetch-test-folder-kept=` (#2251).
pub const DROP_KEPT_FOLDER_VARIABLE: &str = "GOODFETCH_TEST_DROP_KEPT_FOLDER";

/// Set where the tests run with no GUI session, as the Release suite's
/// macOS cells do on a runner started in the Background session (#3224):
/// Chrome for Testing's full build cannot start headless there, so each
/// test's user configuration sets `browser.headless_shell`, its Browser
/// cache holds the shell, and a test that needs the full build skips.
pub const NO_GUI_SESSION_VARIABLE: &str = "GOODFETCH_TEST_NO_GUI_SESSION";

/// Activates `T3` rotating-seed Swarm Testing in generative Simulation
/// fault-plan scenarios (`=1`; ADR 0060, spec `#4188` / `#4216`).
pub const SWARM_T3_VARIABLE: &str = "GOODFETCH_SWARM_T3";

/// Activates `T3` rotating-seed extended `proptest` exploration (`=1`;
/// spec `#4188` / `#4216`).
pub const PROPTEST_ROTATING_VARIABLE: &str = "GOODFETCH_PROPTEST_ROTATING";

/// Case-count override read only during `T3` rotating `proptest` exploration
/// (clamped to `>= 256`; ignored in `T1`/`T2`, ADR 0060 / `#4216`).
pub const PROPTEST_CASES_VARIABLE: &str = "PROPTEST_CASES";

/// Where Playwright keeps its browsers when it is not its default folder
/// (the CI image sets it), from which the tests' Browser cache takes the
/// Chrome for Testing build Playwright pins.
pub(crate) const PLAYWRIGHT_BROWSERS_VARIABLE: &str = "PLAYWRIGHT_BROWSERS_PATH";

/// The user's folders, under which Playwright's default folder is: `HOME`
/// on macOS and Linux, `LOCALAPPDATA` on Windows.
pub(crate) const USER_FOLDER_VARIABLES: [&str; 2] = ["HOME", "LOCALAPPDATA"];

/// What a Cargo a test starts needs to find its toolchain, since the test's
/// map clears the environment and gives `HOME` a folder of its own: the
/// `PATH` of the running test, Cargo's and rustup's homes, the toolchain
/// rustup picked for the test's own build, and any explicit MSVC target
/// linker overrides.
pub(crate) const TOOLCHAIN_VARIABLES: [&str; 6] = [
    "PATH",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    "CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER",
    "CARGO_TARGET_AARCH64_PC_WINDOWS_MSVC_LINKER",
];

/// The user's own folder on Windows, under which Cargo's and rustup's homes
/// are when no variable names them; `HOME` on macOS and Linux.
pub(crate) const WINDOWS_USER_VARIABLE: &str = "USERPROFILE";

/// The binary ID of the test nextest runs (`<package>::<target>`).
pub(crate) const BINARY_ID_VARIABLE: &str = "NEXTEST_BINARY_ID";

/// The name of the test nextest runs, within its binary.
pub(crate) const TEST_NAME_VARIABLE: &str = "NEXTEST_TEST_NAME";

/// Where an executable built for coverage writes its profile: cargo-llvm-cov
/// sets it under `just coverage` (ADR 0072), and each executable a test
/// starts gets it.
pub(crate) const COVERAGE_VARIABLE: &str = "LLVM_PROFILE_FILE";

/// What Windows needs in a child's environment to start a process, locate MSVC
/// build tools (`link.exe`, COM `SetupConfiguration` / `vswhere.exe`, Windows
/// SDK headers/libs), and reuse the `uv` cache without falling back to Git
/// Bash's `/usr/bin/link.exe`.
pub(crate) const WINDOWS_VARIABLES: [&str; 22] = [
    "SystemRoot",
    "ComSpec",
    "PATHEXT",
    "ProgramData",
    "ALLUSERSPROFILE",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "CommonProgramFiles",
    "CommonProgramFiles(x86)",
    "SystemDrive",
    "WINDIR",
    "PROCESSOR_ARCHITECTURE",
    "VCINSTALLDIR",
    "VCToolsInstallDir",
    "VCToolsVersion",
    "VSINSTALLDIR",
    "VSCMD_ARG_TGT_ARCH",
    "WindowsSdkDir",
    "WindowsSDKVersion",
    "LIB",
    "INCLUDE",
    "UV_CACHE_DIR",
];

/// Additional Windows variables a Cargo child needs (`TEMP`/`TMP` for
/// `rustc`/`link.exe` scratch files and `LOCALAPPDATA` for Visual Studio /
/// SDK discovery), forwarded only to Cargo processes so other `TestEnv`
/// children remain isolated from the host user's temp and app-data folders.
pub(crate) const WINDOWS_CARGO_VARIABLES: [&str; 3] = ["TEMP", "TMP", "LOCALAPPDATA"];

/// The largest seed: every language reads a JSON integer up to 2^53 - 1
/// exactly, so a seed in a description is the same number in each.
pub const MAX_SEED: u64 = (1 << 53) - 1;

/// The variables test support reads, taken once from the process or given
/// by a test of test support itself.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Variables {
    values: BTreeMap<String, String>,
}

impl Variables {
    /// The variables of the running process that test support reads; one
    /// that is not Unicode counts as absent.
    pub fn from_process() -> Self {
        [
            SEED_VARIABLE,
            SUITE_VARIABLE,
            TOOLS_VARIABLE,
            FAULT_PLAN_VARIABLE,
            MODEL_TRACES_VARIABLE,
            LAZYFS_VARIABLE,
            LAZYFS_FOLDER_VARIABLE,
            RESULT_DOCUMENTS_VARIABLE,
            CASE_LOGS_VARIABLE,
            ENGINE_VARIABLE,
            OLDER_ENGINE_VARIABLE,
            RECORDS_VARIABLE,
            BINARY_ID_VARIABLE,
            TEST_NAME_VARIABLE,
            COVERAGE_VARIABLE,
            DNS_NAMESPACE_VARIABLE,
            CALLGRIND_AT_ONCE_VARIABLE,
            PLAYWRIGHT_BROWSERS_VARIABLE,
            NO_GUI_SESSION_VARIABLE,
            DROP_KEPT_FOLDER_VARIABLE,
            TOXIPROXY_DOWNLOADS_VARIABLE,
            CLAUDE_CODE_DOWNLOADS_VARIABLE,
            LIGHTPANDA_DOWNLOADS_VARIABLE,
            CHROME_FOR_TESTING_DOWNLOADS_VARIABLE,
            SWARM_T3_VARIABLE,
            PROPTEST_ROTATING_VARIABLE,
            PROPTEST_CASES_VARIABLE,
        ]
        .into_iter()
        .chain(USER_FOLDER_VARIABLES)
        .chain(TOOLCHAIN_VARIABLES)
        .chain([WINDOWS_USER_VARIABLE])
        .chain(WINDOWS_VARIABLES)
        .chain(WINDOWS_CARGO_VARIABLES)
        .filter_map(|name| std::env::var(name).ok().map(|value| (name, value)))
        .collect()
    }

    /// One variable's value.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }

    /// The seed of the test with this full name: a hash of the name, so two
    /// tests never share a stream, unless `GOODFETCH_TEST_SEED` overrides it.
    pub fn seed(&self, test: &str) -> Result<u64, SeedError> {
        let Some(value) = self.get(SEED_VARIABLE) else {
            return Ok(name_hash(test) >> 11);
        };
        let seed: u64 = value.parse().map_err(|_| SeedError::NotANumber)?;
        if seed > MAX_SEED {
            return Err(SeedError::TooLarge);
        }
        Ok(seed)
    }

    /// The running suite: `GOODFETCH_TEST_SUITE`, or the Quick suite when it
    /// is absent, so a test run by hand never takes more cases than Quick.
    pub fn suite(&self) -> Result<Suite, SuiteError> {
        match self.get(SUITE_VARIABLE) {
            None | Some("quick") => Ok(Suite::Quick),
            Some("pre-merge") => Ok(Suite::PreMerge),
            Some("release") => Ok(Suite::Release),
            Some(other) => Err(SuiteError {
                value: other.to_owned(),
            }),
        }
    }

    /// Whether the tests run with no GUI session:
    /// `GOODFETCH_TEST_NO_GUI_SESSION` is set, to any value.
    pub fn no_gui_session(&self) -> bool {
        self.get(NO_GUI_SESSION_VARIABLE).is_some()
    }

    /// Whether a failed test's teardown removes its folder instead of keeping
    /// it: `GOODFETCH_TEST_DROP_KEPT_FOLDER` is set to a non-empty value other
    /// than `"0"` (#2251).
    pub fn drop_kept_folder(&self) -> bool {
        self.get(DROP_KEPT_FOLDER_VARIABLE)
            .is_some_and(|value| !value.is_empty() && value != "0")
    }

    /// The cap on the Callgrind children a counts benchmark runs at once:
    /// `GOODFETCH_COUNTS_CALLGRIND_AT_ONCE`, or none when it is absent.
    pub fn callgrind_at_once(&self) -> Result<Option<NonZeroUsize>, CallgrindAtOnceError> {
        self.get(CALLGRIND_AT_ONCE_VARIABLE)
            .map(|value| {
                value.parse().map_err(|_| CallgrindAtOnceError {
                    value: value.to_owned(),
                })
            })
            .transpose()
    }

    /// Whether `T3` Swarm Testing is enabled (`GOODFETCH_SWARM_T3=1`).
    #[must_use]
    pub fn swarm_t3(&self) -> bool {
        self.get(SWARM_T3_VARIABLE)
            .is_some_and(|value| value.trim() == "1")
    }

    /// Whether `T3` rotating `proptest` exploration is enabled
    /// (`GOODFETCH_PROPTEST_ROTATING=1`).
    #[must_use]
    pub fn proptest_rotating(&self) -> bool {
        self.get(PROPTEST_ROTATING_VARIABLE)
            .is_some_and(|value| value.trim() == "1")
    }

    /// Parses `PROPTEST_CASES` when present, failing fast on non-positive or
    /// non-integer values.
    pub fn proptest_cases(&self) -> Result<Option<u32>, ProptestCasesError> {
        self.get(PROPTEST_CASES_VARIABLE)
            .map(|raw| {
                let trimmed = raw.trim();
                let parsed: u32 = trimmed.parse().map_err(|_| ProptestCasesError {
                    value: raw.to_owned(),
                })?;
                if parsed == 0 {
                    return Err(ProptestCasesError {
                        value: raw.to_owned(),
                    });
                }
                Ok(parsed)
            })
            .transpose()
    }

    /// Derives a distinct per-test rotating seed for `T3` exploration by
    /// mixing the rotating base seed (`GOODFETCH_TEST_SEED` if set, otherwise
    /// a process-wide rotating seed drawn once from wall time) with
    /// `name_hash(test)`, masked to `MAX_SEED`.
    pub fn rotating_seed(&self, test: &str) -> Result<u64, SeedError> {
        let base = if self.get(SEED_VARIABLE).is_some() {
            self.seed(test)?
        } else {
            process_rotating_seed()
        };
        let mixed = name_hash(test)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
            .wrapping_add(base);
        Ok((mixed ^ (mixed >> 11)) & MAX_SEED)
    }
}

fn process_rotating_seed() -> u64 {
    static SEED: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *SEED.get_or_init(|| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1_u64, |d| u64::try_from(d.as_nanos()).unwrap_or(1));
        let pid = u64::from(std::process::id());
        let seed = ((nanos ^ pid.wrapping_mul(0x517c_c1b7_2722_0a95)) & MAX_SEED).max(1);
        #[expect(
            clippy::print_stderr,
            reason = "prints the rotating proptest seed once per process for replay (ADR 0060)"
        )]
        {
            eprintln!("goodfetch-proptest-rotating-seed={seed}");
        }
        seed
    })
}

impl<K: Into<String>, V: Into<String>> FromIterator<(K, V)> for Variables {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(pairs: I) -> Self {
        Self {
            values: pairs
                .into_iter()
                .map(|(name, value)| (name.into(), value.into()))
                .collect(),
        }
    }
}

/// 64-bit FNV-1a: fixed by its definition, unlike the standard library's
/// hasher, so a test's seed is the same on every Rust version.
fn name_hash(name: &str) -> u64 {
    name.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// The full name of the running test: libtest names each test's thread
/// after it (`module::test`).
pub fn current_test() -> String {
    std::thread::current()
        .name()
        .unwrap_or("unnamed test")
        .to_owned()
}

/// The folder of the case logs, which `just test` names in
/// `GOODFETCH_TEST_CASE_LOGS`: a Rust test passes it to
/// `ClientCaseRun::start`, which keeps no entry when it is absent (ADR 0069).
pub fn case_logs() -> Option<std::path::PathBuf> {
    Variables::from_process()
        .get(CASE_LOGS_VARIABLE)
        .map(std::path::PathBuf::from)
}

/// The folder of the model traces, which `just simulation` names in
/// `GOODFETCH_MODEL_TRACES`: a Simulation scenario writes the trace of its
/// run into its model's folder there, and keeps none when it is absent
/// (ADR 0060).
pub fn model_traces() -> Option<std::path::PathBuf> {
    Variables::from_process()
        .get(MODEL_TRACES_VARIABLE)
        .map(std::path::PathBuf::from)
}

/// One of the three suites (ADR 0061).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Suite {
    /// The Quick suite, also every run by hand.
    Quick,
    /// The Pre-merge suite.
    PreMerge,
    /// The Release suite.
    Release,
}

impl Suite {
    /// Its name as `just test` and `GOODFETCH_TEST_SUITE` write it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Quick => "quick",
            Self::PreMerge => "pre-merge",
            Self::Release => "release",
        }
    }
}

/// Why `GOODFETCH_TEST_SEED` cannot be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SeedError {
    /// It is no unsigned integer.
    #[error("{SEED_VARIABLE} is not an unsigned integer")]
    NotANumber,
    /// It is above 2^53 - 1, which not every language reads exactly.
    #[error("{SEED_VARIABLE} is above {MAX_SEED}, the largest seed every language reads exactly")]
    TooLarge,
}

/// `GOODFETCH_TEST_SUITE` names no suite.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{SUITE_VARIABLE} is `{value}`, not quick, pre-merge or release")]
#[non_exhaustive]
pub struct SuiteError {
    /// The value it holds.
    pub value: String,
}

/// `GOODFETCH_COUNTS_CALLGRIND_AT_ONCE` is no whole number of 1 or more.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{CALLGRIND_AT_ONCE_VARIABLE} is `{value}`, not a whole number of 1 or more")]
#[non_exhaustive]
pub struct CallgrindAtOnceError {
    /// The value it holds.
    pub value: String,
}

/// `PROPTEST_CASES` is no whole number of 1 or more.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{PROPTEST_CASES_VARIABLE} is `{value}`, not a whole number of 1 or more")]
#[non_exhaustive]
pub struct ProptestCasesError {
    /// The value it holds.
    pub value: String,
}

#[cfg(test)]
mod tests;
