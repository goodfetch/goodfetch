//! Build script for `goodfetch-collie`:
//! - Copies `target/docs-samples/rust/collie/include.rs` into `OUT_DIR` when
//!   extracted so `cargo test -p goodfetch-collie --doc` compiles and runs every
//!   Collie Rust docs sample (ADRs 0068 and 0097).
//! - Reads `GOODFETCH_PROVING_GROUND_DIGESTS` during release builds (#141;
//!   ADRs 0033 and 0039) and exposes the current target's signed Proving ground
//!   binary SHA-256 as `GOODFETCH_PROVING_GROUND_BINARY_DIGEST`.
//! - Emits compile-time `BuildInfo` JSON into `OUT_DIR/build_info.json` for the
//!   hidden `--build-info-json` startup fast path (spec #4660, ticket #4716).
#![expect(
    clippy::disallowed_methods,
    reason = "build script runs synchronously at compile time and reads Cargo's env vars"
)]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-env-changed=GOODFETCH_DOCS_SAMPLES_DIR");
    println!("cargo::rerun-if-env-changed=GOODFETCH_PROVING_GROUND_DIGESTS");
    let manifest_dir = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").expect("invariant: CARGO_MANIFEST_DIR is set"),
    );
    emit_docs_samples(&manifest_dir);
    emit_proving_ground_digest(&manifest_dir);
    emit_build_info(&manifest_dir);
}

fn emit_docs_samples(manifest_dir: &Path) {
    let docs_samples_dir = std::env::var_os("GOODFETCH_DOCS_SAMPLES_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            let workspace_root = manifest_dir.join("../..");
            // Never escape an unpacked published `.crate` outside the repository.
            workspace_root
                .join("xtask/Cargo.toml")
                .is_file()
                .then(|| workspace_root.join("target/docs-samples"))
        });
    let include_src = docs_samples_dir
        .as_ref()
        .map(|dir| dir.join("rust/collie/include.rs"));
    let contents = match (&docs_samples_dir, &include_src) {
        (Some(dir), Some(src)) if src.is_file() => {
            println!("cargo::rerun-if-changed={}", src.display());
            println!(
                "cargo::rustc-env=GOODFETCH_DOCS_SAMPLES_DIR={}",
                dir.display()
            );
            std::fs::read_to_string(src).expect("invariant: reading extracted docs samples include")
        }
        _ => {
            println!("cargo::rerun-if-changed=build.rs");
            "// No extracted docs samples found; run `xtask docs-samples extract` first.\n"
                .to_owned()
        }
    };
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("invariant: OUT_DIR is set"));
    let out_file = out_dir.join("docs_samples.rs");
    if std::fs::read_to_string(&out_file).ok().as_deref() != Some(contents.as_str()) {
        std::fs::write(&out_file, contents).expect("invariant: writing OUT_DIR/docs_samples.rs");
    }
}

fn emit_proving_ground_digest(manifest_dir: &Path) {
    let Some(raw_path) = std::env::var_os("GOODFETCH_PROVING_GROUND_DIGESTS")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
    else {
        return;
    };
    let resolved = if raw_path.is_file() {
        raw_path
    } else if raw_path.is_relative() {
        let workspace_root = manifest_dir.join("../..");
        let candidate = workspace_root.join(&raw_path);
        if workspace_root.join("xtask/Cargo.toml").is_file() && candidate.is_file() {
            candidate
        } else {
            raw_path
        }
    } else {
        raw_path
    };
    println!("cargo::rerun-if-changed={}", resolved.display());
    let text = std::fs::read_to_string(&resolved).unwrap_or_else(|error| {
        panic!(
            "GOODFETCH_PROVING_GROUND_DIGESTS at {} could not be read: {error}",
            resolved.display()
        )
    });
    let target = std::env::var("TARGET").expect("invariant: TARGET is set by Cargo");
    let sha256 = extract_target_sha256(&text, &target).unwrap_or_else(|error| {
        panic!(
            "GOODFETCH_PROVING_GROUND_DIGESTS at {} is invalid for target `{target}`: {error}",
            resolved.display()
        )
    });
    println!("cargo::rustc-env=GOODFETCH_PROVING_GROUND_BINARY_DIGEST=sha256:{sha256}");
}

/// Extracts and validates `targets[<target>].sha256` from the JSON written by
/// `xtask release proving-ground-digests`.
fn extract_target_sha256(json: &str, target: &str) -> Result<String, String> {
    let value: serde_json::Value =
        serde_json::from_str(json).map_err(|error| format!("invalid JSON: {error}"))?;
    let targets = value
        .get("targets")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| "missing top-level `targets` object".to_owned())?;
    let entry = targets
        .get(target)
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| format!("missing entry for target `{target}`"))?;
    let raw_sha = entry
        .get("sha256")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| format!("missing `sha256` string for target `{target}`"))?;
    let stripped = raw_sha.strip_prefix("sha256:").unwrap_or(raw_sha);
    let lower = stripped.to_ascii_lowercase();
    if lower.len() != 64 || !lower.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!("invalid sha256 digest `{raw_sha}`"));
    }
    Ok(lower)
}

