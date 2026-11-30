//! The facts `xtask` reads from crates it builds none of (ADR 0072): the
//! Chrome for Testing build Collie pins, Playwright's revision of it, and
//! the `tracing` targets the exercise audit reads. `xtask codegen` writes
//! them from their sources (`codegen::facts`).
#![expect(
    dead_code,
    reason = "generated test facts include browser pin constants produced by xtask codegen"
)]

include!("../generated/test_facts.rs");
