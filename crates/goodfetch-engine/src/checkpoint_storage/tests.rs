//! Unit tests for Checkpoint object storage: URL parsing, per-store error
//! translation (every known failure answer + `Unrecognized`, ADR 0127), and
//! request signing.

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use hyper::Method;
use hyper::body::Bytes;
use rstest::rstest;
use secrecy::SecretString;

use super::url::{Location, LocationError, ObjectLocation, Scheme};
use super::{StoreError, StoreKind};
use crate::object_storage::azure::{self, AzureAuth, AzureConfig};
use crate::object_storage::gcs;
use crate::object_storage::s3;

#[test]
fn location_parses_local_and_object_urls() {
    assert_eq!(
        Location::parse("/tmp/run/checkpoint.sqlite"),
        Ok(Location::Local(PathBuf::from("/tmp/run/checkpoint.sqlite")))
    );
    assert_eq!(
        Location::parse("C:\\runs\\cp.sqlite"),
        Ok(Location::Local(PathBuf::from("C:\\runs\\cp.sqlite")))
    );
    assert_eq!(
        Location::parse("s3://my-bucket/runs/r1/cp.sqlite"),
        Ok(Location::Object(ObjectLocation {
            scheme: Scheme::S3,
            bucket: "my-bucket".to_owned(),
            key: "runs/r1/cp.sqlite".to_owned(),
            raw: "s3://my-bucket/runs/r1/cp.sqlite".to_owned(),
        }))
    );
    assert_eq!(
        Location::parse("gs://gcs-bucket/nested/cp.sqlite"),
        Ok(Location::Object(ObjectLocation {
            scheme: Scheme::Gs,
            bucket: "gcs-bucket".to_owned(),
            key: "nested/cp.sqlite".to_owned(),
            raw: "gs://gcs-bucket/nested/cp.sqlite".to_owned(),
        }))
    );
    assert_eq!(
        Location::parse("az://checkpoints/r1.sqlite"),
        Ok(Location::Object(ObjectLocation {
            scheme: Scheme::Az,
            bucket: "checkpoints".to_owned(),
            key: "r1.sqlite".to_owned(),
            raw: "az://checkpoints/r1.sqlite".to_owned(),
        }))
    );
}

#[rstest]
#[case::s3_missing_bucket("s3://", LocationError::MissingBucket { scheme: "s3", raw: "s3://".to_owned() })]
#[case::s3_empty_bucket("s3:///key", LocationError::MissingBucket { scheme: "s3", raw: "s3:///key".to_owned() })]
#[case::gs_missing_key("gs://bucket", LocationError::MissingKey { scheme: "gs", raw: "gs://bucket".to_owned() })]
#[case::gs_trailing_slash("gs://bucket/", LocationError::MissingKey { scheme: "gs", raw: "gs://bucket/".to_owned() })]
#[case::az_query("az://container/blob?sig=1", LocationError::QueryOrFragment { scheme: "az", raw: "az://container/blob?sig=1".to_owned() })]
#[case::s3_fragment("s3://bucket/key#frag", LocationError::QueryOrFragment { scheme: "s3", raw: "s3://bucket/key#frag".to_owned() })]
fn location_rejects_malformed_object_urls(#[case] raw: &str, #[case] expected: LocationError) {
    assert_eq!(Location::parse(raw), Err(expected));
}

// --- S3 translation point (ADR 0127) ---

