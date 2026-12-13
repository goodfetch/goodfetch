//! `xtask pgo validate`: compares a profile-guided build against a plain build
//! using interleaved AB/BA paired blocks under the unified quiet-share host
//! lock (ADR 0057's note of 2026-11-14; tickets #4446, #4454).
//!
//! Any in-sample diagnostic workload is reported separately and NEVER gates
//! acceptance; acceptance is gated strictly on out-of-sample [`training::HELD_OUT`]
//! workloads (`HELD_OUT ∩ TRAINING == ∅`).

use std::collections::HashSet;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Result, bail};
use clap::Args;

use super::training::{self, Executables, Workload};
use crate::environment::Environment;
use crate::output;
use crate::quiet_host::{QuietHostOptions, acquire_quiet_host};
use crate::test_tools::{Tool, ToolManifest};

/// Default maximum permitted paired regression on any held-out workload before
/// `xtask pgo validate` rejects the profile-guided build.
pub(crate) const DEFAULT_MAX_REGRESSION_PCT: f64 = 2.0;

#[derive(Args)]
pub(crate) struct Arguments {
    /// The manifest of the plain build's Products (`GOODFETCH_PGO=off`).
    #[arg(long)]
    plain: PathBuf,
    /// The manifest of the profile-guided build's Products.
    #[arg(long)]
    guided: PathBuf,
    /// The manifest that names the Proving ground.
    #[arg(long)]
    proving_ground: PathBuf,
    /// Interleaved AB/BA paired blocks of each workload.
    #[arg(long, default_value_t = 9)]
    trials: u32,
    /// Maximum allowed paired delta regression (%) on any held-out workload
    /// before validation rejects the guided build (negative = speedup).
    #[arg(long, default_value_t = DEFAULT_MAX_REGRESSION_PCT)]
    max_regression_pct: f64,
    /// Explicit non-publishable dev override: still acquires the exclusive
    /// host lock, but warns instead of aborting if the host calm probe reports
    /// ambient load.
    #[arg(long)]
    allow_dev_slot: bool,
    /// Optional explicit quiet-share host lock path override.
    #[arg(long, hide = true)]
    lock_path: Option<PathBuf>,
    /// Target triple being validated (`x86_64-unknown-linux-musl` or
    /// `aarch64-unknown-linux-musl`; defaults to the host's shipped target).
    #[arg(long)]
    target: Option<String>,
}

/// Which build arm is executed in a paired block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BuildKind {
    Plain,
    Guided,
}

/// One paired AB/BA block timing for a single workload.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PairedBlock {
    pub(crate) plain_s: f64,
    pub(crate) guided_s: f64,
}

impl PairedBlock {
    /// Percentage delta `(guided - plain) / plain * 100.0` (negative = speedup).
    pub(crate) fn delta_pct(self) -> f64 {
        (self.guided_s / self.plain_s - 1.0) * 100.0
    }
}

/// All paired AB/BA block timings recorded for one workload.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct WorkloadMeasurement {
    pub(crate) workload: Workload,
    pub(crate) blocks: Vec<PairedBlock>,
}

/// Summary statistics for one workload across interleaved AB/BA blocks.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct WorkloadSummary {
    pub(crate) workload: Workload,
    pub(crate) plain_median_s: f64,
    pub(crate) guided_median_s: f64,
    /// Median of per-block paired deltas `(guided / plain - 1.0) * 100.0`.
    pub(crate) paired_delta_pct: f64,
    /// Ratio-of-medians delta `(guided_median / plain_median - 1.0) * 100.0`.
    pub(crate) median_delta_pct: f64,
}

/// Validation outcome separating non-gating in-sample diagnostics from gating
/// strictly out-of-sample held-out workloads.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ValidationVerdict {
    pub(crate) accepted: bool,
    pub(crate) in_sample: Vec<WorkloadSummary>,
    pub(crate) held_out: Vec<WorkloadSummary>,
    pub(crate) failures: Vec<String>,
}

