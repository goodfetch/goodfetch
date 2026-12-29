//! Unit tests for `goodfetch-engine::object_storage`: GET with ETag/generation
//! (including GCS JSON metadata fallback), conditional PUT (`Create` / `Update`,
//! 409/412 conflicts, 501 unsupported, Azure `SharedKey` `StringToSign` lines
//! 9-10), paginated LIST across S3/GCS/Azure, GCS `service_account_key` RS256
//! JWT exchange + token caching + zero IMDS probes, and Sink open-time endpoint
//! URL resolution.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use data_encoding::{BASE64, BASE64URL_NOPAD};
use goodfetch_protocol::catalog::Product;
use hyper::Method;
use hyper::body::Bytes;
use rstest::rstest;
use rustls::SignatureScheme;
use secrecy::{ExposeSecret as _, SecretString};

use super::azure::{self, AzureAuth, AzureConfig};
use super::config::StoreConfig;
use super::gcs::{self, ServiceAccountAuth};
use super::s3;
use super::{
    AZURE_BLOCK_THRESHOLD, Driver, ObjectLocation, ObjectVersion, PutCondition,
    S3_MULTIPART_THRESHOLD, Scheme, StoreError, StoreKind, sink_endpoint_urls,
};
use crate::clock::Clock;
use crate::egress::ConfiguredKind;
use crate::http_client::EndpointSettings;
use crate::settings::{Layers, resolve};
use crate::tasks::{BlockingPolicy, BlockingThreads, TaskOwner};

impl Driver {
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
}

/// Committed test RSA-2048 private key fixture (allowlisted in `ci/gitleaks.toml`).
const TEST_SERVICE_ACCOUNT_PEM: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../goodfetch-secret-providers/tests/fixtures/service-account-key.pem"
));

/// Public half (`RSAPublicKey` DER in Base64) matching [`TEST_SERVICE_ACCOUNT_PEM`].
const TEST_SERVICE_ACCOUNT_PUB_DER: &str = "MIIBCgKCAQEA6CRm9FSThbunB65enqLjtz6e0ZxbYumgnxDZtUCmFyG5Z8RIe7UtGw/tfgDgPAxK8x86g3K/r11SBisIWFFMR7GVEUwBBJgcl42VZx/VVRPROKqkWMzTgDot5OACgFKrHMQ8mHimK0OcdXzSthKqYRjP7Fe+GH8rvGn4H9UZHrxIZgj8PaD8Vs50ANJpn6f8/1sGLgIppaMQfRjlD4phETbB2G/G200936XVxwF/cR3y8gdrOr/J2xU38PFTBzlOJZl4uAf1cc/lop4WKDLCbZOeDYeY1wj6xkpNIho9qmHx4orvVRJ6E6Dtwwps52UG/sG9TJ2W99kFVurlULwxdQIDAQAB";

