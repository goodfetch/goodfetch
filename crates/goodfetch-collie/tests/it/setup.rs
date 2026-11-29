//! Exposed Daemon one-time setup through Collie's executable (ADR 0049;
//! ticket #668): a fresh Exposed Daemon refuses requests with `setup_required`
//! until its setup code (from `daemon.setup_token` or printed once to stdout
//! logs) is submitted via `daemon.setup`, never prints the code a second time
//! or anywhere in the Audit log, and stays set up across restarts.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests write certificate files and inspect the Daemon's Audit log"
)]

use goodfetch_engine::home::Home;
use goodfetch_test_support::{Canaries, Canary, DaemonEndpoint, Output, SecretKind, TestEnv};
use serde_json::json;

use crate::daemon_run::{ANY_PORT, Foreground, token};
use crate::endpoint::audit_entries;
use crate::tls::{Certificate, call_over_lines, complete_setup_over_lines, serving_tls};

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");

/// Without `daemon.setup_token`, a fresh Exposed Daemon prints one setup code
/// once to its startup log, refuses requests with `setup_required` until
/// `daemon.setup` completes, never leaks the setup code in any later log line
/// or Audit log entry (Secret canary), records `exposed_daemon_set_up`, and
/// remains set up on restart without printing a new code.
///
/// Covers: story:4-27, error:setup_required, operation:daemon.setup
#[test]
fn fresh_exposed_daemon_prints_setup_code_once_and_persists_setup_across_restarts() {
    let env = TestEnv::new();
    let cert = Certificate::generated();
    let (mut daemon, address, _files) = serving_tls(&env, &cert);
    let daemon_token = token(&env);

    let setup_code = daemon
        .setup_code()
        .expect("fresh Exposed Daemon prints one-time setup code once");
    let setup_line_index = daemon
        .logged
        .iter()
        .position(|line| line.contains(&setup_code))
        .expect("setup code logged at startup");

    let before = call_over_lines(
        address,
        &cert.trusted,
        &daemon_token,
        "daemon.status",
        &json!({}),
    );
    assert_eq!(before["error"]["data"]["code"], json!("setup_required"));
    assert_eq!(before["error"]["data"]["reason"], json!("pending"));

    let setup_reply = complete_setup_over_lines(address, &cert.trusted, &daemon_token, &setup_code);
    assert!(
        setup_reply["result"]["completed_at"].is_string(),
        "{setup_reply}"
    );

    let second = complete_setup_over_lines(address, &cert.trusted, &daemon_token, &setup_code);
    assert_eq!(second["error"]["data"]["code"], json!("setup_required"));
    assert_eq!(
        second["error"]["data"]["reason"],
        json!("already_completed")
    );

    let after = call_over_lines(
        address,
        &cert.trusted,
        &daemon_token,
        "daemon.status",
        &json!({}),
    );
    assert_eq!(after["result"]["product"], json!("collie"));
    assert!(daemon.terminate());

    // Secret canary search on EVERY log line after the first announcement and
    // on the Audit log.
    let mut canaries = Canaries::new(env.seed());
    canaries.add(Canary::known(
        "generated-setup-code",
        SecretKind::EndpointToken,
        &setup_code,
    ));
    let later_logs = daemon.logged[setup_line_index + 1..].join("\n");
    let home = Home::new(env.home().to_path_buf());
    let (audit_log, audit_head) = (home.audit_log(), home.audit_log_head());
    let leaks = canaries
        .leaks(&[
            Output::Bytes {
                name: "Daemon logs after first setup announcement",
                bytes: later_logs.as_bytes(),
            },
            Output::Path(&audit_log),
            Output::Path(&audit_head),
        ])
        .unwrap();
    assert_eq!(leaks, vec![]);

    let entries = audit_entries(&env);
    assert!(
        entries
            .iter()
            .any(|entry| entry["kind"] == json!("exposed_daemon_set_up")),
        "{entries:#?}"
    );

    // Restarting on the same home stays set up and prints no setup code.
    let mut restarted = Foreground::start(&env, COLLIE, &[]);
    let DaemonEndpoint::Tcp(restarted_addr) = restarted.serving() else {
        panic!("`daemon run` listens on TCP");
    };
    assert_eq!(restarted.setup_code(), None);
    let restarted_status = call_over_lines(
        restarted_addr,
        &cert.trusted,
        &daemon_token,
        "daemon.status",
        &json!({}),
    );
    assert_eq!(restarted_status["result"]["product"], json!("collie"));
    assert!(restarted.terminate());
}

