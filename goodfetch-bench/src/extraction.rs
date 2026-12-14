//! Layer 2 multi-template HTML extraction quality-and-cost Pareto scorer
//! (spec #4143, ticket #4168).
//!
//! Scores Goodfetch's real extraction paths (`dom_smoothie`, `dom_smoothie`
//! single-attempt, `rs_trafilatura`, `landmarks_fallback`, `streaming_main`,
//! and a naive `<main>` baseline) on token Precision, Recall, micro/macro-F1,
//! summary-level ROUGE-LSum, `CPU·s / 1,000 pages`, and `RAM·GB·s / 1,000 pages`
//! to emit the speed–quality Pareto frontier.
//!
//! Supports both the deterministic, copyright-free 5-template Proving ground
//! corpus (`corpus.localhost`) and an optional out-of-Git local open-license
//! corpus directory (`--local-corpus`).
//!
//! Size: one concern, the Layer 2 HTML extraction corpus loader, token F1 and
//! ROUGE-LSum scorer, Pareto frontier computation, and real extractor driver.

mod datasets;

pub use datasets::{
    ARTICLE_HOST, DatasetExclusionNote, DatasetLicenseManifest, LicenseExclusionReason,
    MIN_ARTICLE_PARAGRAPH_COVERAGE, MIN_PARAGRAPH_TOKEN_RECALL, MultiParagraphOracleReport,
    MultiParagraphPageVerdict, PROVING_GROUND_ARTICLES_DATASET_ID,
    PROVING_GROUND_CORPUS_DATASET_ID, SpdxGateDecision, WCXB_DATASET_ID, WEBMAINBENCH_DATASET_ID,
    WcxbCandidate, approved_osi_dataset_licenses, gate_optional_wcxb_ingestion,
    load_dataset_license_manifest, load_proving_ground_article_corpus, load_webmainbench_corpus,
    proving_ground_dataset_manifest, score_webmainbench_page, split_markdown_paragraphs,
    verify_dataset_license_manifest, verify_multi_paragraph_dataset,
    verify_spdx_expression_osi_commercial,
};

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Instant;

use goodfetch_counted_work::{CountedWork, ParsedHtml, Row};
use goodfetch_extractor::{
    Attempts, BuiltIn, Chosen, Context, Document, Extractor, Found, Query, Serialization,
    StreamSelector, Streaming, formats,
};
use goodfetch_protocol::page::{Asked, FormatsRequest};
use goodfetch_test_support::{
    ArticleAnswer, CORPUS_ANSWERS_ROUTE, CorpusAnswers, CorpusBlock, CorpusBlockKind,
    peak_resident_bytes, private_resident_bytes_of,
};
use serde::{Deserialize, Serialize};

use crate::backend::HostBackend;
use crate::identity::HostIdentity;
use crate::platform::{accumulate_ram_gb_seconds, self_cpu_time_ns};
use crate::proving_ground::ProvingGroundHandle;
use crate::schema::MicroError;
use crate::session::{HostSessionParams, native_backend, open_host_session, write_pretty_json};
use crate::telemetry::snapshot_counted_work;
use crate::types::Metric;
use crate::types::{ExecutionClass, PageCacheMode};

/// Version identifier stamped on every Layer 2 extraction Pareto report.
pub const EXTRACTION_REPORT_SCHEMA_VERSION: &str = "goodfetch-bench.extraction.v1";

/// Host serving the deterministic 5-template Proving ground extraction corpus.
pub const CORPUS_HOST: &str = "corpus.localhost";

/// Default deterministic seed for `just bench extraction`.
pub const DEFAULT_CORPUS_SEED: u64 = 4168;

/// Default number of pages per template fetched from the Proving ground.
pub const DEFAULT_PAGES_PER_TEMPLATE: u64 = 20;

/// Minimum per-page token F1 required against Proving ground
/// [`ArticleAnswer::paragraphs`] for Layer 3 extraction oracle acceptance.
pub const MIN_ARTICLE_EXTRACTION_F1: f64 = 0.50;

/// Minimum per-page token recall required against Proving ground
/// [`ArticleAnswer::paragraphs`] for Layer 3 extraction oracle acceptance.
pub const MIN_ARTICLE_EXTRACTION_RECALL: f64 = 0.50;

/// One HTML page paired with its seed-derived or open-license ground truth.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractionCorpusPage {
    /// Canonical path or identifier for the page (for example `/corpus/editorial/1`).
    pub path: String,
    /// Template/family label (for example `editorial`, `product`, `docs`, `forum`, `adversarial`).
    pub template: String,
    /// Ground-truth page headline/title.
    pub title: String,
    /// Full HTML document fed to the extractors.
    pub html: String,
    /// Ground-truth main-content blocks in reading order.
    pub blocks: Vec<CorpusBlock>,
    /// Ground-truth boilerplate snippets that should be excluded from main content.
    #[serde(default)]
    pub boilerplate: Vec<String>,
    /// Origin dataset identifier (for example `proving-ground-corpus`, `proving-ground-articles`, `webmainbench`).
    #[serde(default = "default_page_dataset")]
    pub dataset: String,
}

fn default_page_dataset() -> String {
    PROVING_GROUND_CORPUS_DATASET_ID.to_owned()
}

/// Real extraction paths evaluated on the corpus.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExtractorKind {
    /// Goodfetch's default `dom_smoothie` with Readability retries (`BuiltIn::DomSmoothie`, `Attempts::Retry`).
    DomSmoothie,
    /// Goodfetch's single-attempt `dom_smoothie` (`BuiltIn::DomSmoothie`, `Attempts::SingleAttempt`).
    DomSmoothieSingle,
    /// Goodfetch's vendored `rs-trafilatura` (`BuiltIn::Trafilatura`).
    RsTrafilatura,
    /// Goodfetch's `outside_landmarks` fallback path when no Readability/Trafilatura extraction runs.
    LandmarksFallback,
    /// Streaming `lol_html` (`goodfetch_extractor::Streaming`) `<main>` selector with DOM fallback.
    StreamingMain,
    /// Naive `<main>` text selector baseline (used to prove corpus non-triviality `< 0.75` macro-F1).
    NaiveMainSelector,
}

impl ExtractorKind {
    /// Stable kebab-case identifier printed in reports and Pareto frontier lists.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::DomSmoothie => "dom-smoothie",
            Self::DomSmoothieSingle => "dom-smoothie-single",
            Self::RsTrafilatura => "rs-trafilatura",
            Self::LandmarksFallback => "landmarks-fallback",
            Self::StreamingMain => "streaming-main",
            Self::NaiveMainSelector => "naive-main-selector",
        }
    }

    /// Standard extractor set scored by `just bench extraction`.
    #[must_use]
    pub const fn default_suite() -> [Self; 5] {
        [
            Self::DomSmoothie,
            Self::DomSmoothieSingle,
            Self::RsTrafilatura,
            Self::LandmarksFallback,
            Self::StreamingMain,
        ]
    }
}

/// Per-page token quality scores.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageQualityScore {
    /// Token precision (`matched / pred_tokens`).
    pub precision: f64,
    /// Token recall (`matched / gold_tokens`).
    pub recall: f64,
    /// Harmonic mean of token precision and recall.
    pub f1: f64,
    /// Summary-level ROUGE-LSum F1 score over reference blocks and candidate sentences.
    pub rouge_lsum: f64,
    /// Multiset token overlap count.
    pub matched_tokens: u64,
    /// Total tokens produced by the extractor.
    pub pred_tokens: u64,
    /// Total tokens in ground-truth main content.
    pub gold_tokens: u64,
    /// Number of non-empty gold paragraphs/blocks evaluated.
    #[serde(default)]
    pub gold_paragraphs: u64,
    /// Number of gold paragraphs whose token recall meets [`MIN_PARAGRAPH_TOKEN_RECALL`].
    #[serde(default)]
    pub covered_paragraphs: u64,
    /// Fraction of gold paragraphs covered (`covered_paragraphs / gold_paragraphs`).
    #[serde(default)]
    pub paragraph_coverage: f64,
}

