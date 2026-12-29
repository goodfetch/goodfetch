//! Object-store Files-mode destination over [`goodfetch_engine::object_storage`]
//! (ADRs 0017, 0026, 0043, and 0127; issues 1152, 1156, and 5215): serves `s3`,
//! `gcs`, and `azure_blob` Sinks.
//!
//! Every request goes through the engine's own `http_client` under
//! [`goodfetch_engine::egress::ConfiguredKind::Sink`], enforcing egress policy,
//! DNS-rebinding pinning, `network.resolve`, cached `tls.trusted_cas`,
//! `tls.client_certificates`, and Happy Eyeballs dialing. Each part is uploaded
//! atomically so an interrupted write is never visible as a part. When the store
//! supports conditional writes (`If-None-Match` / `If-Match` / `ifGenerationMatch`
//! on `_goodfetch_fence.json`), the destination proves [`GuaranteeClass::Fenced`]
//! and fences out zombie copies with an older `run_epoch`; otherwise it degrades
//! cleanly to [`GuaranteeClass::Keyed`].

use std::sync::Arc;

use bytes::Bytes;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::object_storage::{
    Driver as ObjectStorageDriver, ObjectLocation, ObjectVersion, PutCondition, Scheme, StoreError,
};
use goodfetch_engine::secrets::RunSecrets;
use goodfetch_engine::settings::{Layers, Resolved, resolve};
use goodfetch_engine::tasks::{BlockingPolicy, BlockingThreads, TaskOwner};
use goodfetch_protocol::catalog::Product;
use serde::{Deserialize, Serialize};

use crate::contract::{Failure, FailureKind, GuaranteeClass, RunCopy};
use crate::files::{FileDestination, FileProbe, PutOutcome, relative_run_root};

/// Supported object-store backends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectStoreBackend {
    /// AWS S3 or S3-compatible (`RustFS`, `LocalStack`, R2, etc.).
    S3,
    /// Google Cloud Storage (or `fake-gcs-server`).
    Gcs,
    /// Azure Blob Storage (or Azurite).
    AzureBlob,
}

impl ObjectStoreBackend {
    const fn scheme(self) -> Scheme {
        match self {
            Self::S3 => Scheme::S3,
            Self::Gcs => Scheme::Gs,
            Self::AzureBlob => Scheme::Az,
        }
    }
}

/// Errors from [`ObjectStoreDestination`] before translation.
#[derive(Debug, thiserror::Error)]
pub enum ObjectStoreError {
    /// Destination URL could not be parsed or is missing required parameters.
    #[error("invalid object-store destination: {0}")]
    InvalidDestination(String),
    /// Typed error returned by [`goodfetch_engine::object_storage`].
    #[error("{0}")]
    Store(#[from] StoreError),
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

/// An object-store [`FileDestination`] backed by [`goodfetch_engine::object_storage::Driver`].
pub struct ObjectStoreDestination {
    driver: Arc<ObjectStorageDriver>,
    bucket: String,
    prefix: String,
    sink_name: String,
    fence_supported: Option<bool>,
}

impl std::fmt::Debug for ObjectStoreDestination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObjectStoreDestination")
            .field("sink_name", &self.sink_name)
            .field("bucket", &self.bucket)
            .field("prefix", &self.prefix)
            .field("fence_supported", &self.fence_supported)
            .finish_non_exhaustive()
    }
}