#[rstest]
#[case::no_such_key(404, "<Error><Code>NoSuchKey</Code></Error>", "not_found")]
#[case::no_such_bucket(404, "<Error><Code>NoSuchBucket</Code></Error>", "bucket_not_found")]
#[case::invalid_access_key_id(
    403,
    "<Error><Code>InvalidAccessKeyId</Code></Error>",
    "invalid_credentials"
)]
#[case::signature_does_not_match(
    403,
    "<Error><Code>SignatureDoesNotMatch</Code></Error>",
    "invalid_credentials"
)]
#[case::expired_token(400, "<Error><Code>ExpiredToken</Code></Error>", "invalid_credentials")]
#[case::access_denied(403, "<Error><Code>AccessDenied</Code></Error>", "access_denied")]
#[case::slow_down(503, "<Error><Code>SlowDown</Code></Error>", "throttled")]
#[case::too_many_requests(429, "", "throttled")]
#[case::internal_error(500, "<Error><Code>InternalError</Code></Error>", "transient")]
#[case::service_unavailable(503, "<Error><Code>ServiceUnavailable</Code></Error>", "transient")]
#[case::unrecognized(418, "<Error><Code>TeapotError</Code></Error>", "unrecognized")]
fn s3_error_translation(#[case] status: u16, #[case] body: &str, #[case] kind: &str) {
    let err = s3::translate_error(status, body);
    assert_store_error_kind(&err, StoreKind::S3, kind);
}

// --- GCS translation point (ADR 0127) ---

#[rstest]
#[case::not_found(404, r#"{"error":{"errors":[{"reason":"notFound"}]}}"#, "not_found")]
#[case::auth_error(
    401,
    r#"{"error":{"errors":[{"reason":"authError"}]}}"#,
    "invalid_credentials"
)]
#[case::unauthenticated(
    401,
    r#"{"error":{"status":"UNAUTHENTICATED"}}"#,
    "invalid_credentials"
)]
#[case::forbidden(
    403,
    r#"{"error":{"errors":[{"reason":"forbidden"}]}}"#,
    "access_denied"
)]
#[case::permission_denied(403, r#"{"error":{"status":"PERMISSION_DENIED"}}"#, "access_denied")]
#[case::rate_limit(
    429,
    r#"{"error":{"errors":[{"reason":"rateLimitExceeded"}]}}"#,
    "throttled"
)]
#[case::backend_error(
    500,
    r#"{"error":{"errors":[{"reason":"backendError"}]}}"#,
    "transient"
)]
#[case::unavailable(503, r#"{"error":{"status":"UNAVAILABLE"}}"#, "transient")]
#[case::unrecognized(
    418,
    r#"{"error":{"errors":[{"reason":"customGcsReason"}]}}"#,
    "unrecognized"
)]
fn gcs_error_translation(#[case] status: u16, #[case] body: &str, #[case] kind: &str) {
    let err = gcs::translate_error(status, body);
    assert_store_error_kind(&err, StoreKind::Gcs, kind);
}

// --- Azure Blob translation point (ADR 0127) ---

#[rstest]
#[case::blob_not_found(404, "<Error><Code>BlobNotFound</Code></Error>", None, "not_found")]
#[case::container_not_found(
    404,
    "<Error><Code>ContainerNotFound</Code></Error>",
    Some("ContainerNotFound"),
    "bucket_not_found"
)]
#[case::authentication_failed(
    403,
    "<Error><Code>AuthenticationFailed</Code></Error>",
    Some("AuthenticationFailed"),
    "invalid_credentials"
)]
#[case::authorization_failure(
    403,
    "<Error><Code>AuthorizationFailure</Code></Error>",
    Some("AuthorizationFailure"),
    "access_denied"
)]
#[case::server_busy(
    503,
    "<Error><Code>ServerBusy</Code></Error>",
    Some("ServerBusy"),
    "throttled"
)]
#[case::operation_timed_out(
    500,
    "<Error><Code>OperationTimedOut</Code></Error>",
    None,
    "throttled"
)]
#[case::internal_error(500, "<Error><Code>InternalError</Code></Error>", None, "transient")]
#[case::unrecognized(
    418,
    "<Error><Code>UnknownAzureCode</Code></Error>",
    None,
    "unrecognized"
)]
fn azure_error_translation(
    #[case] status: u16,
    #[case] body: &str,
    #[case] header_code: Option<&str>,
    #[case] kind: &str,
) {
    let err = azure::translate_error(status, body, header_code);
    assert_store_error_kind(&err, StoreKind::Azure, kind);
}

