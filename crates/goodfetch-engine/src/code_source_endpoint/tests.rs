//! Unit tests for `CodeSourceEndpoint` per-entry effective-layer egress
//! classification, cached `Trust`, HTTP delivery, and `Alpn::Unnamed` IMAP TLS
//! streams (ADR 0017, 2026-12-28 amendment; ticket #5216).
#![expect(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "unit tests bind local loopback stand-in servers and write temporary PEM fixtures"
)]

use std::sync::Arc;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::egress::EgressRule;
use goodfetch_protocol::settings::SettingsLayer;
use hyper::body::Bytes;
use rstest::rstest;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::{CodeSourceEndpoint, CodeSourceHttpRequest, HttpMethod, effective_policy};
use crate::clock::Clock;
use crate::egress::EndpointPolicy;
use crate::http_client::WholeFailure;
use crate::settings::{Layers, Resolved, Values, resolve};
use crate::tasks::{BlockingPolicy, TaskOwner};

fn code_source_entry(name: &str, url: &str) -> serde_json::Map<String, Value> {
    let Value::Object(map) = json!({
        "code_sources": {
            name: {
                "kind": {
                    "type": "endpoint",
                    "url": url,
                }
            }
        }
    }) else {
        unreachable!("json object");
    };
    map
}

fn resolved_with_layer(
    layer: SettingsLayer,
    source_name: &str,
    no_private_endpoints: bool,
    exposed_daemon: bool,
) -> Resolved {
    let mut layers = Layers::default();
    if no_private_endpoints {
        let Value::Object(policy_obj) = json!({
            "egress": { "no_private_endpoints": true }
        }) else {
            unreachable!("json object");
        };
        layers.operator_policy.settings =
            Values::read(SettingsLayer::OperatorPolicy, &policy_obj, Product::Collie).unwrap();
    }

    let entry = code_source_entry(source_name, "https://codes.example/latest");
    let values = Values::read(layer, &entry, Product::Collie).unwrap();
    match layer {
        SettingsLayer::OperatorPolicy => {
            let mut merged = serde_json::Map::new();
            if no_private_endpoints {
                merged.insert("egress".to_owned(), json!({ "no_private_endpoints": true }));
            }
            merged.insert(
                "code_sources".to_owned(),
                entry.get("code_sources").unwrap().clone(),
            );
            layers.operator_policy.settings =
                Values::read(SettingsLayer::OperatorPolicy, &merged, Product::Collie).unwrap();
        }
        SettingsLayer::UserConfiguration => layers.user_configuration = values,
        SettingsLayer::GroupMember => layers.group_member = values,
        SettingsLayer::ProjectConfiguration => layers.project_configuration = values,
        SettingsLayer::Run => layers.run = values,
        other => panic!("unexpected layer in test: {other:?}"),
    }

    let resolved = resolve(&layers, Product::Collie, Product::Collie).unwrap();
    if exposed_daemon {
        resolved.opened_on_an_exposed_daemon()
    } else {
        resolved
    }
}

/// Per-entry effective-layer egress classification:
/// - OperatorPolicy, UserConfiguration, GroupMember, and local
///   ProjectConfiguration obey `egress.no_private_endpoints`;
/// - Run-layer entries and ProjectConfiguration entries on an Exposed Daemon
///   always enforce `EndpointPolicy::new(true)` even when
///   `egress.no_private_endpoints` is `false`.
#[rstest]
#[case::operator_policy_allows_private(SettingsLayer::OperatorPolicy, false, false, false)]
#[case::operator_policy_respects_no_private(SettingsLayer::OperatorPolicy, true, false, true)]
#[case::user_config_allows_private(SettingsLayer::UserConfiguration, false, false, false)]
#[case::user_config_respects_no_private(SettingsLayer::UserConfiguration, true, false, true)]
#[case::local_project_config_allows_private(
    SettingsLayer::ProjectConfiguration,
    false,
    false,
    false
)]
#[case::local_project_config_respects_no_private(
    SettingsLayer::ProjectConfiguration,
    true,
    false,
    true
)]
#[case::exposed_project_config_always_refuses_private(
    SettingsLayer::ProjectConfiguration,
    false,
    true,
    true
)]
#[case::run_layer_always_refuses_private(SettingsLayer::Run, false, false, true)]
#[case::run_layer_exposed_always_refuses_private(SettingsLayer::Run, false, true, true)]
fn per_entry_layer_and_exposed_daemon_select_endpoint_policy(
    #[case] layer: SettingsLayer,
    #[case] no_private_endpoints: bool,
    #[case] exposed_daemon: bool,
    #[case] expected_no_private: bool,
) {
    let settings = resolved_with_layer(layer, "inbox", no_private_endpoints, exposed_daemon);
    let blocking = TaskOwner::root(BlockingPolicy::Inline).blocking_threads();
    let endpoint = CodeSourceEndpoint::of(&settings, "inbox", Clock::system(), blocking, None);
    assert_eq!(
        endpoint.policy().no_private_endpoints(),
        expected_no_private
    );
}

