//! Shared object-storage client (`s3://`, `gs://`, `az://`) over
//! [`http_client`] (ADRs 0017, 0026, 0043, 0127, and 0129): serves both
//! Run Checkpoints ([`ConfiguredKind::CheckpointStorage`]) and Files-mode
//! Sinks ([`ConfiguredKind::Sink`]).
//!
//! Every HTTP request goes through the engine's own [`http_client`], enforcing
//! egress policy, DNS-rebinding pinning, `network.resolve`, cached
//! `tls.trusted_cas`, `tls.client_certificates` (when `RunSecrets` are
//! supplied), and Happy Eyeballs dialing. Credentials never appear in logs,
//! errors, Checkpoint reports, or Run traces (ADR 0067), and zero implicit
//! cloud IMDS or metadata requests are ever made (ADR 0043).

pub(crate) mod azure;
mod config;
pub(crate) mod gcs;
pub(crate) mod s3;
#[cfg(test)]
mod tests;
mod transfer;
pub mod url;

use std::path::Path;

use ::url::Url;
use goodfetch_protocol::checkpoint::{
    CHECKPOINT_OBJECT_STORAGE_AZ_ENDPOINT, CHECKPOINT_OBJECT_STORAGE_GS_ENDPOINT,
    CHECKPOINT_OBJECT_STORAGE_S3_ENDPOINT,
};
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::settings::SettingsLayer;
use hyper::Method;
use hyper::body::Bytes;

use self::config::{StoreConfig, parse_sink_url, resolve_checkpoint_config};
use crate::clock::Clock;
use crate::durable;
use crate::egress::{ConfiguredKind, EgressClass, Policy as EgressPolicy, Refused};
use crate::http_client::EndpointSettings;
use crate::secrets::RunSecrets;
use crate::settings::Resolved;
use crate::tasks::BlockingThreads;
use crate::tls::{CertificateInvalid, ClientCertificateFailure, ClientCertificates};

pub use self::url::{Location, LocationError, ObjectLocation, Scheme};

/// Default single-PUT threshold for S3 (5 MiB): payloads above this use
/// multipart upload with abort on failure.
pub(crate) const S3_MULTIPART_THRESHOLD: usize = 5 * 1024 * 1024;

/// Default single-PUT threshold for Azure Block Blobs (4 MiB): payloads above
/// this use `PutBlock` + `PutBlockList`.
pub(crate) const AZURE_BLOCK_THRESHOLD: usize = 4 * 1024 * 1024;

/// Which object store produced a failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreKind {
    /// S3 / S3-compatible.
    S3,
    /// Google Cloud Storage.
    Gcs,
    /// Azure Blob Storage.
    Azure,
}

impl StoreKind {
    /// Human-readable store name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::S3 => "S3",
            Self::Gcs => "GCS",
            Self::Azure => "Azure Blob",
        }
    }
}

/// Version metadata returned by `GET` for compare-and-swap conditional writes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ObjectVersion {
    /// HTTP `ETag` header (S3 and Azure Blob).
    pub etag: Option<String>,
    /// GCS object generation (`x-goog-generation` header or JSON metadata).
    pub generation: Option<String>,
}

/// Full bytes and version metadata returned by [`Driver::get_object`].
#[derive(Clone, Debug)]
pub struct GetResponse {
    /// Raw object payload bytes.
    pub bytes: Bytes,
    /// Version metadata for subsequent conditional updates.
    pub version: ObjectVersion,
}

/// Precondition applied to [`Driver::put_bytes`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PutCondition {
    /// Unconditional write (overwrites any existing object).
    Overwrite,
    /// Create only if the object does not exist (`If-None-Match: *` / `ifGenerationMatch=0`).
    Create,
    /// Compare-and-swap update (`If-Match` / `ifGenerationMatch=<generation>`).
    Update(ObjectVersion),
}