fn assert_store_error_kind(err: &StoreError, expected_store: StoreKind, kind: &str) {
    match (kind, err) {
        ("not_found", StoreError::NotFound { store })
        | ("bucket_not_found", StoreError::BucketNotFound { store })
        | ("invalid_credentials", StoreError::InvalidCredentials { store })
        | ("access_denied", StoreError::AccessDenied { store }) => {
            assert_eq!(*store, expected_store);
        }
        ("throttled", StoreError::Throttled { store })
        | ("transient", StoreError::Transient { store, .. }) => {
            assert_eq!(*store, expected_store);
            assert!(err.is_retryable());
        }
        ("unrecognized", StoreError::Unrecognized { store, code, .. }) => {
            assert_eq!(*store, expected_store);
            assert!(code.is_some());
        }
        _ => panic!("expected {kind} for {expected_store:?}, got {err:?}"),
    }
}

#[test]
fn azure_shared_key_marks_authorization_sensitive() {
    let cfg = AzureConfig {
        endpoint: Some("http://127.0.0.1:10000/devstoreaccount1".to_owned()),
        account: Some("devstoreaccount1".to_owned()),
        auth: Some(AzureAuth::SharedKey {
            account: "devstoreaccount1".to_owned(),
            key: SecretString::from(
                "Eby8vdM02xNOcqFlqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/K1SZFPTOtr/KBHBeksoGMGw==".to_owned(),
            ),
        }),
    };
    let object = ObjectLocation {
        scheme: Scheme::Az,
        bucket: "checkpoints".to_owned(),
        key: "run-1/cp.sqlite".to_owned(),
        raw: "az://checkpoints/run-1/cp.sqlite".to_owned(),
    };
    let url = cfg.blob_url(&object, &[]).unwrap();
    let req = cfg
        .signed_request(
            &Method::PUT,
            &url,
            &[("x-ms-blob-type", "BlockBlob")],
            Bytes::from_static(b"hello"),
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        )
        .unwrap();
    let auth = req
        .headers()
        .get("authorization")
        .expect("authorization header");
    assert!(auth.is_sensitive());
    assert!(
        auth.to_str()
            .unwrap()
            .starts_with("SharedKey devstoreaccount1:")
    );
}

struct CutoffServer {
    port: u16,
    recorded: std::sync::Arc<crate::sync::Mutex<Vec<(String, String)>>>,
    handle: std::thread::JoinHandle<()>,
}

#[expect(
    clippy::disallowed_types,
    reason = "unit test runs a loopback HTTP stub outside the Simulation"
)]
#[expect(
    clippy::disallowed_methods,
    reason = "unit test runs a loopback HTTP stub on a background thread"
)]
fn spawn_cutoff_http_server(responses: Vec<(u16, &'static str, &'static str)>) -> CutoffServer {
    use std::io::{Read as _, Write as _};
    use std::net::{Ipv4Addr, TcpListener};
    use std::sync::Arc;

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let recorded = Arc::new(crate::sync::Mutex::new(Vec::<(String, String)>::new()));
    let recorded_bg = Arc::clone(&recorded);
    let handle = std::thread::spawn(move || {
        for (status, headers, body) in responses {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            // Read request headers, then drain Content-Length bytes.
            let mut raw = Vec::new();
            let mut buf = [0_u8; 8192];
            let header_end = loop {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break None,
                    Ok(n) => {
                        raw.extend_from_slice(&buf[..n]);
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            break Some(pos + 4);
                        }
                    }
                }
            };
            let Some(header_end) = header_end else {
                continue;
            };
            let header_text = String::from_utf8_lossy(&raw[..header_end]).into_owned();
            let first_line = header_text.lines().next().unwrap_or_default().to_owned();
            let mut parts = first_line.split_whitespace();
            let method = parts.next().unwrap_or_default().to_owned();
            let target = parts.next().unwrap_or_default().to_owned();
            let content_len: usize = header_text
                .lines()
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0);
            let mut remaining = content_len.saturating_sub(raw.len() - header_end);
            while remaining > 0 {
                let to_read = remaining.min(buf.len());
                match stream.read(&mut buf[..to_read]) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => remaining -= n,
                }
            }
            recorded_bg.lock().push((method, target));
            let resp = format!(
                "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    CutoffServer {
        port,
        recorded,
        handle,
    }
}

