//! Secrets typed into fields, Secret placeholders in route overrides, and
//! domain-bound `session.http_credentials` (ADR 0092; ticket #733) against
//! pinned real Chrome for Testing on the local Proving ground and local
//! loopback HTTP/HTTPS stand-in servers:
//! - `locator.fill` with `secret` types into a real `<input type="password">`
//!   on its bound domain, refuses with `secret_domain_not_allowed` on another
//!   origin without typing, and keeps the password canary out of responses;
//! - `route.continue` with `secret_headers` sends the resolved header to the
//!   bound domain and drops it on a real 302 redirect hop to another domain;
//! - `session.http_credentials` answers real HTTPS Basic and Digest 401
//!   challenges on listed domains, refuses plain HTTP (`plain_http`), refuses
//!   `tls.accept_invalid_certs` and `page.lend` (`other_code_may_read`),
//!   leaves unlisted domains unanswered, and masks Basic base64 everywhere;
//! - a Client acting for a model setting `session.http_credentials` receives
//!   `setting_locked`.
#![expect(
    clippy::disallowed_types,
    reason = "integration test local HTTP/HTTPS auth servers bind loopback sockets and record requests outside production lock order (ADR 0060)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "real Chrome for Testing and local loopback servers run in real time (ADR 0060)"
)]
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#![expect(
    clippy::unwrap_used,
    reason = "test code, where STYLE.md allows unwrap; Clippy's test exemption does not reach integration-test helpers"
)]
#![expect(
    clippy::too_many_lines,
    reason = "each integration test drives one multi-step JSON-RPC scenario end to end"
)]

use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use goodfetch_engine::clock::Clock;
use goodfetch_engine::transport::{self, Network};
use goodfetch_recording_gate::RecordingGate;
use goodfetch_test_support::{
    Canaries, CertifiedFakeCdp, CertifiedFakeCdpWs, Output, ProvingGround, SecretKind, TestEnv,
    browser_cache,
};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

use crate::handler_page::{
    RealRpcClient, dependencies, proving_ground_settings, real_collie_engine,
};

const RUN: &str = "secrets-and-auth";
const BOUND_HOST: &str = "2.navigation.test";
const BOUND_DOMAIN: &str = "navigation.test";
const OTHER_HOST: &str = "1.access.test";

fn real_runtime() -> tokio::runtime::Runtime {
    goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: the runtime starts")
}

#[derive(Clone, Debug)]
struct RecordedHttpRequest {
    host: String,
    path: String,
    headers: Vec<(String, String)>,
}

impl RecordedHttpRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn parse_http_head(raw: &str) -> (String, String, Vec<(String, String)>) {
    let head = raw.split("\r\n\r\n").next().unwrap_or(raw);
    let mut lines = head.lines();
    let req_line = lines.next().unwrap_or("");
    let path = req_line.split_whitespace().nth(1).unwrap_or("/").to_owned();
    let mut headers = Vec::new();
    let mut host = String::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_owned();
            if key == "host" {
                val.split(':').next().unwrap_or(&val).clone_into(&mut host);
            }
            headers.push((key, val));
        }
    }
    (host, path, headers)
}

fn build_auth_response(
    path: &str,
    auth: Option<&str>,
    expected_basic: &str,
) -> (u16, String, Vec<(String, String)>, &'static str) {
    if path.starts_with("/digest") {
        if let Some(hdr) = auth
            && hdr.starts_with("Digest ")
            && hdr.contains("username=\"alice\"")
        {
            return (
                200,
                "OK".to_owned(),
                vec![("x-echo-authorization".to_owned(), hdr.to_owned())],
                "<html><body>digest-ok</body></html>",
            );
        }
        return (
            401,
            "Unauthorized".to_owned(),
            vec![(
                "WWW-Authenticate".to_owned(),
                "Digest realm=\"Restricted\", nonce=\"gf-nonce-001\", qop=\"auth\"".to_owned(),
            )],
            "",
        );
    }
    if let Some(hdr) = auth
        && hdr == expected_basic
    {
        return (
            200,
            "OK".to_owned(),
            vec![("x-echo-authorization".to_owned(), hdr.to_owned())],
            "<html><body>basic-ok</body></html>",
        );
    }
    (
        401,
        "Unauthorized".to_owned(),
        vec![(
            "WWW-Authenticate".to_owned(),
            "Basic realm=\"Restricted\"".to_owned(),
        )],
        "",
    )
}

