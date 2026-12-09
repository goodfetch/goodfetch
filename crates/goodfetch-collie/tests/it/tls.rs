//! An Exposed Daemon's TLS, through Collie's executable (ADR 0049): with
//! `daemon.tls.cert_file` and `daemon.tls.key_file`, `daemon run` serves
//! newline-delimited JSON-RPC and WebSocket over TLS on its address, and a
//! certificate renewed in place from the next Connection, with no restart.
#![expect(
    clippy::disallowed_types,
    reason = "a test opens its own TLS Connections to the Daemon, outside the engine (ADR 0060)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "a test writes the Daemon's certificate files, and replaces them while it serves"
)]
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use goodfetch_collie::{Collie, ConnectOptions, EngineChoice, RemoteDaemon};
use goodfetch_protocol::run::Lifecycle;
use goodfetch_test_support::{DaemonEndpoint, TestEnv, cli, real_time_runtime};
use rustls::pki_types::{CertificateDer, ServerName};
use serde_json::{Value, json};
use tungstenite::Message;
use tungstenite::handshake::client::generate_key;

use crate::daemon_hello;
use crate::daemon_run::{ANY_PORT, Foreground, token};

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");

/// The name the Daemon's certificates are for, which its Clients reach it
/// by.
pub(crate) const SERVER_NAME: &str = "localhost";

/// A self-signed certificate for [`SERVER_NAME`]: its file and its key's,
/// PEM, and the certificate as a Client trusts it.
pub(crate) struct Certificate {
    file: String,
    key_file: String,
    pub(crate) trusted: CertificateDer<'static>,
}

impl Certificate {
    pub(crate) fn generated() -> Self {
        Self::generated_for(&[SERVER_NAME])
    }

    pub(crate) fn generated_for(names: &[&str]) -> Self {
        let key = rcgen::KeyPair::generate().unwrap();
        let names: Vec<String> = names.iter().map(|name| (*name).to_owned()).collect();
        let certificate = rcgen::CertificateParams::new(names)
            .unwrap()
            .self_signed(&key)
            .unwrap();
        Self {
            file: certificate.pem(),
            key_file: key.serialize_pem(),
            trusted: certificate.der().clone(),
        }
    }

    /// Writes `daemon.crt` and `daemon.key` into `folder` and returns their paths.
    pub(crate) fn write_to(&self, folder: &Path) -> [PathBuf; 2] {
        let files = ["daemon.crt", "daemon.key"].map(|name| folder.join(name));
        replace(&files[0], &self.file);
        replace(&files[1], &self.key_file);
        files
    }
}

/// `file` replaced by one holding `contents`, renamed over it as a
/// certificate's renewal replaces it.
fn replace(file: &Path, contents: &str) {
    let staged = file.with_extension("new");
    std::fs::write(&staged, contents).unwrap();
    std::fs::rename(&staged, file).unwrap();
}

/// The certificate file and key file `files` replaced by `renewed`'s, as
/// a renewal replaces them while the Daemon serves.
pub(crate) fn renew([certificate_file, key_file]: &[PathBuf; 2], renewed: &Certificate) {
    replace(certificate_file, &renewed.file);
    replace(key_file, &renewed.key_file);
}

/// A `daemon run` on loopback that serves TLS with `served`, once it
/// serves; its address; and its certificate file and key file.
pub(crate) fn serving_tls(
    env: &TestEnv,
    served: &Certificate,
) -> (Foreground, SocketAddr, [PathBuf; 2]) {
    let files = served.write_to(env.folder());
    env.user_configuration(&format!(
        "daemon.address = \"{ANY_PORT}\"\ndaemon.tls.cert_file = \"{}\"\ndaemon.tls.key_file = \"{}\"\n",
        files[0].display(),
        files[1].display(),
    ));
    let mut daemon = Foreground::start(env, COLLIE, &[]);
    let DaemonEndpoint::Tcp(address) = daemon.serving() else {
        panic!("`daemon run` listens on TCP");
    };
    (daemon, address, files)
}

/// A TLS Connection to `address`, naming [`SERVER_NAME`], from a Client
/// that trusts only `trusted`.
pub(crate) fn connected(
    address: SocketAddr,
    trusted: &CertificateDer<'static>,
) -> rustls::StreamOwned<rustls::ClientConnection, TcpStream> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(trusted.clone()).unwrap();
    #[expect(
        deprecated,
        reason = "rustls 0.23.48 deprecated ring::default_provider for lacking post-quantum algorithms; workspace uses ring rather than aws-lc-rs"
    )]
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    let connection =
        rustls::ClientConnection::new(Arc::new(config), ServerName::try_from(SERVER_NAME).unwrap())
            .unwrap();
    let stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    rustls::StreamOwned::new(connection, stream)
}

