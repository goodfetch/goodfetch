//! J-125, "Expose a Daemon over TLS with a program token declared in
//! configuration", on the `cli` and `sdk-rust` surfaces (ADRs 0049 and 0063;
//! ticket #674): an operator starts an Exposed Daemon over TLS with
//! `daemon.program_tokens` naming an `env:` Secret reference, completes
//! one-time setup, and runs a program against it through the declared program
//! token; a request without the token and one over plain HTTP are each
//! refused. TypeScript's `tests/journeys/J-125.test.ts` and Python's
//! `tests/journeys/test_j125.py` are its twins.
#![expect(
    clippy::disallowed_methods,
    reason = "the test writes ephemeral TLS files and reads its Journey result document"
)]
#![expect(
    clippy::disallowed_types,
    reason = "the test probes the Exposed Daemon directly over TCP/TLS outside the engine (ADR 0060)"
)]

use std::io::Write as _;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use goodfetch_collie::{Collie, ConnectOptions, EngineChoice, RemoteDaemon};
use goodfetch_protocol::journey::Journey;
use goodfetch_protocol::result_document::{
    LoadedDocument, ResultDocument, read, read_journey_document,
};
use goodfetch_protocol::run::Lifecycle;
use goodfetch_test_support::{
    DaemonEndpoint, JourneyRun, TestEnv, cli as cli_cmd, real_time_runtime,
};
use rustls::pki_types::CertificateDer;
use serde_json::{Value, json};

use crate::daemon_run::{ANY_PORT, Foreground};
use crate::tls::{SERVER_NAME, complete_setup_over_lines, connected};

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");

/// Visibly fake program token resolved through `env:GF_J125_PROGRAM_TOKEN`.
const PROGRAM_TOKEN: &str = "goodfetch-j125-program-token-not-a-secret";

/// Visibly fake one-time setup code resolved through `env:GF_J125_SETUP_TOKEN`.
const SETUP_CODE: &str = "goodfetch-j125-setup-code-not-a-secret";

const STEP_START: &str = "Configure TLS certificate files and a program token declared with an `env:` Secret reference, and start the Exposed Daemon";
const STEP_SETUP: &str = "Complete the Exposed Daemon's one-time setup with its setup code";
const STEP_PROGRAM: &str =
    "Run a program against the Exposed Daemon over TLS using the declared program token";
const STEP_REFUSALS: &str =
    "Attempt a request over TLS without the token and a request over plain HTTP";

const CHECK_PROGRAM: &str =
    "The program succeeds against the Exposed Daemon over TLS using the declared program token";
const CHECK_NO_TOKEN: &str = "The request without the token is refused";
const CHECK_PLAIN_HTTP: &str = "The request over plain HTTP is refused";

struct ExposedFixture {
    daemon: Foreground,
    address: SocketAddr,
    cert_file: PathBuf,
    trusted: CertificateDer<'static>,
}

impl Drop for ExposedFixture {
    fn drop(&mut self) {
        let _ = self.daemon.terminate();
    }
}

fn start_exposed_daemon(env: &TestEnv) -> ExposedFixture {
    let cert = crate::tls::Certificate::generated_for(&[SERVER_NAME, "127.0.0.1"]);
    let [cert_file, key_file] = cert.write_to(env.folder());
    env.user_configuration(&format!(
        "daemon.address = \"{ANY_PORT}\"\n\
         daemon.tls.cert_file = \"{}\"\n\
         daemon.tls.key_file = \"{}\"\n\
         daemon.program_tokens = [\"env:GF_J125_PROGRAM_TOKEN\"]\n\
         daemon.setup_token = \"env:GF_J125_SETUP_TOKEN\"\n",
        cert_file.display(),
        key_file.display(),
    ));
    let mut daemon = Foreground::start(
        env,
        COLLIE,
        &[
            ("GF_J125_PROGRAM_TOKEN", PROGRAM_TOKEN),
            ("GF_J125_SETUP_TOKEN", SETUP_CODE),
        ],
    );
    let DaemonEndpoint::Tcp(address) = daemon.serving() else {
        panic!("`daemon run` listens on TCP");
    };
    ExposedFixture {
        daemon,
        address,
        cert_file,
        trusted: cert.trusted,
    }
}

fn peer_refused_without_reply(stream: &mut impl std::io::Read) -> bool {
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

fn tls_without_token_is_refused(address: SocketAddr, trusted: &CertificateDer<'static>) -> bool {
    let mut stream = connected(address, trusted);
    let hello = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "hello",
        "params": {
            "protocol_version": "0.1",
            "surface": "rust",
            "needs": "collie",
            "product_version": env!("CARGO_PKG_VERSION"),
        },
    });
    let mut line = hello.to_string();
    line.push('\n');
    if stream.write_all(line.as_bytes()).is_err() {
        return true;
    }
    let _ = stream.flush();
    peer_refused_without_reply(&mut stream)
}

fn plain_http_is_refused(address: SocketAddr) -> bool {
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let request = format!(
        "GET / HTTP/1.1\r\nHost: {SERVER_NAME}:{}\r\n\r\n",
        address.port()
    );
    if stream.write_all(request.as_bytes()).is_err() {
        return true;
    }
    peer_refused_without_reply(&mut stream)
}

fn verify_document(path: &Path) {
    let journey: Journey = toml::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../journeys/J-125.toml"
    )))
    .unwrap();
    let bytes = std::fs::read(path).unwrap();
    let LoadedDocument::Journey(loaded) = read(&bytes).unwrap() else {
        panic!("J-125's document is a journey document");
    };
    read_journey_document(loaded, &journey).expect("read_journey_document accepts J-125");
}

