//! `goodfetch-scripted-engine` as a Daemon (ADR 0069, Seam B): in
//! `--mode socket` it writes the Daemon's runtime file into the test's
//! Goodfetch home, whose path holds a space and a non-ASCII letter, and a
//! tiny Client written here finds it there, as the CLI and the SDKs find a
//! Daemon; in `--mode tcp` the Client reads the loopback address it
//! prints. The `hello` token check is the script's own `expect`.
#![expect(
    clippy::disallowed_types,
    reason = "the tiny Client connects to the Scripted engine from outside it, never inside the Simulation (ADRs 0060 and 0069)"
)]

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpStream;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use goodfetch_test_support::{
    DaemonEndpoint, Process, Reported, RuntimeFile, TestEnv, engine_script, reported_address,
};
use serde_json::{Value, json};

use crate::shell;

/// This commit's `goodfetch-scripted-engine`.
const SCRIPTED_ENGINE: &str = env!("CARGO_BIN_EXE_goodfetch-scripted-engine");

/// The token the corpus's Daemon scripts expect in `hello`.
const TOKEN: &str = "scripted-daemon-token";

/// How long the tiny Client waits for each message.
const DEADLINE: Duration = Duration::from_secs(10);

/// Starts the Scripted engine in `mode` on a corpus script, under the
/// test's environment map, and waits for the line it prints once a Client
/// can reach it.
fn start(env: &TestEnv, mode: &str, script: &str, extra: &[&str]) -> (Process, Reported) {
    let mut command = env.process_command(SCRIPTED_ENGINE);
    command
        .arg("--script")
        .arg(engine_script(script))
        .args(["--mode", mode])
        .args(extra)
        .stderr(Stdio::piped());
    let process = env.spawn(&mut command).unwrap();
    let reported = reported_address(&mut process.child()).unwrap();
    (process, reported)
}

/// Where a Daemon of this commit's version, `0.0.0`, keeps its runtime
/// file in `home`: the per-major folder `0.0`.
fn runtime_file(home: &Path) -> PathBuf {
    home.join("0.0").join("daemon.json")
}

/// Waits for the engine to exit, and returns its status and stderr.
fn finish(process: &Process) -> (ExitStatus, String) {
    let mut child = process.child();
    let status = child.wait().unwrap();
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    (status, stderr)
}

/// Plays the refused-`hello` script to its end, so the engine exits and
/// removes what it published.
fn refused_to_its_end(found: &RuntimeFile, process: &Process) {
    let mut client = TinyClient::found_through(found);
    client.hello("0.2", TOKEN);
    client.next().unwrap();
    let (status, stderr) = finish(process);
    assert!(status.success(), "{stderr}");
}

/// The failure code the Scripted engine's stderr opens with.
fn failure(stderr: &str) -> &str {
    stderr
        .strip_prefix("goodfetch-scripted-engine: ")
        .and_then(|rest| rest.split(':').next())
        .unwrap_or(stderr)
}

/// One connection to a Daemon.
enum Stream {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(UnixStream),
}

impl Stream {
    fn try_clone(&self) -> Self {
        match self {
            Self::Tcp(stream) => Self::Tcp(stream.try_clone().unwrap()),
            #[cfg(unix)]
            Self::Unix(stream) => Self::Unix(stream.try_clone().unwrap()),
        }
    }
}

impl std::io::Read for Stream {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Tcp(stream) => stream.read(buffer),
            #[cfg(unix)]
            Self::Unix(stream) => stream.read(buffer),
        }
    }
}

impl std::io::Write for Stream {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Tcp(stream) => stream.write(buffer),
            #[cfg(unix)]
            Self::Unix(stream) => stream.write(buffer),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Tcp(stream) => stream.flush(),
            #[cfg(unix)]
            Self::Unix(stream) => stream.flush(),
        }
    }
}

/// A Client as small as a test can write: it connects to an endpoint and
/// speaks newline-delimited JSON-RPC.
struct TinyClient {
    reader: BufReader<Stream>,
    writer: Stream,
    next_id: i64,
}