/// The certificate the Daemon at `address` presents to a Client trusting
/// `trusted`, and its reply to that Client's `hello` with `token`, over
/// newline-delimited JSON-RPC.
pub(crate) fn hello_over_lines(
    address: SocketAddr,
    trusted: &CertificateDer<'static>,
    token: &str,
) -> (Option<CertificateDer<'static>>, Value) {
    let mut stream = connected(address, trusted);
    let mut line = daemon_hello(token).message().to_string();
    line.push('\n');
    stream.write_all(line.as_bytes()).unwrap();
    let mut reader = BufReader::new(stream);
    let reply = loop {
        let mut answer = String::new();
        reader.read_line(&mut answer).unwrap();
        let message: Value = serde_json::from_str(&answer).unwrap();
        if message.get("id").is_some() {
            break message;
        }
    };
    let presented = reader
        .get_ref()
        .conn
        .peer_certificates()
        .and_then(|chain| chain.first().cloned());
    (presented, reply)
}

/// Sends `hello` with `token`, then calls `method` with `params` over TLS
/// newline-delimited JSON-RPC, returning the call's JSON-RPC reply.
pub(crate) fn call_over_lines(
    address: SocketAddr,
    trusted: &CertificateDer<'static>,
    token: &str,
    method: &str,
    params: &Value,
) -> Value {
    let mut stream = connected(address, trusted);
    let mut hello = daemon_hello(token).message().to_string();
    hello.push('\n');
    stream.write_all(hello.as_bytes()).unwrap();
    let mut reader = BufReader::new(stream);
    loop {
        let mut answer = String::new();
        reader.read_line(&mut answer).unwrap();
        let message: Value = serde_json::from_str(&answer).unwrap();
        if message.get("id").is_some() {
            assert!(
                message.get("result").is_some(),
                "hello failed before `{method}`: {message}"
            );
            break;
        }
    }
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    });
    let mut line = request.to_string();
    line.push('\n');
    reader.get_mut().write_all(line.as_bytes()).unwrap();
    loop {
        let mut answer = String::new();
        reader.read_line(&mut answer).unwrap();
        let message: Value = serde_json::from_str(&answer).unwrap();
        if message.get("id") == Some(&json!(1)) {
            return message;
        }
    }
}

/// Completes one-time setup on an Exposed Daemon over TLS lines using `code`.
pub(crate) fn complete_setup_over_lines(
    address: SocketAddr,
    trusted: &CertificateDer<'static>,
    token: &str,
    code: &str,
) -> Value {
    call_over_lines(
        address,
        trusted,
        token,
        "daemon.setup",
        &json!({ "code": code }),
    )
}

/// Whether the Daemon at `address` closes, unanswered, a Connection that
/// opens in plain with `sent`, and the listener and reason of the refusal
/// it logs.
fn refused_in_plain(daemon: &mut Foreground, address: SocketAddr, sent: &str) -> (bool, Value) {
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    stream.write_all(sent.as_bytes()).unwrap();
    let mut answer = Vec::new();
    let closed =
        std::io::Read::read_to_end(&mut stream, &mut answer).is_ok_and(|_| answer.is_empty());
    let refusal = daemon.refusal().unwrap_or_default();
    (closed, json!([refusal["listener"], refusal["reason"]]))
}

pub(crate) fn peer_refused_without_reply(stream: &mut impl std::io::Read) -> bool {
    let mut answer = Vec::new();
    match stream.read_to_end(&mut answer) {
        Ok(0) => true,
        Ok(_) => false,
        Err(error) => {
            answer.is_empty()
                && matches!(
                    error.kind(),
                    std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::BrokenPipe
                )
        }
    }
}

