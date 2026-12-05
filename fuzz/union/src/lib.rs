//! Feature-unification crate for the unified fuzz workspace (`fuzz/Cargo.toml`).
//!
//! Every `cargo-fuzz` workspace member depends on this crate so all fuzz target
//! builds resolve the exact same target-side feature set across all ten parent
//! crates and compile `goodfetch-engine` once.
