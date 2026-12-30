//! A live Run's files (ADR 0145): one value that stores a page's body in
//! the Run's folder, through the body module, and keeps a file for the
//! program, built by the Runs' registry when the Run opens.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use goodfetch_protocol::download::{DownloadId, DownloadState};
use goodfetch_protocol::page::BodyHandle;
use goodfetch_protocol::storage::StorageLevel;
use tokio::sync::watch;

use super::{FileKind, KeepError, Kept};
use crate::body;
use crate::governor::{Governor, StorageSample};
use crate::mask::{Masks, Scope};
use crate::run_identity::RunIdentity;
use crate::run_state::{RunState, RunStateError};
use crate::sync::Mutex;

/// Callback forwarding Browser-host download notifications (`$/download_started`)
/// back to the driving engine without coupling `run_files` to `run_trace`.
pub(crate) type DownloadMirror = Arc<dyn Fn(&'static str, &serde_json::Value) + Send + Sync>;

/// JSON-RPC notification method mirrored from a Browser host back to its
/// driving engine whenever a Download begins on the Browser host (#3288).
pub const DOWNLOAD_STARTED_NOTIFICATION: &str = "$/download_started";

/// Hints [`RunFiles::store_body`] uses to resolve a stored response body's
/// canonical WHATWG Encoding name (ADR 0119).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BodyEncodingHint<'a> {
    /// The navigation document's encoding (`document.characterSet` or
    /// Fetch-tier encoding), when known.
    pub document_encoding: Option<&'a str>,
    /// The response's raw `Content-Type` header value, when present.
    pub content_type: Option<&'a str>,
}

impl<'a> BodyEncodingHint<'a> {
    /// A hint with an optional navigation document encoding and an optional
    /// raw `Content-Type` header value.
    #[must_use]
    pub const fn new(document_encoding: Option<&'a str>, content_type: Option<&'a str>) -> Self {
        Self {
            document_encoding,
            content_type,
        }
    }

    /// A hint carrying only an optional raw `Content-Type` header value.
    #[must_use]
    pub const fn content_type(content_type: Option<&'a str>) -> Self {
        Self {
            document_encoding: None,
            content_type,
        }
    }
}

/// Resolves `label` to its canonical WHATWG Encoding name (one of
/// `encoding_rs`'s 39 canonical names), if recognized (ADR 0119).
#[must_use]
pub fn canonical_encoding(label: &str) -> Option<&'static str> {
    goodfetch_encoding::canonical_label(label)
}

/// Terminal outcome broadcast to any `download.save_as` waiting on an active
/// Download of a live Run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActiveDownloadOutcome {
    /// Completed and kept content-addressed under `files/<sha256>`.
    Complete {
        /// Lowercase hex SHA-256 of the kept file.
        sha256: String,
        /// Exact file size in bytes.
        size: u64,
    },
    /// Failed in the browser or while storing into the Run folder.
    Failed {
        /// Error code (`"download_failed"` or `"file_write_failed"`).
        code: String,
        /// Human-readable reason.
        reason: String,
        /// ADR 0116 `snake_case` `io::ErrorKind` reason when storage failed.
        io_reason: Option<String>,
        /// OS error name (e.g. `"ENOSPC"`, `"EACCES"`) when storage failed.
        os_code: Option<String>,
    },
}

type ActiveDownloadsMap = Mutex<BTreeMap<u64, watch::Sender<Option<ActiveDownloadOutcome>>>>;

/// A live Run's files: its folder and its blocking work, from its
/// identity, the governor (for fresh critical-storage checks and its last
/// storage sample), and its run file's writer, which records what it keeps.
#[derive(Clone)]
pub struct RunFiles {
    identity: RunIdentity,
    governor: Governor,
    storage: watch::Receiver<Arc<StorageSample>>,
    state: RunState,
    masks: Masks,
    mirror: Option<DownloadMirror>,
    active_downloads: Arc<ActiveDownloadsMap>,
}

impl RunFiles {
    /// The files of the Run `identity` names, whose run file `state`
    /// writes, under `governor`'s storage checks, masking stored response
    /// bodies through `masks`, optionally mirroring download starts over a
    /// Browser host link via `mirror`.
    pub(crate) fn new(
        identity: RunIdentity,
        governor: Governor,
        state: RunState,
        masks: Masks,
        mirror: Option<DownloadMirror>,
    ) -> Self {
        let storage = governor.storage();
        let state_owner = identity.owner().state_owner();
        Self {
            identity,
            governor,
            storage,
            state,
            masks,
            mirror,
            active_downloads: Arc::new(Mutex::owned(BTreeMap::new(), state_owner)),
        }
    }