/// Interleaved AB/BA execution order for block index `block` (0-based):
/// even blocks run `[Plain, Guided]` (AB), odd blocks run `[Guided, Plain]` (BA).
pub(crate) const fn block_order(block: u32) -> [BuildKind; 2] {
    if block.is_multiple_of(2) {
        [BuildKind::Plain, BuildKind::Guided]
    } else {
        [BuildKind::Guided, BuildKind::Plain]
    }
}

/// Runs `blocks` interleaved AB/BA paired blocks over `workloads` using `run_once`.
pub(crate) fn run_interleaved_blocks<F>(
    workloads: &[Workload],
    blocks: u32,
    mut run_once: F,
) -> Result<Vec<WorkloadMeasurement>>
where
    F: FnMut(Workload, BuildKind) -> Result<f64>,
{
    if blocks == 0 {
        bail!("--trials is at least 1");
    }
    let mut measurements: Vec<WorkloadMeasurement> = workloads
        .iter()
        .copied()
        .map(|workload| WorkloadMeasurement {
            workload,
            blocks: Vec::with_capacity(usize::try_from(blocks).unwrap_or(0)),
        })
        .collect();
    for block in 0..blocks {
        let order = block_order(block);
        for measurement in &mut measurements {
            let mut plain_s = None;
            let mut guided_s = None;
            for build in order {
                let elapsed = run_once(measurement.workload, build)?;
                match build {
                    BuildKind::Plain => plain_s = Some(elapsed),
                    BuildKind::Guided => guided_s = Some(elapsed),
                }
            }
            let (Some(plain_s), Some(guided_s)) = (plain_s, guided_s) else {
                bail!("block {block} did not record both plain and profile-guided timings");
            };
            measurement.blocks.push(PairedBlock { plain_s, guided_s });
        }
    }
    Ok(measurements)
}

/// Summarizes in-sample diagnostic and out-of-sample held-out measurements and
/// computes the acceptance verdict gated **solely** on `held_out`.
pub(crate) fn evaluate_validation(
    in_sample: &[WorkloadMeasurement],
    held_out: &[WorkloadMeasurement],
    max_regression_pct: f64,
) -> Result<ValidationVerdict> {
    if !max_regression_pct.is_finite() || max_regression_pct < 0.0 {
        bail!("--max-regression-pct must be a finite non-negative number");
    }
    if held_out.is_empty() {
        bail!("held-out validation workload set must not be empty");
    }
    let in_sample_set: HashSet<Workload> = in_sample.iter().map(|m| m.workload).collect();
    let mut held_out_set = HashSet::new();
    for measurement in held_out {
        if training::TRAINING.contains(&measurement.workload) {
            bail!(
                "held-out validation workload `{}` appears in TRAINING (train-on-test leakage)",
                measurement.workload.descriptor().id
            );
        }
        if in_sample_set.contains(&measurement.workload) {
            bail!(
                "held-out validation workload `{}` overlaps in-sample diagnostic set",
                measurement.workload.descriptor().id
            );
        }
        if !held_out_set.insert(measurement.workload) {
            bail!(
                "duplicate held-out validation workload `{}`",
                measurement.workload.descriptor().id
            );
        }
    }

    let in_sample_summaries: Vec<WorkloadSummary> = in_sample
        .iter()
        .map(summarize_workload)
        .collect::<Result<_>>()?;
    let held_out_summaries: Vec<WorkloadSummary> = held_out
        .iter()
        .map(summarize_workload)
        .collect::<Result<_>>()?;

    let mut failures = Vec::new();
    for summary in &held_out_summaries {
        if summary.paired_delta_pct > max_regression_pct {
            failures.push(format!(
                "{} regressed by {:+.1}% (paired AB/BA median delta exceeds max {:+.1}%)",
                summary.workload.name(),
                summary.paired_delta_pct,
                max_regression_pct
            ));
        }
    }

    Ok(ValidationVerdict {
        accepted: failures.is_empty(),
        in_sample: in_sample_summaries,
        held_out: held_out_summaries,
        failures,
    })
}

