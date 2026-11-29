//! Program tokens declared in configuration as Secret references
//! (`daemon.program_tokens`, ADR 0049; ticket #669): resolved through the
//! engine's Secret driver, masked in all outputs, verified in constant time,
//! and reloaded whenever user configuration or Operator policy changes on disk
//! so removing a declaration revokes the token immediately.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use goodfetch_protocol::daemon::PROGRAM_TOKENS;
use goodfetch_protocol::home::{OPERATOR_POLICY_FILE, USER_CONFIGURATION_FILE};
use goodfetch_protocol::secret_reference::SecretReference;
use secrecy::{ExposeSecret as _, SecretString};

use crate::endpoint::same_token;
use crate::engine_context::EngineContext;
use crate::mask::{Mask, Reach};
use crate::secrets::Purpose;
use crate::sync::{AsyncMutex, Mutex};
use crate::tasks::TaskOwner;

/// Metadata fingerprint of one settings file so unchanged files avoid
/// re-reading configuration on every `hello` (ADR 0140).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    length: u64,
    #[cfg(unix)]
    inode: u64,
}

#[expect(
    clippy::disallowed_methods,
    reason = "reads file metadata on the tasks module's blocking policy"
)]
fn stamp_of(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    let inode = {
        use std::os::unix::fs::MetadataExt as _;
        meta.ino()
    };
    Some(FileStamp {
        modified: meta.modified().ok(),
        length: meta.len(),
        #[cfg(unix)]
        inode,
    })
}

/// Live cache of resolved `daemon.program_tokens` for an Exposed Daemon.
#[derive(Clone)]
pub(crate) struct ProgramTokens {
    inner: Arc<Inner>,
}

struct Inner {
    files: [PathBuf; 2],
    engine: EngineContext,
    blocking: TaskOwner,
    mask: Mask,
    reloading: AsyncMutex<()>,
    state: Mutex<State>,
}

struct State {
    stamps: Option<[Option<FileStamp>; 2]>,
    tokens: Vec<SecretString>,
}

impl ProgramTokens {
    /// Creates a live program-token verifier watching the machine's Operator
    /// policy and user configuration files under `per_major`.
    pub(crate) fn new(
        per_major: &Path,
        engine: EngineContext,
        blocking: TaskOwner,
        mask: Mask,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                files: [
                    per_major.join(OPERATOR_POLICY_FILE),
                    per_major.join(USER_CONFIGURATION_FILE),
                ],
                engine,
                blocking,
                mask,
                reloading: AsyncMutex::new(()),
                state: Mutex::new(State {
                    stamps: None,
                    tokens: Vec::new(),
                }),
            }),
        }
    }

    async fn current_stamps(&self) -> [Option<FileStamp>; 2] {
        let files = self.inner.files.clone();
        self.inner
            .blocking
            .blocking(move || [stamp_of(&files[0]), stamp_of(&files[1])])
            .await
    }

    /// Checks whether `candidate` matches any currently configured
    /// `daemon.program_tokens` entry in constant time, reloading configuration
    /// first if either machine settings file changed on disk.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future aborts any in-flight reload without corrupting the
    /// previously cached tokens.
    pub(crate) async fn authenticates(&self, candidate: &str) -> bool {
        let current_stamps = self.current_stamps().await;

        let needs_reload = {
            let guard = self.inner.state.lock();
            guard.stamps != Some(current_stamps)
        };
        if needs_reload {
            let _reloading = self.inner.reloading.lock().await;
            let fresh_stamps = self.current_stamps().await;
            let still_needs_reload = {
                let guard = self.inner.state.lock();
                guard.stamps != Some(fresh_stamps)
            };
            if still_needs_reload {
                let reloaded = self.reload().await;
                let mut guard = self.inner.state.lock();
                guard.tokens = reloaded;
                guard.stamps = Some(fresh_stamps);
            }
        }
        let guard = self.inner.state.lock();
        guard
            .tokens
            .iter()
            .any(|expected| same_token(candidate, expected.expose_secret()))
    }

    async fn reload(&self) -> Vec<SecretString> {
        self.inner.engine.settings().refresh().await;
        let snapshot = self.inner.engine.settings().snapshot().await;
        let Ok(resolved) = snapshot.resolved() else {
            return Vec::new();
        };
        let Some(entries) = resolved.value(&PROGRAM_TOKENS).as_array() else {
            return Vec::new();
        };
        if entries.is_empty() {
            return Vec::new();
        }
        let layer = resolved
            .effective(&PROGRAM_TOKENS)
            .map(|effective| effective.layer);
        let Some(run_secrets) = self.inner.engine.secret_driver().machine_secrets(resolved) else {
            return Vec::new();
        };
        let mut tokens = Vec::with_capacity(entries.len());
        for item in entries {
            let Some(text) = item.as_str() else {
                continue;
            };
            let Ok(reference) = SecretReference::parse(text) else {
                continue;
            };
            let purpose = Purpose {
                placeholder: PROGRAM_TOKENS.name,
                domain: None,
                domains: &[],
                layer,
                run_id: None,
            };
            match run_secrets.resolve(&reference, &purpose).await {
                Ok(secret) => {
                    self.inner
                        .mask
                        .join(PROGRAM_TOKENS.name, &secret, Reach::Value);
                    tokens.push(secret);
                }
                Err(error) => {
                    tracing::warn!(
                        reference = %reference,
                        %error,
                        "a `daemon.program_tokens` Secret reference could not be resolved"
                    );
                }
            }
        }
        tokens
    }
}
