//! The API breakage check of the Rust crates (ADRs 0030, 0069, 0094 and
//! 0095, issue 148): cargo-semver-checks on `goodfetch-collie-client`,
//! `goodfetch-collie` and `goodfetch-foxhound`, each with every feature, so
//! the testing kits (`test-util`'s `goodfetch_collie::testing` and the
//! client's `testing` module) are checked with the rest, against the commit
//! `compat/api.toml` names as the previous release, which `xtask api-check`
//! compares the contracts with.
//!
//! Each side's rustdoc JSON is built here, with the dependencies its own
//! `Cargo.lock` pins, the previous release's from that commit's tree, which
//! `git archive` writes under the target folder. cargo-semver-checks would
//! otherwise build each crate in a workspace of its own, which resolves the
//! newest dependencies instead, and finds the package by name anywhere under
//! the repository, where test fixtures and proofs hold copies of the crates.
//! Each side builds in a target folder of its own: cargo names a path
//! package's build and its dep-info by paths from the workspace's root, so
//! in one folder each side would take the other's build of a path
//! dependency, such as `goodfetch-protocol`, as fresh.
//!
//! cargo-semver-checks compares the two as for a minor release: a lint that
//! requires a major version is a break, one a minor allows, such as a
//! deprecation, passes, and an addition fails no lint. Each crate is
//! compared on its own, and each broken item of a failed lint gets its own
//! entry whose subject is `rust <crate> <lint> <item>` (stripping volatile
//! file/line spans while keeping item path and signature change detail), so a
//! `compat/api.toml` announcement covers only that specific item and break.
//!
//! An Experimental item, marked by the doc paragraph ADR 0099 gives rustdoc,
//! is outside semver (ADR 0030): each side's rustdoc JSON marks it hidden
//! before the comparison, so a change to an item that was Experimental
//! passes, and a stable item made Experimental fails as its `*_now_doc_hidden`
//! lint.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-process ban targets async crates (STYLE.md)"
)]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};

use crate::api_baseline::{self, Changes, RUST};
use crate::check;
use crate::codegen::EXPERIMENTAL;

/// The crates under semver: each Product's, and the Collie client's, which
/// both Products' SDKs share (ADR 0095).
const CRATES: [&str; 3] = [
    "goodfetch-collie-client",
    "goodfetch-collie",
    "goodfetch-foxhound",
];

/// The installation the check names when cargo-semver-checks is missing:
/// the CI image's version.
const INSTALL: &str = "cargo install --locked cargo-semver-checks@0.51.0";

pub(crate) fn run(root: &Path, cargo: &OsStr) -> Result<ExitCode> {
    let baseline = api_baseline::baseline(root)?;
    if baseline.is_report_only() {
        let errors = baseline.announcement_errors(|entry| entry.starts_with(RUST));
        if !errors.is_empty() {
            return Ok(check::report(&errors));
        }
        return Ok(api_baseline::pre_release_skip_note("Rust semver-checks"));
    }
    let target = crate::metadata::target_directory(cargo, root)?.join("semver-checks");
    let previous = previous_tree(root, &baseline.commit, &target)?;
    let mut entries: BTreeMap<String, Changes> = BTreeMap::new();
    for name in CRATES {
        let current = rustdoc(cargo, root, name, &target, "current")?;
        let before = rustdoc(cargo, &previous, name, &target, "previous")?;
        let scopes = SpanScopes::from_rustdoc(&before, &current)?;
        let output = crate::child_cargo::command(cargo)
            .current_dir(root)
            .args([
                "semver-checks",
                "check-release",
                "--color",
                "never",
                "--release-type",
                "minor",
            ])
            .arg("--current-rustdoc")
            .arg(&current)
            .arg("--baseline-rustdoc")
            .arg(&before)
            .output()
            .with_context(|| format!("running cargo-semver-checks on {name}"))?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("no such command: `semver-checks`") {
            bail!("cargo-semver-checks is not installed: `{INSTALL}`");
        }
        let failures = failures(&String::from_utf8_lossy(&output.stdout));
        if !output.status.success() && failures.is_empty() {
            bail!("cargo-semver-checks failed on {name} with no lint failed:\n{stderr}");
        }
        for (lint, items) in failures {
            if items.is_empty() {
                entries
                    .entry(format!("{RUST}{name} {lint}"))
                    .or_default()
                    .breaks(&lint, "failed");
            } else {
                for item in items {
                    let key = item_key_with_scopes(name, &item, Some(&scopes));
                    let subject = if key.is_empty() {
                        format!("{RUST}{name} {lint}")
                    } else {
                        format!("{RUST}{name} {lint} {key}")
                    };
                    entries.entry(subject).or_default().breaks(&lint, item);
                }
            }
        }
    }
    Ok(baseline
        .verdict(|entry| entry.starts_with(RUST), &entries)
        .report())
}

