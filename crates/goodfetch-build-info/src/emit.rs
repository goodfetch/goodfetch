//! Build-script drivers for `OUT_DIR/docs_samples.rs` and `OUT_DIR/build_info.json`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::digest::sha256_file;
use crate::flags::{detect_pgo_profile_path, detect_symbol_ordering, effective_rustflags};
use crate::json::{RawBuildInfo, format_build_info_json};

/// Placeholder emitted when extracted Rust docs samples have not been generated yet.
pub(crate) const MISSING_DOCS_SAMPLES_STUB: &str =
    "// No extracted docs samples found; run `xtask docs-samples extract` first.\n";

/// Git repository-routing environment variables scrubbed before build-time `git`
/// queries so Cargo runs inside git hooks inspect this checkout (`xtask/src/git.rs`).
pub(crate) const SCRUBBED_GIT_VARS: [&str; 13] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_DIR",
    "GIT_GRAFT_FILE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_REPLACE_REF_BASE",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
];

/// Configuration describing a Product crate's build-script outputs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProductBuildConfig<'a> {
    /// Global allocator compiled into the Product executable (for example `"mimalloc"`).
    pub allocator: &'a str,
    /// Path beneath `target/docs-samples/` for this Product's Rust docs include
    /// (for example `"rust/foxhound/include.rs"`).
    pub docs_samples_subpath: &'a str,
    /// Relative path from `CARGO_MANIFEST_DIR` to the repository root
    /// (for example `"../../.."` for `crates/foxhound/goodfetch-foxhound`).
    pub workspace_rel: &'a str,
}

/// Environment snapshot consumed by [`emit_docs_samples_with`] and [`emit_build_info_with`].
pub(crate) struct BuildEnv {
    pub(crate) manifest_dir: PathBuf,
    pub(crate) out_dir: PathBuf,
    pub(crate) profile: String,
    pub(crate) target_triple: String,
    pub(crate) docs_samples_dir: Option<PathBuf>,
    pub(crate) encoded_rustflags: Option<String>,
    pub(crate) rustflags: Option<String>,
    pub(crate) musl_order_file: Option<PathBuf>,
}

impl BuildEnv {
    #[expect(
        clippy::disallowed_methods,
        reason = "build script reads Cargo-provided environment variables at compile time"
    )]
    fn from_cargo_env() -> Self {
        Self {
            manifest_dir: PathBuf::from(
                std::env::var_os("CARGO_MANIFEST_DIR")
                    .expect("invariant: CARGO_MANIFEST_DIR is set by Cargo"),
            ),
            out_dir: PathBuf::from(
                std::env::var_os("OUT_DIR").expect("invariant: OUT_DIR is set by Cargo"),
            ),
            profile: std::env::var("PROFILE").expect("invariant: PROFILE is set by Cargo"),
            target_triple: std::env::var("TARGET").expect("invariant: TARGET is set by Cargo"),
            docs_samples_dir: non_empty_path_var("GOODFETCH_DOCS_SAMPLES_DIR"),
            encoded_rustflags: std::env::var("CARGO_ENCODED_RUSTFLAGS").ok(),
            rustflags: std::env::var("RUSTFLAGS").ok(),
            musl_order_file: non_empty_path_var("GOODFETCH_MUSL_ORDER_FILE"),
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "build script reads optional build configuration environment variables"
)]
fn non_empty_path_var(name: &str) -> Option<PathBuf> {
    non_empty_os_path(std::env::var_os(name))
}

fn non_empty_os_path(value: Option<OsString>) -> Option<PathBuf> {
    value.filter(|raw| !raw.is_empty()).map(PathBuf::from)
}

#[expect(
    clippy::print_stdout,
    reason = "Cargo build scripts communicate directives on stdout"
)]
fn print_cargo_directive(directive: &str) {
    println!("{directive}");
}

/// Runs the shared build-script steps for a Product executable crate:
/// emits `cargo::rerun-if-changed=build.rs`, generates `OUT_DIR/docs_samples.rs`,
/// and generates `OUT_DIR/build_info.json`.
pub fn emit_product_build(config: &ProductBuildConfig<'_>) {
    print_cargo_directive("cargo::rerun-if-changed=build.rs");
    let env = BuildEnv::from_cargo_env();
    emit_docs_samples_with(config, &env, print_cargo_directive);
    emit_build_info_with(config, &env, print_cargo_directive);
}

