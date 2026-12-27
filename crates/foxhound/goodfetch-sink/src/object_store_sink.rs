//! Object-store Files-mode destination over `object_store` (ADRs 0026 and 0127;
//! issues 1152 and 1156): serves `s3`, `gcs` and `azure_blob` Sinks.
//!
//! Each part is uploaded in one atomic PUT so an interrupted write is never
//! visible as a part. When the store supports conditional writes (`If-None-Match`
//! / `If-Match` on `_goodfetch_fence.json`), the destination proves
//! [`GuaranteeClass::Fenced`] and fences out zombie copies with an older
//! `run_epoch`; otherwise it proves [`GuaranteeClass::Keyed`].

use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use futures_util::TryStreamExt as _;
use object_store::aws::AmazonS3Builder;
use object_store::azure::MicrosoftAzureBuilder;
use object_store::gcp::GoogleCloudStorageBuilder;
use object_store::path::Path as ObjectPath;
use object_store::{
    ClientOptions, ObjectStore, ObjectStoreExt as _, PutMode, PutPayload, UpdateVersion,
};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::contract::{Failure, FailureKind, GuaranteeClass, RunCopy};
use crate::files::{FileDestination, FileProbe, PutOutcome, relative_run_root};

/// Supported object-store backends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectStoreBackend {
    /// AWS S3 or S3-compatible (`RustFS`, `LocalStack`, R2, etc.).
    S3,
    /// Google Cloud Storage (or fake-gcs-server).
    Gcs,
    /// Azure Blob Storage (or Azurite).
    AzureBlob,
}

/// Errors from [`ObjectStoreDestination`] before translation.
#[derive(Debug, thiserror::Error)]
pub enum ObjectStoreError {
    /// Destination URL could not be parsed or is missing required parameters.
    #[error("invalid object-store destination: {0}")]
    InvalidDestination(String),
    /// Error returned by the `object_store` client.
    #[error("{0}")]
    Store(#[from] object_store::Error),
    /// Fence metadata could not be serialized or parsed.
    #[error("fence object JSON error: {0}")]
    FenceJson(String),
    /// No active Tokio runtime available when called synchronously.
    #[error("object-store Sink requires an active Tokio runtime")]
    NoRuntime,
}

const FENCE_NAME: &str = "_goodfetch_fence.json";

#[derive(Serialize, Deserialize)]
struct FenceRecord {
    run_epoch: u64,
}

/// An object-store [`FileDestination`] backed by `object_store::ObjectStore`.
pub struct ObjectStoreDestination {
    store: Arc<dyn ObjectStore>,
    prefix: String,
    sink_name: String,
    fence_supported: Option<bool>,
}

impl std::fmt::Debug for ObjectStoreDestination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObjectStoreDestination")
            .field("sink_name", &self.sink_name)
            .field("prefix", &self.prefix)
            .field("fence_supported", &self.fence_supported)
            .finish_non_exhaustive()
    }
}

impl ObjectStoreDestination {
    /// Builds an [`ObjectStoreDestination`] from a configured URL and backend.
    ///
    /// Supported URL shapes:
    /// - S3: `s3://[access_key:secret_key@]bucket[/prefix][?endpoint=http://...&region=us-east-1&allow_http=true]`
    /// - GCS: `gs://bucket[/prefix][?endpoint=http://...&allow_http=true&service_account_key=...]`
    /// - Azure: `az://[account:key@]container[/prefix][?endpoint=http://...&allow_http=true&use_emulator=true]`
    ///
    /// # Errors
    ///
    /// [`ObjectStoreError::InvalidDestination`] or [`ObjectStoreError::Store`]
    /// if the URL or client configuration is invalid.
    pub fn from_url(
        backend: ObjectStoreBackend,
        sink_name: impl Into<String>,
        destination: &str,
        target_prefix: Option<&str>,
    ) -> Result<Self, ObjectStoreError> {
        let url = Url::parse(destination)
            .map_err(|err| ObjectStoreError::InvalidDestination(err.to_string()))?;
        let bucket = url
            .host_str()
            .filter(|h| !h.is_empty())
            .ok_or_else(|| ObjectStoreError::InvalidDestination("missing bucket/container".into()))?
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
        let allow_http = params
            .get("allow_http")
            .is_some_and(|v| v == "true" || v == "1")
            || params
                .get("endpoint")
                .is_some_and(|e| e.starts_with("http://"));
        let client_options = ClientOptions::new().with_allow_http(allow_http);

        let store = match backend {
            ObjectStoreBackend::S3 => {
                build_s3_store(&bucket, &url, &params, client_options, allow_http)?
            }
            ObjectStoreBackend::Gcs => {
                build_gcs_store(&bucket, &params, client_options, allow_http)?
            }
            ObjectStoreBackend::AzureBlob => {
                build_azure_store(&bucket, &url, &params, client_options, allow_http)?
            }
        };

        Ok(Self::from_store(store, sink_name, prefix))
    }