struct RecordedRequest {
    method: String,
    target: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

struct StubServer {
    port: u16,
    recorded: std::sync::Arc<crate::sync::Mutex<Vec<RecordedRequest>>>,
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
fn spawn_stub_http_server(responses: Vec<(u16, String, String)>) -> StubServer {
    use std::io::{Read as _, Write as _};
    use std::net::{Ipv4Addr, TcpListener};
    use std::sync::Arc;

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let recorded = Arc::new(crate::sync::Mutex::new(Vec::<RecordedRequest>::new()));
    let recorded_bg = Arc::clone(&recorded);
    let handle = std::thread::spawn(move || {
        for (status, resp_headers, body) in responses {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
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
            let mut lines = header_text.lines();
            let first_line = lines.next().unwrap_or_default().to_owned();
            let mut parts = first_line.split_whitespace();
            let method = parts.next().unwrap_or_default().to_owned();
            let target = parts.next().unwrap_or_default().to_owned();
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
            let mut req_body = raw[header_end..].to_vec();
            while req_body.len() < content_len {
                let to_read = (content_len - req_body.len()).min(buf.len());
                match stream.read(&mut buf[..to_read]) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => req_body.extend_from_slice(&buf[..n]),
                }
            }
            req_body.truncate(content_len);
            recorded_bg.lock().push(RecordedRequest {
                method,
                target,
                headers,
                body: req_body,
            });
            let resp = format!(
                "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n{resp_headers}\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    StubServer {
        port,
        recorded,
        handle,
    }
}

fn default_resolved() -> crate::settings::Resolved {
    resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap()
}

#[rstest]
#[case::s3_precondition(412, "<Error><Code>PreconditionFailed</Code></Error>", "precondition")]
#[case::s3_conflict(
    409,
    "<Error><Code>ConditionalRequestConflict</Code></Error>",
    "precondition"
)]
#[case::s3_not_implemented(501, "<Error><Code>NotImplemented</Code></Error>", "unsupported")]
#[case::s3_gone(410, "", "gone")]
fn s3_conditional_and_gone_error_translation(
    #[case] status: u16,
    #[case] body: &str,
    #[case] kind: &str,
) {
    let err = s3::translate_error(status, body);
    match (kind, err) {
        (
            "precondition",
            StoreError::PreconditionFailed {
                store: StoreKind::S3,
            },
        )
        | (
            "unsupported",
            StoreError::ConditionalUnsupported {
                store: StoreKind::S3,
            },
        )
        | (
            "gone",
            StoreError::Gone {
                store: StoreKind::S3,
            },
        ) => {}
        (_, other) => panic!("expected {kind}, got {other:?}"),
    }
}

#[rstest]
#[case::gcs_precondition(
    412,
    r#"{"error":{"errors":[{"reason":"conditionNotMet"}]}}"#,
    "precondition"
)]
#[case::gcs_conflict(409, r#"{"error":{"status":"ALREADY_EXISTS"}}"#, "precondition")]
#[case::gcs_unimplemented(501, r#"{"error":{"status":"UNIMPLEMENTED"}}"#, "unsupported")]
#[case::gcs_gone(410, "", "gone")]
fn gcs_conditional_and_gone_error_translation(
    #[case] status: u16,
    #[case] body: &str,
    #[case] kind: &str,
) {
    let err = gcs::translate_error(status, body);
    match (kind, err) {
        (
            "precondition",
            StoreError::PreconditionFailed {
                store: StoreKind::Gcs,
            },
        )
        | (
            "unsupported",
            StoreError::ConditionalUnsupported {
                store: StoreKind::Gcs,
            },
        )
        | (
            "gone",
            StoreError::Gone {
                store: StoreKind::Gcs,
            },
        ) => {}
        (_, other) => panic!("expected {kind}, got {other:?}"),
    }
}

#[rstest]
#[case::az_condition_not_met(
    412,
    "<Error><Code>ConditionNotMet</Code></Error>",
    Some("ConditionNotMet"),
    "precondition"
)]
#[case::az_blob_already_exists(
    409,
    "<Error><Code>BlobAlreadyExists</Code></Error>",
    Some("BlobAlreadyExists"),
    "precondition"
)]
#[case::az_not_implemented(501, "<Error><Code>NotImplemented</Code></Error>", None, "unsupported")]
#[case::az_gone(410, "", None, "gone")]
fn azure_conditional_and_gone_error_translation(
    #[case] status: u16,
    #[case] body: &str,
    #[case] header_code: Option<&str>,
    #[case] kind: &str,
) {
    let err = azure::translate_error(status, body, header_code);
    match (kind, err) {
        (
            "precondition",
            StoreError::PreconditionFailed {
                store: StoreKind::Azure,
            },
        )
        | (
            "unsupported",
            StoreError::ConditionalUnsupported {
                store: StoreKind::Azure,
            },
        )
        | (
            "gone",
            StoreError::Gone {
                store: StoreKind::Azure,
            },
        ) => {}
        (_, other) => panic!("expected {kind}, got {other:?}"),
    }
}

