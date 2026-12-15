//! The Model recordings check (ADR 0065): every committed recording keeps
//! only the allowlisted headers, carries no key in its query, no request or
//! organization ID the recorder should have replaced and no string shaped
//! like a provider key, and every cell of the matrix has its recording or
//! says why it waits.
//!
//! Each case builds an independent, self-contained typed matrix fixture in a
//! temporary workspace (decoupled from the repository's live
//! `model-recordings.toml`), points a cell at a clean recording and breaks one
//! thing; a separate live-repo smoke test verifies the committed repository
//! matrix without pinning any cell to a waiting state. No case recording sits
//! in a `recordings/` folder of the repository, which the check itself and the
//! Proving ground's shape test read, and the key-shaped strings are built
//! here, so no committed file holds one.

use crate::common::workspace::{Outcome, Workspace, finding, repo_root};

const MATRIX: &str = "test-support/fixtures/model-recordings.toml";

const RECORDING: &str = "crates/adapter/tests/recordings/text.json";

const REQUEST_HEADERS: [&str; 3] = ["content-type", "anthropic-version", "anthropic-beta"];

const RESPONSE_HEADERS: [&str; 20] = [
    "content-type",
    "retry-after",
    "x-ratelimit-limit-requests",
    "x-ratelimit-limit-tokens",
    "x-ratelimit-remaining-requests",
    "x-ratelimit-remaining-tokens",
    "x-ratelimit-reset-requests",
    "x-ratelimit-reset-tokens",
    "anthropic-ratelimit-requests-limit",
    "anthropic-ratelimit-requests-remaining",
    "anthropic-ratelimit-requests-reset",
    "anthropic-ratelimit-tokens-limit",
    "anthropic-ratelimit-tokens-remaining",
    "anthropic-ratelimit-tokens-reset",
    "anthropic-ratelimit-input-tokens-limit",
    "anthropic-ratelimit-input-tokens-remaining",
    "anthropic-ratelimit-input-tokens-reset",
    "anthropic-ratelimit-output-tokens-limit",
    "anthropic-ratelimit-output-tokens-remaining",
    "anthropic-ratelimit-output-tokens-reset",
];

const DIRECT_CASES: [&str; 13] = [
    "text",
    "tool-call-and-result",
    "parallel-tool-calls",
    "structured-output",
    "text-stream",
    "tool-call-stream",
    "parallel-tool-calls-stream",
    "structured-output-stream",
    "usage",
    "prompt-caching",
    "search-grounding",
    "image-input",
    "errors",
];

const GATEWAY_CASES: [&str; 4] = ["text", "tool-call", "structured-output", "error"];

const DECISION_CASES: [&str; 4] = ["choice", "abstention", "low-confidence-choice", "errors"];

#[derive(Clone, Copy)]
enum WaitReason {
    Recorder,
    Revenue,
    GeminiNative,
}

impl WaitReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::Recorder => "recorder",
            Self::Revenue => "revenue",
            Self::GeminiNative => "gemini-native",
        }
    }
}

#[derive(Clone, Copy)]
enum DirectVia {
    VercelAiGateway,
}

impl DirectVia {
    fn as_str(self) -> &'static str {
        match self {
            Self::VercelAiGateway => "vercel-ai-gateway",
        }
    }
}

#[derive(Clone, Copy)]
enum DirectCell<'a> {
    Recorded {
        recording: &'a str,
        via: Option<DirectVia>,
    },
    Waits(WaitReason),
}

impl DirectCell<'_> {
    fn to_item(self) -> toml_edit::Item {
        let mut table = toml_edit::InlineTable::new();
        match self {
            Self::Recorded { recording, via } => {
                table.insert("recording", recording.into());
                if let Some(via) = via {
                    table.insert("via", via.as_str().into());
                }
            }
            Self::Waits(reason) => {
                table.insert("waits", reason.as_str().into());
            }
        }
        toml_edit::Item::Value(toml_edit::Value::InlineTable(table))
    }
}

#[derive(Clone, Copy)]
enum TextCellOverride<'a> {
    Default,
    Set(DirectCell<'a>),
    Omit,
}

struct MatrixFixture<'a> {
    openai_direct_text: TextCellOverride<'a>,
    anthropic_direct_text: TextCellOverride<'a>,
}

