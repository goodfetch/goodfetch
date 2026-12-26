//! The cells of the Release suite's matrix (ADR 0108): the standard hosted
//! runner each runs on, the Rust target it builds, the runtimes it tests
//! (ADR 0069) and what a minute of its runner counts in Linux-equivalent
//! minutes.

use std::fmt;

use anyhow::{Result, bail};

use crate::runtimes::Set;

use crate::rate::{Hosted, Rate, Size};

/// The Linux jobs of the Release workflow: one per architecture, whose
/// matrix is that architecture's started cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LinuxJob {
    X64,
    Arm64,
}

impl LinuxJob {
    pub(crate) const ALL: [Self; 2] = [Self::X64, Self::Arm64];

    /// The job's output that holds its matrix.
    pub(crate) fn output(self) -> &'static str {
        match self {
            Self::X64 => "linux-x64",
            Self::Arm64 => "linux-arm64",
        }
    }
}

/// How a job of a cell relates to the cell's primary test execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PrimaryTestJob {
    /// Legacy unsharded primary job named `<cell>`.
    Unsharded,
    /// Sharded primary job named `<cell> shard <index>/<total>` (`1 <= index <= total`).
    Shard { index: u32, total: u32 },
    /// Malformed `<cell> shard ...` job name that must fail closed.
    InvalidShard,
}

/// Parses `<k>/<n>` strictly where `1 <= k <= n`, with ASCII digits only and
/// no leading zeros.
fn parse_shard_spec(text: &str) -> Option<(u32, u32)> {
    let (index_raw, total_raw) = text.split_once('/')?;
    let index = parse_positive_decimal(index_raw)?;
    let total = parse_positive_decimal(total_raw)?;
    (index <= total).then_some((index, total))
}

