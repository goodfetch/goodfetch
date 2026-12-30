//! Google Cloud Storage (`gcs`) and Azure Blob (`azure_blob`) Files-mode Sink
//! conformance tests (ADRs 0026, 0043, 0067 and 0127; issue 1156): runs
//! against pinned `fake-gcs-server` and `azurite` containers, verifies probe
//! guarantee classes, `Fault::AnswerLost` retry, epoch fencing, `map_failure()`
//! translation including `Unrecognized`, byte-for-byte Unicode round-trip,
//! non-vacuous Secret canary masking, and disabled Live checks.
#![expect(
    clippy::disallowed_methods,
    reason = "container test helpers spawn podman/docker and poll loopback TCP on the real clock, and live checks read env vars"
)]
#![cfg_attr(
    target_os = "linux",
    expect(
        clippy::disallowed_types,
        reason = "loopback TCP readiness probe for container emulators"
    )
)]

#[cfg(target_os = "linux")]
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
#[cfg(target_os = "linux")]
use std::net::TcpStream;
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

use goodfetch_engine::clock::Clock;
#[cfg(target_os = "linux")]
use goodfetch_engine::mask::{Masks, Reach, Redaction};
#[cfg(target_os = "linux")]
use goodfetch_engine::object_storage::{StoreError, StoreKind};
#[cfg(target_os = "linux")]
use goodfetch_protocol::foxhound::export::{ExportCompression, ExportFormat};
use goodfetch_sink::{
    Driver, FilesConfig, FilesSink, ObjectStoreBackend, ObjectStoreDestination, Status,
};
#[cfg(target_os = "linux")]
use goodfetch_sink::{FailureKind, FileDestination as _, GuaranteeClass, ObjectStoreError};
#[cfg(target_os = "linux")]
use goodfetch_test_support::{
    Canaries, ContainerState, Output, SecretKind, container_logs, container_state,
};
#[cfg(target_os = "linux")]
use hmac::{Hmac, Mac as _};
#[cfg(target_os = "linux")]
use http_body_util::Full;
#[cfg(target_os = "linux")]
use hyper::body::Bytes;
#[cfg(target_os = "linux")]
use hyper::{Method, Request, StatusCode};
#[cfg(target_os = "linux")]
use hyper_util::rt::TokioIo;
#[cfg(target_os = "linux")]
use secrecy::SecretString;
use serde_json::json;
#[cfg(target_os = "linux")]
use sha2::Sha256;
#[cfg(target_os = "linux")]
use tempfile::TempDir;

#[cfg(target_os = "linux")]
use crate::containers::{ContainerGuard, decode_zstd_jsonl, unicode_value, url_with_credentials};
#[cfg(target_os = "linux")]
use crate::faults::{Fault, Faulty};
#[cfg(target_os = "linux")]
use crate::run_files::items;
use crate::run_files::{copy, run_file};

const SINK: &str = "cloud";

/// Azurite's well-known `devstoreaccount1` `SharedKey`.
#[cfg(target_os = "linux")]
const AZURITE_DEV_KEY: &str =
    "Eby8vdM02xNOcqFlqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/K1SZFPTOtr/KBHBeksoGMGw==";

#[cfg(target_os = "linux")]
fn wait_tcp(addr: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if TcpStream::connect(addr).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("container did not listen on {addr} within 20s");
}

#[cfg(target_os = "linux")]
fn fake_gcs_http_status(host_port: &str, bucket: &str) -> Result<u16, String> {
    let mut stream = TcpStream::connect(host_port).map_err(|err| err.to_string())?;
    let timeout = Some(Duration::from_millis(500));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);
    let req = format!(
        "GET /storage/v1/b/{bucket} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|err| err.to_string())?;
    let mut status_line = String::new();
    let n = BufReader::new(stream.take(256))
        .read_line(&mut status_line)
        .map_err(|err| err.to_string())?;
    if n == 0 {
        return Err("EOF before HTTP status line".to_owned());
    }
    status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| format!("malformed HTTP status line: {status_line:?}"))
}