fn empty_test_secrets() -> (tempfile::TempDir, crate::secrets::RunSecrets) {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use crate::audit::AuditLog;
    use crate::clock::Clock;
    use crate::entropy::Entropy;
    use crate::home::Home;
    use crate::mask::Redaction;
    use crate::secrets::{Carried, Keychain, Secrets};
    use crate::tasks::{BlockingPolicy, TaskOwner};

    let dir = tempfile::tempdir().unwrap();
    let home = Home::new(dir.path().to_path_buf());
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let audit = Arc::new(AuditLog::of(&home, None, Arc::clone(&owner)));
    #[expect(
        clippy::disallowed_methods,
        reason = "checkpoint test secrets use a seeded Entropy (ADR 0059)"
    )]
    let entropy = Entropy::seeded(0);
    let secrets = Secrets::new(
        Carried {
            environment: BTreeMap::new(),
            keychain: Keychain::absent(),
            home,
            entropy,
        },
        audit,
        owner,
        Clock::system(),
    )
    .for_run_with(Duration::from_secs(30), Redaction::On);
    (dir, secrets)
}

fn checkpoint_user_settings(value: &serde_json::Value) -> crate::settings::Resolved {
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::settings::SettingsLayer;

    use crate::settings::{Layers, Values, resolve};

    let serde_json::Value::Object(user_obj) = value else {
        unreachable!("json object");
    };
    let layers = Layers {
        user_configuration: Values::read(
            SettingsLayer::UserConfiguration,
            user_obj,
            Product::Collie,
        )
        .unwrap(),
        ..Layers::default()
    };
    resolve(&layers, Product::Collie, Product::Collie).unwrap()
}

#[test]
fn s3_multipart_cutoff_aborts_upload_and_never_completes() {
    use super::Driver;
    use crate::clock::Clock;
    use crate::object_storage::S3_MULTIPART_THRESHOLD;
    use crate::tasks::{BlockingPolicy, TaskOwner};
    use serde_json::json;

    let server = spawn_cutoff_http_server(vec![
        // 1. InitiateMultipartUpload -> UploadId
        (
            200,
            "Content-Type: application/xml\r\n",
            "<InitiateMultipartUploadResult><UploadId>up-123</UploadId></InitiateMultipartUploadResult>",
        ),
        // 2. UploadPart 1 -> ETag
        (200, "ETag: \"etag-1\"\r\n", ""),
        // 3. UploadPart 2 -> non-retryable 403 AccessDenied cutoff
        (
            403,
            "Content-Type: application/xml\r\n",
            "<Error><Code>AccessDenied</Code></Error>",
        ),
        // 4. AbortMultipartUpload -> 204
        (204, "", ""),
    ]);

    let resolved = checkpoint_user_settings(&json!({
        "checkpoint": {
            "object_storage": {
                "s3": {
                    "endpoint": format!("http://127.0.0.1:{}", server.port),
                    "region": "us-east-1",
                }
            }
        }
    }));
    let (_dir, secrets) = empty_test_secrets();
    let blocking = TaskOwner::root(BlockingPolicy::Inline).blocking_threads();
    let object = ObjectLocation {
        scheme: Scheme::S3,
        bucket: "checkpoints".to_owned(),
        key: "runs/r1/multipart.sqlite".to_owned(),
        raw: "s3://checkpoints/runs/r1/multipart.sqlite".to_owned(),
    };
    let payload = Bytes::from(vec![b'x'; S3_MULTIPART_THRESHOLD + 64]);

    let result = goodfetch_test_support::real_time_runtime().block_on(async {
        let driver = Driver::from_settings(
            Scheme::S3,
            &resolved,
            &secrets,
            None,
            Clock::system(),
            blocking,
        )
        .await
        .unwrap();
        driver.upload_bytes(payload, &object).await
    });
    server.handle.join().unwrap();

    assert!(
        matches!(
            result,
            Err(StoreError::AccessDenied {
                store: StoreKind::S3
            })
        ),
        "expected S3 AccessDenied on part 2 cutoff, got {result:?}"
    );
    let calls = server.recorded.lock().clone();
    assert_eq!(calls.len(), 4, "calls: {calls:?}");
    assert_eq!(calls[0].0, "POST");
    assert!(calls[0].1.contains("uploads="), "{calls:?}");
    assert_eq!(calls[1].0, "PUT");
    assert!(calls[1].1.contains("partNumber=1"), "{calls:?}");
    assert_eq!(calls[2].0, "PUT");
    assert!(calls[2].1.contains("partNumber=2"), "{calls:?}");
    assert_eq!(calls[3].0, "DELETE");
    assert!(calls[3].1.contains("uploadId=up-123"), "{calls:?}");
    assert!(
        !calls
            .iter()
            .any(|(m, t)| m == "POST" && t.contains("uploadId=up-123")),
        "CompleteMultipartUpload must never be sent after a part cutoff: {calls:?}"
    );
}

