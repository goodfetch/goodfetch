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
use goodfetch_protocol::convert::{DocumentOmissionReason, DocumentPageStatus, DocumentTextStatus};
use goodfetch_protocol::error_code::ErrorCode;
use goodfetch_protocol::page::HtmlKind;
use goodfetch_test_support::{RuntimeFile, StrictStdout, TestEnv};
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

/// Covers: `command:convert`, `operation:document.convert`, `error:convert_encoding_unresolved`, `error:convert_input_invalid`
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

    // 4. Oversized input (both stdin and local file) and unresolved encoding fail cleanly.
    let oversized_out = run_collie_convert(
        &env,
        &["convert", "-", "--attached", "--max-bytes", "8", "--json"],
        Some(stdin_html),
        &[],
    );
    assert!(!oversized_out.status.success());
    let oversized_json: Value = serde_json::from_slice(&oversized_out.stdout).unwrap();
    assert_eq!(oversized_json["error"]["code"], "response_limit_exceeded");

    let oversized_file_out = run_collie_convert(
        &env,
        &[
            "convert",
            html_path.to_str().unwrap(),
            "--attached",
            "--max-bytes",
            "8",
            "--json",
        ],
        None,
        &[],
    );
    assert!(!oversized_file_out.status.success());
    let oversized_file_json: Value = serde_json::from_slice(&oversized_file_out.stdout).unwrap();
    assert_eq!(
        oversized_file_json["error"]["code"],
        "response_limit_exceeded"
    );

    // 5. Offline zero-egress check: external subresources on a local listener receive 0 hits.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind local listener");
    listener
        .set_nonblocking(true)
        .expect("set listener nonblocking");
    let addr = listener.local_addr().expect("listener addr");
    let external_html = format!(
        "<!doctype html><html><head><link rel=\"stylesheet\" href=\"http://{addr}/s.css\"></head><body><article><p>Offline</p><img src=\"http://{addr}/p.png\" alt=\"x\"></article></body></html>"
    );
    let offline_out = run_collie_convert(
        &env,
        &[
            "convert",
            "-",
            "--attached",
            "--format",
            "markdown",
            "--format",
            "images",
            "--json",
        ],
        Some(external_html.as_bytes()),
        &[],
    );
    assert!(
        offline_out.status.success(),
        "offline convert failed: stderr={}",
        String::from_utf8_lossy(&offline_out.stderr)
    );
    assert!(
        matches!(listener.accept(), Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "offline document.convert must make zero network connections to external subresources"
    );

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

/// Builds a synthetic 4-page PDF 1.4 with:
/// - page 1: selectable text (`Quarterly PDF Summary`)
/// - page 2: scanned Image `XObject` `/Im1` with no selectable text
/// - page 3: blank page with no `/Contents`
/// - page 4: corrupt `FlateDecode` stream (unreadable page)
fn build_multi_status_pdf() -> Vec<u8> {
    let text_stream = concat!(
        "BT /F1 20 Tf 72 720 Td (Quarterly PDF Summary) Tj ET\n",
        "BT /F1 12 Tf 72 680 Td (Selectable text on page one.) Tj ET\n",
    );
    let scanned_stream = "q 200 0 0 200 72 500 cm /Im1 Do Q";
    let image_bytes: &[u8] = &[0xFF, 0x00, 0x00, 0xFF];
    let corrupt_flate: &[u8] = &[0x78, 0x9C, 0xFF, 0xFE, 0x00, 0x01, 0x02];

    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    let push_obj = |out: &mut Vec<u8>, offsets: &mut Vec<usize>, id: usize, body: &[u8]| {
        offsets.push(out.len());
        out.extend_from_slice(format!("{id} 0 obj\n").as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    };

    // 1: Catalog
    push_obj(
        &mut out,
        &mut offsets,
        1,
        b"<< /Type /Catalog /Pages 2 0 R >>",
    );
    // 2: Pages
    push_obj(
        &mut out,
        &mut offsets,
        2,
        b"<< /Type /Pages /Kids [3 0 R 5 0 R 7 0 R 8 0 R] /Count 4 >>",
    );
    // 3: Page 1 (text)
    push_obj(
        &mut out,
        &mut offsets,
        3,
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources 10 0 R /Contents 4 0 R >>",
    );
    // 4: Page 1 content stream
    push_obj(
        &mut out,
        &mut offsets,
        4,
        format!(
            "<< /Length {} >>\nstream\n{text_stream}\nendstream",
            text_stream.len()
        )
        .as_bytes(),
    );
    // 5: Page 2 (scanned image)
    push_obj(
        &mut out,
        &mut offsets,
        5,
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources 10 0 R /Contents 6 0 R >>",
    );
    // 6: Page 2 content stream
    push_obj(
        &mut out,
        &mut offsets,
        6,
        format!(
            "<< /Length {} >>\nstream\n{scanned_stream}\nendstream",
            scanned_stream.len()
        )
        .as_bytes(),
    );
    // 7: Page 3 (blank)
    push_obj(
        &mut out,
        &mut offsets,
        7,
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources 10 0 R >>",
    );
    // 8: Page 4 (corrupt FlateDecode stream)
    push_obj(
        &mut out,
        &mut offsets,
        8,
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources 10 0 R /Contents 9 0 R >>",
    );
    // 9: Page 4 corrupt FlateDecode stream
    let mut obj9 = format!(
        "<< /Filter /FlateDecode /Length {} >>\nstream\n",
        corrupt_flate.len()
    )
    .into_bytes();
    obj9.extend_from_slice(corrupt_flate);
    obj9.extend_from_slice(b"\nendstream");
    push_obj(&mut out, &mut offsets, 9, &obj9);
    // 10: Shared Resources
    push_obj(
        &mut out,
        &mut offsets,
        10,
        b"<< /Font << /F1 11 0 R >> /XObject << /Im1 12 0 R >> >>",
    );
    // 11: Helvetica font
    push_obj(
        &mut out,
        &mut offsets,
        11,
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>",
    );
    // 12: Image XObject
    let mut obj12 = format!(
        "<< /Type /XObject /Subtype /Image /Width 2 /Height 2 /ColorSpace /DeviceGray /BitsPerComponent 8 /Length {} >>\nstream\n",
        image_bytes.len()
    )
    .into_bytes();
    obj12.extend_from_slice(image_bytes);
    obj12.extend_from_slice(b"\nendstream");
    push_obj(&mut out, &mut offsets, 12, &obj12);

    let xref_offset = out.len();
    out.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).as_bytes(),
    );
    for offset in offsets {
        out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
            13
        )
        .as_bytes(),
    );
    out
}