async fn spawn_https_auth_server(
    hosts: Vec<String>,
    expected_basic: String,
) -> (
    u16,
    String,
    Arc<Mutex<Vec<RecordedHttpRequest>>>,
    tokio::task::JoinHandle<()>,
) {
    let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let ca_pem = ca_cert.pem();
    let ca_issuer = rcgen::Issuer::from_params(&ca_params, &ca_key);

    let leaf_params = rcgen::CertificateParams::new(hosts).unwrap();
    let leaf_key = rcgen::KeyPair::generate().unwrap();
    let leaf_cert = leaf_params.signed_by(&leaf_key, &ca_issuer).unwrap();

    let cert_der = rustls::pki_types::CertificateDer::from(leaf_cert.der().to_vec());
    let ca_der = rustls::pki_types::CertificateDer::from(ca_cert.der().to_vec());
    let key_der = rustls::pki_types::PrivateKeyDer::Pkcs8(
        rustls::pki_types::PrivatePkcs8KeyDer::from(leaf_key.serialize_der()),
    );
    #[expect(
        deprecated,
        reason = "rustls 0.23.48 deprecated ring::default_provider for lacking post-quantum algorithms; workspace uses ring rather than aws-lc-rs"
    )]
    let server_config = Arc::new(
        rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der, ca_der], key_der)
        .unwrap(),
    );
    let acceptor = tokio_rustls::TlsAcceptor::from(server_config);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_task = Arc::clone(&seen);
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            let seen = Arc::clone(&seen_task);
            let expected = expected_basic.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(stream).await else {
                    return;
                };
                let mut buf = vec![0u8; 16_384];
                loop {
                    let Ok(n) = tls.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let raw = String::from_utf8_lossy(&buf[..n]);
                    let (host, path, headers) = parse_http_head(&raw);
                    let auth = headers
                        .iter()
                        .find(|(k, _)| k == "authorization")
                        .map(|(_, v)| v.clone());
                    seen.lock().unwrap().push(RecordedHttpRequest {
                        host,
                        path: path.clone(),
                        headers,
                    });
                    let (status, reason, extra_headers, body) =
                        build_auth_response(&path, auth.as_deref(), &expected);
                    let mut resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: keep-alive\r\n",
                        body.len()
                    );
                    for (k, v) in extra_headers {
                        let _ = write!(resp, "{k}: {v}\r\n");
                    }
                    resp.push_str("\r\n");
                    resp.push_str(body);
                    if tls.write_all(resp.as_bytes()).await.is_err() || tls.flush().await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (port, ca_pem, seen, task)
}

async fn spawn_plain_http_auth_server() -> (
    u16,
    Arc<Mutex<Vec<RecordedHttpRequest>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_task = Arc::clone(&seen);
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let seen = Arc::clone(&seen_task);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let raw = String::from_utf8_lossy(&buf[..n]);
                let (host, path, headers) = parse_http_head(&raw);
                seen.lock().unwrap().push(RecordedHttpRequest {
                    host,
                    path,
                    headers,
                });
                let body = "<html><body>plain-401</body></html>";
                let resp = format!(
                    "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"Restricted\"\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (port, seen, task)
}

fn write_trusted_cas_config(home: &std::path::Path, hosts: &[&str], ca_pem: &str) {
    let ca_path = home.join("test-auth-ca.pem");
    std::fs::write(&ca_path, ca_pem).unwrap();
    let config_dir = home.join("0.0");
    std::fs::create_dir_all(&config_dir).unwrap();
    let ca_str = ca_path.display().to_string().replace('\\', "\\\\");
    let mut toml = String::from("version = \"0.1\"\n\n[settings.tls.trusted_cas]\n");
    for host in hosts {
        let _ = writeln!(toml, "\"{host}\" = [\"{ca_str}\"]");
    }
    std::fs::write(config_dir.join("configuration.toml"), toml).unwrap();
}

/// Covers: story:5-84, operation:locator.fill, error:secret_domain_not_allowed
#[test]
fn secret_fill_types_on_bound_domain_and_refuses_other_origin_without_leaking_canary() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 733).expect("the Proving ground starts");
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let mut canaries = Canaries::new(env.seed());
    let password = canaries.plant(SecretKind::TypedPassword).value().to_owned();
    let engine = real_collie_engine(RecordingGate::new());

    let mut base = Map::new();
    base.insert(
        "secrets".to_owned(),
        json!({
            "placeholders": {
                "site_pw": {
                    "reference": "env:LOGIN_PW",
                    "domains": [BOUND_DOMAIN]
                }
            }
        }),
    );
    let settings = proving_ground_settings(&proving_ground, base);
    let bound_url = proving_ground.url(BOUND_HOST, "/");
    let other_url = proving_ground.url(OTHER_HOST, "/");

    let (filled_bytes, refused_bytes) = real_runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = RealRpcClient::connect(&dialer, "rust").await;
            client
                .call("run.start", &json!({ "run_id": RUN, "settings": settings }))
                .await;
            let session = client
                .call("run.new_session", &json!({ "run_id": RUN }))
                .await;
            let page = client
                .call(
                    "session.new_page",
                    &json!({ "session_id": session["session_id"] }),
                )
                .await;
            let page_id = page["page_id"].as_str().unwrap().to_owned();

            // 1. Bound domain: types the resolved secret into real Chromium <input id="password">.
            client
                .call("page.goto", &json!({ "page_id": page_id, "url": bound_url }))
                .await;
            client
                .call(
                    "page.evaluate",
                    &json!({
                        "page_id": page_id,
                        "function": "() => { document.body.innerHTML = '<input id=\"password\" type=\"password\">'; }"
                    }),
                )
                .await;
            let filled = client
                .call(
                    "locator.fill",
                    &json!({
                        "locator": { "page_id": page_id, "selector": "#password" },
                        "value": "",
                        "secret": "site_pw",
                    }),
                )
                .await;
            let typed = client
                .call(
                    "page.evaluate",
                    &json!({
                        "page_id": page_id,
                        "function": "() => ({ raw: document.getElementById('password').value, codes: Array.from(document.getElementById('password').value).map(c => c.charCodeAt(0)) })"
                    }),
                )
                .await;
            // The engine's Mask replaces the canary in JSON-RPC responses with `%site_pw%`,
            // while the UTF-16 code units prove real Chromium received every exact byte.
            assert_eq!(typed["value"]["raw"], json!("%site_pw%"));
            let expected_codes: Vec<u16> = password.encode_utf16().collect();
            assert_eq!(typed["value"]["codes"], json!(expected_codes));

            // 2. Different origin: refused with secret_domain_not_allowed, nothing typed.
            client
                .call("page.goto", &json!({ "page_id": page_id, "url": other_url }))
                .await;
            client
                .call(
                    "page.evaluate",
                    &json!({
                        "page_id": page_id,
                        "function": "() => { document.body.innerHTML = '<input id=\"password\" type=\"password\">'; }"
                    }),
                )
                .await;
            let refused = client
                .ask(
                    "locator.fill",
                    &json!({
                        "locator": { "page_id": page_id, "selector": "#password" },
                        "value": "",
                        "secret": "site_pw",
                    }),
                )
                .await;
            assert_eq!(
                refused["error"]["data"]["code"],
                json!("secret_domain_not_allowed"),
                "{refused}"
            );
            let untyped = client
                .call(
                    "page.evaluate",
                    &json!({
                        "page_id": page_id,
                        "function": "() => document.getElementById('password').value"
                    }),
                )
                .await;
            assert_eq!(untyped["value"], json!(""));

            // 3. Passing both `value` and `secret` is rejected with invalid_params.
            let both = client
                .ask(
                    "locator.fill",
                    &json!({
                        "locator": { "page_id": page_id, "selector": "#password" },
                        "value": "plain",
                        "secret": "site_pw",
                    }),
                )
                .await;
            assert_eq!(both["error"]["code"], json!(-32602), "{both}");

            client.call("run.finish", &json!({ "run_id": RUN })).await;
            client.close().await;
            (
                filled.to_string().into_bytes(),
                refused.to_string().into_bytes(),
            )
        };
        let mut deps = dependencies(env.home(), &cache, Clock::system());
        deps.environment
            .insert("LOGIN_PW".into(), password.clone().into());
        let (ended, out) =
            tokio::join!(engine.run_attached(Network::InMemory(network), deps), driver);
        ended.unwrap();
        out
    });

    // 4. Canary oracle: no password canary in responses or Run files.
    let leaks = canaries
        .leaks(&[
            Output::Read {
                name: "fill_reply",
                bytes: &filled_bytes,
            },
            Output::Read {
                name: "refused_reply",
                bytes: &refused_bytes,
            },
            Output::Path(env.home()),
        ])
        .unwrap();
    assert!(leaks.is_empty(), "password canary leaked: {leaks:?}");
}