/// Pure layer-policy table covers layers that settings resolution itself
/// rejects (`GroupMember`, `Recipe`, `Default`, `None`) so the fail-closed
/// policy rule holds uniformly.
#[rstest]
#[case::group_member_allows_private(Some(SettingsLayer::GroupMember), false, false, false)]
#[case::group_member_respects_no_private(Some(SettingsLayer::GroupMember), false, true, true)]
#[case::recipe_always_refuses_private(Some(SettingsLayer::Recipe), false, false, true)]
#[case::default_always_refuses_private(Some(SettingsLayer::Default), false, false, true)]
#[case::missing_layer_always_refuses_private(None, false, false, true)]
fn effective_policy_handles_all_settings_layers(
    #[case] layer: Option<SettingsLayer>,
    #[case] exposed_daemon: bool,
    #[case] no_private_endpoints: bool,
    #[case] expected_no_private: bool,
) {
    let policy = effective_policy(
        layer,
        exposed_daemon,
        EndpointPolicy::new(no_private_endpoints),
    );
    assert_eq!(policy.no_private_endpoints(), expected_no_private);
}

/// Two entries in the same `Resolved` snapshot are classified independently:
/// a UserConfiguration entry obeys `egress.no_private_endpoints` (`false`),
/// while a Run-layer entry unconditionally refuses private addresses.
#[test]
fn per_entry_classification_isolates_user_and_run_code_sources() {
    let user_map = code_source_entry("corp", "http://127.0.0.1:8080/codes");
    let run_map = code_source_entry("ephemeral", "http://127.0.0.1:8080/codes");
    let layers = Layers {
        user_configuration: Values::read(
            SettingsLayer::UserConfiguration,
            &user_map,
            Product::Collie,
        )
        .unwrap(),
        run: Values::read(SettingsLayer::Run, &run_map, Product::Collie).unwrap(),
        ..Layers::default()
    };
    let settings = resolve(&layers, Product::Collie, Product::Collie).unwrap();
    let blocking = TaskOwner::root(BlockingPolicy::Inline).blocking_threads();

    let corp = CodeSourceEndpoint::of(&settings, "corp", Clock::system(), blocking.clone(), None);
    let ephemeral = CodeSourceEndpoint::of(&settings, "ephemeral", Clock::system(), blocking, None);

    assert!(!corp.policy().no_private_endpoints());
    assert!(ephemeral.policy().no_private_endpoints());
}

/// A Run-layer code source refuses loopback, cloud-metadata, and zone-ID URLs
/// with `WholeFailure::Refused` even when `egress.no_private_endpoints` is
/// `false`, and a configuration-layer entry ignores restrictive page
/// `egress.allowed_domains` when connecting.
#[test]
fn run_layer_refuses_private_and_zone_id_while_config_layer_ignores_page_domain_policy() {
    goodfetch_test_support::runtime().block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let body = r#"{"code":"123456"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        });

        let Value::Object(user_obj) = json!({
            "code_sources": {
                "corp": {
                    "kind": { "type": "endpoint", "url": format!("http://{addr}/codes") }
                }
            }
        }) else {
            unreachable!();
        };
        let Value::Object(run_obj) = json!({
            "egress": {
                "allowed_domains": ["only-page.example"]
            },
            "code_sources": {
                "run_src": {
                    "kind": { "type": "endpoint", "url": format!("http://{addr}/codes") }
                }
            }
        }) else {
            unreachable!();
        };
        let layers = Layers {
            user_configuration: Values::read(
                SettingsLayer::UserConfiguration,
                &user_obj,
                Product::Collie,
            )
            .unwrap(),
            run: Values::read(SettingsLayer::Run, &run_obj, Product::Collie).unwrap(),
            ..Layers::default()
        };
        let settings = resolve(&layers, Product::Collie, Product::Collie).unwrap();
        let blocking = TaskOwner::root(BlockingPolicy::Inline).blocking_threads();

        // Run-layer entry unconditionally refuses loopback, metadata, and zone-ID targets.
        let run_ep = CodeSourceEndpoint::of(
            &settings,
            "run_src",
            Clock::system(),
            blocking.clone(),
            None,
        );
        for target in [
            format!("http://{addr}/codes"),
            "http://169.254.169.254/latest/meta-data/".to_owned(),
            "http://[fe80::1%25lo0]/codes".to_owned(),
        ] {
            let err = run_ep
                .send(
                    CodeSourceHttpRequest {
                        method: HttpMethod::Get,
                        url: &target,
                        headers: &[],
                        body: None,
                    },
                    64 * 1024,
                )
                .await
                .expect_err("run-layer code source must refuse private/metadata/zone-ID target");
            assert!(
                matches!(
                    err,
                    WholeFailure::Refused(ref r)
                        if matches!(r.rule, EgressRule::PrivateAddress | EgressRule::DomainPolicy)
                ),
                "expected WholeFailure::Refused for {target}, got {err:?}"
            );
        }

        // Run-layer open_tcp also refuses loopback.
        let tcp_err = run_ep
            .open_tcp(
                &format!("imap://127.0.0.1:{}", addr.port()),
                "127.0.0.1",
                addr.port(),
            )
            .await
            .expect_err("run-layer IMAP must refuse loopback");
        assert!(
            matches!(tcp_err, WholeFailure::Refused(ref r) if r.rule == EgressRule::PrivateAddress),
            "expected Refused(PrivateAddress), got {tcp_err:?}"
        );

        // User-layer entry ignores restrictive page `egress.allowed_domains` and succeeds.
        let corp_ep = CodeSourceEndpoint::of(&settings, "corp", Clock::system(), blocking, None);
        let resp = corp_ep
            .send(
                CodeSourceHttpRequest {
                    method: HttpMethod::Get,
                    url: &format!("http://{addr}/codes"),
                    headers: &[],
                    body: None,
                },
                64 * 1024,
            )
            .await
            .expect("user-layer code source must succeed despite page allowed_domains");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, Bytes::from_static(br#"{"code":"123456"}"#));

        server.abort();
    });
}