/// The tree of `commit` under `target`, written by `git archive` the first
/// time and read as it is after: a commit's tree never changes. It is
/// written beside its place and renamed into it, so a check stopped halfway
/// or run twice at once leaves no partial tree there.
fn previous_tree(root: &Path, commit: &str, target: &Path) -> Result<PathBuf> {
    let tree = target.join(format!("previous-{commit}"));
    if tree.is_dir() {
        return Ok(tree);
    }
    let partial = target.join(format!("previous-{commit}.{}", std::process::id()));
    if partial.exists() {
        std::fs::remove_dir_all(&partial)
            .with_context(|| format!("removing {}", partial.display()))?;
    }
    api_baseline::archive(root, commit, &[], &partial)?;
    match std::fs::rename(&partial, &tree) {
        Ok(()) => Ok(tree),
        // Another check wrote the same tree first.
        Err(_) if tree.is_dir() => {
            std::fs::remove_dir_all(&partial)
                .with_context(|| format!("removing {}", partial.display()))?;
            Ok(tree)
        }
        Err(error) => Err(error).with_context(|| format!("renaming into {}", tree.display())),
    }
}

/// The rustdoc JSON of the library of `name` in the workspace at
/// `workspace`, with every feature and the dependencies its `Cargo.lock`
/// pins, built in `<target>/<side>`, as `<target>/<crate>-<side>.json`.
/// Stable rustdoc writes JSON behind `-Z unstable-options`, which
/// `RUSTC_BOOTSTRAP` opens, as cargo-semver-checks itself does.
fn rustdoc(
    cargo: &OsStr,
    workspace: &Path,
    name: &str,
    target: &Path,
    side: &str,
) -> Result<PathBuf> {
    let output = crate::child_cargo::command(cargo)
        .current_dir(workspace)
        .env("RUSTC_BOOTSTRAP", "1")
        .args([
            "rustdoc",
            "--locked",
            "--lib",
            "--all-features",
            "--package",
            name,
        ])
        .arg("--manifest-path")
        .arg(workspace.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(target.join(side))
        .args(["--", "-Z", "unstable-options", "--output-format", "json"])
        .output()
        .with_context(|| format!("running cargo rustdoc on {name} ({side})"))?;
    if !output.status.success() {
        bail!(
            "cargo rustdoc on {name} ({side}) failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let crate_name = name.replace('-', "_");
    let written = target
        .join(side)
        .join("doc")
        .join(format!("{crate_name}.json"));
    let kept = target.join(format!("{crate_name}-{side}.json"));
    std::fs::rename(&written, &kept)
        .with_context(|| format!("moving {} to {}", written.display(), kept.display()))?;
    hide_experimental(&kept)?;
    Ok(kept)
}

/// Marks `#[doc(hidden)]` each Experimental item of the rustdoc JSON at
/// `path`: one whose doc has the paragraph ADR 0099 gives rustdoc
/// ([`EXPERIMENTAL`]). cargo-semver-checks leaves a hidden item, and what
/// only it reaches, out of the public API, so an item that was Experimental
/// changes and goes freely, and a stable one made Experimental fails as
/// hidden (ADR 0030), as `xtask api-check` judges a catalog entry.
fn hide_experimental(path: &Path) -> Result<()> {
    let text = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let mut rustdoc: Value =
        serde_json::from_slice(&text).with_context(|| format!("parsing {}", path.display()))?;
    let Some(index) = rustdoc.get_mut("index").and_then(Value::as_object_mut) else {
        bail!("{} has no item index", path.display());
    };
    for (id, item) in index.iter_mut() {
        let experimental = item
            .get("docs")
            .and_then(Value::as_str)
            .is_some_and(|docs| docs.lines().any(|line| line.trim() == EXPERIMENTAL));
        if !experimental {
            continue;
        }
        let Some(attributes) = item.get_mut("attrs").and_then(Value::as_array_mut) else {
            bail!("{}: item {id} has no attributes", path.display());
        };
        attributes.push(json!({ "other": "#[doc(hidden)]" }));
    }
    let text = serde_json::to_vec(&rustdoc).context("writing the rustdoc JSON")?;
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))
}

/// Each failed lint of a cargo-semver-checks report and the items it failed
/// in: a `--- failure <lint>: <summary> ---` heading, then, after its
/// description, `Failed in:` and one indented line per item, up to a blank
/// line. A warning's heading starts `--- warning`, and fails nothing.
fn failures(report: &str) -> BTreeMap<String, Vec<String>> {
    let mut failures: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut lint: Option<String> = None;
    let mut listing = false;
    for line in report.lines() {
        if let Some(heading) = line.strip_prefix("--- ") {
            listing = false;
            lint = heading
                .strip_prefix("failure ")
                .and_then(|failure| failure.split_once(':'))
                .map(|(name, _)| name.to_owned());
            if let Some(name) = &lint {
                failures.entry(name.clone()).or_default();
            }
        } else if line == "Failed in:" {
            listing = true;
        } else if line.trim().is_empty() {
            listing = false;
        } else if listing && let Some(name) = &lint {
            failures
                .entry(name.clone())
                .or_default()
                .push(line.trim().to_owned());
        }
    }
    failures
}

/// A single `<path>:<line>` span extracted from a `cargo-semver-checks`
/// `Failed in:` line.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExtractedSpan {
    path: String,
    line: u32,
    previously: bool,
}