/// With `daemon.setup_token` set to an `env:` Secret reference, the Exposed
/// Daemon uses that code, never logs it at all (Secret canary over ALL logs
/// and the Audit log), and completes setup with it.
///
/// Covers: story:4-27, setting:daemon.setup_token, error:setup_required, operation:daemon.setup
#[test]
fn exposed_daemon_uses_daemon_setup_token_reference_without_logging_it() {
    let env = TestEnv::new();
    let cert = Certificate::generated();
    let cert_file = env.folder().join("daemon.crt");
    let key_file = env.folder().join("daemon.key");
    let key_pair = rcgen::KeyPair::generate().unwrap();
    let generated = rcgen::CertificateParams::new(vec!["localhost".to_owned()])
        .unwrap()
        .self_signed(&key_pair)
        .unwrap();
    std::fs::write(&cert_file, generated.pem()).unwrap();
    std::fs::write(&key_file, key_pair.serialize_pem()).unwrap();
    let _ = cert;

    let mut canaries = Canaries::new(env.seed());
    let setup_canary = canaries.plant(SecretKind::EndpointToken);
    let setup_value = setup_canary.value().to_owned();

    env.user_configuration(&format!(
        "daemon.address = \"{ANY_PORT}\"\n\
         daemon.tls.cert_file = \"{}\"\n\
         daemon.tls.key_file = \"{}\"\n\
         daemon.setup_token = \"env:GF_TEST_SETUP_TOKEN\"\n",
        cert_file.display(),
        key_file.display(),
    ));

    let mut daemon = Foreground::start(&env, COLLIE, &[("GF_TEST_SETUP_TOKEN", &setup_value)]);
    let DaemonEndpoint::Tcp(address) = daemon.serving() else {
        panic!("`daemon run` listens on TCP");
    };
    assert_eq!(daemon.setup_code(), None);
    let daemon_token = token(&env);

    let before = call_over_lines(
        address,
        generated.der(),
        &daemon_token,
        "daemon.status",
        &json!({}),
    );
    assert_eq!(before["error"]["data"]["code"], json!("setup_required"));

    let completed =
        complete_setup_over_lines(address, generated.der(), &daemon_token, &setup_value);
    assert!(
        completed["result"]["completed_at"].is_string(),
        "{completed}"
    );

    let after = call_over_lines(
        address,
        generated.der(),
        &daemon_token,
        "daemon.status",
        &json!({}),
    );
    assert_eq!(after["result"]["product"], json!("collie"));
    assert!(daemon.terminate());

    let all_logs = daemon.logged.join("\n");
    let home = Home::new(env.home().to_path_buf());
    let (audit_log, audit_head) = (home.audit_log(), home.audit_log_head());
    let leaks = canaries
        .leaks(&[
            Output::Bytes {
                name: "all Daemon logs",
                bytes: all_logs.as_bytes(),
            },
            Output::Path(&audit_log),
            Output::Path(&audit_head),
        ])
        .unwrap();
    assert_eq!(leaks, vec![]);
}