    /// Directory inside this Run's folder where browser downloads stage before
    /// verification and content-addressed retention under `files/`.
    #[must_use]
    pub fn downloads_staging_dir(&self) -> PathBuf {
        self.identity.folder().join("downloads").join("staging")
    }

    /// The storage level of the filesystem holding the Run's folder at the
    /// governor's last storage sample, once a sample read it (ADR 0122).
    pub fn storage_level(&self) -> Option<StorageLevel> {
        self.storage
            .borrow()
            .of(self.identity.folder())
            .map(|filesystem| filesystem.level)
    }

    /// Stores `bytes` as one of the Run's page bodies, a file in its folder
    /// named by their digest, resolves its canonical WHATWG Encoding name on
    /// the post-masking bytes from `hint` (ADR 0119), and answers its handle,
    /// which a Client on the same machine reads directly and any other through
    /// `page.body`.
    ///
    /// # Errors
    ///
    /// When the engine's masks have been interrupted (refusing to store an
    /// unmasked body) or the file cannot be written.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave a temporary file beside the bodies,
    /// never a partial body.
    pub async fn store_body(
        &self,
        bytes: bytes::Bytes,
        hint: BodyEncodingHint<'_>,
    ) -> std::io::Result<BodyHandle> {
        let bytes = match self.masks.apply_bytes_if_live(&bytes, Scope::Returned) {
            Some(Cow::Borrowed(_)) => bytes,
            Some(Cow::Owned(masked)) => bytes::Bytes::from(masked),
            None => {
                return Err(std::io::Error::other(
                    "the engine's masks were interrupted; refusing to store an unmasked body",
                ));
            }
        };
        let encoding = goodfetch_encoding::response_encoding(
            &bytes,
            hint.document_encoding,
            hint.content_type,
        )
        .name()
        .to_owned();
        let folder = self.identity.folder().to_owned();
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let (body, file) = self
            .identity
            .owner()
            .blocking(move || body::store(&folder, &bytes))
            .await?;
        Ok(BodyHandle {
            run_id: self.identity.id().clone(),
            body,
            path: file.display().to_string(),
            size,
            encoding,
        })
    }

    async fn check_not_critical(&self) -> Result<(), KeepError> {
        let folder = self.identity.folder().to_owned();
        let governor = self.governor.clone();
        let critical = self
            .identity
            .owner()
            .blocking(move || governor.storage_at(&folder))
            .await
            .is_some_and(|filesystem| filesystem.is_critical());
        if critical {
            return Err(KeepError::Storage {
                reason: "storage_full",
                os_code: None,
                message: format!(
                    "the filesystem of `{}` is at the critical storage level",
                    self.identity.folder().display()
                ),
            });
        }
        Ok(())
    }

    /// Keeps the file `source` reads for the program, as the Run's file of
    /// `kind` named `name` (ADRs 0085 and 0116): written whole into its
    /// folder, named by its SHA-256, then recorded in its run state, so it
    /// outlives the page or Session that gave it, travels in its
    /// Checkpoints and goes only with the Run. While the Run folder's
    /// filesystem is at the `critical` storage level it fails at once,
    /// writing nothing, so the reserve stays for the Runs' stops (ADR
    /// 0122).
    ///
    /// # Errors
    ///
    /// `Storage` when the folder cannot take the file, `State` when its
    /// record cannot be committed.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave a hidden temporary file beside the
    /// kept files, or a kept file no record names, never a partial one.
    pub async fn keep_file<R>(
        &self,
        kind: FileKind,
        name: String,
        source: R,
    ) -> Result<Kept, KeepError>
    where
        R: std::io::Read + Send + 'static,
    {
        self.check_not_critical().await?;
        let folder = self.identity.folder().to_owned();
        let mut source = source;
        let staged = self
            .identity
            .owner()
            .blocking(move || super::stage(&folder, &mut source))
            .await
            .map_err(|error| KeepError::io(&error, "keep the file in the Run's folder"))?;
        let (sha256, size) = (staged.sha256.clone(), staged.size);
        let recorded = sha256.clone();
        // Placed in the write that records it, so a forget of the same
        // bytes ordered before it deletes no file the record names.
        let position = self
            .state
            .write(move |connection| {
                if let Err(error) = staged.place() {
                    return Ok(Err(error));
                }
                super::record(connection, kind, &name, &recorded, size).map(Ok)
            })
            .await?
            .map_err(|error| KeepError::io(&error, "keep the file in the Run's folder"))?;
        Ok(Kept {
            position,
            sha256,
            size,
        })
    }

