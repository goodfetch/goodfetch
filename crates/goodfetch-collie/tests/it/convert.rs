//! End-to-end integration tests for offline byte conversion (`document.convert`,
//! spec #4755 / #4852; ADR 0119) across CLI (file, stdin, explicit remote
//! transfer naming), Rust SDK, MCP projection, and HTTP JSON-RPC listener.
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests spawn the real executable, write fixture files, and connect over TCP"
)]
#![expect(
    clippy::disallowed_types,
    reason = "integration tests use std::process::Command and TcpStream against the real executable"
)]

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::process::{Command, Stdio};
use std::time::Duration;

use data_encoding::BASE64;
use goodfetch_collie::{Collie, ConnectOptions, ConvertFormats, ConvertParams};
use goodfetch_protocol::catalog::PROTOCOL_VERSION;
use goodfetch_protocol::error_code::ErrorCode;
use goodfetch_test_support::{RuntimeFile, TestEnv};
use serde_json::{Value, json};

use crate::COLLIE;
use crate::daemon::{StopsTheDaemon, json_of, runtime_file};
use crate::daemon_client;

fn run_collie_convert(
    env: &TestEnv,
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
    extra_env: &[(&str, &str)],
) -> std::process::Output {
    let mut cmd = Command::new(COLLIE);
    cmd.env_clear()
        .env("GOODFETCH_HOME", env.home())
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    if stdin_bytes.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    let mut child = cmd.spawn().expect("spawn goodfetch-collie convert");
    if let Some(bytes) = stdin_bytes {
        child
            .stdin
            .take()
            .expect("stdin piped")
            .write_all(bytes)
            .expect("write stdin");
    }
    child.wait_with_output().expect("wait for convert")
}

