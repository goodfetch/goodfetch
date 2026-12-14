//! Shared build-script helpers for Goodfetch Product crates (`goodfetch-foxhound`,
//! and `goodfetch-collie` in a follow-up once concurrent manifest work lands):
//! - Extracts compile-time `BuildInfo` JSON into `OUT_DIR/build_info.json` for
//!   the hidden `--build-info-json` startup fast path (spec #4660, ticket #4716).
//! - Hashes active PGO profile inputs with the workspace `sha2` crate.
//! - Copies extracted Rust docs-sample includes into `OUT_DIR/docs_samples.rs`
//!   when present (ADRs 0068 and 0097).

mod digest;
mod emit;
mod flags;
mod json;

#[cfg(test)]
mod tests;

pub use crate::digest::{sha256_file, sha256_reader};
pub use crate::emit::{ProductBuildConfig, emit_build_info, emit_docs_samples, emit_product_build};
pub use crate::flags::{detect_pgo_profile_path, detect_symbol_ordering, effective_rustflags};
pub use crate::json::{RawBuildInfo, format_build_info_json};
