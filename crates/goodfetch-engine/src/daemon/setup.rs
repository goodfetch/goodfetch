//! One-time setup for a fresh Exposed Daemon (ADR 0049; ticket #668):
//! refuses every request other than `daemon.setup` with `setup_required` until
//! its first operator submits the one-time setup code, which comes from
//! `daemon.setup_token` or is generated once at startup and expires after 24
//! hours on the engine's `Clock`.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_protocol::audit::{Actor, EXPOSED_DAEMON_SET_UP};
use goodfetch_protocol::connection::Surface;
use goodfetch_protocol::daemon::{
    DaemonSetupResult, SETUP_REQUIRED, SetupRefusal, SetupRequiredDetails,
};
use goodfetch_protocol::home::DAEMON_SETUP;
use goodfetch_protocol::point_in_time;
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use crate::audit::{AuditLog, Origin};
use crate::call_error::CallError;
use crate::clock::{Clock, rfc3339};
use crate::durable;
use crate::endpoint::{new_token, same_token};
use crate::mask::{Mask, Reach};
use crate::sync::{AtomicBool, Mutex, Ordering};
use crate::tasks::TaskOwner;

/// How long a fresh Exposed Daemon's one-time setup code stays valid (ADR 0049).
pub const SETUP_EXPIRY: Duration = Duration::from_hours(24);

/// Persisted marker written to `<home>/<major>/daemon-setup.json` once setup
/// completes so restarts stay set up and print no new code.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct SetupMarker {
    #[serde(with = "point_in_time")]
    completed_at: SystemTime,
}

/// How an Exposed Daemon's one-time setup is configured at startup.
#[derive(Clone)]
pub enum SetupConfig {
    /// Setup has not completed yet; `code` is the expected one-time setup code
    /// (from `daemon.setup_token` when `from_setting` is true, or generated at
    /// startup otherwise).
    Pending {
        /// The one-time setup code.
        code: SecretString,
        /// Where completed setup is persisted, if on a home.
        marker: Option<PathBuf>,
        /// Whether the engine should print `code` once to its startup log
        /// before masking it (true when generated, false when configured via
        /// `daemon.setup_token`).
        print_once: bool,
    },
    /// Setup was already completed on an earlier run of this home.
    AlreadyCompleted {
        /// When setup completed.
        completed_at: SystemTime,
    },
}

impl std::fmt::Debug for SetupConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pending {
                marker, print_once, ..
            } => formatter
                .debug_struct("SetupConfig::Pending")
                .field("code", &"[REDACTED]")
                .field("marker", marker)
                .field("print_once", print_once)
                .finish(),
            Self::AlreadyCompleted { completed_at } => formatter
                .debug_struct("SetupConfig::AlreadyCompleted")
                .field("completed_at", completed_at)
                .finish(),
        }
    }
}

impl SetupConfig {
    /// Generates a fresh 256-bit one-time setup code from the OS generator
    /// (never `Entropy`), to be printed once to the startup log and masked
    /// thereafter.
    ///
    /// # Errors
    ///
    /// When the OS generator gives nothing.
    pub fn generated(marker: Option<PathBuf>) -> Result<Self, getrandom::Error> {
        let code = new_token()?;
        Ok(Self::Pending {
            code: SecretString::from(code),
            marker,
            print_once: true,
        })
    }

    /// Uses a pre-configured setup code resolved from `daemon.setup_token`;
    /// never printed to the logs.
    pub fn configured(code: SecretString, marker: Option<PathBuf>) -> Self {
        Self::Pending {
            code,
            marker,
            print_once: false,
        }
    }
}

/// What a Daemon's one-time setup state holds in memory while it serves.
#[derive(Clone)]
pub(crate) struct DaemonSetup {
    inner: Arc<SetupInner>,
}

struct SetupInner {
    requires_setup: AtomicBool,
    state: Mutex<SetupState>,
    marker: Option<PathBuf>,
    clock: Clock,
    audit: AuditLog,
    blocking: TaskOwner,
    /// Keeps the setup code masked in all outputs after startup.
    _mask: Mask,
}

enum SetupState {
    Pending {
        code: SecretString,
        expires_at: Instant,
    },
    Completed {
        #[expect(
            dead_code,
            reason = "retained for state inspection and future passkey enrolment (#1125)"
        )]
        completed_at: SystemTime,
    },
}