/// Global allocator compiled into Collie's executable (`src/main.rs`).
const ALLOCATOR: &str = "mimalloc";

/// Repository-routing git variables cleared so build-time `git` queries read
/// this checkout even when Cargo runs inside a git hook (`xtask/src/git.rs`).
const GIT_REPOSITORY_VARIABLES: [&str; 13] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
];

/// Compile-time metadata written to `OUT_DIR/build_info.json`.
pub(crate) struct RawBuildInfo {
    pub(crate) allocator: String,
    pub(crate) profile: String,
    pub(crate) pgo_corpus_sha256: Option<String>,
    pub(crate) symbol_ordering: bool,
    pub(crate) target_triple: String,
    pub(crate) commit_sha: String,
    pub(crate) tree_dirty: bool,
}

fn emit_build_info(manifest_dir: &Path) {
    println!("cargo::rerun-if-env-changed=CARGO_ENCODED_RUSTFLAGS");
    println!("cargo::rerun-if-env-changed=RUSTFLAGS");
    println!("cargo::rerun-if-env-changed=GOODFETCH_PGO");
    println!("cargo::rerun-if-env-changed=GOODFETCH_MUSL_ORDER_FILE");

    let profile = std::env::var("PROFILE").expect("invariant: PROFILE is set by Cargo");
    let target_triple = std::env::var("TARGET").expect("invariant: TARGET is set by Cargo");
    let workspace_candidate = manifest_dir.join("../..");
    let workspace_root = workspace_candidate
        .join("xtask/Cargo.toml")
        .is_file()
        .then_some(workspace_candidate);

    if let Some(root) = workspace_root.as_deref() {
        watch_committed_pgo_dir(root, &target_triple);
    }

    let rustflags = effective_rustflags(
        std::env::var("CARGO_ENCODED_RUSTFLAGS").ok().as_deref(),
        std::env::var("RUSTFLAGS").ok().as_deref(),
    );
    let pgo_corpus_sha256 = detect_pgo_profile_path(&rustflags).map(|raw_path| {
        let resolved = resolve_existing_path(&raw_path, manifest_dir, workspace_root.as_deref());
        println!("cargo::rerun-if-changed={}", resolved.display());
        sha256_file(&resolved).unwrap_or_else(|error| {
            panic!(
                "PGO profile at {} (from rustflags `{raw_path}`) could not be hashed: {error}",
                resolved.display()
            )
        })
    });

    let musl_order_file = std::env::var_os("GOODFETCH_MUSL_ORDER_FILE")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    if let Some(order_path) = musl_order_file.as_deref()
        && order_path.is_file()
    {
        println!("cargo::rerun-if-changed={}", order_path.display());
    }
    let symbol_ordering = detect_symbol_ordering(&rustflags, musl_order_file.is_some());

    let (commit_sha, tree_dirty) = workspace_root
        .as_deref()
        .map_or_else(|| ("unknown".to_owned(), true), read_git_state);

    let json = format_build_info_json(&RawBuildInfo {
        allocator: ALLOCATOR.to_owned(),
        profile,
        pgo_corpus_sha256,
        symbol_ordering,
        target_triple,
        commit_sha,
        tree_dirty,
    });

    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("invariant: OUT_DIR is set"));
    let out_file = out_dir.join("build_info.json");
    if std::fs::read_to_string(&out_file).ok().as_deref() != Some(json.as_str()) {
        std::fs::write(&out_file, json).expect("invariant: writing OUT_DIR/build_info.json");
    }
}

fn watch_committed_pgo_dir(workspace_root: &Path, target_triple: &str) {
    let dir = workspace_root.join("ci/pgo").join(target_triple);
    if !dir.is_dir() {
        return;
    }
    println!("cargo::rerun-if-changed={}", dir.display());
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .collect();
    paths.sort();
    for path in paths {
        println!("cargo::rerun-if-changed={}", path.display());
    }
}

