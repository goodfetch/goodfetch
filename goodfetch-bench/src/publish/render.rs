//! Markdown rendering for published comparison reports (`compare/report.md`)
//! and docs site root Benchmarks page regeneration (`docs/root/benchmarks.md`,
//! ADRs 0025, 0032, 0097).

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use super::nutrition;
use super::schema::{
    BestRivalConclusion, ClaimInference, DependentConclusionStatus, ParetoFrontierConclusion,
    PublishedCellRow, PublishedCompareReport, PublishedStandingRow, PublishedSummary,
    ReleaseAssetEntry,
};
use super::types::PublishError;
use super::{BENCHMARKS_DOC_REL_PATH, CORRECTION_ISSUES_URL, write_text_file};
use crate::compare::UnsupportedRivalRecord;
use crate::stats::{StandingComparison, WilsonInterval, wilson_ci95};
use crate::types::{ExcludedRecoveryTool, Metric};
use crate::views::{CellThreePlusOneViews, FeasibilityStatus, JobConstraints};

fn product_list(products: &[String]) -> String {
    if products.is_empty() {
        "No Goodfetch product measured".to_owned()
    } else {
        products.join(", ")
    }
}

pub(super) fn render_compare_report_markdown(report: &PublishedCompareReport) -> String {
    let mut md = String::new();
    render_report_header(&mut md, report);
    if let Some(four_level) = &report.four_level {
        nutrition::render_four_level_markdown(&mut md, four_level);
    }
    render_report_cells_table(&mut md, &report.cells);
    render_unsupported_profiles(&mut md, &report.unsupported_rivals);
    render_report_standings_table(&mut md, &report.standings);
    render_report_dependent_conclusions(&mut md, report);
    if let Some(label) = &report.nutrition_label {
        nutrition::render_nutrition_label_markdown(&mut md, label);
    }
    if let Some(bundle) = &report.reproducibility_bundle {
        nutrition::render_acm_bundle_markdown(&mut md, bundle);
    }
    nutrition::render_crawl4ai_attribution_markdown(&mut md, report.crawl4ai_attribution.as_ref());
    render_report_assets_table(&mut md, &report.release_assets);
    md
}

fn render_report_header(md: &mut String, report: &PublishedCompareReport) {
    let title = report.version.as_deref().map_or_else(
        || format!("Comparison Report — Commit `{}`", report.commit),
        |v| format!("Comparison Report — Version `{v}`"),
    );
    let _ = writeln!(md, "# {title}\n");
    let _ = writeln!(md, "- **Date:** {}", report.published_date);
    let _ = writeln!(md, "- **Commit:** `{}`", report.commit);
    if let Some(version) = &report.version {
        let _ = writeln!(md, "- **Version:** `{version}`");
    }
    let products_str = product_list(&report.products);
    let _ = writeln!(md, "- **Products:** {products_str}");
    let _ = writeln!(
        md,
        "- **Machine:** {} ({}, {}, {} logical CPUs)",
        report.host.soft.hardware,
        report.host.hard.cpu_model,
        report.host.hard.os,
        report.host.hard.logical_cpus
    );
    let _ = writeln!(
        md,
        "- **Rerun command:** `{}`",
        report.host.reproduction_command()
    );
    let _ = writeln!(
        md,
        "- **Margin convention:** `{}` — {}",
        report.margin_convention.label(),
        report.margin_convention.disclosure()
    );
    if report.redo_disclosure.total_redo_blocks == 0 {
        let _ = writeln!(md, "- **Interleaved --redo retries:** 0\n");
    } else {
        let _ = writeln!(
            md,
            "- **Interleaved --redo retries:** {} block(s) ({} redo trial(s), {} archived, max generation {})\n",
            report.redo_disclosure.total_redo_blocks,
            report.redo_disclosure.total_redo_trials,
            report.redo_disclosure.archived_trials,
            report.redo_disclosure.max_redo_generation
        );
        let _ = writeln!(md, "## Interleaved --redo disclosure\n");
        let _ = writeln!(md, "| Invalidation reason | Redone blocks |");
        let _ = writeln!(md, "|---|---:|");
        for (reason, count) in &report.redo_disclosure.reasons {
            let _ = writeln!(md, "| `{}` | {count} |", reason.label());
        }
        let _ = writeln!(md);
    }

    if let Some(correction) = &report.harness_correction {
        let _ = writeln!(md, "## Harness correction\n");
        let _ = writeln!(
            md,
            "This report was produced from a harness-only correction on **{}** ([commit/PR link]({})).",
            correction.date, correction.link
        );
        let _ = writeln!(
            md,
            "Product code matches version commit `{}`; changed harness files: `{}`.\n",
            correction.version_commit,
            correction.changed_files.join("`, `")
        );
    }
}

