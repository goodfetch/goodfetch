//! `xtask perf`: each change's Performance budget (ADR 0071, as amended by
//! ADRs 0087, 0094, 0133 and 0134). Only counted figures gate a change:
//! instructions and heap metrics per benchmark, measured by gungraun under
//! Callgrind and DHAT, and the brotli bytes of each size-limit entry. The
//! base and the head are measured in one job on one runner, so the runner's
//! CPU cancels out; `compare` then holds each figure to its threshold over
//! the base's and to its ceiling, and writes one table. Until M1's
//! optimization pass a figure past either is a note that fails nothing
//! (`budget::GATING`, ADR 0134 as amended on 2026-10-22); a broken
//! measurement still fails. Each figure is also held to a pinned reference
//! build (`reference`, ADR 0140), which follows `GATING` per ADR 0140's note
//! of 2026-12-09 while broken reference measurements still fail and unneeded
//! acceptances are informational notes.

mod admission;
mod budget;
mod bundle;
mod ceilings;
mod checkpoint_series;
mod compare;
mod drift;
mod figure;
mod figures;
mod gungraun;
mod measure;
mod protocol;
mod pull_request;
mod reference;
mod reference_cache;
mod table;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Result;
use clap::{Args, Subcommand};

use crate::check::{self, Finding};
use crate::environment::Environment;
use crate::{github, output};

use budget::Gating;
use compare::{Row, Verdict};

// The figures `xtask rss check` saves for the drift check, in the same file.
/// Each absolute ceiling's benchmark or entry and its number, which the
/// register check compares with the Quality register (ADR 0140).
pub(crate) fn ceiling_limits() -> impl Iterator<Item = (&'static str, u64)> {
    budget::ceilings().map(budget::Ceiling::limit)
}

pub(crate) use budget::with_valgrind_tolerance;
pub(crate) use figure::{Figure, Measured};
pub(crate) use figures::{Figures, Recorded};
pub(crate) use gungraun::read as read_gungraun_summaries;
pub(crate) use measure::gungraun_output;
pub(crate) use reference::PIN_FILE as REFERENCE_FILE;

/// The file that holds the absolute ceilings, relative to the repository.
pub(crate) const BUDGET_FILE: &str = "xtask/src/perf/budget.rs";

/// Companion workspace package selected alongside every `--profile bench`
/// build in `xtask counts` and `xtask perf` (example builds in `Bench` /
/// `BenchCallgrindNames` and gungraun `cargo bench` targets) so Cargo resolver
/// 3 unifies features identically across all of them and `sccache` serves the
/// second compile (#3411).
///
/// `goodfetch-dev-workspace-hack` unifies every registry crate except the
/// vendored `reqwest` fork (excluded in `.config/hakari.toml` so
/// `cargo fmt --all` does not traverse `vendor/reqwest`). Selecting
/// `goodfetch-crawl` (which depends on `goodfetch-fetch-tier` -> `reqwest`
/// with `http2` and `rustls-no-provider`, and declares no `counts` example or
/// `instructions`/`heap` bench of its own) unifies `reqwest` and its
/// transitive dependents (`rmcp`, `goodfetch-dev-workspace-hack`,
/// `goodfetch-test-support`) with zero extra compiled targets and zero
/// changes to `goodfetch-engine`'s library features.
pub(crate) const BENCH_FEATURE_UNIFIER_PACKAGE: &str = "goodfetch-crawl";

/// Manifest path of [`BENCH_FEATURE_UNIFIER_PACKAGE`] relative to the workspace
/// root, used by `xtask perf` to include the unifier only in workspaces that
/// contain it.
pub(crate) const BENCH_FEATURE_UNIFIER_MANIFEST: &str =
    "crates/foxhound/goodfetch-crawl/Cargo.toml";