/// Maps `(normalized_source_path, line)` in baseline/current rustdoc JSON to
/// the item's or owner's fully-qualified Rust module path so unqualified
/// `cargo-semver-checks` lints (such as `inherent_method_missing` or
/// `function_now_doc_hidden`) never collide across modules, even within the
/// same file.
#[derive(Default)]
struct SpanScopes {
    before: BTreeMap<(String, u32), String>,
    current: BTreeMap<(String, u32), String>,
}

impl SpanScopes {
    fn from_rustdoc(before_path: &Path, current_path: &Path) -> Result<Self> {
        Ok(Self {
            before: index_rustdoc_scopes(before_path)?,
            current: index_rustdoc_scopes(current_path)?,
        })
    }

    fn lookup(&self, span: &ExtractedSpan) -> Option<&str> {
        let key = (normalize_span_path(&span.path), span.line);
        if span.previously {
            self.before
                .get(&key)
                .or_else(|| self.current.get(&key))
                .map(String::as_str)
        } else {
            self.current
                .get(&key)
                .or_else(|| self.before.get(&key))
                .map(String::as_str)
        }
    }
}

fn index_rustdoc_scopes(path: &Path) -> Result<BTreeMap<(String, u32), String>> {
    let text = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let rustdoc: Value =
        serde_json::from_slice(&text).with_context(|| format!("parsing {}", path.display()))?;
    let mut scopes = BTreeMap::new();
    let Some(index) = rustdoc.get("index").and_then(Value::as_object) else {
        return Ok(scopes);
    };
    let Some(paths) = rustdoc.get("paths").and_then(Value::as_object) else {
        return Ok(scopes);
    };
    // Pass 1: direct path entries (structs, enums, traits, functions, consts, statics, macros).
    for (id, item) in index {
        if let Some(full_path) = rustdoc_path_for_id(paths, id)
            && let Some(key) = rustdoc_item_span_key(item)
        {
            scopes.entry(key).or_insert(full_path);
        }
    }
    // Pass 2: associate nested children (impl items, trait items, fields, variants)
    // with their owning type/trait's canonical module path.
    for (id, item) in index {
        register_nested_scopes(id, item, index, paths, &mut scopes);
    }
    Ok(scopes)
}