/// Covers: story:5-84, operation:route.continue
#[test]
fn route_override_secret_headers_reach_bound_domain_and_drop_on_redirect() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let mut canaries = Canaries::new(env.seed());
    let token = canaries.plant(SecretKind::TypedPassword).value().to_owned();
    let engine = real_collie_engine(RecordingGate::new());

    real_runtime().block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen: Arc<Mutex<Vec<RecordedHttpRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_server = Arc::clone(&seen);
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let seen = Arc::clone(&seen_server);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let raw = String::from_utf8_lossy(&buf[..n]);
                    let (host, path, headers) = parse_http_head(&raw);
                    seen.lock().unwrap().push(RecordedHttpRequest {
                        host: host.clone(),
                        path: path.clone(),
                        headers,
                    });
                    let resp = if path == "/start" {
                        format!(
                            "HTTP/1.1 302 Found\r\nLocation: http://other.test:{port}/landed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                    } else {
                        let body = "<html><body>landed</body></html>";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    };
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = RealRpcClient::connect(&dialer, "rust").await;
            client
                .call(
                    "run.start",
                    &json!({
                        "run_id": RUN,
                        "settings": {
                            "egress": {
                                "allowed_domains": ["login.test", "other.test"],
                                "private_ranges": ["api.login.test", "other.test"]
                            },
                            "network": {
                                "resolve": {
                                    "api.login.test": ["127.0.0.1"],
                                    "other.test": ["127.0.0.1"]
                                }
                            },
                            "secrets.placeholders": {
                                "api_key": {
                                    "reference": "env:API_TOKEN",
                                    "domains": ["login.test"]
                                }
                            }
                        }
                    }),
                )
                .await;
            let session = client
                .call("run.new_session", &json!({ "run_id": RUN }))
                .await;
            let page = client
                .call(
                    "session.new_page",
                    &json!({ "session_id": session["session_id"] }),
                )
                .await;
            let page_id = page["page_id"].as_str().unwrap().to_owned();

            // Arm route on api.login.test/start adding secret_headers.
            let _route_id = client
                .start(
                    "page.route",
                    &json!({
                        "page_id": page_id,
                        "url": { "kind": "glob", "pattern": "**/start" }
                    }),
                )
                .await;

            let goto_id = client
                .start(
                    "page.goto",
                    &json!({
                        "page_id": page_id,
                        "url": format!("http://api.login.test:{port}/start")
                    }),
                )
                .await;
            let route_req = client.next_request("route.handle").await;
            let route_id = route_req["params"]["route_id"].as_str().unwrap().to_owned();
            client
                .call(
                    "route.continue",
                    &json!({
                        "route_id": route_id,
                        "secret_headers": {
                            "X-Api-Key": { "form": "value", "placeholder": "api_key", "prefix": "Bearer " }
                        }
                    }),
                )
                .await;
            client.reply(&route_req["id"], json!({})).await;
            let went = client.answer(goto_id).await;
            assert!(went.get("result").is_some(), "redirect goto failed: {went}");

            client.call("run.finish", &json!({ "run_id": RUN })).await;
            client.close().await;
        };
        let mut deps = dependencies(env.home(), &cache, Clock::system());
        deps.environment
            .insert("API_TOKEN".into(), token.clone().into());
        let (ended, ()) =
            tokio::join!(engine.run_attached(Network::InMemory(network), deps), driver);
        ended.unwrap();
        server.abort();

        let recorded = seen.lock().unwrap().clone();
        let first = recorded
            .iter()
            .find(|r| r.host == "api.login.test" && r.path == "/start")
            .unwrap_or_else(|| panic!("missing /start request: {recorded:?}"));
        assert_eq!(
            first.header("x-api-key"),
            Some(format!("Bearer {token}").as_str()),
            "expected X-Api-Key on bound domain: {first:?}"
        );
        let redirected = recorded
            .iter()
            .find(|r| r.host == "other.test" && r.path == "/landed")
            .unwrap_or_else(|| panic!("missing /landed redirect request: {recorded:?}"));
        assert!(
            redirected.header("x-api-key").is_none(),
            "X-Api-Key must be dropped on redirect to other.test: {redirected:?}"
        );
    });
}