/// Typed failure of an object-storage operation (ADR 0127).
///
/// Never carries raw credential values or authorization headers.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// Invalid object-storage URL.
    #[error("{0}")]
    InvalidLocation(#[from] LocationError),
    /// Invalid or incomplete object-storage configuration.
    #[error("invalid object-storage configuration: {0}")]
    InvalidConfig(String),
    /// A credential Secret reference failed to resolve before any request was sent.
    #[error("failed to resolve object-storage credential `{setting}`: {reason}")]
    CredentialUnavailable {
        /// Setting key naming the Secret reference.
        setting: &'static str,
        /// Masked reason from the Secret provider.
        reason: String,
    },
    /// Egress policy refused the endpoint before connecting.
    #[error("{0}")]
    Refused(Refused),
    /// TLS certificate verification failed.
    #[error("{0}")]
    CertificateInvalid(CertificateInvalid),
    /// Client certificate presentation failed.
    #[error("{0}")]
    ClientCertificate(ClientCertificateFailure),
    /// Network or timeout failure.
    #[error("object-storage request failed: {0}")]
    Network(String),
    /// Object not found (404 / `NoSuchKey` / `BlobNotFound`).
    #[error("{store} object not found", store = store.as_str())]
    NotFound {
        /// Store kind.
        store: StoreKind,
    },
    /// Bucket or container not found (`NoSuchBucket` / `ContainerNotFound`).
    #[error("{store} bucket or container not found", store = store.as_str())]
    BucketNotFound {
        /// Store kind.
        store: StoreKind,
    },
    /// Invalid or expired credentials (401 / `InvalidAccessKeyId` / `AuthenticationFailed`).
    #[error("{store} rejected the credentials", store = store.as_str())]
    InvalidCredentials {
        /// Store kind.
        store: StoreKind,
    },
    /// Permission denied (403 / `AccessDenied` / `AuthorizationFailure`).
    #[error("{store} denied access", store = store.as_str())]
    AccessDenied {
        /// Store kind.
        store: StoreKind,
    },
    /// Conditional write precondition failed or conflicted (409 / 412).
    #[error("{store} rejected the conditional write precondition", store = store.as_str())]
    PreconditionFailed {
        /// Store kind.
        store: StoreKind,
    },
    /// Store does not support conditional writes (501 / unsupported header).
    #[error("{store} does not support conditional writes", store = store.as_str())]
    ConditionalUnsupported {
        /// Store kind.
        store: StoreKind,
    },
    /// Resource is permanently gone (410 Gone).
    #[error("{store} reported the resource is gone", store = store.as_str())]
    Gone {
        /// Store kind.
        store: StoreKind,
    },
    /// Rate limited / throttled (429 / `SlowDown` / `ServerBusy`).
    #[error("{store} throttled the request", store = store.as_str())]
    Throttled {
        /// Store kind.
        store: StoreKind,
    },
    /// Transient 5xx error.
    #[error("{store} returned a transient error (HTTP {status})", store = store.as_str())]
    Transient {
        /// Store kind.
        store: StoreKind,
        /// HTTP status code.
        status: u16,
    },
    /// Unrecognized HTTP error response (ADR 0127).
    #[error(
        "{store} returned an unrecognized error (HTTP {status}{})",
        code.as_deref().map_or_else(String::new, |c| format!(", code `{c}`")),
        store = store.as_str()
    )]
    Unrecognized {
        /// Store kind.
        store: StoreKind,
        /// HTTP status code.
        status: u16,
        /// Provider error code, if parsed.
        code: Option<String>,
    },
    /// Local temporary file I/O failure while staging upload or download.
    #[error("local staging I/O failed: {0}")]
    LocalIo(String),
}