/// `open_tls` advertises `Alpn::Unnamed` (no ALPN protocol) so IMAP servers
/// do not negotiate HTTP/1.1 or h2, honors `network.resolve` and cached
/// `tls.trusted_cas` after `preload_trust()`.
#[test]
fn open_tls_uses_alpn_unnamed_with_resolve_and_cached_trusted_cas() {
    goodfetch_test_support::runtime().block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let ca_path = dir.path().join("imap-ca.pem");
        let cert =
            rcgen::generate_simple_self_signed(vec!["imap.proving.test".to_owned()]).unwrap();
        std::fs::write(&ca_path, cert.cert.pem()).unwrap();

        let cert_der = rustls::pki_types::CertificateDer::from(cert.cert.der().to_vec());
        let key_der = rustls::pki_types::PrivateKeyDer::Pkcs8(
            rustls::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()),
        );
        let mut server_config = rustls::ServerConfig::builder_with_provider(Arc::new(
            goodfetch_test_support::ring_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .unwrap();
        // Server offers h2 and http/1.1; client must offer NO ALPN so none is negotiated.
        server_config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut tls = acceptor.accept(tcp).await.unwrap();
            tls.write_all(b"* OK imap-tls ready\r\n").await.unwrap();
            tls.flush().await.unwrap();
            tls.shutdown().await.unwrap();
        });

        let Value::Object(user_obj) = json!({
            "network": {
                "resolve": {
                    "imap.proving.test": ["127.0.0.1"]
                }
            },
            "tls": {
                "trusted_cas": {
                    "imap.proving.test": [ca_path.to_str().unwrap()]
                }
            },
            "code_sources": {
                "mail": {
                    "kind": {
                        "type": "imap",
                        "host": "imap.proving.test",
                        "port": port,
                        "username": "env:U",
                        "password": "env:P"
                    }
                }
            }
        }) else {
            unreachable!();
        };
        let layers = Layers {
            user_configuration: Values::read(
                SettingsLayer::UserConfiguration,
                &user_obj,
                Product::Collie,
            )
            .unwrap(),
            ..Layers::default()
        };
        let settings = resolve(&layers, Product::Collie, Product::Collie).unwrap();
        let blocking = TaskOwner::root(BlockingPolicy::Inline).blocking_threads();
        let endpoint = CodeSourceEndpoint::of(&settings, "mail", Clock::system(), blocking, None);

        // Pre-load trust, then delete the CA file to prove cached Trust is reused.
        endpoint.preload_trust().await;
        std::fs::remove_file(&ca_path).unwrap();

        let mut stream = endpoint
            .open_tls(
                &format!("imaps://imap.proving.test:{port}"),
                "imap.proving.test",
                port,
            )
            .await
            .expect("open_tls must succeed with network.resolve and cached trusted_cas");
        assert!(stream.is_secure());
        assert_eq!(
            stream.alpn_protocol(),
            None,
            "IMAP TLS stream must not advertise ALPN"
        );

        let mut greeting = String::new();
        stream.read_to_string(&mut greeting).await.unwrap();
        assert_eq!(greeting, "* OK imap-tls ready\r\n");

        let _ = server.await;
    });
}