impl PageQualityScore {
    /// Returns whether this page score satisfies the multi-paragraph
    /// extraction oracle thresholds (`gold_tokens > 0`,
    /// `recall >= MIN_ARTICLE_EXTRACTION_RECALL`,
    /// `f1 >= MIN_ARTICLE_EXTRACTION_F1`, and for multi-paragraph pages
    /// `paragraph_coverage >= MIN_ARTICLE_PARAGRAPH_COVERAGE`).
    #[must_use]
    pub fn meets_article_oracle(&self) -> bool {
        self.gold_tokens > 0
            && self.recall >= MIN_ARTICLE_EXTRACTION_RECALL
            && self.f1 >= MIN_ARTICLE_EXTRACTION_F1
            && (self.gold_paragraphs <= 1
                || self.paragraph_coverage >= MIN_ARTICLE_PARAGRAPH_COVERAGE)
    }
}

/// Aggregated quality metrics for one corpus template family.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TemplateScore {
    /// Number of pages scored in this template family.
    pub pages: usize,
    /// Micro-averaged token precision across pages in this template.
    pub micro_precision: f64,
    /// Micro-averaged token recall across pages in this template.
    pub micro_recall: f64,
    /// Micro-averaged token F1 across pages in this template.
    pub micro_f1: f64,
    /// Macro-averaged per-page token F1 across pages in this template.
    pub macro_f1: f64,
    /// Macro-averaged per-page ROUGE-LSum across pages in this template.
    pub macro_rouge_lsum: f64,
}

/// Complete quality-and-cost evaluation of one extractor over the corpus.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExtractorEvaluation {
    /// Extractor identifier (`dom-smoothie`, `rs-trafilatura`, `streaming-main`, ...).
    pub extractor: String,
    /// Total pages scored.
    pub pages_scored: usize,
    /// Corpus-wide micro-averaged token precision.
    pub micro_precision: f64,
    /// Corpus-wide micro-averaged token recall.
    pub micro_recall: f64,
    /// Corpus-wide micro-averaged token F1.
    pub micro_f1: f64,
    /// Corpus-wide macro-averaged per-page token F1.
    pub macro_f1: f64,
    /// Corpus-wide macro-averaged per-page ROUGE-LSum.
    pub macro_rouge_lsum: f64,
    /// Quality breakdown by template family.
    pub by_template: BTreeMap<String, TemplateScore>,
    /// Elapsed wall-clock time in milliseconds.
    pub wall_ms: f64,
    /// Process user CPU time consumed in seconds.
    pub cpu_user_s: f64,
    /// Process system/kernel CPU time consumed in seconds.
    pub cpu_sys_s: f64,
    /// Normalized total CPU seconds per 1,000 pages (`CPU·s / 1,000 pages`).
    pub cpu_s_per_1k_pages: f64,
    /// Normalized memory-time integral per 1,000 pages (`RAM·GB·s / 1,000 pages`).
    pub ram_gb_s_per_1k_pages: f64,
    /// Peak resident memory observed during the run in bytes.
    pub peak_rss_bytes: u64,
    /// Structural `CountedWork` counters recorded during extraction.
    pub counted_work: Metric<BTreeMap<String, u64>>,
    /// Whether this extractor lies on the non-dominated Pareto frontier over
    /// `(macro_f1 ↑, macro_rouge_lsum ↑, cpu_s_per_1k_pages ↓, ram_gb_s_per_1k_pages ↓)`.
    pub on_pareto_frontier: bool,
}

/// Structured output report of `just bench extraction`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExtractionReport {
    /// Schema version (`goodfetch-bench.extraction.v1`).
    pub schema_version: String,
    /// Host identity stamped by the fail-closed host contract when run via [`run_extraction`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_identity: Option<HostIdentity>,
    /// Execution class (`strict-exclusive` or `dev-isolated`) when run via [`run_extraction`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_class: Option<ExecutionClass>,
    /// Whether this report is publishable (`strict-exclusive` and quiet-host valid).
    #[serde(default)]
    pub publishable: bool,
    /// Quiet-host warnings collected under `--allow-invalidated-artifact`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_warnings: Vec<String>,
    /// Corpus origin (`proving-ground:corpus.localhost` or `local-corpus:<path>`).
    pub corpus_source: String,
    /// Deterministic seed when backed by the Proving ground.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<u64>,
    /// Pages per template when backed by the Proving ground.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pages_per_template: Option<u64>,
    /// Total pages scored across all templates.
    pub total_pages: usize,
    /// Distinct template labels present in the corpus.
    pub templates: Vec<String>,
    /// Per-extractor quality and resource-cost evaluations.
    pub evaluations: Vec<ExtractorEvaluation>,
    /// Extractor identifiers lying on the non-dominated speed–quality Pareto frontier.
    pub pareto_frontier: Vec<String>,
    /// Verified OSI license manifests for every ingested extraction dataset (`#4673`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ingested_datasets: Vec<DatasetLicenseManifest>,
    /// Recorded exclusion notes for optional datasets (such as non-OSI/NC `WCXB`) skipped before download/vendoring (`#4673`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_datasets: Vec<DatasetExclusionNote>,
}

impl ExtractionReport {
    /// Renders a human-readable Markdown summary table of the Pareto evaluations.
    #[must_use]
    pub fn format_markdown_table(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "# Extraction Quality & Cost Pareto Report ({}, {} pages)\n",
            self.corpus_source, self.total_pages
        );
        out.push_str(
            "| Extractor | Micro-F1 | Macro-F1 | ROUGE-LSum | CPU·s / 1k | RAM·GB·s / 1k | Pareto |\n",
        );
        out.push_str("|---|---:|---:|---:|---:|---:|:---:|\n");
        for eval in &self.evaluations {
            let mark = if eval.on_pareto_frontier { "yes" } else { "no" };
            let _ = writeln!(
                out,
                "| `{}` | {:.4} | {:.4} | {:.4} | {:.4} | {:.6} | {} |",
                eval.extractor,
                eval.micro_f1,
                eval.macro_f1,
                eval.macro_rouge_lsum,
                eval.cpu_s_per_1k_pages,
                eval.ram_gb_s_per_1k_pages,
                mark,
            );
        }
        if !self.ingested_datasets.is_empty() {
            out.push_str("\n## Ingested Extraction Datasets (Verified OSI Allowlist)\n\n");
            for ds in &self.ingested_datasets {
                let _ = writeln!(
                    out,
                    "- `{}`: `{}` (version `{}`)",
                    ds.dataset_id, ds.spdx_license, ds.version
                );
            }
        }
        if !self.excluded_datasets.is_empty() {
            out.push_str("\n## Excluded Optional Datasets (SPDX Gate)\n\n");
            for note in &self.excluded_datasets {
                let _ = writeln!(
                    out,
                    "- `{}` (declared `{}`): {}",
                    note.dataset_id,
                    note.declared_spdx.as_deref().unwrap_or("missing"),
                    note.detail
                );
            }
        }
        out
    }
}

