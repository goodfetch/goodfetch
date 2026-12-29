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
//!
//! Size: one shared object-storage driver (ADR 0129) unifying Checkpoint and
//! Sink configuration, conditional PUT/GET/LIST orchestration, and retries
//! across S3, GCS JSON, and Azure Blob primitives.

pub(crate) mod azure;
pub(crate) mod gcs;
pub(crate) mod s3;
#[cfg(test)]
mod tests;
pub mod url;

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use ::url::Url;
use goodfetch_protocol::catalog::Setting;
use goodfetch_protocol::checkpoint::{
    CHECKPOINT_OBJECT_STORAGE_AZ_ACCOUNT, CHECKPOINT_OBJECT_STORAGE_AZ_ACCOUNT_KEY,
    CHECKPOINT_OBJECT_STORAGE_AZ_ENDPOINT, CHECKPOINT_OBJECT_STORAGE_AZ_SAS_TOKEN,
    CHECKPOINT_OBJECT_STORAGE_GS_ACCESS_TOKEN, CHECKPOINT_OBJECT_STORAGE_GS_ENDPOINT,
    CHECKPOINT_OBJECT_STORAGE_S3_ACCESS_KEY_ID, CHECKPOINT_OBJECT_STORAGE_S3_ENDPOINT,
    CHECKPOINT_OBJECT_STORAGE_S3_REGION, CHECKPOINT_OBJECT_STORAGE_S3_SECRET_ACCESS_KEY,
    CHECKPOINT_OBJECT_STORAGE_S3_SESSION_TOKEN,
};
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::secret_reference::SecretReference;
use goodfetch_protocol::settings::SettingsLayer;
use hyper::body::Bytes;
use hyper::{Method, Request};
use secrecy::{ExposeSecret as _, SecretString};

use crate::aws_signing::Credentials as AwsCredentials;
use crate::clock::Clock;
use crate::durable;
use crate::egress::{ConfiguredKind, EgressClass, Policy as EgressPolicy, Refused};
use crate::http_client::{EndpointSettings, WholeFailure};
use crate::retry_after;
use crate::secrets::{Purpose, RunSecrets};
use crate::settings::Resolved;
use crate::tasks::BlockingThreads;
use crate::tls::{CertificateInvalid, ClientCertificateFailure, ClientCertificates};

pub use self::url::{Location, LocationError, ObjectLocation, Scheme};

/// Default S3 signing region when unset.
const DEFAULT_S3_REGION: &str = "us-east-1";

/// Maximum object response size downloaded in one request (512 MiB).
const MAX_RESPONSE_BYTES: usize = 512 * 1024 * 1024;

/// Maximum OAuth2 token exchange response size (1 MiB).
const MAX_TOKEN_RESPONSE_BYTES: usize = 1024 * 1024;

/// Default single-PUT threshold for S3 (5 MiB): payloads above this use
/// multipart upload with abort on failure.
pub(crate) const S3_MULTIPART_THRESHOLD: usize = 5 * 1024 * 1024;

/// Default single-PUT threshold for Azure Block Blobs (4 MiB): payloads above
/// this use `PutBlock` + `PutBlockList`.
pub(crate) const AZURE_BLOCK_THRESHOLD: usize = 4 * 1024 * 1024;

/// Maximum retry attempts on retryable responses (`Throttled`, `Transient`, `Network`).
const MAX_ATTEMPTS: usize = 4;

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

/// Resolved store configuration, with all credentials parsed up front.
#[derive(Clone, Debug)]
enum StoreConfig {
    S3(s3::S3Config),
    Gcs(gcs::GcsConfig),
    Azure(azure::AzureConfig),
}

impl StoreConfig {
    const fn scheme(&self) -> Scheme {
        match self {
            Self::S3(_) => Scheme::S3,
            Self::Gcs(_) => Scheme::Gs,
            Self::Azure(_) => Scheme::Az,
        }
    }

