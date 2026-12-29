//! Thin facade for Run Checkpoints over [`crate::object_storage`] (ADRs 0017,
//! 0043, and 0129; issue 3472).
//!
//! Preserves the Checkpoint-specific API surface while delegating all S3, GCS
//! JSON, and Azure Blob HTTP primitives to the shared `object_storage` driver.

#[cfg(test)]
mod tests;

use std::path::Path;

use goodfetch_protocol::run::RunId;
use hyper::body::Bytes;

use crate::clock::Clock;
use crate::object_storage;
use crate::secrets::RunSecrets;
use crate::settings::Resolved;
use crate::tasks::BlockingThreads;

pub use crate::object_storage::url::{self, Location, LocationError, ObjectLocation, Scheme};
pub use crate::object_storage::{StoreError, StoreKind};

/// Checkpoint object-storage driver delegating to [`object_storage::Driver`].
#[derive(Clone, Debug)]
pub struct Driver {
    inner: object_storage::Driver,
}

impl Driver {
    /// Resolves Checkpoint settings and Secret references for `scheme` BEFORE
    /// any network request is sent.
    ///
    /// # Errors
    ///
    /// [`StoreError::CredentialUnavailable`] when any configured Secret
    /// reference fails to resolve, or [`StoreError::InvalidConfig`] when a
    /// Secret reference setting is malformed or incomplete.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future cancels any in-flight Secret resolution and leaves
    /// no state behind.
    pub async fn from_settings(
        scheme: Scheme,
        settings: &Resolved,
        secrets: &RunSecrets,
        run_id: Option<&RunId>,
        clock: Clock,
        blocking: BlockingThreads,
    ) -> Result<Self, StoreError> {
        let inner = object_storage::Driver::from_checkpoint_settings(
            scheme, settings, secrets, run_id, clock, blocking,
        )
        .await?;
        Ok(Self { inner })
    }

    /// Uploads the local file at `local_path` to `object`, whole or not at all.
    ///
    /// # Errors
    ///
    /// [`StoreError`] on read, egress, auth, or store failure.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops the upload without committing partial objects.
    pub async fn upload(
        &self,
        local_path: &Path,
        object: &ObjectLocation,
    ) -> Result<(), StoreError> {
        self.inner.upload(local_path, object).await
    }

    /// Uploads `bytes` to `object`, whole or not at all.
    ///
    /// # Errors
    ///
    /// [`StoreError`] on egress, auth, or store failure.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future cancels any in-flight HTTP request without
    /// committing partial objects.
    pub async fn upload_bytes(
        &self,
        bytes: Bytes,
        object: &ObjectLocation,
    ) -> Result<(), StoreError> {
        self.inner.upload_bytes(bytes, object).await
    }

    /// Downloads `object` into a temporary file beside `destination`, syncs it,
    /// and atomically renames it to `destination`.
    ///
    /// # Errors
    ///
    /// [`StoreError`] on egress, auth, store, or local I/O failure.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future cancels any in-flight HTTP download.
    pub async fn download(
        &self,
        object: &ObjectLocation,
        destination: &Path,
        nonce: u64,
    ) -> Result<(), StoreError> {
        self.inner.download(object, destination, nonce).await
    }

    /// Downloads the full bytes of `object`.
    ///
    /// # Errors
    ///
    /// [`StoreError`] on egress, auth, or store failure.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future closes the HTTP request and discards buffered bytes.
    pub async fn download_bytes(&self, object: &ObjectLocation) -> Result<Bytes, StoreError> {
        self.inner.download_bytes(object).await
    }
}