/// Request parameters for `goodfetch-bench extraction`.
#[derive(Clone, Debug)]
pub struct ExtractionRequest {
    /// Deterministic Proving ground seed (ignored when `local_corpus` is set).
    pub seed: u64,
    /// Number of pages per template fetched from the Proving ground (`1..=1000`).
    pub pages_per_template: u64,
    /// Optional out-of-Git local open-license corpus directory.
    pub local_corpus: Option<PathBuf>,
    /// Optional `WebMainBench` (`Apache-2.0`) dataset directory or `.jsonl` file (`#4673`).
    pub webmainbench: Option<PathBuf>,
    /// Optional `WCXB` license manifest or directory gated on SPDX OSI verification prior to download/vendoring (`#4673`).
    pub wcxb_manifest: Option<PathBuf>,
    /// Include Proving ground `article.localhost` `answer.paragraphs` multi-paragraph gold pages alongside `corpus.localhost`.
    pub include_article_paragraphs: bool,
    /// Optional path to an already built `goodfetch-proving-ground` binary.
    pub proving_ground_bin: Option<PathBuf>,
    /// Optional address of an already running `goodfetch-proving-ground` server.
    pub proving_ground_addr: Option<SocketAddr>,
    /// Whether to include the naive `<main>` selector baseline alongside Goodfetch extractors.
    pub include_naive_baseline: bool,
    /// Execution class (`strict-exclusive` default; `dev-isolated` with `--allow-dev-slot`).
    pub execution_class: ExecutionClass,
    /// Allow `dev-isolated` runs to proceed with `invalidated_host` when quiet-host checks fail.
    pub allow_invalidated_artifact: bool,
    /// Reserved quiet-share cores for `dev-isolated` runs.
    pub quiet_cores: Vec<u32>,
    /// Optional explicit host lock file path override (used by parallel tests).
    pub lock_path: Option<PathBuf>,
    /// Cargo build profile label stamped into `HostIdentity`.
    pub build_profile: String,
    /// Exact reproduction command line stamped into `HostIdentity`.
    pub reproduction_command: String,
    /// Optional path to write the JSON [`ExtractionReport`].
    pub json_out: Option<PathBuf>,
}

impl Default for ExtractionRequest {
    fn default() -> Self {
        Self {
            seed: DEFAULT_CORPUS_SEED,
            pages_per_template: DEFAULT_PAGES_PER_TEMPLATE,
            local_corpus: None,
            webmainbench: None,
            wcxb_manifest: None,
            include_article_paragraphs: true,
            proving_ground_bin: None,
            proving_ground_addr: None,
            include_naive_baseline: false,
            execution_class: ExecutionClass::StrictExclusive,
            allow_invalidated_artifact: false,
            quiet_cores: Vec::new(),
            lock_path: None,
            build_profile: "bench".to_owned(),
            reproduction_command: "goodfetch-bench extraction".to_owned(),
            json_out: None,
        }
    }
}

/// Runs the Layer 2 extraction quality-and-cost Pareto benchmark on the active host.
///
/// # Errors
///
/// Returns [`MicroError`] on host-gate refusal, invalid parameters, corpus loading failure, or I/O error.
pub fn run_extraction(request: &ExtractionRequest) -> Result<ExtractionReport, MicroError> {
    let backend = native_backend();
    run_extraction_with_backend(request, backend.as_ref())
}

/// Runs the Layer 2 extraction quality-and-cost Pareto benchmark using an explicit [`HostBackend`].
///
/// # Errors
///
/// Returns [`MicroError`] on host-gate refusal, invalid parameters, corpus loading failure, or I/O error.
pub fn run_extraction_with_backend(
    request: &ExtractionRequest,
    backend: &dyn HostBackend,
) -> Result<ExtractionReport, MicroError> {
    run_extraction_with_backend_locked(request, backend, false)
}

pub(crate) fn run_extraction_with_backend_locked(
    request: &ExtractionRequest,
    backend: &dyn HostBackend,
    lock_already_held: bool,
) -> Result<ExtractionReport, MicroError> {
    if request.local_corpus.is_none()
        && request.webmainbench.is_none()
        && (request.pages_per_template == 0 || request.pages_per_template > 1000)
    {
        return Err(MicroError::InvalidArgument(format!(
            "--pages must be in 1..=1000, got {}",
            request.pages_per_template
        )));
    }
    if request.pages_per_template > 1000 {
        return Err(MicroError::InvalidArgument(format!(
            "--pages must be in 0..=1000, got {}",
            request.pages_per_template
        )));
    }

    let session = open_host_session(
        &HostSessionParams {
            lock_label: "extraction",
            execution_class: request.execution_class,
            allow_invalidated_artifact: request.allow_invalidated_artifact,
            requires_timed_gate: true,
            lock_already_held,
            page_cache: PageCacheMode::Warm,
            network_shaper: crate::types::NetworkShaperMode::None,
            quiet_cores: &request.quiet_cores,
            lock_path: request.lock_path.as_deref(),
            build_profile: &request.build_profile,
            reproduction_command: &request.reproduction_command,
        },
        backend,
    )?;

    let loaded = load_extraction_datasets(request)?;

    let mut extractors = ExtractorKind::default_suite().to_vec();
    if request.include_naive_baseline {
        extractors.push(ExtractorKind::NaiveMainSelector);
    }

    let mut report = evaluate_corpus(
        loaded.corpus_source,
        loaded.seed,
        loaded.pages_per_template,
        &loaded.pages,
        &extractors,
    )?;
    report.publishable = session.host_identity.is_publishable();
    report.host_identity = Some(session.host_identity);
    report.execution_class = Some(request.execution_class);
    report.host_warnings = session.host_warnings;
    report.ingested_datasets = loaded.ingested_datasets;
    report.excluded_datasets = loaded.excluded_datasets;

    write_pretty_json(request.json_out.as_deref(), &report, "ExtractionReport")?;

    Ok(report)
}

struct LoadedExtractionDatasets {
    corpus_source: String,
    seed: Option<u64>,
    pages_per_template: Option<u64>,
    pages: Vec<ExtractionCorpusPage>,
    ingested_datasets: Vec<DatasetLicenseManifest>,
    excluded_datasets: Vec<DatasetExclusionNote>,
}

