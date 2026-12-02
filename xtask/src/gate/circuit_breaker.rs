//! Bounded circuit breaker for the `t2-integration` gate stage (ADR 0135;
//! spec #4186, issue 4202).
//!
//! Halts remaining `t2-integration` member batches and downstream heavy steps
//! once any of three conditions holds:
//! 1. More than 15 **new** failing tests (excluding `ci/known-failures.toml`).
//! 2. At least 3 independent failing crates or packages (excluding known
//!    failures).
//! 3. An infrastructure fault (OOM/SIGKILL exit status, free disk below the
//!    65 GB floor, or Chromium/Docker/Podman/OS-service outage).
//!
//! Previously completed green crates still persist their HMAC-signed gate
//! records so the next attempt reuses them automatically.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context as _, Result};

use super::host::DEFAULT_MIN_FREE_GB;
use crate::environment::Environment;
use crate::junit::{self, Ending};
use crate::known_failures::{self, Entry as KnownFailure};
use crate::output;

/// Maximum number of new failing tests allowed before the `t2-integration`
/// circuit breaker trips (`> 15`, i.e., trips at 16 or more).
pub(crate) const MAX_NEW_FAILING_TESTS: usize = 15;

/// Minimum number of independent failing crates/packages that trips the
/// `t2-integration` circuit breaker (`>= 3`).
pub(crate) const MAX_FAILING_PACKAGES: usize = 3;

/// Proven infrastructure fault that immediately trips the circuit breaker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InfraFault {
    OomOrSigkill { exit_status: i32 },
    LowDiskSpace { free_gb: u64, min_free_gb: u64 },
    ServiceDown { detail: String },
}

/// Why the `t2-integration` circuit breaker tripped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TripReason {
    TooManyNewFailures {
        new_failures: usize,
        known_excluded: usize,
        limit: usize,
    },
    TooManyFailingPackages {
        packages: BTreeSet<String>,
        limit: usize,
    },
    InfrastructureFault(InfraFault),
}

impl TripReason {
    pub(crate) fn summary(&self) -> String {
        match self {
            Self::TooManyNewFailures {
                new_failures,
                known_excluded,
                limit,
            } => format!(
                "more than {limit} new failing tests ({new_failures} new, {known_excluded} known excluded)"
            ),
            Self::TooManyFailingPackages { packages, limit } => {
                let names: Vec<&str> = packages.iter().map(String::as_str).collect();
                format!(
                    "at least {limit} independent failing packages ({}: {})",
                    packages.len(),
                    names.join(", ")
                )
            }
            Self::InfrastructureFault(InfraFault::OomOrSigkill { exit_status }) => {
                format!("infrastructure fault: OOM/SIGKILL (exit status {exit_status})")
            }
            Self::InfrastructureFault(InfraFault::LowDiskSpace {
                free_gb,
                min_free_gb,
            }) => {
                format!("infrastructure fault: free disk {free_gb} GB < {min_free_gb} GB floor")
            }
            Self::InfrastructureFault(InfraFault::ServiceDown { detail }) => {
                format!("infrastructure fault: {detail}")
            }
        }
    }
}

/// Verdict of evaluating the `t2-integration` circuit breaker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BreakerDecision {
    Continue {
        new_failures: usize,
        known_excluded: usize,
        failing_packages: BTreeSet<String>,
    },
    Tripped {
        reason: TripReason,
        new_failures: usize,
        known_excluded: usize,
        failing_packages: BTreeSet<String>,
    },
}

/// Inputs inspected by [`evaluate`].
#[derive(Debug, Default)]
pub(crate) struct BreakerInput<'a> {
    pub(crate) junit_files: &'a [PathBuf],
    pub(crate) known_failures: &'a [KnownFailure],
    pub(crate) exit_statuses: &'a [i32],
    pub(crate) free_disk_gb: Option<u64>,
    pub(crate) min_free_gb: u64,
    pub(crate) log_text: Option<&'a str>,
    pub(crate) explicit_infra_fault: Option<&'a str>,
}

/// CLI arguments for `xtask gate circuit-breaker`.
#[derive(clap::Args)]
pub(crate) struct Arguments {
    /// JUnit XML files or directories of `.xml` files collected so far.
    #[arg(long)]
    junit: Vec<PathBuf>,
    /// Immutable per-invocation evidence directories containing `manifest.json` (`E1`).
    #[arg(long = "evidence-dir")]
    evidence_dirs: Vec<PathBuf>,
    /// Path to `ci/known-failures.toml` (defaults to the workspace's manifest).
    #[arg(long)]
    known_failures: Option<PathBuf>,
    /// Exit status observed from a `t2-integration` command (repeatable).
    #[arg(long = "exit-status")]
    exit_statuses: Vec<i32>,
    /// Observed free disk space in GB on the gate volume.
    #[arg(long)]
    free_disk_gb: Option<u64>,
    /// Minimum free disk space in GB (defaults to 65).
    #[arg(long, default_value_t = DEFAULT_MIN_FREE_GB)]
    min_free_gb: u64,
    /// Optional log file scanned for infrastructure fault markers.
    #[arg(long)]
    log: Option<PathBuf>,
    /// Explicit infrastructure fault reason (e.g., Chromium/Docker/OS service down).
    #[arg(long)]
    infra_fault: Option<String>,
}