    /// Returns the combined prefix (URL path + target) used for part keys and
    /// fence probes.
    #[must_use]
    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    /// Creates an [`ObjectStoreDestination`] directly from an existing
    /// [`ObjectStore`] instance.
    #[must_use]
    pub fn from_store(
        store: Arc<dyn ObjectStore>,
        sink_name: impl Into<String>,
        prefix: impl Into<String>,
    ) -> Self {
        Self {
            store,
            prefix: prefix.into().trim_matches('/').to_owned(),
            sink_name: sink_name.into(),
            fence_supported: None,
        }
    }

    /// Returns a clone of the underlying [`ObjectStore`].
    #[must_use]
    pub fn store(&self) -> Arc<dyn ObjectStore> {
        Arc::clone(&self.store)
    }

    fn run_prefix(&self, run: &RunCopy) -> ObjectPath {
        ObjectPath::from(relative_run_root(
            &self.prefix,
            &run.run_id,
            &self.sink_name,
        ))
    }

    async fn read_fence(
        &self,
        path: &ObjectPath,
    ) -> Result<Option<(u64, UpdateVersion)>, ObjectStoreError> {
        match self.store.get(path).await {
            Ok(result) => {
                let version = UpdateVersion {
                    e_tag: result.meta.e_tag.clone(),
                    version: result.meta.version.clone(),
                };
                let bytes = result.bytes().await?;
                let record: FenceRecord = serde_json::from_slice(&bytes)
                    .map_err(|err| ObjectStoreError::FenceJson(err.to_string()))?;
                Ok(Some((record.run_epoch, version)))
            }
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(err) => Err(ObjectStoreError::Store(err)),
        }
    }

    async fn ensure_fence(
        &mut self,
        root: &ObjectPath,
        run_epoch: u64,
    ) -> Result<(GuaranteeClass, Option<u64>), ObjectStoreError> {
        let path = root.clone().join(FENCE_NAME);
        let payload = serde_json::to_vec(&FenceRecord { run_epoch })
            .map(PutPayload::from)
            .map_err(|err| ObjectStoreError::FenceJson(err.to_string()))?;

        for _ in 0..3 {
            let mode = match self.read_fence(&path).await? {
                Some((epoch, _)) if epoch > run_epoch => {
                    self.fence_supported = Some(true);
                    return Ok((GuaranteeClass::Fenced, Some(epoch)));
                }
                Some((epoch, version)) => {
                    if epoch == run_epoch
                        && let Some(supported) = self.fence_supported
                    {
                        let class = if supported {
                            GuaranteeClass::Fenced
                        } else {
                            GuaranteeClass::Keyed
                        };
                        return Ok((class, None));
                    }
                    PutMode::Update(version)
                }
                None => PutMode::Create,
            };
            let creating = matches!(mode, PutMode::Create);
            match self
                .store
                .put_opts(&path, payload.clone(), mode.into())
                .await
            {
                Ok(_) => {
                    self.fence_supported = Some(true);
                    return Ok((GuaranteeClass::Fenced, None));
                }
                Err(object_store::Error::AlreadyExists { .. }) if creating => {}
                Err(object_store::Error::Precondition { .. }) => {}
                Err(
                    object_store::Error::NotImplemented { .. }
                    | object_store::Error::NotSupported { .. },
                ) => {
                    self.store.put(&path, payload).await?;
                    self.fence_supported = Some(false);
                    return Ok((GuaranteeClass::Keyed, None));
                }
                Err(err) => return Err(ObjectStoreError::Store(err)),
            }
        }

        if let Some((epoch, _)) = self.read_fence(&path).await?
            && epoch > run_epoch
        {
            self.fence_supported = Some(true);
            return Ok((GuaranteeClass::Fenced, Some(epoch)));
        }
        Err(ObjectStoreError::FenceJson(
            "fence update conflicted repeatedly".to_owned(),
        ))
    }