    fn endpoint_urls(&self) -> Result<Vec<Url>, StoreError> {
        match self {
            Self::S3(cfg) => Ok(vec![cfg.endpoint_url()?]),
            Self::Gcs(cfg) => cfg.endpoint_urls(),
            Self::Azure(cfg) => Ok(vec![cfg.endpoint_url()?]),
        }
    }
}

/// Parsed bucket, combined key prefix, and resolved store configuration for a
/// Sink object-storage URL (`s3://`, `gs://`, `az://`).
#[derive(Clone, Debug)]
struct ParsedSinkUrl {
    bucket: String,
    prefix: String,
    config: StoreConfig,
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

    #[cfg(test)]
    pub(crate) fn for_test_s3(
        endpoint: EndpointSettings,
        clock: Clock,
        blocking: BlockingThreads,
        cfg: s3::S3Config,
        waits: crate::waits::Waits,
    ) -> Self {
        Self {
            kind: ConfiguredKind::CheckpointStorage,
            endpoint,
            clock,
            blocking,
            config: StoreConfig::S3(cfg),
            waits,
            s3_part_size: S3_MULTIPART_THRESHOLD,
            azure_block_size: AZURE_BLOCK_THRESHOLD,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test_azure(
        endpoint: EndpointSettings,
        clock: Clock,
        blocking: BlockingThreads,
        cfg: azure::AzureConfig,
        waits: crate::waits::Waits,
    ) -> Self {
        Self {
            kind: ConfiguredKind::CheckpointStorage,
            endpoint,
            clock,
            blocking,
            config: StoreConfig::Azure(cfg),
            waits,
            s3_part_size: S3_MULTIPART_THRESHOLD,
            azure_block_size: AZURE_BLOCK_THRESHOLD,
        }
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
            StoreConfig::S3(cfg) => {
                let url = cfg.object_url(object, None)?;
                let (headers, bytes) = self
                    .send_with_retry(
                        || cfg.sign(Method::GET, &url, &[], Bytes::new(), self.clock.wall()),
                        |status, body, _| s3::translate_error(status, body),
                    )
                    .await?;
                let etag = headers
                    .get(hyper::header::ETAG)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                Ok(GetResponse {
                    bytes,
                    version: ObjectVersion {
                        etag,
                        generation: None,
                    },
                })
            }
            StoreConfig::Gcs(cfg) => {
                let url = cfg.download_url(object)?;
                let token = self.gcs_token(cfg).await?;
                let (headers, bytes) = self
                    .send_with_retry(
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
                    .await?;
                let header_gen = headers
                    .get("x-goog-generation")
                    .and_then(|v| v.to_str().ok())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let header_etag = headers
                    .get(hyper::header::ETAG)
                    .and_then(|v| v.to_str().ok())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let version = if header_gen.is_some() {
                    ObjectVersion {
                        etag: header_etag,
                        generation: header_gen,
                    }
                } else {
                    // Fallback for emulators (such as fake-gcs-server) that omit
                    // `x-goog-generation` on `?alt=media` downloads.
                    let meta_url = cfg.metadata_url(object)?;
                    let (_, meta_body) = self
                        .send_with_retry(
                            || {
                                gcs::GcsConfig::request_with_token(
                                    Method::GET,
                                    &meta_url,
                                    None,
                                    token.as_ref(),
                                    Bytes::new(),
                                )
                            },
                            |status, body, _| gcs::translate_error(status, body),
                        )
                        .await?;
                    let mut parsed = gcs::parse_metadata_json(&meta_body);
                    if parsed.etag.is_none() {
                        parsed.etag = header_etag;
                    }
                    parsed
                };
                Ok(GetResponse { bytes, version })
            }
            StoreConfig::Azure(cfg) => {
                let url = cfg.blob_url(object, &[])?;
                let (headers, bytes) = self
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
                let etag = headers
                    .get(hyper::header::ETAG)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                Ok(GetResponse {
                    bytes,
                    version: ObjectVersion {
                        etag,
                        generation: None,
                    },
                })
            }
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

    async fn gcs_token(&self, cfg: &gcs::GcsConfig) -> Result<Option<SecretString>, StoreError> {
        match &cfg.auth {
            gcs::GcsAuth::None => Ok(None),
            gcs::GcsAuth::Bearer(token) => Ok(Some(token.clone())),
            gcs::GcsAuth::ServiceAccount(sa) => {
                let now = self.clock.wall();
                let token = sa
                    .bearer_token(now, || async {
                        let (_, body) = self
                            .send_with_retry_limit(
                                MAX_TOKEN_RESPONSE_BYTES,
                                || sa.token_request(self.clock.wall()),
                                |status, body, _| gcs::translate_token_error(status, body),
                            )
                            .await?;
                        Ok(body)
                    })
                    .await?;
                Ok(Some(token))
            }
        }
    }

    async fn upload_s3(
        &self,
        cfg: &s3::S3Config,
        object: &ObjectLocation,
        bytes: Bytes,
        condition: &PutCondition,
    ) -> Result<(), StoreError> {
        let cond_header = s3::condition_header(condition)?;
        if bytes.len() <= self.s3_part_size {
            let url = cfg.object_url(object, None)?;
            let mut headers = vec![("content-type", "application/octet-stream")];
            if let Some(cond) = cond_header {
                headers.push(cond);
            }
            self.send_with_retry(
                || {
                    cfg.sign(
                        Method::PUT,
                        &url,
                        &headers,
                        bytes.clone(),
                        self.clock.wall(),
                    )
                },
                |status, body, _| s3::translate_error(status, body),
            )
            .await?;
            return Ok(());
        }

        // Multipart upload: Initiate -> UploadPart* -> Complete, Abort on any error.
        let init_url = cfg.object_url(object, Some("uploads="))?;
        let (_, init_body) = self
            .send_with_retry(
                || {
                    cfg.sign(
                        Method::POST,
                        &init_url,
                        &[("content-type", "application/octet-stream")],
                        Bytes::new(),
                        self.clock.wall(),
                    )
                },
                |status, body, _| s3::translate_error(status, body),
            )
            .await?;
        let init_text = String::from_utf8_lossy(&init_body);
        let upload_id =
            s3::xml_tag(&init_text, "UploadId").ok_or_else(|| StoreError::Unrecognized {
                store: StoreKind::S3,
                status: 200,
                code: Some("MissingUploadId".to_owned()),
            })?;

        let result = self
            .upload_s3_parts(cfg, object, &upload_id, &bytes, cond_header)
            .await;
        if result.is_err() {
            // Best-effort abort so no partial multipart upload remains.
            let abort_query = format!("uploadId={}", url::encode_component(&upload_id));
            if let Ok(abort_url) = cfg.object_url(object, Some(&abort_query)) {
                let _ = self
                    .send_once(
                        MAX_RESPONSE_BYTES,
                        || {
                            cfg.sign(
                                Method::DELETE,
                                &abort_url,
                                &[],
                                Bytes::new(),
                                self.clock.wall(),
                            )
                        },
                        |status, body, _| s3::translate_error(status, body),
                    )
                    .await;
            }
        }
        result
    }

    async fn upload_s3_parts(
        &self,
        cfg: &s3::S3Config,
        object: &ObjectLocation,
        upload_id: &str,
        bytes: &Bytes,
        cond_header: Option<(&'static str, &str)>,
    ) -> Result<(), StoreError> {
        let mut parts = Vec::new();
        let encoded_id = url::encode_component(upload_id);
        for (idx, chunk) in bytes.chunks(self.s3_part_size).enumerate() {
            let part_number = u32::try_from(idx + 1).map_err(|_| {
                StoreError::InvalidConfig("object exceeds S3 part count limit".to_owned())
            })?;
            let query = format!("partNumber={part_number}&uploadId={encoded_id}");
            let part_url = cfg.object_url(object, Some(&query))?;
            let part_bytes = bytes.slice_ref(chunk);
            let (headers, _) = self
                .send_with_retry(
                    || {
                        cfg.sign(
                            Method::PUT,
                            &part_url,
                            &[],
                            part_bytes.clone(),
                            self.clock.wall(),
                        )
                    },
                    |status, body, _| s3::translate_error(status, body),
                )
                .await?;
            let etag = headers
                .get(hyper::header::ETAG)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| StoreError::Unrecognized {
                    store: StoreKind::S3,
                    status: 200,
                    code: Some("MissingETag".to_owned()),
                })?
                .to_owned();
            parts.push((part_number, etag));
        }

        let complete_query = format!("uploadId={encoded_id}");
        let complete_url = cfg.object_url(object, Some(&complete_query))?;
        let body = s3::complete_multipart_xml(&parts);
        let mut complete_headers = vec![("content-type", "application/xml")];
        if let Some(cond) = cond_header {
            complete_headers.push(cond);
        }
        self.send_with_retry(
            || {
                cfg.sign(
                    Method::POST,
                    &complete_url,
                    &complete_headers,
                    body.clone(),
                    self.clock.wall(),
                )
            },
            |status, body, _| s3::translate_error(status, body),
        )
        .await?;
        Ok(())
    }

    async fn upload_gcs(
        &self,
        cfg: &gcs::GcsConfig,
        object: &ObjectLocation,
        bytes: Bytes,
        condition: &PutCondition,
    ) -> Result<(), StoreError> {
        let url = cfg.upload_url(object, condition)?;
        let token = self.gcs_token(cfg).await?;
        self.send_with_retry(
            || {
                gcs::GcsConfig::request_with_token(
                    Method::POST,
                    &url,
                    Some("application/octet-stream"),
                    token.as_ref(),
                    bytes.clone(),
                )
            },
            |status, body, _| gcs::translate_error(status, body),
        )
        .await?;
        Ok(())
    }

    async fn upload_azure(
        &self,
        cfg: &azure::AzureConfig,
        object: &ObjectLocation,
        bytes: Bytes,
        condition: &PutCondition,
    ) -> Result<(), StoreError> {
        let cond_header = azure::condition_header(condition)?;
        if bytes.len() <= self.azure_block_size {
            let url = cfg.blob_url(object, &[])?;
            let mut headers = vec![
                ("x-ms-blob-type", "BlockBlob"),
                ("content-type", "application/octet-stream"),
            ];
            if let Some(cond) = cond_header {
                headers.push(cond);
            }
            self.send_with_retry(
                || {
                    cfg.signed_request(
                        &Method::PUT,
                        &url,
                        &headers,
                        bytes.clone(),
                        self.clock.wall(),
                    )
                },
                azure::translate_error,
            )
            .await?;
            return Ok(());
        }

        // Stage blocks then commit with PutBlockList (uncommitted blocks are never visible).
        let mut block_ids = Vec::new();
        for (idx, chunk) in bytes.chunks(self.azure_block_size).enumerate() {
            let block_id = data_encoding::BASE64.encode(format!("blk-{idx:08}").as_bytes());
            let block_url = cfg.blob_url(object, &[("comp", "block"), ("blockid", &block_id)])?;
            let block_bytes = bytes.slice_ref(chunk);
            self.send_with_retry(
                || {
                    cfg.signed_request(
                        &Method::PUT,
                        &block_url,
                        &[],
                        block_bytes.clone(),
                        self.clock.wall(),
                    )
                },
                azure::translate_error,
            )
            .await?;
            block_ids.push(block_id);
        }
        let list_url = cfg.blob_url(object, &[("comp", "blocklist")])?;
        let list_body = azure::block_list_xml(&block_ids);
        let mut list_headers = vec![("content-type", "application/xml")];
        if let Some(cond) = cond_header {
            list_headers.push(cond);
        }
        self.send_with_retry(
            || {
                cfg.signed_request(
                    &Method::PUT,
                    &list_url,
                    &list_headers,
                    list_body.clone(),
                    self.clock.wall(),
                )
            },
            azure::translate_error,
        )
        .await?;
        Ok(())
    }

    async fn send_with_retry<F, T>(
        &self,
        build: F,
        translate: T,
    ) -> Result<(hyper::HeaderMap, Bytes), StoreError>
    where
        F: FnMut() -> Result<Request<Bytes>, StoreError>,
        T: Fn(u16, &str, Option<&str>) -> StoreError,
    {
        self.send_with_retry_limit(MAX_RESPONSE_BYTES, build, translate)
            .await
    }

    /// Shared retry loop honoring `Retry-After` (ADR 0118) and exponential backoff.
    async fn send_with_retry_limit<F, T>(
        &self,
        max_bytes: usize,
        mut build: F,
        translate: T,
    ) -> Result<(hyper::HeaderMap, Bytes), StoreError>
    where
        F: FnMut() -> Result<Request<Bytes>, StoreError>,
        T: Fn(u16, &str, Option<&str>) -> StoreError,
    {
        for attempt in 0..MAX_ATTEMPTS {
            match self.send_once(max_bytes, &mut build, &translate).await {
                Ok(ok) => return Ok(ok),
                Err(boxed) => {
                    let (error, retry_after_wait) = *boxed;
                    if !error.is_retryable() || attempt + 1 >= MAX_ATTEMPTS {
                        return Err(error);
                    }
                    let backoff = retry_after_wait
                        .unwrap_or_else(|| {
                            self.waits
                                .checkpoint_base_backoff
                                .saturating_mul(1_u32 << attempt)
                        })
                        .min(self.waits.checkpoint_max_backoff);
                    self.clock.sleep(backoff).await;
                }
            }
        }
        unreachable!("invariant: loop returns on final attempt")
    }

    async fn send_once<F, T>(
        &self,
        max_bytes: usize,
        build: F,
        translate: T,
    ) -> Result<(hyper::HeaderMap, Bytes), Box<(StoreError, Option<Duration>)>>
    where
        F: FnOnce() -> Result<Request<Bytes>, StoreError>,
        T: Fn(u16, &str, Option<&str>) -> StoreError,
    {
        let request = build().map_err(|e| Box::new((e, None)))?;
        let sent = tokio::time::timeout(
            self.waits.checkpoint_request_timeout,
            self.endpoint.send_whole(self.kind, request, max_bytes),
        )
        .await
        .map_err(|_| Box::new((StoreError::Network("request timed out".to_owned()), None)))?
        .map_err(|failure| Box::new((map_whole_failure(failure, max_bytes), None)))?;

        let status = sent.status().as_u16();
        let headers = sent.headers().clone();
        let wait = retry_after::wait_of(&headers, self.clock.wall());
        let body = sent.into_body();

        if (200..300).contains(&status) {
            Ok((headers, body))
        } else {
            let text = String::from_utf8_lossy(&body);
            let header_code = headers.get("x-ms-error-code").and_then(|v| v.to_str().ok());
            let translated = translate(status, &text, header_code);
            if let StoreError::Unrecognized {
                store,
                status,
                ref code,
            } = translated
            {
                tracing::warn!(
                    store = store.as_str(),
                    status,
                    code = code.as_deref(),
                    "object store returned an unrecognized HTTP error response"
                );
            }
            Err(Box::new((translated, wait)))
        }
    }
}

fn map_whole_failure(failure: WholeFailure, max_bytes: usize) -> StoreError {
    match failure {
        WholeFailure::Refused(refused) => StoreError::Refused(refused),
        WholeFailure::CertificateInvalid(invalid) => StoreError::CertificateInvalid(invalid),
        WholeFailure::ClientCertificate(err) => StoreError::ClientCertificate(err),
        WholeFailure::Network => StoreError::Network("endpoint did not answer".to_owned()),
        WholeFailure::TooLong { .. } => StoreError::Network(format!(
            "object-storage response exceeded {max_bytes} bytes"
        )),
    }
}

fn parse_sink_url(
    scheme: Scheme,
    destination: &str,
    target_prefix: Option<&str>,
) -> Result<ParsedSinkUrl, StoreError> {
    let url = Url::parse(destination.trim())
        .map_err(|err| StoreError::InvalidConfig(format!("invalid object-storage URL: {err}")))?;
    if Scheme::from_scheme_str(url.scheme()) != Some(scheme) {
        return Err(StoreError::InvalidConfig(format!(
            "expected `{}://` URL, got `{}://`",
            scheme.as_str(),
            url.scheme()
        )));
    }
    let bucket = url
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| StoreError::InvalidConfig("missing bucket/container".to_owned()))?
        .to_owned();
    let url_prefix = url.path().trim_matches('/').to_owned();
    let prefix = match (
        url_prefix.is_empty(),
        target_prefix.map(|p| p.trim_matches('/')),
    ) {
        (true, Some(t)) if !t.is_empty() => t.to_owned(),
        (false, Some(t)) if !t.is_empty() => format!("{url_prefix}/{t}"),
        (false, _) => url_prefix,
        (true, _) => String::new(),
    };
    let params: BTreeMap<String, String> = url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();

    let config = match scheme {
        Scheme::S3 => StoreConfig::S3(parse_s3_sink_config(&url, &params)?),
        Scheme::Gs => StoreConfig::Gcs(parse_gcs_sink_config(&params)?),
        Scheme::Az => StoreConfig::Azure(parse_azure_sink_config(&url, &params)?),
    };
    Ok(ParsedSinkUrl {
        bucket,
        prefix,
        config,
    })
}

fn parse_s3_sink_config(
    url: &Url,
    params: &BTreeMap<String, String>,
) -> Result<s3::S3Config, StoreError> {
    let endpoint = params.get("endpoint").filter(|s| !s.is_empty()).cloned();
    let region = params
        .get("region")
        .filter(|s| !s.is_empty())
        .map_or_else(|| DEFAULT_S3_REGION.to_owned(), Clone::clone);
    let skip_signature = params
        .get("skip_signature")
        .is_some_and(|v| v == "true" || v == "1");
    let credentials = if skip_signature {
        None
    } else {
        let access_key = params
            .get("access_key_id")
            .cloned()
            .or_else(|| (!url.username().is_empty()).then(|| url::percent_decode(url.username())));
        let secret_key = params
            .get("secret_access_key")
            .cloned()
            .or_else(|| url.password().map(url::percent_decode));
        let session_token = params
            .get("session_token")
            .filter(|s| !s.is_empty())
            .cloned()
            .map(SecretString::from);
        match (access_key, secret_key) {
            (Some(id), Some(secret)) => Some(AwsCredentials {
                access_key_id: id,
                secret_access_key: SecretString::from(secret),
                session_token,
            }),
            (None, None) => {
                if session_token.is_some() {
                    return Err(StoreError::InvalidConfig(
                        "S3 `session_token` requires `access_key_id` and `secret_access_key`"
                            .to_owned(),
                    ));
                }
                None
            }
            _ => {
                return Err(StoreError::InvalidConfig(
                    "S3 `access_key_id` and `secret_access_key` must both be set".to_owned(),
                ));
            }
        }
    };
    Ok(s3::S3Config {
        endpoint,
        region,
        credentials,
    })
}

fn parse_gcs_sink_config(params: &BTreeMap<String, String>) -> Result<gcs::GcsConfig, StoreError> {
    let endpoint = params.get("endpoint").filter(|s| !s.is_empty()).cloned();
    let auth = if let Some(key_json) = params.get("service_account_key").filter(|s| !s.is_empty()) {
        gcs::GcsAuth::ServiceAccount(gcs::ServiceAccountAuth::parse(key_json)?)
    } else if let Some(token) = params.get("access_token").filter(|s| !s.is_empty()) {
        gcs::GcsAuth::Bearer(SecretString::from(token.clone()))
    } else {
        gcs::GcsAuth::None
    };
    Ok(gcs::GcsConfig { endpoint, auth })
}

fn parse_azure_sink_config(
    url: &Url,
    params: &BTreeMap<String, String>,
) -> Result<azure::AzureConfig, StoreError> {
    let use_emulator = params
        .get("use_emulator")
        .is_some_and(|v| v == "true" || v == "1");
    let endpoint = params
        .get("endpoint")
        .filter(|s| !s.is_empty())
        .cloned()
        .or_else(|| use_emulator.then(|| azure::AZURITE_DEFAULT_ENDPOINT.to_owned()));
    let account = params
        .get("account")
        .filter(|s| !s.is_empty())
        .cloned()
        .or_else(|| (!url.username().is_empty()).then(|| url::percent_decode(url.username())))
        .or_else(|| use_emulator.then(|| azure::AZURITE_DEFAULT_ACCOUNT.to_owned()));
    let access_key = params
        .get("access_key")
        .filter(|s| !s.is_empty())
        .cloned()
        .or_else(|| url.password().map(url::percent_decode))
        .or_else(|| {
            (use_emulator && !params.contains_key("sas_token"))
                .then(|| azure::AZURITE_DEFAULT_KEY.to_owned())
        });
    let sas_token = params
        .get("sas_token")
        .filter(|s| !s.is_empty())
        .cloned()
        .map(SecretString::from);
    let auth = match (access_key, sas_token) {
        (Some(key), _) => {
            let acct = account.clone().ok_or_else(|| {
                StoreError::InvalidConfig(
                    "Azure `access_key` requires `account` to be set".to_owned(),
                )
            })?;
            Some(azure::AzureAuth::SharedKey {
                account: acct,
                key: SecretString::from(key),
            })
        }
        (None, Some(sas)) => Some(azure::AzureAuth::SasToken(sas)),
        (None, None) => None,
    };
    Ok(azure::AzureConfig {
        endpoint,
        account,
        auth,
    })
}

async fn resolve_secret_setting(
    setting: &'static Setting,
    settings: &Resolved,
    secrets: &RunSecrets,
    run_id: Option<&RunId>,
) -> Result<Option<SecretString>, StoreError> {
    let Some(reference) = settings.get::<Option<SecretReference>>(setting) else {
        return Ok(None);
    };
    let layer = settings.effective(setting).map(|e| e.layer);
    let purpose = Purpose {
        placeholder: setting.name,
        domain: None,
        domains: &[],
        layer,
        run_id,
    };
    let value = secrets
        .resolve(&reference, &purpose)
        .await
        .map_err(|error| StoreError::CredentialUnavailable {
            setting: setting.name,
            reason: error.to_string(),
        })?;
    Ok(Some(value))
}

async fn resolve_checkpoint_config(
    scheme: Scheme,
    settings: &Resolved,
    secrets: &RunSecrets,
    run_id: Option<&RunId>,
) -> Result<StoreConfig, StoreError> {
    match scheme {
        Scheme::S3 => resolve_s3_config(settings, secrets, run_id)
            .await
            .map(StoreConfig::S3),
        Scheme::Gs => resolve_gcs_config(settings, secrets, run_id)
            .await
            .map(StoreConfig::Gcs),
        Scheme::Az => resolve_azure_config(settings, secrets, run_id)
            .await
            .map(StoreConfig::Azure),
    }
}

async fn resolve_s3_config(
    settings: &Resolved,
    secrets: &RunSecrets,
    run_id: Option<&RunId>,
) -> Result<s3::S3Config, StoreError> {
    let endpoint = settings
        .get::<Option<&str>>(&CHECKPOINT_OBJECT_STORAGE_S3_ENDPOINT)
        .map(str::to_owned);
    let region = settings
        .get::<Option<&str>>(&CHECKPOINT_OBJECT_STORAGE_S3_REGION)
        .unwrap_or(DEFAULT_S3_REGION)
        .to_owned();
    let access_key = resolve_secret_setting(
        &CHECKPOINT_OBJECT_STORAGE_S3_ACCESS_KEY_ID,
        settings,
        secrets,
        run_id,
    )
    .await?;
    let secret_key = resolve_secret_setting(
        &CHECKPOINT_OBJECT_STORAGE_S3_SECRET_ACCESS_KEY,
        settings,
        secrets,
        run_id,
    )
    .await?;
    let session_token = resolve_secret_setting(
        &CHECKPOINT_OBJECT_STORAGE_S3_SESSION_TOKEN,
        settings,
        secrets,
        run_id,
    )
    .await?;
    let credentials = match (access_key, secret_key) {
        (Some(id), Some(secret)) => Some(AwsCredentials {
            access_key_id: id.expose_secret().to_owned(),
            secret_access_key: secret,
            session_token,
        }),
        (None, None) => {
            if session_token.is_some() {
                return Err(StoreError::InvalidConfig(
                    "`checkpoint.object_storage.s3.session_token` requires `access_key_id` and `secret_access_key`".to_owned(),
                ));
            }
            None
        }
        _ => {
            return Err(StoreError::InvalidConfig(
                "`checkpoint.object_storage.s3.access_key_id` and `secret_access_key` must both be set".to_owned(),
            ));
        }
    };
    Ok(s3::S3Config {
        endpoint,
        region,
        credentials,
    })
}

async fn resolve_gcs_config(
    settings: &Resolved,
    secrets: &RunSecrets,
    run_id: Option<&RunId>,
) -> Result<gcs::GcsConfig, StoreError> {
    let endpoint = settings
        .get::<Option<&str>>(&CHECKPOINT_OBJECT_STORAGE_GS_ENDPOINT)
        .map(str::to_owned);
    let access_token = resolve_secret_setting(
        &CHECKPOINT_OBJECT_STORAGE_GS_ACCESS_TOKEN,
        settings,
        secrets,
        run_id,
    )
    .await?;
    let auth = match access_token {
        Some(token) => gcs::GcsAuth::Bearer(token),
        None => gcs::GcsAuth::None,
    };
    Ok(gcs::GcsConfig { endpoint, auth })
}

async fn resolve_azure_config(
    settings: &Resolved,
    secrets: &RunSecrets,
    run_id: Option<&RunId>,
) -> Result<azure::AzureConfig, StoreError> {
    let endpoint = settings
        .get::<Option<&str>>(&CHECKPOINT_OBJECT_STORAGE_AZ_ENDPOINT)
        .map(str::to_owned);
    let account = settings
        .get::<Option<&str>>(&CHECKPOINT_OBJECT_STORAGE_AZ_ACCOUNT)
        .map(str::to_owned);
    let account_key = resolve_secret_setting(
        &CHECKPOINT_OBJECT_STORAGE_AZ_ACCOUNT_KEY,
        settings,
        secrets,
        run_id,
    )
    .await?;
    let sas_token = resolve_secret_setting(
        &CHECKPOINT_OBJECT_STORAGE_AZ_SAS_TOKEN,
        settings,
        secrets,
        run_id,
    )
    .await?;
    let auth = match (account_key, sas_token) {
        (Some(key), _) => {
            let acct = account.clone().ok_or_else(|| {
                StoreError::InvalidConfig(
                    "`checkpoint.object_storage.az.account_key` requires `checkpoint.object_storage.az.account`".to_owned(),
                )
            })?;
            Some(azure::AzureAuth::SharedKey { account: acct, key })
        }
        (None, Some(sas)) => Some(azure::AzureAuth::SasToken(sas)),
        (None, None) => None,
    };
    Ok(azure::AzureConfig {
        endpoint,
        account,
        auth,
    })
}