fn parse_positive_decimal(text: &str) -> Option<u32> {
    if text.is_empty() || text.starts_with('0') || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse::<u32>().ok().filter(|&n| n >= 1)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Cell {
    LinuxX64Gnu,
    LinuxX64Musl,
    LinuxArm64Gnu,
    LinuxArm64Musl,
    WindowsX64,
    MacosArm64,
    MacosX64,
}

impl Cell {
    /// Every cell of the matrix. Windows arm64 first runs in the release
    /// pipeline (ADR 0108).
    pub(crate) const ALL: [Self; 7] = [
        Self::LinuxX64Gnu,
        Self::LinuxX64Musl,
        Self::LinuxArm64Gnu,
        Self::LinuxArm64Musl,
        Self::WindowsX64,
        Self::MacosArm64,
        Self::MacosX64,
    ];

    /// The name `just release-ci` and the workflow's `cells` input take.
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::LinuxX64Gnu => "linux-x64-gnu",
            Self::LinuxX64Musl => "linux-x64-musl",
            Self::LinuxArm64Gnu => "linux-arm64-gnu",
            Self::LinuxArm64Musl => "linux-arm64-musl",
            Self::WindowsX64 => "windows-x64",
            Self::MacosArm64 => "macos-arm64",
            Self::MacosX64 => "macos-x64",
        }
    }

    pub(crate) fn parse(key: &str) -> Result<Self> {
        match Self::ALL.into_iter().find(|cell| cell.key() == key.trim()) {
            Some(cell) => Ok(cell),
            None => bail!(
                "`{}` is not a cell; the cells are {}",
                key.trim(),
                Self::ALL.map(Self::key).join(", ")
            ),
        }
    }

    /// The runner the cell runs on: every cell on a standard hosted runner,
    /// as `release-suite.yml` names it.
    pub(crate) fn runner(self) -> Hosted {
        let rate = match self {
            Self::LinuxX64Gnu | Self::LinuxX64Musl | Self::LinuxArm64Gnu | Self::LinuxArm64Musl => {
                Rate::Linux
            }
            Self::WindowsX64 => Rate::Windows,
            Self::MacosArm64 | Self::MacosX64 => Rate::Macos,
        };
        Hosted {
            rate,
            size: Size::Standard,
        }
    }

    /// Whether the cell runs on `main` only: the macOS cells (ADR 0108).
    pub(crate) fn main_only(self) -> bool {
        matches!(self, Self::MacosArm64 | Self::MacosX64)
    }

    pub(crate) fn target(self) -> &'static str {
        match self {
            Self::LinuxX64Gnu => "x86_64-unknown-linux-gnu",
            Self::LinuxX64Musl => "x86_64-unknown-linux-musl",
            Self::LinuxArm64Gnu => "aarch64-unknown-linux-gnu",
            Self::LinuxArm64Musl => "aarch64-unknown-linux-musl",
            Self::WindowsX64 => "x86_64-pc-windows-msvc",
            Self::MacosArm64 => "aarch64-apple-darwin",
            Self::MacosX64 => "x86_64-apple-darwin",
        }
    }

    /// The set of `ci/runtimes.toml` the cell tests (ADR 0069): every
    /// runtime on Linux x64 (glibc), the ends of each line with the
    /// free-threaded builds on the other Linux cells, and the ends without
    /// them on Windows and macOS.
    pub(crate) fn runtimes(self) -> Set {
        match self {
            Self::LinuxX64Gnu => Set::ReleaseLinuxX64Gnu,
            Self::LinuxX64Musl | Self::LinuxArm64Gnu | Self::LinuxArm64Musl => Set::ReleaseLinux,
            Self::WindowsX64 | Self::MacosArm64 | Self::MacosX64 => Set::ReleaseOther,
        }
    }

    pub(crate) fn linux_job(self) -> Option<LinuxJob> {
        match self {
            Self::LinuxX64Gnu | Self::LinuxX64Musl => Some(LinuxJob::X64),
            Self::LinuxArm64Gnu | Self::LinuxArm64Musl => Some(LinuxJob::Arm64),
            Self::WindowsX64 | Self::MacosArm64 | Self::MacosX64 => None,
        }
    }

    /// The CPython lines `release-suite.yml` splits into `<cell> python <line>`
    /// jobs for this cell, matching its `ci/runtimes.toml` set (ADR 0069).
    pub(crate) fn python_lines(self) -> &'static [&'static str] {
        match self.runtimes() {
            Set::ReleaseLinuxX64Gnu => &["3.11", "3.12", "3.13", "3.14", "3.14t"],
            Set::ReleaseLinux => &["3.11", "3.14", "3.14t"],
            Set::ReleaseOther => &["3.11", "3.14"],
            Set::PreMerge | Set::Nightly => &[],
        }
    }

    /// Whether a job of a run belongs to this cell: its name is the cell's,
    /// starts with it and a space (expanded split jobs), or is one of the
    /// workflow's unexpanded hyphenated split job IDs (emitted when GitHub
    /// Actions skips a split or matrix job before expansion).
    pub(crate) fn owns_job(self, name: &str) -> bool {
        name == self.key()
            || name.strip_prefix(self.key()).is_some_and(|rest| {
                rest.starts_with(' ')
                    || matches!(
                        rest,
                        "-build"
                            | "-build-tests"
                            | "-build-bins"
                            | "-features-audit"
                            | "-python"
                            | "-rss"
                    )
            })
    }

    /// Whether `name` is a perf shard job (`<cell> perf ...`) from before
    /// counted performance gates moved to `.github/workflows/release-perf.yml`
    /// (ADRs 0071 and 0108).
    pub(crate) fn is_perf_job(self, name: &str) -> bool {
        name.strip_prefix(self.key())
            .is_some_and(|rest| rest == " perf" || rest.starts_with(" perf "))
    }

    /// Classifies `name` if it is the cell's primary test job (the unsharded
    /// cell job named `self.key()`, or one of its `<cell> shard <k>/<n>` test
    /// shards), returning `None` for build handoff or auxiliary jobs (`build`,
    /// `asan`, `docs-site`, `perf`, `skew`, `ubuntu-22.04`, `deploy smoke`,
    /// `visual`, `python`, `rss`, `features-audit`).
    pub(crate) fn primary_test_job(self, name: &str) -> Option<PrimaryTestJob> {
        if name == self.key() {
            return Some(PrimaryTestJob::Unsharded);
        }
        let rest = name.strip_prefix(self.key())?.strip_prefix(" shard ")?;
        Some(match parse_shard_spec(rest) {
            Some((index, total)) => PrimaryTestJob::Shard { index, total },
            None => PrimaryTestJob::InvalidShard,
        })
    }

    /// The name of the JUnit artifact the cell's job uploads (TESTING.md,
    /// Sharding, caching and reports), which the results store reads as the
    /// cell's configuration.
    pub(crate) fn junit_artifact(self) -> String {
        format!("junit-release-dispatch-{}-1", self.key())
    }

    /// The cell's entry in its Linux job's matrix.
    pub(crate) fn matrix_entry(self) -> serde_json::Value {
        serde_json::json!({
            "cell": self.key(),
            "target": self.target(),
            "runtimes": self.runtimes().key(),
        })
    }
}