    async fn check_fence_before_put(&self, run: &RunCopy) -> Result<Option<u64>, ObjectStoreError> {
        if self.fence_supported != Some(true) {
            return Ok(None);
        }
        let path = self.run_prefix(run).join(FENCE_NAME);
        if let Some((epoch, _)) = self.read_fence(&path).await?
            && epoch > run.run_epoch
        {
            return Ok(Some(epoch));
        }
        Ok(None)
    }
}

impl FileDestination for ObjectStoreDestination {
    type Error = ObjectStoreError;

    fn probe(&mut self, run: &RunCopy) -> Result<FileProbe, Self::Error> {
        crate::contract::block_on_current(ObjectStoreError::NoRuntime, async {
            let root = self.run_prefix(run);
            let (class, superseded_by) = self.ensure_fence(&root, run.run_epoch).await?;
            let mut probe = FileProbe::new(class, superseded_by);
            if superseded_by.is_none() {
                let mut stream = self.store.list(Some(&root));
                while let Some(meta) = stream.try_next().await? {
                    probe.observe_key(root.as_ref(), run.run_epoch, meta.location.as_ref());
                }
            }
            Ok(probe)
        })
    }

    fn put_part_chunks(
        &mut self,
        key: &str,
        chunks: Vec<Bytes>,
        run: &RunCopy,
    ) -> Result<PutOutcome, Self::Error> {
        crate::contract::block_on_current(ObjectStoreError::NoRuntime, async {
            if let Some(newer) = self.check_fence_before_put(run).await? {
                return Ok(PutOutcome::Superseded { run_epoch: newer });
            }
            let path = ObjectPath::from(key);
            self.store.put(&path, PutPayload::from_iter(chunks)).await?;
            Ok(PutOutcome::Written)
        })
    }

    fn map_failure(&self, error: Self::Error) -> Failure {
        match error {
            ObjectStoreError::InvalidDestination(msg) | ObjectStoreError::FenceJson(msg) => {
                Failure::new(FailureKind::Permanent, msg)
            }
            ObjectStoreError::NoRuntime => Failure::new(
                FailureKind::Permanent,
                "object-store Sink requires an active Tokio runtime",
            ),
            ObjectStoreError::Store(err) => map_object_store_error(&err),
        }
    }
}

fn build_s3_store(
    bucket: &str,
    url: &Url,
    params: &BTreeMap<String, String>,
    client_options: ClientOptions,
    allow_http: bool,
) -> Result<Arc<dyn ObjectStore>, ObjectStoreError> {
    let mut builder = AmazonS3Builder::new()
        .with_bucket_name(bucket)
        .with_client_options(client_options)
        .with_allow_http(allow_http);
    let region = params.get("region").map_or("us-east-1", String::as_str);
    builder = builder.with_region(region);
    if let Some(endpoint) = params.get("endpoint") {
        builder = builder
            .with_endpoint(endpoint)
            .with_virtual_hosted_style_request(false);
    }
    let access_key = params
        .get("access_key_id")
        .cloned()
        .or_else(|| (!url.username().is_empty()).then(|| url.username().to_owned()));
    let secret_key = params
        .get("secret_access_key")
        .cloned()
        .or_else(|| url.password().map(str::to_owned));
    if let Some(key) = access_key {
        builder = builder.with_access_key_id(key);
    }
    if let Some(secret) = secret_key {
        builder = builder.with_secret_access_key(secret);
    }
    if params
        .get("skip_signature")
        .is_some_and(|v| v == "true" || v == "1")
    {
        builder = builder.with_skip_signature(true);
    }
    Ok(Arc::new(builder.build()?))
}

fn build_gcs_store(
    bucket: &str,
    params: &BTreeMap<String, String>,
    client_options: ClientOptions,
    allow_http: bool,
) -> Result<Arc<dyn ObjectStore>, ObjectStoreError> {
    let mut builder = GoogleCloudStorageBuilder::new()
        .with_bucket_name(bucket)
        .with_client_options(client_options);
    if let Some(endpoint) = params.get("endpoint") {
        builder = builder.with_base_url(endpoint);
    }
    if let Some(key_json) = params.get("service_account_key") {
        builder = builder.with_service_account_key(key_json);
    } else if allow_http {
        builder = builder
            .with_skip_signature(true)
            .with_bearer_token("anonymous");
    }
    Ok(Arc::new(builder.build()?))
}