/// Runs `xtask gate circuit-breaker`: prints `key=value` fields and exits 0
/// when execution may continue or 1 when the circuit breaker tripped.
pub(crate) fn run(arguments: &Arguments, environment: &Environment) -> Result<ExitCode> {
    let known = match &arguments.known_failures {
        Some(path) => {
            let resolved = environment.path(path);
            if resolved.exists() {
                let text = std::fs::read_to_string(&resolved)
                    .with_context(|| format!("reading {}", resolved.display()))?;
                known_failures::parse(&text)
                    .with_context(|| format!("parsing {}", resolved.display()))?
            } else {
                Vec::new()
            }
        }
        None => known_failures::read(&environment.root)?,
    };

    let mut junit_files = collect_xml_paths(&arguments.junit, environment)?;
    for dir in &arguments.evidence_dirs {
        let resolved_dir = environment.path(dir);
        if let Ok(manifest) = crate::junit::manifest::read_manifest(&resolved_dir) {
            junit_files.extend(crate::junit::manifest::resolved_junit_paths(
                &resolved_dir,
                &manifest,
            )?);
        }
    }
    junit_files.sort();
    junit_files.dedup();
    let log_text = match &arguments.log {
        Some(path) => {
            let resolved = environment.path(path);
            if resolved.exists() {
                Some(
                    std::fs::read_to_string(&resolved)
                        .with_context(|| format!("reading {}", resolved.display()))?,
                )
            } else {
                None
            }
        }
        None => None,
    };

    let decision = evaluate(&BreakerInput {
        junit_files: &junit_files,
        known_failures: &known,
        exit_statuses: &arguments.exit_statuses,
        free_disk_gb: arguments.free_disk_gb,
        min_free_gb: arguments.min_free_gb,
        log_text: log_text.as_deref(),
        explicit_infra_fault: arguments.infra_fault.as_deref(),
    })?;

    match decision {
        BreakerDecision::Continue {
            new_failures,
            known_excluded,
            failing_packages,
        } => {
            output::line("decision=continue");
            output::line(&format!("new_failures={new_failures}"));
            output::line(&format!("known_excluded={known_excluded}"));
            output::line(&format!("failing_packages={}", failing_packages.len()));
            Ok(ExitCode::SUCCESS)
        }
        BreakerDecision::Tripped {
            reason,
            new_failures,
            known_excluded,
            failing_packages,
        } => {
            let summary = reason.summary();
            output::line("decision=trip");
            output::line(&format!("reason={summary}"));
            output::line(&format!("new_failures={new_failures}"));
            output::line(&format!("known_excluded={known_excluded}"));
            output::line(&format!("failing_packages={}", failing_packages.len()));
            output::error(&format!("Gate circuit breaker tripped: {summary}"));
            Ok(ExitCode::from(1))
        }
    }
}

/// Evaluates whether the `t2-integration` circuit breaker should continue or
/// halt remaining work.
pub(crate) fn evaluate(input: &BreakerInput<'_>) -> Result<BreakerDecision> {
    let (new_failures, known_excluded, failing_packages, junit_infra_fault) =
        tally_failures(input.junit_files, input.known_failures)?;

    if let Some(fault) = detect_infra_fault(input).or(junit_infra_fault) {
        return Ok(BreakerDecision::Tripped {
            reason: TripReason::InfrastructureFault(fault),
            new_failures,
            known_excluded,
            failing_packages,
        });
    }

    if new_failures > MAX_NEW_FAILING_TESTS {
        return Ok(BreakerDecision::Tripped {
            reason: TripReason::TooManyNewFailures {
                new_failures,
                known_excluded,
                limit: MAX_NEW_FAILING_TESTS,
            },
            new_failures,
            known_excluded,
            failing_packages,
        });
    }

    if failing_packages.len() >= MAX_FAILING_PACKAGES {
        return Ok(BreakerDecision::Tripped {
            reason: TripReason::TooManyFailingPackages {
                packages: failing_packages.clone(),
                limit: MAX_FAILING_PACKAGES,
            },
            new_failures,
            known_excluded,
            failing_packages,
        });
    }

    Ok(BreakerDecision::Continue {
        new_failures,
        known_excluded,
        failing_packages,
    })
}