impl<'a> MatrixFixture<'a> {
    fn all_waiting() -> Self {
        Self {
            openai_direct_text: TextCellOverride::Default,
            anthropic_direct_text: TextCellOverride::Default,
        }
    }

    fn with_openai_direct_text(mut self, cell: DirectCell<'a>) -> Self {
        self.openai_direct_text = TextCellOverride::Set(cell);
        self
    }

    fn without_anthropic_direct_text(mut self) -> Self {
        self.anthropic_direct_text = TextCellOverride::Omit;
        self
    }

    fn to_document(&self) -> toml_edit::DocumentMut {
        let mut doc = toml_edit::DocumentMut::new();
        doc["headers"] = headers_table();
        doc["openai-compatible"] = parent_table([
            (
                "direct",
                direct_table(WaitReason::Recorder, self.openai_direct_text),
            ),
            (
                "vercel-ai-gateway",
                waiting_table(&GATEWAY_CASES, WaitReason::Recorder),
            ),
            (
                "openrouter",
                waiting_table(&GATEWAY_CASES, WaitReason::Revenue),
            ),
        ]);
        doc["anthropic-messages"] = parent_table([(
            "direct",
            direct_table(WaitReason::Recorder, self.anthropic_direct_text),
        )]);
        doc["gemini"] = parent_table([(
            "direct",
            direct_table(WaitReason::GeminiNative, TextCellOverride::Default),
        )]);
        doc["decision"] = parent_table([
            ("jev", waiting_table(&DECISION_CASES, WaitReason::Revenue)),
            (
                "openai",
                waiting_table(&DECISION_CASES, WaitReason::Revenue),
            ),
        ]);
        doc
    }
}

fn headers_table() -> toml_edit::Item {
    let mut table = toml_edit::Table::new();
    table["request"] = toml_edit::value(string_array(&REQUEST_HEADERS));
    table["response"] = toml_edit::value(string_array(&RESPONSE_HEADERS));
    toml_edit::Item::Table(table)
}

fn string_array(items: &[&str]) -> toml_edit::Array {
    let mut array = toml_edit::Array::new();
    for item in items {
        array.push(*item);
    }
    array
}

fn parent_table<const N: usize>(children: [(&str, toml_edit::Table); N]) -> toml_edit::Item {
    let mut parent = toml_edit::Table::new();
    parent.set_implicit(true);
    for (name, child) in children {
        parent.insert(name, toml_edit::Item::Table(child));
    }
    toml_edit::Item::Table(parent)
}

fn waiting_table(cases: &[&str], reason: WaitReason) -> toml_edit::Table {
    let mut table = toml_edit::Table::new();
    for case in cases {
        table.insert(case, DirectCell::Waits(reason).to_item());
    }
    table
}

fn direct_table(
    default_reason: WaitReason,
    text_override: TextCellOverride<'_>,
) -> toml_edit::Table {
    let mut table = toml_edit::Table::new();
    for case in DIRECT_CASES {
        if case == "text" {
            match text_override {
                TextCellOverride::Default => {
                    table.insert(case, DirectCell::Waits(default_reason).to_item());
                }
                TextCellOverride::Set(cell) => {
                    table.insert(case, cell.to_item());
                }
                TextCellOverride::Omit => {}
            }
        } else {
            table.insert(case, DirectCell::Waits(default_reason).to_item());
        }
    }
    table
}

/// An independent fixture workspace populated from a typed matrix definition.
fn workspace_with_matrix(fixture: &MatrixFixture<'_>) -> Workspace {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(MATRIX, fixture.to_document().to_string().as_bytes());
    workspace
}

/// An independent typed matrix with its first cell recorded, and the clean
/// recording that cell names.
fn workspace() -> Workspace {
    let fixture = MatrixFixture::all_waiting().with_openai_direct_text(DirectCell::Recorded {
        recording: RECORDING,
        via: Some(DirectVia::VercelAiGateway),
    });
    let workspace = workspace_with_matrix(&fixture);
    workspace.add_fixture_file("model-recordings-cases/clean.json", RECORDING);
    workspace
}