#[cfg(target_os = "linux")]
fn wait_fake_gcs_http(guard: &ContainerGuard, host_port: &str, bucket: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut last_err = String::new();
    while Instant::now() < deadline {
        match fake_gcs_http_status(host_port, bucket) {
            Ok(200) => return,
            Ok(status) => last_err = format!("HTTP {status}"),
            Err(err) => last_err = err,
        }
        if let ContainerState::Exited { exit_code } = container_state(guard.engine, &guard.id) {
            panic!(
                "fake-gcs-server container {} exited early (code {exit_code:?}) before serving {host_port}:\n{}",
                guard.id,
                container_logs(guard.engine, &guard.id)
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!(
        "fake-gcs-server container {} did not return HTTP 200 for /storage/v1/b/{bucket} on {host_port} within 20s (last: {last_err}):\n{}",
        guard.id,
        container_logs(guard.engine, &guard.id)
    );
}

#[cfg(target_os = "linux")]
fn base64_decode(input: &str) -> Vec<u8> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace() && *b != b'=')
        .collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let a = val(chunk[0]).unwrap();
        let b = val(chunk[1]).unwrap();
        out.push((a << 2) | (b >> 4));
        if chunk.len() > 2 {
            let c = val(chunk[2]).unwrap();
            out.push((b << 4) | (c >> 2));
            if chunk.len() > 3 {
                let d = val(chunk[3]).unwrap();
                out.push((c << 6) | d);
            }
        }
    }
    out
}

#[cfg(target_os = "linux")]
fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Pinned `fake-gcs-server` container for GCS Sink conformance.
#[cfg(target_os = "linux")]
struct FakeGcs {
    _guard: ContainerGuard,
    endpoint: String,
    _data_dir: TempDir,
}

#[cfg(target_os = "linux")]
impl FakeGcs {
    const IMAGE_FILE: &'static str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../ci/fake-gcs/image.toml"
    ));

    fn start(bucket: &str) -> Self {
        let data_dir = tempfile::tempdir().unwrap();
        let bucket_dir = data_dir.path().join(bucket);
        std::fs::create_dir_all(&bucket_dir).unwrap();
        std::fs::write(bucket_dir.join(".keep"), b"").unwrap();
        let mut perms = std::fs::metadata(data_dir.path()).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o777);
        std::fs::set_permissions(data_dir.path(), perms).unwrap();
        let mut bperms = std::fs::metadata(data_dir.path().join(bucket))
            .unwrap()
            .permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut bperms, 0o777);
        std::fs::set_permissions(data_dir.path().join(bucket), bperms).unwrap();

        let vol_map = format!("{}:/data", data_dir.path().display());
        let guard = ContainerGuard::spawn(
            Self::IMAGE_FILE,
            &["--user", "0:0", "-p", "127.0.0.1::4443", "-v", &vol_map],
            &[
                "-scheme", "http", "-port", "4443", "-backend", "memory", "-data", "/data",
            ],
        );
        let port = guard.published_port("4443/tcp");
        let host_port = format!("127.0.0.1:{port}");
        let endpoint = format!("http://{host_port}");
        wait_tcp(&host_port);
        wait_fake_gcs_http(&guard, &host_port, bucket);
        Self {
            _guard: guard,
            endpoint,
            _data_dir: data_dir,
        }
    }
}

/// Pinned `azurite` container for Azure Blob Sink conformance.
#[cfg(target_os = "linux")]
struct Azurite {
    _guard: ContainerGuard,
    host_port: String,
    endpoint: String,
}