#[test]
fn azure_shared_key_signs_if_match_and_if_none_match_in_lines_9_and_10() {
    use hmac::{Hmac, Mac as _};
    use sha2::Sha256;

    let key_b64 =
        "Eby8vdM02xNOcqFlqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/K1SZFPTOtr/KBHBeksoGMGw==";
    let cfg = AzureConfig {
        endpoint: Some("http://127.0.0.1:10000/devstoreaccount1".to_owned()),
        account: Some("devstoreaccount1".to_owned()),
        auth: Some(AzureAuth::SharedKey {
            account: "devstoreaccount1".to_owned(),
            key: SecretString::from(key_b64.to_owned()),
        }),
    };
    let object = ObjectLocation::new(Scheme::Az, "container", "run/_goodfetch_fence.json");
    let url = cfg.blob_url(&object, &[]).unwrap();
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let date = httpdate::fmt_http_date(now);

    // 1. Create-only (`If-None-Match: *` on line 10).
    let req_create = cfg
        .signed_request(
            &Method::PUT,
            &url,
            &[
                ("x-ms-blob-type", "BlockBlob"),
                ("content-type", "application/octet-stream"),
                ("if-none-match", "*"),
            ],
            Bytes::from_static(b"{\"run_epoch\":1}"),
            now,
        )
        .unwrap();
    let expected_sts_create = format!(
        "PUT\n\n\n15\n\napplication/octet-stream\n\n\n\n*\n\n\nx-ms-blob-type:BlockBlob\nx-ms-date:{date}\nx-ms-version:2020-10-02\n/devstoreaccount1/devstoreaccount1/container/run/_goodfetch_fence.json"
    );
    let mut mac =
        Hmac::<Sha256>::new_from_slice(&BASE64.decode(key_b64.as_bytes()).unwrap()).unwrap();
    mac.update(expected_sts_create.as_bytes());
    let expected_sig = BASE64.encode(&mac.finalize().into_bytes());
    assert_eq!(
        req_create
            .headers()
            .get("authorization")
            .unwrap()
            .to_str()
            .unwrap(),
        format!("SharedKey devstoreaccount1:{expected_sig}")
    );

    // 2. Compare-and-swap (`If-Match: "etag-1"` on line 9).
    let req_update = cfg
        .signed_request(
            &Method::PUT,
            &url,
            &[
                ("x-ms-blob-type", "BlockBlob"),
                ("content-type", "application/octet-stream"),
                ("if-match", "\"etag-1\""),
            ],
            Bytes::from_static(b"{\"run_epoch\":2}"),
            now,
        )
        .unwrap();
    let expected_sts_update = format!(
        "PUT\n\n\n15\n\napplication/octet-stream\n\n\n\"etag-1\"\n\n\n\nx-ms-blob-type:BlockBlob\nx-ms-date:{date}\nx-ms-version:2020-10-02\n/devstoreaccount1/devstoreaccount1/container/run/_goodfetch_fence.json"
    );
    let mut mac2 =
        Hmac::<Sha256>::new_from_slice(&BASE64.decode(key_b64.as_bytes()).unwrap()).unwrap();
    mac2.update(expected_sts_update.as_bytes());
    let expected_sig2 = BASE64.encode(&mac2.finalize().into_bytes());
    assert_eq!(
        req_update
            .headers()
            .get("authorization")
            .unwrap()
            .to_str()
            .unwrap(),
        format!("SharedKey devstoreaccount1:{expected_sig2}")
    );
}

