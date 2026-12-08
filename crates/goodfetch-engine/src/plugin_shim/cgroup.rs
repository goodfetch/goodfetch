//! Eagerly prepared Linux delegated cgroup v2 state for an engine's process
//! Plugins (ADR 0033, issue 3960).
//!
//! Under `Delegate=yes` without `DelegateSubgroup=`, systemd starts the engine
//! directly in the delegated root with empty `cgroup.subtree_control`. If
//! Chromium or any other child process spawns before the first Plugin starts,
//! the child inherits the delegated root and later lazy preparation hits
//! `CgroupError::Busy` because cgroup v2 forbids enabling subtree controllers
//! while processes occupy the root.
//!
//! Preparing [`PluginCgroup`] once at engine startup — before spawning probes,
//! browsers, or Plugins — migrates the engine itself into `<root>/engine`,
//! enables `memory` and `pids`, sweeps stale dead-PID directories, and caches
//! the prepared [`goodfetch_confinement::linux::cgroup::DelegatedCgroup`] (or
//! startup error) for every `RunPlugins` to reuse.
//!
//! When Operator policy explicitly configures `plugin.delegated_cgroup`, any
//! preparation failure or missing delegation fails closed with
//! `confinement_unavailable` instead of downgrading to `rlimits`. A
//! panic-interrupted preparation lock (`CgroupError::LockInterrupted`, ADR
//! 0148) is never swallowed as `rlimits`.

#[cfg(target_os = "linux")]
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::sync::Arc;

#[cfg(target_os = "linux")]
use goodfetch_confinement::linux::cgroup::{self, CgroupError, DelegatedCgroup};
#[cfg(target_os = "linux")]
use goodfetch_protocol::plugin::{CONFINEMENT_UNAVAILABLE, ConfinementUnavailableDetails};
#[cfg(target_os = "linux")]
use goodfetch_protocol::run::PluginResourceLimits;
#[cfg(target_os = "linux")]
use goodfetch_protocol::security::SandboxEnvironment;

#[cfg(target_os = "linux")]
use crate::call_error::CallError;
#[cfg(target_os = "linux")]
use crate::tasks::TaskOwner;

/// Prepared delegated cgroup v2 state owned by an engine and shared across its
/// `RunPlugins` instances.
#[cfg(target_os = "linux")]
#[derive(Clone)]
pub struct PluginCgroup(Arc<Inner>);

#[cfg(target_os = "linux")]
impl std::fmt::Debug for PluginCgroup {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PluginCgroup")
            .field("startup", &self.0.startup)
            .finish_non_exhaustive()
    }
}

#[cfg(all(test, target_os = "linux"))]
type TestPreparer = Arc<dyn Fn(Option<&Path>) -> TestCgroupOutcome + Send + Sync>;

#[cfg(target_os = "linux")]
struct Inner {
    startup: Option<StartupPrepared>,
    #[cfg(test)]
    test_preparer: Option<TestPreparer>,
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
struct StartupPrepared {
    explicit: Option<PathBuf>,
    outcome: StartupOutcome,
}

#[cfg(target_os = "linux")]
#[derive(Clone, Debug)]
enum StartupOutcome {
    Ready(DelegatedCgroup),
    None,
    LockInterrupted,
    Failed(String),
}

/// Test-injected outcome for unit-testing [`PluginCgroup`] policy resolution
/// without depending on the host runner's cgroup layout.
#[cfg(all(test, target_os = "linux"))]
#[derive(Debug)]
pub(crate) enum TestCgroupOutcome {
    CgroupV2,
    None,
    LockInterrupted,
    Failed(String),
}

#[cfg(target_os = "linux")]
impl PluginCgroup {
    /// An unprepared handle that resolves on demand when a Plugin starts (used
    /// when `RunPlugins::new` runs outside a full engine startup).
    #[must_use]
    pub fn unprepared() -> Self {
        Self(Arc::new(Inner {
            startup: None,
            #[cfg(test)]
            test_preparer: None,
        }))
    }

