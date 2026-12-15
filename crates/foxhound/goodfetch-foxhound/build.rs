//! Build script for `goodfetch-foxhound`:
//! - Copies `target/docs-samples/rust/foxhound/include.rs` into `OUT_DIR` when
//!   extracted so `cargo test -p goodfetch-foxhound --doc` compiles and runs
//!   Foxhound Rust docs samples (ADRs 0068 and 0097).
//! - Emits compile-time `BuildInfo` JSON into `OUT_DIR/build_info.json` for the
//!   hidden `--build-info-json` startup fast path (spec #4660, ticket #4716).
//!
//! Shared build-info and `sha2` hashing logic lives in `goodfetch-build-info`
//! (`CH-06` / `CD-02`). `crates/goodfetch-collie/build.rs` migrates to the same
//! helper in a 5-line follow-up once concurrent `goodfetch-collie/Cargo.toml`
//! work merges.

use goodfetch_build_info::{ProductBuildConfig, emit_product_build};

fn main() {
    emit_product_build(&ProductBuildConfig {
        allocator: "mimalloc",
        docs_samples_subpath: "rust/foxhound/include.rs",
        workspace_rel: "../../..",
    });
}