impl fmt::Display for Cell {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.key())
    }
}

/// The cells a dispatch asks for: `all`, or cell names separated by commas.
pub(crate) fn parse_selection(text: &str) -> Result<Vec<Cell>> {
    if text.trim() == "all" || text.trim().is_empty() {
        return Ok(Cell::ALL.to_vec());
    }
    let mut cells = text
        .split(',')
        .map(Cell::parse)
        .collect::<Result<Vec<_>>>()?;
    cells.sort_unstable();
    cells.dedup();
    Ok(cells)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The workflow uploads each sharded cell's JUnit files under
    /// `junit-release-dispatch-<cell>-${{ matrix.shard }}` with
    /// `shard: [1, 2, 3, 4]`, whose shard 1 matches `Cell::junit_artifact()`.
    #[rstest::rstest]
    #[case::linux_x64_gnu(
        Cell::LinuxX64Gnu,
        "junit-release-dispatch-linux-x64-gnu-1",
        "name: junit-release-dispatch-linux-x64-gnu-${{ matrix.shard }}"
    )]
    #[case::linux_x64_musl(
        Cell::LinuxX64Musl,
        "junit-release-dispatch-linux-x64-musl-1",
        "name: junit-release-dispatch-linux-x64-musl-${{ matrix.shard }}"
    )]
    #[case::linux_arm64_gnu(
        Cell::LinuxArm64Gnu,
        "junit-release-dispatch-linux-arm64-gnu-1",
        "name: junit-release-dispatch-linux-arm64-gnu-${{ matrix.shard }}"
    )]
    #[case::linux_arm64_musl(
        Cell::LinuxArm64Musl,
        "junit-release-dispatch-linux-arm64-musl-1",
        "name: junit-release-dispatch-linux-arm64-musl-${{ matrix.shard }}"
    )]
    #[case::windows_x64(
        Cell::WindowsX64,
        "junit-release-dispatch-windows-x64-1",
        "name: junit-release-dispatch-windows-x64-${{ matrix.shard }}"
    )]
    #[case::macos_arm64(
        Cell::MacosArm64,
        "junit-release-dispatch-macos-arm64-1",
        "name: junit-release-dispatch-macos-arm64-${{ matrix.shard }}"
    )]
    #[case::macos_x64(
        Cell::MacosX64,
        "junit-release-dispatch-macos-x64-1",
        "name: junit-release-dispatch-macos-x64-${{ matrix.shard }}"
    )]
    fn each_cells_junit_artifact_is_the_one_its_job_uploads(
        #[case] cell: Cell,
        #[case] artifact: &str,
        #[case] uploaded_as: &str,
    ) {
        #[expect(
            clippy::disallowed_methods,
            reason = "a synchronous unit test reads the workflow file"
        )]
        let workflow = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../.github/workflows/release-suite.yml"),
        )
        .unwrap();

        let job_header = format!("\n  {}:\n", cell.key());
        let start = workflow
            .find(&job_header)
            .unwrap_or_else(|| panic!("missing job `{}` in release-suite.yml", cell.key()));
        let rest = &workflow[start + 1..];
        let end = rest[1..]
            .match_indices("\n  ")
            .find(|&(idx, _)| {
                let line = rest[1 + idx + 3..].lines().next().unwrap_or("");
                !line.is_empty()
                    && !line.starts_with('#')
                    && !line.starts_with(' ')
                    && line.ends_with(':')
            })
            .map_or(rest.len(), |(idx, _)| 1 + idx);
        let job_block = &rest[..end];

        assert_eq!(
            (
                cell.junit_artifact(),
                job_block.contains(uploaded_as),
                job_block.contains("shard: [1, 2, 3, 4]"),
                job_block.contains(&format!(
                    "name: {} shard ${{{{ matrix.shard }}}}/4",
                    cell.key()
                )),
            ),
            (artifact.to_owned(), true, true, true)
        );
    }

    #[test]
    fn a_split_cells_jobs_belong_to_it_and_a_longer_names_do_not() {
        assert!(Cell::MacosX64.owns_job("macos-x64 shard 1/2"));
        assert!(!Cell::LinuxX64Gnu.owns_job("linux-x64-gnux"));
        assert!(Cell::LinuxX64Gnu.owns_job("linux-x64-gnu-build"));
        assert!(Cell::LinuxX64Gnu.owns_job("linux-x64-gnu-build-tests"));
        assert!(Cell::LinuxX64Gnu.owns_job("linux-x64-gnu-build-bins"));
        assert!(Cell::LinuxX64Gnu.owns_job("linux-x64-gnu-features-audit"));
        assert!(Cell::LinuxX64Gnu.owns_job("linux-x64-gnu-python"));
        assert!(Cell::LinuxX64Gnu.owns_job("linux-x64-gnu-rss"));
        assert!(!Cell::LinuxX64Gnu.owns_job("linux-x64-gnu-other"));
        assert!(!Cell::LinuxX64Gnu.owns_job("linux-x64-gnu-perf"));
    }

    #[rstest::rstest]
    #[case::linux_x64_gnu(Cell::LinuxX64Gnu)]
    #[case::linux_x64_musl(Cell::LinuxX64Musl)]
    #[case::linux_arm64_gnu(Cell::LinuxArm64Gnu)]
    #[case::linux_arm64_musl(Cell::LinuxArm64Musl)]
    #[case::windows_x64(Cell::WindowsX64)]
    #[case::macos_arm64(Cell::MacosArm64)]
    #[case::macos_x64(Cell::MacosX64)]
    fn each_cells_python_lines_match_runtimes_toml_and_release_suite_workflow(#[case] cell: Cell) {
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        #[expect(
            clippy::disallowed_methods,
            reason = "a synchronous unit test reads ci/runtimes.toml and release-suite.yml"
        )]
        let runtimes_text =
            std::fs::read_to_string(manifest_dir.join("../ci/runtimes.toml")).unwrap();
        let runtimes: toml::Table = toml::from_str(&runtimes_text).unwrap();
        let sets = runtimes["sets"].as_table().unwrap();

        #[expect(
            clippy::disallowed_methods,
            reason = "a synchronous unit test reads release-suite.yml"
        )]
        let workflow_text =
            std::fs::read_to_string(manifest_dir.join("../.github/workflows/release-suite.yml"))
                .unwrap();
        let workflow: serde_json::Value = serde_saphyr::from_str(&workflow_text).unwrap();
        let jobs = workflow["jobs"].as_object().unwrap();

        let set_key = cell.runtimes().key();
        let from_toml: Vec<&str> = sets[set_key]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(toml::Value::as_str)
            .filter_map(|id| id.strip_prefix("cpython-"))
            .collect();
        assert_eq!(
            cell.python_lines(),
            from_toml.as_slice(),
            "Cell::python_lines for {} drifted from ci/runtimes.toml [sets.{set_key}]",
            cell.key()
        );

        let job_id = format!("{}-python", cell.key());
        let from_workflow: Vec<&str> = jobs
            .get(&job_id)
            .unwrap_or_else(|| panic!("missing `{job_id}` job in release-suite.yml"))["strategy"]
            ["matrix"]["python"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(
            cell.python_lines(),
            from_workflow.as_slice(),
            "Cell::python_lines for {} drifted from release-suite.yml job `{job_id}`",
            cell.key()
        );
    }
}