/// The Daemon's reply to a `hello` with `token` over a WebSocket on TLS,
/// whose handshake names the Daemon by [`SERVER_NAME`], from a page of its
/// own `https` origin.
fn hello_over_websocket(
    address: SocketAddr,
    trusted: &CertificateDer<'static>,
    token: &str,
) -> Value {
    let authority = format!("{SERVER_NAME}:{}", address.port());
    let request = tungstenite::http::Request::builder()
        .uri(format!("wss://{authority}/"))
        .header("Host", &authority)
        .header("Origin", format!("https://{authority}"))
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", generate_key())
        .body(())
        .unwrap();
    let (mut socket, _) = tungstenite::client(request, connected(address, trusted)).unwrap();
    socket
        .send(Message::text(daemon_hello(token).message().to_string()))
        .unwrap();
    loop {
        if let Message::Text(text) = socket.read().unwrap() {
            let message: Value = serde_json::from_str(&text).unwrap();
            if message.get("id").is_some() {
                let _ = socket.close(None);
                return message;
            }
        }
    }
}

/// With a certificate file and its key file, `daemon run` serves `hello`
/// over TLS, on newline-delimited JSON-RPC and on WebSocket alike, and
/// closes unanswered a `hello` or a WebSocket handshake sent in plain, each
/// logged as `tls_required` by its listener; once
/// both files are replaced while it serves, as a renewal replaces them, the
/// next Connection is served the new certificate, with no restart.
///
/// Covers: story:4-25, setting:daemon.tls.cert_file, setting:daemon.tls.key_file, command:daemon.run
#[test]
fn an_exposed_daemon_serves_over_tls_and_a_renewed_certificate_with_no_restart() {
    let env = TestEnv::new();
    let (first, renewed) = (Certificate::generated(), Certificate::generated());
    let (mut daemon, address, files) = serving_tls(&env, &first);
    let token = token(&env);

    let (before, opened) = hello_over_lines(address, &first.trusted, &token);
    let over_websocket = hello_over_websocket(address, &first.trusted, &token);
    let plain_hello = refused_in_plain(
        &mut daemon,
        address,
        &format!("{}\n", daemon_hello(&token).message()),
    );
    let plain_handshake = refused_in_plain(
        &mut daemon,
        address,
        &format!(
            "GET / HTTP/1.1\r\nHost: {SERVER_NAME}:{port}\r\nOrigin: http://{SERVER_NAME}:{port}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {}\r\n\r\n",
            generate_key(),
            port = address.port(),
        ),
    );
    renew(&files, &renewed);
    let (after, reopened) = hello_over_lines(address, &renewed.trusted, &token);
    let exited = daemon.terminate();

    let product = |reply: &Value| reply["result"]["product"].clone();
    assert_eq!(
        (
            before,
            product(&opened),
            product(&over_websocket),
            plain_hello,
            plain_handshake,
            after,
            product(&reopened),
            exited,
        ),
        (
            Some(first.trusted),
            json!("collie"),
            json!("collie"),
            (true, json!(["exposed_daemon", "tls_required"])),
            (true, json!(["daemon_websocket", "tls_required"])),
            Some(renewed.trusted),
            json!("collie"),
            true,
        ),
        "{:#?}",
        daemon.logged
    );
}

/// Rust SDK reaches a real TLS Exposed Daemon over `wss://` through both
/// `EngineChoice::Remote` and `GOODFETCH_URL` (ADR 0049; issue 3178).
#[test]
fn rust_sdk_reaches_a_tls_exposed_daemon_over_wss() {
    let env = TestEnv::new();
    let cert = Certificate::generated();
    let (mut daemon, address, [cert_file, _key_file]) = serving_tls(&env, &cert);
    let token = token(&env);
    let setup_code = daemon
        .setup_code()
        .expect("fresh Exposed Daemon logs setup code");
    let setup_reply = complete_setup_over_lines(address, &cert.trusted, &token, &setup_code);
    assert!(setup_reply.get("result").is_some(), "{setup_reply}");
    let url = format!("wss://{SERVER_NAME}:{}", address.port());

    let mut remote_env = env.env_os();
    remote_env.insert("SSL_CERT_FILE".into(), cert_file.clone().into_os_string());

    real_time_runtime().block_on(async {
        let collie = Collie::connect(
            ConnectOptions::default()
                .engine(EngineChoice::Remote(RemoteDaemon::new(&url, &token)))
                .environment(remote_env.clone()),
        )
        .await
        .unwrap();
        assert_eq!(collie.engine().url.as_deref(), Some(url.as_str()));
        let run = collie.start().await.unwrap();
        let report = run.finish().await.unwrap();
        assert_eq!(report.lifecycle, Lifecycle::Finished);
        collie.close().await.unwrap();

        let mut env_via_var = remote_env;
        env_via_var.insert("GOODFETCH_URL".into(), url.clone().into());
        env_via_var.insert("GOODFETCH_TOKEN".into(), token.into());
        let auto_collie = Collie::connect(
            ConnectOptions::default()
                .engine(EngineChoice::Auto)
                .environment(env_via_var),
        )
        .await
        .unwrap();
        assert_eq!(auto_collie.engine().url.as_deref(), Some(url.as_str()));
        auto_collie.close().await.unwrap();
    });

    assert!(daemon.terminate());
}