impl TinyClient {
    /// Connects to the endpoint a runtime file names, as a Client that
    /// found the Daemon there.
    fn found_through(runtime_file: &RuntimeFile) -> Self {
        match &runtime_file.endpoint {
            DaemonEndpoint::Tcp(address) => Self::tcp(&address.to_string()),
            #[cfg(unix)]
            DaemonEndpoint::Unix(path) => {
                let stream = UnixStream::connect(path).unwrap();
                stream.set_read_timeout(Some(DEADLINE)).unwrap();
                Self::over(Stream::Unix(stream))
            }
            #[cfg(not(unix))]
            DaemonEndpoint::Unix(path) => panic!("no Unix socket on this OS: {}", path.display()),
        }
    }

    /// Connects to a loopback TCP address.
    fn tcp(address: &str) -> Self {
        let stream = TcpStream::connect(address).unwrap();
        stream.set_read_timeout(Some(DEADLINE)).unwrap();
        Self::over(Stream::Tcp(stream))
    }

    fn over(stream: Stream) -> Self {
        Self {
            writer: stream.try_clone(),
            reader: BufReader::new(stream),
            next_id: 0,
        }
    }

    /// Sends a request and returns its ID.
    fn request(&mut self, method: &str, params: &Value) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let mut line = serde_json::to_vec(&message).unwrap();
        line.push(b'\n');
        self.writer.write_all(&line).unwrap();
        self.writer.flush().unwrap();
        id
    }

    /// Says `hello` as the CLI of Collie at `protocol_version`, with the
    /// Daemon's token.
    fn hello(&mut self, protocol_version: &str, token: &str) -> i64 {
        self.request(
            "hello",
            &json!({
                "protocol_version": protocol_version,
                "surface": "cli",
                "token": token,
                "needs": "collie",
                "product_version": "0.1.0",
            }),
        )
    }

    /// The next message, or `None` once the Daemon closed the connection.
    fn next(&mut self) -> Option<Value> {
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) => None,
            Ok(_) => Some(serde_json::from_str(&line).unwrap()),
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => None,
            Err(error) => panic!("the Daemon's connection failed: {error}"),
        }
    }
}

#[test]
fn a_client_finds_the_daemon_through_its_runtime_file_and_is_refused_at_hello() {
    let env = TestEnv::new();
    let home = env.home().to_str().unwrap();
    assert!(home.contains(' ') && home.contains('é'), "{home}");
    let (process, _) = start(
        &env,
        "socket",
        "daemon/hello-refused-protocol-version-unsupported.json",
        &[],
    );
    let found = RuntimeFile::read(&runtime_file(env.home())).unwrap();
    let mut client = TinyClient::found_through(&found);

    let id = client.hello("0.2", &found.token);
    let reply = client.next().unwrap();

    assert_eq!(reply["id"], id);
    assert_eq!(
        reply["error"]["data"]["code"],
        "protocol_version_unsupported"
    );
    assert_eq!(client.next(), None);
    let (status, stderr) = finish(&process);
    assert!(status.success(), "{stderr}");
}

#[test]
fn a_client_reaches_the_tcp_mode_at_the_address_it_prints() {
    let env = TestEnv::new();
    let (process, reported) = start(
        &env,
        "tcp",
        "daemon/hello-refused-protocol-version-unsupported.json",
        &[],
    );
    let mut client = TinyClient::tcp(&reported.address);

    let id = client.hello("0.2", TOKEN);
    let reply = client.next().unwrap();

    assert_eq!(reply["id"], id);
    assert_eq!(
        reply["error"]["data"]["code"],
        "protocol_version_unsupported"
    );
    assert_eq!(client.next(), None);
    let (status, stderr) = finish(&process);
    assert!(status.success(), "{stderr}");
}

/// A Client of a Daemon's HTTP listener as small as a test can write: it
/// posts one JSON-RPC message per request, with the token as a bearer
/// token when it has one.
struct TinyHttpClient {
    agent: ureq::Agent,
    url: String,
}