impl ObjectStoreDestination {
    /// Opens an [`ObjectStoreDestination`] with full resolved Run/Machine
    /// settings, pre-loading `tls.trusted_cas` once and presenting
    /// `tls.client_certificates` when `secrets` are provided.
    ///
    /// # Errors
    ///
    /// [`ObjectStoreError::InvalidDestination`] if the URL or store
    /// configuration is invalid.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future cancels Trust pre-loading with no side effects.
    #[expect(
        clippy::too_many_arguments,
        reason = "Sink opener threads backend, URL parts, resolved settings, secrets, clock, and blocking pool"
    )]
    pub async fn open(
        backend: ObjectStoreBackend,
        sink_name: impl Into<String>,
        destination: &str,
        target_prefix: Option<&str>,
        settings: &Resolved,
        secrets: Option<&RunSecrets>,
        clock: Clock,
        blocking: BlockingThreads,
    ) -> Result<Self, ObjectStoreError> {
        let opened = ObjectStorageDriver::from_sink_url(
            backend.scheme(),
            destination,
            target_prefix,
            settings,
            secrets,
            clock,
            blocking,
        )
        .await
        .map_err(map_open_error)?;
        Ok(Self {
            driver: Arc::new(opened.driver),
            bucket: opened.bucket,
            prefix: opened.prefix,
            sink_name: sink_name.into(),
            fence_supported: None,
        })
    }

    /// Builds an [`ObjectStoreDestination`] from a configured URL and backend
    /// using default Foxhound settings (primarily for standalone callers and
    /// conformance tests; Run delivery uses [`Self::open`]).
    ///
    /// Supported URL shapes:
    /// - S3: `s3://[access_key:secret_key@]bucket[/prefix][?endpoint=http://...&region=us-east-1&allow_http=true]`
    /// - GCS: `gs://bucket[/prefix][?endpoint=http://...&allow_http=true&service_account_key=...&access_token=...]`
    /// - Azure: `az://[account:key@]container[/prefix][?endpoint=http://...&allow_http=true&use_emulator=true]`
    ///
    /// # Errors
    ///
    /// [`ObjectStoreError::InvalidDestination`] if the URL or client
    /// configuration is invalid.
    pub fn from_url(
        backend: ObjectStoreBackend,
        sink_name: impl Into<String>,
        destination: &str,
        target_prefix: Option<&str>,
    ) -> Result<Self, ObjectStoreError> {
        let settings = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound)
            .map_err(|err| ObjectStoreError::InvalidDestination(err.to_string()))?;
        let blocking = TaskOwner::root(BlockingPolicy::Inline).blocking_threads();
        let opened = ObjectStorageDriver::from_sink_url_sync(
            backend.scheme(),
            destination,
            target_prefix,
            &settings,
            None,
            Clock::system(),
            blocking,
        )
        .map_err(map_open_error)?;
        Ok(Self {
            driver: Arc::new(opened.driver),
            bucket: opened.bucket,
            prefix: opened.prefix,
            sink_name: sink_name.into(),
            fence_supported: None,
        })
    }

    /// Returns the bucket (S3/GCS) or container (Azure) name.
    #[must_use]
    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    /// Returns the combined prefix (URL path + target) used for part keys and
    /// fence probes.
    #[must_use]
    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    /// Returns a shared handle to the underlying engine [`ObjectStorageDriver`].
    #[must_use]
    pub fn driver(&self) -> Arc<ObjectStorageDriver> {
        Arc::clone(&self.driver)
    }

    /// Builds an [`ObjectLocation`] in this destination's bucket/container for `key`.
    #[must_use]
    pub fn object_location(&self, key: &str) -> ObjectLocation {
        ObjectLocation::new(self.driver.scheme(), &self.bucket, key)
    }

    fn run_prefix(&self, run: &RunCopy) -> String {
        relative_run_root(&self.prefix, &run.run_id, &self.sink_name)
    }

    fn fence_location(&self, root: &str) -> ObjectLocation {
        let key = if root.is_empty() {
            FENCE_NAME.to_owned()
        } else {
            format!("{root}/{FENCE_NAME}")
        };
        self.object_location(&key)
    }

    async fn read_fence(
        &self,
        location: &ObjectLocation,
    ) -> Result<Option<(u64, ObjectVersion)>, ObjectStoreError> {
        match self.driver.get_object(location).await {
            Ok(got) => {
                let record: FenceRecord = serde_json::from_slice(&got.bytes)
                    .map_err(|err| ObjectStoreError::FenceJson(err.to_string()))?;
                Ok(Some((record.run_epoch, got.version)))
            }
            Err(StoreError::NotFound { .. }) => Ok(None),
            Err(err) => Err(ObjectStoreError::Store(err)),
        }
    }

    async fn ensure_fence(
        &mut self,
        root: &str,
        run_epoch: u64,
    ) -> Result<(GuaranteeClass, Option<u64>), ObjectStoreError> {
        let location = self.fence_location(root);
        let payload = serde_json::to_vec(&FenceRecord { run_epoch })
            .map(Bytes::from)
            .map_err(|err| ObjectStoreError::FenceJson(err.to_string()))?;

        for _ in 0..3 {
            let condition = match self.read_fence(&location).await? {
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
                    PutCondition::Update(version)
                }
                None => PutCondition::Create,
            };
            match self
                .driver
                .put_bytes(&location, payload.clone(), condition)
                .await
            {
                Ok(()) => {
                    self.fence_supported = Some(true);
                    return Ok((GuaranteeClass::Fenced, None));
                }
                Err(StoreError::PreconditionFailed { .. }) => {}
                Err(StoreError::ConditionalUnsupported { .. }) => {
                    self.driver
                        .put_bytes(&location, payload, PutCondition::Overwrite)
                        .await?;
                    self.fence_supported = Some(false);
                    return Ok((GuaranteeClass::Keyed, None));
                }
                Err(err) => return Err(ObjectStoreError::Store(err)),
            }
        }

        if let Some((epoch, _)) = self.read_fence(&location).await?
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
        let location = self.fence_location(&self.run_prefix(run));
        if let Some((epoch, _)) = self.read_fence(&location).await?
            && epoch > run.run_epoch
        {
            return Ok(Some(epoch));
        }
        Ok(None)
    }
}