/// Emits `OUT_DIR/docs_samples.rs` and its Cargo rerun/env directives for `config`.
pub fn emit_docs_samples(config: &ProductBuildConfig<'_>) {
    let env = BuildEnv::from_cargo_env();
    emit_docs_samples_with(config, &env, print_cargo_directive);
}

/// Emits `OUT_DIR/build_info.json` and its Cargo rerun directives for `config`.
pub fn emit_build_info(config: &ProductBuildConfig<'_>) {
    let env = BuildEnv::from_cargo_env();
    emit_build_info_with(config, &env, print_cargo_directive);
}

/// Finds the repository root only when `xtask/Cargo.toml` exists at the expected
/// relative path, preventing an unpacked published `.crate` from escaping upward.
pub(crate) fn locate_workspace_root(manifest_dir: &Path, workspace_rel: &str) -> Option<PathBuf> {
    let candidate = manifest_dir.join(workspace_rel);
    candidate
        .join("xtask/Cargo.toml")
        .is_file()
        .then_some(candidate)
}

#[expect(
    clippy::disallowed_methods,
    reason = "build script reads extracted docs samples include synchronously"
)]
pub(crate) fn emit_docs_samples_with(
    config: &ProductBuildConfig<'_>,
    env: &BuildEnv,
    mut emit: impl FnMut(&str),
) {
    emit("cargo::rerun-if-env-changed=GOODFETCH_DOCS_SAMPLES_DIR");
    let samples_root = env.docs_samples_dir.clone().or_else(|| {
        locate_workspace_root(&env.manifest_dir, config.workspace_rel)
            .map(|root| root.join("target/docs-samples"))
    });
    let include_path = samples_root
        .as_ref()
        .map(|root| root.join(config.docs_samples_subpath));

    let generated = match (&samples_root, &include_path) {
        (Some(dir), Some(src)) if src.is_file() => {
            emit(&format!("cargo::rerun-if-changed={}", src.display()));
            emit(&format!(
                "cargo::rustc-env=GOODFETCH_DOCS_SAMPLES_DIR={}",
                dir.display()
            ));
            std::fs::read_to_string(src).expect("invariant: reading extracted docs samples include")
        }
        _ => {
            emit("cargo::rerun-if-changed=build.rs");
            MISSING_DOCS_SAMPLES_STUB.to_owned()
        }
    };

    write_if_changed(&env.out_dir.join("docs_samples.rs"), &generated);
}

pub(crate) fn emit_build_info_with(
    config: &ProductBuildConfig<'_>,
    env: &BuildEnv,
    mut emit: impl FnMut(&str),
) {
    for var in [
        "CARGO_ENCODED_RUSTFLAGS",
        "RUSTFLAGS",
        "GOODFETCH_PGO",
        "GOODFETCH_MUSL_ORDER_FILE",
    ] {
        emit(&format!("cargo::rerun-if-env-changed={var}"));
    }

    let workspace_root = locate_workspace_root(&env.manifest_dir, config.workspace_rel);
    if let Some(root) = workspace_root.as_deref() {
        watch_pgo_directory(root, &env.target_triple, &mut emit);
    }

    let flags = effective_rustflags(env.encoded_rustflags.as_deref(), env.rustflags.as_deref());
    let pgo_corpus_sha256 = detect_pgo_profile_path(&flags).map(|raw_path| {
        let resolved = resolve_input_path(&raw_path, &env.manifest_dir, workspace_root.as_deref());
        emit(&format!("cargo::rerun-if-changed={}", resolved.display()));
        sha256_file(&resolved).unwrap_or_else(|err| {
            panic!(
                "PGO profile at {} (from rustflags `{raw_path}`) could not be hashed: {err}",
                resolved.display()
            )
        })
    });

    if let Some(order_path) = env.musl_order_file.as_deref()
        && order_path.is_file()
    {
        emit(&format!("cargo::rerun-if-changed={}", order_path.display()));
    }
    let symbol_ordering = detect_symbol_ordering(&flags, env.musl_order_file.is_some());

    let (commit_sha, tree_dirty) = match workspace_root.as_deref() {
        Some(root) => query_git_state(root, &mut emit),
        None => ("unknown".to_owned(), true),
    };

    let payload = format_build_info_json(&RawBuildInfo {
        allocator: config.allocator.to_owned(),
        profile: env.profile.clone(),
        pgo_corpus_sha256,
        symbol_ordering,
        target_triple: env.target_triple.clone(),
        commit_sha,
        tree_dirty,
    });
    write_if_changed(&env.out_dir.join("build_info.json"), &payload);
}