fn rustdoc_path_for_id(paths: &serde_json::Map<String, Value>, id: &str) -> Option<String> {
    let segments = paths.get(id)?.get("path")?.as_array()?;
    let parts: Option<Vec<&str>> = segments.iter().map(Value::as_str).collect();
    let parts = parts?;
    (!parts.is_empty()).then(|| parts.join("::"))
}

fn rustdoc_item_span_key(item: &Value) -> Option<(String, u32)> {
    let span = item.get("span")?;
    let filename = span.get("filename")?.as_str()?;
    let line = u32::try_from(span.get("begin")?.as_array()?.first()?.as_u64()?).ok()?;
    Some((normalize_span_path(filename), line))
}

fn register_child_scopes(
    child_ids: &[Value],
    owner: &str,
    index: &serde_json::Map<String, Value>,
    scopes: &mut BTreeMap<(String, u32), String>,
) {
    for child_id in child_ids {
        if let Some(child_key) = value_id_key(child_id)
            && let Some(child_item) = index.get(&child_key)
            && let Some(span_key) = rustdoc_item_span_key(child_item)
        {
            scopes.entry(span_key).or_insert_with(|| owner.to_owned());
        }
    }
}

fn register_nested_scopes(
    id: &str,
    item: &Value,
    index: &serde_json::Map<String, Value>,
    paths: &serde_json::Map<String, Value>,
    scopes: &mut BTreeMap<(String, u32), String>,
) {
    let Some(inner) = item.get("inner").and_then(Value::as_object) else {
        return;
    };
    if let Some(imp) = inner.get("impl").and_then(Value::as_object)
        && let Some(owner_id) = imp
            .get("for")
            .and_then(|ty| ty.get("resolved_path"))
            .and_then(|rp| rp.get("id"))
            .and_then(value_id_key)
        && let Some(owner_path) = rustdoc_path_for_id(paths, &owner_id)
        && let Some(items) = imp.get("items").and_then(Value::as_array)
    {
        register_child_scopes(items, &owner_path, index, scopes);
    }
    let Some(owner_path) = rustdoc_path_for_id(paths, id) else {
        return;
    };
    if let Some(items) = inner
        .get("trait")
        .and_then(|tr| tr.get("items"))
        .and_then(Value::as_array)
    {
        register_child_scopes(items, &owner_path, index, scopes);
    }
    if let Some(kind) = inner
        .get("struct")
        .and_then(|st| st.get("kind"))
        .and_then(Value::as_object)
    {
        for fields in [
            kind.get("plain").and_then(|p| p.get("fields")),
            kind.get("tuple"),
        ]
        .into_iter()
        .flatten()
        .filter_map(Value::as_array)
        {
            register_child_scopes(fields, &owner_path, index, scopes);
        }
    }
    if let Some(variants) = inner
        .get("enum")
        .and_then(|en| en.get("variants"))
        .and_then(Value::as_array)
    {
        register_child_scopes(variants, &owner_path, index, scopes);
        for variant_id in variants {
            if let Some(vid) = value_id_key(variant_id)
                && let Some(vkind) = index
                    .get(&vid)
                    .and_then(|v| v.get("inner"))
                    .and_then(|i| i.get("variant"))
                    .and_then(|v| v.get("kind"))
                    .and_then(Value::as_object)
            {
                for fields in [
                    vkind.get("struct").and_then(|s| s.get("fields")),
                    vkind.get("tuple"),
                ]
                .into_iter()
                .flatten()
                .filter_map(Value::as_array)
                {
                    register_child_scopes(fields, &owner_path, index, scopes);
                }
            }
        }
    }
    if let Some(fields) = inner
        .get("union")
        .and_then(|un| un.get("fields"))
        .and_then(Value::as_array)
    {
        register_child_scopes(fields, &owner_path, index, scopes);
    }
}

fn value_id_key(value: &Value) -> Option<String> {
    if let Some(n) = value.as_u64() {
        Some(n.to_string())
    } else {
        value.as_str().map(str::to_owned)
    }
}