pub(crate) fn effective_rustflags(encoded: Option<&str>, fallback: Option<&str>) -> Vec<String> {
    if let Some(encoded) = encoded.filter(|value| !value.is_empty()) {
        return encoded.split('\x1f').map(ToOwned::to_owned).collect();
    }
    fallback
        .map(|raw| {
            raw.split_ascii_whitespace()
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Extracts the active PGO profile path from rustflags, matching both standard
/// `-Cprofile-use=<path>` and `ci/musl/cargo`'s `-Cprofile_use=<path>`
/// underscore spelling (plus two-token `-C profile-use=<path>` forms).
pub(crate) fn detect_pgo_profile_path(rustflags: &[String]) -> Option<String> {
    let mut found = None;
    let mut index = 0;
    while index < rustflags.len() {
        let flag = rustflags[index].as_str();
        let candidate = flag
            .strip_prefix("-Cprofile-use=")
            .or_else(|| flag.strip_prefix("-Cprofile_use="))
            .or_else(|| flag.strip_prefix("--codegen=profile-use="))
            .or_else(|| flag.strip_prefix("--codegen=profile_use="))
            .or_else(|| {
                if flag == "-C" || flag == "--codegen" {
                    let next = rustflags.get(index + 1)?.as_str();
                    next.strip_prefix("profile-use=")
                        .or_else(|| next.strip_prefix("profile_use="))
                } else {
                    None
                }
            });
        if let Some(path) = candidate.filter(|path| !path.is_empty()) {
            found = Some(path.to_owned());
        }
        index += 1;
    }
    found
}

/// Detects linker symbol ordering from `GOODFETCH_MUSL_ORDER_FILE`
/// (`ci/musl/cargo` & `ci/musl/link-cc`) or `--symbol-ordering-file` in
/// rustflags.
pub(crate) fn detect_symbol_ordering(rustflags: &[String], has_musl_order_file: bool) -> bool {
    has_musl_order_file
        || rustflags
            .iter()
            .any(|flag| flag.contains("--symbol-ordering-file"))
}

fn resolve_existing_path(raw: &str, manifest_dir: &Path, workspace_root: Option<&Path>) -> PathBuf {
    let path = PathBuf::from(raw);
    if path.is_file() || !path.is_relative() {
        return path;
    }
    let from_manifest = manifest_dir.join(&path);
    if from_manifest.is_file() {
        return from_manifest;
    }
    if let Some(root) = workspace_root {
        let from_root = root.join(&path);
        if from_root.is_file() {
            return from_root;
        }
    }
    path
}

fn git_command(workspace_root: &Path) -> Command {
    let mut command = Command::new("git");
    // Keep build-script `git status` strictly read-only so it never refreshes
    // `.git/index` on a fresh checkout or worktree (which bumps the watched
    // index mtime during `build.rs` and dirties the next Cargo invocation).
    command
        .current_dir(workspace_root)
        .arg("--no-optional-locks")
        .env("GIT_OPTIONAL_LOCKS", "0");
    for variable in GIT_REPOSITORY_VARIABLES {
        command.env_remove(variable);
    }
    command
}

fn git_line(workspace_root: &Path, args: &[&str]) -> Option<String> {
    let output = git_command(workspace_root).args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|line| !line.is_empty())
}

fn watch_git_path(workspace_root: &Path, git_rel: &str) {
    let Some(raw) = git_line(workspace_root, &["rev-parse", "--git-path", git_rel]) else {
        return;
    };
    let candidate = PathBuf::from(&raw);
    let resolved = if candidate.is_absolute() {
        candidate
    } else {
        workspace_root.join(candidate)
    };
    if resolved.exists() {
        println!("cargo::rerun-if-changed={}", resolved.display());
    }
}

fn read_git_state(workspace_root: &Path) -> (String, bool) {
    watch_git_path(workspace_root, "HEAD");
    if let Some(symbolic_ref) = git_line(workspace_root, &["symbolic-ref", "-q", "HEAD"]) {
        watch_git_path(workspace_root, &symbolic_ref);
        watch_git_path(workspace_root, "packed-refs");
    }
    watch_git_path(workspace_root, "index");

    let commit_sha =
        git_line(workspace_root, &["rev-parse", "HEAD"]).unwrap_or_else(|| "unknown".to_owned());
    let tree_dirty = git_command(workspace_root)
        .args(["status", "--porcelain"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .is_none_or(|output| !String::from_utf8_lossy(&output.stdout).trim().is_empty());
    (commit_sha, tree_dirty)
}

pub(crate) fn format_build_info_json(info: &RawBuildInfo) -> String {
    let mut out = String::with_capacity(256);
    out.push('{');
    out.push_str("\"allocator\":");
    push_json_string(&mut out, &info.allocator);
    out.push_str(",\"profile\":");
    push_json_string(&mut out, &info.profile);
    out.push_str(",\"pgo_corpus_sha256\":");
    match info.pgo_corpus_sha256.as_deref() {
        Some(digest) => push_json_string(&mut out, digest),
        None => out.push_str("null"),
    }
    out.push_str(",\"symbol_ordering\":");
    out.push_str(if info.symbol_ordering {
        "true"
    } else {
        "false"
    });
    out.push_str(",\"target_triple\":");
    push_json_string(&mut out, &info.target_triple);
    out.push_str(",\"commit_sha\":");
    push_json_string(&mut out, &info.commit_sha);
    out.push_str(",\"tree_dirty\":");
    out.push_str(if info.tree_dirty { "true" } else { "false" });
    out.push('}');
    out
}

fn push_json_string(out: &mut String, value: &str) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// FIPS 180-4 SHA-256 streaming hasher (zero build-dependency footprint so
/// `goodfetch-workspace-hack` stays untouched).
struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_bytes: u64,
}

// Each published Product crate is self-contained on crates.io and cannot share
// build-script code with `goodfetch-bench` (ADRs 0068 and 0094, #4716).
// jscpd:ignore-start
impl Sha256 {
    const INITIAL: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];
    // jscpd:ignore-end

    fn new() -> Self {
        Self {
            state: Self::INITIAL,
            buffer: [0; 64],
            buffer_len: 0,
            total_bytes: 0,
        }
    }

    fn update(&mut self, mut input: &[u8]) {
        self.total_bytes = self
            .total_bytes
            .checked_add(input.len() as u64)
            .expect("invariant: PGO file length fits in u64");
        if self.buffer_len > 0 {
            let take = (64 - self.buffer_len).min(input.len());
            self.buffer[self.buffer_len..self.buffer_len + take].copy_from_slice(&input[..take]);
            self.buffer_len += take;
            input = &input[take..];
            if self.buffer_len == 64 {
                let block = self.buffer;
                self.compress(&block);
                self.buffer_len = 0;
            }
        }
        while input.len() >= 64 {
            let block: [u8; 64] = input[..64]
                .try_into()
                .expect("invariant: slice length is 64");
            self.compress(&block);
            input = &input[64..];
        }
        if !input.is_empty() {
            self.buffer[..input.len()].copy_from_slice(input);
            self.buffer_len = input.len();
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut schedule = [0u32; 64];
        let (chunks, _) = block.as_chunks::<4>();
        for (slot, chunk) in schedule[..16].iter_mut().zip(chunks) {
            *slot = u32::from_be_bytes(*chunk);
        }
        for i in 16..64 {
            let s0 = schedule[i - 15].rotate_right(7)
                ^ schedule[i - 15].rotate_right(18)
                ^ (schedule[i - 15] >> 3);
            let s1 = schedule[i - 2].rotate_right(17)
                ^ schedule[i - 2].rotate_right(19)
                ^ (schedule[i - 2] >> 10);
            schedule[i] = schedule[i - 16]
                .wrapping_add(s0)
                .wrapping_add(schedule[i - 7])
                .wrapping_add(s1);
        }

        let [
            mut h0,
            mut h1,
            mut h2,
            mut h3,
            mut h4,
            mut h5,
            mut h6,
            mut h7,
        ] = self.state;
        for (&k_word, &w_word) in Self::K.iter().zip(&schedule) {
            let s1 = h4.rotate_right(6) ^ h4.rotate_right(11) ^ h4.rotate_right(25);
            let ch = (h4 & h5) ^ ((!h4) & h6);
            let temp1 = h7
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k_word)
                .wrapping_add(w_word);
            let s0 = h0.rotate_right(2) ^ h0.rotate_right(13) ^ h0.rotate_right(22);
            let maj = (h0 & h1) ^ (h0 & h2) ^ (h1 & h2);
            let temp2 = s0.wrapping_add(maj);

            h7 = h6;
            h6 = h5;
            h5 = h4;
            h4 = h3.wrapping_add(temp1);
            h3 = h2;
            h2 = h1;
            h1 = h0;
            h0 = temp1.wrapping_add(temp2);
        }

        let delta = [h0, h1, h2, h3, h4, h5, h6, h7];
        for (slot, add) in self.state.iter_mut().zip(delta) {
            *slot = slot.wrapping_add(add);
        }
    }

    fn finalize_hex(mut self) -> String {
        let bit_len = self
            .total_bytes
            .checked_mul(8)
            .expect("invariant: PGO file bit length fits in u64");
        self.buffer[self.buffer_len] = 0x80;
        self.buffer_len += 1;
        if self.buffer_len > 56 {
            self.buffer[self.buffer_len..].fill(0);
            let block = self.buffer;
            self.compress(&block);
            self.buffer_len = 0;
        }
        self.buffer[self.buffer_len..56].fill(0);
        self.buffer[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buffer;
        self.compress(&block);

        let mut hex = String::with_capacity(64);
        for word in self.state {
            let _ = write!(hex, "{word:08x}");
        }
        hex
    }
}

pub(crate) fn sha256_reader(mut reader: impl std::io::Read) -> std::io::Result<String> {
    let mut hasher = Sha256::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let read = reader.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        hasher.update(&chunk[..read]);
    }
    Ok(hasher.finalize_hex())
}

pub(crate) fn sha256_file(path: &Path) -> std::io::Result<String> {
    sha256_reader(std::fs::File::open(path)?)
}