#[test]
fn s3_get_conditional_put_and_paginated_list_round_trip() {
    let server = spawn_stub_http_server(vec![
        // 1. GET returns bytes + ETag
        (200, "ETag: \"v1\"\r\n".to_owned(), r#"{"run_epoch":1}"#.to_owned()),
        // 2. Conditional create -> 412 PreconditionFailed
        (
            412,
            "Content-Type: application/xml\r\n".to_owned(),
            "<Error><Code>PreconditionFailed</Code></Error>".to_owned(),
        ),
        // 3. Conditional update with If-Match -> 200 OK
        (200, "ETag: \"v2\"\r\n".to_owned(), String::new()),
        // 4. LIST page 1 (truncated)
        (
            200,
            "Content-Type: application/xml\r\n".to_owned(),
            "<ListBucketResult><IsTruncated>true</IsTruncated><NextContinuationToken>tok-2</NextContinuationToken><Contents><Key>p/a&amp;b/part-1.jsonl</Key></Contents></ListBucketResult>".to_owned(),
        ),
        // 5. LIST page 2 (final)
        (
            200,
            "Content-Type: application/xml\r\n".to_owned(),
            "<ListBucketResult><IsTruncated>false</IsTruncated><Contents><Key>p/a&amp;b/part-2.jsonl</Key></Contents></ListBucketResult>".to_owned(),
        ),
    ]);

    let resolved = default_resolved();
    let url = format!(
        "s3://test-bucket/p?endpoint=http://127.0.0.1:{}",
        server.port
    );
    let opened = Driver::from_sink_url_sync(
        Scheme::S3,
        &url,
        None,
        &resolved,
        None,
        Clock::system(),
        TaskOwner::root(BlockingPolicy::Inline).blocking_threads(),
    )
    .unwrap();
    let obj = ObjectLocation::new(Scheme::S3, "test-bucket", "p/_goodfetch_fence.json");

    let rt = goodfetch_test_support::real_time_runtime();
    let got = rt.block_on(opened.driver.get_object(&obj)).unwrap();
    assert_eq!(got.bytes.as_ref(), br#"{"run_epoch":1}"#);
    assert_eq!(got.version.etag.as_deref(), Some("\"v1\""));

    let create_err = rt
        .block_on(
            opened
                .driver
                .put_bytes(&obj, Bytes::from_static(b"{}"), PutCondition::Create),
        )
        .unwrap_err();
    assert!(matches!(
        create_err,
        StoreError::PreconditionFailed {
            store: StoreKind::S3
        }
    ));

    rt.block_on(opened.driver.put_bytes(
        &obj,
        Bytes::from_static(br#"{"run_epoch":2}"#),
        PutCondition::Update(got.version),
    ))
    .unwrap();

    let keys = rt
        .block_on(opened.driver.list_prefix("test-bucket", "p/"))
        .unwrap();
    assert_eq!(keys, vec!["p/a&b/part-1.jsonl", "p/a&b/part-2.jsonl"]);
    server.handle.join().unwrap();

    let calls = server.recorded.lock();
    assert_eq!(calls.len(), 5);
    assert_eq!(
        calls[1].headers.get("if-none-match").map(String::as_str),
        Some("*")
    );
    assert_eq!(
        calls[2].headers.get("if-match").map(String::as_str),
        Some("\"v1\"")
    );
    assert!(calls[3].target.contains("list-type=2"));
    assert!(calls[4].target.contains("continuation-token=tok-2"));
}

#[test]
fn gcs_get_falls_back_to_json_metadata_when_generation_header_absent_and_paginates_list() {
    let server = spawn_stub_http_server(vec![
        // 1. GET ?alt=media without x-goog-generation (fake-gcs-server behavior)
        (200, String::new(), r#"{"run_epoch":1}"#.to_owned()),
        // 2. Fallback GET JSON metadata
        (
            200,
            "Content-Type: application/json\r\n".to_owned(),
            r#"{"name":"p/fence","generation":"42","etag":"e42"}"#.to_owned(),
        ),
        // 3. Conditional update with ifGenerationMatch=42
        (
            200,
            "Content-Type: application/json\r\n".to_owned(),
            r#"{"generation":"43"}"#.to_owned(),
        ),
        // 4. LIST page 1
        (
            200,
            "Content-Type: application/json\r\n".to_owned(),
            r#"{"items":[{"name":"p/part-1.jsonl"}],"nextPageToken":"page-2"}"#.to_owned(),
        ),
        // 5. LIST page 2
        (
            200,
            "Content-Type: application/json\r\n".to_owned(),
            r#"{"items":[{"name":"p/part-2.jsonl"}]}"#.to_owned(),
        ),
    ]);

    let resolved = default_resolved();
    let url = format!(
        "gs://gcs-bucket/p?endpoint=http://127.0.0.1:{}",
        server.port
    );
    let opened = Driver::from_sink_url_sync(
        Scheme::Gs,
        &url,
        None,
        &resolved,
        None,
        Clock::system(),
        TaskOwner::root(BlockingPolicy::Inline).blocking_threads(),
    )
    .unwrap();
    let obj = ObjectLocation::new(Scheme::Gs, "gcs-bucket", "p/fence");

    let rt = goodfetch_test_support::real_time_runtime();
    let got = rt.block_on(opened.driver.get_object(&obj)).unwrap();
    assert_eq!(got.version.generation.as_deref(), Some("42"));
    assert_eq!(got.version.etag.as_deref(), Some("e42"));

    rt.block_on(opened.driver.put_bytes(
        &obj,
        Bytes::from_static(br#"{"run_epoch":2}"#),
        PutCondition::Update(got.version),
    ))
    .unwrap();

    let keys = rt
        .block_on(opened.driver.list_prefix("gcs-bucket", "p/"))
        .unwrap();
    assert_eq!(keys, vec!["p/part-1.jsonl", "p/part-2.jsonl"]);
    server.handle.join().unwrap();

    let calls = server.recorded.lock();
    assert_eq!(calls.len(), 5);
    assert!(calls[0].target.ends_with("?alt=media"));
    assert!(!calls[1].target.contains("alt=media"));
    assert!(calls[2].target.contains("ifGenerationMatch=42"));
    assert!(calls[4].target.contains("pageToken=page-2"));
    // Zero Authorization header when no credentials configured (zero IMDS probe).
    assert!(
        calls
            .iter()
            .all(|c| !c.headers.contains_key("authorization"))
    );
}

#[test]
fn azure_paginated_list_follows_next_marker() {
    let server = spawn_stub_http_server(vec![
        (
            200,
            "Content-Type: application/xml\r\n".to_owned(),
            "<EnumerationResults><Blobs><Blob><Name>p/part-1.jsonl</Name></Blob></Blobs><NextMarker>m2</NextMarker></EnumerationResults>".to_owned(),
        ),
        (
            200,
            "Content-Type: application/xml\r\n".to_owned(),
            "<EnumerationResults><Blobs><Blob><Name>p/part-2.jsonl</Name></Blob></Blobs><NextMarker/></EnumerationResults>".to_owned(),
        ),
    ]);

    let resolved = default_resolved();
    let url = format!(
        "az://container/p?endpoint=http://127.0.0.1:{}/devstoreaccount1&account=devstoreaccount1",
        server.port
    );
    let opened = Driver::from_sink_url_sync(
        Scheme::Az,
        &url,
        None,
        &resolved,
        None,
        Clock::system(),
        TaskOwner::root(BlockingPolicy::Inline).blocking_threads(),
    )
    .unwrap();
    let keys = goodfetch_test_support::real_time_runtime()
        .block_on(opened.driver.list_prefix("container", "p/"))
        .unwrap();
    server.handle.join().unwrap();

    assert_eq!(keys, vec!["p/part-1.jsonl", "p/part-2.jsonl"]);
    let calls = server.recorded.lock();
    assert_eq!(calls.len(), 2);
    assert!(calls[0].target.contains("restype=container"));
    assert!(calls[0].target.contains("comp=list"));
    assert!(calls[1].target.contains("marker=m2"));
}

#[test]
fn gcs_service_account_signs_rs256_jwt_exchanges_and_caches_token() {
    let server = spawn_stub_http_server(vec![
        // 1. Token exchange POST -> access token valid for 3600s
        (
            200,
            "Content-Type: application/json\r\n".to_owned(),
            r#"{"access_token":"tok-cached-1","expires_in":3600,"token_type":"Bearer"}"#.to_owned(),
        ),
        // 2. First GCS upload reuses tok-cached-1
        (
            200,
            "Content-Type: application/json\r\n".to_owned(),
            "{}".to_owned(),
        ),
        // 3. Second GCS upload reuses tok-cached-1 WITHOUT another token POST
        (
            200,
            "Content-Type: application/json\r\n".to_owned(),
            "{}".to_owned(),
        ),
    ]);

    let token_uri = format!("http://127.0.0.1:{}/oauth2/token", server.port);
    let sa_json = serde_json::json!({
        "type": "service_account",
        "client_email": "sink@goodfetch.iam.gserviceaccount.com",
        "private_key": TEST_SERVICE_ACCOUNT_PEM,
        "private_key_id": "key-1",
        "token_uri": token_uri,
    })
    .to_string();

    // Verify RS256 signature cryptographically first.
    let parsed_sa = ServiceAccountAuth::parse(&sa_json).unwrap();
    let jwt = parsed_sa
        .sign_assertion(SystemTime::UNIX_EPOCH + Duration::from_secs(1_764_000_000))
        .unwrap();
    let parts: Vec<&str> = jwt.expose_secret().split('.').collect();
    assert_eq!(parts.len(), 3);
    let rs256 = crate::tls::ring_provider()
        .signature_verification_algorithms
        .mapping
        .iter()
        .find(|(scheme, _)| *scheme == SignatureScheme::RSA_PKCS1_SHA256)
        .unwrap()
        .1[0];
    rs256
        .verify_signature(
            &BASE64
                .decode(TEST_SERVICE_ACCOUNT_PUB_DER.as_bytes())
                .unwrap(),
            format!("{}.{}", parts[0], parts[1]).as_bytes(),
            &BASE64URL_NOPAD.decode(parts[2].as_bytes()).unwrap(),
        )
        .expect("RS256 JWT signature must verify");
    let claims: serde_json::Value =
        serde_json::from_slice(&BASE64URL_NOPAD.decode(parts[1].as_bytes()).unwrap()).unwrap();
    assert_eq!(
        claims["scope"],
        "https://www.googleapis.com/auth/devstorage.read_write"
    );
    assert_eq!(claims["aud"], token_uri);

    let mut sink_url = ::url::Url::parse("gs://bucket/prefix").unwrap();
    sink_url
        .query_pairs_mut()
        .append_pair("endpoint", &format!("http://127.0.0.1:{}", server.port))
        .append_pair("service_account_key", &sa_json);
    let resolved = default_resolved();
    let opened = Driver::from_sink_url_sync(
        Scheme::Gs,
        sink_url.as_str(),
        None,
        &resolved,
        None,
        Clock::system(),
        TaskOwner::root(BlockingPolicy::Inline).blocking_threads(),
    )
    .unwrap();
    let obj = ObjectLocation::new(Scheme::Gs, "bucket", "prefix/a.jsonl");

    let rt = goodfetch_test_support::real_time_runtime();
    rt.block_on(
        opened
            .driver
            .put_bytes(&obj, Bytes::from_static(b"1"), PutCondition::Overwrite),
    )
    .unwrap();
    rt.block_on(
        opened
            .driver
            .put_bytes(&obj, Bytes::from_static(b"2"), PutCondition::Overwrite),
    )
    .unwrap();
    server.handle.join().unwrap();

    let calls = server.recorded.lock();
    assert_eq!(
        calls.len(),
        3,
        "token must be exchanged once and cached for subsequent requests"
    );
    assert_eq!(calls[0].method, "POST");
    assert_eq!(calls[0].target, "/oauth2/token");
    assert!(
        String::from_utf8_lossy(&calls[0].body)
            .contains("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer")
    );
    assert_eq!(
        calls[1].headers.get("authorization").map(String::as_str),
        Some("Bearer tok-cached-1")
    );
    assert_eq!(
        calls[2].headers.get("authorization").map(String::as_str),
        Some("Bearer tok-cached-1")
    );
}

#[test]
fn sink_endpoint_urls_resolves_defaults_custom_and_token_uri_and_fails_closed() {
    let s3_default = sink_endpoint_urls("s3://bucket/prefix?region=eu-west-1").unwrap();
    assert_eq!(
        s3_default
            .iter()
            .map(::url::Url::as_str)
            .collect::<Vec<_>>(),
        vec!["https://s3.eu-west-1.amazonaws.com/"]
    );

    let gcs_default = sink_endpoint_urls("gs://bucket/prefix").unwrap();
    assert_eq!(
        gcs_default
            .iter()
            .map(::url::Url::as_str)
            .collect::<Vec<_>>(),
        vec!["https://storage.googleapis.com/"]
    );

    let sa_json = serde_json::json!({
        "type": "service_account",
        "client_email": "sink@goodfetch.iam.gserviceaccount.com",
        "private_key": TEST_SERVICE_ACCOUNT_PEM,
        "token_uri": "http://127.0.0.1:9999/token",
    })
    .to_string();
    let mut gcs_sa_url = ::url::Url::parse("gs://bucket/prefix").unwrap();
    gcs_sa_url
        .query_pairs_mut()
        .append_pair("service_account_key", &sa_json);
    let gcs_sa_urls = sink_endpoint_urls(gcs_sa_url.as_str()).unwrap();
    assert_eq!(
        gcs_sa_urls
            .iter()
            .map(::url::Url::as_str)
            .collect::<Vec<_>>(),
        vec![
            "https://storage.googleapis.com/",
            "http://127.0.0.1:9999/token",
        ]
    );

    let az_default = sink_endpoint_urls("az://myacct:a2V5@container/prefix").unwrap();
    assert_eq!(
        az_default
            .iter()
            .map(::url::Url::as_str)
            .collect::<Vec<_>>(),
        vec!["https://myacct.blob.core.windows.net/"]
    );

    // Fail closed on malformed endpoint, non-HTTP endpoint, missing Azure account, invalid SA JSON.
    assert!(sink_endpoint_urls("s3://bucket?endpoint=not-a-url").is_err());
    assert!(sink_endpoint_urls("s3://bucket?endpoint=ftp://example.com").is_err());
    assert!(sink_endpoint_urls("az://container/prefix").is_err());
    assert!(sink_endpoint_urls("gs://bucket?service_account_key=not-json").is_err());
}

#[test]
fn object_storage_driver_defaults_preserve_empty_version_and_reject_update_without_metadata() {
    let resolved = default_resolved();
    let opened = Driver::from_sink_url_sync(
        Scheme::S3,
        "s3://bucket/p?endpoint=http://127.0.0.1:9",
        None,
        &resolved,
        None,
        Clock::system(),
        TaskOwner::root(BlockingPolicy::Inline).blocking_threads(),
    )
    .unwrap();
    let obj = ObjectLocation::new(Scheme::S3, "bucket", "p/fence");
    let err = goodfetch_test_support::real_time_runtime()
        .block_on(opened.driver.put_bytes(
            &obj,
            Bytes::from_static(b"{}"),
            PutCondition::Update(ObjectVersion::default()),
        ))
        .unwrap_err();
    assert!(matches!(
        err,
        StoreError::ConditionalUnsupported {
            store: StoreKind::S3
        }
    ));
}