#[test]
fn clean_recordings_and_a_whole_matrix_pass() {
    let workspace = workspace();

    let outcome = workspace.xtask(&["recordings", "check"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0);
    assert!(
        outcome
            .notes()
            .contains(&finding("waits", "openai-compatible.direct")),
        "{}",
        outcome.stdout
    );
}

#[test]
fn a_request_header_outside_the_allowlist_fails() {
    let workspace = workspace();
    workspace.edit(
        RECORDING,
        r#""headers": { "content-type": "application/json" }"#,
        r#""headers": { "content-type": "application/json", "Authorization": "Bearer <key>" }"#,
    );

    let outcome = workspace.xtask(&["recordings", "check"]);

    assert_eq!(outcome.findings(), vec![finding("header", RECORDING)]);
    assert_eq!(outcome.code, 1);
}

#[test]
fn a_response_header_outside_the_allowlist_fails() {
    let workspace = workspace();
    workspace.edit(
        RECORDING,
        r#""retry-after": "20""#,
        r#""retry-after": "20", "openai-organization": "<organization-id>""#,
    );

    let outcome = workspace.xtask(&["recordings", "check"]);

    assert_eq!(outcome.findings(), vec![finding("header", RECORDING)]);
    assert_eq!(outcome.code, 1);
}

#[test]
fn a_key_query_parameter_fails() {
    let workspace = workspace();
    workspace.edit(
        RECORDING,
        r#""path": "/v1/chat/completions",
        "headers""#,
        r#""path": "/v1/chat/completions?alt=json&api_key=<key>",
        "headers""#,
    );

    let outcome = workspace.xtask(&["recordings", "check"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("key-parameter", RECORDING)]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn an_unreplaced_request_id_fails() {
    let workspace = workspace();
    workspace.edit(
        RECORDING,
        r#""request_id": "<request-id>""#,
        r#""request_id": "req_011CSHoEeqs5C35K2UUqR7Fy""#,
    );

    let outcome = workspace.xtask(&["recordings", "check"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("unreplaced-id", RECORDING)]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn an_unreplaced_organization_id_fails() {
    let workspace = workspace();
    workspace.edit(
        RECORDING,
        "in organization <organization-id>",
        "in organization org-a1B2c3D4e5F6g7H8i9J0k1L2",
    );

    let outcome = workspace.xtask(&["recordings", "check"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("unreplaced-id", RECORDING)]
    );
    assert_eq!(outcome.code, 1);
}

/// One string of each shape gitleaks gives a provider's key, built here so
/// no committed file holds one.
fn key_shaped() -> [String; 5] {
    [
        format!("sk-proj-{}T3BlbkFJ{}", "a".repeat(74), "b".repeat(74)),
        format!("sk-{}T3BlbkFJ{}", "c".repeat(20), "d".repeat(20)),
        format!("sk-ant-api03-{}AA", "e".repeat(93)),
        format!("sk-ant-admin01-{}AA", "f".repeat(93)),
        format!("AIza{}", "g".repeat(35)),
    ]
}

#[test]
fn a_string_shaped_like_a_provider_key_fails() {
    for key in key_shaped() {
        let workspace = workspace();
        workspace.edit(
            RECORDING,
            r#""content": "Say hello.""#,
            &format!(r#""content": "Say hello. {key}""#),
        );

        let outcome = workspace.xtask(&["recordings", "check"]);

        assert_eq!(
            outcome.findings(),
            vec![finding("key-shaped", RECORDING)],
            "{}",
            &key[..8]
        );
        assert_eq!(outcome.code, 1);
    }
}

#[test]
fn a_matrix_cell_whose_recording_is_missing_fails() {
    let workspace = workspace();
    workspace.remove(RECORDING);

    let outcome = workspace.xtask(&["recordings", "check"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("missing-cell", "openai-compatible.direct.text")]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn a_cell_left_out_of_the_matrix_fails() {
    let fixture = MatrixFixture::all_waiting()
        .with_openai_direct_text(DirectCell::Recorded {
            recording: RECORDING,
            via: Some(DirectVia::VercelAiGateway),
        })
        .without_anthropic_direct_text();
    let workspace = workspace_with_matrix(&fixture);
    workspace.add_fixture_file("model-recordings-cases/clean.json", RECORDING);

    let outcome = workspace.xtask(&["recordings", "check"]);

    assert_eq!(outcome.findings(), vec![finding("matrix", MATRIX)]);
    assert_eq!(outcome.code, 1);
}

#[test]
fn scrub_removes_forbidden_headers_key_params_and_provider_ids_so_check_passes() {
    let workspace = workspace();
    let raw = serde_json::json!({
        "exchanges": [{
            "request": {
                "method": "POST",
                "path": "/v1/chat/completions?alt=json&api_key=not-real",
                "headers": {
                    "Content-Type": "application/json",
                    "Authorization": "Bearer placeholder",
                    "x-api-key": "placeholder",
                    "anthropic-version": "2023-06-01"
                },
                "body": {
                    "model": "openai/gpt-5.4-nano",
                    "messages": [{"role": "user", "content": "Say hello."}]
                }
            },
            "response": {
                "status": 200,
                "headers": {
                    "Content-Type": "application/json",
                    "Retry-After": "10",
                    "openai-organization": "org-a1B2c3D4e5F6g7H8i9J0k1L2",
                    "set-cookie": "session=secret",
                    "x-request-id": "req_011CSHoEeqs5C35K2UUqR7Fy"
                },
                "body": {
                    "id": "chatcmpl-1",
                    "request_id": "req_011CSHoEeqs5C35K2UUqR7Fy",
                    "organization_id": "org-a1B2c3D4e5F6g7H8i9J0k1L2",
                    "note": "served for org-a1B2c3D4e5F6g7H8i9J0k1L2 on req_011CSHoEeqs5C35K2UUqR7Fy"
                }
            }
        }]
    });
    workspace.write("raw-exchange.json", raw.to_string().as_bytes());

    let scrub = workspace.xtask(&[
        "recordings",
        "scrub",
        "--in",
        "raw-exchange.json",
        "--out",
        RECORDING,
    ]);
    assert_eq!(scrub.code, 0, "{}{}", scrub.stdout, scrub.stderr);

    let scrubbed: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(workspace.path().join(RECORDING)).unwrap())
            .unwrap();
    let req = &scrubbed["exchanges"][0]["request"];
    assert_eq!(req["path"], "/v1/chat/completions?alt=json");
    assert!(req["headers"].get("content-type").is_some());
    assert!(req["headers"].get("anthropic-version").is_some());
    assert!(req["headers"].get("Authorization").is_none());
    assert!(req["headers"].get("authorization").is_none());
    assert!(req["headers"].get("x-api-key").is_none());

    let resp = &scrubbed["exchanges"][0]["response"];
    assert!(resp["headers"].get("content-type").is_some());
    assert!(resp["headers"].get("retry-after").is_some());
    assert!(resp["headers"].get("openai-organization").is_none());
    assert!(resp["headers"].get("set-cookie").is_none());
    assert!(resp["headers"].get("x-request-id").is_none());
    assert_eq!(resp["body"]["request_id"], "<request-id>");
    assert_eq!(resp["body"]["organization_id"], "<organization-id>");

    let checked = workspace.xtask(&["recordings", "check"]);
    assert_eq!(checked.findings(), vec![], "{}", checked.stderr);
    assert_eq!(checked.code, 0);
}

#[test]
fn scrub_refuses_when_provider_key_remains_in_body() {
    let workspace = workspace();
    workspace.remove(RECORDING);
    let key = &key_shaped()[0];
    let raw = serde_json::json!({
        "exchanges": [{
            "request": {
                "method": "POST",
                "path": "/v1/chat/completions",
                "headers": { "content-type": "application/json" },
                "body": { "prompt": format!("leaked {key}") }
            },
            "response": {
                "status": 200,
                "headers": { "content-type": "application/json" },
                "body": { "ok": true }
            }
        }]
    });
    workspace.write("raw-leaked.json", raw.to_string().as_bytes());

    let scrub = workspace.xtask(&[
        "recordings",
        "scrub",
        "--in",
        "raw-leaked.json",
        "--out",
        RECORDING,
    ]);
    assert_eq!(scrub.code, 1, "{}{}", scrub.stdout, scrub.stderr);
    assert_eq!(scrub.findings(), vec![finding("key-shaped", RECORDING)]);
    assert!(!workspace.path().join(RECORDING).exists());
}

#[test]
#[expect(
    clippy::disallowed_types,
    reason = "loopback stand-in for the Vercel AI Gateway in integration test"
)]
fn record_captures_gateway_exchange_scrubs_at_write_time_and_updates_matrix() {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;

    let workspace = workspace_with_matrix(&MatrixFixture::all_waiting());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 4096];
        let _ = stream.read(&mut buf);
        let body = serde_json::json!({
            "id": "chatcmpl-live",
            "request_id": "req_011CSHoEeqs5C35K2UUqR7Fy",
            "organization_id": "org-a1B2c3D4e5F6g7H8i9J0k1L2",
            "choices": [{ "index": 0, "message": { "role": "assistant", "content": "ok" } }]
        })
        .to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nRetry-After: 5\r\nSet-Cookie: secret=1\r\nX-Request-Id: req_011CSHoEeqs5C35K2UUqR7Fy\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(resp.as_bytes()).unwrap();
    });

    let fake_key = ["vck", "test", "0000000000000000"].join("_");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_xtask"))
        .current_dir(workspace.path())
        .env("AI_GATEWAY_API_KEY", fake_key)
        .args([
            "recordings",
            "record",
            "--models",
            "openai/gpt-5.4-nano",
            "--cells",
            "openai-compatible.direct.text",
            "--gateway-url",
            &format!("http://{addr}"),
            "--out-dir",
            "crates/adapter/tests/recordings",
        ])
        .output()
        .unwrap();
    server.join().unwrap();

    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let recorded_path = "crates/adapter/tests/recordings/openai-compatible-text.json";
    let text = std::fs::read_to_string(workspace.path().join(recorded_path)).unwrap();
    assert!(!text.contains("set-cookie"));
    assert!(!text.contains("authorization"));
    assert!(text.contains("<request-id>"));
    assert!(text.contains("<organization-id>"));

    let matrix = std::fs::read_to_string(workspace.path().join(MATRIX)).unwrap();
    assert!(matrix.contains("via = \"vercel-ai-gateway\""), "{matrix}");
    assert!(matrix.contains(recorded_path), "{matrix}");
}

#[test]
fn check_reports_sanitization_pass_separately_from_zero_recorded_cell_coverage() {
    let workspace = workspace_with_matrix(&MatrixFixture::all_waiting());

    let outcome = workspace.xtask(&["recordings", "check"]);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(outcome.findings(), vec![]);
    assert!(
        outcome.notes().contains(&finding("sanitization", MATRIX)),
        "{}",
        outcome.stdout
    );
    assert!(
        outcome.notes().contains(&finding("coverage", MATRIX)),
        "{}",
        outcome.stdout
    );
    assert!(
        outcome
            .stdout
            .contains("passed (0 committed recordings checked, 0 findings)"),
        "{}",
        outcome.stdout
    );
    assert!(
        outcome
            .stdout
            .contains("0/55 matrix cells recorded (55 waiting)"),
        "{}",
        outcome.stdout
    );
}

#[test]
fn check_surfaces_recorded_cell_coverage_alongside_sanitization_status() {
    let workspace = workspace();

    let clean = workspace.xtask(&["recordings", "check"]);
    assert_eq!(clean.code, 0, "{}", clean.stderr);
    assert!(
        clean
            .stdout
            .contains("passed (1 committed recording checked, 0 findings)"),
        "{}",
        clean.stdout
    );
    assert!(
        clean
            .stdout
            .contains("1/55 matrix cells recorded (54 waiting)"),
        "{}",
        clean.stdout
    );

    workspace.edit(
        RECORDING,
        r#""headers": { "content-type": "application/json" }"#,
        r#""headers": { "content-type": "application/json", "Authorization": "Bearer <key>" }"#,
    );
    let dirty = workspace.xtask(&["recordings", "check"]);
    assert_eq!(dirty.code, 1);
    assert_eq!(dirty.findings(), vec![finding("header", RECORDING)]);
    assert!(
        dirty
            .stdout
            .contains("failed (1 committed recording checked, 1 finding)"),
        "{}",
        dirty.stdout
    );
    assert!(
        dirty
            .stdout
            .contains("1/55 matrix cells recorded (54 waiting)"),
        "{}",
        dirty.stdout
    );
}

#[test]
fn live_repo_recordings_matrix_passes_without_pinning_waiting_cells() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_xtask"))
        .current_dir(repo_root())
        .args(["recordings", "check"])
        .output()
        .unwrap();
    let outcome = Outcome {
        code: output.status.code().unwrap(),
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
    };

    assert_eq!(
        outcome.code, 0,
        "stdout:\n{}\nstderr:\n{}",
        outcome.stdout, outcome.stderr
    );
    assert_eq!(outcome.findings(), vec![], "{}", outcome.stdout);
    assert!(
        outcome.notes().contains(&finding("sanitization", MATRIX)),
        "{}",
        outcome.stdout
    );
    assert!(
        outcome.notes().contains(&finding("coverage", MATRIX)),
        "{}",
        outcome.stdout
    );
    assert!(
        outcome.stdout.contains("passed (") && outcome.stdout.contains(", 0 findings)"),
        "{}",
        outcome.stdout
    );
    assert!(
        outcome.stdout.contains("/55 matrix cells recorded (")
            && !outcome.stdout.contains("missing)"),
        "{}",
        outcome.stdout
    );
}

#[test]
fn real_openai_direct_text_recording_passes_while_schema_and_recording_violations_fail() {
    const REAL_RECORDING: &str =
        "crates/goodfetch-engine/tests/recordings/openai-compatible-text.json";

    // Recording `[openai-compatible.direct] text` via the gateway (#1073) passes cleanly.
    let via_gateway = MatrixFixture::all_waiting().with_openai_direct_text(DirectCell::Recorded {
        recording: REAL_RECORDING,
        via: Some(DirectVia::VercelAiGateway),
    });
    let workspace = workspace_with_matrix(&via_gateway);
    workspace.add_fixture_file("model-recordings-cases/clean.json", REAL_RECORDING);

    let pass_gateway = workspace.xtask(&["recordings", "check"]);
    assert_eq!(pass_gateway.code, 0, "{}", pass_gateway.stderr);
    assert_eq!(pass_gateway.findings(), vec![]);
    assert!(
        pass_gateway
            .stdout
            .contains("1/55 matrix cells recorded (54 waiting)"),
        "{}",
        pass_gateway.stdout
    );

    // Recording `[openai-compatible.direct] text` directly (without `via`) also passes.
    let direct = MatrixFixture::all_waiting().with_openai_direct_text(DirectCell::Recorded {
        recording: REAL_RECORDING,
        via: None,
    });
    workspace.write(MATRIX, direct.to_document().to_string().as_bytes());
    let pass_direct = workspace.xtask(&["recordings", "check"]);
    assert_eq!(pass_direct.code, 0, "{}", pass_direct.stderr);
    assert_eq!(pass_direct.findings(), vec![]);

    // Genuine recording violation in that real recording still fails.
    workspace.edit(
        REAL_RECORDING,
        r#""headers": { "content-type": "application/json" }"#,
        r#""headers": { "content-type": "application/json", "Authorization": "Bearer <key>" }"#,
    );
    let bad_recording = workspace.xtask(&["recordings", "check"]);
    assert_eq!(bad_recording.code, 1);
    assert_eq!(
        bad_recording.findings(),
        vec![finding("header", REAL_RECORDING)]
    );

    // Genuine matrix schema violation (`via` outside the allowed gateway enum) still fails.
    workspace.add_fixture_file("model-recordings-cases/clean.json", REAL_RECORDING);
    let mut bad_schema = via_gateway.to_document();
    let mut invalid_cell = toml_edit::InlineTable::new();
    invalid_cell.insert("recording", REAL_RECORDING.into());
    invalid_cell.insert("via", "openrouter".into());
    bad_schema["openai-compatible"]["direct"]["text"] =
        toml_edit::Item::Value(toml_edit::Value::InlineTable(invalid_cell));
    workspace.write(MATRIX, bad_schema.to_string().as_bytes());

    let schema_outcome = workspace.xtask(&["recordings", "check"]);
    assert_eq!(schema_outcome.code, 1);
    assert_eq!(schema_outcome.findings(), vec![finding("matrix", MATRIX)]);
}