    /// Allocates a stable monotonic position for a newly started Download in
    /// `run_downloads` (`state = 'active'`, `size` and `sha256` null) and
    /// registers its in-flight waiter slot before committing so no concurrent
    /// `download.save_as` can observe `state = 'active'` without a waiter.
    ///
    /// # Errors
    ///
    /// `RunStateError` when the `run_downloads` row cannot be committed.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after the writer commits leaves an `active` row.
    pub async fn begin_download(
        &self,
        page_id: Option<String>,
        url: String,
        suggested_filename: String,
    ) -> Result<u64, RunStateError> {
        let active_downloads = Arc::clone(&self.active_downloads);
        let inserted = Arc::new(Mutex::owned(None, self.identity.owner().state_owner()));
        let inserted_for_write = Arc::clone(&inserted);
        let mirrored_fields = self
            .mirror
            .is_some()
            .then(|| (page_id.clone(), url.clone(), suggested_filename.clone()));
        let position = match self
            .state
            .write(move |connection| {
                let position = super::begin_download(
                    connection,
                    page_id.as_deref(),
                    &url,
                    &suggested_filename,
                )?;
                let (tx, _) = watch::channel(None);
                active_downloads.lock().insert(position, tx);
                *inserted_for_write.lock() = Some(position);
                Ok(position)
            })
            .await
        {
            Ok(position) => position,
            Err(error) => {
                if let Some(position) = *inserted.lock() {
                    self.active_downloads.lock().remove(&position);
                }
                return Err(error);
            }
        };
        if let (Some(mirror), Some((page_id, url, suggested_filename))) =
            (&self.mirror, mirrored_fields)
        {
            let download_id = DownloadId::of(self.identity.id(), position);
            mirror(
                DOWNLOAD_STARTED_NOTIFICATION,
                &serde_json::json!({
                    "download_id": download_id.0,
                    "page_id": page_id,
                    "url": url,
                    "suggested_filename": suggested_filename,
                }),
            );
        }
        Ok(position)
    }

