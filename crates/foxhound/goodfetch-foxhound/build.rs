//! Copies `target/docs-samples/rust/foxhound/include.rs` into `OUT_DIR` when
//! extracted so `cargo test -p goodfetch-foxhound --doc` compiles and runs
//! Foxhound Rust docs samples (ADRs 0068 and 0097).
#![expect(
    clippy::disallowed_methods,
    reason = "build script runs synchronously at compile time and reads Cargo's env vars"
)]

use std::path::PathBuf;

// Each published Product crate is self-contained on crates.io and cannot share
// a build script path outside its package root (ADRs 0068 and 0094).
// jscpd:ignore-start
fn main() {
    println!("cargo::rerun-if-env-changed=GOODFETCH_DOCS_SAMPLES_DIR");
    let manifest_dir = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").expect("invariant: CARGO_MANIFEST_DIR is set"),
    );
    let docs_samples_dir = std::env::var_os("GOODFETCH_DOCS_SAMPLES_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            let workspace_root = manifest_dir.join("../../..");
            // Never escape an unpacked published `.crate` outside the repository.
            workspace_root
                .join("xtask/Cargo.toml")
                .is_file()
                .then(|| workspace_root.join("target/docs-samples"))
        });
    let include_src = docs_samples_dir
        .as_ref()
        .map(|dir| dir.join("rust/foxhound/include.rs"));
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
// jscpd:ignore-end