fn summarize_workload(measurement: &WorkloadMeasurement) -> Result<WorkloadSummary> {
    if measurement.blocks.is_empty() {
        bail!(
            "workload `{}` recorded zero paired blocks",
            measurement.workload.name()
        );
    }
    let mut plain = Vec::with_capacity(measurement.blocks.len());
    let mut guided = Vec::with_capacity(measurement.blocks.len());
    let mut paired_deltas = Vec::with_capacity(measurement.blocks.len());
    for block in &measurement.blocks {
        if !block.plain_s.is_finite()
            || block.plain_s <= 0.0
            || !block.guided_s.is_finite()
            || block.guided_s <= 0.0
        {
            bail!(
                "workload `{}` recorded non-positive or non-finite timing (plain={}, guided={})",
                measurement.workload.name(),
                block.plain_s,
                block.guided_s
            );
        }
        plain.push(block.plain_s);
        guided.push(block.guided_s);
        paired_deltas.push(block.delta_pct());
    }
    let plain_median_s = training::median(&plain);
    let guided_median_s = training::median(&guided);
    let paired_delta_pct = training::median(&paired_deltas);
    let median_delta_pct = (guided_median_s / plain_median_s - 1.0) * 100.0;
    Ok(WorkloadSummary {
        workload: measurement.workload,
        plain_median_s,
        guided_median_s,
        paired_delta_pct,
        median_delta_pct,
    })
}

/// Formats the validation report with distinct sections for non-gating
/// in-sample diagnostics and gating out-of-sample held-out workloads.
pub(crate) fn format_validation_report(
    verdict: &ValidationVerdict,
    max_regression_pct: f64,
) -> Vec<String> {
    let mut lines = Vec::new();
    if !verdict.in_sample.is_empty() {
        lines.push("pgo validate: in-sample diagnostic (non-gating):".to_owned());
        for summary in &verdict.in_sample {
            lines.push(format!(
                "  [in-sample] {}: plain {:.3} s, profile-guided {:.3} s (median {:+.1} %, paired AB/BA {:+.1} %)",
                summary.workload.name(),
                summary.plain_median_s,
                summary.guided_median_s,
                summary.median_delta_pct,
                summary.paired_delta_pct,
            ));
        }
    }
    lines.push(format!(
        "pgo validate: out-of-sample held-out (gating, max paired regression <= {max_regression_pct:.1} %):"
    ));
    for summary in &verdict.held_out {
        lines.push(format!(
            "  [held-out] {}: plain {:.3} s, profile-guided {:.3} s (median {:+.1} %, paired AB/BA {:+.1} %)",
            summary.workload.name(),
            summary.plain_median_s,
            summary.guided_median_s,
            summary.median_delta_pct,
            summary.paired_delta_pct,
        ));
    }
    if verdict.accepted {
        lines.push("pgo validate: ACCEPTED (held-out gate passed)".to_owned());
    } else {
        lines.push(format!(
            "pgo validate: REJECTED (held-out gate failed: {})",
            verdict.failures.join("; ")
        ));
    }
    lines
}