/// CLI reaches a real TLS Exposed Daemon over `wss://` via `GOODFETCH_URL`
/// and `daemon health` (ADR 0049; issue 3178).
#[test]
fn cli_reaches_a_tls_exposed_daemon_via_goodfetch_url_and_daemon_health() {
    let env = TestEnv::new();
    let cert = Certificate::generated();
    let (mut daemon, address, [cert_file, _key_file]) = serving_tls(&env, &cert);
    let token = token(&env);
    let setup_code = daemon
        .setup_code()
        .expect("fresh Exposed Daemon logs setup code");
    let setup_reply = complete_setup_over_lines(address, &cert.trusted, &token, &setup_code);
    assert!(setup_reply.get("result").is_some(), "{setup_reply}");
    let url = format!("wss://{SERVER_NAME}:{}", address.port());

    let explain = cli(&env, COLLIE)
        .env("GOODFETCH_URL", &url)
        .env("GOODFETCH_TOKEN", &token)
        .env("SSL_CERT_FILE", &cert_file)
        .args(["config", "explain", "timeout.wait", "--json"])
        .run()
        .unwrap();
    assert_eq!(explain.exit, Some(0), "{explain}");

    let health = cli(&env, COLLIE)
        .env("GOODFETCH_URL", &url)
        .env("GOODFETCH_TOKEN", &token)
        .env("SSL_CERT_FILE", &cert_file)
        .args(["daemon", "health", "--live", "--json"])
        .run()
        .unwrap();
    assert_eq!(health.exit, Some(0), "{health}");
    let health_json: Value = serde_json::from_str(&health.stdout).unwrap();
    assert_eq!(health_json["healthy"], json!(true));
    assert_eq!(health_json["daemon"]["live"], json!(true));

    assert!(daemon.terminate());
}

#[test]
fn peer_refused_without_reply_rejects_timeouts_and_non_empty_replies() {
    struct ScriptedReader {
        chunks: Vec<std::io::Result<Vec<u8>>>,
    }

    impl std::io::Read for ScriptedReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.chunks.is_empty() {
                return Ok(0);
            }
            match self.chunks.remove(0) {
                Ok(bytes) => {
                    let count = bytes.len().min(buf.len());
                    buf[..count].copy_from_slice(&bytes[..count]);
                    Ok(count)
                }
                Err(error) => Err(error),
            }
        }
    }

    let err_reader = |kind| ScriptedReader {
        chunks: vec![Err(std::io::Error::from(kind))],
    };

    assert!(
        !peer_refused_without_reply(&mut err_reader(std::io::ErrorKind::TimedOut)),
        "a read timeout must not pass as a peer refusal"
    );
    assert!(
        !peer_refused_without_reply(&mut err_reader(std::io::ErrorKind::WouldBlock)),
        "a WouldBlock timeout must not pass as a peer refusal"
    );
    assert!(
        !peer_refused_without_reply(&mut ScriptedReader {
            chunks: vec![Ok(b"HTTP/1.1 200 OK\r\n\r\n".to_vec())],
        }),
        "a non-empty reply must not pass as a refusal"
    );
    assert!(
        !peer_refused_without_reply(&mut ScriptedReader {
            chunks: vec![
                Ok(b"partial".to_vec()),
                Err(std::io::Error::from(std::io::ErrorKind::ConnectionReset)),
            ],
        }),
        "bytes received before reset must not pass as a refusal without reply"
    );

    assert!(peer_refused_without_reply(&mut ScriptedReader {
        chunks: Vec::new(),
    }));
    for kind in [
        std::io::ErrorKind::UnexpectedEof,
        std::io::ErrorKind::ConnectionReset,
        std::io::ErrorKind::BrokenPipe,
    ] {
        assert!(peer_refused_without_reply(&mut err_reader(kind)));
    }
}