    /// Completes the active Download at `position` by verifying `staged_path`
    /// is confined inside `downloads/staging`, streaming it into
    /// content-addressed `files/<sha256>`, committing `state = 'complete'`
    /// with exact `size` and `sha256` in one writer transaction, and removing
    /// `staged_path` (and any sibling `.crdownload`).
    ///
    /// # Errors
    ///
    /// `Storage` if the Run folder is at critical storage, `staged_path`
    /// escapes `downloads/staging`, or the file cannot be read/written; `State`
    /// if the `run_downloads` row cannot be committed.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the staging file until Run end/resume,
    /// never a partial kept file.
    pub async fn complete_download_from_path(
        &self,
        position: u64,
        staged_path: PathBuf,
    ) -> Result<Kept, KeepError> {
        if let Err(error) = self.check_not_critical().await {
            self.remove_staged(staged_path).await;
            self.fail_from_keep_error(position, &error).await;
            return Err(error);
        }
        let folder = self.identity.folder().to_owned();
        let staging_dir = self.downloads_staging_dir();
        let stage_path_for_read = staged_path.clone();
        let staged_res = self
            .identity
            .owner()
            .blocking(move || {
                let confined =
                    super::validate_staged_download_path(&staging_dir, &stage_path_for_read)?;
                #[expect(
                    clippy::disallowed_methods,
                    reason = "opens the Run's verified confined staged browser download under the owner's blocking policy"
                )]
                let result = (|| {
                    let mut file = std::fs::File::open(&confined)?;
                    super::stage(&folder, &mut file)
                })();
                super::remove_confined_staging_file(&staging_dir, &confined);
                result
            })
            .await;
        let staged = match staged_res {
            Ok(staged) => staged,
            Err(error) => {
                let keep_err = KeepError::io(&error, "keep the download in the Run's folder");
                self.fail_from_keep_error(position, &keep_err).await;
                return Err(keep_err);
            }
        };
        self.commit_staged_download(position, staged).await
    }

    /// Completes the active Download at `position` from an in-process reader
    /// (for tests and direct producers).
    ///
    /// # Errors
    ///
    /// As [`Self::complete_download_from_path`].
    ///
    /// # Cancel safety
    ///
    /// Dropping the future never leaves a partial kept file.
    pub async fn complete_download_from_reader<R>(
        &self,
        position: u64,
        source: R,
    ) -> Result<Kept, KeepError>
    where
        R: std::io::Read + Send + 'static,
    {
        if let Err(error) = self.check_not_critical().await {
            self.fail_from_keep_error(position, &error).await;
            return Err(error);
        }
        let folder = self.identity.folder().to_owned();
        let mut source = source;
        let staged = match self
            .identity
            .owner()
            .blocking(move || super::stage(&folder, &mut source))
            .await
        {
            Ok(staged) => staged,
            Err(error) => {
                let keep_err = KeepError::io(&error, "keep the download in the Run's folder");
                self.fail_from_keep_error(position, &keep_err).await;
                return Err(keep_err);
            }
        };
        self.commit_staged_download(position, staged).await
    }

    async fn commit_staged_download(
        &self,
        position: u64,
        staged: super::store::Staged,
    ) -> Result<Kept, KeepError> {
        let (sha256, size) = (staged.sha256.clone(), staged.size);
        let recorded = sha256.clone();
        let folder = self.identity.folder().to_owned();
        let committed = self
            .state
            .write(move |connection| {
                if let Err(error) = staged.place() {
                    return Ok(Err(error));
                }
                let updated = super::complete_download(connection, position, &recorded, size)?;
                if !updated {
                    super::forget(connection, &folder, &recorded)?;
                }
                Ok(Ok(updated))
            })
            .await;
        let placed = match committed {
            Ok(Ok(updated)) => updated,
            Ok(Err(error)) => {
                let keep_err = KeepError::io(&error, "keep the download in the Run's folder");
                self.fail_from_keep_error(position, &keep_err).await;
                return Err(keep_err);
            }
            Err(error) => {
                self.notify_download(
                    position,
                    ActiveDownloadOutcome::Failed {
                        code: "download_failed".to_owned(),
                        reason: error.to_string(),
                        io_reason: None,
                        os_code: None,
                    },
                );
                return Err(KeepError::State(error));
            }
        };
        if placed {
            self.notify_download(
                position,
                ActiveDownloadOutcome::Complete {
                    sha256: sha256.clone(),
                    size,
                },
            );
        }
        Ok(Kept {
            position,
            sha256,
            size,
        })
    }

    async fn fail_from_keep_error(&self, position: u64, error: &KeepError) {
        if let KeepError::Storage {
            reason,
            os_code,
            message,
        } = error
        {
            let _ = self
                .fail_download_with_io(
                    position,
                    "file_write_failed",
                    message.clone(),
                    Some(reason),
                    *os_code,
                )
                .await;
        }
    }

    /// Marks the active Download at `position` `failed` in `run_downloads` and
    /// wakes any waiting `download.save_as` calls.
    ///
    /// # Errors
    ///
    /// `RunStateError` when the row update cannot commit.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the in-flight waiter notified only on
    /// Run stop.
    pub async fn fail_download(
        &self,
        position: u64,
        code: &str,
        reason: String,
    ) -> Result<(), RunStateError> {
        self.fail_download_with_io(position, code, reason, None, None)
            .await
    }

    /// Marks the active Download at `position` `failed` in `run_downloads`,
    /// persisting ADR 0116 `(io_reason, os_code)` for storage failures, and
    /// wakes any waiting `download.save_as` calls.
    ///
    /// # Errors
    ///
    /// `RunStateError` when the row update cannot commit.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the in-flight waiter notified only on
    /// Run stop.
    pub async fn fail_download_with_io(
        &self,
        position: u64,
        code: &str,
        reason: String,
        io_reason: Option<&str>,
        os_code: Option<&str>,
    ) -> Result<(), RunStateError> {
        let code_owned = code.to_owned();
        let reason_for_db = reason.clone();
        let io_reason_owned = io_reason.map(str::to_owned);
        let os_code_owned = os_code.map(str::to_owned);
        let io_reason_for_db = io_reason_owned.clone();
        let os_code_for_db = os_code_owned.clone();
        let result = self
            .state
            .write(move |connection| {
                super::fail_download(
                    connection,
                    position,
                    DownloadState::Failed,
                    Some(&code_owned),
                    &reason_for_db,
                    io_reason_for_db.as_deref(),
                    os_code_for_db.as_deref(),
                )
            })
            .await;
        self.notify_download(
            position,
            ActiveDownloadOutcome::Failed {
                code: code.to_owned(),
                reason,
                io_reason: io_reason_owned,
                os_code: os_code_owned,
            },
        );
        result.map(drop)
    }

    /// Waits for an in-flight Download at `position` to reach a terminal state.
    /// Returns `None` if `position` is not currently active in memory (callers
    /// should then re-read `run_downloads` from run state).
    ///
    /// # Cancel safety
    ///
    /// Fully cancel-safe: dropping the future merely stops waiting.
    pub async fn wait_download(&self, position: u64) -> Option<ActiveDownloadOutcome> {
        let mut rx = {
            let map = self.active_downloads.lock();
            map.get(&position)?.subscribe()
        };
        let settled = rx.wait_for(Option::is_some).await.ok()?;
        settled.clone()
    }

    fn notify_download(&self, position: u64, outcome: ActiveDownloadOutcome) {
        if let Some(tx) = self.active_downloads.lock().remove(&position) {
            tx.send_replace(Some(outcome));
        }
    }

    async fn remove_staged(&self, path: PathBuf) {
        let staging_dir = self.downloads_staging_dir();
        self.identity
            .owner()
            .blocking(move || super::remove_confined_staging_file(&staging_dir, &path))
            .await;
    }
}