#[test]
fn azure_block_cutoff_never_commits_block_list() {
    use super::Driver;
    use crate::clock::Clock;
    use crate::object_storage::AZURE_BLOCK_THRESHOLD;
    use crate::tasks::{BlockingPolicy, TaskOwner};
    use serde_json::json;

    let server = spawn_cutoff_http_server(vec![
        // 1. PutBlock 1 -> 201 Created
        (201, "", ""),
        // 2. PutBlock 2 -> non-retryable 403 AuthorizationFailure cutoff
        (
            403,
            "Content-Type: application/xml\r\n",
            "<Error><Code>AuthorizationFailure</Code></Error>",
        ),
    ]);

    let resolved = checkpoint_user_settings(&json!({
        "checkpoint": {
            "object_storage": {
                "az": {
                    "endpoint": format!("http://127.0.0.1:{}/devstoreaccount1", server.port),
                    "account": "devstoreaccount1",
                }
            }
        }
    }));
    let (_dir, secrets) = empty_test_secrets();
    let blocking = TaskOwner::root(BlockingPolicy::Inline).blocking_threads();
    let object = ObjectLocation {
        scheme: Scheme::Az,
        bucket: "checkpoints".to_owned(),
        key: "runs/r1/blocks.sqlite".to_owned(),
        raw: "az://checkpoints/runs/r1/blocks.sqlite".to_owned(),
    };
    let payload = Bytes::from(vec![b'y'; AZURE_BLOCK_THRESHOLD + 64]);

    let result = goodfetch_test_support::real_time_runtime().block_on(async {
        let driver = Driver::from_settings(
            Scheme::Az,
            &resolved,
            &secrets,
            None,
            Clock::system(),
            blocking,
        )
        .await
        .unwrap();
        driver.upload_bytes(payload, &object).await
    });
    server.handle.join().unwrap();

    assert!(
        matches!(
            result,
            Err(StoreError::AccessDenied {
                store: StoreKind::Azure
            })
        ),
        "expected Azure AccessDenied on block 2 cutoff, got {result:?}"
    );
    let calls = server.recorded.lock().clone();
    assert_eq!(calls.len(), 2, "calls: {calls:?}");
    assert!(calls[0].1.contains("comp=block&"), "{calls:?}");
    assert!(calls[1].1.contains("comp=block&"), "{calls:?}");
    assert!(
        !calls.iter().any(|(_, t)| t.contains("comp=blocklist")),
        "PutBlockList must never be sent after a PutBlock cutoff: {calls:?}"
    );
}