fn map_open_error(error: StoreError) -> ObjectStoreError {
    match error {
        StoreError::InvalidConfig(msg) => ObjectStoreError::InvalidDestination(msg),
        StoreError::InvalidLocation(err) => ObjectStoreError::InvalidDestination(err.to_string()),
        other => ObjectStoreError::Store(other),
    }
}

fn flatten_chunks(chunks: Vec<Bytes>) -> Bytes {
    if chunks.len() == 1 {
        return chunks.into_iter().next().expect("invariant: len == 1");
    }
    let total: usize = chunks.iter().map(Bytes::len).sum();
    let mut buf = Vec::with_capacity(total);
    for chunk in chunks {
        buf.extend_from_slice(&chunk);
    }
    Bytes::from(buf)
}

impl FileDestination for ObjectStoreDestination {
    type Error = ObjectStoreError;

    fn probe(&mut self, run: &RunCopy) -> Result<FileProbe, Self::Error> {
        crate::contract::block_on_current(ObjectStoreError::NoRuntime, async {
            let root = self.run_prefix(run);
            let (class, superseded_by) = self.ensure_fence(&root, run.run_epoch).await?;
            let mut probe = FileProbe::new(class, superseded_by);
            if superseded_by.is_none() {
                let list_prefix = if root.is_empty() {
                    String::new()
                } else {
                    format!("{root}/")
                };
                for key in self.driver.list_prefix(&self.bucket, &list_prefix).await? {
                    probe.observe_key(&root, run.run_epoch, &key);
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
            let location = self.object_location(key);
            let payload = flatten_chunks(chunks);
            self.driver
                .put_bytes(&location, payload, PutCondition::Overwrite)
                .await?;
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
            ObjectStoreError::Store(err) => map_store_error(err),
        }
    }
}

/// Translates typed [`StoreError`] into the driver's [`Failure`] with zero
/// substring matching (ADR 0127).
fn map_store_error(error: StoreError) -> Failure {
    match error {
        StoreError::InvalidCredentials { .. }
        | StoreError::AccessDenied { .. }
        | StoreError::CredentialUnavailable { .. } => {
            Failure::new(FailureKind::Auth, error.to_string())
        }
        StoreError::Refused(refused) => {
            let rule = refused.rule;
            Failure::new(FailureKind::Permanent, refused.to_string()).with_egress_rule(rule)
        }
        StoreError::CertificateInvalid(_)
        | StoreError::ClientCertificate(_)
        | StoreError::InvalidLocation(_)
        | StoreError::InvalidConfig(_)
        | StoreError::NotFound { .. }
        | StoreError::BucketNotFound { .. }
        | StoreError::LocalIo(_) => Failure::new(FailureKind::Permanent, error.to_string()),
        StoreError::Gone { .. } => Failure::new(FailureKind::Gone, error.to_string()),
        StoreError::Throttled { .. } => {
            Failure::new(FailureKind::QuotaExhausted, error.to_string())
        }
        StoreError::Transient { .. }
        | StoreError::Network(_)
        | StoreError::PreconditionFailed { .. }
        | StoreError::ConditionalUnsupported { .. } => {
            Failure::new(FailureKind::Transient, error.to_string())
        }
        StoreError::Unrecognized { .. } => {
            Failure::new(FailureKind::Unrecognized, error.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::{Read as _, Write as _};
    use std::net::{Ipv4Addr, TcpListener};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use goodfetch_engine::clock::Clock;

    use super::*;
    use crate::sync::Mutex;
    use crate::{Batch, Delivered, FilesConfig, FilesError, FilesSink, Primitives};

    #[derive(Default)]
    struct LoopbackState {
        objects: BTreeMap<String, (Vec<u8>, String)>,
        next_etag: u64,
        reject_conditional_501: bool,
    }

    /// Lightweight loopback S3 server exercising the real
    /// `goodfetch_engine::object_storage::Driver` over `http_client`.
    struct LoopbackS3 {
        endpoint: String,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl LoopbackS3 {
        #[expect(
            clippy::disallowed_types,
            reason = "unit test runs a loopback S3 HTTP stub outside the Simulation"
        )]
        #[expect(
            clippy::disallowed_methods,
            reason = "unit test runs a loopback S3 HTTP stub on a background thread"
        )]
        fn start(reject_conditional_501: bool) -> Self {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            listener.set_nonblocking(true).unwrap();
            let port = listener.local_addr().unwrap().port();
            let state = Arc::new(Mutex::new(LoopbackState {
                reject_conditional_501,
                ..LoopbackState::default()
            }));
            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = Arc::clone(&stop);
            let state_bg = Arc::clone(&state);

            let handle = std::thread::spawn(move || {
                while !stop_bg.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            handle_s3_connection(&mut stream, &state_bg);
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            });

            Self {
                endpoint: format!("http://127.0.0.1:{port}"),
                stop,
                handle: Some(handle),
            }
        }

        fn url(&self, prefix: &str) -> String {
            let encoded_prefix = prefix
                .split('/')
                .filter(|s| !s.is_empty())
                .map(encode_segment)
                .collect::<Vec<_>>()
                .join("/");
            if encoded_prefix.is_empty() {
                format!("s3://test-bucket?endpoint={}", self.endpoint)
            } else {
                format!(
                    "s3://test-bucket/{encoded_prefix}?endpoint={}",
                    self.endpoint
                )
            }
        }

        fn destination(&self, prefix: &str) -> ObjectStoreDestination {
            ObjectStoreDestination::from_url(
                ObjectStoreBackend::S3,
                "sink",
                &self.url(prefix),
                None,
            )
            .unwrap()
        }
    }

    impl Drop for LoopbackS3 {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn encode_segment(s: &str) -> String {
        use std::fmt::Write as _;
        let mut out = String::new();
        for b in s.bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                out.push(char::from(b));
            } else {
                let _ = write!(out, "%{b:02X}");
            }
        }
        out
    }

    fn xml_escape(s: &str) -> String {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    }

    #[expect(
        clippy::disallowed_types,
        reason = "loopback S3 test server connection handler"
    )]
    fn handle_s3_connection(stream: &mut std::net::TcpStream, state: &Mutex<LoopbackState>) {
        let mut raw = Vec::new();
        let mut buf = [0_u8; 8192];
        let header_end = loop {
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                }
            }
        };
        let header_text = String::from_utf8_lossy(&raw[..header_end]).into_owned();
        let mut lines = header_text.lines();
        let first_line = lines.next().unwrap_or_default().to_owned();
        let mut parts = first_line.split_whitespace();
        let method = parts.next().unwrap_or_default();
        let target = parts.next().unwrap_or_default();
        let mut headers = BTreeMap::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
            }
        }
        let content_len: usize = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mut body = raw[header_end..].to_vec();
        while body.len() < content_len {
            let to_read = (content_len - body.len()).min(buf.len());
            match stream.read(&mut buf[..to_read]) {
                Ok(0) | Err(_) => break,
                Ok(n) => body.extend_from_slice(&buf[..n]),
            }
        }
        body.truncate(content_len);

        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let trimmed = path.trim_start_matches('/');
        let (_bucket, key_encoded) = trimmed.split_once('/').unwrap_or((trimmed, ""));
        let key = crate::contract::percent_decode(key_encoded);

        let (status, extra_headers, resp_body) = match method {
            "GET" if query.contains("list-type=2") => {
                let prefix = query
                    .split('&')
                    .find_map(|p| p.strip_prefix("prefix="))
                    .map(crate::contract::percent_decode)
                    .unwrap_or_default();
                let mut xml = String::from("<ListBucketResult><IsTruncated>false</IsTruncated>");
                let guard = state.lock();
                for k in guard.objects.keys() {
                    if k.starts_with(&prefix) {
                        xml.push_str("<Contents><Key>");
                        xml.push_str(&xml_escape(k));
                        xml.push_str("</Key></Contents>");
                    }
                }
                xml.push_str("</ListBucketResult>");
                (
                    200_u16,
                    "Content-Type: application/xml\r\n".to_owned(),
                    xml.into_bytes(),
                )
            }
            "GET" => {
                let guard = state.lock();
                if let Some((data, etag)) = guard.objects.get(&key) {
                    (200, format!("ETag: {etag}\r\n"), data.clone())
                } else {
                    (
                        404,
                        "Content-Type: application/xml\r\n".to_owned(),
                        b"<Error><Code>NoSuchKey</Code></Error>".to_vec(),
                    )
                }
            }
            "PUT" => {
                let mut guard = state.lock();
                let if_none_match = headers.get("if-none-match").map(String::as_str);
                let if_match = headers.get("if-match").map(String::as_str);
                if (if_none_match.is_some() || if_match.is_some()) && guard.reject_conditional_501 {
                    (
                        501,
                        "Content-Type: application/xml\r\n".to_owned(),
                        b"<Error><Code>NotImplemented</Code></Error>".to_vec(),
                    )
                } else if if_none_match == Some("*") && guard.objects.contains_key(&key) {
                    (
                        412,
                        "Content-Type: application/xml\r\n".to_owned(),
                        b"<Error><Code>PreconditionFailed</Code></Error>".to_vec(),
                    )
                } else if let Some(expected) = if_match {
                    let current = guard.objects.get(&key).map(|(_, e)| e.as_str());
                    if current != Some(expected) {
                        (
                            412,
                            "Content-Type: application/xml\r\n".to_owned(),
                            b"<Error><Code>PreconditionFailed</Code></Error>".to_vec(),
                        )
                    } else {
                        guard.next_etag += 1;
                        let etag = format!("\"v{}\"", guard.next_etag);
                        guard.objects.insert(key, (body, etag.clone()));
                        (200, format!("ETag: {etag}\r\n"), Vec::new())
                    }
                } else {
                    guard.next_etag += 1;
                    let etag = format!("\"v{}\"", guard.next_etag);
                    guard.objects.insert(key, (body, etag.clone()));
                    (200, format!("ETag: {etag}\r\n"), Vec::new())
                }
            }
            _ => (405, String::new(), Vec::new()),
        };

        let head = format!(
            "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n{extra_headers}\r\n",
            resp_body.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(&resp_body);
    }

    fn test_runtime() -> tokio::runtime::Runtime {
        goodfetch_runtime::multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
    }

    fn store_with_part(prefix: &str, key: &str) -> (LoopbackS3, RunCopy, ObjectStoreDestination) {
        let server = LoopbackS3::start(false);
        let run = RunCopy {
            run_id: "run".to_owned(),
            run_epoch: 2,
        };
        let mut store = server.destination(prefix);
        // Normalize URL-encoded prefix on destination to match caller's unencoded prefix.
        store.prefix = prefix.trim_matches('/').to_owned();
        assert_eq!(
            store.put_part(key, b"part".to_vec(), &run).unwrap(),
            PutOutcome::Written
        );
        (server, run, store)
    }

    #[test]
    fn a_probe_recovers_parts_under_an_encoded_object_store_prefix() {
        let runtime = test_runtime();
        let _entered = runtime.enter();
        let (_server, run, mut store) =
            store_with_part("100%", "100%/run/sink/a/epoch-2/part-00003-id-r11-16.jsonl");

        let recovered = store.probe(&run).unwrap();

        assert_eq!(recovered.delivered, BTreeMap::from([("a".to_owned(), 16)]));
        assert_eq!(recovered.next_parts, BTreeMap::from([("a".to_owned(), 4)]));
    }

    #[test]
    fn a_part_without_a_successor_advances_neither_recovery_position() {
        let runtime = test_runtime();
        let _entered = runtime.enter();
        let (_server, run, mut store) = store_with_part(
            "p",
            "p/run/sink/a/epoch-2/part-18446744073709551615-id-r1-4.jsonl",
        );

        let recovered = store.probe(&run).unwrap();

        assert!(recovered.delivered.is_empty());
        assert!(recovered.next_parts.is_empty());
    }

    #[test]
    fn exhausted_part_numbers_fail_before_publishing_or_acknowledging_a_record() {
        let runtime = test_runtime();
        let _entered = runtime.enter();
        let key = "p/run/sink/a/epoch-2/part-18446744073709551614-id-r1-4.jsonl";
        let (_server, run, store) = store_with_part("p", key);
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
        let dest = sink.destination();
        let parts = runtime
            .block_on(dest.driver().list_prefix(dest.bucket(), "p/run/sink/a/"))
            .unwrap();
        assert_eq!(parts, vec![key]);
    }

    #[test]
    fn a_reopened_store_recovers_each_dataset_for_the_requested_epoch() {
        let runtime = test_runtime();
        let _entered = runtime.enter();
        let (server, run, mut first) =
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

        let mut reopened = server.destination("p");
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

    fn fenced_store() -> (LoopbackS3, RunCopy, ObjectStoreDestination) {
        let (server, run, mut first) =
            store_with_part("p", "p/run/sink/a/epoch-2/part-00003-id-r11-16.jsonl");
        assert_eq!(first.probe(&run).unwrap().class, GuaranteeClass::Fenced);
        (server, run, first)
    }

    #[test]
    fn advancing_the_epoch_starts_without_delivered_records() {
        let runtime = test_runtime();
        let _entered = runtime.enter();
        let (_server, mut run, mut store) = fenced_store();
        run.run_epoch = 3;

        let newer = store.probe(&run).unwrap();

        assert!(newer.delivered.is_empty() && newer.next_parts.is_empty());
    }

    fn superseded_store() -> (LoopbackS3, RunCopy, ObjectStoreDestination) {
        let (server, run, first) = fenced_store();
        let mut reopened = server.destination("p");
        let newer = RunCopy {
            run_epoch: 3,
            ..run.clone()
        };
        reopened.probe(&newer).unwrap();
        (server, run, first)
    }

    #[test]
    fn a_superseded_copy_cannot_publish_a_part() {
        let runtime = test_runtime();
        let _entered = runtime.enter();
        let (_server, run, mut first) = superseded_store();

        let outcome = first.put_part("late", Vec::new(), &run).unwrap();

        assert_eq!(outcome, PutOutcome::Superseded { run_epoch: 3 });
        assert!(matches!(
            runtime.block_on(first.driver().get_object(&first.object_location("late"))),
            Err(StoreError::NotFound { .. })
        ));
    }

    #[test]
    fn a_superseded_copy_reports_the_new_epoch_without_recovery_positions() {
        let runtime = test_runtime();
        let _entered = runtime.enter();
        let (_server, run, mut first) = superseded_store();

        let stale = first.probe(&run).unwrap();

        assert_eq!(stale.superseded_by, Some(3));
        assert!(stale.delivered.is_empty() && stale.next_parts.is_empty());
    }

    #[test]
    fn conditional_write_501_degrades_fenced_to_keyed() {
        let runtime = test_runtime();
        let _entered = runtime.enter();
        let server = LoopbackS3::start(true);
        let run = RunCopy {
            run_id: "run".to_owned(),
            run_epoch: 1,
        };
        let mut store = server.destination("p");
        let probe = store.probe(&run).unwrap();
        assert_eq!(probe.class, GuaranteeClass::Keyed);
        assert_eq!(probe.superseded_by, None);
    }
}
