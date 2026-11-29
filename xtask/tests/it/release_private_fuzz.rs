//! Tests for the private fuzzing repository workflows, crash deduplication
//! (private issue vs security advisory draft), and read-only private gates App
//! reader (spec #130, issue 320; ADR 0067).

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::Path;
use std::process::{Command, Output};
use std::thread;

use crate::workspace::Workspace;

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
}

fn run_xtask(workspace: &Workspace, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_xtask"))
        .current_dir(workspace.path())
        .args(args)
        .output()
        .expect("run xtask")
}

struct RecordedRequest {
    method: String,
    path: String,
    body: String,
}

/// Minimal local HTTP/1.1 stand-in for GitHub API and the private gates App.
struct FakeServer {
    base_url: String,
    handle: Option<thread::JoinHandle<Vec<RecordedRequest>>>,
}

impl FakeServer {
    #[expect(
        clippy::disallowed_types,
        reason = "local loopback HTTP/1.1 stand-in for private fuzzing and gates App tests"
    )]
    fn start(responses: Vec<(u16, &'static str)>) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind fake server");
        let addr = listener.local_addr().expect("local addr");
        let handle = thread::spawn(move || {
            let mut recorded = Vec::new();
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().expect("accept request");
                let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                let mut request_line = String::new();
                reader
                    .read_line(&mut request_line)
                    .expect("read request line");
                let mut parts = request_line.split_whitespace();
                let method = parts.next().unwrap_or("").to_owned();
                let path = parts.next().unwrap_or("").to_owned();
                let mut content_length = 0usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).expect("read header");
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some((name, val)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        content_length = val.trim().parse().unwrap_or(0);
                    }
                }
                let mut body_buf = vec![0u8; content_length];
                if content_length > 0 {
                    reader.read_exact(&mut body_buf).expect("read body");
                }
                recorded.push(RecordedRequest {
                    method,
                    path,
                    body: String::from_utf8_lossy(&body_buf).into_owned(),
                });
                let reply = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(reply.as_bytes()).expect("write response");
                let _ = stream.flush();
            }
            recorded
        });
        Self {
            base_url: format!("http://{addr}"),
            handle: Some(handle),
        }
    }

    fn finish(mut self) -> Vec<RecordedRequest> {
        self.handle
            .take()
            .expect("join fake server")
            .join()
            .expect("fake server thread")
    }
}

#[test]
fn private_fuzz_workflows_pin_images_by_digest_and_isolate_no_secret_build_job() {
    for file in ["fuzz-push.yml", "fuzz-nightly.yml", "fuzz-corpus.yml"] {
        let path = repo_root().join("ci/private-fuzz/workflows").join(file);
        let text = std::fs::read_to_string(&path).expect("read private fuzz workflow");
        assert!(
            text.contains("@sha256:"),
            "{file} must pin container images by digest"
        );
        assert!(
            text.contains("permissions: {}"),
            "{file} must start with empty permissions and give build zero permissions"
        );
        assert!(
            text.contains("persist-credentials: false"),
            "{file} build job must check out without credentials"
        );
        assert!(
            !text.contains("secrets."),
            "{file} must not leak secrets into build"
        );
    }
}