/// Covers: `command:convert`, `command:document.convert`, `operation:document.convert`, `error:convert_format_unsupported`, `error:convert_input_invalid`
#[test]
fn pdf_convert_end_to_end_across_cli_sdk_http_rpc_and_mcp() {
    let env = TestEnv::new();
    let dir = tempfile::tempdir().expect("tempdir");
    let pdf_bytes = build_multi_status_pdf();
    let pdf_path = dir.path().join("quarterly.pdf");
    std::fs::write(&pdf_path, &pdf_bytes).expect("write pdf fixture");

    // 1. CLI PDF conversion: text + per-page-markdown + layout + blank/scanned/unreadable pages.
    let cli_out = run_collie_convert(
        &env,
        &[
            "convert",
            pdf_path.to_str().unwrap(),
            "--attached",
            "--format",
            "text",
            "--format",
            "per-page-markdown",
            "--format",
            "layout",
            "--json",
        ],
        None,
        &[],
    );
    assert!(
        cli_out.status.success(),
        "CLI PDF convert failed: stderr={}",
        String::from_utf8_lossy(&cli_out.stderr)
    );
    let cli_json: Value = serde_json::from_slice(&cli_out.stdout).expect("valid JSON stdout");
    assert_eq!(cli_json["content_type"], "application/pdf");
    assert_eq!(cli_json["text_status"], "present");
    assert!(
        cli_json["text"]
            .as_str()
            .unwrap_or_default()
            .contains("Quarterly PDF Summary"),
        "{cli_json}"
    );
    let cli_pages = cli_json["pages"].as_array().expect("pages array");
    assert_eq!(cli_pages.len(), 4, "{cli_json}");
    assert_eq!(cli_pages[0]["status"], "text");
    assert!(
        cli_pages[0]["markdown"]
            .as_str()
            .unwrap_or_default()
            .contains("Quarterly PDF Summary")
    );
    assert_ne!(
        cli_pages[0]["layout"].as_array().unwrap().as_slice(),
        &[] as &[serde_json::Value]
    );
    assert_eq!(cli_pages[1]["status"], "scanned");
    assert_eq!(
        cli_pages[1]["omission_reason"],
        "scanned_no_selectable_text"
    );
    assert_eq!(cli_pages[2]["status"], "blank");
    assert_eq!(cli_pages[2]["omission_reason"], "blank_page");
    assert_eq!(cli_pages[3]["status"], "unreadable");
    assert_eq!(cli_pages[3]["omission_reason"], "unreadable_page");
    let cli_omissions = cli_json["omissions"].as_array().expect("omissions array");
    assert!(
        cli_omissions
            .iter()
            .any(|o| o["page"] == 2 && o["reason"] == "scanned_no_selectable_text"),
        "{cli_json}"
    );
    assert!(
        cli_omissions
            .iter()
            .any(|o| o["page"] == 3 && o["reason"] == "blank_page"),
        "{cli_json}"
    );
    assert!(
        cli_omissions
            .iter()
            .any(|o| o["page"] == 4 && o["reason"] == "unreadable_page"),
        "{cli_json}"
    );

    // 2. CLI negative checks: incompatible markdown+html, ocr, corrupt PDF, declared octet-stream.
    let incompat_out = run_collie_convert(
        &env,
        &[
            "convert",
            pdf_path.to_str().unwrap(),
            "--attached",
            "--format",
            "markdown",
            "--format",
            "html:raw",
            "--json",
        ],
        None,
        &[],
    );
    assert!(!incompat_out.status.success());
    let incompat_json: Value = serde_json::from_slice(&incompat_out.stdout).unwrap();
    assert_eq!(incompat_json["error"]["code"], "convert_format_unsupported");

    let ocr_out = run_collie_convert(
        &env,
        &[
            "convert",
            pdf_path.to_str().unwrap(),
            "--attached",
            "--format",
            "text",
            "--format",
            "ocr",
            "--json",
        ],
        None,
        &[],
    );
    assert!(!ocr_out.status.success());
    let ocr_json: Value = serde_json::from_slice(&ocr_out.stdout).unwrap();
    assert_eq!(ocr_json["error"]["code"], "convert_format_unsupported");

    let corrupt_out = run_collie_convert(
        &env,
        &[
            "convert",
            "-",
            "--attached",
            "--content-type",
            "application/pdf",
            "--json",
        ],
        Some(b"%PDF-1.7\ncorrupt-body-not-a-pdf"),
        &[],
    );
    assert!(!corrupt_out.status.success());
    let corrupt_json: Value = serde_json::from_slice(&corrupt_out.stdout).unwrap();
    assert_eq!(corrupt_json["error"]["code"], "convert_input_invalid");

    let octet_out = run_collie_convert(
        &env,
        &[
            "convert",
            pdf_path.to_str().unwrap(),
            "--attached",
            "--content-type",
            "application/octet-stream",
            "--json",
        ],
        None,
        &[],
    );
    assert!(!octet_out.status.success());
    let octet_json: Value = serde_json::from_slice(&octet_out.stdout).unwrap();
    assert_eq!(octet_json["error"]["code"], "convert_format_unsupported");

    // 3. Rust SDK PDF conversion + incompatible/ocr/corrupt error checks.
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async {
        let options = ConnectOptions::default()
            .environment([("GOODFETCH_HOME".into(), env.home().as_os_str().to_owned())].into());
        let collie = Collie::connect(options).await.expect("connect collie");

        let answer = collie
            .convert(&ConvertParams {
                bytes: BASE64.encode(&pdf_bytes),
                content_type: Some("application/pdf".to_owned()),
                filename: Some("quarterly.pdf".to_owned()),
                encoding: None,
                base_url: None,
                formats: Some(ConvertFormats {
                    text: Some(true),
                    per_page_markdown: Some(true),
                    layout: Some(true),
                    ..ConvertFormats::default()
                }),
                fields: BTreeMap::new(),
                max_bytes: None,
            })
            .await
            .expect("SDK PDF convert succeeds");
        assert_eq!(answer.content_type, "application/pdf");
        assert_eq!(answer.text_status, Some(DocumentTextStatus::Present));
        let pages = answer.pages.as_ref().expect("pages present");
        assert_eq!(pages.len(), 4);
        assert_eq!(pages[0].status, DocumentPageStatus::Text);
        assert_eq!(pages[1].status, DocumentPageStatus::Scanned);
        assert_eq!(pages[2].status, DocumentPageStatus::Blank);
        assert_eq!(pages[3].status, DocumentPageStatus::Unreadable);
        assert!(
            answer.omissions.iter().any(|o| o.page == Some(2)
                && o.reason == DocumentOmissionReason::ScannedNoSelectableText)
        );
        assert!(
            answer
                .omissions
                .iter()
                .any(|o| o.page == Some(3) && o.reason == DocumentOmissionReason::BlankPage)
        );
        assert!(
            answer
                .omissions
                .iter()
                .any(|o| o.page == Some(4) && o.reason == DocumentOmissionReason::UnreadablePage)
        );

        let err_incompat = collie
            .convert(&ConvertParams {
                bytes: BASE64.encode(&pdf_bytes),
                content_type: Some("application/pdf".to_owned()),
                filename: None,
                encoding: None,
                base_url: None,
                formats: Some(ConvertFormats {
                    markdown: Some(true),
                    html: Some(HtmlKind::Raw),
                    ..ConvertFormats::default()
                }),
                fields: BTreeMap::new(),
                max_bytes: None,
            })
            .await
            .expect_err("markdown + html on PDF fails");
        assert_eq!(err_incompat.code(), ErrorCode::CONVERT_FORMAT_UNSUPPORTED);

        let err_ocr = collie
            .convert(&ConvertParams {
                bytes: BASE64.encode(&pdf_bytes),
                content_type: Some("application/pdf".to_owned()),
                filename: None,
                encoding: None,
                base_url: None,
                formats: Some(ConvertFormats {
                    text: Some(true),
                    ocr: Some(true),
                    ..ConvertFormats::default()
                }),
                fields: BTreeMap::new(),
                max_bytes: None,
            })
            .await
            .expect_err("ocr fails without OCR assets");
        assert_eq!(err_ocr.code(), ErrorCode::CONVERT_FORMAT_UNSUPPORTED);

        collie.close().await.expect("close collie");
    });

    // 4. HTTP JSON-RPC PDF conversion.
    let http_env = TestEnv::new();
    http_env.user_configuration(
        "daemon.idle_timeout = 60000\nhttp_listener.enabled = true\nhttp_listener.port = 0\n",
    );
    let _stops = StopsTheDaemon::of(&http_env, COLLIE);
    json_of(COLLIE.as_ref(), &http_env, &["daemon", "start", "--json"]);
    let found = RuntimeFile::read(&runtime_file(&http_env)).expect("runtime file");
    let mut client = daemon_client(&found);
    let status = client.call(1, "daemon.status", &json!({}));
    let http_addr: SocketAddr = status["result"]["http_listener"]
        .as_str()
        .expect("http listener bound")
        .parse()
        .unwrap();
    let bearer_json = json_of(
        COLLIE.as_ref(),
        &http_env,
        &["daemon", "http-listener-token", "--json"],
    );
    let bearer = bearer_json["token"].as_str().expect("token string");

    let rpc_body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "document.convert",
        "params": {
            "bytes": BASE64.encode(&pdf_bytes),
            "content_type": "application/pdf",
            "formats": { "text": true, "per_page_markdown": true, "layout": true }
        }
    })
    .to_string();
    let mut stream = TcpStream::connect(http_addr).expect("connect http listener");
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let protocol = PROTOCOL_VERSION.to_string();
    let request = format!(
        "POST /v1/rpc HTTP/1.1\r\nHost: {http_addr}\r\nAuthorization: Bearer {bearer}\r\nGoodfetch-Protocol: {protocol}\r\nGoodfetch-Product: collie\r\nGoodfetch-Form: catalog\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{rpc_body}",
        rpc_body.len()
    );
    stream.write_all(request.as_bytes()).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let http_text = String::from_utf8(raw).unwrap();
    let (head, resp_body) = http_text.split_once("\r\n\r\n").unwrap();
    assert!(head.contains(" 200 "), "expected HTTP 200, got: {head}");
    let rpc_json: Value = serde_json::from_str(resp_body).unwrap();
    assert_eq!(rpc_json["result"]["content_type"], "application/pdf");
    assert_eq!(rpc_json["result"]["pages"].as_array().unwrap().len(), 4);

    // 5. MCP stdio projection (`document_convert` in `full` profile).
    let mcp_env = TestEnv::new();
    let mut mcp_cmd = Command::new(COLLIE);
    mcp_cmd
        .env_clear()
        .envs(mcp_env.env_os())
        .args(["mcp", "--attached", "--profile", "full"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mcp_proc = mcp_env.spawn(&mut mcp_cmd).expect("spawn mcp");
    let mut mcp_stdout = StrictStdout::of(&mcp_proc)
        .unwrap()
        .within(Duration::from_secs(15));
    let mut mcp_stdin = mcp_proc.child().stdin.take().unwrap();
    let send_mcp = |stdin: &mut std::process::ChildStdin, value: &Value| {
        let mut bytes = serde_json::to_vec(value).unwrap();
        bytes.push(b'\n');
        stdin.write_all(&bytes).unwrap();
        stdin.flush().unwrap();
    };
    send_mcp(
        &mut mcp_stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "convert-pdf-mcp", "version": "1.0.0" }
            }
        }),
    );
    let _init = mcp_stdout.try_next().unwrap().expect("init reply");
    send_mcp(
        &mut mcp_stdin,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    );
    send_mcp(
        &mut mcp_stdin,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
    );
    let listed = mcp_stdout.try_next().unwrap().expect("tools/list reply");
    assert!(
        listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "document_convert"),
        "full MCP profile exposes document_convert"
    );
    send_mcp(
        &mut mcp_stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "document_convert",
                "arguments": {
                    "bytes": BASE64.encode(&pdf_bytes),
                    "content_type": "application/pdf",
                    "formats": { "text": true, "per_page_markdown": true, "layout": true }
                }
            }
        }),
    );
    let converted = mcp_stdout
        .try_next()
        .unwrap()
        .expect("document_convert reply");
    assert_ne!(
        converted["result"]["isError"],
        Value::Bool(true),
        "{converted}"
    );
    let sc = &converted["result"]["structuredContent"];
    assert_eq!(sc["content_type"], "application/pdf");
    assert_eq!(sc["pages"].as_array().unwrap().len(), 4);
    assert!(
        sc["text"]
            .as_str()
            .unwrap_or_default()
            .contains("Quarterly PDF Summary")
    );
    drop(mcp_stdin);
    assert_eq!(
        mcp_stdout.try_next().expect("clean EOF on stdout"),
        None,
        "no trailing non-JSON-RPC output on stdout"
    );
    let mcp_status = mcp_proc.child().wait().expect("wait for mcp exit");
    assert!(
        mcp_status.success(),
        "mcp server exited cleanly: {mcp_status}"
    );
}