/// Normalizes a source file path from a `cargo-semver-checks` span into a
/// workspace-independent crate-relative path without volatile temp/archive
/// prefixes or line numbers (e.g. `.../crates/goodfetch-collie/src/a.rs` ->
/// `src/a.rs`).
fn normalize_span_path(path: &str) -> String {
    let slash = path.replace('\\', "/");
    if let Some(idx) = slash.rfind("/src/") {
        return slash[idx + 1..].to_owned();
    }
    if let Some(rest) = slash.strip_prefix("./") {
        return rest.to_owned();
    }
    if slash.starts_with("src/") {
        return slash;
    }
    // Strip absolute or archive prefixes when no `src/` segment exists.
    if slash.starts_with('/') || slash.as_bytes().get(1) == Some(&b':') {
        return slash
            .rsplit('/')
            .next()
            .unwrap_or(slash.as_str())
            .to_owned();
    }
    slash
}

/// Normalizes one `Failed in:` line from `cargo-semver-checks` into a stable
/// item + signature key by stripping ALL volatile `<file>:<line>` span clauses
/// (including multiple spans on `method_parameter_count_changed`, `, previously
/// at <file>:<line>`, `, previously in file <file>:<line>`, `in file
/// <file>:<line>`, `in <file>:<line>`, and `multiple_spans` lists).
///
/// For unqualified lints (those whose text does not already include the crate's
/// module path `<crate_ident>::`), disambiguates the key with the item's
/// rustdoc module/owner path when available, falling back to its normalized
/// crate-relative source path (without line number) so identically-named items
/// in different modules (`a::Call::verbose` vs `b::Call::verbose`) never
/// collide.
fn item_key_with_scopes(crate_name: &str, raw: &str, scopes: Option<&SpanScopes>) -> String {
    let (base, spans) = strip_source_spans(raw);
    if base.is_empty() || spans.is_empty() {
        return base;
    }
    let crate_ident = crate_name.replace('-', "_");
    if contains_crate_qualified_path(&base, &crate_ident) {
        return base;
    }
    let mut disambiguators: Vec<String> = Vec::new();
    for span in &spans {
        let label = scopes
            .and_then(|s| s.lookup(span))
            .map_or_else(|| normalize_span_path(&span.path), str::to_owned);
        if !label.is_empty() && !disambiguators.contains(&label) {
            disambiguators.push(label);
        }
    }
    if disambiguators.is_empty() {
        base
    } else {
        format!("{base} ({})", disambiguators.join(", "))
    }
}