impl DaemonSetup {
    /// Opens the setup gate from `config`. When `print_once` is set on a
    /// pending generated code, logs it once before joining it into `mask` so
    /// no subsequent log, Audit log entry, or error ever contains it.
    pub(crate) fn open(
        config: SetupConfig,
        clock: Clock,
        audit: AuditLog,
        blocking: TaskOwner,
        mask: Mask,
    ) -> Self {
        match config {
            SetupConfig::Pending {
                code,
                marker,
                print_once,
            } => {
                if print_once {
                    tracing::info!(
                        setup_code = code.expose_secret(),
                        "the Exposed Daemon requires setup: submit this one-time setup code with `daemon.setup` (expires in 24 hours)"
                    );
                }
                mask.join("daemon.setup_token", &code, Reach::Value);
                let expires_at = clock.now() + SETUP_EXPIRY;
                Self {
                    inner: Arc::new(SetupInner {
                        requires_setup: AtomicBool::new(true),
                        state: Mutex::new(SetupState::Pending { code, expires_at }),
                        marker,
                        clock,
                        audit,
                        blocking,
                        _mask: mask,
                    }),
                }
            }
            SetupConfig::AlreadyCompleted { completed_at } => Self {
                inner: Arc::new(SetupInner {
                    requires_setup: AtomicBool::new(false),
                    state: Mutex::new(SetupState::Completed { completed_at }),
                    marker: None,
                    clock,
                    audit,
                    blocking,
                    _mask: mask,
                }),
            },
        }
    }

    /// Lock-free check on Shared path E1: whether setup is still required.
    pub(crate) fn requires_setup(&self) -> bool {
        self.inner.requires_setup.load(Ordering::Acquire)
    }

    /// Whether `given` is the currently active, unexpired one-time setup code
    /// (allowing the operator to open a setup-only Connection at `hello`).
    pub(crate) fn accepts_setup_code_at_hello(&self, given: &str) -> bool {
        if !self.requires_setup() {
            return false;
        }
        let guard = self.inner.state.lock();
        match &*guard {
            SetupState::Pending { code, expires_at } => {
                self.inner.clock.now() < *expires_at && same_token(given, code.expose_secret())
            }
            SetupState::Completed { .. } => false,
        }
    }

    /// Attempts to complete one-time setup with `given`.
    ///
    /// # Cancel safety
    ///
    /// Once the in-memory state transitions to completed, dropping the future
    /// may skip writing the marker file or Audit log entry; callers should
    /// await it to completion.
    pub(crate) async fn complete(
        &self,
        given: &str,
        surface: Surface,
    ) -> Result<DaemonSetupResult, CallError> {
        let completed_at = {
            let mut guard = self.inner.state.lock();
            match &*guard {
                SetupState::Completed { .. } => {
                    return Err(setup_required_error(
                        SetupRefusal::AlreadyCompleted,
                        "this Exposed Daemon has already completed setup; a setup code is one-time only",
                    ));
                }
                SetupState::Pending { code, expires_at } => {
                    if self.inner.clock.now() >= *expires_at {
                        return Err(setup_required_error(
                            SetupRefusal::CodeExpired,
                            "the setup code expired after 24 hours; restart the Daemon or configure a new `daemon.setup_token`",
                        ));
                    }
                    if !same_token(given, code.expose_secret()) {
                        return Err(setup_required_error(
                            SetupRefusal::CodeWrong,
                            "the setup code does not match",
                        ));
                    }
                    let completed_at = self.inner.clock.point_in_time();
                    *guard = SetupState::Completed { completed_at };
                    self.inner.requires_setup.store(false, Ordering::Release);
                    completed_at
                }
            }
        };

        if let Some(marker_path) = self.inner.marker.clone() {
            let payload = serde_json::to_vec(&SetupMarker { completed_at })
                .expect("invariant: SetupMarker serializes to JSON");
            if let Err(error) = self
                .inner
                .blocking
                .blocking(move || write_marker(&marker_path, &payload))
                .await
            {
                tracing::error!(%error, "the Exposed Daemon setup marker could not be written");
            }
        }

        let origin = Origin {
            actor: Actor::Engine,
            surface: Some(surface),
            layer: None,
            run_id: None,
        };
        let details = serde_json::json!({
            "completed_at": rfc3339(completed_at),
        });
        if let Err(error) = self
            .inner
            .audit
            .record(
                &origin,
                &EXPOSED_DAEMON_SET_UP,
                details,
                self.inner.clock.timestamp(),
            )
            .await
        {
            tracing::error!(%error, "the Audit log did not record Exposed Daemon setup");
        }

        Ok(DaemonSetupResult { completed_at })
    }
}

/// Builds a `setup_required` `CallError` with `reason`.
pub(crate) fn setup_required_error(reason: SetupRefusal, message: impl Into<String>) -> CallError {
    CallError::new(&SETUP_REQUIRED, message, &SetupRequiredDetails { reason })
}

/// The path of the setup-completed marker in `per_major`.
pub fn marker_path(per_major: &Path) -> PathBuf {
    per_major.join(DAEMON_SETUP)
}

/// Reads the setup-completed marker at `path`, returning `Ok(None)` when the
/// Exposed Daemon has not yet completed setup.
///
/// # Errors
///
/// When the file exists and cannot be read or parsed.
#[expect(
    clippy::disallowed_methods,
    reason = "reads the Daemon's setup marker outside any async worker or on the blocking policy"
)]
pub fn read_marker(path: &Path) -> io::Result<Option<SystemTime>> {
    match std::fs::read(path) {
        Ok(bytes) => {
            let marker: SetupMarker = serde_json::from_slice(&bytes)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            Ok(Some(marker.completed_at))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn write_marker(path: &Path, payload: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        durable::create_folder(parent)?;
    }
    durable::replace(path, payload)
}
