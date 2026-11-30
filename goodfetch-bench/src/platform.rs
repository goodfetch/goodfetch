//! Native OS implementations of [`crate::HostBackend`].
//!
//! Platform-independent parsers and capability rules for every OS stay
//! compiled and unit-tested everywhere; OS syscalls are isolated behind
//! `#[cfg(target_os = ...)]`.

pub mod linux;
pub mod macos;
pub mod windows;