fn load_extraction_datasets(
    request: &ExtractionRequest,
) -> Result<LoadedExtractionDatasets, MicroError> {
    let mut ingested_datasets: Vec<DatasetLicenseManifest> = Vec::new();
    let mut excluded_datasets: Vec<DatasetExclusionNote> = Vec::new();
    let mut sources: Vec<String> = Vec::new();
    let mut pages: Vec<ExtractionCorpusPage> = Vec::new();
    let mut seed: Option<u64> = None;
    let mut pages_per_template: Option<u64> = None;

    // 1. Optional WCXB ingestion is gated strictly on SPDX OSI verification BEFORE
    //    any download, vendoring, or payload file read (#4673).
    if let Some(wcxb_path) = request.wcxb_manifest.as_deref() {
        match gate_optional_wcxb_ingestion(&WcxbCandidate::Path(wcxb_path.to_path_buf())) {
            SpdxGateDecision::Excluded(note) => {
                excluded_datasets.push(note);
            }
            SpdxGateDecision::Approved(manifest) => {
                if wcxb_path.is_dir() {
                    let (_, wcxb_pages) = load_webmainbench_corpus(wcxb_path)?;
                    pages.extend(wcxb_pages);
                    sources.push(format!("wcxb:{}", wcxb_path.display()));
                }
                ingested_datasets.push(manifest);
            }
        }
    }

    // 2. Local open-license corpus hook (verify license manifest if present).
    if let Some(dir) = request.local_corpus.as_deref() {
        if let Some(manifest_path) = datasets::resolve_license_manifest_path(dir) {
            let manifest = load_dataset_license_manifest(&manifest_path)?;
            if let Err(exclusion) = verify_dataset_license_manifest(&manifest) {
                return Err(MicroError::InvalidArgument(format!(
                    "refusing to ingest local corpus `{}`: {}",
                    dir.display(),
                    exclusion.detail
                )));
            }
            ingested_datasets.push(manifest);
        }
        pages.extend(load_local_corpus(dir)?);
        sources.push(format!("local-corpus:{}", dir.display()));
    } else if request.pages_per_template > 0 {
        let handle = match request.proving_ground_addr {
            Some(addr) => ProvingGroundHandle::connect(addr),
            None => {
                ProvingGroundHandle::start(request.seed, request.proving_ground_bin.as_deref())?
            }
        };
        pages.extend(load_proving_ground_corpus(
            &handle,
            request.pages_per_template,
        )?);
        ingested_datasets.push(proving_ground_dataset_manifest(
            PROVING_GROUND_CORPUS_DATASET_ID,
        ));
        sources.push(format!("proving-ground:{CORPUS_HOST}"));
        if request.include_article_paragraphs {
            pages.extend(load_proving_ground_article_corpus(
                &handle,
                request.pages_per_template,
            )?);
            ingested_datasets.push(proving_ground_dataset_manifest(
                PROVING_GROUND_ARTICLES_DATASET_ID,
            ));
            sources.push(format!("proving-ground:{ARTICLE_HOST}"));
        }
        seed = Some(request.seed);
        pages_per_template = Some(request.pages_per_template);
    }

    // 3. WebMainBench (Apache-2.0) multi-paragraph gold corpus (#4673).
    if let Some(wmb_path) = request.webmainbench.as_deref() {
        let (manifest, wmb_pages) = load_webmainbench_corpus(wmb_path)?;
        ingested_datasets.push(manifest);
        pages.extend(wmb_pages);
        sources.push(format!("webmainbench:{}", wmb_path.display()));
    }

    for ds in &ingested_datasets {
        if let Err(exclusion) = verify_dataset_license_manifest(ds) {
            return Err(MicroError::InvalidArgument(format!(
                "ingested dataset `{}` failed OSI license allowlist verification: {}",
                exclusion.dataset_id, exclusion.detail
            )));
        }
    }

    Ok(LoadedExtractionDatasets {
        corpus_source: sources.join("+"),
        seed,
        pages_per_template,
        pages,
        ingested_datasets,
        excluded_datasets,
    })
}

/// Loads the deterministic 5-template extraction corpus and its seed-derived
/// ground truth from a running Proving ground.
///
/// # Errors
///
/// Returns [`MicroError`] if the Proving ground fails to serve answers or HTML pages.
pub fn load_proving_ground_corpus(
    pg: &ProvingGroundHandle,
    pages_per_template: u64,
) -> Result<Vec<ExtractionCorpusPage>, MicroError> {
    let answers_path = format!("{CORPUS_ANSWERS_ROUTE}/{pages_per_template}");
    let answers: CorpusAnswers = pg.get_json(&answers_path)?;
    if answers.pages.is_empty() {
        return Err(MicroError::WorkerFailed {
            brick: "extraction".to_owned(),
            detail: format!("proving-ground `{answers_path}` returned zero corpus pages"),
        });
    }

    let paths: Vec<String> = answers.pages.iter().map(|p| p.path.clone()).collect();
    let htmls = pg.fetch_html_batch(CORPUS_HOST, &paths)?;
    let pages = answers
        .pages
        .into_iter()
        .zip(htmls)
        .map(|(answer, html)| ExtractionCorpusPage {
            path: answer.path,
            template: answer.template,
            title: answer.title,
            html,
            blocks: answer.blocks,
            boilerplate: answer.boilerplate,
            dataset: PROVING_GROUND_CORPUS_DATASET_ID.to_owned(),
        })
        .collect();
    Ok(pages)
}

#[derive(Deserialize)]
struct LocalManifest {
    pages: Vec<LocalManifestPage>,
}

#[derive(Deserialize)]
struct LocalManifestPage {
    #[serde(default)]
    path: Option<String>,
    html_file: String,
    #[serde(default = "default_local_template")]
    template: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    blocks: Vec<CorpusBlock>,
    #[serde(default)]
    main_text: Option<String>,
    #[serde(default)]
    boilerplate: Vec<String>,
}

#[derive(Deserialize)]
struct LocalSidecarJson {
    #[serde(default = "default_local_template")]
    template: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    blocks: Vec<CorpusBlock>,
    #[serde(default)]
    main_text: Option<String>,
    #[serde(default)]
    boilerplate: Vec<String>,
}

fn default_local_template() -> String {
    "local".to_owned()
}

/// Loads an out-of-Git local open-license extraction corpus directory.
///
/// Accepts either:
/// 1. A `manifest.json` file listing `{ "pages": [{ "html_file", "template", "title", "blocks" | "main_text" }] }`, or
/// 2. Paired `<stem>.html` + `<stem>.json` (or `<stem>.txt`) files in `dir`.
///
/// # Errors
///
/// Fails closed with [`MicroError`] if `dir` does not exist, contains no valid
/// pages, or has malformed JSON/UTF-8 files.
pub fn load_local_corpus(dir: &Path) -> Result<Vec<ExtractionCorpusPage>, MicroError> {
    if !dir.is_dir() {
        return Err(MicroError::InvalidArgument(format!(
            "local corpus directory `{}` does not exist or is not a directory",
            dir.display()
        )));
    }

    let manifest_path = dir.join("manifest.json");
    if manifest_path.is_file() {
        return load_local_manifest(dir, &manifest_path);
    }
    load_local_paired_files(dir)
}

#[expect(
    clippy::disallowed_methods,
    reason = "local open-license corpus manifest loading runs synchronously outside any Tokio runtime"
)]
fn load_local_manifest(
    dir: &Path,
    manifest_path: &Path,
) -> Result<Vec<ExtractionCorpusPage>, MicroError> {
    let raw = std::fs::read_to_string(manifest_path).map_err(|source| MicroError::Io {
        context: format!(
            "reading local corpus manifest `{}`",
            manifest_path.display()
        ),
        source,
    })?;
    let manifest: LocalManifest =
        serde_json::from_str(&raw).map_err(|source| MicroError::Json {
            context: format!(
                "parsing local corpus manifest `{}`",
                manifest_path.display()
            ),
            source,
        })?;
    if manifest.pages.is_empty() {
        return Err(MicroError::InvalidArgument(format!(
            "local corpus manifest `{}` lists zero pages",
            manifest_path.display()
        )));
    }
    let mut pages = Vec::with_capacity(manifest.pages.len());
    for entry in manifest.pages {
        let html_path = dir.join(&entry.html_file);
        let html = std::fs::read_to_string(&html_path).map_err(|source| MicroError::Io {
            context: format!("reading local corpus HTML `{}`", html_path.display()),
            source,
        })?;
        let blocks = resolve_local_blocks(entry.blocks, entry.main_text.as_deref(), &html_path)?;
        pages.push(ExtractionCorpusPage {
            path: entry.path.unwrap_or_else(|| entry.html_file.clone()),
            template: entry.template,
            title: entry.title,
            html,
            blocks,
            boilerplate: entry.boilerplate,
            dataset: "local-corpus".to_owned(),
        });
    }
    Ok(pages)
}

