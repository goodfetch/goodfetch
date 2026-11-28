//! Seam A tests for `xtask mcp check` (ADR 0070, ticket #414): each refused
//! case is a named fixture; a clean fixture passes.

use std::fs;
use std::path::Path;

use tempfile::TempDir;

use super::check;

fn write_file(root: &Path, rel: &str, contents: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

const VALID_MATRIX: &str = r#"
[[cell]]
revision = "2025-03-26"
client = "typescript-v1"
transport = "stdio"

[[cell]]
revision = "2025-03-26"
client = "typescript-v1"
transport = "http"

[[cell]]
revision = "2025-03-26"
client = "python"
transport = "stdio"

[[cell]]
revision = "2025-03-26"
client = "python"
transport = "http"

[[cell]]
revision = "2025-03-26"
client = "rmcp"
transport = "stdio"

[[cell]]
revision = "2025-03-26"
client = "rmcp"
transport = "http"

[[cell]]
revision = "2025-11-25"
client = "typescript-v1"
transport = "stdio"

[[cell]]
revision = "2025-11-25"
client = "typescript-v1"
transport = "http"

[[cell]]
revision = "2025-11-25"
client = "typescript-v2"
transport = "stdio"

[[cell]]
revision = "2025-11-25"
client = "typescript-v2"
transport = "http"

[[cell]]
revision = "2025-11-25"
client = "python"
transport = "stdio"

[[cell]]
revision = "2025-11-25"
client = "python"
transport = "http"

[[cell]]
revision = "2025-11-25"
client = "rmcp"
transport = "stdio"

[[cell]]
revision = "2025-11-25"
client = "rmcp"
transport = "http"
"#;

fn clean_fixture() -> TempDir {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write_file(
        root,
        "crates/goodfetch-mcp/src/revisions.rs",
        r"
pub const SUPPORTED: &[ProtocolVersion] = &[
    ProtocolVersion::V_2025_03_26,
    ProtocolVersion::V_2025_11_25,
];
",
    );
    write_file(
        root,
        "conformance/mcp/expected-failures/2025-03-26.yaml",
        "server: []\n",
    );
    write_file(
        root,
        "conformance/mcp/expected-failures/2025-11-25.yaml",
        "server:\n  - tools-call-simple-text # Requires fixture tool test_simple_text\n",
    );
    write_file(
        root,
        "conformance/mcp/expected-failures/extensions.yaml",
        "server: []\n",
    );
    write_file(
        root,
        "conformance/mcp/expected-failures/fixture.yaml",
        "server: []\n",
    );
    write_file(root, "conformance/mcp/matrix.toml", VALID_MATRIX);
    dir
}

#[test]
fn clean_fixture_passes() {
    let fixture = clean_fixture();
    let findings = check(fixture.path()).unwrap();
    assert!(
        findings.is_empty(),
        "expected no findings, got: {:?}",
        findings
            .iter()
            .map(|f| (f.kind, &f.subject, &f.message))
            .collect::<Vec<_>>()
    );
}

#[test]
fn refuses_non_fixture_scenario_in_shipped_expected_failures() {
    let fixture = clean_fixture();
    write_file(
        fixture.path(),
        "conformance/mcp/expected-failures/2025-11-25.yaml",
        "server:\n  - server-initialize # Not allowed on shipped executable\n",
    );
    let findings = check(fixture.path()).unwrap();
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].kind, "mcp-expected-failure-not-fixture-only");
    assert!(findings[0].subject.contains("server-initialize"));
}

#[test]
fn refuses_expected_failure_entry_without_reason() {
    let fixture = clean_fixture();
    write_file(
        fixture.path(),
        "conformance/mcp/expected-failures/2025-11-25.yaml",
        "server:\n  - tools-call-simple-text\n",
    );
    let findings = check(fixture.path()).unwrap();
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].kind, "mcp-expected-failure-missing-reason");
    assert!(findings[0].subject.contains("tools-call-simple-text"));
}

#[test]
fn refuses_supported_revision_without_expected_failures_file() {
    let fixture = clean_fixture();
    fs::remove_file(
        fixture
            .path()
            .join("conformance/mcp/expected-failures/2025-11-25.yaml"),
    )
    .unwrap();
    let findings = check(fixture.path()).unwrap();
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].kind, "mcp-missing-expected-failures-file");
    assert!(findings[0].subject.contains("2025-11-25.yaml"));
}

