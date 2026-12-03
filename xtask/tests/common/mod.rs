//! Shared test helpers across `xtask`'s integration test binaries.
#![expect(
    dead_code,
    reason = "shared across xtask integration binaries; each binary uses a subset of helpers"
)]

#[cfg(target_os = "linux")]
pub(crate) mod container;
pub(crate) mod github;
#[cfg(unix)]
pub(crate) mod head_order_fixture;
pub(crate) mod helpers;
pub(crate) mod store;
pub(crate) mod workspace;