impl TinyHttpClient {
    /// A Client of the listener at the address the engine printed.
    fn at(reported: &Reported) -> Self {
        Self {
            agent: ureq::Agent::config_builder()
                .http_status_as_error(false)
                .timeout_global(Some(DEADLINE))
                .build()
                .into(),
            url: format!("http://{}/", reported.address),
        }
    }

    /// Posts the CLI of Collie's `hello` at protocol version `0.2`, whose
    /// `hello` token is the script's, behind `bearer`.
    fn hello(&self, bearer: Option<&str>) -> ureq::http::Response<ureq::Body> {
        let mut request = self.agent.post(&self.url);
        if let Some(token) = bearer {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        request
            .send_json(json!({
                "jsonrpc": "2.0",
                "id": 0,
                "method": "hello",
                "params": {
                    "protocol_version": "0.2",
                    "surface": "cli",
                    "token": TOKEN,
                    "needs": "collie",
                    "product_version": "0.1.0",
                },
            }))
            .unwrap()
    }
}

#[test]
fn a_client_reaches_the_http_mode_at_the_address_and_with_the_token_it_prints() {
    let env = TestEnv::new();
    let (process, reported) = start(
        &env,
        "http",
        "daemon/hello-refused-protocol-version-unsupported.json",
        &[],
    );
    let token = reported.line["token"].as_str().unwrap();
    let client = TinyHttpClient::at(&reported);

    let mut answer = client.hello(Some(token));

    assert_eq!(answer.status(), 200);
    let reply: Value = answer.body_mut().read_json().unwrap();
    assert_eq!(reply["id"], 0);
    assert_eq!(
        reply["error"]["data"]["code"],
        "protocol_version_unsupported"
    );
    let (status, stderr) = finish(&process);
    assert!(status.success(), "{stderr}");
}

#[test]
fn the_http_mode_refuses_a_request_without_its_token_and_never_plays_it() {
    let env = TestEnv::new();
    let (process, reported) = start(
        &env,
        "http",
        "daemon/hello-refused-protocol-version-unsupported.json",
        &["--token", "launch-7"],
    );
    assert_eq!(reported.line["token"], "launch-7");
    let client = TinyHttpClient::at(&reported);

    let missing = client.hello(None);
    let wrong = client.hello(Some(TOKEN));
    let mut taken = client.hello(Some("launch-7"));

    for refused in [&missing, &wrong] {
        assert_eq!(refused.status(), 401);
        assert_eq!(refused.headers()["www-authenticate"], "Bearer");
    }
    // A refused `hello` played would have taken the script's one `expect`.
    assert_eq!(taken.status(), 200);
    let reply: Value = taken.body_mut().read_json().unwrap();
    assert_eq!(
        reply["error"]["data"]["code"],
        "protocol_version_unsupported"
    );
    let (status, stderr) = finish(&process);
    assert!(status.success(), "{stderr}");
}

#[test]
fn the_runtime_file_names_the_endpoint_token_version_and_pid() {
    let env = TestEnv::new();
    let (process, reported) = start(
        &env,
        "socket",
        "daemon/hello-refused-protocol-version-unsupported.json",
        &["--token", "launch-7", "--product-version", "0.4.2"],
    );

    let found = RuntimeFile::read(&env.home().join("0.4").join("daemon.json")).unwrap();

    assert_eq!(found.endpoint.to_string(), reported.address);
    assert_eq!(found.token, "launch-7");
    assert_eq!(found.version, "0.4.2");
    assert_eq!(found.pid, process.child().id());
    refused_to_its_end(&found, &process);
}

#[test]
fn the_runtime_file_and_its_endpoint_are_removed_when_the_play_ends() {
    let env = TestEnv::new();
    let (process, reported) = start(
        &env,
        "socket",
        "daemon/hello-refused-protocol-version-unsupported.json",
        &[],
    );
    let found = RuntimeFile::read(&runtime_file(env.home())).unwrap();
    let mut client = TinyClient::found_through(&found);
    client.hello("0.2", TOKEN);
    client.next().unwrap();

    let (status, stderr) = finish(&process);

    assert!(status.success(), "{stderr}");
    assert!(!runtime_file(env.home()).exists());
    if let DaemonEndpoint::Unix(path) = &found.endpoint {
        assert!(!path.exists(), "{}", reported.address);
    }
}

#[test]
fn a_hello_without_the_scripts_token_fails_the_play_with_unexpected_message() {
    let env = TestEnv::new();
    let (process, _) = start(
        &env,
        "socket",
        "daemon/hello-refused-protocol-version-unsupported.json",
        &[],
    );
    let found = RuntimeFile::read(&runtime_file(env.home())).unwrap();
    let mut client = TinyClient::found_through(&found);

    client.hello("0.2", "a-stranger's-token");

    assert_eq!(client.next(), None);
    let (status, stderr) = finish(&process);
    assert_eq!(status.code(), Some(1));
    assert_eq!(failure(&stderr), "unexpected_message", "{stderr}");
    assert!(!runtime_file(env.home()).exists());
}

#[cfg(unix)]
#[test]
fn a_failed_play_keeps_its_code_when_removing_the_runtime_file_also_fails() {
    use std::os::unix::fs::PermissionsExt as _;
    let env = TestEnv::new();
    let (process, _) = start(
        &env,
        "socket",
        "daemon/hello-refused-protocol-version-unsupported.json",
        &[],
    );
    let found = RuntimeFile::read(&runtime_file(env.home())).unwrap();
    let folder = env.home().join("0.0");
    let mode = |bits| std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(bits));
    mode(0o500).unwrap();
    let mut client = TinyClient::found_through(&found);