#[test]
fn refuses_extensions_yaml_violations_and_missing_file() {
    // Disallowed entry
    let fixture = clean_fixture();
    write_file(
        fixture.path(),
        "conformance/mcp/expected-failures/extensions.yaml",
        "server:\n  - sep-2640-skills-directory # Not allowed\n",
    );
    let findings = check(fixture.path()).unwrap();
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].kind, "mcp-expected-failure-not-fixture-only");

    // Missing inline reason
    let fixture = clean_fixture();
    write_file(
        fixture.path(),
        "conformance/mcp/expected-failures/extensions.yaml",
        "server:\n  - sep-2640-skills-enumeration:sep-2640-skill-uri-scheme\n",
    );
    let findings = check(fixture.path()).unwrap();
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].kind, "mcp-expected-failure-missing-reason");

    // Missing file
    let fixture = clean_fixture();
    fs::remove_file(
        fixture
            .path()
            .join("conformance/mcp/expected-failures/extensions.yaml"),
    )
    .unwrap();
    let findings = check(fixture.path()).unwrap();
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].kind, "mcp-missing-expected-failures-file");
    assert!(findings[0].subject.contains("extensions.yaml"));
}

#[test]
fn refuses_supported_revision_without_required_client_matrix_cells() {
    let fixture = clean_fixture();
    // Drop typescript-v2 from 2025-11-25
    let without_v2 =
        VALID_MATRIX.replace("client = \"typescript-v2\"", "client = \"typescript-v1\"");
    write_file(fixture.path(), "conformance/mcp/matrix.toml", &without_v2);
    let findings = check(fixture.path()).unwrap();
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].kind, "mcp-revision-missing-matrix-cells");
    assert!(findings[0].subject.contains("2025-11-25"));
    assert!(findings[0].subject.contains("typescript-v2"));
}

#[test]
fn refuses_invalid_and_missing_matrix_toml() {
    // Unknown client
    let fixture = clean_fixture();
    write_file(
        fixture.path(),
        "conformance/mcp/matrix.toml",
        &format!(
            "{VALID_MATRIX}\n[[cell]]\nrevision = \"2025-11-25\"\nclient = \"bogus-client\"\ntransport = \"stdio\"\n"
        ),
    );
    let findings = check(fixture.path()).unwrap();
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].kind, "mcp-invalid-matrix-file");
    assert!(findings[0].message.contains("bogus-client"));

    // Empty client
    let fixture = clean_fixture();
    write_file(
        fixture.path(),
        "conformance/mcp/matrix.toml",
        &format!(
            "{VALID_MATRIX}\n[[cell]]\nrevision = \"2025-11-25\"\nclient = \"\"\ntransport = \"stdio\"\n"
        ),
    );
    let findings = check(fixture.path()).unwrap();
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].kind, "mcp-invalid-matrix-file");

    // Unknown transport
    let fixture = clean_fixture();
    write_file(
        fixture.path(),
        "conformance/mcp/matrix.toml",
        &format!(
            "{VALID_MATRIX}\n[[cell]]\nrevision = \"2025-11-25\"\nclient = \"rmcp\"\ntransport = \"websocket\"\n"
        ),
    );
    let findings = check(fixture.path()).unwrap();
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].kind, "mcp-invalid-matrix-file");
    assert!(findings[0].message.contains("websocket"));

    // Missing matrix.toml
    let fixture = clean_fixture();
    fs::remove_file(fixture.path().join("conformance/mcp/matrix.toml")).unwrap();
    let findings = check(fixture.path()).unwrap();
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].kind, "mcp-missing-matrix-file");
}

#[test]
fn refuses_non_empty_fixture_expected_failures_file() {
    let fixture = clean_fixture();
    write_file(
        fixture.path(),
        "conformance/mcp/expected-failures/fixture.yaml",
        "server:\n  - tools-call-simple-text # Should never be expected to fail on fixture server\n",
    );
    let findings = check(fixture.path()).unwrap();
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].kind, "mcp-fixture-expected-failure-non-empty");
}