    /// Eagerly prepares a delegated Linux cgroup v2 at engine startup before
    /// any child process (such as Chromium or a sandbox probe) is spawned.
    /// Blocking: call only on the engine's blocking policy.
    #[must_use]
    pub fn prepare_startup(explicit: Option<&Path>) -> Self {
        let outcome = match cgroup::prepare(explicit) {
            Ok(Some(delegated)) => StartupOutcome::Ready(delegated),
            Ok(None) => StartupOutcome::None,
            Err(CgroupError::LockInterrupted) => StartupOutcome::LockInterrupted,
            Err(error) => {
                tracing::warn!(
                    explicit = ?explicit,
                    %error,
                    "delegated cgroup v2 preparation failed at engine startup"
                );
                StartupOutcome::Failed(error.to_string())
            }
        };
        Self(Arc::new(Inner {
            startup: Some(StartupPrepared {
                explicit: explicit.map(Path::to_path_buf),
                outcome,
            }),
            #[cfg(test)]
            test_preparer: None,
        }))
    }

    /// Builds a test handle backed by `preparer` so unit tests can exercise
    /// explicit fail-closed, `LockInterrupted`, `cgroup_v2`, and `rlimits`
    /// fallback paths deterministically.
    #[cfg(test)]
    pub(crate) fn for_test(
        preparer: impl Fn(Option<&Path>) -> TestCgroupOutcome + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(Inner {
            startup: None,
            test_preparer: Some(Arc::new(preparer)),
        }))
    }

    /// Returns the prepared [`DelegatedCgroup`] when startup preparation
    /// succeeded, for reuse and inspection in integration tests.
    #[must_use]
    pub fn prepared_delegated(&self) -> Option<DelegatedCgroup> {
        match self.0.startup.as_ref().map(|s| &s.outcome) {
            Some(StartupOutcome::Ready(delegated)) => Some(delegated.clone()),
            _ => None,
        }
    }

    /// Returns the prepared delegated root path when startup preparation
    /// succeeded, for inspection in integration tests.
    #[must_use]
    pub fn prepared_root(&self) -> Option<&Path> {
        match self.0.startup.as_ref().map(|s| &s.outcome) {
            Some(StartupOutcome::Ready(delegated)) => Some(delegated.root()),
            _ => None,
        }
    }

    /// Resolves the resource-limit enforcement for `plugin_name` under
    /// `explicit` (`plugin.delegated_cgroup` from Operator policy), reusing
    /// the startup-prepared state when `explicit` matches what startup saw.
    ///
    /// # Errors
    ///
    /// Returns a `confinement_unavailable` [`CallError`] when `explicit` is
    /// `Some` and preparation failed or found no delegated cgroup, or whenever
    /// `CgroupError::LockInterrupted` occurred (ADR 0148).
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: dropping the future leaves any in-flight blocking prepare
    /// to finish cleanly without mutating shared state.
    pub(crate) async fn resolve_for_plugin(
        &self,
        owner: &TaskOwner,
        plugin_name: &str,
        explicit: Option<&Path>,
    ) -> Result<(Option<DelegatedCgroup>, Option<PluginResourceLimits>), CallError> {
        #[cfg(test)]
        if let Some(preparer) = &self.0.test_preparer {
            return match preparer(explicit) {
                TestCgroupOutcome::CgroupV2 => Ok((None, Some(PluginResourceLimits::CgroupV2))),
                TestCgroupOutcome::None => {
                    resolve_outcome(plugin_name, explicit, StartupOutcome::None)
                }
                TestCgroupOutcome::LockInterrupted => {
                    resolve_outcome(plugin_name, explicit, StartupOutcome::LockInterrupted)
                }
                TestCgroupOutcome::Failed(reason) => {
                    resolve_outcome(plugin_name, explicit, StartupOutcome::Failed(reason))
                }
            };
        }

        if let Some(prepared) = &self.0.startup
            && prepared.explicit.as_deref() == explicit
        {
            return resolve_outcome(plugin_name, explicit, prepared.outcome.clone());
        }

        let explicit_owned = explicit.map(Path::to_path_buf);
        let outcome = owner
            .blocking(move || match cgroup::prepare(explicit_owned.as_deref()) {
                Ok(Some(delegated)) => StartupOutcome::Ready(delegated),
                Ok(None) => StartupOutcome::None,
                Err(CgroupError::LockInterrupted) => StartupOutcome::LockInterrupted,
                Err(error) => StartupOutcome::Failed(error.to_string()),
            })
            .await;
        resolve_outcome(plugin_name, explicit, outcome)
    }
}

