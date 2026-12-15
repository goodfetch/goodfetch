//! Computes newly added or modified checked docs code samples between a
//! base commit and head commit (`N5`, spec `#4339` / `#4344`), so `docs` and
//! `quick` gates execute only changed runnable samples (plus Python and
//! TypeScript `no_run` / `Check::Static` samples checked by `pytest` and
//! `vitest`) and invoke zero sample runners on prose-only edits.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;
use std::process::ExitCode;

use anyhow::{Context as _, Result};

use super::{Check, Extraction, Source, blocks, render, rust_module_ident, sources};
use crate::products::Product;
use crate::{git, output};

/// Canonical identity of a runnable sample independent of source line number,
/// so inserting prose above an unchanged code block never triggers reruns.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct SampleKey {
    page: String,
    rendering: String,
    runner: String,
    product: String,
    language: String,
    markers: Vec<String>,
    body: String,
}

/// One changed runnable sample selected for execution.
#[derive(Clone, Debug)]
struct SelectedSample {
    runner: String,
    product: String,
    file: String,
}

/// Computes changed runnable docs samples between `base` and `head` and prints
/// machine-readable `key=value` lines for `just docs-samples-changed`.
pub(super) fn run(
    root: &Path,
    base: Option<&str>,
    head: Option<&str>,
    write_filter: Option<&Path>,
) -> Result<ExitCode> {
    let head_commit = git::commit(root, head.unwrap_or("HEAD"))?;
    let base_commit = if let Some(rev) = base {
        git::commit(root, rev)?
    } else {
        let merge_base = git::line(root, &["merge-base", "origin/main", &head_commit])?;
        git::commit(root, &merge_base)?
    };

    let diff_text = git::text(
        root,
        &[
            "diff",
            "--name-only",
            "--diff-filter=ACMRT",
            "--no-renames",
            &base_commit,
            &head_commit,
        ],
    )?;
    let changed_paths: BTreeSet<&str> = diff_text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();

    let all_sources = sources(root)?;
    let touched_sources: Vec<&Source> = all_sources
        .iter()
        .filter(|source| changed_paths.contains(source.path.as_str()))
        .collect();

    let mut selected = Vec::new();
    for source in &touched_sources {
        let head_text = read_commit_file(root, &head_commit, &source.path)?
            .with_context(|| format!("reading {} at {head_commit}", source.path))?;
        let base_text = read_commit_file(root, &base_commit, &source.path)?;

        let head_samples = extract_runnable_for_source(source, &head_text);
        let mut base_counts: BTreeMap<SampleKey, usize> = BTreeMap::new();
        if let Some(base_text) = base_text {
            for (key, _) in extract_runnable_for_source(source, &base_text) {
                *base_counts.entry(key).or_default() += 1;
            }
        }
        for (key, sample) in head_samples {
            if let Some(remaining) = base_counts.get_mut(&key)
                && *remaining > 0
            {
                *remaining -= 1;
                continue;
            }
            selected.push(sample);
        }
    }

    let filter_files: BTreeSet<String> =
        selected.iter().map(|sample| sample.file.clone()).collect();
    if let Some(filter_path) = write_filter {
        let filter_vec: Vec<&str> = filter_files.iter().map(String::as_str).collect();
        let json = serde_json::to_string_pretty(&filter_vec)
            .context("serializing changed docs-samples filter")?;
        super::write_if_changed(filter_path, &format!("{json}\n"))?;
    }

    let (rustdoc_collie, rustdoc_foxhound) =
        compute_rustdoc_idents(root, &head_commit, &all_sources, &selected)?;

    let summary = render_summary(&selected, &rustdoc_collie, &rustdoc_foxhound);
    output::line(summary.trim_end());
    Ok(ExitCode::SUCCESS)
}

/// Reads `path` from commit `rev` in `root`, returning `Ok(None)` if absent.
fn read_commit_file(root: &Path, rev: &str, path: &str) -> Result<Option<String>> {
    let spec = format!("{rev}:{path}");
    if !git::succeeds(root, &["cat-file", "-e", &spec])? {
        return Ok(None);
    }
    Ok(Some(git::text(root, &["show", &spec])?))
}