#[test]
fn fuzz_report_opens_private_issue_before_publication_and_joins_known_crash() {
    let workspace = Workspace::from_fixture("empty");

    // 1. First crash (no matching open issue) -> opens a new private issue.
    let server = FakeServer::start(vec![(200, "[]"), (201, r#"{"number":42}"#)]);
    let opened = run_xtask(
        &workspace,
        &[
            "release",
            "fuzz-report",
            "--api-url",
            &server.base_url,
            "--token",
            "fake-fuzz-token",
            "--repository",
            "goodfetch/goodfetch-fuzz",
            "--target",
            "protocol_frame",
            "--signature",
            "sig-abc123",
            "--summary",
            "panic at frame.rs:99",
        ],
    );
    assert!(
        opened.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&opened.stdout),
        String::from_utf8_lossy(&opened.stderr)
    );
    assert!(
        String::from_utf8_lossy(&opened.stdout)
            .contains("opened private issue goodfetch/goodfetch-fuzz#42")
    );
    let reqs = server.finish();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].method, "GET");
    assert_eq!(
        reqs[0].path,
        "/repos/goodfetch/goodfetch-fuzz/issues?state=open"
    );
    assert_eq!(reqs[1].method, "POST");
    assert_eq!(reqs[1].path, "/repos/goodfetch/goodfetch-fuzz/issues");
    assert!(reqs[1].body.contains("[fuzz-sig:sig-abc123]"));

    // 2. Known crash with same signature -> joins existing issue via comment.
    let server2 = FakeServer::start(vec![
        (
            200,
            r#"[{"number":42,"title":"Crash in protocol_frame [fuzz-sig:sig-abc123]","body":""}]"#,
        ),
        (201, r#"{"id":7}"#),
    ]);
    let joined = run_xtask(
        &workspace,
        &[
            "release",
            "fuzz-report",
            "--api-url",
            &server2.base_url,
            "--token",
            "fake-fuzz-token",
            "--repository",
            "goodfetch/goodfetch-fuzz",
            "--target",
            "protocol_frame",
            "--signature",
            "sig-abc123",
            "--summary",
            "reproduced on nightly",
        ],
    );
    assert!(joined.status.success());
    assert!(
        String::from_utf8_lossy(&joined.stdout)
            .contains("joined private issue goodfetch/goodfetch-fuzz#42")
    );
    let reqs2 = server2.finish();
    assert_eq!(reqs2.len(), 2);
    assert_eq!(reqs2[1].method, "POST");
    assert_eq!(
        reqs2[1].path,
        "/repos/goodfetch/goodfetch-fuzz/issues/42/comments"
    );
}

#[test]
fn fuzz_report_opens_advisory_draft_after_publication_and_joins_known_advisory() {
    let workspace = Workspace::from_fixture("empty");

    let server = FakeServer::start(vec![
        (200, "[]"),
        (201, r#"{"ghsa_id":"GHSA-1111-2222-3333"}"#),
    ]);
    let opened = run_xtask(
        &workspace,
        &[
            "release",
            "fuzz-report",
            "--api-url",
            &server.base_url,
            "--token",
            "fake-fuzz-token",
            "--repository",
            "goodfetch/goodfetch",
            "--target",
            "html_clean",
            "--signature",
            "sig-pub999",
            "--summary",
            "OOB read",
            "--published",
        ],
    );
    assert!(opened.status.success());
    assert!(
        String::from_utf8_lossy(&opened.stdout)
            .contains("opened advisory draft GHSA-1111-2222-3333")
    );
    let reqs = server.finish();
    assert_eq!(reqs.len(), 2);
    assert_eq!(
        reqs[1].path,
        "/repos/goodfetch/goodfetch/security-advisories"
    );

    // Known advisory -> joins existing without creating a second draft.
    let server2 = FakeServer::start(vec![(
        200,
        r#"[{"ghsa_id":"GHSA-1111-2222-3333","summary":"Fuzz crash in html_clean [fuzz-sig:sig-pub999]","description":""}]"#,
    )]);
    let joined = run_xtask(
        &workspace,
        &[
            "release",
            "fuzz-report",
            "--api-url",
            &server2.base_url,
            "--token",
            "fake-fuzz-token",
            "--repository",
            "goodfetch/goodfetch",
            "--target",
            "html_clean",
            "--signature",
            "sig-pub999",
            "--summary",
            "reproduced",
            "--published",
        ],
    );
    assert!(joined.status.success());
    assert!(
        String::from_utf8_lossy(&joined.stdout)
            .contains("joined advisory draft GHSA-1111-2222-3333")
    );
    let reqs2 = server2.finish();
    assert_eq!(reqs2.len(), 1, "must not POST a duplicate advisory draft");
}

#[test]
fn private_gates_reader_returns_pass_or_hold_without_posting_public_commit_statuses() {
    let workspace = Workspace::from_fixture("empty");

    // 1. Pass decision -> exit 0, strictly GET only.
    let pass_server = FakeServer::start(vec![(200, r#"{"decision":"pass","reasons":[]}"#)]);
    let pass = run_xtask(
        &workspace,
        &[
            "release",
            "private-gates",
            "--app-url",
            &pass_server.base_url,
            "--commit",
            "deadbeef",
        ],
    );
    assert!(pass.status.success());
    assert!(String::from_utf8_lossy(&pass.stdout).contains("PASS:"));
    let pass_reqs = pass_server.finish();
    assert_eq!(pass_reqs.len(), 1);
    assert_eq!(pass_reqs[0].method, "GET");
    assert_eq!(pass_reqs[0].path, "/v1/gates?commit=deadbeef");

    // 2. Hold decision -> exit 1 with reasons, still strictly GET only.
    let hold_server = FakeServer::start(vec![(
        200,
        r#"{"decision":"hold","reasons":["open fuzz crash #42"]}"#,
    )]);
    let hold = run_xtask(
        &workspace,
        &[
            "release",
            "private-gates",
            "--app-url",
            &hold_server.base_url,
            "--commit",
            "cafebabe",
        ],
    );
    assert!(!hold.status.success());
    assert!(String::from_utf8_lossy(&hold.stdout).contains("HOLD:"));
    assert!(String::from_utf8_lossy(&hold.stdout).contains("open fuzz crash #42"));
    let hold_reqs = hold_server.finish();
    assert_eq!(hold_reqs.len(), 1);
    assert_eq!(hold_reqs[0].method, "GET");
    assert_eq!(hold_reqs[0].path, "/v1/gates?commit=cafebabe");
}