impl StoreError {
    /// Whether this failure is retryable by the shared driver.
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Throttled { .. } | Self::Transient { .. } | Self::Network(_)
        )
    }

    /// The `file_write_failed` reason string for this error.
    #[must_use]
    pub const fn write_reason(&self) -> &'static str {
        match self {
            Self::CredentialUnavailable { .. }
            | Self::InvalidCredentials { .. }
            | Self::AccessDenied { .. }
            | Self::Refused(_) => "permission_denied",
            Self::NotFound { .. } | Self::BucketNotFound { .. } => "not_found",
            Self::InvalidLocation(_) | Self::InvalidConfig(_) => "invalid_input",
            Self::PreconditionFailed { .. }
            | Self::ConditionalUnsupported { .. }
            | Self::Gone { .. }
            | Self::Throttled { .. }
            | Self::Transient { .. }
            | Self::Network(_)
            | Self::CertificateInvalid(_)
            | Self::ClientCertificate(_)
            | Self::Unrecognized { .. }
            | Self::LocalIo(_) => "other",
        }
    }
}

/// Resolves every concrete HTTP(S) endpoint URL that an `s3://`, `gs://`, or
/// `az://` Sink destination URL will contact (default regional/storage
/// endpoint, custom `?endpoint=...`, and GCS `service_account_key` `token_uri`),
/// failing closed on malformed URLs or configuration.
///
/// # Errors
///
/// [`StoreError::InvalidConfig`] when the URL, endpoint parameter, Azure
/// account, or GCS `service_account_key` is invalid or incomplete.
pub fn sink_endpoint_urls(destination: &str) -> Result<Vec<Url>, StoreError> {
    let trimmed = destination.trim();
    let parsed_url = Url::parse(trimmed)
        .map_err(|err| StoreError::InvalidConfig(format!("invalid object-storage URL: {err}")))?;
    let scheme = Scheme::from_scheme_str(parsed_url.scheme()).ok_or_else(|| {
        StoreError::InvalidConfig(format!(
            "unsupported object-storage scheme `{}`",
            parsed_url.scheme()
        ))
    })?;
    let parsed = parse_sink_url(scheme, trimmed, None)?;
    parsed.config.endpoint_urls()
}

/// Result of opening a Sink object-storage driver from a destination URL.
pub struct OpenedSinkStore {
    /// Shared object-storage driver bound to `ConfiguredKind::Sink`.
    pub driver: Driver,
    /// Bucket (S3/GCS) or container (Azure).
    pub bucket: String,
    /// Normalized combined key prefix (URL path + optional target prefix).
    pub prefix: String,
}

/// Shared object-storage driver for Checkpoints and Files-mode Sinks (ADR 0129).
#[derive(Clone)]
pub struct Driver {
    kind: ConfiguredKind,
    endpoint: EndpointSettings,
    clock: Clock,
    blocking: BlockingThreads,
    config: StoreConfig,
    waits: crate::waits::Waits,
    s3_part_size: usize,
    azure_block_size: usize,
}

impl std::fmt::Debug for Driver {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Driver")
            .field("kind", &self.kind)
            .field("scheme", &self.config.scheme())
            .finish_non_exhaustive()
    }
}

impl Driver {
    /// Resolves Checkpoint settings and Secret references for `scheme` BEFORE
    /// any network request is sent, pre-loading `tls.trusted_cas` once and
    /// attaching `tls.client_certificates`.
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
    pub async fn from_checkpoint_settings(
        scheme: Scheme,
        settings: &Resolved,
        secrets: &RunSecrets,
        run_id: Option<&RunId>,
        clock: Clock,
        blocking: BlockingThreads,
    ) -> Result<Self, StoreError> {
        let config = resolve_checkpoint_config(scheme, settings, secrets, run_id).await?;
        let mut endpoint = EndpointSettings::of(settings, clock, blocking.clone())
            .presenting(ClientCertificates::for_endpoints(settings, secrets.clone()));
        let endpoint_setting = match scheme {
            Scheme::S3 => &CHECKPOINT_OBJECT_STORAGE_S3_ENDPOINT,
            Scheme::Gs => &CHECKPOINT_OBJECT_STORAGE_GS_ENDPOINT,
            Scheme::Az => &CHECKPOINT_OBJECT_STORAGE_AZ_ENDPOINT,
        };
        if let Some(effective) = settings.effective(endpoint_setting)
            && effective.layer != SettingsLayer::Default
            && ConfiguredKind::CheckpointStorage
                .classed()
                .class(effective.layer)
                == EgressClass::PageReachable
        {
            let page_policy = EgressPolicy::of(settings)
                .map_err(|error| StoreError::InvalidConfig(error.to_string()))?;
            endpoint = endpoint.with_page_policy(page_policy);
        }
        endpoint.preload_trust().await;
        Ok(Self {
            kind: ConfiguredKind::CheckpointStorage,
            endpoint,
            clock,
            blocking,
            config,
            waits: settings.waits(),
            s3_part_size: S3_MULTIPART_THRESHOLD,
            azure_block_size: AZURE_BLOCK_THRESHOLD,
        })
    }