#[expect(
    clippy::disallowed_methods,
    reason = "build script writes generated OUT_DIR artifacts synchronously"
)]
fn write_if_changed(dest: &Path, content: &str) {
    if std::fs::read_to_string(dest).ok().as_deref() != Some(content) {
        std::fs::write(dest, content).expect("invariant: writing generated build output");
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "build script enumerates committed PGO corpus files synchronously"
)]
fn watch_pgo_directory(workspace_root: &Path, target: &str, emit: &mut impl FnMut(&str)) {
    let dir = workspace_root.join("ci/pgo").join(target);
    if !dir.is_dir() {
        return;
    }
    emit(&format!("cargo::rerun-if-changed={}", dir.display()));
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .collect();
    files.sort();
    for file in files {
        emit(&format!("cargo::rerun-if-changed={}", file.display()));
    }
}

pub(crate) fn resolve_input_path(
    raw: &str,
    manifest_dir: &Path,
    workspace_root: Option<&Path>,
) -> PathBuf {
    let direct = PathBuf::from(raw);
    if direct.is_file() || !direct.is_relative() {
        return direct;
    }
    let under_manifest = manifest_dir.join(&direct);
    if under_manifest.is_file() {
        return under_manifest;
    }
    if let Some(root) = workspace_root {
        let under_workspace = root.join(&direct);
        if under_workspace.is_file() {
            return under_workspace;
        }
    }
    direct
}

#[expect(
    clippy::disallowed_methods,
    reason = "build script queries git HEAD and tree status synchronously"
)]
fn scrubbed_git(workspace_root: &Path) -> Command {
    let mut cmd = Command::new("git");
    // Keep build-script `git status` strictly read-only so it never refreshes
    // `.git/index` on a fresh checkout or worktree (which bumps the watched
    // index mtime during `build.rs` and dirties the next Cargo invocation).
    cmd.current_dir(workspace_root)
        .arg("--no-optional-locks")
        .env("GIT_OPTIONAL_LOCKS", "0");
    for var in SCRUBBED_GIT_VARS {
        cmd.env_remove(var);
    }
    cmd
}

fn git_stdout_line(workspace_root: &Path, args: &[&str]) -> Option<String> {
    let out = scrubbed_git(workspace_root).args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .filter(|line| !line.is_empty())
}

fn watch_git_file(workspace_root: &Path, rel: &str, emit: &mut impl FnMut(&str)) {
    let Some(raw) = git_stdout_line(workspace_root, &["rev-parse", "--git-path", rel]) else {
        return;
    };
    let path = PathBuf::from(raw);
    let resolved = if path.is_absolute() {
        path
    } else {
        workspace_root.join(path)
    };
    if resolved.exists() {
        emit(&format!("cargo::rerun-if-changed={}", resolved.display()));
    }
}

fn query_git_state(workspace_root: &Path, emit: &mut impl FnMut(&str)) -> (String, bool) {
    watch_git_file(workspace_root, "HEAD", emit);
    if let Some(branch_ref) = git_stdout_line(workspace_root, &["symbolic-ref", "-q", "HEAD"]) {
        watch_git_file(workspace_root, &branch_ref, emit);
        watch_git_file(workspace_root, "packed-refs", emit);
    }
    watch_git_file(workspace_root, "index", emit);

    let commit_sha = git_stdout_line(workspace_root, &["rev-parse", "HEAD"])
        .unwrap_or_else(|| "unknown".to_owned());
    let tree_dirty = scrubbed_git(workspace_root)
        .args(["status", "--porcelain"])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .is_none_or(|out| !String::from_utf8_lossy(&out.stdout).trim().is_empty());
    (commit_sha, tree_dirty)
}
