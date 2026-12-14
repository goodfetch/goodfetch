//! `xtask rss` measures peak resident memory across each Product's process
//! tree (ADRs 0071, 0094 and 0134). On Linux, tree PSS determines the
//! ceiling whenever available. The highest cgroup peak is reported separately.
//!
//! `measure` appends one peak per trial. For each Product, platform and
//! scenario, `check` compares the highest eligible reading with the committed
//! ceiling and `propose` requires at least 20 eligible trials. The owner
//! approves ceilings. Performance targets are advisory.

mod ceilings;
pub(crate) mod crawl;
pub(crate) mod executable;
mod measure;
pub(crate) mod page_cache;
pub(crate) mod peak;
pub(crate) mod peaks;
pub(crate) mod platform;
pub(crate) mod report;
pub(crate) mod scenario;

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Result, bail};
use clap::{Args, Subcommand};

use crate::check::{self, Finding};
use crate::environment::Environment;
use crate::output;

use scenario::Scenario;

/// The metric shared by the process probe, its text protocol and the peaks file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RssMetric {
    /// Simultaneous sum of `/proc/<pid>/smaps_rollup` `Pss` across live descendants.
    SumPss,
    /// Linux `cgroup v2` `memory.peak` fallback when no live `smaps_rollup` sample succeeded.
    CgroupMemoryPeak,
    /// macOS simultaneous sum of `proc_pid_rusage(RUSAGE_INFO_V4).ri_phys_footprint`.
    PhysFootprint,
    /// Windows simultaneous sum of per-PID working set across live descendants.
    PrivateWorkingSet,
    /// Unix last-resort fallback to `getrusage(RUSAGE_CHILDREN)` `ru_maxrss`.
    GetrusageMaxRss,
    /// Windows last-resort fallback to root child `GetProcessMemoryInfo` `PeakWorkingSetSize`.
    GetProcessMemoryInfoPeakWorkingSet,
}

impl RssMetric {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::SumPss => "sum_pss",
            Self::CgroupMemoryPeak => "cgroup_memory_peak",
            Self::PhysFootprint => "phys_footprint",
            Self::PrivateWorkingSet => "private_working_set",
            Self::GetrusageMaxRss => "getrusage_max_rss",
            Self::GetProcessMemoryInfoPeakWorkingSet => "get_process_memory_info_peak_working_set",
        }
    }

    pub(crate) fn parse(raw: &str) -> Result<Self> {
        match raw.trim() {
            "sum_pss" => Ok(Self::SumPss),
            "cgroup_memory_peak" => Ok(Self::CgroupMemoryPeak),
            "phys_footprint" => Ok(Self::PhysFootprint),
            "private_working_set" => Ok(Self::PrivateWorkingSet),
            "getrusage_max_rss" => Ok(Self::GetrusageMaxRss),
            "get_process_memory_info_peak_working_set" => {
                Ok(Self::GetProcessMemoryInfoPeakWorkingSet)
            }
            other => bail!("unknown RSS probe metric `{other}`"),
        }
    }
}

/// The ceilings file, which the owner approves (ADR 0071).
const CEILINGS_FILE: &str = "ci/rss-ceilings.toml";

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Runs each scenario on each Product's executable it runs on, as the
    /// test tool manifest names them, and appends each peak to the peaks
    /// file.
    Measure(MeasureArguments),
    /// Holds each peak of the peaks file to its ceiling, writes the JUnit
    /// file and the figures the results store keeps, and summarizes each
    /// peak beside its ceiling and its Performance target. With no ceilings
    /// file it reports and gates nothing.
    Check(CheckArguments),
    /// Proposes the ceilings from at least 20 runs of each scenario on each
    /// executable: 1.5 times the highest peak, rounded up to a whole MiB, as
    /// the ceilings file writes them.
    Propose(ProposeArguments),
    /// Runs one command as this process's only child and prints its peak
    /// resident memory as `peak-bytes=<n>`, and on Linux its executable's
    /// own file-backed pages as `executable-bytes=<n>`; with a scenario, drives the
    /// child as the scenario says. `measure` runs each scenario through it.
    #[command(hide = true)]
    Probe(ProbeArguments),
}

#[derive(Args)]
pub(crate) struct MeasureArguments {
    /// The scenarios to run; every scenario when none is named. A
    /// huge-pages crawl runs on Linux alone and is skipped elsewhere.
    #[arg(value_enum)]
    scenarios: Vec<Scenario>,
    /// The test tool manifest that names each Product's executable.
    #[arg(long)]
    tools: PathBuf,
    /// The peaks file each peak is appended to.
    #[arg(long)]
    out: PathBuf,
    /// How many times each scenario runs on each executable.
    #[arg(long, default_value_t = 1)]
    runs: u32,
    /// Where each executable's pages are when a run starts: dropped from
    /// the page cache, as at a first start, or read into it, as at a start
    /// soon after another.
    #[arg(long, value_enum, default_value_t)]
    page_cache: page_cache::PageCache,
    /// Explicit non-publishable dev override: still acquires the exclusive
    /// host lock, but warns instead of aborting if the host calm probe reports
    /// ambient load.
    #[arg(long)]
    allow_dev_slot: bool,
    /// Optional explicit quiet-share host lock path override.
    #[arg(long, hide = true)]
    lock_path: Option<PathBuf>,
}