#[cfg(target_os = "linux")]
impl Azurite {
    const IMAGE_FILE: &'static str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../ci/azurite/image.toml"
    ));

    fn start() -> Self {
        let guard = ContainerGuard::spawn(
            Self::IMAGE_FILE,
            &["-p", "127.0.0.1::10000"],
            &[
                "azurite-blob",
                "--blobHost",
                "0.0.0.0",
                "--blobPort",
                "10000",
                "--skipApiVersionCheck",
                "--disableProductStyleUrl",
                "--disableTelemetry",
            ],
        );
        let port = guard.published_port("10000/tcp");
        let host_port = format!("127.0.0.1:{port}");
        wait_tcp(&host_port);
        Self {
            _guard: guard,
            endpoint: format!("http://{host_port}/devstoreaccount1"),
            host_port,
        }
    }

    /// Creates a container in Azurite using `SharedKey` authentication,
    /// retrying briefly while Azurite finishes HTTP initialization.
    async fn create_container(&self, container: &str) {
        let date = jiff::Timestamp::now()
            .strftime("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        let version = "2023-11-03";
        let string_to_sign = format!(
            "PUT\n\n\n\n\n\n\n\n\n\n\n\nx-ms-date:{date}\nx-ms-version:{version}\n/devstoreaccount1/devstoreaccount1/{container}\nrestype:container"
        );
        let key_bytes = base64_decode(AZURITE_DEV_KEY);
        let mut mac = Hmac::<Sha256>::new_from_slice(&key_bytes).unwrap();
        mac.update(string_to_sign.as_bytes());
        let sig = base64_encode(&mac.finalize().into_bytes());

        let deadline = Instant::now() + Duration::from_secs(20);
        let mut last_err = String::new();
        while Instant::now() < deadline {
            if let Ok(stream) = tokio::net::TcpStream::connect(&self.host_port).await
                && let Ok((mut sender, conn)) =
                    hyper::client::conn::http1::handshake(TokioIo::new(stream)).await
            {
                tokio::spawn(async move {
                    let _ = conn.await;
                });
                let req = Request::builder()
                    .method(Method::PUT)
                    .uri(format!("/devstoreaccount1/{container}?restype=container"))
                    .header("host", &self.host_port)
                    .header("content-length", "0")
                    .header("x-ms-date", &date)
                    .header("x-ms-version", version)
                    .header("authorization", format!("SharedKey devstoreaccount1:{sig}"))
                    .body(Full::new(Bytes::new()))
                    .unwrap();
                match sender.send_request(req).await {
                    Ok(resp)
                        if resp.status() == StatusCode::CREATED
                            || resp.status() == StatusCode::CONFLICT =>
                    {
                        return;
                    }
                    Ok(resp) => last_err = format!("HTTP {}", resp.status()),
                    Err(err) => last_err = err.to_string(),
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        panic!("failed to create Azurite container {container} within 20s: {last_err}");
    }
}

/// GCS Files-mode Sink conformance against pinned `fake-gcs-server`'s native
/// JSON endpoints (zero XML bridge): rolls numbered parts, recovers from
/// `Fault::AnswerLost`, writes final part, round-trips Unicode byte for byte,
/// enforces epoch fencing when Fenced, and keeps Secret canaries out of
/// delivered content and `Debug` output.
///
/// Covers: sink:gcs
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gcs_files_mode_conformance_against_fake_gcs() {
    let gcs = FakeGcs::start("goodfetchgcstest");

    let mut canaries = Canaries::new(1156);
    let credential_canary = canaries
        .plant(SecretKind::SinkCredential)
        .value()
        .to_owned();
    let url = url_with_credentials(
        &format!(
            "gs://goodfetchgcstest/crawl?endpoint={}&allow_http=true",
            gcs.endpoint
        ),
        "user",
        &credential_canary,
    );
    let store =
        ObjectStoreDestination::from_url(ObjectStoreBackend::Gcs, SINK, &url, None).unwrap();

    let masks = Masks::new();
    let run_mask = masks.for_run(Redaction::On);
    run_mask.join(
        "gcs_api_token",
        &SecretString::from(credential_canary),
        Reach::Value,
    );

    let mut recs = items("gcs-", 2);
    recs.push(unicode_value());
    recs.push(json!({ "item": "gcs-4" }));

    let url_clone = url.clone();
    let recs_clone = recs.clone();
    let masks_clone = masks.clone();
    let (class, dest_debug) = tokio::task::spawn_blocking(move || {
        let dest =
            ObjectStoreDestination::from_url(ObjectStoreBackend::Gcs, SINK, &url_clone, None)
                .unwrap();
        let debug_str = format!("{dest:?}");
        let prefix = dest.prefix().to_owned();
        let config = FilesConfig {
            format: ExportFormat::Jsonl,
            compression: ExportCompression::Zstd,
            max_records: 2,
            ..FilesConfig::default()
        };
        let clock = Clock::system();
        let sink = FilesSink::new(SINK, prefix, config, clock, dest);
        let faulty = Faulty::new(sink, Fault::AnswerLost(1));
        let records = run_file(&[("products", recs_clone)]);
        let mut driver = Driver::new(SINK, faulty, copy(1), vec!["products".to_owned()])
            .with_clock(clock)
            .with_masks(masks_clone)
            .with_batch_records(2);
        assert!(matches!(
            driver.deliver(&records).unwrap(),
            Status::Behind { .. }
        ));
        assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
        assert_eq!(driver.finish(), Status::Complete);
        (driver.class(), debug_str)
    })
    .await
    .unwrap();
    assert!(matches!(
        class,
        Some(GuaranteeClass::Fenced | GuaranteeClass::Keyed)
    ));

    let mut part_keys: Vec<String> = store
        .driver()
        .list_prefix(store.bucket(), "")
        .await
        .unwrap()
        .into_iter()
        .filter(|key| key.contains("/part-"))
        .collect();
    part_keys.sort();
    assert_eq!(part_keys.len(), 2, "4 records / 2 = 2 parts: {part_keys:?}");

    let mut decoded_all = Vec::new();
    let mut raw_text = String::new();
    for key in &part_keys {
        let bytes = store
            .driver()
            .download_bytes(&store.object_location(key))
            .await
            .unwrap();
        let plain = String::from_utf8(zstd::stream::decode_all(&bytes[..]).unwrap()).unwrap();
        raw_text.push_str(&plain);
        decoded_all.extend(decode_zstd_jsonl(&bytes));
    }
    assert_eq!(decoded_all, recs);
    assert!(
        canaries
            .leaks(&[
                Output::Bytes {
                    name: "gcs_parts",
                    bytes: raw_text.as_bytes(),
                },
                Output::Bytes {
                    name: "gcs_debug",
                    bytes: dest_debug.as_bytes(),
                },
            ])
            .unwrap()
            .is_empty(),
        "secret canary leaked into GCS output or Debug"
    );

    if class == Some(GuaranteeClass::Fenced) {
        let url_e2 = url.clone();
        let recs_e2 = recs.clone();
        tokio::task::spawn_blocking(move || {
            let dest =
                ObjectStoreDestination::from_url(ObjectStoreBackend::Gcs, SINK, &url_e2, None)
                    .unwrap();
            let prefix = dest.prefix().to_owned();
            let sink = FilesSink::new(
                SINK,
                prefix,
                FilesConfig {
                    max_records: 1,
                    ..FilesConfig::default()
                },
                Clock::system(),
                dest,
            );
            let records = run_file(&[("products", recs_e2.clone())]);
            let mut driver = Driver::new(SINK, sink, copy(2), vec!["products".to_owned()])
                .with_clock(Clock::system());
            assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);

            let dest_z =
                ObjectStoreDestination::from_url(ObjectStoreBackend::Gcs, SINK, &url_e2, None)
                    .unwrap();
            let prefix_z = dest_z.prefix().to_owned();
            let sink_z = FilesSink::new(
                SINK,
                prefix_z,
                FilesConfig {
                    max_records: 1,
                    ..FilesConfig::default()
                },
                Clock::system(),
                dest_z,
            );
            let mut z_driver = Driver::new(SINK, sink_z, copy(1), vec!["products".to_owned()])
                .with_clock(Clock::system());
            assert_eq!(
                z_driver.deliver(&records).unwrap(),
                Status::Superseded { run_epoch: 2 }
            );
        })
        .await
        .unwrap();
    }
}

/// Azure Blob Files-mode Sink conformance against pinned `azurite`: creates a
/// container, delivers Records through `FilesSink` + `Fault::AnswerLost` +
/// `Driver`, verifies `probe()` guarantee class, byte-for-byte Unicode
/// round-trip, zombie epoch fencing when Fenced, non-vacuous Secret canary
/// redaction, and `map_failure()` translation including `Unrecognized`.
///
/// Covers: sink:azure_blob
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[expect(
    clippy::doc_markdown,
    reason = "Covers: sink:azure_blob feature tag uses underscore"
)]
async fn azure_blob_emulator_and_map_failure_contract() {
    let azurite = Azurite::start();
    azurite.create_container("goodfetch-az-test").await;

    let mut canaries = Canaries::new(11562);
    let url_canary = canaries
        .plant(SecretKind::SinkCredential)
        .value()
        .to_owned();
    let mut parsed_url = url::Url::parse("az://goodfetch-az-test/crawl").unwrap();
    parsed_url
        .query_pairs_mut()
        .append_pair("endpoint", &azurite.endpoint)
        .append_pair("allow_http", "true")
        .append_pair("account", "devstoreaccount1")
        .append_pair("access_key", AZURITE_DEV_KEY);
    let url: String = parsed_url.into();
    let store =
        ObjectStoreDestination::from_url(ObjectStoreBackend::AzureBlob, SINK, &url, None).unwrap();
    let dest_debug = format!("{store:?}");

    // Verify ADR 0127 error translation including Unrecognized.
    let unknown = store.map_failure(ObjectStoreError::Store(StoreError::Unrecognized {
        store: StoreKind::Azure,
        status: 418,
        code: Some("OpaqueVendorError".to_owned()),
    }));
    assert_eq!(unknown.kind(), FailureKind::Unrecognized);

    let auth = store.map_failure(ObjectStoreError::Store(StoreError::InvalidCredentials {
        store: StoreKind::Azure,
    }));
    assert_eq!(auth.kind(), FailureKind::Auth);

    let perm = store.map_failure(ObjectStoreError::Store(StoreError::NotFound {
        store: StoreKind::Azure,
    }));
    assert_eq!(perm.kind(), FailureKind::Permanent);

    let masks = Masks::new();
    let run_mask = masks.for_run(Redaction::On);
    run_mask.join("azure_key", &SecretString::from(url_canary), Reach::Value);

    let mut recs = items("az-", 2);
    recs.push(unicode_value());
    recs.push(json!({ "item": "az-4" }));

    let url_clone = url.clone();
    let recs_clone = recs.clone();
    let class = tokio::task::spawn_blocking(move || {
        let d =
            ObjectStoreDestination::from_url(ObjectStoreBackend::AzureBlob, SINK, &url_clone, None)
                .unwrap();
        let prefix = d.prefix().to_owned();
        let config = FilesConfig {
            format: ExportFormat::Jsonl,
            compression: ExportCompression::Zstd,
            max_records: 2,
            ..FilesConfig::default()
        };
        let clock = Clock::system();
        let sink = FilesSink::new(SINK, prefix, config, clock, d);
        let faulty = Faulty::new(sink, Fault::AnswerLost(1));
        let records = run_file(&[("products", recs_clone)]);
        let mut driver = Driver::new(SINK, faulty, copy(1), vec!["products".to_owned()])
            .with_clock(clock)
            .with_masks(masks)
            .with_batch_records(2);
        assert!(matches!(
            driver.deliver(&records).unwrap(),
            Status::Behind { .. }
        ));
        assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
        assert_eq!(driver.finish(), Status::Complete);
        driver.class()
    })
    .await
    .unwrap();
    assert!(matches!(
        class,
        Some(GuaranteeClass::Fenced | GuaranteeClass::Keyed)
    ));

    let mut part_keys: Vec<String> = store
        .driver()
        .list_prefix(store.bucket(), "")
        .await
        .unwrap()
        .into_iter()
        .filter(|key| key.contains("/part-"))
        .collect();
    part_keys.sort();
    assert_eq!(part_keys.len(), 2, "4 records / 2 = 2 parts: {part_keys:?}");

    let mut decoded_all = Vec::new();
    let mut raw_text = String::new();
    for key in &part_keys {
        let bytes = store
            .driver()
            .download_bytes(&store.object_location(key))
            .await
            .unwrap();
        let plain = String::from_utf8(zstd::stream::decode_all(&bytes[..]).unwrap()).unwrap();
        raw_text.push_str(&plain);
        decoded_all.extend(decode_zstd_jsonl(&bytes));
    }
    assert_eq!(decoded_all, recs);
    assert!(
        canaries
            .leaks(&[
                Output::Bytes {
                    name: "azure_parts",
                    bytes: raw_text.as_bytes(),
                },
                Output::Bytes {
                    name: "azure_debug",
                    bytes: dest_debug.as_bytes(),
                },
            ])
            .unwrap()
            .is_empty(),
        "secret canary leaked into Azure Blob output or Debug"
    );

    if class == Some(GuaranteeClass::Fenced) {
        let url_e2 = url.clone();
        let recs_e2 = recs.clone();
        tokio::task::spawn_blocking(move || {
            let d = ObjectStoreDestination::from_url(
                ObjectStoreBackend::AzureBlob,
                SINK,
                &url_e2,
                None,
            )
            .unwrap();
            let prefix = d.prefix().to_owned();
            let sink = FilesSink::new(
                SINK,
                prefix,
                FilesConfig {
                    max_records: 1,
                    ..FilesConfig::default()
                },
                Clock::system(),
                d,
            );
            let records = run_file(&[("products", recs_e2)]);
            let mut driver = Driver::new(SINK, sink, copy(2), vec!["products".to_owned()])
                .with_clock(Clock::system());
            assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);

            let dz = ObjectStoreDestination::from_url(
                ObjectStoreBackend::AzureBlob,
                SINK,
                &url_e2,
                None,
            )
            .unwrap();
            let prefix_z = dz.prefix().to_owned();
            let sink_z = FilesSink::new(
                SINK,
                prefix_z,
                FilesConfig {
                    max_records: 1,
                    ..FilesConfig::default()
                },
                Clock::system(),
                dz,
            );
            let mut z_driver = Driver::new(SINK, sink_z, copy(1), vec!["products".to_owned()])
                .with_clock(Clock::system());
            assert_eq!(
                z_driver.deliver(&records).unwrap(),
                Status::Superseded { run_epoch: 2 }
            );
        })
        .await
        .unwrap();
    }
}

/// Live check against a real Google Cloud Storage bucket (disabled until the
/// owner approves a real account case by case; ADRs 0064 and 0076).
#[test]
#[ignore = "live check: disabled until owner approves real GCS account (ADRs 0064, 0076)"]
fn live_gcs_sink_check() {
    let url = std::env::var("GOODFETCH_LIVE_GCS_URL")
        .expect("set GOODFETCH_LIVE_GCS_URL when running live GCS check");
    let dest = ObjectStoreDestination::from_url(ObjectStoreBackend::Gcs, SINK, &url, None).unwrap();
    let prefix = dest.prefix().to_owned();
    let sink = FilesSink::new(SINK, prefix, FilesConfig::default(), Clock::system(), dest);
    let records = run_file(&[("live_check", vec![json!({ "ok": true })])]);
    let mut driver =
        Driver::new(SINK, sink, copy(1), vec!["live_check".to_owned()]).with_clock(Clock::system());
    assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
    assert_eq!(driver.finish(), Status::Complete);
    assert!(driver.class().is_some());
}

/// Live check against a real Azure Blob container (disabled until the owner
/// approves a real account case by case; ADRs 0064 and 0076).
#[test]
#[ignore = "live check: disabled until owner approves real Azure Blob account (ADRs 0064, 0076)"]
fn live_azure_blob_sink_check() {
    let url = std::env::var("GOODFETCH_LIVE_AZURE_BLOB_URL")
        .expect("set GOODFETCH_LIVE_AZURE_BLOB_URL when running live Azure Blob check");
    let dest =
        ObjectStoreDestination::from_url(ObjectStoreBackend::AzureBlob, SINK, &url, None).unwrap();
    let prefix = dest.prefix().to_owned();
    let sink = FilesSink::new(SINK, prefix, FilesConfig::default(), Clock::system(), dest);
    let records = run_file(&[("live_check", vec![json!({ "ok": true })])]);
    let mut driver =
        Driver::new(SINK, sink, copy(1), vec!["live_check".to_owned()]).with_clock(Clock::system());
    assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
    assert_eq!(driver.finish(), Status::Complete);
    assert!(driver.class().is_some());
}
