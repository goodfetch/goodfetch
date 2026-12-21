//! Command-line argument and environment builders for standard, chunked Rust,
//! non-Rust, `quick`, `smoke-journeys`, and `stress` gate steps.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::super::dag::{StepAction, StepExecutionRequest};
use super::super::plan::StepScopeKind;
use super::super::steps::{Form, Step};
use super::super::subblock_exec::is_unowned_sentinel;
use super::super::subblock_key::StressTier;
use crate::runners::Runner;

pub(super) struct OwnedChunkedPaths {
    pub(super) t2_junit_dir: PathBuf,
    pub(super) t2_refs_dir: PathBuf,
    pub(super) t2_metadata_dir: PathBuf,
    pub(super) docs_counts_dir: PathBuf,
    pub(super) docs_run_id: String,
    pub(super) quarantine_file: PathBuf,
    pub(super) tools_manifest: PathBuf,
    pub(super) step_evidence_dirs: Arc<Mutex<Vec<String>>>,
}

impl OwnedChunkedPaths {
    pub(super) fn as_paths(&self) -> ChunkedPaths<'_> {
        ChunkedPaths {
            t2_junit_dir: &self.t2_junit_dir,
            t2_refs_dir: &self.t2_refs_dir,
            t2_metadata_dir: &self.t2_metadata_dir,
            docs_counts_dir: &self.docs_counts_dir,
            docs_run_id: &self.docs_run_id,
            quarantine_file: &self.quarantine_file,
            tools_manifest: &self.tools_manifest,
            step_evidence_dirs: &self.step_evidence_dirs,
        }
    }
}
pub(super) struct ChunkedPaths<'a> {
    pub(super) t2_junit_dir: &'a Path,
    pub(super) t2_refs_dir: &'a Path,
    pub(super) t2_metadata_dir: &'a Path,
    pub(super) docs_counts_dir: &'a Path,
    pub(super) docs_run_id: &'a str,
    pub(super) quarantine_file: &'a Path,
    pub(super) tools_manifest: &'a Path,
    pub(super) step_evidence_dirs: &'a Arc<Mutex<Vec<String>>>,
}
pub(super) fn prepare_chunked_dirs(target: &Path, step_name: &str) -> OwnedChunkedPaths {
    let t2_junit_dir = target.join("t2-junit");
    let t2_refs_dir = target.join("t2-references");
    let t2_metadata_dir = target.join("t2-metadata");
    let docs_counts_dir = target.join("docs-samples-counts");
    let quarantine_file = target.join("t2-quarantine.json");
    let tools_manifest = target.join("test-tools.json");
    let _ = std::fs::remove_dir_all(&t2_junit_dir);
    let _ = std::fs::remove_dir_all(target.join("t2-smoke-evidence"));
    let _ = std::fs::remove_dir_all(&t2_refs_dir);
    let _ = std::fs::remove_dir_all(&t2_metadata_dir);
    let _ = std::fs::remove_dir_all(&docs_counts_dir);
    let _ = std::fs::remove_file(&quarantine_file);
    let _ = std::fs::remove_file(target.join("non-junit-failure.txt"));
    let _ = std::fs::create_dir_all(&t2_junit_dir);
    let _ = std::fs::create_dir_all(&t2_refs_dir);
    let _ = std::fs::create_dir_all(&t2_metadata_dir);
    let _ = std::fs::create_dir_all(&docs_counts_dir);
    let docs_run_id = format!(
        "gate-{}-{}-{step_name}",
        jiff::Timestamp::now().strftime("%Y%m%dT%H%M%SZ"),
        std::process::id()
    );
    OwnedChunkedPaths {
        t2_junit_dir,
        t2_refs_dir,
        t2_metadata_dir,
        docs_counts_dir,
        docs_run_id,
        quarantine_file,
        tools_manifest,
        step_evidence_dirs: Arc::new(Mutex::new(Vec::new())),
    }
}
pub(super) fn append_prebuilt_nextest_env(
    metadata_dir: &Path,
    expected_head: Option<&str>,
    required_profile: Option<&str>,
    env_owned: &mut Vec<(String, String)>,
) {
    let Some(expected_head) = expected_head.filter(|head| !head.is_empty()) else {
        return;
    };
    let bin_meta = metadata_dir.join("binaries-metadata.json");
    let cargo_meta = metadata_dir.join("cargo-metadata.json");
    if !bin_meta.is_file() || !cargo_meta.is_file() {
        return;
    }
    let Ok(stamped_head) = std::fs::read_to_string(metadata_dir.join("head.txt")) else {
        return;
    };
    if stamped_head.trim() != expected_head {
        return;
    }
    let Ok(profile) = std::fs::read_to_string(metadata_dir.join("profile.txt")) else {
        return;
    };
    let built_profile = profile.trim();
    if built_profile.is_empty() {
        return;
    }
    if let Some(required) = required_profile
        && !matches!(built_profile, "ci" | "default" | "t3")
        && built_profile != required
    {
        return;
    }
    env_owned.push((
        "GOODFETCH_GATE_RUNTIME_NEXTEST_BINARIES_METADATA".to_owned(),
        bin_meta.display().to_string(),
    ));
    env_owned.push((
        "GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_METADATA".to_owned(),
        cargo_meta.display().to_string(),
    ));
    let lpt_cfg = metadata_dir.join("lpt-priority.toml");
    if std::fs::metadata(&lpt_cfg).is_ok_and(|meta| meta.is_file() && meta.len() > 0) {
        env_owned.push((
            "GOODFETCH_GATE_RUNTIME_NEXTEST_LPT_CONFIG".to_owned(),
            lpt_cfg.display().to_string(),
        ));
    }
    env_owned.push((
        "GOODFETCH_GATE_RUNTIME_NEXTEST_LISTING_PROFILE".to_owned(),
        built_profile.to_owned(),
    ));
    if let Ok(cargo_profile) = std::fs::read_to_string(metadata_dir.join("cargo-profile.txt")) {
        let trimmed = cargo_profile.trim();
        if !trimmed.is_empty() {
            env_owned.push((
                "GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_PROFILE".to_owned(),
                trimmed.to_owned(),
            ));
        }
    }
}
#[expect(
    clippy::too_many_arguments,
    reason = "internal chunk environment builder takes step, chunk, evidence, flags, head, extra env, and shared paths"
)]
pub(super) fn build_rust_chunk_env(
    step_name: &str,
    chunk_label: &str,
    chunk_ev_dir: &str,
    chunked_rust: bool,
    capture_insta_refs: bool,
    expected_head: Option<&str>,
    extra_env: &[(&str, &str)],
    paths: &ChunkedPaths<'_>,
) -> Vec<(String, String)> {
    let mut env_owned: Vec<(String, String)> = extra_env
        .iter()
        .map(|&(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    env_owned.push(("GOODFETCH_EVIDENCE_DIR".to_owned(), chunk_ev_dir.to_owned()));
    env_owned.push(("GOODFETCH_EVIDENCE_STEP".to_owned(), step_name.to_owned()));
    env_owned.push((
        "GOODFETCH_EVIDENCE_CHUNK".to_owned(),
        chunk_label.to_owned(),
    ));
    env_owned.push((
        "GOODFETCH_GATE_RUNTIME_SKIP_DOCS_SAMPLES_CHECK".to_owned(),
        "1".to_owned(),
    ));
    env_owned.push((
        "GOODFETCH_DOCS_SAMPLES_DEFER_CHECK".to_owned(),
        "1".to_owned(),
    ));
    env_owned.push((
        "GOODFETCH_DOCS_SAMPLES_COUNTS_DIR".to_owned(),
        paths.docs_counts_dir.display().to_string(),
    ));
    env_owned.push((
        "GOODFETCH_DOCS_SAMPLES_RUN_ID".to_owned(),
        paths.docs_run_id.to_owned(),
    ));
    if chunked_rust {
        env_owned.push((
            "GOODFETCH_TEST_UNIFIED_WORKSPACE".to_owned(),
            "1".to_owned(),
        ));
        env_owned.push((
            "GOODFETCH_TEST_TOOLS".to_owned(),
            paths.tools_manifest.display().to_string(),
        ));
        env_owned.push(("GOODFETCH_TEST_TOOLS_PREPARED".to_owned(), "1".to_owned()));
        env_owned.push((
            "GOODFETCH_TEST_QUARANTINE_FILE".to_owned(),
            paths.quarantine_file.display().to_string(),
        ));
        env_owned.push(("GOODFETCH_TEST_SKIP_DOCTESTS".to_owned(), "1".to_owned()));
        env_owned.push((
            "GOODFETCH_TEST_DEFER_UNREFERENCED".to_owned(),
            "1".to_owned(),
        ));
    }
    if capture_insta_refs {
        if !chunked_rust {
            env_owned.push((
                "GOODFETCH_TEST_DEFER_UNREFERENCED".to_owned(),
                "1".to_owned(),
            ));
        }
        env_owned.push((
            "INSTA_SNAPSHOT_REFERENCES_FILE".to_owned(),
            paths
                .t2_refs_dir
                .join(format!("{chunk_label}.txt"))
                .display()
                .to_string(),
        ));
    }
    let required_profile = Step::nextest_profile_for_name(step_name).unwrap_or("ci");
    append_prebuilt_nextest_env(
        paths.t2_metadata_dir,
        expected_head,
        Some(required_profile),
        &mut env_owned,
    );
    env_owned
}
pub(super) fn build_non_rust_extra_env(
    extra_env: &[(&str, &str)],
    paths: &ChunkedPaths<'_>,
    docs_site_prebuilt: bool,
) -> Vec<(String, String)> {
    let mut sub_extra: Vec<(String, String)> = extra_env
        .iter()
        .map(|&(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    if paths.tools_manifest.is_file() {
        sub_extra.push((
            "GOODFETCH_TEST_TOOLS".to_owned(),
            paths.tools_manifest.display().to_string(),
        ));
        sub_extra.push(("GOODFETCH_TEST_TOOLS_PREPARED".to_owned(), "1".to_owned()));
    }
    if paths.quarantine_file.is_file() {
        sub_extra.push((
            "GOODFETCH_TEST_QUARANTINE_FILE".to_owned(),
            paths.quarantine_file.display().to_string(),
        ));
    }
    sub_extra.push((
        "GOODFETCH_DOCS_SAMPLES_DEFER_CHECK".to_owned(),
        "1".to_owned(),
    ));
    sub_extra.push((
        "GOODFETCH_DOCS_SAMPLES_COUNTS_DIR".to_owned(),
        paths.docs_counts_dir.display().to_string(),
    ));
    sub_extra.push((
        "GOODFETCH_DOCS_SAMPLES_RUN_ID".to_owned(),
        paths.docs_run_id.to_owned(),
    ));
    sub_extra.push(("GOODFETCH_DOCS_AXE_SEPARATE".to_owned(), "1".to_owned()));
    sub_extra.push(("GOODFETCH_DOCS_LINKS_SEPARATE".to_owned(), "1".to_owned()));
    sub_extra.push((
        "GOODFETCH_DOCS_SITE_PREBUILT".to_owned(),
        if docs_site_prebuilt { "1" } else { "0" }.to_owned(),
    ));
    sub_extra
}
pub(super) fn suite_command_args(request: &StepExecutionRequest, suite_name: &str) -> Vec<String> {
    if request.action == StepAction::Part {
        let mut a = vec![
            "test".to_owned(),
            suite_name.to_owned(),
            "--shuffled-all".to_owned(),
        ];
        a.extend(request.members.iter().cloned());
        a
    } else {
        request.node.just.clone()
    }
}
pub(super) fn expected_docs_products(args: &[String]) -> &'static str {
    let mut has_shuffled_all = false;
    let mut has_collie = false;
    let mut has_foxhound = false;
    for arg in args {
        match arg.as_str() {
            "--shuffled-all" => has_shuffled_all = true,
            "goodfetch-collie" => has_collie = true,
            "goodfetch-foxhound" => has_foxhound = true,
            _ => {}
        }
    }
    if has_shuffled_all || (has_collie && has_foxhound) {
        ""
    } else if has_collie {
        "collie"
    } else if has_foxhound {
        "foxhound"
    } else {
        "none"
    }
}
/// Appends [`crate::affected::UNOWNED`] to a runner's full ecosystem package
/// list when `partition_shuffled_all_non_rust` falls back from narrowing that
/// runner, so unowned tests are never silently dropped.
pub(super) fn shuffled_all_fallback_packages(mut ecosystem_packages: Vec<String>) -> Vec<String> {
    if !ecosystem_packages
        .iter()
        .any(|pkg| is_unowned_sentinel(pkg))
    {
        ecosystem_packages.push(crate::affected::UNOWNED.to_owned());
    }
    ecosystem_packages
}
/// Strips trailing package arguments after `--<runner>-only` whenever any
/// trailing argument is an unowned sentinel (`:unowned` / `::unowned`).
///
/// `ci/just/test.just` does not recognize unowned sentinels as package targets
/// (they fall through into `-p :unowned`), so running the full runner without
/// package filters preserves unowned tests without failing closed to a crash.
pub(super) fn sanitize_non_rust_just_args(just_args: &[String]) -> Vec<String> {
    if let Some(only_idx) = just_args.iter().position(|arg| {
        matches!(
            arg.as_str(),
            "--vitest-only" | "--playwright-only" | "--pytest-only"
        )
    }) && just_args[only_idx + 1..]
        .iter()
        .any(|arg| is_unowned_sentinel(arg))
    {
        return just_args[..=only_idx].to_vec();
    }
    just_args.to_vec()
}
/// Builds the `just test` arguments and recording scope for fresh non-Rust
/// packages inside `run_fresh_non_rust_packages`.
///
/// Whenever `fresh_pkgs` contains `None` (unowned tests), strips all package
/// arguments so `just test <suite> --<runner>-only` runs the full runner
/// including unowned tests, and returns `None` for the recording package slice
/// so evidence splits across all packages and unowned.
pub(super) fn build_fresh_non_rust_args(
    suite_arg: &str,
    runner: Runner,
    fresh_pkgs: &[Option<String>],
) -> (Vec<String>, Option<Vec<String>>) {
    let only_flag = format!("--{}-only", runner.name());
    let mut cmd_args = vec!["test".to_owned(), suite_arg.to_owned(), only_flag];
    if fresh_pkgs.iter().any(Option::is_none) {
        return (cmd_args, None);
    }
    let fresh_explicit: Vec<String> = fresh_pkgs.iter().filter_map(Clone::clone).collect();
    cmd_args.extend(fresh_explicit.iter().cloned());
    let pkg_slice = (!fresh_explicit.is_empty()).then_some(fresh_explicit);
    (cmd_args, pkg_slice)
}
/// Recording scope for non-Rust sub-blocks produced by `just test quick`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum QuickNonRustRecordScope<'a> {
    /// Neither concrete missing packages nor `:unowned` need recording.
    Skip,
    /// Runner executed full-workspace (`--shuffled-all` or `:unowned`), so XML
    /// must be split per owning package (`packages = None`).
    SplitAll,
    /// Runner executed strictly for the given concrete packages.
    Scoped(&'a [String]),
}

/// Determines whether to record non-Rust sub-blocks for a `quick` run and
/// whether XML must be split per owning package.
///
/// Whenever `quick` ran with `--shuffled-all` (or `missing_members` includes an
/// unowned sentinel), `just test quick` clears Vitest/pytest path filters and
/// emits full-workspace XML, so we return [`QuickNonRustRecordScope::SplitAll`]
/// instead of caching the whole workspace under a single package.
pub(super) fn quick_non_rust_record_scope<'a>(
    pkgs: &'a [String],
    args: &[String],
    missing_members: &[String],
) -> QuickNonRustRecordScope<'a> {
    let has_unowned = missing_members.iter().any(|m| is_unowned_sentinel(m));
    if pkgs.is_empty() && !has_unowned {
        return QuickNonRustRecordScope::Skip;
    }
    let shuffled_all = args.iter().any(|arg| arg == "--shuffled-all");
    if shuffled_all || has_unowned {
        QuickNonRustRecordScope::SplitAll
    } else {
        QuickNonRustRecordScope::Scoped(pkgs)
    }
}
/// Builds `just test quick` arguments for a partial member list (`L-04`).
///
/// Unowned sentinels (`:unowned` / `::unowned`) cannot be passed verbatim to
/// `just test quick` because `ci/quick-nextest.sh` turns unknown tokens into
/// `package(=:unowned)` and crashes nextest.
///
/// Because `--shuffled-all` clears `vitest`/`pytest` path filters in
/// `ci/just/test.just:457-460` and runs all Vitest and pytest tests (including
/// unowned):
/// - If no concrete members remain (only unowned sentinels / `-`), emits
///   `["test", "quick", "--shuffled-all", "--non-rust-only"]` so all Vitest +
///   pytest (including unowned) run without re-running reused Rust crates.
/// - Otherwise emits `["test", "quick", "--shuffled-all", concrete...]` so
///   the missing concrete Rust crates and all Vitest + pytest (including
///   unowned) run cleanly.
pub(super) fn build_quick_partial_args(members: &[String]) -> Vec<String> {
    let concrete: Vec<String> = members
        .iter()
        .filter(|m| m.as_str() != "-" && !is_unowned_sentinel(m))
        .cloned()
        .collect();
    let mut args = vec![
        "test".to_owned(),
        "quick".to_owned(),
        "--shuffled-all".to_owned(),
    ];
    if concrete.is_empty() {
        args.push("--non-rust-only".to_owned());
    } else {
        args.extend(concrete);
    }
    args
}
/// Resolves `<target_directory>/stress-listings` matching `ci/just/test.just`,
/// preferring `CARGO_TARGET_DIR`, then `metadata::target_directory`, falling
/// back to `<root>/target`.
pub(super) fn resolve_stress_saved_dir(
    root: &Path,
    cargo_target_dir: Option<&std::ffi::OsStr>,
) -> PathBuf {
    let target = cargo_target_dir.filter(|v| !v.is_empty()).map_or_else(
        || {
            let cargo =
                std::env::var_os("CARGO").unwrap_or_else(|| std::ffi::OsString::from("cargo"));
            crate::metadata::target_directory(&cargo, root).unwrap_or_else(|_| root.join("target"))
        },
        |v| root.join(v),
    );
    target.join("stress-listings")
}
/// Builds `xtask stress select` arguments with `--saved <dir>` before
/// `--cargo-profile test` (matching `ci/just/test.just:1581-1583`).
pub(super) fn build_stress_select_args(
    base: &str,
    tier: StressTier,
    saved_dir: &Path,
    request: &StepExecutionRequest,
    records: &str,
) -> Vec<String> {
    let mut select_args = vec![
        "stress".to_owned(),
        "select".to_owned(),
        "--base".to_owned(),
        base.to_owned(),
        "--tier".to_owned(),
        tier.as_str().to_owned(),
        "--saved".to_owned(),
        saved_dir.to_string_lossy().into_owned(),
        "--cargo-profile".to_owned(),
        "test".to_owned(),
    ];
    if request.action == StepAction::Part {
        for member in &request.members {
            select_args.push("--within".to_owned());
            select_args.push(member.clone());
        }
        if !request.previous.is_empty() && request.previous != "none" {
            select_args.push("--since".to_owned());
            select_args.push(request.previous.clone());
        }
        let earned_path = stress_earned_path(records, request);
        if earned_path.is_file() {
            select_args.push("--earned".to_owned());
            select_args.push(earned_path.to_string_lossy().into_owned());
        }
    }
    select_args
}

pub(super) fn stress_earned_path(records: &str, request: &StepExecutionRequest) -> PathBuf {
    let earned_rel = request
        .earned_file
        .as_deref()
        .map_or_else(|| format!("{}.earned", request.planned_head), str::to_owned);
    Path::new(records).join(earned_rel)
}

pub(in crate::gate) fn standard_step_args(
    request: &StepExecutionRequest,
    records: &str,
) -> Vec<String> {
    let mut args = match (request.node.name.as_str(), request.action) {
        ("stress", StepAction::Part) => {
            let earned = stress_earned_path(records, request)
                .to_string_lossy()
                .into_owned();
            let mut a = vec![
                "stress".to_owned(),
                String::new(),
                request.previous.clone(),
                earned,
                String::new(),
            ];
            a.extend(request.members.iter().cloned());
            a
        }
        ("quick", StepAction::Part) => {
            if request.members.is_empty() {
                vec![
                    "test".to_owned(),
                    "quick".to_owned(),
                    "--shuffled-all".to_owned(),
                ]
            } else {
                build_quick_partial_args(&request.members)
            }
        }
        ("perf", _) => {
            let mut a = request.node.just.clone();
            if let Some(base) = &request.perf_base {
                a.push(base.clone());
            }
            a
        }
        ("cross-compile", StepAction::Run) => {
            let mut a = request.node.just.clone();
            if let Some(scope) = &request.scope
                && let StepScopeKind::CrossCompile {
                    packages,
                    features,
                    skip_benches_examples,
                } = &scope.kind
                && !packages.is_empty()
            {
                a.push("--packages".to_owned());
                a.extend(packages.iter().cloned());
                if !features.is_empty() {
                    a.push("--features".to_owned());
                    a.push(features.join(","));
                }
                if *skip_benches_examples {
                    a.push("--skip-benches-examples".to_owned());
                }
            }
            a
        }
        ("lint", StepAction::Run) => {
            let mut a = request.node.just.clone();
            if let Some(scope) = &request.scope
                && let StepScopeKind::Lint {
                    clippy_crates,
                    clippy_features,
                    skip_clippy_excluded,
                    skip_codegen,
                    skip_compat,
                } = &scope.kind
            {
                match clippy_crates {
                    Some(crates) if crates.is_empty() => {
                        a.push("--skip-clippy".to_owned());
                    }
                    Some(crates) => {
                        a.push("--scope-crates".to_owned());
                        a.push(crates.iter().cloned().collect::<Vec<_>>().join(","));
                        if !clippy_features.is_empty() {
                            a.push("--clippy-features".to_owned());
                            a.push(clippy_features.join(","));
                        }
                    }
                    None => {}
                }
                if *skip_clippy_excluded {
                    a.push("--skip-clippy-excluded".to_owned());
                }
                if *skip_codegen {
                    a.push("--skip-codegen".to_owned());
                }
                if *skip_compat {
                    a.push("--skip-compat".to_owned());
                }
            }
            a
        }
        _ => request.node.just.clone(),
    };
    if args.is_empty() {
        args.push(request.node.name.clone());
    }
    args
}
pub(super) fn standard_step_env(
    form: Form,
    step: &str,
    ev_dir: Option<&str>,
    t2_smoke_evidence: Option<&str>,
) -> Vec<(String, String)> {
    let mut env = Vec::new();
    if let Some(dir) = ev_dir {
        env.push(("GOODFETCH_EVIDENCE_DIR".to_owned(), dir.to_owned()));
        env.push(("GOODFETCH_EVIDENCE_STEP".to_owned(), step.to_owned()));
    }
    if step == "smoke-journeys" {
        // `just journeys --smoke` runs only journey tests (no rustdoc/docs-samples).
        env.push((
            "GOODFETCH_GATE_RUNTIME_SKIP_DOCS_SAMPLES_CHECK".to_owned(),
            "1".to_owned(),
        ));
        if form == Form::T2 {
            env.push(("GOODFETCH_TEST_KEEP_GOING".to_owned(), "1".to_owned()));
            if let Some(smoke_ev) = t2_smoke_evidence {
                env.push((
                    "GOODFETCH_T2_SMOKE_EVIDENCE".to_owned(),
                    smoke_ev.to_owned(),
                ));
            }
        }
    }
    env
}
/// Fallback environment-variable filter matching `ci/gate-variables.sh` when
/// the script is absent or fails to execute.
pub(super) fn is_fallback_gate_variable(key: &str) -> bool {
    !key.starts_with("GOODFETCH_GATE_RUNTIME_")
        && (key == "CI"
            || key.starts_with("GOODFETCH_")
            || key.starts_with("NEXTEST_")
            || key.starts_with("CARGO_")
            || key.starts_with("RUST")
            || key.starts_with("UV_")
            || key.starts_with("NODE_")
            || key == "PROPTEST_CASES")
}
