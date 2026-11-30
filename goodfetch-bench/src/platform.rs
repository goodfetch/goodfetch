//! Native OS implementations of [`crate::HostBackend`].
//!
//! Platform-independent parsers and capability rules for every OS stay
//! compiled and unit-tested everywhere; OS syscalls are isolated behind
//! `#[cfg(target_os = ...)]`.
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench is a synchronous host harness reading files to warm the OS page cache (STYLE.md)"
)]

use std::fs::File;
use std::path::Path;

use crate::types::HostError;

pub mod linux;
pub mod macos;
pub mod windows;

/// Integrates memory samples into `RAM·GB·s` (decimal gigabyte-seconds, `1e9` bytes/GB).
#[expect(
    clippy::cast_precision_loss,
    reason = "memory bytes in GB-seconds stay well below 2^52 precision threshold"
)]
pub fn accumulate_ram_gb_seconds(current_bytes: u64, dt_seconds: f64) -> f64 {
    if !dt_seconds.is_finite() || dt_seconds <= 0.0 {
        return 0.0;
    }
    (current_bytes as f64 / 1_000_000_000.0) * dt_seconds
}

/// Reads an entire executable or data file sequentially into a sink to warm the
/// OS page cache (`--page-cache warm`).
///
/// # Errors
///
/// Returns [`HostError::Io`] if opening or reading `path` fails.
pub(crate) fn read_through_file(path: &Path) -> Result<(), HostError> {
    let mut file = File::open(path).map_err(|source| HostError::Io {
        context: format!("opening `{}` to warm page cache", path.display()),
        source,
    })?;
    std::io::copy(&mut file, &mut std::io::sink()).map_err(|source| HostError::Io {
        context: format!("reading `{}` into page cache", path.display()),
        source,
    })?;
    Ok(())
}