/// Covers: story:4-25, story:4-28
#[test]
fn cli() {
    let mut run = JourneyRun::start("J-125", "cli", Path::new(COLLIE), ResultDocument::journey)
        .expect("J-125's cli variant starts");
    let mut fixture: Option<ExposedFixture> = None;
    let mut setup_ok = false;
    let mut health_ok = false;
    let mut no_token_refused = false;
    let mut plain_http_refused = false;

    run.step(STEP_START, |run| {
        fixture = Some(start_exposed_daemon(run.env()));
    });
    run.step(STEP_SETUP, |_| {
        let f = fixture.as_ref().expect("Daemon started");
        let reply = complete_setup_over_lines(f.address, &f.trusted, SETUP_CODE, SETUP_CODE);
        setup_ok = reply["result"]["completed_at"].is_string();
    });
    run.step(STEP_PROGRAM, |run| {
        let f = fixture.as_ref().expect("Daemon started");
        let url = format!("wss://{SERVER_NAME}:{}", f.address.port());
        let output = cli_cmd(run.env(), COLLIE)
            .env("GOODFETCH_URL", &url)
            .env("GOODFETCH_TOKEN", PROGRAM_TOKEN)
            .env("SSL_CERT_FILE", &f.cert_file)
            .args(["daemon", "health", "--live", "--json"])
            .run()
            .unwrap();
        let parsed: Value = serde_json::from_str(&output.stdout).unwrap_or(Value::Null);
        health_ok = output.exit == Some(0)
            && parsed["healthy"] == json!(true)
            && parsed["daemon"]["live"] == json!(true);
    });
    run.step(STEP_REFUSALS, |run| {
        let f = fixture.as_ref().expect("Daemon started");
        let url = format!("wss://{SERVER_NAME}:{}", f.address.port());
        let cli_no_token = cli_cmd(run.env(), COLLIE)
            .env("GOODFETCH_URL", &url)
            .env("SSL_CERT_FILE", &f.cert_file)
            .args(["daemon", "health", "--live", "--json"])
            .run()
            .unwrap();
        no_token_refused =
            cli_no_token.exit != Some(0) && tls_without_token_is_refused(f.address, &f.trusted);
        plain_http_refused = plain_http_is_refused(f.address);
    });

    run.check(CHECK_PROGRAM, |_| {
        assert!(setup_ok && health_ok);
    });
    run.check(CHECK_NO_TOKEN, |_| {
        assert!(no_token_refused);
    });
    run.check(CHECK_PLAIN_HTTP, |_| {
        assert!(plain_http_refused);
    });

    drop(fixture);
    let finished = run.finish().expect("J-125 cli document is written");
    finished.assert_proved();
    verify_document(finished.path());
}

/// Covers: story:4-25, story:4-28
#[test]
fn sdk_rust() {
    let mut run = JourneyRun::start(
        "J-125",
        "sdk-rust",
        Path::new(COLLIE),
        ResultDocument::journey,
    )
    .expect("J-125's sdk-rust variant starts");
    let mut fixture: Option<ExposedFixture> = None;
    let mut setup_ok = false;
    let mut program_ok = false;
    let mut no_token_refused = false;
    let mut plain_http_refused = false;

    run.step(STEP_START, |run| {
        fixture = Some(start_exposed_daemon(run.env()));
    });
    run.step(STEP_SETUP, |_| {
        let f = fixture.as_ref().expect("Daemon started");
        let reply = complete_setup_over_lines(f.address, &f.trusted, SETUP_CODE, SETUP_CODE);
        setup_ok = reply["result"]["completed_at"].is_string();
    });
    run.step(STEP_PROGRAM, |run| {
        let f = fixture.as_ref().expect("Daemon started");
        let url = format!("wss://{SERVER_NAME}:{}", f.address.port());
        let mut remote_env = run.env().env_os();
        remote_env.insert("SSL_CERT_FILE".into(), f.cert_file.clone().into_os_string());
        program_ok = real_time_runtime().block_on(async {
            let collie = Collie::connect(
                ConnectOptions::default()
                    .engine(EngineChoice::Remote(RemoteDaemon::new(&url, PROGRAM_TOKEN)))
                    .environment(remote_env),
            )
            .await
            .unwrap();
            let url_matches = collie.engine().url.as_deref() == Some(url.as_str());
            let started = collie.start().await.unwrap();
            let report = started.finish().await.unwrap();
            collie.close().await.unwrap();
            url_matches && report.lifecycle == Lifecycle::Finished
        });
    });
    run.step(STEP_REFUSALS, |run| {
        let f = fixture.as_ref().expect("Daemon started");
        let url = format!("wss://{SERVER_NAME}:{}", f.address.port());
        let mut remote_env = run.env().env_os();
        remote_env.insert("SSL_CERT_FILE".into(), f.cert_file.clone().into_os_string());
        let sdk_refused = real_time_runtime().block_on(async {
            Collie::connect(
                ConnectOptions::default()
                    .engine(EngineChoice::Remote(RemoteDaemon::new(&url, "")))
                    .environment(remote_env),
            )
            .await
            .is_err()
        });
        no_token_refused = sdk_refused && tls_without_token_is_refused(f.address, &f.trusted);
        plain_http_refused = plain_http_is_refused(f.address);
    });

    run.check(CHECK_PROGRAM, |_| {
        assert!(setup_ok && program_ok);
    });
    run.check(CHECK_NO_TOKEN, |_| {
        assert!(no_token_refused);
    });
    run.check(CHECK_PLAIN_HTTP, |_| {
        assert!(plain_http_refused);
    });

    drop(fixture);
    let finished = run.finish().expect("J-125 sdk-rust document is written");
    finished.assert_proved();
    verify_document(finished.path());
}