fn build_azure_store(
    container: &str,
    url: &Url,
    params: &BTreeMap<String, String>,
    client_options: ClientOptions,
    allow_http: bool,
) -> Result<Arc<dyn ObjectStore>, ObjectStoreError> {
    let mut builder = MicrosoftAzureBuilder::new()
        .with_container_name(container)
        .with_client_options(client_options)
        .with_allow_http(allow_http);
    if params
        .get("use_emulator")
        .is_some_and(|v| v == "true" || v == "1")
    {
        builder = builder.with_use_emulator(true);
    }
    if let Some(endpoint) = params.get("endpoint") {
        builder = builder.with_endpoint(endpoint.clone());
    }
    let account = params
        .get("account")
        .cloned()
        .or_else(|| (!url.username().is_empty()).then(|| url.username().to_owned()));
    let key = params
        .get("access_key")
        .cloned()
        .or_else(|| url.password().map(str::to_owned));
    if let Some(account) = account {
        builder = builder.with_account(account);
    }
    if let Some(key) = key {
        builder = builder.with_access_key(key);
    }
    Ok(Arc::new(builder.build()?))
}

/// Translates `object_store::Error` into the driver's [`Failure`] (ADR 0127).
fn map_object_store_error(error: &object_store::Error) -> Failure {
    match error {
        object_store::Error::PermissionDenied { .. }
        | object_store::Error::Unauthenticated { .. } => {
            Failure::new(FailureKind::Auth, error.to_string())
        }
        object_store::Error::NotFound { .. } | object_store::Error::InvalidPath { .. } => {
            Failure::new(FailureKind::Permanent, error.to_string())
        }
        object_store::Error::Precondition { .. }
        | object_store::Error::AlreadyExists { .. }
        | object_store::Error::JoinError { .. } => {
            Failure::new(FailureKind::Transient, error.to_string())
        }
        other => {
            let text = other.to_string();
            if text.contains("429") || text.contains("Too Many Requests") {
                Failure::new(FailureKind::QuotaExhausted, text)
            } else if text.contains("410") && text.contains("Gone") {
                Failure::new(FailureKind::Gone, text)
            } else if text.contains("403") || text.contains("401") {
                Failure::new(FailureKind::Auth, text)
            } else if text.contains("500")
                || text.contains("502")
                || text.contains("503")
                || text.contains("504")
                || text.contains("408")
                || text.contains("timed out")
                || text.contains("connection")
            {
                Failure::new(FailureKind::Transient, text)
            } else {
                tracing::warn!(error = %text, "unrecognized object_store failure; treating as transient");
                Failure::new(FailureKind::Unrecognized, text)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use goodfetch_engine::clock::Clock;
    use object_store::memory::InMemory;

    use super::*;
    use crate::{Batch, Delivered, FilesConfig, FilesError, FilesSink, Primitives};

    fn store_with_part(prefix: &str, key: &str) -> (RunCopy, ObjectStoreDestination) {
        let run = RunCopy {
            run_id: "run".to_owned(),
            run_epoch: 2,
        };
        let mut store =
            ObjectStoreDestination::from_store(Arc::new(InMemory::new()), "sink", prefix);
        assert_eq!(
            store.put_part(key, b"part".to_vec(), &run).unwrap(),
            PutOutcome::Written
        );
        (run, store)
    }

    #[test]
    fn a_probe_recovers_parts_under_an_encoded_object_store_prefix() {
        let runtime = goodfetch_runtime::current_thread().build().unwrap();
        let _entered = runtime.enter();
        let (run, mut store) =
            store_with_part("100%", "100%/run/sink/a/epoch-2/part-00003-id-r11-16.jsonl");

        let recovered = store.probe(&run).unwrap();

        assert_eq!(recovered.delivered, BTreeMap::from([("a".to_owned(), 16)]));
        assert_eq!(recovered.next_parts, BTreeMap::from([("a".to_owned(), 4)]));
    }

    #[test]
    fn a_part_without_a_successor_advances_neither_recovery_position() {
        let runtime = goodfetch_runtime::current_thread().build().unwrap();
        let _entered = runtime.enter();
        let (run, mut store) = store_with_part(
            "p",
            "p/run/sink/a/epoch-2/part-18446744073709551615-id-r1-4.jsonl",
        );

        let recovered = store.probe(&run).unwrap();

        assert!(recovered.delivered.is_empty());
        assert!(recovered.next_parts.is_empty());
    }

    #[test]
    fn exhausted_part_numbers_fail_before_publishing_or_acknowledging_a_record() {
        let runtime = goodfetch_runtime::current_thread().build().unwrap();
        let _entered = runtime.enter();
        let key = "p/run/sink/a/epoch-2/part-18446744073709551614-id-r1-4.jsonl";
        let (run, store) = store_with_part("p", key);
        let config = FilesConfig {
            max_records: 1,
            ..FilesConfig::default()
        };
        let mut sink = FilesSink::new("sink", "p", config, Clock::system(), store);
        assert_eq!(sink.probe(&run).unwrap().delivered["a"], 4);
        let record = Delivered::new(
            &run.run_id,
            "sink",
            "a",
            5,
            std::time::UNIX_EPOCH,
            serde_json::json!({"n": 5}),
        );
        let batch = Batch {
            run,
            dataset: "a".to_owned(),
            declared_schema: None,
            records: Arc::from([record]),
        };

        let error = sink.write(&batch).unwrap_err();

        assert!(matches!(error, FilesError::PartNumberExhausted));
        assert_eq!(sink.map_failure(error).kind(), FailureKind::Permanent);
        assert_eq!(sink.unacknowledged_from("a"), Some(5));
        assert_eq!(sink.published_records(), Some(0));
        let prefix = ObjectPath::from("p/run/sink/a");
        let parts = sink.destination().store().list(Some(&prefix));
        let parts = runtime.block_on(parts.try_collect::<Vec<_>>()).unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].location.as_ref(), key);
    }

    #[test]
    fn a_reopened_store_recovers_each_dataset_for_the_requested_epoch() {
        let runtime = goodfetch_runtime::current_thread().build().unwrap();
        let _entered = runtime.enter();
        let (run, mut first) =
            store_with_part("p", "p/run/sink/a/epoch-2/part-00003-id-r11-16.jsonl");
        for key in [
            "p/run/sink/a/epoch-2/part-00002-id-r6-10.jsonl",
            "p/run/sink/b/epoch-2/part-00001-id-r1-4.jsonl",
            "p/run/sink/b/epoch-1/part-00005-id-r40-50.jsonl",
        ] {
            assert_eq!(
                first.put_part(key, b"part".to_vec(), &run).unwrap(),
                PutOutcome::Written
            );
        }

        let mut reopened = ObjectStoreDestination::from_store(first.store(), "sink", "p");
        let recovered = reopened.probe(&run).unwrap();
        assert_eq!(recovered.class, GuaranteeClass::Fenced);
        assert_eq!(
            recovered.delivered,
            BTreeMap::from([("a".to_owned(), 16), ("b".to_owned(), 4)])
        );
        assert_eq!(
            recovered.next_parts,
            BTreeMap::from([("a".to_owned(), 4), ("b".to_owned(), 2)])
        );
    }

    fn fenced_store() -> (RunCopy, ObjectStoreDestination) {
        let (run, mut first) =
            store_with_part("p", "p/run/sink/a/epoch-2/part-00003-id-r11-16.jsonl");
        assert_eq!(first.probe(&run).unwrap().class, GuaranteeClass::Fenced);
        (run, first)
    }

    #[test]
    fn advancing_the_epoch_starts_without_delivered_records() {
        let runtime = goodfetch_runtime::current_thread().build().unwrap();
        let _entered = runtime.enter();
        let (mut run, mut store) = fenced_store();
        run.run_epoch = 3;

        let newer = store.probe(&run).unwrap();

        assert!(newer.delivered.is_empty() && newer.next_parts.is_empty());
    }

    fn superseded_store() -> (RunCopy, ObjectStoreDestination) {
        let (run, first) = fenced_store();
        let mut reopened = ObjectStoreDestination::from_store(first.store(), "sink", "p");
        let newer = RunCopy {
            run_epoch: 3,
            ..run.clone()
        };
        reopened.probe(&newer).unwrap();
        (run, first)
    }

    #[test]
    fn a_superseded_copy_cannot_publish_a_part() {
        let runtime = goodfetch_runtime::current_thread().build().unwrap();
        let _entered = runtime.enter();
        let (run, mut first) = superseded_store();

        let outcome = first.put_part("late", Vec::new(), &run).unwrap();

        assert_eq!(outcome, PutOutcome::Superseded { run_epoch: 3 });
        assert!(matches!(
            runtime.block_on(first.store().head(&ObjectPath::from("late"))),
            Err(object_store::Error::NotFound { .. })
        ));
    }

    #[test]
    fn a_superseded_copy_reports_the_new_epoch_without_recovery_positions() {
        let runtime = goodfetch_runtime::current_thread().build().unwrap();
        let _entered = runtime.enter();
        let (run, mut first) = superseded_store();

        let stale = first.probe(&run).unwrap();

        assert_eq!(stale.superseded_by, Some(3));
        assert!(stale.delivered.is_empty() && stale.next_parts.is_empty());
    }
}