pub(super) fn format_completion_with_ci(
    completed: usize,
    total: usize,
    rate: f64,
    ci95: Option<WilsonInterval>,
) -> String {
    let pct = rate * 100.0;
    match ci95 {
        Some(ci) => format!(
            "{pct:.1}% [{:.1}%, {:.1}%] ({completed}/{total})",
            ci.low * 100.0,
            ci.high * 100.0
        ),
        None => format!("{pct:.1}% ({completed}/{total})"),
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "memory byte values formatted in MiB fit well within f64 display precision"
)]
pub(super) fn format_memory_metric_mib(metric: &Metric<u64>) -> String {
    match metric {
        Metric::Measured(bytes) => format!("{:.1} MiB", *bytes as f64 / (1024.0 * 1024.0)),
        Metric::Partial { value, .. } => {
            format!("{:.1} MiB (partial)", *value as f64 / (1024.0 * 1024.0))
        }
        Metric::NotApplicable => "n/a".to_owned(),
        Metric::Unsupported => "unsupported".to_owned(),
        Metric::Denied => "denied".to_owned(),
        Metric::Missing(_) => "missing".to_owned(),
    }
}

pub(super) fn format_feasibility_label(status: FeasibilityStatus) -> &'static str {
    match status {
        FeasibilityStatus::MeetsFloor => "meets >=95%",
        FeasibilityStatus::BelowFloor => "below 95%",
        FeasibilityStatus::Unavailable => "unavailable",
    }
}

pub(super) fn format_size_label(size: Option<u64>) -> String {
    size.map_or_else(|| "—".to_owned(), |s| s.to_string())
}