    client.hello("0.2", "a-stranger's-token");

    assert_eq!(client.next(), None);
    let (status, stderr) = finish(&process);
    mode(0o700).unwrap();
    assert_eq!(status.code(), Some(1));
    assert_eq!(failure(&stderr), "unexpected_message", "{stderr}");
}

#[cfg(unix)]
#[test]
fn a_daemon_that_cannot_publish_fails_with_publish_failed() {
    use std::os::unix::fs::PermissionsExt as _;
    let env = TestEnv::new();
    let folder = env.home().join("0.0");
    std::fs::create_dir_all(&folder).unwrap();
    let mode = |bits| std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(bits));
    mode(0o500).unwrap();
    let mut command = env.process_command(SCRIPTED_ENGINE);
    command
        .arg("--script")
        .arg(engine_script(
            "daemon/hello-refused-protocol-version-unsupported.json",
        ))
        .args(["--mode", "socket"])
        .stderr(Stdio::piped());
    let process = env.spawn(&mut command).unwrap();

    let (status, stderr) = finish(&process);

    mode(0o700).unwrap();
    assert_eq!(status.code(), Some(1));
    assert_eq!(failure(&stderr), "publish_failed", "{stderr}");
}

#[test]
fn the_dead_pid_script_leaves_a_runtime_file_whose_pid_no_longer_runs() {
    let env = TestEnv::new();
    let (process, _) = start(&env, "socket", "daemon/dead-pid.json", &[]);
    let pid = process.child().id();

    let (status, stderr) = finish(&process);

    assert_eq!(status.code(), Some(101), "{stderr}");
    let found = RuntimeFile::read(&runtime_file(env.home())).unwrap();
    assert_eq!(found.pid, pid);
    let probe = shell(
        &env,
        &format!("kill -0 {pid} 2>/dev/null"),
        &format!("tasklist /NH /FI \"PID eq {pid}\" | find \" {pid} \""),
    );
    assert!(!probe.close_stdin_and_wait().unwrap().success());
}

#[test]
fn a_daemon_started_after_a_dead_one_replaces_its_files() {
    let env = TestEnv::new();
    let (dead, _) = start(&env, "socket", "daemon/dead-pid.json", &[]);
    let (status, stderr) = finish(&dead);
    assert_eq!(status.code(), Some(101), "{stderr}");

    let (process, _) = start(
        &env,
        "socket",
        "daemon/hello-refused-protocol-version-unsupported.json",
        &[],
    );

    let found = RuntimeFile::read(&runtime_file(env.home())).unwrap();
    assert_eq!(found.pid, process.child().id());
    refused_to_its_end(&found, &process);
}