#[test]
fn cli_convert_file_and_stdin_offline_no_persistence_and_remote_notice() {
    let env = TestEnv::new();
    let dir = tempfile::tempdir().expect("tempdir");

    // 1. Non-UTF-8 Shift_JIS HTML file with relative link and named field.
    let mut sjis_html = b"<!doctype html><html><body><article><h1>".to_vec();
    sjis_html.extend_from_slice(&[0x93, 0xFA, 0x96, 0x7B, 0x8C, 0xEA]);
    sjis_html.extend_from_slice(
        b"</h1><p>See <a href=\"chapters/one.html\">Chapter One</a> for offline resolution.</p></article></body></html>",
    );
    let html_path = dir.path().join("doc.html");
    std::fs::write(&html_path, &sjis_html).expect("write fixture");

    let file_out = run_collie_convert(
        &env,
        &[
            "convert",
            html_path.to_str().unwrap(),
            "--attached",
            "--encoding",
            "shift_jis",
            "--base-url",
            "https://docs.example.test/manual/index.html",
            "--format",
            "markdown",
            "--format",
            "links",
            "--field",
            "heading=h1",
            "--json",
        ],
        None,
        &[],
    );
    assert!(
        file_out.status.success(),
        "file convert failed: stderr={}",
        String::from_utf8_lossy(&file_out.stderr)
    );
    let stderr_str = String::from_utf8_lossy(&file_out.stderr);
    assert!(
        stderr_str.contains("engine: attached (local)"),
        "stderr must name selected local engine: {stderr_str}"
    );
    let file_json: Value = serde_json::from_slice(&file_out.stdout).expect("valid JSON stdout");
    assert_eq!(file_json["content_type"], "text/html");
    assert_eq!(file_json["encoding"], "Shift_JIS");
    assert_eq!(file_json["encoding_source"], "forced");
    assert_eq!(
        file_json["base_url"],
        "https://docs.example.test/manual/index.html"
    );
    assert_eq!(file_json["fields"]["heading"], "日本語");
    assert_eq!(
        file_json["links"][0]["url"],
        "https://docs.example.test/manual/chapters/one.html"
    );

    // 2. Stdin conversion: NEVER invents a URL, zero Runs/persistence created.
    let stdin_html =
        b"<!doctype html><html><body><article><p>Read <a href=\"rel.html\">Rel</a></p></article></body></html>";
    let stdin_out = run_collie_convert(
        &env,
        &[
            "convert",
            "-",
            "--attached",
            "--format",
            "markdown",
            "--format",
            "links",
            "--json",
        ],
        Some(stdin_html),
        &[],
    );
    assert!(
        stdin_out.status.success(),
        "stdin convert failed: stderr={}",
        String::from_utf8_lossy(&stdin_out.stderr)
    );
    let stdin_json: Value = serde_json::from_slice(&stdin_out.stdout).expect("valid JSON stdout");
    assert!(
        stdin_json.get("base_url").is_none() || stdin_json["base_url"].is_null(),
        "stdin conversion must never invent a URL: {stdin_json}"
    );
    assert!(stdin_json["links"][0]["url"].is_null());
    assert_eq!(stdin_json["links"][0]["href"], "rel.html");

    // Zero runs or implicit output files created under GOODFETCH_HOME/runs.
    let runs_dir = env.home().join("runs");
    assert!(
        !runs_dir.exists() || std::fs::read_dir(&runs_dir).map_or(true, |mut d| d.next().is_none()),
        "convert must not create any Run or persisted output in GOODFETCH_HOME/runs"
    );

    // 3. Explicit remote byte transfer notice before sending.
    let remote_out = run_collie_convert(
        &env,
        &["convert", "-", "--json"],
        Some(stdin_html),
        &[
            ("GOODFETCH_URL", "ws://127.0.0.1:1"),
            ("GOODFETCH_TOKEN", "test-remote-token-not-real"),
        ],
    );
    assert!(!remote_out.status.success(), "unreachable remote must fail");
    let remote_stderr = String::from_utf8_lossy(&remote_out.stderr);
    assert!(
        remote_stderr.contains("engine: remote (ws://127.0.0.1:1)")
            && remote_stderr.contains(&format!("transferring {} bytes", stdin_html.len())),
        "stderr must explicitly name remote transfer before sending: {remote_stderr}"
    );

    // 4. Oversized input and unresolved encoding fail cleanly.
    let oversized_out = run_collie_convert(
        &env,
        &["convert", "-", "--attached", "--max-bytes", "8", "--json"],
        Some(stdin_html),
        &[],
    );
    assert!(!oversized_out.status.success());
    let oversized_json: Value = serde_json::from_slice(&oversized_out.stdout).unwrap();
    assert_eq!(oversized_json["error"]["code"], "response_limit_exceeded");

    let unresolved_out = run_collie_convert(
        &env,
        &["convert", "-", "--attached", "--json"],
        Some(b"<!doctype html><html><body><p>Bad \x80 byte</p></body></html>"),
        &[],
    );
    assert!(!unresolved_out.status.success());
    let unresolved_json: Value = serde_json::from_slice(&unresolved_out.stdout).unwrap();
    assert_eq!(
        unresolved_json["error"]["code"],
        "convert_encoding_unresolved"
    );
}