#[expect(
    clippy::disallowed_methods,
    reason = "local open-license corpus directory traversal runs synchronously outside any Tokio runtime"
)]
fn load_local_paired_files(dir: &Path) -> Result<Vec<ExtractionCorpusPage>, MicroError> {
    let mut html_files = Vec::new();
    let entries = std::fs::read_dir(dir).map_err(|source| MicroError::Io {
        context: format!("listing local corpus directory `{}`", dir.display()),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| MicroError::Io {
            context: format!("iterating local corpus directory `{}`", dir.display()),
            source,
        })?;
        let path = entry.path();
        if path.is_file() && path.extension().is_some_and(|ext| ext == "html") {
            html_files.push(path);
        }
    }
    html_files.sort();

    if html_files.is_empty() {
        return Err(MicroError::InvalidArgument(format!(
            "local corpus directory `{}` contains neither `manifest.json` nor `*.html` files",
            dir.display()
        )));
    }

    let mut pages = Vec::with_capacity(html_files.len());
    for html_path in html_files {
        let html = std::fs::read_to_string(&html_path).map_err(|source| MicroError::Io {
            context: format!("reading local corpus HTML `{}`", html_path.display()),
            source,
        })?;
        let json_path = html_path.with_extension("json");
        let txt_path = html_path.with_extension("txt");
        let file_name = html_path
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());

        if json_path.is_file() {
            let raw = std::fs::read_to_string(&json_path).map_err(|source| MicroError::Io {
                context: format!("reading local corpus sidecar `{}`", json_path.display()),
                source,
            })?;
            let sidecar: LocalSidecarJson =
                serde_json::from_str(&raw).map_err(|source| MicroError::Json {
                    context: format!("parsing local corpus sidecar `{}`", json_path.display()),
                    source,
                })?;
            let blocks =
                resolve_local_blocks(sidecar.blocks, sidecar.main_text.as_deref(), &json_path)?;
            pages.push(ExtractionCorpusPage {
                path: file_name,
                template: sidecar.template,
                title: sidecar.title,
                html,
                blocks,
                boilerplate: sidecar.boilerplate,
                dataset: "local-corpus".to_owned(),
            });
        } else if txt_path.is_file() {
            let main_text =
                std::fs::read_to_string(&txt_path).map_err(|source| MicroError::Io {
                    context: format!("reading local corpus ground truth `{}`", txt_path.display()),
                    source,
                })?;
            let blocks = resolve_local_blocks(Vec::new(), Some(&main_text), &txt_path)?;
            pages.push(ExtractionCorpusPage {
                path: file_name,
                template: default_local_template(),
                title: String::new(),
                html,
                blocks,
                boilerplate: Vec::new(),
                dataset: "local-corpus".to_owned(),
            });
        } else {
            return Err(MicroError::InvalidArgument(format!(
                "local corpus HTML `{}` is missing a matching `.json` or `.txt` ground-truth file",
                html_path.display()
            )));
        }
    }

    Ok(pages)
}

fn resolve_local_blocks(
    blocks: Vec<CorpusBlock>,
    main_text: Option<&str>,
    source_path: &Path,
) -> Result<Vec<CorpusBlock>, MicroError> {
    if !blocks.is_empty() {
        return Ok(blocks);
    }
    if let Some(text) = main_text {
        let parsed: Vec<CorpusBlock> = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(|line| CorpusBlock {
                kind: CorpusBlockKind::Paragraph,
                text: line.to_owned(),
            })
            .collect();
        if !parsed.is_empty() {
            return Ok(parsed);
        }
    }
    Err(MicroError::InvalidArgument(format!(
        "local corpus entry `{}` has empty ground truth (`blocks` and `main_text` both empty)",
        source_path.display()
    )))
}

/// Evaluates `extractors` across `pages` and computes the speed–quality Pareto frontier.
///
/// # Errors
///
/// Returns [`MicroError`] if `pages` or `extractors` is empty.
pub fn evaluate_corpus(
    corpus_source: String,
    seed: Option<u64>,
    pages_per_template: Option<u64>,
    pages: &[ExtractionCorpusPage],
    extractors: &[ExtractorKind],
) -> Result<ExtractionReport, MicroError> {
    if pages.is_empty() {
        return Err(MicroError::InvalidArgument(
            "cannot evaluate an empty extraction corpus".to_owned(),
        ));
    }
    if extractors.is_empty() {
        return Err(MicroError::InvalidArgument(
            "cannot evaluate with zero extractors".to_owned(),
        ));
    }

    let mut templates: Vec<String> = Vec::new();
    for page in pages {
        if !templates.contains(&page.template) {
            templates.push(page.template.clone());
        }
    }

    let mut evaluations = Vec::with_capacity(extractors.len());
    for &kind in extractors {
        evaluations.push(evaluate_single_extractor(kind, pages)?);
    }
    let pareto_frontier = compute_pareto_frontier(&mut evaluations);

    Ok(ExtractionReport {
        schema_version: EXTRACTION_REPORT_SCHEMA_VERSION.to_owned(),
        host_identity: None,
        execution_class: None,
        publishable: false,
        host_warnings: Vec::new(),
        corpus_source,
        seed,
        pages_per_template,
        total_pages: pages.len(),
        templates,
        evaluations,
        pareto_frontier,
        ingested_datasets: Vec::new(),
        excluded_datasets: Vec::new(),
    })
}

/// Sentinel [`Extractor`] that always returns `None` so `goodfetch-extractor`
/// runs its exact `outside_landmarks` fallback path without Readability/Trafilatura.
struct FallbackOnlyExtractor;

impl Extractor for FallbackOnlyExtractor {
    fn main_content(&self, _document: ParsedHtml, _url: &str) -> Option<Found> {
        None
    }

    fn main_content_or_document(
        &self,
        document: ParsedHtml,
        _url: &str,
        _work: &CountedWork,
    ) -> Result<Found, ParsedHtml> {
        Err(document)
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "page counts and nanosecond durations in benchmark summaries stay well within f64 precision"
)]
#[expect(
    clippy::disallowed_methods,
    reason = "measures real wall-clock extraction duration with Instant::now in the benchmark harness (ADR 0059)"
)]
fn evaluate_single_extractor(
    kind: ExtractorKind,
    pages: &[ExtractionCorpusPage],
) -> Result<ExtractorEvaluation, MicroError> {
    let work = CountedWork::default();
    let streaming = matches!(kind, ExtractorKind::StreamingMain).then(|| Streaming::new(&work));
    let stream_main_selector = if matches!(kind, ExtractorKind::StreamingMain) {
        Some(
            StreamSelector::of("main", &work).ok_or_else(|| MicroError::WorkerFailed {
                brick: "extraction/streaming-main".to_owned(),
                detail: "failed to compile `main` stream selector".to_owned(),
            })?,
        )
    } else {
        None
    };

    let pid = std::process::id();
    let rss_before = private_resident_bytes_of(pid)
        .or_else(|_| peak_resident_bytes())
        .unwrap_or(0);
    let (user_before, sys_before) = self_cpu_time_ns();
    let wall_start = Instant::now();

    let mut total_matched = 0u64;
    let mut total_pred = 0u64;
    let mut total_gold = 0u64;
    let mut f1_sum = 0.0f64;
    let mut rouge_sum = 0.0f64;
    let mut by_template_acc: BTreeMap<String, TemplateAccumulator> = BTreeMap::new();
    let mut peak_rss = rss_before;
    let mut ram_gb_seconds = 0.0f64;
    let mut last_sample = wall_start;

    let formats_request = FormatsRequest {
        text: Some(Asked),
        ..Default::default()
    };

    for (index, page) in pages.iter().enumerate() {
        let url = format!("http://{CORPUS_HOST}{}", page.path);
        let extracted = extract_page_text(
            kind,
            &page.html,
            &url,
            &formats_request,
            &work,
            streaming.as_ref(),
            stream_main_selector.as_ref(),
        );
        let score = score_page(&extracted, &page.blocks);

        total_matched = total_matched.saturating_add(score.matched_tokens);
        total_pred = total_pred.saturating_add(score.pred_tokens);
        total_gold = total_gold.saturating_add(score.gold_tokens);
        f1_sum += score.f1;
        rouge_sum += score.rouge_lsum;

        let entry = by_template_acc.entry(page.template.clone()).or_default();
        entry.record(score);

        // Sample resident memory periodically to integrate RAM·GB·s accurately
        // without dominating extraction time on tiny pages.
        if index % 8 == 7 || index + 1 == pages.len() {
            let now = Instant::now();
            let dt = now.duration_since(last_sample).as_secs_f64();
            last_sample = now;
            let rss_now = private_resident_bytes_of(pid)
                .or_else(|_| peak_resident_bytes())
                .unwrap_or(rss_before);
            peak_rss = peak_rss.max(rss_now);
            ram_gb_seconds += accumulate_ram_gb_seconds(rss_now, dt);
        }
    }

    let wall_elapsed = wall_start.elapsed();
    let (user_after, sys_after) = self_cpu_time_ns();
    let cpu_user_s = user_after.saturating_sub(user_before) as f64 / 1_000_000_000.0;
    let cpu_sys_s = sys_after.saturating_sub(sys_before) as f64 / 1_000_000_000.0;
    let wall_s = wall_elapsed.as_secs_f64();
    let cpu_total_s = cpu_user_s + cpu_sys_s;
    let scale_to_1k = 1000.0 / (pages.len() as f64);

    let (micro_precision, micro_recall, micro_f1) =
        precision_recall_f1(total_matched, total_pred, total_gold);
    let page_avg_f1 = f1_sum / (pages.len() as f64);
    let page_avg_rouge = rouge_sum / (pages.len() as f64);

    let by_template = by_template_acc
        .into_iter()
        .map(|(template, acc)| (template, acc.finish()))
        .collect();

    Ok(ExtractorEvaluation {
        extractor: kind.label().to_owned(),
        pages_scored: pages.len(),
        micro_precision,
        micro_recall,
        micro_f1,
        macro_f1: page_avg_f1,
        macro_rouge_lsum: page_avg_rouge,
        by_template,
        wall_ms: wall_s * 1_000.0,
        cpu_user_s,
        cpu_sys_s,
        cpu_s_per_1k_pages: cpu_total_s * scale_to_1k,
        ram_gb_s_per_1k_pages: ram_gb_seconds * scale_to_1k,
        peak_rss_bytes: peak_rss,
        counted_work: snapshot_counted_work(&work),
        on_pareto_frontier: false,
    })
}