/// The crates whose benchmarks an absolute ceiling reads, so a change to the
/// ceilings selects their bench targets (`xtask affected`).
pub(crate) fn ceilinged_crates() -> std::collections::BTreeSet<&'static str> {
    budget::ceilings()
        .flat_map(budget::Ceiling::subjects)
        .filter_map(|subject| subject.split_once('/').map(|(package, _)| package))
        .filter(|package| *package != "size-limit")
        .collect()
}

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Before the deny: moves the base's kept worktree (target/perf-base-tree)
    /// to the base, checking it out the first time, and builds the base's and
    /// the head's (the workspace's) selected bench targets.
    Build {
        /// The base: the merge base locally, the base branch's head in the
        /// pull-request tier, the group's base in the merge queue.
        #[arg(long)]
        base: String,
        /// `<crate>/<bench target>`s, separated by spaces or commas, as
        /// `xtask affected` prints them in `bench-targets`.
        #[arg(long, default_value = "")]
        bench_targets: String,
        /// All `<crate>/<bench target>`s selected across every shard on `HEAD`
        /// (space- or comma-separated). When given, crates split across shards
        /// build only this shard's base targets plus any removed/renamed base
        /// targets owned by the shard holding the crate's lexicographically
        /// first target in `--all-head-targets` (ADR 0134).
        #[arg(long)]
        all_head_targets: Option<String>,
        /// Optional gate records directory for `perf.base` walkback to the
        /// last green full/T3 commit (amended ADR 0071).
        #[arg(long)]
        records: Option<PathBuf>,
        /// Optional path to the strictly host-local drift-reference cache JSON
        /// (defaults to `<target_dir>/perf-reference-cache.json`).
        #[arg(long)]
        reference_cache: Option<PathBuf>,
        /// Optional host fingerprint JSON override (for deterministic tests).
        #[arg(long, hide = true)]
        host_fingerprint: Option<String>,
        /// Optional available host memory override in GiB (for deterministic tests).
        #[arg(long, hide = true, value_name = "GIB")]
        mem_available_gib: Option<u64>,
    },
    /// Under the deny: measures the base's bench targets at once, then the
    /// head's, as `build` planned, then compares them like `compare`, saving
    /// the head's figures and every report into target/junit/.
    Run {
        /// The pull request's acceptance, as `pull-request` saved it.
        #[arg(long)]
        pull_request: Option<PathBuf>,
        /// The job's summary page (`GITHUB_STEP_SUMMARY`).
        #[arg(long)]
        summary: Option<PathBuf>,
        /// Optional path to the strictly host-local drift-reference cache JSON.
        #[arg(long)]
        reference_cache: Option<PathBuf>,
        /// Optional host fingerprint JSON override (for deterministic tests).
        #[arg(long, hide = true)]
        host_fingerprint: Option<String>,
        /// Budget gating mode (defaults to `budget::GATING`, `informational`
        /// under X20 until `#1933`; pass `enforced` for D3 on-demand, `#1933`,
        /// or Release checkpoints).
        #[arg(long, value_enum, default_value_t = budget::GATING)]
        gating: Gating,
    },
    /// Holds the measured figures to their thresholds over the base's and to
    /// their ceilings, and writes the table.
    Compare(Box<Reports>),
    /// Saves what a pull request's "Performance change" section and its
    /// acceptance comments accept, for a later `compare` under the deny.
    #[command(group(clap::ArgGroup::new("pull").required(true).args(["number", "commit"])))]
    PullRequest {
        /// The pull request's number.
        #[arg(long)]
        number: Option<u64>,
        /// A commit of `main`: the pull request that merged it.
        #[arg(long)]
        commit: Option<String>,
        #[command(flatten)]
        github: github::Arguments,
        #[arg(long)]
        save: PathBuf,
    },
    /// Compares `main`'s latest figures in the results store with the last
    /// release's, and opens or updates one `needs-triage` issue per figure
    /// that drifted.
    Drift {
        /// The results store's checkout.
        #[arg(long)]
        store: PathBuf,
        #[command(flatten)]
        github: github::Arguments,
    },
    /// Appends one manual, milestone, or gate-timing checkpoint to the
    /// persisted `HostIdentityHard`-keyed series in
    /// `goodfetch/local-controlled-reports` (amended ADR 0071, zero crons).
    Checkpoint {
        /// Whether this checkpoint is `manual`, `milestone`, or `gate-timing`.
        #[arg(long, value_enum, default_value_t = checkpoint_series::CheckpointKind::Manual)]
        kind: checkpoint_series::CheckpointKind,
        /// Commit SHA recorded for the checkpoint (defaults to `HEAD`).
        #[arg(long)]
        commit: Option<String>,
        /// Optional `perf-figures.json` produced by `xtask perf run` to ingest.
        #[arg(long)]
        figures: Option<PathBuf>,
        /// Optional `goodfetch-gate-timings.jsonl` file to ingest idempotently
        /// for longitudinal gate drift and cost-per-merge reporting.
        #[arg(long)]
        gate_timings: Option<PathBuf>,
        /// Explicit `<metric_id>=<value>` pairs to record (repeatable).
        #[arg(long = "metric", value_name = "ID=VALUE")]
        metrics: Vec<String>,
        /// Optional path to the append-only checkpoint JSONL series (defaults
        /// to `<local-controlled-reports>/performance-series/<host_hard_hash>/perf-checkpoints.jsonl`).
        #[arg(long)]
        series: Option<PathBuf>,
    },
    /// Runs a read-only Apache Otava / E-Divisive change-point scan over the
    /// persisted `HostIdentityHard`-keyed checkpoint series (active once at
    /// least 15 checkpoints exist per host) with BH/BY FDR control and
    /// optional gate-timing drift and cost-per-merge reporting.
    DriftScan {
        /// Optional path to a checkpoint JSONL file or `performance-series/`
        /// directory (defaults to `<local-controlled-reports>/performance-series`).
        #[arg(long)]
        series: Option<PathBuf>,
        /// Optional `goodfetch-gate-timings.jsonl` file to include on demand
        /// in longitudinal drift and cost-per-merge reporting (read-only).
        #[arg(long)]
        gate_timings: Option<PathBuf>,
        /// Significance / FDR threshold (default 0.05).
        #[arg(long, default_value_t = checkpoint_series::DEFAULT_ALPHA)]
        alpha: f64,
        /// Permutation count for change-point testing (default 3,839).
        #[arg(long, default_value_t = checkpoint_series::DEFAULT_PERMUTATIONS)]
        permutations: usize,
        /// Multiplicity control policy (`bh` or `by`, default `bh`).
        #[arg(long, value_enum, default_value_t = checkpoint_series::FdrMethod::Bh)]
        fdr: checkpoint_series::FdrMethod,
        /// Change-point detector backend (`auto`, `otava`, or `builtin`).
        #[arg(long, value_enum, default_value_t = checkpoint_series::DetectorBackend::Auto)]
        detector: checkpoint_series::DetectorBackend,
        /// Optional host hourly rate in USD for estimated cost-per-merge reporting.
        #[arg(long)]
        hourly_rate_usd: Option<f64>,
        /// Emit the scan report as JSON instead of human-readable text.
        #[arg(long)]
        json: bool,
    },
    /// Prints the 16-hex `HostFingerprint::cache_key_hash` for the current host,
    /// used to key CI `perf-ref-*` caches after Valgrind and `gungraun-runner`
    /// are installed.
    CacheKey {
        /// Optional host fingerprint JSON override (for deterministic tests).
        #[arg(long, hide = true)]
        host_fingerprint: Option<String>,
    },
}