/// Render a single cell even for multiline capability notes in a manifest.
fn table_text(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('|', "\\|")
        .replace(['\r', '\n'], " ")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn render_unsupported_profiles(md: &mut String, profiles: &[UnsupportedRivalRecord]) {
    if profiles.is_empty() {
        return;
    }
    let _ = writeln!(md, "\n## Unsupported profiles\n");
    let _ = writeln!(
        md,
        "These requested profiles could not run. They contribute no measurements or Standings.\n"
    );
    let _ = writeln!(
        md,
        "| Family | Rival | Compile | Guarantee | Lifecycle | Reason |"
    );
    let _ = writeln!(md, "|---|---|---|---|---|---|");
    for gap in profiles {
        let profile = &gap.profile;
        let _ = writeln!(
            md,
            "| {} | {} (`{}`) | {} | {} | {} | {} |",
            table_text(&profile.family),
            table_text(&gap.display_name),
            table_text(&profile.rival),
            profile.compile_axis.label(),
            profile.guarantee_axis.label(),
            profile.lifecycle.label(),
            table_text(&gap.reason)
        );
    }
}

fn cell_status(cell: &PublishedCellRow) -> String {
    let mut label = cell.hold_label.clone();
    if let Some(view) = &cell.views
        && !view.invalidation.is_valid()
    {
        let _ = write!(label, " · {}", view.invalidation.label());
    }
    if cell.is_descriptive() {
        label.push_str(" · descriptive");
        for reason in &cell.descriptive_reasons {
            let _ = write!(label, " · {}", table_text(reason));
        }
    }
    label
}

fn job_label(cell: &PublishedCellRow) -> String {
    let mut label = format!("network={}", cell.network_profile.proving_ground_arg());
    match &cell.job_constraints {
        None => (),
        Some(JobConstraints::Inconsistent) => label.push_str(" · inconsistent job inputs"),
        Some(JobConstraints::Consistent(job)) => {
            let _ = write!(
                label,
                " · requested {} pages at C={} · {} ms · {} · seed={} · warmups={} · robots={} · JS={} · extraction={}",
                job.requested_pages,
                job.requested_concurrency,
                job.timeout_ms,
                job.target,
                job.seed,
                job.warmup_iterations,
                job.respect_robots,
                job.render_js,
                job.extract_main_content
            );
            for (key, value) in &job.controls {
                let _ = write!(label, " · {key}=");
                if key != "viewport" && (value.is_array() || value.is_object()) {
                    label.push_str("see report.json");
                } else {
                    let _ = write!(label, "{value}");
                }
            }
        }
    }
    if let Some(view) = &cell.views
        && let Some(client) = &view.http_client
    {
        for (field, count) in [
            ("page_attempts", &client.page_attempts),
            ("budget_rejections", &client.budget_rejections),
            ("site_requests", &client.site_requests),
            ("case_requests", &client.case_requests),
        ] {
            let value = count
                .total
                .map_or_else(|| "unknown".to_owned(), |v| v.to_string());
            let _ = write!(
                label,
                " · {field}={value} ({}/{} jobs)",
                count.reported_jobs, view.blocks_total
            );
        }
        let _ = write!(
            label,
            " · HTTP settings ({}/{} jobs)",
            client.jobs_with_settings, view.blocks_total
        );
        for settings in &client.settings {
            let controls = serde_json::to_string(settings).unwrap_or_else(|_| "unknown".to_owned());
            let _ = write!(label, " `{controls}`");
        }
    }
    table_text(&label)
}

fn render_report_cells_header(md: &mut String, cells: &[PublishedCellRow]) {
    let _ = writeln!(md, "## Results (whole run — ADR 0025 3+1 views)\n");
    if cells.iter().any(PublishedCellRow::is_descriptive) {
        let _ = writeln!(
            md,
            "Descriptive observations use the `descriptive/` settings prefix. They are excluded from comparative claims, coverage and rankings.\n"
        );
    }
    let _ = writeln!(
        md,
        "| Family | Host | Workload digest | Size | Lifecycle | Product / Arm | Axes | Settings | Allocator | Concurrency | Job constraints | Completion (Wilson 95% CI) | Feasibility | Raw verified/s | Verified | False successes | Wall ms/verified | Peak sum(PSS) | Cgroup peak | Dedicated $/1k | Compute $/1k | External $/1k | Status |"
    );
    let _ = writeln!(
        md,
        "|---|---|---|---:|---|---|---|---|---|---:|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|"
    );
}

/// Completion, feasibility, verified rate and verified count. A descriptive
/// delivery has its own interval and no comparative figures.
fn delivery_columns(views: &CellThreePlusOneViews, ci95: Option<WilsonInterval>) -> String {
    const UNAVAILABLE: &str = "— | — | — | —";
    let Some((completed, throughput)) = views.verified_rates() else {
        return UNAVAILABLE.to_owned();
    };
    if let Some(delivery) = &views.descriptive_delivery {
        let Some((completion_rate, delivered_per_sec)) =
            delivery.completion_rate.zip(delivery.delivered_per_sec)
        else {
            return UNAVAILABLE.to_owned();
        };
        let completion = format_completion_with_ci(
            delivery.blocks_completed,
            views.blocks_total,
            completion_rate,
            wilson_ci95(delivery.blocks_completed, views.blocks_total),
        );
        return format!(
            "{completion} · {} delivered ({delivered_per_sec:.2}/s) | — | — | —",
            delivery.delivered_results
        );
    }
    let completion =
        format_completion_with_ci(views.blocks_completed, views.blocks_total, completed, ci95);
    format!(
        "{completion} | {} | {throughput:.2} | {}",
        format_feasibility_label(views.feasibility),
        views.view1_raw.verified_results,
    )
}

fn render_report_cells_table(md: &mut String, cells: &[PublishedCellRow]) {
    render_report_cells_header(md, cells);
    for cell in cells {
        let size_col = format_size_label(cell.workload_size);
        let lifecycle_col = cell.lifecycle.label();
        let axes = format!(
            "{} x {}",
            cell.compile_axis.label(),
            cell.guarantee_axis.label()
        );
        let settings_col = cell.settings_profile.as_deref().unwrap_or("—");
        let alloc_col = cell.allocator.as_deref().unwrap_or("—");
        let label = if cell.product == cell.arm {
            cell.arm.clone()
        } else {
            format!("{} (`{}`)", cell.product, cell.arm)
        };
        if !cell.hold_status.is_held()
            && let Some(views) = &cell.views
        {
            let wall_ms = views
                .view2_per_verified
                .wall_ms_per_verified
                .map_or_else(|| "n/a".to_owned(), |w| format!("{w:.3}"));
            let pss_col = format_memory_metric_mib(&views.view2_per_verified.peak_sum_pss_bytes);
            let cgroup_col = format_memory_metric_mib(&views.view2_per_verified.cgroup_peak_bytes);
            let dedicated_cost = views
                .view3_dedicated_host
                .usd_per_1k_verified
                .format_markdown();
            let comp_cost = views
                .view4_compute_density
                .usd_per_1k_verified
                .format_markdown();
            let ext_cost = if views.external_service_charges.applicable {
                views
                    .external_service_charges
                    .usd_per_1k_verified
                    .format_markdown()
            } else {
                "n/a".to_owned()
            };
            let _ = writeln!(
                md,
                "| {} | `{}` | `{}` | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                cell.family,
                cell.host_hard_hash,
                cell.workload_digest,
                size_col,
                lifecycle_col,
                label,
                axes,
                settings_col,
                alloc_col,
                cell.concurrency,
                job_label(cell),
                delivery_columns(views, cell.completion_ci95),
                views.view1_raw.false_success_count,
                wall_ms,
                pss_col,
                cgroup_col,
                dedicated_cost,
                comp_cost,
                ext_cost,
                cell_status(cell)
            );
        } else {
            let _ = writeln!(
                md,
                "| {} | `{}` | `{}` | {} | {} | {} | {} | {} | {} | {} | {} | — | — | — | — | — | — | — | — | — | — | — | {} |",
                cell.family,
                cell.host_hard_hash,
                cell.workload_digest,
                size_col,
                lifecycle_col,
                label,
                axes,
                settings_col,
                alloc_col,
                cell.concurrency,
                job_label(cell),
                cell_status(cell)
            );
        }
    }
}

fn paired_completion(comp: &StandingComparison) -> String {
    let Some((candidate, rival)) = comp
        .candidate_completion_rate
        .zip(comp.rival_completion_rate)
    else {
        return "—".to_owned();
    };
    let left = format_completion_with_ci(
        comp.candidate_blocks_ok,
        comp.blocks_total,
        candidate,
        comp.candidate_completion_ci95,
    );
    let right = format_completion_with_ci(
        comp.rival_blocks_ok,
        comp.blocks_total,
        rival,
        comp.rival_completion_ci95,
    );
    format!("cand: {left}; rival: {right}")
}

fn render_report_standings_table(md: &mut String, standings: &[PublishedStandingRow]) {
    let _ = writeln!(md, "\n## Standings and verdicts\n");
    let _ = writeln!(
        md,
        "| Product | Family | Host | Workload digest | Size | Lifecycle | Rival | Axes | Settings | Concurrency | Builds / Allocators | Metric | Completion (Wilson 95% CI) | Verdict / Review Status |"
    );
    let _ = writeln!(
        md,
        "|---|---|---|---|---:|---|---|---|---|---:|---|---|---|---|"
    );
    for st in standings {
        let size_col = format_size_label(st.workload_size);
        let lifecycle_col = st.lifecycle.label();
        let axes = format!(
            "{} x {}",
            st.compile_axis.label(),
            st.guarantee_axis.label()
        );
        let settings_col = st.settings_profile.as_deref().unwrap_or("—");
        let cand_desc = format!(
            "{}/{}",
            st.candidate_build.as_deref().unwrap_or("—"),
            st.candidate_allocator.as_deref().unwrap_or("—")
        );
        let rival_desc = format!(
            "{}/{}",
            st.rival_build.as_deref().unwrap_or("—"),
            st.rival_allocator.as_deref().unwrap_or("—")
        );
        let builds_col = format!("{cand_desc} vs {rival_desc}");
        if let Some(comp) = &st.standing {
            let completion_cell = paired_completion(comp);
            let base_verdict = match ClaimInference::from_standing(comp) {
                ClaimInference::Evaluated => format!("{:?}", comp.verdict).to_ascii_lowercase(),
                ClaimInference::Unreliable { reason } => {
                    format!("unreliable ({})", table_text(&reason))
                }
                ClaimInference::Unavailable { reason } => {
                    format!("inference unavailable ({})", table_text(&reason))
                }
            };
            let verdict_str = if st.ordinal_worst_rank_applied == Some(true) {
                format!("{base_verdict} (ordinal worst-rank)")
            } else {
                base_verdict
            };
            let _ = writeln!(
                md,
                "| {} | {} | `{}` | `{}` | {} | {} | `{}` | {} | {} | {} | {} | `{}` | {} | {} |",
                st.product,
                st.family,
                st.host_hard_hash,
                st.workload_digest,
                size_col,
                lifecycle_col,
                st.rival_arm,
                axes,
                settings_col,
                st.concurrency,
                builds_col,
                comp.primary_metric.label(),
                completion_cell,
                verdict_str
            );
        } else {
            let _ = writeln!(
                md,
                "| {} | {} | `{}` | `{}` | {} | {} | `{}` | {} | {} | {} | {} | — | — | {} |",
                st.product,
                st.family,
                st.host_hard_hash,
                st.workload_digest,
                size_col,
                lifecycle_col,
                st.rival_arm,
                axes,
                settings_col,
                st.concurrency,
                builds_col,
                st.hold_label
            );
        }
    }
}

fn render_report_dependent_conclusions(md: &mut String, report: &PublishedCompareReport) {
    if report.best_rival_conclusions.is_empty()
        && report.pareto_frontier_conclusions.is_empty()
        && report.excluded_recovery_tools.is_empty()
    {
        return;
    }
    let _ = writeln!(
        md,
        "\n## Dependent rankings and Pareto frontiers (Holm family size `m = {}`)\n",
        report.holm_family_size
    );
    if !report.best_rival_conclusions.is_empty() {
        render_best_rival_conclusions_table(md, &report.best_rival_conclusions);
    }
    if !report.pareto_frontier_conclusions.is_empty() {
        render_pareto_frontier_table(md, &report.pareto_frontier_conclusions);
    }
    if !report.excluded_recovery_tools.is_empty() {
        render_excluded_recovery_table(md, &report.excluded_recovery_tools);
    }
}

fn render_best_rival_conclusions_table(md: &mut String, items: &[BestRivalConclusion]) {
    let _ = writeln!(md, "### Best-rival conclusions\n");
    let _ = writeln!(
        md,
        "| Family | Host | Workload digest | Size | Lifecycle | Axes | Settings | Concurrency | Metric | Best rival | Status |"
    );
    let _ = writeln!(md, "|---|---|---|---:|---|---|---|---:|---|---|---|");
    for item in items {
        let size_col = format_size_label(item.workload_size);
        let axes = format!(
            "{} x {}",
            item.compile_axis.label(),
            item.guarantee_axis.label()
        );
        let settings_col = item.settings_profile.as_deref().unwrap_or("—");
        let (best_col, status_col) = match &item.status {
            DependentConclusionStatus::Published => (
                item.best_rival_arm
                    .as_deref()
                    .map_or_else(|| "none eligible".to_owned(), |a| format!("`{a}`")),
                "published".to_owned(),
            ),
            DependentConclusionStatus::Deferred { held_arms, .. } => (
                "—".to_owned(),
                format!("deferred (held: {})", held_arms.join(", ")),
            ),
            DependentConclusionStatus::Unavailable { reason } => {
                ("—".to_owned(), format!("unavailable ({reason})"))
            }
        };
        let _ = writeln!(
            md,
            "| {} | `{}` | `{}` | {} | {} | {} | {} | {} | `{}` | {} | {} |",
            item.family,
            item.host_hard_hash,
            item.workload_digest,
            size_col,
            item.lifecycle.label(),
            axes,
            settings_col,
            item.concurrency,
            item.primary_metric.label(),
            best_col,
            status_col
        );
    }
    let _ = writeln!(md);
}

fn render_pareto_frontier_table(md: &mut String, items: &[ParetoFrontierConclusion]) {
    let _ = writeln!(md, "### Feasible Pareto frontiers (>= 95% completion)\n");
    let _ = writeln!(
        md,
        "| Family | Host | Workload digest | Size | Lifecycle | Axes | Settings | Concurrency | Frontier arms | Status |"
    );
    let _ = writeln!(md, "|---|---|---|---:|---|---|---|---:|---|---|");
    for item in items {
        let size_col = format_size_label(item.workload_size);
        let axes = format!(
            "{} x {}",
            item.compile_axis.label(),
            item.guarantee_axis.label()
        );
        let settings_col = item.settings_profile.as_deref().unwrap_or("—");
        let (arms_col, status_col) = match &item.status {
            DependentConclusionStatus::Published => (
                if item.frontier_arms.is_empty() {
                    "none feasible".to_owned()
                } else {
                    item.frontier_arms.join(", ")
                },
                "published".to_owned(),
            ),
            DependentConclusionStatus::Deferred { held_arms, .. } => (
                "—".to_owned(),
                format!("deferred (held: {})", held_arms.join(", ")),
            ),
            DependentConclusionStatus::Unavailable { reason } => {
                ("—".to_owned(), format!("unavailable ({reason})"))
            }
        };
        let _ = writeln!(
            md,
            "| {} | `{}` | `{}` | {} | {} | {} | {} | {} | {} | {} |",
            item.family,
            item.host_hard_hash,
            item.workload_digest,
            size_col,
            item.lifecycle.label(),
            axes,
            settings_col,
            item.concurrency,
            arms_col,
            status_col
        );
    }
}

fn render_excluded_recovery_table(md: &mut String, excluded: &[ExcludedRecoveryTool]) {
    let _ = writeln!(md, "\n### Excluded tools lacking required recovery\n");
    let _ = writeln!(md, "| Arm | Family | Required recovery | Reason |");
    let _ = writeln!(md, "|---|---|---|---|");
    for excl in excluded {
        let _ = writeln!(
            md,
            "| `{}` | {} | `{}` | {} |",
            excl.arm, excl.family, excl.required, excl.reason
        );
    }
}

fn render_report_assets_table(md: &mut String, release_assets: &[ReleaseAssetEntry]) {
    let _ = writeln!(
        md,
        "\n## Release assets (linked by SHA-256 digest — ADR 0032)\n"
    );
    let _ = writeln!(md, "| Asset | Kind | Bytes | SHA-256 Digest | Redacted |");
    let _ = writeln!(md, "|---|---|---:|---|---|");
    for asset in release_assets {
        let _ = writeln!(
            md,
            "| [{}]({}) | `{}` | {} | `{}` | {} |",
            asset.name,
            asset.url,
            asset.kind.label(),
            asset.bytes,
            asset.sha256,
            asset.redacted
        );
    }
}

/// Regenerates `docs/root/benchmarks.md` (served at `goodfetch.dev/docs/benchmarks`,
/// ADR 0097) from all published runs under `bench/results/`.
///
/// # Errors
///
/// Returns [`PublishError`] on I/O or JSON parse errors.
pub fn regenerate_benchmarks_page(repo_root: &Path) -> Result<PathBuf, PublishError> {
    let results_root = repo_root.join("bench").join("results");
    let mut entries: Vec<PublishedSummary> = Vec::new();

    if results_root.is_dir() {
        let read_dir = std::fs::read_dir(&results_root).map_err(|source| PublishError::Io {
            path: results_root.clone(),
            source,
        })?;
        for entry in read_dir {
            let entry = entry.map_err(|source| PublishError::Io {
                path: results_root.clone(),
                source,
            })?;
            let summary_path = entry.path().join("summary.json");
            if summary_path.is_file() {
                let raw =
                    std::fs::read_to_string(&summary_path).map_err(|source| PublishError::Io {
                        path: summary_path.clone(),
                        source,
                    })?;
                let summary: PublishedSummary =
                    serde_json::from_str(&raw).map_err(|err| PublishError::InvalidRunData {
                        reason: format!("parsing `{}`: {err}", summary_path.display()),
                    })?;
                entries.push(summary);
            }
        }
    }

    // Sort newest-first by published_date, then folder_name descending for determinism.
    entries.sort_by(|a, b| {
        b.published_date
            .cmp(&a.published_date)
            .then_with(|| b.folder_name.cmp(&a.folder_name))
    });

    let mut md = String::new();
    let _ = writeln!(md, "---");
    let _ = writeln!(md, "title: Benchmarks");
    let _ = writeln!(
        md,
        "description: Published benchmark results and comparison reports for Goodfetch Collie and Goodfetch Foxhound."
    );
    let _ = writeln!(md, "---\n");
    let _ = writeln!(md, "# Benchmarks\n");
    let _ = writeln!(
        md,
        "Goodfetch publishes benchmark results and comparison reports for [Goodfetch Collie](collie/index.md) and [Goodfetch Foxhound](foxhound/index.md) on the Proving ground (ADR 0025). Every published run is shown whole — losses and inconclusive verdicts included — with raw rates paired alongside verified and false-success counts, and raw data, redacted traces, and Callgrind outputs attached as GitHub Release assets linked by SHA-256 digest (ADR 0032).\n"
    );

    let _ = writeln!(md, "## Published results and comparison reports\n");
    render_benchmarks_entries_table(&mut md, &entries);

    let _ = writeln!(md, "## Reproducing a run\n");
    let _ = writeln!(
        md,
        "The Proving ground is published as source and as a standalone release binary with its deterministic seed so any evaluator or competitor maintainer can repeat a run locally without the full repository. Every published comparison report prints its exact rerun command and machine specification.\n"
    );

    let _ = writeln!(md, "## How to send a correction\n");
    let _ = writeln!(
        md,
        "Competitor configurations are announced on each competitor's repository and held for 14 days for maintainers' review before figures appear. If you maintain a compared tool or spot a configuration or harness error after publication, [open an issue or pull request]({CORRECTION_ISSUES_URL}) referencing the report's version or commit and the tool's documented configuration. Documented corrections requested by a competitor's maintainer are applied and published as a dated harness correction without starting a new 14-day hold."
    );

    if let Some(attr) = entries.iter().find_map(|e| e.crawl4ai_attribution.as_ref()) {
        nutrition::render_crawl4ai_attribution_markdown(&mut md, Some(attr));
    }

    let doc_path = repo_root.join(BENCHMARKS_DOC_REL_PATH);
    write_text_file(&doc_path, &md)?;
    Ok(doc_path)
}

fn render_benchmarks_entries_table(md: &mut String, entries: &[PublishedSummary]) {
    if entries.is_empty() {
        let _ = writeln!(
            md,
            "No benchmark results or comparison reports are published yet. The first report publishes after the 14-day maintainer review window closes.\n"
        );
        return;
    }
    let _ = writeln!(
        md,
        "| Version / Commit | Date | Products reached | Machine | Margin convention | Comparison report | Summary |"
    );
    let _ = writeln!(md, "|---|---|---|---|---|---|---|");
    for item in entries {
        let label = item.version.as_deref().map_or_else(
            || format!("`{}`", item.folder_name),
            |v| {
                if item.folder_name == v {
                    format!("`{v}`")
                } else {
                    format!("`{v}` (`{}`)", item.folder_name)
                }
            },
        );
        let products = product_list(&item.products);
        let machine = format!("{} ({})", item.host.soft.hardware, item.host.hard.os);
        let convention = format!("`{}`", item.margin_convention.label());
        let report_url = format!(
            "https://github.com/goodfetch/goodfetch/blob/main/{}",
            item.compare_report_path
        );
        let summary_url = format!(
            "https://github.com/goodfetch/goodfetch/blob/main/bench/results/{}/summary.json",
            item.folder_name
        );
        let _ = writeln!(
            md,
            "| {label} | {} | {products} | {machine} | {convention} | [Comparison report]({report_url}) | [Summary JSON]({summary_url}) |",
            item.published_date
        );
    }
    let _ = writeln!(
        md,
        "\n> Margin convention note: reports marked `literal_reference_relative` classify against exact reference-relative boundaries `[1 - m, 1 + m]` (reversed for lower-is-better metrics). Historical reports marked `legacy_symmetric_log_delta` remain preserved unmodified under their original symmetric log-ratio `±Δ` convention.\n"
    );
}