fn extract_page_text(
    kind: ExtractorKind,
    html: &str,
    url: &str,
    formats_request: &FormatsRequest,
    work: &CountedWork,
    streaming: Option<&Streaming>,
    stream_main_selector: Option<&StreamSelector>,
) -> String {
    match kind {
        ExtractorKind::DomSmoothie => run_goodfetch_formats(
            html,
            url,
            formats_request,
            Chosen {
                built_in: BuiltIn::DomSmoothie,
                attempts: Attempts::Retry,
            }
            .extractor(),
            work,
        ),
        ExtractorKind::DomSmoothieSingle => run_goodfetch_formats(
            html,
            url,
            formats_request,
            Chosen {
                built_in: BuiltIn::DomSmoothie,
                attempts: Attempts::SingleAttempt,
            }
            .extractor(),
            work,
        ),
        ExtractorKind::RsTrafilatura => run_goodfetch_formats(
            html,
            url,
            formats_request,
            Chosen {
                built_in: BuiltIn::Trafilatura,
                attempts: Attempts::SingleAttempt,
            }
            .extractor(),
            work,
        ),
        ExtractorKind::LandmarksFallback => {
            static FALLBACK: FallbackOnlyExtractor = FallbackOnlyExtractor;
            run_goodfetch_formats(html, url, formats_request, &FALLBACK, work)
        }
        ExtractorKind::StreamingMain => {
            if let (Some(stream), Some(selector)) = (streaming, stream_main_selector) {
                let queries = [Query {
                    selector,
                    first: false,
                }];
                if let Some(groups) = stream.read(html, &queries)
                    && let Some(matches) = groups.first()
                {
                    return matches
                        .iter()
                        .map(|item| item.text.as_str())
                        .collect::<Vec<_>>()
                        .join("\n");
                }
            }
            // Fall back to DOM `<main>` selection when `Streaming` declines malformed/select markup.
            naive_main_selector_text_with_work(html, work)
        }
        ExtractorKind::NaiveMainSelector => naive_main_selector_text_with_work(html, work),
    }
}

fn run_goodfetch_formats(
    html: &str,
    url: &str,
    request: &FormatsRequest,
    extractor: &dyn Extractor,
    work: &CountedWork,
) -> String {
    let context = Context {
        clean_up: None,
        extractor,
        work: work.clone(),
    };
    let document = Document {
        html,
        url,
        base_url: url,
        serialization: Serialization::Served,
    };
    formats(&document, request, &context)
        .text
        .unwrap_or_default()
}

/// Extracts text strictly from `<main>` elements using `CountedWork::parse_html`
/// (returns an empty string when the document has no `<main>` element).
#[must_use]
pub fn naive_main_selector_text(html: &str) -> String {
    naive_main_selector_text_with_work(html, &CountedWork::default())
}

#[expect(
    clippy::disallowed_methods,
    reason = "naive <main> baseline explicitly parses HTML via CountedWork to compare against Goodfetch extractors"
)]
fn naive_main_selector_text_with_work(html: &str, work: &CountedWork) -> String {
    let doc = work.parse_html(Row::PageParses, html);
    let matcher = work.literal_selector(Row::PageSelectorCompilations, "main");
    let sel = doc.select_matcher(&matcher);
    if sel.is_empty() {
        return String::new();
    }
    sel.text().to_string()
}

#[derive(Default)]
struct TemplateAccumulator {
    pages: usize,
    matched: u64,
    pred: u64,
    gold: u64,
    f1_sum: f64,
    rouge_sum: f64,
}

impl TemplateAccumulator {
    fn record(&mut self, score: PageQualityScore) {
        self.pages += 1;
        self.matched = self.matched.saturating_add(score.matched_tokens);
        self.pred = self.pred.saturating_add(score.pred_tokens);
        self.gold = self.gold.saturating_add(score.gold_tokens);
        self.f1_sum += score.f1;
        self.rouge_sum += score.rouge_lsum;
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "template page count is small and fits cleanly in f64"
    )]
    fn finish(self) -> TemplateScore {
        let (micro_precision, micro_recall, micro_f1) =
            precision_recall_f1(self.matched, self.pred, self.gold);
        let denom = self.pages.max(1) as f64;
        TemplateScore {
            pages: self.pages,
            micro_precision,
            micro_recall,
            micro_f1,
            macro_f1: self.f1_sum / denom,
            macro_rouge_lsum: self.rouge_sum / denom,
        }
    }
}

/// Tokenizes text into lowercased alphanumeric word tokens for F1 and ROUGE-LSum.
#[must_use]
pub fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            for lower in ch.to_lowercase() {
                current.push(lower);
            }
        } else if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// Converts a Proving ground [`ArticleAnswer`]'s full reference paragraphs into
/// [`CorpusBlock`] ground-truth blocks for token F1 and ROUGE-LSum scoring.
#[must_use]
pub fn article_reference_blocks(answer: &ArticleAnswer) -> Vec<CorpusBlock> {
    answer
        .paragraphs
        .iter()
        .map(|text| CorpusBlock {
            kind: CorpusBlockKind::Paragraph,
            text: text.clone(),
        })
        .collect()
}

/// Scores an extracted `main_text` candidate against the Proving ground's full
/// reference body paragraphs in [`ArticleAnswer::paragraphs`] (never title-only).
#[must_use]
pub fn score_article_page(predicted_text: &str, answer: &ArticleAnswer) -> PageQualityScore {
    let gold_blocks = article_reference_blocks(answer);
    score_page(predicted_text, &gold_blocks)
}

