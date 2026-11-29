//! Copies `target/docs-samples/rust/foxhound/include.rs` into `OUT_DIR` when
//! extracted so `cargo test -p goodfetch-foxhound --doc` compiles and runs
//! Foxhound Rust docs samples (ADRs 0068 and 0097).
#![expect(
    clippy::disallowed_methods,
    reason = "build script runs synchronously at compile time and reads Cargo's env vars"
)]

use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").expect("invariant: CARGO_MANIFEST_DIR is set"),
    );
    let docs_samples_dir = manifest_dir
        .join("../../..")
        .join("target")
        .join("docs-samples");
    let include_src = docs_samples_dir.join("rust/foxhound/include.rs");
    println!("cargo::rerun-if-changed={}", include_src.display());
    println!(
        "cargo::rustc-env=GOODFETCH_DOCS_SAMPLES_DIR={}",
        docs_samples_dir.display()
    );
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("invariant: OUT_DIR is set"));
    let out_file = out_dir.join("docs_samples.rs");
    let contents = std::fs::read_to_string(&include_src).unwrap_or_else(|_| {
        "// No extracted docs samples found; run `xtask docs-samples extract` first.\n".to_owned()
    });
    std::fs::write(&out_file, contents).expect("invariant: writing OUT_DIR/docs_samples.rs");
}