    /// Opens a Sink object-storage driver from a configured destination URL
    /// (`s3://`, `gs://`, or `az://`), pre-loading `tls.trusted_cas` once and
    /// presenting `tls.client_certificates` when `secrets` are provided.
    ///
    /// # Errors
    ///
    /// [`StoreError::InvalidConfig`] when the URL, endpoint, or credentials
    /// configuration is malformed or incomplete.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future abandons Trust pre-loading with no side effects.
    pub async fn from_sink_url(
        scheme: Scheme,
        destination: &str,
        target_prefix: Option<&str>,
        settings: &Resolved,
        secrets: Option<&RunSecrets>,
        clock: Clock,
        blocking: BlockingThreads,
    ) -> Result<OpenedSinkStore, StoreError> {
        let opened = Self::from_sink_url_sync(
            scheme,
            destination,
            target_prefix,
            settings,
            secrets,
            clock,
            blocking,
        )?;
        opened.driver.endpoint.preload_trust().await;
        Ok(opened)
    }

    /// Synchronous counterpart of [`Self::from_sink_url`] for callers that do
    /// not yet await Trust pre-loading; `Trust` still loads at most once into
    /// the shared [`EndpointSettings`] cache on the first request.
    ///
    /// # Errors
    ///
    /// [`StoreError::InvalidConfig`] when the URL, endpoint, or credentials
    /// configuration is malformed or incomplete.
    pub fn from_sink_url_sync(
        scheme: Scheme,
        destination: &str,
        target_prefix: Option<&str>,
        settings: &Resolved,
        secrets: Option<&RunSecrets>,
        clock: Clock,
        blocking: BlockingThreads,
    ) -> Result<OpenedSinkStore, StoreError> {
        let parsed = parse_sink_url(scheme, destination, target_prefix)?;
        // Validate concrete endpoint URLs up front so malformed endpoints fail fast.
        let _ = parsed.config.endpoint_urls()?;
        let mut endpoint = EndpointSettings::of(settings, clock, blocking.clone());
        if let Some(secrets) = secrets {
            endpoint =
                endpoint.presenting(ClientCertificates::for_endpoints(settings, secrets.clone()));
        }
        Ok(OpenedSinkStore {
            driver: Self {
                kind: ConfiguredKind::Sink,
                endpoint,
                clock,
                blocking,
                config: parsed.config,
                waits: settings.waits(),
                s3_part_size: S3_MULTIPART_THRESHOLD,
                azure_block_size: AZURE_BLOCK_THRESHOLD,
            },
            bucket: parsed.bucket,
            prefix: parsed.prefix,
        })
    }

    /// The store scheme this driver serves.
    #[must_use]
    pub const fn scheme(&self) -> Scheme {
        self.config.scheme()
    }