/// Extracts every checked (`Check::Run`, plus Python and TypeScript
/// `Check::Static` / `no_run` samples checked by `pytest` and `vitest`) sample
/// and its content fingerprint from one docs page or package README.
fn extract_runnable_for_source(source: &Source, text: &str) -> Vec<(SampleKey, SelectedSample)> {
    let renderings = match source.readme_of {
        Some(product) => vec![render::readme(product, text)],
        None => match render::page(&source.path, text) {
            Ok(renderings) => renderings,
            Err(_) => return Vec::new(),
        },
    };
    let mut extraction = Extraction::default();
    for rendering in &renderings {
        let blocks = blocks::fenced(&rendering.lines);
        extraction.rendering(&source.path, rendering, &blocks);
    }
    let mut out = Vec::new();
    for (sample, body) in extraction.samples.into_iter().zip(extraction.bodies) {
        let is_checked = sample.check == Check::Run
            || (matches!(sample.runner.as_str(), "pytest" | "vitest")
                && sample.check == Check::Static);
        if !is_checked {
            continue;
        }
        let Some(file) = sample.file else {
            continue;
        };
        let key = SampleKey {
            page: sample.page,
            rendering: sample.rendering,
            runner: sample.runner.clone(),
            product: sample.product.clone(),
            language: sample.language,
            markers: sample.markers,
            body,
        };
        out.push((
            key,
            SelectedSample {
                runner: sample.runner,
                product: sample.product,
                file,
            },
        ));
    }
    out
}

/// Computes exact `docs_samples::<ident>` module identifiers matching
/// `xtask docs-samples extract`'s `include.rs` for any changed `rustdoc`
/// samples, doing zero full-workspace work when no `rustdoc` sample changed.
fn compute_rustdoc_idents(
    root: &Path,
    head_commit: &str,
    all_sources: &[Source],
    selected: &[SelectedSample],
) -> Result<(BTreeSet<String>, BTreeSet<String>)> {
    let rust_files_needed: BTreeSet<&str> = selected
        .iter()
        .filter(|sample| sample.runner == "rustdoc")
        .map(|sample| sample.file.as_str())
        .collect();
    if rust_files_needed.is_empty() {
        return Ok((BTreeSet::new(), BTreeSet::new()));
    }

    let mut extraction = Extraction::default();
    for source in all_sources {
        let Some(text) = read_commit_file(root, head_commit, &source.path)? else {
            continue;
        };
        let renderings = match source.readme_of {
            Some(product) => vec![render::readme(product, &text)],
            None => match render::page(&source.path, &text) {
                Ok(renderings) => renderings,
                Err(_) => continue,
            },
        };
        for rendering in &renderings {
            let blocks = blocks::fenced(&rendering.lines);
            extraction.rendering(&source.path, rendering, &blocks);
        }
    }

    let mut collie_idents = BTreeSet::new();
    let mut foxhound_idents = BTreeSet::new();
    for product in [Product::Collie, Product::Foxhound] {
        let prefix = format!("rust/{}/", product.key());
        let mut rust_files: Vec<&str> = extraction
            .files
            .iter()
            .map(|(path, _)| path.as_str())
            .filter(|path| {
                path.starts_with(&prefix)
                    && Path::new(path)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
            })
            .collect();
        rust_files.sort_unstable();
        for (index, path) in rust_files.iter().enumerate() {
            if rust_files_needed.contains(*path) {
                let ident = rust_module_ident(path, index);
                match product {
                    Product::Collie => {
                        collie_idents.insert(ident);
                    }
                    Product::Foxhound => {
                        foxhound_idents.insert(ident);
                    }
                }
            }
        }
    }
    Ok((collie_idents, foxhound_idents))
}

fn render_summary(
    selected: &[SelectedSample],
    rustdoc_collie: &BTreeSet<String>,
    rustdoc_foxhound: &BTreeSet<String>,
) -> String {
    let runners: BTreeSet<&str> = selected
        .iter()
        .map(|sample| sample.runner.as_str())
        .collect();
    let count_for = |runner: &str, product: &str| {
        selected
            .iter()
            .filter(|sample| sample.runner == runner && sample.product == product)
            .count()
    };
    let mut out = String::new();
    let _ = writeln!(out, "count={}", selected.len());
    let _ = writeln!(
        out,
        "runners={}",
        runners.into_iter().collect::<Vec<_>>().join(" ")
    );
    for runner in ["vitest", "pytest", "trycmd", "rmcp"] {
        for product in ["collie", "foxhound"] {
            let _ = writeln!(out, "{runner}_{product}={}", count_for(runner, product));
        }
    }
    let _ = writeln!(
        out,
        "rustdoc_collie={}",
        rustdoc_collie.iter().cloned().collect::<Vec<_>>().join(" ")
    );
    let _ = writeln!(
        out,
        "rustdoc_foxhound={}",
        rustdoc_foxhound
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join(" ")
    );
    out
}
