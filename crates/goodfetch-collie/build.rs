//! Build script for `goodfetch-collie`:
//! - Copies `target/docs-samples/rust/collie/include.rs` into `OUT_DIR` when
//!   extracted so `cargo test -p goodfetch-collie --doc` compiles and runs every
//!   Collie Rust docs sample (ADRs 0068 and 0097).
//! - Reads `GOODFETCH_PROVING_GROUND_DIGESTS` during release builds (#141;
//!   ADRs 0033 and 0039) and exposes the current target's signed Proving ground
//!   binary SHA-256 as `GOODFETCH_PROVING_GROUND_BINARY_DIGEST`.
#![expect(
    clippy::disallowed_methods,
    reason = "build script runs synchronously at compile time and reads Cargo's env vars"
)]

use std::path::{Path, PathBuf};

fn main() {
    println!("cargo::rerun-if-env-changed=GOODFETCH_DOCS_SAMPLES_DIR");
    println!("cargo::rerun-if-env-changed=GOODFETCH_PROVING_GROUND_DIGESTS");
    let manifest_dir = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").expect("invariant: CARGO_MANIFEST_DIR is set"),
    );
    emit_docs_samples(&manifest_dir);
    emit_proving_ground_digest(&manifest_dir);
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