/// Covers: story:5-86, setting:session.http_credentials
#[test]
fn http_credentials_answers_basic_and_digest_on_listed_domain_only() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let mut canaries = Canaries::new(env.seed());
    let password = canaries.plant(SecretKind::TypedPassword).value().to_owned();
    let expected_basic = format!(
        "Basic {}",
        data_encoding::BASE64.encode(format!("alice:{password}").as_bytes())
    );

    real_runtime().block_on(async {
        let (port, ca_pem, seen, server) = spawn_https_auth_server(
            vec![
                "auth.test".to_owned(),
                "sub.auth.test".to_owned(),
                "unlisted.test".to_owned(),
            ],
            expected_basic.clone(),
        )
        .await;
        write_trusted_cas_config(
            env.home(),
            &["auth.test", "sub.auth.test", "unlisted.test"],
            &ca_pem,
        );

        let engine = real_collie_engine(RecordingGate::new());
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = RealRpcClient::connect(&dialer, "rust").await;
            client
                .call(
                    "run.start",
                    &json!({
                        "run_id": RUN,
                        "settings": {
                            "egress": {
                                "private_ranges": ["auth.test", "sub.auth.test", "unlisted.test"]
                            },
                            "network": {
                                "resolve": {
                                    "auth.test": ["127.0.0.1"],
                                    "sub.auth.test": ["127.0.0.1"],
                                    "unlisted.test": ["127.0.0.1"]
                                }
                            }
                        }
                    }),
                )
                .await;
            let session = client
                .call(
                    "run.new_session",
                    &json!({
                        "run_id": RUN,
                        "settings": {
                            "session.http_credentials": [{
                                "username": "alice",
                                "password": "env:HTTP_PW",
                                "domains": ["auth.test"],
                            }]
                        }
                    }),
                )
                .await;
            let page = client
                .call(
                    "session.new_page",
                    &json!({ "session_id": session["session_id"] }),
                )
                .await;
            let page_id = page["page_id"].as_str().unwrap().to_owned();

            // 1. Basic challenge on listed HTTPS domain -> succeeds (200).
            let basic = client
                .call(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": format!("https://auth.test:{port}/basic") }),
                )
                .await;
            assert_eq!(basic["response"]["status"], json!(200), "{basic}");

            // 2. Digest challenge on subdomain of listed HTTPS domain -> succeeds (200).
            let digest = client
                .call(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": format!("https://sub.auth.test:{port}/digest") }),
                )
                .await;
            assert_eq!(digest["response"]["status"], json!(200), "{digest}");

            // 3. Challenge on unlisted HTTPS domain -> no credentials sent
            //    (under chrome-headless-shell, `AuthAnswer::Default` on 401 does not
            //    provide credentials and either lands on 401 or aborts the unauthenticated load).
            let unlisted = client
                .ask(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": format!("https://unlisted.test:{port}/basic") }),
                )
                .await;
            assert_ne!(unlisted["result"]["response"]["status"], json!(200), "{unlisted}");
            assert_ne!(
                unlisted["error"]["data"]["code"],
                json!("secret_input_refused"),
                "{unlisted}"
            );

            client.call("run.finish", &json!({ "run_id": RUN })).await;
            client.close().await;
        };
        let mut deps = dependencies(env.home(), &cache, Clock::system());
        deps.environment
            .insert("HTTP_PW".into(), password.clone().into());
        let (ended, ()) =
            tokio::join!(engine.run_attached(Network::InMemory(network), deps), driver);
        ended.unwrap();
        server.abort();

        let recorded = seen.lock().unwrap().clone();
        let unlisted_reqs: Vec<_> = recorded
            .iter()
            .filter(|r| r.host == "unlisted.test")
            .collect();
        assert!(
            !unlisted_reqs.is_empty(),
            "unlisted domain must have been requested: {recorded:?}"
        );
        assert!(
            unlisted_reqs
                .iter()
                .all(|r| r.header("authorization").is_none()),
            "unlisted domain must never receive credentials: {recorded:?}"
        );
    });
}