fn tally_failures(
    junit_files: &[PathBuf],
    known: &[KnownFailure],
) -> Result<(usize, usize, BTreeSet<String>, Option<InfraFault>)> {
    let mut new_failing_tests = BTreeSet::new();
    let mut known_excluded_tests = BTreeSet::new();
    let mut failing_packages = BTreeSet::new();
    let mut junit_infra_fault = None;

    for path in junit_files {
        if !path.exists() {
            continue;
        }
        let xml = std::fs::read_to_string(path)
            .with_context(|| format!("reading JUnit file {}", path.display()))?;
        let runner = junit::infer_runner(path);
        let cases = junit::test_cases(runner, &xml)
            .with_context(|| format!("parsing JUnit file {}", path.display()))?;
        for case in cases {
            if case.ending != Ending::Failed {
                continue;
            }
            if junit_infra_fault.is_none() {
                let failure_text = case.first_failure.as_ref().map_or("", |f| f.text.as_str());
                let failure_msg = case
                    .first_failure
                    .as_ref()
                    .and_then(|f| f.message.as_deref())
                    .unwrap_or("");
                junit_infra_fault = detect_infra_fault_in_log(&case.output)
                    .or_else(|| detect_infra_fault_in_log(failure_text))
                    .or_else(|| detect_infra_fault_in_log(failure_msg))
                    .map(|detail| InfraFault::ServiceDown { detail });
            }
            let test_id = canonical_test_id(&case.test);
            if is_known_failure(runner, &test_id, known) {
                known_excluded_tests.insert((runner.to_owned(), test_id));
                continue;
            }
            failing_packages.insert(package_of_test(&test_id));
            new_failing_tests.insert((runner.to_owned(), test_id));
        }
    }

    Ok((
        new_failing_tests.len(),
        known_excluded_tests.len(),
        failing_packages,
        junit_infra_fault,
    ))
}

fn detect_infra_fault(input: &BreakerInput<'_>) -> Option<InfraFault> {
    if let Some(detail) = input.explicit_infra_fault
        && !detail.trim().is_empty()
    {
        return Some(InfraFault::ServiceDown {
            detail: detail.trim().to_owned(),
        });
    }
    if let Some(&exit_status) = input
        .exit_statuses
        .iter()
        .find(|&&code| code == 137 || code == 134)
    {
        return Some(InfraFault::OomOrSigkill { exit_status });
    }
    if let Some(free_gb) = input.free_disk_gb
        && free_gb < input.min_free_gb
    {
        return Some(InfraFault::LowDiskSpace {
            free_gb,
            min_free_gb: input.min_free_gb,
        });
    }
    input
        .log_text
        .and_then(detect_infra_fault_in_log)
        .map(|detail| InfraFault::ServiceDown { detail })
}

fn collect_xml_paths(inputs: &[PathBuf], environment: &Environment) -> Result<Vec<PathBuf>> {
    let resolved: Vec<PathBuf> = inputs.iter().map(|raw| environment.path(raw)).collect();
    super::collect_xml_files(&resolved)
}

fn canonical_test_id(test: &str) -> String {
    let Some((binary, name)) = test.split_once(' ') else {
        return test.to_owned();
    };
    let clean_binary = binary
        .split_once("@stress-")
        .map_or(binary, |(base, _)| base);
    format!("{clean_binary} {name}")
}

fn is_known_failure(runner: &str, canonical: &str, known: &[KnownFailure]) -> bool {
    known
        .iter()
        .any(|entry| entry.runner == runner && entry.id == canonical)
}

fn package_of_test(test_id: &str) -> String {
    let head = test_id.split_once(' ').map_or(test_id, |(h, _)| h);
    if let Some((crate_name, _)) = head.split_once("::") {
        return crate_name.to_owned();
    }
    if let Some((first, _)) = head.split_once('/') {
        return first.to_owned();
    }
    if let Some((first, _)) = head.split_once('.') {
        return first.to_owned();
    }
    head.to_owned()
}

fn detect_infra_fault_in_log(log: &str) -> Option<String> {
    const MARKERS: [(&str, &str); 6] = [
        (
            "Cannot connect to the Docker daemon",
            "Docker daemon unavailable",
        ),
        (
            "Cannot connect to Podman",
            "Podman container engine unavailable",
        ),
        ("Chromium failed to launch", "Chromium unavailable"),
        ("GOODFETCH_OS_SERVICES=required", "OS services unavailable"),
        ("D-Bus session bus unavailable", "OS D-Bus service down"),
        ("Out of memory: Killed process", "host OOM killer fired"),
    ];
    for (needle, label) in MARKERS {
        if log.contains(needle) {
            return Some(label.to_owned());
        }
    }
    None
}