#[derive(Args)]
pub(crate) struct CheckArguments {
    /// The peaks file.
    #[arg(long)]
    peaks: PathBuf,
    /// The ceilings file.
    #[arg(long, default_value = CEILINGS_FILE)]
    ceilings: PathBuf,
    /// The JUnit file written: one test case per Product and scenario, its
    /// peak, ceiling and target as properties.
    #[arg(long, default_value = "target/junit/rss.xml")]
    junit: PathBuf,
    /// The figures the drift check reads from the results store.
    #[arg(long, default_value = "target/junit/rss/perf-figures.json")]
    figures: PathBuf,
    /// A file the summary is also appended to, such as
    /// `GITHUB_STEP_SUMMARY`.
    #[arg(long)]
    summary: Option<PathBuf>,
}

#[derive(Args)]
pub(crate) struct ProposeArguments {
    /// The peaks file of the runs.
    #[arg(long)]
    peaks: PathBuf,
}

#[derive(Args)]
pub(crate) struct ProbeArguments {
    /// The scenario that drives the child; without one, the child runs to
    /// its end with no input.
    #[arg(long, value_enum, requires = "needs")]
    scenario: Option<Scenario>,
    /// The Product the scenario's Client needs: the executable's own.
    #[arg(long, value_parser = peaks::parse_product)]
    needs: Option<goodfetch_protocol::catalog::Product>,
    /// The address of the Proving ground a crawl crawls, `<ip>:<port>`.
    #[arg(long)]
    address: Option<String>,
    /// The program and its arguments.
    #[arg(last = true, required = true)]
    command: Vec<std::ffi::OsString>,
}

pub(crate) fn run(command: Command, environment: &Environment) -> Result<ExitCode> {
    match command {
        Command::Measure(arguments) => {
            let scenarios = if arguments.scenarios.is_empty() {
                Scenario::ALL.to_vec()
            } else {
                arguments.scenarios
            };
            let quiet_host = crate::quiet_host::QuietHostOptions {
                allow_dev_slot: arguments.allow_dev_slot,
                lock_path: arguments
                    .lock_path
                    .as_deref()
                    .map(|path| environment.path(path)),
            };
            measure::measure(
                &environment.root,
                &scenarios,
                &environment.path(&arguments.tools),
                &environment.path(&arguments.out),
                arguments.runs,
                arguments.page_cache,
                &quiet_host,
            )?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Check(arguments) => run_check(&arguments, environment),
        Command::Propose(arguments) => {
            let peaks = peaks::read(&environment.path(&arguments.peaks))?;
            let (proposal, findings) = ceilings::propose(&peaks);
            if findings.is_empty() {
                output::line(&proposal);
            }
            Ok(check::report(&findings))
        }
        Command::Probe(arguments) => {
            let resident = measure::probe(
                arguments.scenario.zip(arguments.needs),
                arguments.address.as_deref(),
                &arguments.command,
                &environment.goodfetch_variables,
            )?;
            for line in measure::format_probe_output(&resident) {
                output::line(&line);
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn run_check(arguments: &CheckArguments, environment: &Environment) -> Result<ExitCode> {
    let peaks = peaks::read(&environment.path(&arguments.peaks))?;
    let ceilings = ceilings::read(&environment.path(&arguments.ceilings))?;
    let rows = report::rows(&peaks, ceilings.as_ref());
    report::write_junit(&environment.path(&arguments.junit), &rows)?;
    report::write_figures(&environment.path(&arguments.figures), &rows)?;
    let summary = report::summary(&rows, ceilings.is_some(), &arguments.ceilings);
    output::line(&summary);
    if let Some(path) = &arguments.summary {
        output::append(&environment.path(path), &summary)?;
    }
    let findings: Vec<Finding> = rows
        .iter()
        .filter_map(|row| {
            let ceiling = row.ceiling?;
            (row.peak > ceiling).then(|| {
                Finding::new(
                    "rss-ceiling",
                    row.subject(),
                    format!(
                        "peak of {} over its ceiling of {} (ADR 0071)",
                        report::mebibytes(row.peak),
                        report::mebibytes(ceiling)
                    ),
                )
            })
        })
        .collect();
    Ok(check::report(&findings))
}