pub(crate) fn validate(arguments: &Arguments, environment: &Environment) -> Result<ExitCode> {
    if arguments.trials == 0 {
        bail!("--trials is at least 1");
    }
    if !arguments.max_regression_pct.is_finite() || arguments.max_regression_pct < 0.0 {
        bail!("--max-regression-pct must be a finite non-negative number");
    }
    let target = super::resolve_supported_target(arguments.target.as_deref())?;
    let committed_manifest = super::committed(&environment.root, &target).join(super::MANIFEST);
    if committed_manifest.is_file() {
        super::refresh::verify_training_manifest(&committed_manifest, &target)?;
    }
    training::verify_workload_disjointness()?;
    let quiet_host = QuietHostOptions {
        allow_dev_slot: arguments.allow_dev_slot,
        lock_path: arguments
            .lock_path
            .as_deref()
            .map(|path| environment.path(path)),
    };
    let _host_lock = acquire_quiet_host(&environment.root, "xtask-pgo-validate", &quiet_host)?;
    let plain = ToolManifest::read(&environment.path(&arguments.plain))?;
    let guided = ToolManifest::read(&environment.path(&arguments.guided))?;
    let proving_ground = ToolManifest::read(&environment.path(&arguments.proving_ground))?;
    let browser = training::browser();
    let proving_ground = proving_ground.path(Tool::ProvingGround)?;
    let builds = [&plain, &guided].map(|manifest| -> Result<Executables<'_>> {
        Ok(Executables {
            proving_ground,
            foxhound: manifest.path(Tool::Foxhound)?,
            collie: manifest.path(Tool::Collie)?,
            browser: &browser,
            goodfetch_variables: &environment.goodfetch_variables,
        })
    });
    let [plain, guided] = builds;
    let plain = plain?;
    let guided = guided?;
    let run_workload = |workload: Workload, build: BuildKind| match build {
        BuildKind::Plain => workload.run(&plain),
        BuildKind::Guided => workload.run(&guided),
    };
    let in_sample = run_interleaved_blocks(
        &training::IN_SAMPLE_DIAGNOSTICS,
        arguments.trials,
        run_workload,
    )?;
    let held_out = run_interleaved_blocks(&training::HELD_OUT, arguments.trials, run_workload)?;
    let verdict = evaluate_validation(&in_sample, &held_out, arguments.max_regression_pct)?;
    for line in format_validation_report(&verdict, arguments.max_regression_pct) {
        output::line(&line);
    }
    if verdict.accepted {
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::FAILURE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measurement(workload: Workload, pairs: &[(f64, f64)]) -> WorkloadMeasurement {
        WorkloadMeasurement {
            workload,
            blocks: pairs
                .iter()
                .map(|&(plain_s, guided_s)| PairedBlock { plain_s, guided_s })
                .collect(),
        }
    }

    #[test]
    fn interleaved_blocks_alternate_plain_and_guided_order_per_block() {
        let mut trace = Vec::new();
        let recorded = run_interleaved_blocks(&training::HELD_OUT, 4, |workload, build| {
            trace.push((workload, build));
            Ok(match build {
                BuildKind::Plain => 1.0,
                BuildKind::Guided => 0.9,
            })
        })
        .unwrap();

        assert_eq!(recorded.len(), training::HELD_OUT.len());
        assert_eq!(
            trace,
            vec![
                // Block 0: AB
                (Workload::HeldOutCrawl100, BuildKind::Plain),
                (Workload::HeldOutCrawl100, BuildKind::Guided),
                (Workload::HeldOutCollieDaemon, BuildKind::Plain),
                (Workload::HeldOutCollieDaemon, BuildKind::Guided),
                // Block 1: BA
                (Workload::HeldOutCrawl100, BuildKind::Guided),
                (Workload::HeldOutCrawl100, BuildKind::Plain),
                (Workload::HeldOutCollieDaemon, BuildKind::Guided),
                (Workload::HeldOutCollieDaemon, BuildKind::Plain),
                // Block 2: AB
                (Workload::HeldOutCrawl100, BuildKind::Plain),
                (Workload::HeldOutCrawl100, BuildKind::Guided),
                (Workload::HeldOutCollieDaemon, BuildKind::Plain),
                (Workload::HeldOutCollieDaemon, BuildKind::Guided),
                // Block 3: BA
                (Workload::HeldOutCrawl100, BuildKind::Guided),
                (Workload::HeldOutCrawl100, BuildKind::Plain),
                (Workload::HeldOutCollieDaemon, BuildKind::Guided),
                (Workload::HeldOutCollieDaemon, BuildKind::Plain),
            ]
        );
    }

    #[test]
    fn validation_gates_solely_on_held_out_and_ignores_in_sample_regressions() {
        let in_sample = vec![measurement(
            Workload::HttpMesh,
            &[(1.0, 1.50), (1.0, 1.45), (1.0, 1.55)],
        )];
        let held_out = vec![
            measurement(
                Workload::HeldOutCrawl100,
                &[(1.0, 0.92), (1.0, 0.94), (1.0, 0.93)],
            ),
            measurement(
                Workload::HeldOutCollieDaemon,
                &[(3.0, 2.98), (3.0, 3.00), (3.0, 2.99)],
            ),
        ];

        let verdict = evaluate_validation(&in_sample, &held_out, DEFAULT_MAX_REGRESSION_PCT)
            .expect("disjoint held-out validation must evaluate");
        assert!(
            verdict.accepted,
            "in-sample regression must not reject passing held-out workloads: {verdict:?}"
        );
        assert_eq!(verdict.failures, Vec::<String>::new());
        assert_eq!(verdict.in_sample.len(), 1);
        assert_eq!(verdict.held_out.len(), 2);
    }

    #[test]
    fn validation_rejects_held_out_regression_even_when_in_sample_improves() {
        let in_sample = vec![measurement(
            Workload::HttpMesh,
            &[(1.0, 0.70), (1.0, 0.72), (1.0, 0.71)],
        )];
        let held_out = vec![
            measurement(
                Workload::HeldOutCrawl100,
                &[(1.0, 1.08), (1.0, 1.07), (1.0, 1.09)],
            ),
            measurement(
                Workload::HeldOutCollieDaemon,
                &[(3.0, 2.99), (3.0, 3.00), (3.0, 2.98)],
            ),
        ];

        let verdict = evaluate_validation(&in_sample, &held_out, DEFAULT_MAX_REGRESSION_PCT)
            .expect("evaluation returns rejection verdict");
        assert!(!verdict.accepted);
        assert_eq!(verdict.failures.len(), 1);
        assert!(verdict.failures[0].contains("held-out 100-page crawl"));
    }

    #[test]
    fn validation_fails_closed_when_held_out_overlaps_training() {
        let in_sample = vec![measurement(Workload::HttpMesh, &[(1.0, 0.9)])];
        let leaking_held_out = vec![measurement(Workload::HttpMesh, &[(1.0, 0.9)])];

        let err = evaluate_validation(&in_sample, &leaking_held_out, DEFAULT_MAX_REGRESSION_PCT)
            .expect_err("training workload in held-out set must fail closed");
        let msg = format!("{err:#}");
        assert!(msg.contains("TRAINING"), "{msg}");
    }

    #[test]
    fn report_separates_in_sample_diagnostic_from_held_out_gate() {
        let in_sample = vec![measurement(Workload::HttpMesh, &[(1.0, 0.90)])];
        let held_out = vec![measurement(Workload::HeldOutCrawl100, &[(1.0, 0.95)])];
        let verdict = evaluate_validation(&in_sample, &held_out, DEFAULT_MAX_REGRESSION_PCT)
            .expect("verdict");

        let lines = format_validation_report(&verdict, DEFAULT_MAX_REGRESSION_PCT);
        let rendered = lines.join("\n");
        assert!(
            rendered.contains("in-sample diagnostic (non-gating):"),
            "{rendered}"
        );
        assert!(rendered.contains("[in-sample]"), "{rendered}");
        assert!(
            rendered.contains("out-of-sample held-out (gating"),
            "{rendered}"
        );
        assert!(rendered.contains("[held-out]"), "{rendered}");
        assert!(
            rendered.contains("ACCEPTED (held-out gate passed)"),
            "{rendered}"
        );
    }
}