/// Covers: story:4-54, story:5-86, setting:session.http_credentials, error:setting_locked
#[test]
fn model_surface_setting_http_credentials_gets_setting_locked() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let engine = real_collie_engine(RecordingGate::new());

    real_runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = RealRpcClient::connect(&dialer, "mcp").await;
            client
                .call("run.start", &json!({ "run_id": RUN, "settings": {} }))
                .await;
            let refused = client
                .ask(
                    "run.new_session",
                    &json!({
                        "run_id": RUN,
                        "settings": {
                            "session.http_credentials": [{
                                "username": "alice",
                                "password": "env:HTTP_PW",
                                "domains": ["auth.test"],
                            }]
                        }
                    }),
                )
                .await;
            assert_eq!(
                refused["error"]["data"]["code"],
                json!("setting_locked"),
                "expected setting_locked on mcp surface, got {refused}"
            );
            client.call("run.finish", &json!({ "run_id": RUN })).await;
            client.close().await;
        };
        let deps = dependencies(env.home(), &cache, Clock::system());
        let (ended, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            driver
        );
        ended.unwrap();
    });
}

/// Literal strings shaped like `%NAME%` passed via `locator.fill`'s `value`
/// are typed verbatim into real Chromium rather than intercepted as Secret
/// placeholders (ADR 0092).
///
/// Covers: story:5-86, operation:locator.fill
#[test]
fn locator_fill_types_literal_percent_tokens_verbatim() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 7331).expect("the Proving ground starts");
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let engine = real_collie_engine(RecordingGate::new());
    let settings = proving_ground_settings(&proving_ground, Map::new());
    let url = proving_ground.url(BOUND_HOST, "/");

    real_runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = RealRpcClient::connect(&dialer, "rust").await;
            client
                .call("run.start", &json!({ "run_id": RUN, "settings": settings }))
                .await;
            let page = client.call("run.new_page", &json!({ "run_id": RUN })).await;
            let page_id = page["page_id"].as_str().unwrap().to_owned();
            client
                .call("page.goto", &json!({ "page_id": page_id, "url": url }))
                .await;
            client
                .call(
                    "page.evaluate",
                    &json!({
                        "page_id": page_id,
                        "function": "() => { document.body.innerHTML = '<input id=\"env\" type=\"text\">'; }"
                    }),
                )
                .await;

            let filled = client
                .call(
                    "locator.fill",
                    &json!({
                        "locator": { "page_id": page_id, "selector": "#env" },
                        "value": "%PATH%",
                    }),
                )
                .await;
            assert!(
                filled.is_object(),
                "expected literal %PATH% fill to succeed: {filled}"
            );
            let value = client
                .call(
                    "page.evaluate",
                    &json!({
                        "page_id": page_id,
                        "function": "() => document.getElementById('env').value"
                    }),
                )
                .await;
            assert_eq!(value["value"], json!("%PATH%"));

            client.call("run.finish", &json!({ "run_id": RUN })).await;
            client.close().await;
        };
        let deps = dependencies(env.home(), &cache, Clock::system());
        let (ended, ()) =
            tokio::join!(engine.run_attached(Network::InMemory(network), deps), driver);
        ended.unwrap();
    });
}