#[test]
fn sdk_convert_offline_late_meta_and_unresolved_error() {
    let env = TestEnv::new();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");

    rt.block_on(async {
        let options = ConnectOptions::default()
            .environment([("GOODFETCH_HOME".into(), env.home().as_os_str().to_owned())].into());
        let collie = Collie::connect(options).await.expect("connect collie");

        // Late <meta charset="shift_jis"> past the 1,024-byte sample boundary.
        let padding = "<!-- padding comment for late head charset -->\n".repeat(30);
        let mut bytes = format!(
            "<!doctype html><html><head>{padding}<meta charset=\"shift_jis\"></head><body><article><h1>"
        )
        .into_bytes();
        bytes.extend_from_slice(&[0x93, 0xFA, 0x96, 0x7B, 0x8C, 0xEA]);
        bytes.extend_from_slice(
            b"</h1><p>Body paragraph with <a href=\"next.html\">link</a>.</p></article></body></html>",
        );

        let params = ConvertParams {
            bytes: BASE64.encode(&bytes),
            content_type: None,
            filename: None,
            encoding: None,
            base_url: Some("https://offline.example.test/a/b.html".to_owned()),
            formats: Some(ConvertFormats {
                markdown: Some(true),
                text: Some(true),
                links: Some(true),
                ..ConvertFormats::default()
            }),
            fields: BTreeMap::from([("title".to_owned(), "h1".to_owned())]),
            max_bytes: None,
        };
        let answer = collie.convert(&params).await.expect("convert succeeds");
        assert_eq!(answer.encoding.as_deref(), Some("Shift_JIS"));
        assert_eq!(
            answer.base_url.as_deref(),
            Some("https://offline.example.test/a/b.html")
        );
        assert_eq!(answer.fields.get("title"), Some(&json!("日本語")));
        assert_eq!(
            answer.links.as_ref().unwrap()[0].url.as_deref(),
            Some("https://offline.example.test/a/next.html")
        );

        // Unresolved offline encoding returns typed CONVERT_ENCODING_UNRESOLVED.
        let bad = ConvertParams {
            bytes: BASE64.encode(b"<!doctype html><html><body><p>\x80</p></body></html>"),
            content_type: None,
            filename: None,
            encoding: None,
            base_url: None,
            formats: None,
            fields: BTreeMap::new(),
            max_bytes: None,
        };
        let err = collie
            .convert(&bad)
            .await
            .expect_err("unresolved bytes fail");
        assert_eq!(err.code(), ErrorCode::CONVERT_ENCODING_UNRESOLVED);

        collie.close().await.expect("close collie");
    });
}

#[test]
fn http_rpc_convert_succeeds_without_run_or_browser() {
    let env = TestEnv::new();
    env.user_configuration(
        "daemon.idle_timeout = 60000\nhttp_listener.enabled = true\nhttp_listener.port = 0\n",
    );
    let _stops = StopsTheDaemon::of(&env, COLLIE);
    json_of(COLLIE.as_ref(), &env, &["daemon", "start", "--json"]);

    let found = RuntimeFile::read(&runtime_file(&env)).expect("runtime file");
    let mut client = daemon_client(&found);
    let status = client.call(1, "daemon.status", &json!({}));
    let http_addr: SocketAddr = status["result"]["http_listener"]
        .as_str()
        .expect("http listener bound")
        .parse()
        .unwrap();
    let bearer_json = json_of(
        COLLIE.as_ref(),
        &env,
        &["daemon", "http-listener-token", "--json"],
    );
    let bearer = bearer_json["token"].as_str().expect("token string");

    let html = b"<!doctype html><html><body><article><h1>HTTP Offline</h1><p>Converted over POST /v1/rpc.</p></article></body></html>";
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "document.convert",
        "params": {
            "bytes": BASE64.encode(html),
            "formats": { "text": true }
        }
    })
    .to_string();

    let mut stream = TcpStream::connect(http_addr).expect("connect http listener");
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let protocol = PROTOCOL_VERSION.to_string();
    let request = format!(
        "POST /v1/rpc HTTP/1.1\r\nHost: {http_addr}\r\nAuthorization: Bearer {bearer}\r\nGoodfetch-Protocol: {protocol}\r\nGoodfetch-Product: collie\r\nGoodfetch-Form: catalog\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8(raw).unwrap();
    let (head, resp_body) = text.split_once("\r\n\r\n").unwrap();
    assert!(head.contains(" 200 "), "expected HTTP 200, got: {head}");
    let parsed: Value = serde_json::from_str(resp_body).unwrap();
    assert!(
        parsed["result"]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("HTTP Offline"),
        "unexpected HTTP RPC answer: {parsed}"
    );
    assert!(parsed["result"].get("base_url").is_none());
}