#[cfg(target_os = "linux")]
fn resolve_outcome(
    plugin_name: &str,
    explicit: Option<&Path>,
    outcome: StartupOutcome,
) -> Result<(Option<DelegatedCgroup>, Option<PluginResourceLimits>), CallError> {
    match outcome {
        StartupOutcome::Ready(delegated) => {
            Ok((Some(delegated), Some(PluginResourceLimits::CgroupV2)))
        }
        StartupOutcome::LockInterrupted => {
            tracing::error!(
                plugin = plugin_name,
                "delegated cgroup v2 preparation lock was interrupted by a panic; refusing to start Plugin"
            );
            Err(CallError::new(
                &CONFINEMENT_UNAVAILABLE,
                format!(
                    "cannot start Plugin `{plugin_name}`: the delegated cgroup v2 preparation lock was interrupted by an earlier panic"
                ),
                &ConfinementUnavailableDetails {
                    environment: SandboxEnvironment::Unknown,
                    fix:
                        "Restart the Goodfetch engine; state interrupted by a panic is not reused."
                            .to_owned(),
                },
            ))
        }
        StartupOutcome::None => {
            if let Some(path) = explicit {
                tracing::warn!(
                    plugin = plugin_name,
                    delegated_cgroup = %path.display(),
                    "explicit `plugin.delegated_cgroup` did not resolve to a delegated cgroup v2; refusing to start Plugin"
                );
                Err(explicit_cgroup_refusal(
                    plugin_name,
                    path,
                    "no delegated cgroup v2 was found",
                ))
            } else {
                Ok((None, Some(PluginResourceLimits::Rlimits)))
            }
        }
        StartupOutcome::Failed(reason) => {
            if let Some(path) = explicit {
                tracing::warn!(
                    plugin = plugin_name,
                    delegated_cgroup = %path.display(),
                    %reason,
                    "explicit `plugin.delegated_cgroup` failed preparation; refusing to start Plugin"
                );
                Err(explicit_cgroup_refusal(plugin_name, path, &reason))
            } else {
                tracing::warn!(
                    plugin = plugin_name,
                    %reason,
                    "delegated cgroup v2 is unavailable; falling back to rlimits"
                );
                Ok((None, Some(PluginResourceLimits::Rlimits)))
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn explicit_cgroup_refusal(plugin_name: &str, path: &Path, reason: &str) -> CallError {
    CallError::new(
        &CONFINEMENT_UNAVAILABLE,
        format!(
            "cannot start Plugin `{plugin_name}` under configured `plugin.delegated_cgroup` `{}`: {reason}",
            path.display()
        ),
        &ConfinementUnavailableDetails {
            environment: SandboxEnvironment::Unknown,
            fix: "Fix `plugin.delegated_cgroup` in Operator policy so it names a delegated cgroup v2 directory writable by the engine user with `memory` and `pids` controllers, or unset it to allow automatic detection / rlimits fallback.".to_owned(),
        },
    )
}

/// Non-Linux stub for [`PluginCgroup`] (resource limits use rlimits on macOS
/// and Job Objects on Windows).
#[cfg(not(target_os = "linux"))]
#[derive(Clone, Debug, Default)]
pub struct PluginCgroup;

#[cfg(not(target_os = "linux"))]
impl PluginCgroup {
    /// Returns the no-op handle on non-Linux hosts.
    #[must_use]
    pub const fn unprepared() -> Self {
        Self
    }
}