/// `session.http_credentials` validates registrable domains at settings load
/// and refuses 401 challenges on hosts covered by `tls.accept_invalid_certs`
/// or on pages other code may read (`secret_input_refused`, ADR 0092).
///
/// Covers: story:5-86, setting:session.http_credentials, error:setting_invalid, error:secret_input_refused
#[test]
fn http_credentials_validates_registrable_domains_and_refuses_tls_exception_and_other_code() {
    // 1. Subdomain in `session.http_credentials.domains` is refused as non-registrable.
    {
        let env = TestEnv::new();
        let cache = browser_cache(&env).expect("Chrome for Testing is installed");
        let engine = real_collie_engine(RecordingGate::new());
        real_runtime().block_on(async {
            let (network, dialer) = transport::in_memory();
            let driver = async {
                let mut client = RealRpcClient::connect(&dialer, "rust").await;
                client
                    .call("run.start", &json!({ "run_id": RUN, "settings": {} }))
                    .await;
                let refused = client
                    .ask(
                        "run.new_session",
                        &json!({
                            "run_id": RUN,
                            "settings": {
                                "session.http_credentials": [{
                                    "username": "alice",
                                    "password": "env:HTTP_PW",
                                    "domains": ["sub.auth.test"],
                                }]
                            }
                        }),
                    )
                    .await;
                assert_eq!(
                    refused["error"]["data"]["code"],
                    json!("setting_invalid"),
                    "expected setting_invalid for non-registrable subdomain: {refused}"
                );
                assert!(
                    refused["error"]["message"]
                        .as_str()
                        .unwrap_or("")
                        .contains("auth.test"),
                    "expected error to name registrable domain auth.test: {refused}"
                );
                client.call("run.finish", &json!({ "run_id": RUN })).await;
                client.close().await;
            };
            let deps = dependencies(env.home(), &cache, Clock::system());
            let (ended, ()) = tokio::join!(
                engine.run_attached(Network::InMemory(network), deps),
                driver
            );
            ended.unwrap();
        });
    }

    // 2. Host under `tls.accept_invalid_certs` -> auth challenge refused without sending credentials.
    {
        let env = TestEnv::new();
        let cache = browser_cache(&env).expect("Chrome for Testing is installed");
        let config_dir = env.home().join("0.0");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("configuration.toml"),
            "version = \"0.1\"\n\n[settings.tls.accept_invalid_certs]\n\"auth.test\" = \"any\"\n",
        )
        .unwrap();
        let expected_basic = format!(
            "Basic {}",
            data_encoding::BASE64.encode(b"alice:super-secret-http-pw")
        );
        real_runtime().block_on(async {
            let (port, _ca_pem, seen, server) =
                spawn_https_auth_server(vec!["auth.test".to_owned()], expected_basic).await;
            let engine = real_collie_engine(RecordingGate::new());
            let (network, dialer) = transport::in_memory();
            let driver = async {
                let mut client = RealRpcClient::connect(&dialer, "rust").await;
                client
                    .call(
                        "run.start",
                        &json!({
                            "run_id": RUN,
                            "settings": {
                                "egress": { "private_ranges": ["auth.test"] },
                                "network": { "resolve": { "auth.test": ["127.0.0.1"] } }
                            }
                        }),
                    )
                    .await;
                let session = client
                    .call(
                        "run.new_session",
                        &json!({
                            "run_id": RUN,
                            "settings": {
                                "session.http_credentials": [{
                                    "username": "alice",
                                    "password": "env:HTTP_PW",
                                    "domains": ["auth.test"],
                                }]
                            }
                        }),
                    )
                    .await;
                let page = client
                    .call(
                        "session.new_page",
                        &json!({ "session_id": session["session_id"] }),
                    )
                    .await;
                let page_id = page["page_id"].as_str().unwrap().to_owned();
                let refused = client
                    .ask(
                        "page.goto",
                        &json!({ "page_id": page_id, "url": format!("https://auth.test:{port}/secret") }),
                    )
                    .await;
                assert_eq!(
                    refused["error"]["data"]["code"],
                    json!("secret_input_refused"),
                    "expected secret_input_refused on tls.accept_invalid_certs host: {refused}"
                );
                client.call("run.finish", &json!({ "run_id": RUN })).await;
                client.close().await;
            };
            let mut deps = dependencies(env.home(), &cache, Clock::system());
            deps.environment
                .insert("HTTP_PW".into(), "super-secret-http-pw".into());
            let (ended, ()) =
                tokio::join!(engine.run_attached(Network::InMemory(network), deps), driver);
            ended.unwrap();
            server.abort();
            assert!(
                seen.lock()
                    .unwrap()
                    .iter()
                    .all(|r| r.header("authorization").is_none()),
                "credentials must never be sent under tls.accept_invalid_certs"
            );
        });
    }

    // 3. Page lent to external CDP client (`other_code_may_read`) -> CancelAuth without credentials.
    {
        let env = TestEnv::new();
        let cache = browser_cache(&env).expect("Chrome for Testing is installed");
        let expected_basic = format!(
            "Basic {}",
            data_encoding::BASE64.encode(b"alice:super-secret-http-pw")
        );
        real_runtime().block_on(async {
            let (port, ca_pem, seen, server) =
                spawn_https_auth_server(vec!["auth.test".to_owned()], expected_basic).await;
            write_trusted_cas_config(env.home(), &["auth.test"], &ca_pem);
            let engine = real_collie_engine(RecordingGate::new());
            let (network, dialer) = transport::in_memory();
            let driver = async {
                let mut client = RealRpcClient::connect(&dialer, "rust").await;
                client
                    .call(
                        "run.start",
                        &json!({
                            "run_id": RUN,
                            "settings": {
                                "egress": { "private_ranges": ["auth.test"] },
                                "network": { "resolve": { "auth.test": ["127.0.0.1"] } }
                            }
                        }),
                    )
                    .await;
                let session = client
                    .call(
                        "run.new_session",
                        &json!({
                            "run_id": RUN,
                            "settings": {
                                "session.http_credentials": [{
                                    "username": "alice",
                                    "password": "env:HTTP_PW",
                                    "domains": ["auth.test"],
                                }]
                            }
                        }),
                    )
                    .await;
                let page = client
                    .call(
                        "session.new_page",
                        &json!({ "session_id": session["session_id"] }),
                    )
                    .await;
                let page_id = page["page_id"].as_str().unwrap().to_owned();
                let lend = client
                    .call("page.lend", &json!({ "page_id": page_id }))
                    .await;
                let endpoint_id = lend["cdp_endpoint_id"].as_str().unwrap().to_owned();

                let refused = client
                    .ask(
                        "page.goto",
                        &json!({ "page_id": page_id, "url": format!("https://auth.test:{port}/secret") }),
                    )
                    .await;
                assert_eq!(
                    refused["error"]["data"]["code"],
                    json!("secret_input_refused"),
                    "expected secret_input_refused while page is lent: {refused}"
                );

                let _ = client
                    .call(
                        "cdp_endpoint.close",
                        &json!({ "cdp_endpoint_id": endpoint_id }),
                    )
                    .await;
                client.call("run.finish", &json!({ "run_id": RUN })).await;
                client.close().await;
            };
            let mut deps = dependencies(env.home(), &cache, Clock::system());
            deps.environment
                .insert("HTTP_PW".into(), "super-secret-http-pw".into());
            let (ended, ()) =
                tokio::join!(engine.run_attached(Network::InMemory(network), deps), driver);
            ended.unwrap();
            server.abort();
            assert!(
                seen.lock()
                    .unwrap()
                    .iter()
                    .all(|r| r.header("authorization").is_none()),
                "credentials must never be sent while other code may read the page"
            );
        });
    }
}