/// Scores an extracted plain-text candidate against seed-derived ground-truth blocks.
#[must_use]
pub fn score_page(predicted_text: &str, gold_blocks: &[CorpusBlock]) -> PageQualityScore {
    let pred_tokens_vec = tokenize(predicted_text);
    let gold_sentences: Vec<Vec<String>> = gold_blocks
        .iter()
        .flat_map(|block| split_sentences(&block.text))
        .map(|s| tokenize(&s))
        .filter(|toks| !toks.is_empty())
        .collect();
    let gold_tokens_vec: Vec<String> = gold_sentences.iter().flatten().cloned().collect();

    let mut gold_counts: BTreeMap<&str, u64> = BTreeMap::new();
    for tok in &gold_tokens_vec {
        *gold_counts.entry(tok.as_str()).or_insert(0) += 1;
    }
    let mut matched = 0u64;
    for tok in &pred_tokens_vec {
        if let Some(remaining) = gold_counts.get_mut(tok.as_str())
            && *remaining > 0
        {
            *remaining -= 1;
            matched += 1;
        }
    }

    let pred_count = u64::try_from(pred_tokens_vec.len()).unwrap_or(u64::MAX);
    let gold_count = u64::try_from(gold_tokens_vec.len()).unwrap_or(u64::MAX);
    let (precision, recall, f1) = precision_recall_f1(matched, pred_count, gold_count);

    let pred_sentences: Vec<Vec<String>> = split_sentences(predicted_text)
        .into_iter()
        .map(|s| tokenize(&s))
        .filter(|toks| !toks.is_empty())
        .collect();
    let rouge_lsum = compute_rouge_lsum(&gold_sentences, &pred_sentences);
    let (gold_paragraphs, covered_paragraphs, paragraph_coverage) =
        compute_paragraph_coverage(&pred_tokens_vec, gold_blocks);

    PageQualityScore {
        precision,
        recall,
        f1,
        rouge_lsum,
        matched_tokens: matched,
        pred_tokens: pred_count,
        gold_tokens: gold_count,
        gold_paragraphs,
        covered_paragraphs,
        paragraph_coverage,
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "paragraph and token counts per page fit well within f64 mantissa"
)]
fn compute_paragraph_coverage(
    pred_tokens: &[String],
    gold_blocks: &[CorpusBlock],
) -> (u64, u64, f64) {
    let mut pred_counts: BTreeMap<&str, u64> = BTreeMap::new();
    for tok in pred_tokens {
        *pred_counts.entry(tok.as_str()).or_insert(0) += 1;
    }

    let mut gold_paragraphs = 0u64;
    let mut covered_paragraphs = 0u64;
    for block in gold_blocks {
        let block_tokens = tokenize(&block.text);
        if block_tokens.is_empty() {
            continue;
        }
        gold_paragraphs = gold_paragraphs.saturating_add(1);
        let mut remaining = pred_counts.clone();
        let mut block_matched = 0u64;
        for tok in &block_tokens {
            if let Some(count) = remaining.get_mut(tok.as_str())
                && *count > 0
            {
                *count -= 1;
                block_matched = block_matched.saturating_add(1);
            }
        }
        let block_recall = block_matched as f64 / block_tokens.len() as f64;
        if block_recall >= MIN_PARAGRAPH_TOKEN_RECALL {
            covered_paragraphs = covered_paragraphs.saturating_add(1);
        }
    }

    let coverage = if gold_paragraphs == 0 {
        0.0
    } else {
        covered_paragraphs as f64 / gold_paragraphs as f64
    };
    (gold_paragraphs, covered_paragraphs, coverage)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "token counts per page/corpus fit well within f64 mantissa"
)]
pub(crate) fn precision_recall_f1(matched: u64, pred: u64, gold: u64) -> (f64, f64, f64) {
    if pred == 0 && gold == 0 {
        return (1.0, 1.0, 1.0);
    }
    if matched == 0 || pred == 0 || gold == 0 {
        return (0.0, 0.0, 0.0);
    }
    let precision = matched as f64 / pred as f64;
    let recall = matched as f64 / gold as f64;
    let f1 = (2.0 * precision * recall) / (precision + recall);
    (precision, recall, f1)
}

fn split_sentences(text: &str) -> Vec<String> {
    let mut sentences = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch == '\n' {
            let trimmed = current.trim();
            if !trimmed.is_empty() {
                sentences.push(trimmed.to_owned());
            }
            current.clear();
        } else {
            current.push(ch);
            if matches!(ch, '.' | '!' | '?') {
                let trimmed = current.trim();
                if !trimmed.is_empty() {
                    sentences.push(trimmed.to_owned());
                }
                current.clear();
            }
        }
    }
    let trimmed = current.trim();
    if !trimmed.is_empty() {
        sentences.push(trimmed.to_owned());
    }
    sentences
}

/// Computes summary-level ROUGE-LSum (Lin 2004): for each reference sentence
/// `r_i`, takes the union of token indices in `r_i` matched in `LCS(r_i, c_j)`
/// across all candidate sentences `c_j`, then computes the F1 score over total
/// reference and candidate token counts.
#[expect(
    clippy::cast_precision_loss,
    reason = "sentence token counts fit well within f64 precision"
)]
#[must_use]
pub fn compute_rouge_lsum(
    reference_sentences: &[Vec<String>],
    candidate_sentences: &[Vec<String>],
) -> f64 {
    let ref_total: usize = reference_sentences.iter().map(Vec::len).sum();
    let cand_total: usize = candidate_sentences.iter().map(Vec::len).sum();
    if ref_total == 0 && cand_total == 0 {
        return 1.0;
    }
    if ref_total == 0 || cand_total == 0 {
        return 0.0;
    }

    let mut union_matched = 0usize;
    for ref_sent in reference_sentences {
        let mut matched_positions = vec![false; ref_sent.len()];
        for cand_sent in candidate_sentences {
            mark_lcs_positions(ref_sent, cand_sent, &mut matched_positions);
        }
        union_matched += matched_positions.iter().filter(|&&hit| hit).count();
    }

    if union_matched == 0 {
        return 0.0;
    }
    let capped = union_matched.min(cand_total);
    let precision = capped as f64 / cand_total as f64;
    let recall = union_matched as f64 / ref_total as f64;
    (2.0 * precision * recall) / (precision + recall)
}

/// Marks the indices of `reference` participating in one longest common
/// subsequence with `candidate`.
fn mark_lcs_positions(reference: &[String], candidate: &[String], matched: &mut [bool]) {
    let m = reference.len();
    let n = candidate.len();
    if m == 0 || n == 0 {
        return;
    }
    let stride = n + 1;
    let mut dp = vec![0u32; (m + 1) * stride];
    for i in 0..m {
        for j in 0..n {
            let next = if reference[i] == candidate[j] {
                dp[i * stride + j] + 1
            } else {
                dp[(i + 1) * stride + j].max(dp[i * stride + j + 1])
            };
            dp[(i + 1) * stride + j + 1] = next;
        }
    }

    let mut i = m;
    let mut j = n;
    while i > 0 && j > 0 {
        if reference[i - 1] == candidate[j - 1] {
            matched[i - 1] = true;
            i -= 1;
            j -= 1;
        } else if dp[(i - 1) * stride + j] >= dp[i * stride + j - 1] {
            i -= 1;
        } else {
            j -= 1;
        }
    }
}

/// Marks each non-dominated evaluation on the 4-objective Pareto frontier
/// `(macro_f1 ↑, macro_rouge_lsum ↑, cpu_s_per_1k_pages ↓, ram_gb_s_per_1k_pages ↓)`
/// and returns the ordered list of frontier extractor labels.
pub fn compute_pareto_frontier(evaluations: &mut [ExtractorEvaluation]) -> Vec<String> {
    let dominated: Vec<bool> = (0..evaluations.len())
        .map(|i| {
            evaluations
                .iter()
                .enumerate()
                .any(|(j, other)| i != j && dominates(other, &evaluations[i]))
        })
        .collect();

    let mut frontier = Vec::new();
    for (eval, is_dominated) in evaluations.iter_mut().zip(dominated) {
        eval.on_pareto_frontier = !is_dominated;
        if eval.on_pareto_frontier {
            frontier.push(eval.extractor.clone());
        }
    }
    frontier
}