    /// Uploads the local file at `local_path` to `object`, whole or not at all.
    ///
    /// # Errors
    ///
    /// [`StoreError`] on read, egress, auth, or store failure. On any failure,
    /// no object is left at `object`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops the upload; an in-progress S3 multipart upload
    /// or staged Azure blocks are never committed, so no partial object becomes
    /// visible at `object`.
    pub async fn upload(
        &self,
        local_path: &Path,
        object: &ObjectLocation,
    ) -> Result<(), StoreError> {
        let path = local_path.to_owned();
        #[expect(
            clippy::disallowed_methods,
            reason = "reading the staged Checkpoint file runs on the owner's blocking threads"
        )]
        let bytes = self
            .blocking
            .run(move || std::fs::read(&path))
            .await
            .map_err(|error| StoreError::LocalIo(error.to_string()))?;
        self.upload_bytes(Bytes::from(bytes), object).await
    }

    /// Uploads `bytes` unconditionally to `object`, whole or not at all.
    ///
    /// # Errors
    ///
    /// [`StoreError`] on egress, auth, or store failure.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future cancels any in-flight HTTP request; uncommitted S3
    /// multipart parts or Azure staged blocks are not committed.
    pub async fn upload_bytes(
        &self,
        bytes: Bytes,
        object: &ObjectLocation,
    ) -> Result<(), StoreError> {
        self.put_bytes(object, bytes, PutCondition::Overwrite).await
    }

    /// Uploads `bytes` to `object` under `condition` (unconditional, create-only,
    /// or compare-and-swap update).
    ///
    /// # Errors
    ///
    /// [`StoreError::PreconditionFailed`] on conflict (`409`/`412`),
    /// [`StoreError::ConditionalUnsupported`] when the store does not support
    /// conditional writes (`501`), or another [`StoreError`] on egress, auth,
    /// or store failure.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future cancels any in-flight HTTP request without committing
    /// multipart parts or staged blocks.
    pub async fn put_bytes(
        &self,
        object: &ObjectLocation,
        bytes: Bytes,
        condition: PutCondition,
    ) -> Result<(), StoreError> {
        match &self.config {
            StoreConfig::S3(cfg) => self.upload_s3(cfg, object, bytes, &condition).await,
            StoreConfig::Gcs(cfg) => self.upload_gcs(cfg, object, bytes, &condition).await,
            StoreConfig::Azure(cfg) => self.upload_azure(cfg, object, bytes, &condition).await,
        }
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
    /// Dropping the future cancels any in-flight HTTP download; once the local
    /// blocking write has started, it finishes atomically on the blocking thread.
    pub async fn download(
        &self,
        object: &ObjectLocation,
        destination: &Path,
        _nonce: u64,
    ) -> Result<(), StoreError> {
        let bytes = self.download_bytes(object).await?;
        let dest = destination.to_owned();
        self.blocking
            .run(move || durable::create_and_replace(&dest, &bytes))
            .await
            .map_err(|error| StoreError::LocalIo(error.to_string()))
    }

    /// Downloads the full bytes of `object`.
    ///
    /// # Errors
    ///
    /// [`StoreError`] on egress, auth, or store failure.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future closes the HTTP request and discards any buffered bytes.
    pub async fn download_bytes(&self, object: &ObjectLocation) -> Result<Bytes, StoreError> {
        match &self.config {
            StoreConfig::S3(cfg) => {
                let url = cfg.object_url(object, None)?;
                self.send_with_retry(
                    || cfg.sign(Method::GET, &url, &[], Bytes::new(), self.clock.wall()),
                    |status, body, _| s3::translate_error(status, body),
                )
                .await
                .map(|(_, body)| body)
            }
            StoreConfig::Gcs(cfg) => {
                let url = cfg.download_url(object)?;
                let token = self.gcs_token(cfg).await?;
                self.send_with_retry(
                    || {
                        gcs::GcsConfig::request_with_token(
                            Method::GET,
                            &url,
                            None,
                            token.as_ref(),
                            Bytes::new(),
                        )
                    },
                    |status, body, _| gcs::translate_error(status, body),
                )
                .await
                .map(|(_, body)| body)
            }
            StoreConfig::Azure(cfg) => {
                let url = cfg.blob_url(object, &[])?;
                self.send_with_retry(
                    || cfg.signed_request(&Method::GET, &url, &[], Bytes::new(), self.clock.wall()),
                    azure::translate_error,
                )
                .await
                .map(|(_, body)| body)
            }
        }
    }

    /// Downloads `object` together with its `ETag` (S3 / Azure Blob) or
    /// `generation` (GCS JSON, falling back to a metadata GET when `?alt=media`
    /// omits `x-goog-generation`).
    ///
    /// # Errors
    ///
    /// [`StoreError`] on egress, auth, or store failure.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future closes any in-flight HTTP request and discards buffered bytes.
    pub async fn get_object(&self, object: &ObjectLocation) -> Result<GetResponse, StoreError> {
        match &self.config {
            StoreConfig::S3(cfg) => self.get_s3(cfg, object).await,
            StoreConfig::Gcs(cfg) => self.get_gcs(cfg, object).await,
            StoreConfig::Azure(cfg) => self.get_azure(cfg, object).await,
        }
    }

    /// Lists all object keys in `bucket` starting with `prefix`, automatically
    /// following pagination tokens (`NextContinuationToken` / `pageToken` / `NextMarker`).
    ///
    /// # Errors
    ///
    /// [`StoreError`] on egress, auth, or store failure.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future closes the current page request and discards partial keys.
    pub async fn list_prefix(&self, bucket: &str, prefix: &str) -> Result<Vec<String>, StoreError> {
        let mut keys = Vec::new();
        match &self.config {
            StoreConfig::S3(cfg) => {
                let mut token: Option<String> = None;
                loop {
                    let url = cfg.list_url(bucket, prefix, token.as_deref())?;
                    let (_, body) = self
                        .send_with_retry(
                            || cfg.sign(Method::GET, &url, &[], Bytes::new(), self.clock.wall()),
                            |status, body, _| s3::translate_error(status, body),
                        )
                        .await?;
                    let text = String::from_utf8_lossy(&body);
                    let page = s3::parse_list_xml(&text);
                    keys.extend(page.keys);
                    match page.next_continuation_token {
                        Some(next) if token.as_deref() != Some(next.as_str()) => token = Some(next),
                        _ => break,
                    }
                }
            }
            StoreConfig::Gcs(cfg) => {
                let mut page_token: Option<String> = None;
                loop {
                    let url = cfg.list_url(bucket, prefix, page_token.as_deref())?;
                    let auth_token = self.gcs_token(cfg).await?;
                    let (_, body) = self
                        .send_with_retry(
                            || {
                                gcs::GcsConfig::request_with_token(
                                    Method::GET,
                                    &url,
                                    None,
                                    auth_token.as_ref(),
                                    Bytes::new(),
                                )
                            },
                            |status, body, _| gcs::translate_error(status, body),
                        )
                        .await?;
                    let page = gcs::parse_list_json(&body)?;
                    keys.extend(page.keys);
                    match page.next_page_token {
                        Some(next) if page_token.as_deref() != Some(next.as_str()) => {
                            page_token = Some(next);
                        }
                        _ => break,
                    }
                }
            }
            StoreConfig::Azure(cfg) => {
                let mut marker: Option<String> = None;
                loop {
                    let url = cfg.list_url(bucket, prefix, marker.as_deref())?;
                    let (_, body) = self
                        .send_with_retry(
                            || {
                                cfg.signed_request(
                                    &Method::GET,
                                    &url,
                                    &[],
                                    Bytes::new(),
                                    self.clock.wall(),
                                )
                            },
                            azure::translate_error,
                        )
                        .await?;
                    let text = String::from_utf8_lossy(&body);
                    let page = azure::parse_list_xml(&text);
                    keys.extend(page.keys);
                    match page.next_marker {
                        Some(next) if marker.as_deref() != Some(next.as_str()) => {
                            marker = Some(next);
                        }
                        _ => break,
                    }
                }
            }
        }
        Ok(keys)
    }
}