/// `session.http_credentials` answers a challenge on a listed HTTPS domain,
/// refuses a challenge on a listed domain over plain `http:` with
/// `secret_input_refused` (`reason: "plain_http"`), leaves an unlisted domain
/// unanswered (`Default`), masks the Basic `Authorization` base64 encoding in
/// every output (canary in `HttpAuthenticationPassword`), and sends no
/// `Fetch.enable` auth handling when `session.http_credentials` is unset
/// (ADR 0092, issue 657).
///
/// Covers: story:4-54, setting:session.http_credentials, error:secret_input_refused
#[test]
fn http_credentials_requires_https_masks_basic_header_and_skips_fetch_when_unset() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let mut canaries = Canaries::new(env.seed());
    let password = canaries
        .plant(SecretKind::HttpAuthenticationPassword)
        .value()
        .to_owned();
    let basic_b64 = data_encoding::BASE64.encode(format!("alice:{password}").as_bytes());
    let expected_basic = format!("Basic {basic_b64}");

    let (subscriber, captured_logs) = goodfetch_test_support::capturing(&[
        ("goodfetch_page", tracing::Level::DEBUG),
        ("goodfetch_engine", tracing::Level::DEBUG),
    ]);
    let _guard = tracing::subscriber::set_default(subscriber);

    // 1. Session with `session.http_credentials`: HTTPS loads, plain HTTP fails
    // with `secret_input_refused` (`plain_http`), unlisted domain gets 401,
    // and Basic base64 is masked in every output.
    let (https_result, plain_http_error, unlisted_result) = real_runtime().block_on(async {
        let (tls_port, ca_pem, tls_seen, tls_server) = spawn_https_auth_server(
            vec!["auth.test".to_owned(), "unlisted.test".to_owned()],
            expected_basic.clone(),
        )
        .await;
        let (plain_port, plain_seen, plain_server) = spawn_plain_http_auth_server().await;
        write_trusted_cas_config(env.home(), &["auth.test", "unlisted.test"], &ca_pem);

        let engine = real_collie_engine(RecordingGate::new());
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = RealRpcClient::connect(&dialer, "rust").await;
            client
                .call(
                    "run.start",
                    &json!({
                        "run_id": RUN,
                        "settings": {
                            "egress": { "private_ranges": ["auth.test", "unlisted.test"] },
                            "network": {
                                "resolve": {
                                    "auth.test": ["127.0.0.1"],
                                    "unlisted.test": ["127.0.0.1"]
                                }
                            }
                        }
                    }),
                )
                .await;
            let session = client
                .call(
                    "run.new_session",
                    &json!({
                        "run_id": RUN,
                        "settings": {
                            "session.http_credentials": [{
                                "username": "alice",
                                "password": "env:GF_TEST_HTTP_PW",
                                "domains": ["auth.test"],
                            }]
                        }
                    }),
                )
                .await;
            let page = client
                .call(
                    "session.new_page",
                    &json!({ "session_id": session["session_id"] }),
                )
                .await;
            let page_id = page["page_id"].as_str().unwrap().to_owned();

            // Positive control: listed HTTPS domain loads.
            let https_result = client
                .call(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": format!("https://auth.test:{tls_port}/basic") }),
                )
                .await;

            // Plain HTTP on listed domain fails with `secret_input_refused` (`plain_http`).
            let plain_http_error = client
                .ask(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": format!("http://auth.test:{plain_port}/plain") }),
                )
                .await;

            // Unlisted domain is not answered with credentials.
            let unlisted_result = client
                .ask(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": format!("https://unlisted.test:{tls_port}/basic") }),
                )
                .await;

            client.call("run.finish", &json!({ "run_id": RUN })).await;
            client.close().await;
            (https_result, plain_http_error, unlisted_result)
        };
        let mut deps = dependencies(env.home(), &cache, Clock::system());
        deps.environment
            .insert("GF_TEST_HTTP_PW".into(), password.clone().into());
        let (ended, out) =
            tokio::join!(engine.run_attached(Network::InMemory(network), deps), driver);
        ended.unwrap();
        tls_server.abort();
        plain_server.abort();

        assert!(
            plain_seen
                .lock()
                .unwrap()
                .iter()
                .all(|r| r.header("authorization").is_none()),
            "plain HTTP must never receive credentials"
        );
        assert!(
            tls_seen
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.host == "unlisted.test")
                .all(|r| r.header("authorization").is_none()),
            "unlisted HTTPS domain must never receive credentials"
        );
        out
    });

    assert_eq!(
        https_result["response"]["status"],
        json!(200),
        "{https_result}"
    );
    assert_eq!(
        plain_http_error["error"]["data"]["code"],
        json!("secret_input_refused"),
        "{plain_http_error}"
    );
    assert_eq!(
        plain_http_error["error"]["data"]["reason"],
        json!("plain_http"),
        "{plain_http_error}"
    );
    assert_eq!(
        plain_http_error["error"]["data"]["placeholder"],
        json!("session.http_credentials"),
        "{plain_http_error}"
    );
    assert_eq!(
        plain_http_error["error"]["data"]["domain"],
        json!("auth.test"),
        "{plain_http_error}"
    );
    assert_ne!(
        unlisted_result["result"]["response"]["status"],
        json!(200),
        "{unlisted_result}"
    );
    assert_ne!(
        unlisted_result["error"]["data"]["code"],
        json!("secret_input_refused"),
        "{unlisted_result}"
    );
    assert_eq!(
        https_result["response"]["headers"]["x-echo-authorization"],
        json!("Basic %session.http_credentials%"),
        "{https_result}"
    );

    // Verify Basic header's base64 form and password are masked everywhere.
    let https_text = https_result.to_string();
    let plain_text = plain_http_error.to_string();
    let logs = captured_logs.written();
    assert!(
        !https_text.contains(&basic_b64),
        "Basic base64 leaked in goto result: {https_text}"
    );
    assert!(
        !String::from_utf8_lossy(&logs).contains(&basic_b64),
        "Basic base64 leaked in logs"
    );
    let leaks: Vec<String> = canaries
        .leaks(&[
            Output::Path(env.home()),
            Output::Bytes {
                name: "https_result",
                bytes: https_text.as_bytes(),
            },
            Output::Bytes {
                name: "plain_http_error",
                bytes: plain_text.as_bytes(),
            },
            Output::Bytes {
                name: "logs",
                bytes: &logs,
            },
        ])
        .unwrap()
        .into_iter()
        .map(|hit| format!("{:?} in {}", hit.encoding, hit.output))
        .collect();
    assert!(leaks.is_empty(), "HTTP auth canary leaked: {leaks:?}");

    // 2. Shared path C5.fetch_messages_no_rule: Session without
    // `session.http_credentials` (and no relay/proxy auth) does not enable
    // `Fetch.enable` auth handling (`handleAuthRequests`) — checked directly
    // on `CertifiedFakeCdp`'s wire log.
    {
        let env2 = TestEnv::new();
        let cache2 = browser_cache(&env2).expect("Chrome for Testing is installed");
        let fake_cdp =
            CertifiedFakeCdpWs::start(CertifiedFakeCdp::new()).expect("CertifiedFakeCdp starts");
        let cdp_url = fake_cdp.url().to_owned();
        let engine = real_collie_engine(RecordingGate::new());
        real_runtime().block_on(async {
            let (network, dialer) = transport::in_memory();
            let driver = async {
                let mut client = RealRpcClient::connect(&dialer, "rust").await;
                client
                    .call(
                        "run.start",
                        &json!({
                            "run_id": RUN,
                            "settings": { "security.raw_cdp_egress_proxy": false }
                        }),
                    )
                    .await;
                let session = client
                    .call(
                        "run.new_session",
                        &json!({
                            "run_id": RUN,
                            "source": { "kind": "cdp_url", "url": cdp_url },
                            "settings": {}
                        }),
                    )
                    .await;
                client
                    .call(
                        "session.new_page",
                        &json!({ "session_id": session["session_id"] }),
                    )
                    .await;
                client.call("run.finish", &json!({ "run_id": RUN })).await;
                client.close().await;
            };
            let deps = dependencies(env2.home(), &cache2, Clock::system());
            let (ended, ()) = tokio::join!(
                engine.run_attached(Network::InMemory(network), deps),
                driver
            );
            ended.unwrap();
        });
        let fetch_auth_enabled = fake_cdp.received().iter().any(|cmd| {
            cmd.method == "Fetch.enable"
                && cmd
                    .params
                    .get("handleAuthRequests")
                    .and_then(Value::as_bool)
                    == Some(true)
        });
        fake_cdp.shutdown();
        assert!(
            !fetch_auth_enabled,
            "Session without session.http_credentials must not enable Fetch handleAuthRequests"
        );
    }
}