/// What `compare` reads, each path relative to the workspace.
#[derive(Args)]
#[command(group(clap::ArgGroup::new("reports").required(true).multiple(true).args(["gungraun", "size_head", "protocol_head"])))]
pub(crate) struct Reports {
    /// gungraun's JSON summaries of the head (repeatable); joined with
    /// `--gungraun-base` in `xtask` when given, or read standalone with legacy
    /// `--baseline=base` `old` values when `--gungraun-base` is omitted.
    #[arg(long)]
    gungraun: Vec<PathBuf>,
    /// gungraun's JSON summaries of the base (repeatable): joined with
    /// `--gungraun` on `(benchmark_id, figure)` (amended ADR 0071), and a
    /// ceiling whose benchmark the base measured fails when the head lacks it.
    #[arg(long)]
    gungraun_base: Vec<PathBuf>,
    /// size-limit's `--json` report of the base.
    #[arg(long, requires = "size_head")]
    size_base: Option<PathBuf>,
    /// size-limit's `--json` report of the head.
    #[arg(long)]
    size_head: Option<PathBuf>,
    /// MCP protocol wire-byte counts of the base.
    #[arg(long, requires = "protocol_head")]
    protocol_base: Option<PathBuf>,
    /// MCP protocol wire-byte counts of the head.
    #[arg(long)]
    protocol_head: Option<PathBuf>,
    /// The folder of the new benchmarks' admission runs, one gungraun
    /// report (`*.jsonl`) per run of one build.
    #[arg(long)]
    admission: Option<PathBuf>,
    /// The pull request's acceptance, as `pull-request` saved it; with
    /// none, every tripped figure is reported, as `budget::GATING` decides.
    #[arg(long)]
    pull_request: Option<PathBuf>,
    /// gungraun's JSON summaries of the pinned reference build (repeatable);
    /// with neither this nor `--reference-size`, `drift.reference` reports
    /// that it has not run.
    #[arg(long)]
    reference_gungraun: Vec<PathBuf>,
    /// size-limit's `--json` report of the pinned reference build.
    #[arg(long)]
    reference_size: Option<PathBuf>,
    /// MCP protocol wire-byte counts of the pinned reference build.
    #[arg(long)]
    reference_protocol: Option<PathBuf>,
    /// The job's summary page (`GITHUB_STEP_SUMMARY`), which gets the
    /// table too.
    #[arg(long)]
    summary: Option<PathBuf>,
    /// Where to save the head's figures for the results store
    /// (`perf-figures.json` in the job's JUnit folder).
    #[arg(long)]
    save: Option<PathBuf>,
    /// Expected figure identifiers (`<subject> <figure>`, repeatable) that must
    /// produce head measurements; any expected figure absent from head is
    /// reported with [`Verdict::Missing`].
    #[arg(long)]
    expected: Vec<String>,
    /// Budget gating mode (defaults to `budget::GATING`, `informational` under
    /// X20 until `#1933`; pass `enforced` for D3 on-demand, `#1933`, or Release
    /// checkpoints).
    #[arg(long, value_enum, default_value_t = budget::GATING)]
    gating: Gating,
}