#[expect(
    clippy::disallowed_types,
    reason = "integration test opens direct TLS TCP/WebSocket connections to verify listener scoping and query-string refusal (ADR 0060)"
)]
fn assert_program_token_listener_and_query_boundaries(
    ops_addr: std::net::SocketAddr,
    http_addr: std::net::SocketAddr,
    daemon_addr: std::net::SocketAddr,
    cert_der: &rustls::pki_types::CertificateDer<'static>,
    program_token: &str,
) -> std::sync::Arc<rustls::ClientConfig> {
    use std::io::{Read as _, Write as _};
    use std::net::TcpStream;
    use std::sync::Arc;
    use std::time::Duration;

    use rustls::pki_types::ServerName;
    use tungstenite::Message;
    use tungstenite::handshake::client::generate_key;

    let mut ops_stream = TcpStream::connect(ops_addr).unwrap();
    ops_stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let ops_req = format!(
        "GET /metrics HTTP/1.1\r\nHost: {ops_addr}\r\nAuthorization: Bearer {program_token}\r\nConnection: close\r\n\r\n"
    );
    ops_stream.write_all(ops_req.as_bytes()).unwrap();
    let mut ops_resp = String::new();
    let _ = ops_stream.read_to_string(&mut ops_resp);
    assert!(ops_resp.starts_with("HTTP/1.1 401"), "{ops_resp}");

    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert_der.clone()).unwrap();
    let tls_config = Arc::new(
        rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth(),
    );
    let http_conn = rustls::ClientConnection::new(
        Arc::clone(&tls_config),
        ServerName::try_from("localhost").unwrap(),
    )
    .unwrap();
    let tcp = TcpStream::connect(http_addr).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut http_tls = rustls::StreamOwned::new(http_conn, tcp);
    let rpc_body = r#"{"jsonrpc":"2.0","id":1,"method":"daemon.status","params":{}}"#;
    let http_req = format!(
        "POST /v1/rpc HTTP/1.1\r\nHost: localhost:{}\r\nAuthorization: Bearer {program_token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{rpc_body}",
        http_addr.port(),
        rpc_body.len()
    );
    http_tls.write_all(http_req.as_bytes()).unwrap();
    let mut http_resp = String::new();
    let _ = http_tls.read_to_string(&mut http_resp);
    assert!(http_resp.starts_with("HTTP/1.1 401"), "{http_resp}");

    let ws_conn = rustls::ClientConnection::new(
        Arc::clone(&tls_config),
        ServerName::try_from("localhost").unwrap(),
    )
    .unwrap();
    let ws_tcp = TcpStream::connect(daemon_addr).unwrap();
    ws_tcp
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let authority = format!("localhost:{}", daemon_addr.port());
    let ws_req = tungstenite::http::Request::builder()
        .uri(format!("wss://{authority}/?access_token={program_token}"))
        .header("Host", &authority)
        .header("Origin", format!("https://{authority}"))
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", generate_key())
        .body(())
        .unwrap();
    let (mut ws, _) =
        tungstenite::client(ws_req, rustls::StreamOwned::new(ws_conn, ws_tcp)).unwrap();
    let mut no_token_hello =
        goodfetch_test_client::Hello::needing(goodfetch_protocol::catalog::Product::Collie)
            .surface(goodfetch_protocol::connection::Surface::SdkTypescript)
            .params();
    no_token_hello.as_object_mut().unwrap().remove("token");
    ws.send(Message::text(
        json!({ "jsonrpc": "2.0", "id": 0, "method": "hello", "params": no_token_hello })
            .to_string(),
    ))
    .unwrap();
    let query_reply = loop {
        match ws.read() {
            Ok(Message::Text(text)) => break Some(text),
            Ok(Message::Close(_)) | Err(_) => break None,
            Ok(_) => {}
        }
    };
    assert_eq!(query_reply, None);
    tls_config
}

#[expect(
    clippy::disallowed_types,
    reason = "integration test opens direct TLS TCP connection to verify revoked program token is closed unanswered"
)]
fn assert_program_token_closed_unanswered(
    address: std::net::SocketAddr,
    tls_config: std::sync::Arc<rustls::ClientConfig>,
    program_token: &str,
) {
    use std::io::{Read as _, Write as _};
    use std::net::TcpStream;
    use std::time::Duration;

    use rustls::pki_types::ServerName;

    let conn =
        rustls::ClientConnection::new(tls_config, ServerName::try_from("localhost").unwrap())
            .unwrap();
    let tcp = TcpStream::connect(address).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut tls = rustls::StreamOwned::new(conn, tcp);
    let mut hello_line = crate::daemon_hello(program_token).message().to_string();
    hello_line.push('\n');
    tls.write_all(hello_line.as_bytes()).unwrap();
    let mut buf = Vec::new();
    let _ = tls.read_to_end(&mut buf);
    assert!(
        buf.is_empty(),
        "removed program token must be closed unanswered after reload: {}",
        String::from_utf8_lossy(&buf)
    );
}

/// A program token declared in `daemon.program_tokens` with an `env:` Secret
/// reference gets `setup_required` before setup, authenticates over TLS lines
/// and `wss://` after setup, is refused on `ops_listener`, `http_listener`,
/// and in a WebSocket query string, is revoked when removed from
/// configuration at the next reload, never appears in any log or Audit log
/// entry (endpoint-token Secret canary), and a raw value is refused with
/// `setting_invalid`.
///
fn assert_raw_program_token_refused() {
    let raw_env = TestEnv::new();
    raw_env.user_configuration(&format!(
        "daemon.address = \"{ANY_PORT}\"\ndaemon.program_tokens = [\"raw-token-not-a-secret-ref\"]\n"
    ));
    let mut refused = Foreground::start(&raw_env, COLLIE, &[]);
    let record = refused.first_record("code", "setting_invalid");
    assert_eq!(
        refused.process.child().wait().unwrap().code(),
        Some(1),
        "{record}"
    );
}