#[test]
fn the_dropped_connection_script_closes_mid_call_after_its_expect() {
    let env = TestEnv::new();
    let record = env.folder().join("record.jsonl");
    let (process, _) = start(
        &env,
        "socket",
        "daemon/connection-dropped-mid-call.json",
        &["--record", record.to_str().unwrap()],
    );
    let found = RuntimeFile::read(&runtime_file(env.home())).unwrap();
    let mut client = TinyClient::found_through(&found);
    client.hello("0.1", &found.token);
    assert_eq!(client.next().unwrap()["result"]["product"], "collie");

    client.request("engine.info", &json!({}));

    assert_eq!(client.next(), None);
    let (status, stderr) = finish(&process);
    assert!(status.success(), "{stderr}");
    // The engine read the call before it closed, and answered nothing after.
    let seen: Vec<Value> = std::fs::read_to_string(&record)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let last = seen.last().unwrap();
    assert_eq!(
        (&last["from"], &last["message"]["method"]),
        (&json!("client"), &json!("engine.info")),
        "{seen:?}"
    );
}

#[cfg(unix)]
#[test]
fn the_runtime_file_and_the_socket_are_for_their_owner_only() {
    use std::os::unix::fs::PermissionsExt as _;
    let env = TestEnv::new();
    let (process, reported) = start(
        &env,
        "socket",
        "daemon/hello-refused-protocol-version-unsupported.json",
        &[],
    );

    let file = std::fs::metadata(runtime_file(env.home())).unwrap();
    let socket = std::fs::metadata(&reported.address).unwrap();

    assert_eq!(file.permissions().mode() & 0o777, 0o600);
    assert_eq!(socket.permissions().mode() & 0o777, 0o600);
    // A socket the home's path is too long for sits in a folder of its own,
    // which only its owner may enter.
    let socket_folder = Path::new(&reported.address).parent().unwrap();
    if !socket_folder.starts_with(env.home()) {
        let folder = std::fs::metadata(socket_folder).unwrap();
        assert_eq!(folder.permissions().mode() & 0o777, 0o700);
    }
    refused_to_its_end(
        &RuntimeFile::read(&runtime_file(env.home())).unwrap(),
        &process,
    );
}

/// Sends a raw HTTP/1.1 WebSocket upgrade to `address` with `extra_headers`
/// (each ending in `\r\n`), reads the response headers, and returns the
/// kept-open stream and response head.
fn raw_websocket_upgrade(address: &str, extra_headers: &str) -> (TcpStream, String) {
    let mut stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(DEADLINE)).unwrap();
    stream.set_write_timeout(Some(DEADLINE)).unwrap();
    let request = format!(
        "GET / HTTP/1.1\r\n\
         Host: {address}\r\n\
         Origin: http://{address}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\
         {extra_headers}\r\n"
    );
    stream.write_all(request.as_bytes()).unwrap();
    stream.flush().unwrap();
    let mut response = Vec::new();
    let mut byte = [0u8; 1];
    while !response.ends_with(b"\r\n\r\n") {
        let n = stream.read(&mut byte).unwrap();
        assert!(n > 0, "unexpected EOF reading WebSocket upgrade response");
        response.push(byte[0]);
    }
    (stream, String::from_utf8(response).unwrap())
}