fn contains_crate_qualified_path(text: &str, crate_ident: &str) -> bool {
    let needle = format!("{crate_ident}::");
    let mut start = 0;
    while let Some(pos) = text[start..].find(&needle) {
        let abs = start + pos;
        let boundary_ok = abs == 0
            || !text[..abs]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        if boundary_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

/// Strips every volatile source-span clause from a `cargo-semver-checks`
/// `Failed in:` line while preserving surrounding punctuation/text (such as
/// `, but now takes 3 parameters`) and non-location `in ...` phrases (such as
/// `in trait foo::Bar` or `in crate::foo`).
fn strip_source_spans(raw: &str) -> (String, Vec<ExtractedSpan>) {
    const MARKERS: [(&str, bool); 10] = [
        (", previously in file ", true),
        (" previously in file ", true),
        (", previously at ", true),
        (" previously at ", true),
        (", previously in ", true),
        (" previously in ", true),
        (", in file ", false),
        (" in file ", false),
        (", in ", false),
        (" in ", false),
    ];

    let trimmed = raw.trim();
    let mut out = String::with_capacity(trimmed.len());
    let mut spans = Vec::new();
    let mut idx = 0;

    while idx < trimmed.len() {
        let rest = &trimmed[idx..];
        let mut matched = None;
        for (marker, previously) in MARKERS {
            if let Some(after_marker) = rest.strip_prefix(marker)
                && let Some((consumed, mut found)) = consume_span_list(after_marker, previously)
            {
                matched = Some((marker.len() + consumed, std::mem::take(&mut found)));
                break;
            }
        }
        if let Some((skip, found)) = matched {
            spans.extend(found);
            idx += skip;
        } else {
            let ch = rest.chars().next().expect("invariant: idx < trimmed.len()");
            out.push(ch);
            idx += ch.len_utf8();
        }
    }
    (out.trim().to_owned(), spans)
}

/// Consumes one or more `<path>:<line>` spans starting at the beginning of
/// `input` (supporting single spans, comma-separated spans, `and`-separated
/// spans, and bracketed `[a:1, b:2]` or `[ a:1 , b:2 ]` lists from
/// `multiple_spans`). Allows optional ASCII whitespace after `[`, around
/// `,`/`and`, and before `]`. Returns the number of bytes consumed and the
/// extracted spans, or `None` if `input` does not start with a source span.
fn consume_span_list(input: &str, previously: bool) -> Option<(usize, Vec<ExtractedSpan>)> {
    let mut pos = skip_ascii_ws(input);
    let bracketed = input[pos..].starts_with('[');
    if bracketed {
        pos += 1;
        pos += skip_ascii_ws(&input[pos..]);
    }
    let mut spans = Vec::new();
    let (first_len, first_span) = parse_leading_span(&input[pos..], previously)?;
    spans.push(first_span);
    pos += first_len;

    loop {
        let rem = &input[pos..];
        let Some(sep_len) = consume_span_separator(rem) else {
            break;
        };
        if let Some((next_len, next_span)) = parse_leading_span(&rem[sep_len..], previously) {
            spans.push(next_span);
            pos += sep_len + next_len;
        } else {
            break;
        }
    }

    if bracketed {
        pos += skip_ascii_ws(&input[pos..]);
        if !input[pos..].starts_with(']') {
            return None;
        }
        pos += 1;
    }
    Some((pos, spans))
}

fn skip_ascii_ws(input: &str) -> usize {
    input.bytes().take_while(u8::is_ascii_whitespace).count()
}

/// Consumes a span-list separator (`,`, `, and`, or `and`) with optional ASCII
/// whitespace around `,` and required ASCII whitespace around `and`.
fn consume_span_separator(rem: &str) -> Option<usize> {
    let ws_before = skip_ascii_ws(rem);
    let after_ws = &rem[ws_before..];
    if after_ws.starts_with(',') {
        let mut consumed = ws_before + 1;
        consumed += skip_ascii_ws(&rem[consumed..]);
        if let Some(after_and) = rem[consumed..].strip_prefix("and") {
            let ws_after_and = skip_ascii_ws(after_and);
            if ws_after_and > 0 {
                consumed += 3 + ws_after_and;
            }
        }
        return Some(consumed);
    }
    if ws_before > 0
        && let Some(after_and) = after_ws.strip_prefix("and")
    {
        let ws_after_and = skip_ascii_ws(after_and);
        if ws_after_and > 0 {
            return Some(ws_before + 3 + ws_after_and);
        }
    }
    None
}

/// Parses one leading `<file>:<line>` token, stopping before whitespace, `,`,
/// `]`, `)`, or `;`. Rejects non-file tokens like `crate::foo` or `trait`.
fn parse_leading_span(input: &str, previously: bool) -> Option<(usize, ExtractedSpan)> {
    let end = input
        .find(|c: char| c.is_whitespace() || matches!(c, ',' | ']' | ')' | ';'))
        .unwrap_or(input.len());
    let token = &input[..end];
    let (path, line_str) = token.rsplit_once(':')?;
    if path.is_empty()
        || path.ends_with(':')
        || line_str.is_empty()
        || !line_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let looks_like_file = path.contains('/')
        || path.contains('\\')
        || Path::new(path)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("rs") || ext.eq_ignore_ascii_case("toml"));
    if !looks_like_file {
        return None;
    }
    let line: u32 = line_str.parse().ok()?;
    Some((
        end,
        ExtractedSpan {
            path: path.to_owned(),
            line,
            previously,
        },
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{SpanScopes, failures, item_key_with_scopes};

    fn item_key(crate_name: &str, raw: &str) -> String {
        item_key_with_scopes(crate_name, raw, None)
    }

    #[test]
    fn item_key_strips_all_real_cargo_semver_checks_0_51_span_forms_and_disambiguates_unqualified_items()
     {
        // Qualified item: single `previously in file` span.
        assert_eq!(
            item_key(
                "goodfetch-collie",
                "function goodfetch_collie::testing::engine, previously in file /tmp/a/crates/goodfetch-collie/src/lib.rs:50"
            ),
            "function goodfetch_collie::testing::engine"
        );
        // Real `method_parameter_count_changed` (cargo-semver-checks@0.51.0) with TWO `in <file>:<line>` spans!
        assert_eq!(
            item_key(
                "goodfetch-collie-client",
                "goodfetch_collie_client::Run::page_of takes 2 parameters in crates/goodfetch-collie-client/src/run.rs:120, but now takes 3 parameters in crates/goodfetch-collie-client/src/run.rs:145"
            ),
            "goodfetch_collie_client::Run::page_of takes 2 parameters, but now takes 3 parameters"
        );
        // Line-number shifts on BOTH spans of `method_parameter_count_changed` keep the exact same key.
        assert_eq!(
            item_key(
                "goodfetch-collie-client",
                "goodfetch_collie_client::Run::page_of takes 2 parameters in target/semver-checks/previous-deadbeef/crates/goodfetch-collie-client/src/run.rs:999, but now takes 3 parameters in crates/goodfetch-collie-client/src/run.rs:1024"
            ),
            "goodfetch_collie_client::Run::page_of takes 2 parameters, but now takes 3 parameters"
        );
        // Same method with a different parameter count yields a distinct key.
        assert_ne!(
            item_key(
                "goodfetch-collie-client",
                "goodfetch_collie_client::Run::page_of takes 2 parameters in src/run.rs:10, but now takes 3 parameters in src/run.rs:12"
            ),
            item_key(
                "goodfetch-collie-client",
                "goodfetch_collie_client::Run::page_of takes 2 parameters in src/run.rs:10, but now takes 4 parameters in src/run.rs:12"
            )
        );
        // Real `, previously at <file>:<line>` lints (`trait_removed_associated_type`,
        // `trait_removed_associated_constant`, `inherent_associated_pub_const_missing`,
        // `inherent_associated_const_now_doc_hidden`).
        assert_eq!(
            item_key(
                "goodfetch-collie",
                "associated type MyTrait::Item, previously at crates/goodfetch-collie/src/a.rs:42"
            ),
            "associated type MyTrait::Item (src/a.rs)"
        );
        assert_eq!(
            item_key(
                "goodfetch-collie",
                "associated constant MyTrait::LIMIT, previously at crates/goodfetch-collie/src/a.rs:18"
            ),
            "associated constant MyTrait::LIMIT (src/a.rs)"
        );
        assert_eq!(
            item_key(
                "goodfetch-collie",
                "Client::DEFAULT_TIMEOUT, previously at crates/goodfetch-collie/src/client.rs:9"
            ),
            "Client::DEFAULT_TIMEOUT (src/client.rs)"
        );
        // Multiple spans from `multiple_spans` helper are all stripped.
        assert_eq!(
            item_key(
                "goodfetch-collie-client",
                "goodfetch_collie_client::Run::page_of no longer takes &self in crates/goodfetch-collie-client/src/a.rs:10, crates/goodfetch-collie-client/src/b.rs:20"
            ),
            "goodfetch_collie_client::Run::page_of no longer takes &self"
        );
        // Unqualified `inherent_method_missing` across different modules/files MUST NOT collide,
        // while staying invariant to line-number shifts and temp archive prefixes.
        let first_mod_initial = item_key(
            "goodfetch-collie-client",
            "Call::verbose, previously in file /tmp/work-1/crates/goodfetch-collie-client/src/a.rs:10",
        );
        let first_mod_shifted = item_key(
            "goodfetch-collie-client",
            "Call::verbose, previously in file target/semver-checks/previous-abc/crates/goodfetch-collie-client/src/a.rs:99",
        );
        let second_mod_initial = item_key(
            "goodfetch-collie-client",
            "Call::verbose, previously in file /tmp/work-1/crates/goodfetch-collie-client/src/b.rs:10",
        );
        assert_eq!(first_mod_initial, "Call::verbose (src/a.rs)");
        assert_eq!(first_mod_initial, first_mod_shifted);
        assert_eq!(second_mod_initial, "Call::verbose (src/b.rs)");
        assert_ne!(first_mod_initial, second_mod_initial);

        // Non-location `in` clauses are preserved.
        assert_eq!(
            item_key(
                "goodfetch-collie",
                "associated constant LIMIT in trait goodfetch_collie::MyTrait in crates/goodfetch-collie/src/lib.rs:15"
            ),
            "associated constant LIMIT in trait goodfetch_collie::MyTrait"
        );
        assert_eq!(
            item_key("goodfetch-collie", "variant Foo::Bar, in crate::foo"),
            "variant Foo::Bar, in crate::foo"
        );
        assert_eq!(
            item_key(
                "goodfetch-collie",
                "feature test-util in the package's Cargo.toml"
            ),
            "feature test-util in the package's Cargo.toml"
        );
    }

    #[test]
    fn item_key_strips_spaced_multiple_spans_and_disambiguates_with_span_scopes() {
        // Real cargo-semver-checks@0.51.0 `multiple_spans` brackets with spaces around `[`, `,`, `]`.
        assert_eq!(
            item_key(
                "goodfetch-collie-client",
                "Multi::fast in [ crates/goodfetch-collie-client/src/lib.rs:4 , crates/goodfetch-collie-client/src/lib.rs:8 ]"
            ),
            "Multi::fast (src/lib.rs)"
        );
        assert_eq!(
            item_key(
                "goodfetch-collie-client",
                "Multi::step takes 1 parameter in [ crates/goodfetch-collie-client/src/lib.rs:3 , crates/goodfetch-collie-client/src/lib.rs:7 ], but now takes 2 parameters in [ crates/goodfetch-collie-client/src/lib.rs:3 , crates/goodfetch-collie-client/src/lib.rs:7 ]"
            ),
            "Multi::step takes 1 parameter, but now takes 2 parameters (src/lib.rs)"
        );
        assert_eq!(
            item_key(
                "goodfetch-collie-client",
                "Multi::fast in [ crates/goodfetch-collie-client/src/a.rs:4 , and crates/goodfetch-collie-client/src/b.rs:8 ]"
            ),
            "Multi::fast (src/a.rs, src/b.rs)"
        );
        assert_eq!(
            item_key(
                "goodfetch-collie-client",
                "Multi::fast in  crates/goodfetch-collie-client/src/lib.rs:4"
            ),
            "Multi::fast (src/lib.rs)"
        );
        // `SpanScopes` disambiguation runs on stripped `multiple_spans` entries.
        let scopes = SpanScopes {
            before: BTreeMap::new(),
            current: BTreeMap::from([
                (
                    ("src/lib.rs".to_owned(), 4),
                    "goodfetch_collie_client::Multi".to_owned(),
                ),
                (
                    ("src/lib.rs".to_owned(), 8),
                    "goodfetch_collie_client::Multi".to_owned(),
                ),
            ]),
        };
        assert_eq!(
            item_key_with_scopes(
                "goodfetch-collie-client",
                "Multi::fast in [ crates/goodfetch-collie-client/src/lib.rs:4 , crates/goodfetch-collie-client/src/lib.rs:8 ]",
                Some(&scopes)
            ),
            "Multi::fast (goodfetch_collie_client::Multi)"
        );
    }

    #[test]
    fn failures_parses_multiple_items_under_one_lint() {
        let report = "\
--- failure function_missing: pub fn missing ---
Description:
A public function was removed.

Failed in:
  function goodfetch_collie_client::close, previously in file /tmp/a/src/lib.rs:5
  function goodfetch_collie_client::connect, previously in file /tmp/a/src/lib.rs:2

--- warning something_minor: minor ---
Failed in:
  function goodfetch_collie_client::other, in file /tmp/a/src/lib.rs:9
";
        let parsed = failures(report);
        assert_eq!(parsed.len(), 1);
        assert_eq!(
            parsed["function_missing"]
                .iter()
                .map(|raw| item_key("goodfetch-collie-client", raw))
                .collect::<Vec<_>>(),
            vec![
                "function goodfetch_collie_client::close",
                "function goodfetch_collie_client::connect",
            ]
        );
    }
}
