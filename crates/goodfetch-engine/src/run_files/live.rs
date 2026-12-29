//! A live Run's files (ADR 0145): one value that stores a page's body in
//! the Run's folder, through the body module, and keeps a file for the
//! program, built by the Runs' registry when the Run opens.

use std::borrow::Cow;
use std::sync::Arc;

use goodfetch_protocol::page::BodyHandle;
use goodfetch_protocol::storage::StorageLevel;
use tokio::sync::watch;

use super::{FileKind, KeepError, Kept};
use crate::body;
use crate::governor::{Governor, StorageSample};
use crate::mask::{Masks, Scope};
use crate::run_identity::RunIdentity;
use crate::run_state::RunState;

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
}

impl RunFiles {
    /// The files of the Run `identity` names, whose run file `state`
    /// writes, under `governor`'s storage checks, masking stored response
    /// bodies through `masks`.
    pub(crate) fn new(
        identity: RunIdentity,
        governor: Governor,
        state: RunState,
        masks: Masks,
    ) -> Self {
        let storage = governor.storage();
        Self {
            identity,
            governor,
            storage,
            state,
            masks,
        }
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
        let folder = self.identity.folder().to_owned();
        let (governor, sampled) = (self.governor.clone(), folder.clone());
        let critical = self
            .identity
            .owner()
            .blocking(move || governor.storage_at(&sampled))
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
}