#[expect(
    clippy::too_many_lines,
    reason = "top-level subcommand dispatch enumerates all xtask perf commands"
)]
pub(crate) fn run(command: Command, environment: &Environment) -> Result<ExitCode> {
    let (root, cargo) = (environment.root.as_path(), environment.cargo.as_os_str());
    match command {
        Command::Build {
            base,
            bench_targets,
            all_head_targets,
            records,
            reference_cache,
            host_fingerprint,
            mem_available_gib,
        } => {
            let targets = parse_bench_targets(&bench_targets);
            let all_head_targets = all_head_targets.as_deref().map(parse_bench_targets);
            let fingerprint = host_fingerprint
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?;
            let records = records.map(|path| environment.path(&path));
            let reference_cache = reference_cache.map(|path| environment.path(&path));
            let options = measure::BuildOptions {
                base: &base,
                targets: &targets,
                all_head_targets,
                records: records.as_deref(),
                reference_cache: reference_cache.as_deref(),
                fingerprint,
                mem_available_gib,
            };
            measure::build(cargo, root, &options)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Run {
            pull_request,
            summary,
            reference_cache,
            host_fingerprint,
            gating,
        } => run_measured(
            cargo,
            root,
            environment,
            pull_request,
            summary,
            reference_cache,
            host_fingerprint.as_deref(),
            gating,
        ),
        Command::Compare(reports) => compare(root, &reports),
        Command::PullRequest {
            number,
            commit,
            github,
            save,
        } => {
            // clap requires one of `--number` and `--commit`.
            let source = match (number, commit.as_deref()) {
                (Some(number), _) => pull_request::Source::Number(number),
                (None, Some(commit)) => pull_request::Source::MergedCommit(commit),
                (None, None) => anyhow::bail!("give --number or --commit"),
            };
            let api = github.api(environment.token());
            pull_request::save(api, &github.repository, &source, &root.join(save))?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Drift { store, github } => drift::check(
            root,
            &github.api(environment.token()),
            &github.repository,
            &root.join(store),
        ),
        Command::Checkpoint {
            kind,
            commit,
            figures,
            gate_timings,
            metrics,
            series,
        } => record_checkpoint(
            root,
            environment,
            kind,
            commit,
            figures,
            gate_timings,
            &metrics,
            series,
        ),
        Command::DriftScan {
            series,
            gate_timings,
            alpha,
            permutations,
            fdr,
            detector,
            hourly_rate_usd,
            json,
        } => run_drift_scan(
            root,
            environment,
            series,
            gate_timings,
            checkpoint_series::ScanOptions {
                alpha,
                permutations,
                fdr,
                detector,
                hourly_rate_usd,
            },
            json,
        ),
        Command::CacheKey { host_fingerprint } => {
            let fingerprint = match host_fingerprint.as_deref() {
                Some(raw) => serde_json::from_str::<reference_cache::HostFingerprint>(raw)?,
                None => reference_cache::HostFingerprint::detect(root),
            };
            output::line(&fingerprint.cache_key_hash());
            Ok(ExitCode::SUCCESS)
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "CLI run subcommand passes distinct measurement, summary, cache, and gating options"
)]
fn run_measured(
    cargo: &std::ffi::OsStr,
    root: &Path,
    environment: &Environment,
    pull_request: Option<PathBuf>,
    summary: Option<PathBuf>,
    reference_cache: Option<PathBuf>,
    host_fingerprint: Option<&str>,
    gating: Gating,
) -> Result<ExitCode> {
    let fingerprint = host_fingerprint.map(serde_json::from_str).transpose()?;
    let reference_cache = reference_cache.map(|path| environment.path(&path));
    let measured = measure::run(
        cargo,
        root,
        &measure::RunOptions {
            reference_cache: reference_cache.as_deref(),
            fingerprint,
            size_limit: bundle::measure_with_node_path,
        },
    )?;
    let reports = Reports {
        gungraun: vec![measured.head],
        gungraun_base: vec![measured.base],
        size_base: measured.size_base,
        size_head: measured.size_head,
        protocol_base: measured.protocol_base,
        protocol_head: measured.protocol_head,
        admission: measured.admission,
        reference_gungraun: measured.reference.into_iter().collect(),
        reference_size: measured.size_reference,
        reference_protocol: measured.protocol_reference,
        pull_request,
        summary,
        save: Some(PathBuf::from("target/junit").join(figures::FILE_NAME)),
        expected: Vec::new(),
        gating,
    };
    compare(root, &reports)
}

#[expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "CLI checkpoint arguments are distinct user inputs"
)]
fn record_checkpoint(
    root: &Path,
    environment: &Environment,
    kind: checkpoint_series::CheckpointKind,
    commit: Option<String>,
    figures_path: Option<PathBuf>,
    gate_timings_path: Option<PathBuf>,
    explicit_metrics: &[String],
    series: Option<PathBuf>,
) -> Result<ExitCode> {
    let host_identity_hard = reference_cache::HostIdentityHard::detect();
    let host_hard_hash = host_identity_hard.host_hard_hash();
    let fingerprint = reference_cache::HostFingerprint::detect(root);
    let series_path = resolve_write_series_path(root, environment, series, &host_hard_hash);

    if let Some(timings) = gate_timings_path {
        let timings_full = environment.path(&timings);
        let appended = checkpoint_series::ingest_gate_timings(
            &series_path,
            &timings_full,
            &host_identity_hard,
            &fingerprint,
        )?;
        output::line(&format!(
            "perf checkpoint: ingested {appended} new gate-timing record(s) from {} to {}",
            timings_full.display(),
            series_path.display()
        ));
        if figures_path.is_none() && explicit_metrics.is_empty() {
            return Ok(ExitCode::SUCCESS);
        }
    }

    let commit = match commit {
        Some(sha) => sha,
        None => crate::git::commit(root, "HEAD")?,
    };
    let mut metrics = std::collections::BTreeMap::new();
    if let Some(path) = figures_path {
        let bytes = std::fs::read(environment.path(&path))?;
        let parsed = figures::parse(&bytes)?;
        for recorded in parsed.figures {
            metrics.insert(recorded.id(), recorded.value as f64);
        }
    }
    for entry in explicit_metrics {
        let Some((id, raw)) = entry.split_once('=') else {
            anyhow::bail!("--metric `{entry}` must be `<id>=<value>`");
        };
        let value: f64 = raw
            .parse()
            .map_err(|error| anyhow::anyhow!("parsing metric `{id}` value `{raw}`: {error}"))?;
        metrics.insert(id.to_owned(), value);
    }
    if metrics.is_empty() {
        anyhow::bail!(
            "provide --figures <path>, --gate-timings <path>, or at least one --metric <id>=<value>"
        );
    }
    let checkpoint = checkpoint_series::new_host_checkpoint(
        commit.clone(),
        kind,
        host_identity_hard,
        fingerprint,
        metrics,
    );
    checkpoint_series::append(&series_path, &checkpoint)?;
    output::line(&format!(
        "perf checkpoint: appended {} ({} metric(s), host={}) to {}",
        &commit[..commit.len().min(9)],
        checkpoint.metrics.len(),
        &host_hard_hash[..host_hard_hash.len().min(19)],
        series_path.display()
    ));
    Ok(ExitCode::SUCCESS)
}

fn run_drift_scan(
    root: &Path,
    environment: &Environment,
    series: Option<PathBuf>,
    gate_timings: Option<PathBuf>,
    options: checkpoint_series::ScanOptions,
    json: bool,
) -> Result<ExitCode> {
    if !options.alpha.is_finite() || options.alpha <= 0.0 || options.alpha > 1.0 {
        anyhow::bail!(
            "--alpha must be a finite number in (0, 1], got {}",
            options.alpha
        );
    }
    if options.permutations == 0 {
        anyhow::bail!("--permutations must be at least 1");
    }
    let series_path = resolve_read_series_path(root, environment, series);
    let mut checkpoints = checkpoint_series::read_all(&series_path)?;
    if let Some(timings_path) = gate_timings {
        let host_identity_hard = reference_cache::HostIdentityHard::detect();
        let fingerprint = reference_cache::HostFingerprint::detect(root);
        let extra = checkpoint_series::read_gate_timings_as_checkpoints(
            &environment.path(&timings_path),
            &host_identity_hard,
            &fingerprint,
        )?;
        checkpoint_series::extend_deduplicated(&mut checkpoints, extra);
    }
    let report = checkpoint_series::scan_with(&checkpoints, options)?;
    if json {
        output::line(&serde_json::to_string_pretty(&report)?);
    } else {
        output::line(checkpoint_series::render_report(&report).trim_end());
    }
    Ok(ExitCode::SUCCESS)
}

fn resolve_write_series_path(
    root: &Path,
    environment: &Environment,
    series: Option<PathBuf>,
    host_hard_hash: &str,
) -> PathBuf {
    if let Some(path) = series {
        return environment.path(&path);
    }
    checkpoint_series::default_path_for_host(root, host_hard_hash)
}

fn resolve_read_series_path(
    root: &Path,
    environment: &Environment,
    series: Option<PathBuf>,
) -> PathBuf {
    if let Some(path) = series {
        return environment.path(&path);
    }
    checkpoint_series::default_series_root(root)
}

fn compare(root: &Path, reports: &Reports) -> Result<ExitCode> {
    let joined =
        |paths: &[PathBuf]| -> Vec<PathBuf> { paths.iter().map(|path| root.join(path)).collect() };
    let head_paths = joined(&reports.gungraun);
    let base_paths = joined(&reports.gungraun_base);
    let mut measured = if base_paths.is_empty() {
        gungraun::read(&head_paths)?
    } else {
        gungraun::read_joined(&base_paths, &head_paths)?
    };
    // What the base measured, so a ceiling whose benchmark or entry the head
    // lost still fails.
    let mut base_measured = gungraun::benchmarks(&base_paths)?;
    let mut bundle_ceiling_findings = Vec::new();
    if let Some(head) = &reports.size_head {
        let head_path = root.join(head);
        let base = reports.size_base.as_ref().map(|path| root.join(path));
        if let Some(base) = &base {
            base_measured.extend(bundle::entry_subjects(base)?);
        }
        bundle_ceiling_findings.extend(bundle_ceiling_findings_for(&head_path, reports.gating)?);
        measured.extend(bundle::read(base.as_deref(), &head_path)?);
    }
    if let Some(head) = &reports.protocol_head {
        let base = reports.protocol_base.as_ref().map(|path| root.join(path));
        if let Some(base) = &base {
            base_measured.extend(protocol::entry_subjects(base)?);
        }
        measured.extend(protocol::read(base.as_deref(), &root.join(head))?);
    }
    if !reports.expected.is_empty() {
        let expected = parse_expected_figures(&reports.expected)?;
        compare::apply_expected(&mut measured, &expected);
    }
    let mut rows: Vec<Row> = measured.into_iter().map(compare::row).collect();
    rows.sort_by_key(|row| row.measured.id());
    if let Some(path) = &reports.pull_request {
        pull_request::accept(&mut rows, &pull_request::read(&root.join(path))?);
    }
    if let Some(save) = &reports.save {
        figures::save(&root.join(save), &rows)?;
    }
    let admissions = match &reports.admission {
        Some(folder) => admission::read(&rows, &root.join(folder))?,
        None => Vec::new(),
    };
    let ceilings = ceilings::check(root, &rows, &base_measured)?;
    let accepted = reference::accepted(root)?;
    let reference = reference::check(&rows, reference_figures(root, reports)?, &accepted);
    let gating = reports.gating;
    let mut text = format!(
        "### Performance budget\n\n{}{}\n#### Absolute ceilings\n\n{}\n#### Reference build\n\n{}",
        match gating {
            Gating::Informational => {
                "Until M1's optimization pass, a figure past its threshold or over its ceiling is noted and fails nothing (ADR 0134, as amended on 2026-10-22).\n\n"
            }
            Gating::Enforced => "",
        },
        table::render(&rows),
        ceilings::render(&ceilings),
        reference::render(&reference)
    );
    if !admissions.is_empty() {
        let _ = write!(
            text,
            "\n#### Admission of the new benchmarks\n\n{}",
            admission::render(&admissions)
        );
    }
    let text = text.trim_end();
    output::line(text);
    if let Some(summary) = &reports.summary {
        output::append(&root.join(summary), &format!("{text}\n"))?;
    }
    let mut budget_findings = Vec::new();
    // A broken or dropped measurement fails whatever the gating.
    let mut findings = ceilings::not_measured(&ceilings);
    budget_findings.extend(bundle_ceiling_findings);
    for row in &rows {
        match row_finding(row, gating) {
            Some(RowFinding::Budget(finding)) => budget_findings.push(finding),
            Some(RowFinding::Integrity(finding)) => findings.push(finding),
            None => {}
        }
    }
    budget_findings.extend(ceilings::over(&ceilings, gating));
    budget_findings.extend(reference::drift(&reference, gating));
    findings.extend(admission::findings(&admissions));
    findings.extend(reference::not_measured(&reference));
    // ADR 0140 (note of 2026-12-09): returning within 1.10× is always advisory
    // so a benchmark getting faster never fails a gate.
    check::note(&reference::acceptance_unneeded(&reference));
    match gating {
        Gating::Informational => check::note(&budget_findings),
        Gating::Enforced => findings.extend(budget_findings),
    }
    Ok(check::report(&findings))
}

/// The reference build's figures, as the reports hold them, when any report
/// is given.
fn reference_figures(root: &Path, reports: &Reports) -> Result<Option<Vec<figure::Measured>>> {
    if reports.reference_gungraun.is_empty()
        && reports.reference_size.is_none()
        && reports.reference_protocol.is_none()
    {
        return Ok(None);
    }
    let paths: Vec<PathBuf> = reports
        .reference_gungraun
        .iter()
        .map(|path| root.join(path))
        .collect();
    let mut figures = gungraun::read(&paths)?;
    if let Some(size) = &reports.reference_size {
        figures.extend(bundle::read(None, &root.join(size))?);
    }
    if let Some(proto) = &reports.reference_protocol {
        figures.extend(protocol::read(None, &root.join(proto))?);
    }
    Ok(Some(figures))
}

enum RowFinding {
    Budget(Finding),
    Integrity(Finding),
}

fn row_finding(row: &Row, gating: Gating) -> Option<RowFinding> {
    let id = row.measured.id();
    match row.verdict {
        Verdict::Tripped => Some(RowFinding::Budget(Finding::new(
            "performance-change",
            id,
            format!(
                "changed by {} over the base, past its threshold; {}",
                table::change(row).unwrap_or_default(),
                gating.remedy(
                    "list it with its change and reason in the pull request's \"Performance change\" section"
                )
            ),
        ))),
        Verdict::Removed => Some(RowFinding::Integrity(Finding::new(
            "performance-removed",
            id,
            "present on the base but absent from the head; restore it or list it as `removed` with its reason in the pull request's \"Performance change\" section",
        ))),
        Verdict::Missing => Some(RowFinding::Integrity(Finding::new(
            "performance-missing",
            id,
            "expected on the head but failed to produce measurements; fix the measurement or list it as `missing` with its reason in the pull request's \"Performance change\" section",
        ))),
        // `ceilings` reports every ceiling, a row's own included.
        Verdict::OverCeiling
        | Verdict::Within
        | Verdict::Improved
        | Verdict::New
        | Verdict::Accepted => None,
    }
}

fn bundle_ceiling_findings_for(head_path: &Path, gating: Gating) -> Result<Vec<Finding>> {
    Ok(bundle::failed_entries(head_path)?
        .into_iter()
        .map(|failed| {
            let remedy =
                gating.remedy("no \"Performance change\" section passes an absolute ceiling");
            let message = match failed.size_limit {
                Some(limit) => format!(
                    "is {} against its size-limit ceiling of {}; {remedy}",
                    table::value(Figure::Brotli, failed.size),
                    table::value(Figure::Brotli, limit),
                ),
                None => format!(
                    "is {} and failed its size-limit absolute ceiling (passed=false); {remedy}",
                    table::value(Figure::Brotli, failed.size),
                ),
            };
            Finding::new(
                "size-limit-ceiling",
                figure::id(&bundle::subject(&failed.name), Figure::Brotli),
                message,
            )
        })
        .collect())
}

fn parse_expected_figures(raw: &[String]) -> Result<Vec<(String, Figure)>> {
    raw.iter()
        .map(|entry| {
            let Some((subject, figure_name)) = entry.trim().rsplit_once(' ') else {
                anyhow::bail!("--expected `{entry}` must be `<subject> <figure>`");
            };
            let subject = subject.trim();
            if subject.is_empty() {
                anyhow::bail!("--expected `{entry}` has an empty subject");
            }
            let figure = Figure::from_name(figure_name.trim()).ok_or_else(|| {
                anyhow::anyhow!("--expected `{entry}` has unknown figure `{figure_name}`")
            })?;
            Ok((subject.to_owned(), figure))
        })
        .collect()
}

/// Splits `--bench-targets` on whitespace or commas, dropping empty segments.
fn parse_bench_targets(raw: &str) -> Vec<String> {
    raw.split(|c: char| c.is_whitespace() || c == ',')
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use clap::{CommandFactory as _, Parser as _};

    use super::{Command, parse_bench_targets};

    #[derive(clap::Parser)]
    struct TestCli {
        #[command(subcommand)]
        command: Command,
    }

    #[test]
    fn parse_bench_targets_splits_whitespace_and_commas() {
        assert_eq!(
            parse_bench_targets("goodfetch-collie/startup goodfetch-dataset/heap"),
            vec!["goodfetch-collie/startup", "goodfetch-dataset/heap"]
        );
        assert_eq!(
            parse_bench_targets(
                "goodfetch-collie/startup,goodfetch-dataset/heap,goodfetch-page/instructions"
            ),
            vec![
                "goodfetch-collie/startup",
                "goodfetch-dataset/heap",
                "goodfetch-page/instructions",
            ]
        );
        assert_eq!(
            parse_bench_targets("  goodfetch-collie/startup,  goodfetch-dataset/heap , "),
            vec!["goodfetch-collie/startup", "goodfetch-dataset/heap"]
        );
        assert_eq!(parse_bench_targets("  ,  "), Vec::<String>::new());
    }

    #[test]
    fn build_cli_parses_hidden_mem_available_gib_override_and_defaults_to_none() {
        let with_override = TestCli::try_parse_from([
            "perf",
            "build",
            "--base",
            "HEAD",
            "--mem-available-gib",
            "128",
        ])
        .expect("parse perf build with --mem-available-gib");
        match with_override.command {
            Command::Build {
                mem_available_gib, ..
            } => assert_eq!(mem_available_gib, Some(128)),
            _ => panic!("expected Command::Build"),
        }

        let without_override = TestCli::try_parse_from(["perf", "build", "--base", "HEAD"])
            .expect("parse perf build without --mem-available-gib");
        match without_override.command {
            Command::Build {
                mem_available_gib, ..
            } => assert_eq!(mem_available_gib, None),
            _ => panic!("expected Command::Build"),
        }

        let build_cmd = TestCli::command()
            .find_subcommand("build")
            .expect("build subcommand")
            .clone();
        let mem_arg = build_cmd
            .get_arguments()
            .find(|arg| arg.get_long() == Some("mem-available-gib"))
            .expect("--mem-available-gib argument");
        assert!(
            mem_arg.is_hide_set(),
            "--mem-available-gib must be hidden from --help"
        );
    }
}