fn assert_program_token_runs_over_wss(
    env: &TestEnv,
    cert_file: &std::path::Path,
    port: u16,
    program_token: &str,
) {
    use goodfetch_collie::{Collie, ConnectOptions, EngineChoice, RemoteDaemon};
    use goodfetch_protocol::run::Lifecycle;
    use goodfetch_test_support::real_time_runtime;

    let url = format!("wss://localhost:{port}");
    let mut remote_env = env.env_os();
    remote_env.insert("SSL_CERT_FILE".into(), cert_file.as_os_str().to_os_string());
    real_time_runtime().block_on(async {
        let collie = Collie::connect(
            ConnectOptions::default()
                .engine(EngineChoice::Remote(RemoteDaemon::new(&url, program_token)))
                .environment(remote_env),
        )
        .await
        .expect("program token authenticates over wss:// after setup");
        let report = collie.start().await.unwrap().finish().await.unwrap();
        assert_eq!(report.lifecycle, Lifecycle::Finished);
        collie.close().await.unwrap();
    });
}

/// Covers: story:4-28, setting:daemon.program_tokens, error:setup_required
#[test]
fn program_tokens_declared_in_configuration_authenticate_reload_and_never_leak() {
    use std::net::SocketAddr;

    assert_raw_program_token_refused();

    let env = TestEnv::new();
    let (cert_file, key_file) = (
        env.folder().join("daemon.crt"),
        env.folder().join("daemon.key"),
    );
    let key_pair = rcgen::KeyPair::generate().unwrap();
    let generated = rcgen::CertificateParams::new(vec!["localhost".to_owned()])
        .unwrap()
        .self_signed(&key_pair)
        .unwrap();
    std::fs::write(&cert_file, generated.pem()).unwrap();
    std::fs::write(&key_file, key_pair.serialize_pem()).unwrap();

    let mut canaries = Canaries::new(env.seed());
    let program_token = canaries.plant(SecretKind::EndpointToken).value().to_owned();
    let config_for = |tokens: &str| {
        format!(
            "daemon.address = \"{ANY_PORT}\"\n\
             daemon.tls.cert_file = \"{}\"\n\
             daemon.tls.key_file = \"{}\"\n\
             daemon.program_tokens = {tokens}\n\
             ops.address = \"127.0.0.1:0\"\n\
             http_listener.enabled = true\n\
             http_listener.port = 0\n",
            cert_file.display(),
            key_file.display(),
        )
    };
    env.user_configuration(&config_for("[\"env:GF_TEST_PROGRAM_TOKEN\"]"));

    let mut daemon = Foreground::start(&env, COLLIE, &[("GF_TEST_PROGRAM_TOKEN", &program_token)]);
    let ops_addr: SocketAddr = daemon.record("the ops listener serves")["address"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let http_addr: SocketAddr = daemon.record("the HTTP listener serves")["address"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let DaemonEndpoint::Tcp(address) = daemon.serving() else {
        panic!("`daemon run` listens on TCP");
    };
    let setup_code = daemon
        .setup_code()
        .expect("fresh Exposed Daemon logs setup code");

    let before = call_over_lines(
        address,
        generated.der(),
        &program_token,
        "daemon.status",
        &json!({}),
    );
    assert_eq!(before["error"]["data"]["code"], json!("setup_required"));
    assert_eq!(before["error"]["data"]["reason"], json!("pending"));

    let completed = complete_setup_over_lines(address, generated.der(), &setup_code, &setup_code);
    assert!(
        completed["result"]["completed_at"].is_string(),
        "{completed}"
    );

    let after = call_over_lines(
        address,
        generated.der(),
        &program_token,
        "daemon.status",
        &json!({}),
    );
    assert_eq!(after["result"]["product"], json!("collie"));
    assert_program_token_runs_over_wss(&env, &cert_file, address.port(), &program_token);

    let tls_config = assert_program_token_listener_and_query_boundaries(
        ops_addr,
        http_addr,
        address,
        generated.der(),
        &program_token,
    );

    env.user_configuration(&config_for("[]"));
    assert_program_token_closed_unanswered(address, tls_config, &program_token);
    assert!(daemon.terminate());

    let all_logs = daemon.logged.join("\n");
    let home = Home::new(env.home().to_path_buf());
    let (audit_log, audit_head) = (home.audit_log(), home.audit_log_head());
    let leaks = canaries
        .leaks(&[
            Output::Bytes {
                name: "all Daemon logs",
                bytes: all_logs.as_bytes(),
            },
            Output::Path(&audit_log),
            Output::Path(&audit_head),
        ])
        .unwrap();
    assert_eq!(leaks, vec![]);
}