fn dominates(a: &ExtractorEvaluation, b: &ExtractorEvaluation) -> bool {
    let at_least_as_good = a.macro_f1 >= b.macro_f1
        && a.macro_rouge_lsum >= b.macro_rouge_lsum
        && a.cpu_s_per_1k_pages <= b.cpu_s_per_1k_pages
        && a.ram_gb_s_per_1k_pages <= b.ram_gb_s_per_1k_pages;
    let strictly_better = a.macro_f1 > b.macro_f1
        || a.macro_rouge_lsum > b.macro_rouge_lsum
        || a.cpu_s_per_1k_pages < b.cpu_s_per_1k_pages
        || a.ram_gb_s_per_1k_pages < b.ram_gb_s_per_1k_pages;
    at_least_as_good && strictly_better
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(text: &str) -> CorpusBlock {
        CorpusBlock {
            kind: CorpusBlockKind::Paragraph,
            text: text.to_owned(),
        }
    }

    #[test]
    fn token_f1_and_rouge_lsum_match_exact_and_partial_extractions() {
        let gold = vec![
            block("The coastal orchard shelters the granite harbour."),
            block("The quiet lantern warms the northern estuary."),
        ];
        let exact = score_page(
            "The coastal orchard shelters the granite harbour.\nThe quiet lantern warms the northern estuary.",
            &gold,
        );
        assert!((exact.precision - 1.0).abs() < 1e-9);
        assert!((exact.recall - 1.0).abs() < 1e-9);
        assert!((exact.f1 - 1.0).abs() < 1e-9);
        assert!((exact.rouge_lsum - 1.0).abs() < 1e-9);

        let noisy = score_page(
            "The coastal orchard shelters the granite harbour. Subscribe to our newsletter for weekly updates.",
            &gold,
        );
        assert!(noisy.precision < 0.7);
        assert!(noisy.recall < 0.7);
        assert!(noisy.f1 < 0.7);
        assert!(noisy.rouge_lsum > 0.3 && noisy.rouge_lsum < 0.8);

        let empty = score_page("", &gold);
        assert!((empty.f1 - 0.0).abs() < 1e-9);
        assert!((empty.rouge_lsum - 0.0).abs() < 1e-9);
    }

    #[test]
    fn score_article_page_rejects_title_only_and_accepts_full_reference_paragraphs() {
        let answer = goodfetch_test_support::ArticleAnswer {
            path: "/sites/5/1".to_owned(),
            title: "Oak Bench & Co.".to_owned(),
            paragraphs: vec![
                "Oak Bench is piece number 1 of the catalogue. Brass hinges hold the lid square across every season. Cedar rails resist damp along the boathouse wall. Each plank is planned flat before oiling.".to_owned(),
                "Harbour crews stack spare oars beside the dry loft. Fresh hemp line dries faster on slatted racks. Painted markers show the draft at every slipway. Morning fog clears quickly once the wind turns.".to_owned(),
                "Toolboxes remain latched while the launch crosses the chop. Iron cleats bolt cleanly through oak gunwales. Spare lanterns hang dry beneath the forward thwart. Canvas covers shed rain before it pools.".to_owned(),
            ],
            id: "S-0000001".to_owned(),
            name: "Oak Bench".to_owned(),
            children: Vec::new(),
        };

        let title_only = score_article_page(&answer.title, &answer);
        assert!(
            !title_only.meets_article_oracle(),
            "title-only extraction must fail full-body oracle: {title_only:?}"
        );
        assert!(title_only.recall < MIN_ARTICLE_EXTRACTION_RECALL);
        assert!(title_only.f1 < MIN_ARTICLE_EXTRACTION_F1);

        let truncated = score_article_page(&answer.paragraphs[0], &answer);
        assert!(
            !truncated.meets_article_oracle(),
            "single-paragraph truncation missing 2/3 of body must fail oracle: {truncated:?}"
        );

        let full_body = answer.paragraphs.join("\n\n");
        let matched = score_article_page(&full_body, &answer);
        assert!(
            matched.meets_article_oracle(),
            "full reference paragraphs must pass oracle: {matched:?}"
        );
        assert!((matched.f1 - 1.0).abs() < 1e-9);
        assert!((matched.rouge_lsum - 1.0).abs() < 1e-9);

        let empty_ref = goodfetch_test_support::ArticleAnswer {
            paragraphs: Vec::new(),
            ..answer
        };
        assert!(
            !score_article_page("", &empty_ref).meets_article_oracle(),
            "empty reference paragraphs must fail closed instead of vacuously passing"
        );
    }

    #[test]
    fn pareto_frontier_retains_non_dominated_speed_quality_tradeoffs() {
        let eval = |name: &str, f1: f64, rouge: f64, cpu: f64, ram: f64| ExtractorEvaluation {
            extractor: name.to_owned(),
            pages_scored: 100,
            micro_precision: f1,
            micro_recall: f1,
            micro_f1: f1,
            macro_f1: f1,
            macro_rouge_lsum: rouge,
            by_template: BTreeMap::new(),
            wall_ms: 10.0,
            cpu_user_s: cpu / 10.0,
            cpu_sys_s: 0.0,
            cpu_s_per_1k_pages: cpu,
            ram_gb_s_per_1k_pages: ram,
            peak_rss_bytes: 1_000_000,
            counted_work: Metric::Measured(BTreeMap::new()),
            on_pareto_frontier: false,
        };

        let mut evals = vec![
            eval("fast-low", 0.60, 0.55, 0.10, 0.001),
            eval("accurate-slow", 0.92, 0.90, 1.20, 0.020),
            eval("dominated", 0.70, 0.65, 1.50, 0.030),
        ];
        let frontier = compute_pareto_frontier(&mut evals);
        assert_eq!(frontier, vec!["fast-low", "accurate-slow"]);
        assert!(evals[0].on_pareto_frontier);
        assert!(evals[1].on_pareto_frontier);
        assert!(!evals[2].on_pareto_frontier);
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "unit test writes temporary local corpus fixtures to a scratch directory"
    )]
    fn local_corpus_loads_paired_files_and_manifest_and_fails_closed_on_missing() {
        let err = load_local_corpus(Path::new("/nonexistent-goodfetch-corpus-dir"))
            .expect_err("missing dir must fail closed");
        assert!(err.to_string().contains("does not exist"));

        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            tmp.path().join("sample.html"),
            "<!doctype html><html><body><main><p>Granite harbour shelters orchard.</p></main></body></html>",
        )
        .expect("write html");
        std::fs::write(
            tmp.path().join("sample.txt"),
            "Granite harbour shelters orchard.\n",
        )
        .expect("write txt");
        let paired = load_local_corpus(tmp.path()).expect("load paired");
        assert_eq!(paired.len(), 1);
        assert_eq!(
            paired[0].blocks[0].text,
            "Granite harbour shelters orchard."
        );

        std::fs::write(
            tmp.path().join("manifest.json"),
            r#"{"pages":[{"html_file":"sample.html","template":"open-article","title":"Sample","main_text":"Granite harbour shelters orchard."}]}"#,
        )
        .expect("write manifest");
        let manifested = load_local_corpus(tmp.path()).expect("load manifest");
        assert_eq!(manifested.len(), 1);
        assert_eq!(manifested[0].template, "open-article");
        assert_eq!(manifested[0].title, "Sample");
    }
}