/// Sends one masked RFC 6455 text frame over a raw upgraded TCP stream.
fn send_masked_text_frame(stream: &mut TcpStream, text: &str) {
    let payload = text.as_bytes();
    let mask = [0x12u8, 0x34, 0x56, 0x78];
    let mut frame = Vec::with_capacity(payload.len() + 8);
    frame.push(0x81);
    if payload.len() < 126 {
        frame.push(0x80 | u8::try_from(payload.len()).unwrap());
    } else {
        frame.push(0x80 | 0x7e);
        let len = u16::try_from(payload.len()).unwrap();
        frame.extend_from_slice(&len.to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    for (index, byte) in payload.iter().enumerate() {
        frame.push(byte ^ mask[index % 4]);
    }
    stream.write_all(&frame).unwrap();
    stream.flush().unwrap();
}

/// Waits for `process` to exit within `limit`, returning its status and stderr.
fn finish_within(process: &Process, limit: Duration) -> (ExitStatus, String) {
    let started = std::time::Instant::now();
    let mut child = process.child();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            started.elapsed() < limit,
            "goodfetch-scripted-engine did not exit within {limit:?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    (status, stderr)
}

#[test]
fn a_websocket_subprotocol_mismatch_ends_promptly_when_client_lingers() {
    let env = TestEnv::new();
    let (process, reported) = start(
        &env,
        "websocket",
        "daemon/hello-refused-protocol-version-unsupported.json",
        &["--subprotocol", "goodfetch.v0"],
    );
    let (_lingering_stream, response) = raw_websocket_upgrade(
        &reported.address,
        "Sec-WebSocket-Protocol: goodfetch.v99\r\n",
    );
    assert!(
        response.starts_with("HTTP/1.1 101"),
        "expected 101 Switching Protocols, got: {response}"
    );
    assert!(
        !response
            .to_ascii_lowercase()
            .contains("sec-websocket-protocol"),
        "mismatched subprotocol must not be echoed: {response}"
    );

    // Keep `_lingering_stream` open without sending a Close frame or FIN,
    // matching Node 26 undici after rejecting a subprotocol mismatch.
    let (status, stderr) = finish_within(&process, DEADLINE);
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert_eq!(failure(&stderr), "unused_step", "{stderr}");
}

#[test]
fn a_websocket_subprotocol_mismatch_still_catches_a_buggy_client_sending_hello() {
    let env = TestEnv::new();
    let (process, reported) = start(
        &env,
        "websocket",
        "daemon/hello-refused-protocol-version-unsupported.json",
        &["--subprotocol", "goodfetch.v0"],
    );
    let (mut stream, response) = raw_websocket_upgrade(
        &reported.address,
        "Sec-WebSocket-Protocol: goodfetch.v99\r\n",
    );
    assert!(response.starts_with("HTTP/1.1 101"), "{response}");

    let wrong_hello = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "hello",
        "params": {
            "protocol_version": "0.2",
            "surface": "cli",
            "token": "wrong-token",
            "needs": "collie",
            "product_version": "0.1.0",
        },
    });
    send_masked_text_frame(&mut stream, &wrong_hello.to_string());

    let (status, stderr) = finish_within(&process, DEADLINE);
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert_eq!(failure(&stderr), "unexpected_message", "{stderr}");
}

#[test]
fn a_websocket_handshake_reads_all_sec_websocket_protocol_headers() {
    let env = TestEnv::new();
    let (process, reported) = start(
        &env,
        "websocket",
        "daemon/hello-refused-protocol-version-unsupported.json",
        &["--subprotocol", "goodfetch.v0"],
    );
    let (mut stream, response) = raw_websocket_upgrade(
        &reported.address,
        "Sec-WebSocket-Protocol: other.v1\r\nSec-WebSocket-Protocol: goodfetch.v0\r\n",
    );
    assert!(response.starts_with("HTTP/1.1 101"), "{response}");
    assert!(
        response
            .to_ascii_lowercase()
            .contains("sec-websocket-protocol: goodfetch.v0"),
        "expected matched subprotocol from second header: {response}"
    );

    let hello = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "hello",
        "params": {
            "protocol_version": "0.2",
            "surface": "cli",
            "token": TOKEN,
            "needs": "collie",
            "product_version": "0.1.0",
        },
    });
    send_masked_text_frame(&mut stream, &hello.to_string());

    let (status, stderr) = finish_within(&process, DEADLINE);
    assert!(status.success(), "{stderr}");
}
