//! Tests for the Plugin index publish and pull-request review workflows and
//! `xtask release plugin-index` commands (ADRs 0033 and 0052; issue 1534).
//! Declares no Feature of its own: the validation and client stories are area 7's.

use std::path::Path;

#[cfg(unix)]
use goodfetch_protocol::catalog::Product;
#[cfg(unix)]
use goodfetch_protocol::plugin::PluginKindName;
#[cfg(unix)]
use goodfetch_protocol::plugin::index::IndexEntry;
use goodfetch_protocol::plugin::index::PluginIndex;
#[cfg(unix)]
use goodfetch_protocol::result_document::{
    CapabilityFacts, CaseCheck, CaseEntry, CaseFacts, ConformanceDocument, ConformanceHeader,
    Evidence, Outcome, Platform, ProvingGroundCopy, ResultDocument, Suite, Target, TargetIdentity,
};
#[cfg(unix)]
use rstest::rstest;
use serde_json::{Value, json};

use crate::common::workspace::Workspace;
#[cfg(unix)]
use crate::common::workspace::write_executable;

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
}

#[test]
fn publish_raises_version_sets_14_day_expiry_preserves_revocations_and_verifies_bundle() {
    let workspace = Workspace::from_fixture("empty");
    let initial = json!({
        "version": 4,
        "signed_at": "2026-11-01T00:00:00Z",
        "expires_at": "2026-11-15T00:00:00Z",
        "plugins": [],
        "revocations": [
            {
                "digest": "sha256:0000000000000000000000000000000000000000000000000000000000000001",
                "reason": "compromised",
                "revoked_at": "2026-11-01T00:00:00Z"
            }
        ]
    });
    workspace.write(
        "plugin-index/index.json",
        serde_json::to_string_pretty(&initial)
            .expect("serialize index")
            .as_bytes(),
    );

    // Push to default branch (`--min-age-days 0`) raises version to 5 and sets 14-day expiry.
    let prepared = workspace.xtask(&[
        "release",
        "plugin-index",
        "prepare",
        "--index",
        "plugin-index/index.json",
        "--now",
        "2026-11-05T12:00:00Z",
        "--min-age-days",
        "0",
    ]);
    assert_eq!(prepared.code, 0, "{}", prepared.stderr);
    let raw_updated = workspace.read_text("plugin-index/index.json");
    let parsed: PluginIndex = serde_json::from_str(&raw_updated)
        .expect("prepared index must deserialize into canonical goodfetch_protocol::PluginIndex");
    assert_eq!(parsed.version, 5);
    assert_eq!(parsed.signed_at, "2026-11-05T12:00:00Z");
    assert_eq!(parsed.expires_at, "2026-11-19T12:00:00Z");
    assert_eq!(parsed.revocations.len(), 1);
    let raw_value: Value = serde_json::from_str(&raw_updated).expect("parse JSON");
    assert!(
        raw_value.get("format_version").is_none(),
        "PluginIndex has no format_version field (ADR 0066)"
    );

    // Rehearsal sign and verify bundle against the bundled public key.
    let signed = workspace.xtask(&[
        "release",
        "sign-rehearsal",
        "--file",
        "plugin-index/index.json",
        "--key-dir",
        "keys",
    ]);
    assert_eq!(signed.code, 0, "{}", signed.stderr);
    let verified = workspace.xtask(&[
        "release",
        "verify-rehearsal",
        "--file",
        "plugin-index/index.json",
        "--signature",
        "plugin-index/index.json.sig",
        "--attestation",
        "plugin-index/index.json.sigstore.jsonl",
        "--public-key",
        "keys/rehearsal.pub",
    ]);
    assert_eq!(verified.code, 0, "{}", verified.stderr);

    // Scheduled re-sign skips an index younger than 10 days (e.g. 9 days old).
    let fresh = workspace.xtask(&[
        "release",
        "plugin-index",
        "prepare",
        "--index",
        "plugin-index/index.json",
        "--now",
        "2026-11-14T11:59:59Z",
        "--min-age-days",
        "10",
    ]);
    assert_eq!(fresh.code, 0, "{}", fresh.stderr);
    assert_eq!(fresh.stdout.trim(), "unchanged");

    // At 10 days old, scheduled re-sign bumps version to 6 with a new 14-day expiry.
    let aged = workspace.xtask(&[
        "release",
        "plugin-index",
        "prepare",
        "--index",
        "plugin-index/index.json",
        "--now",
        "2026-11-15T12:00:00Z",
        "--min-age-days",
        "10",
    ]);
    assert_eq!(aged.code, 0, "{}", aged.stderr);
    let parsed2: PluginIndex =
        serde_json::from_str(&workspace.read_text("plugin-index/index.json"))
            .expect("parse re-signed PluginIndex");
    assert_eq!(parsed2.version, 6);
    assert_eq!(parsed2.expires_at, "2026-11-29T12:00:00Z");
}

#[test]
fn publish_advances_past_previously_published_version_and_checks_published_age() {
    let workspace = Workspace::from_fixture("empty");
    let committed = json!({
        "version": 4,
        "signed_at": "2026-11-01T00:00:00Z",
        "expires_at": "2026-11-15T00:00:00Z",
        "plugins": [],
        "revocations": []
    });
    workspace.write(
        "plugin-index/index.json",
        serde_json::to_string_pretty(&committed)
            .expect("serialize committed index")
            .as_bytes(),
    );
    let published = json!({
        "version": 12,
        "signed_at": "2026-11-20T00:00:00Z",
        "expires_at": "2026-12-04T00:00:00Z",
        "plugins": [],
        "revocations": []
    });
    workspace.write(
        "target/published.json",
        serde_json::to_string_pretty(&published)
            .expect("serialize published")
            .as_bytes(),
    );
    let still_fresh = workspace.xtask(&[
        "release",
        "plugin-index",
        "prepare",
        "--index",
        "plugin-index/index.json",
        "--published",
        "target/published.json",
        "--now",
        "2026-11-25T00:00:00Z",
        "--min-age-days",
        "10",
    ]);
    assert_eq!(still_fresh.code, 0, "{}", still_fresh.stderr);
    assert_eq!(still_fresh.stdout.trim(), "unchanged");

    let bumped_past_published = workspace.xtask(&[
        "release",
        "plugin-index",
        "prepare",
        "--index",
        "plugin-index/index.json",
        "--published",
        "target/published.json",
        "--now",
        "2026-11-30T00:00:00Z",
        "--min-age-days",
        "10",
    ]);
    assert_eq!(
        bumped_past_published.code, 0,
        "{}",
        bumped_past_published.stderr
    );
    let parsed3: PluginIndex =
        serde_json::from_str(&workspace.read_text("plugin-index/index.json"))
            .expect("parse bumped PluginIndex");
    assert_eq!(parsed3.version, 13);
    assert_eq!(parsed3.expires_at, "2026-12-14T00:00:00Z");
}

#[cfg(unix)]
fn write_plugin_entry(
    workspace: &Workspace,
    name: &str,
    kinds: &[&str],
    digest: &str,
    description: &str,
) -> String {
    let entry = json!({
        "name": name,
        "reference": format!("ghcr.io/example/plugin-{name}"),
        "digest": digest,
        "kinds": kinds,
        "signer": {
            "issuer": "https://token.actions.githubusercontent.com",
            "workflow": format!("https://github.com/example/plugin-{name}/.github/workflows/release.yml@refs/tags/v1.0.0"),
            "repository": format!("github.com/example/plugin-{name}"),
        },
        "origin": "third_party",
        "conformance": [],
        "description": description,
    });
    let rel = format!("plugin-index/entries/{name}.json");
    workspace.write(
        &rel,
        serde_json::to_string_pretty(&entry)
            .expect("serialize entry")
            .as_bytes(),
    );
    rel
}

#[cfg(unix)]
fn conformance_document_json(suite: &str, product: Product, passed: bool) -> String {
    let header = ConformanceHeader {
        suite: Suite {
            name: suite.to_owned(),
            version: "0.1.0".to_owned(),
        },
        target: Target {
            name: format!("plugin-{suite}"),
            identity: TargetIdentity::Version("1.0.0".to_owned()),
            product: Some(product),
        },
        platform: Platform {
            os: "linux".to_owned(),
            arch: "x86_64".to_owned(),
        },
        runtime: "rust".to_owned(),
        proving_ground: ProvingGroundCopy {
            version: "0.1.0".to_owned(),
            seed: 1,
        },
        online: false,
        gate: false,
    };
    let capability = CapabilityFacts {
        name: "core".to_owned(),
        cases: vec![CaseFacts {
            id: format!("{suite}.basic"),
            covers: Vec::new(),
            entries: vec![CaseEntry {
                mode: None,
                blocking: None,
                unreachable: Vec::new(),
                checks: vec![CaseCheck {
                    name: "conforms".to_owned(),
                    passed,
                }],
                evidence: Evidence::default(),
            }],
        }],
    };
    let doc = ConformanceDocument::new(header, vec![capability]);
    serde_json::to_string(&ResultDocument::Conformance(doc)).expect("serialize result doc")
}

#[cfg(unix)]
struct ReviewFixtures {
    ok_att: std::path::PathBuf,
    fail_exec: std::path::PathBuf,
    collie_log: std::path::PathBuf,
    foxhound_log: std::path::PathBuf,
    collie_bin: std::path::PathBuf,
    foxhound_bin: std::path::PathBuf,
    failing_doc_bin: std::path::PathBuf,
}

#[cfg(unix)]
fn setup_review_fixtures(workspace: &Workspace) -> ReviewFixtures {
    let ok_att = workspace.path().join("ok-att.sh");
    let fail_exec = workspace.path().join("fail.sh");
    write_executable(&ok_att, "#!/usr/bin/env bash\nexit 0\n");
    write_executable(&fail_exec, "#!/usr/bin/env bash\nexit 1\n");

    let collie_log = workspace.path().join("collie-calls.log");
    let foxhound_log = workspace.path().join("foxhound-calls.log");
    let collie_bin = workspace.path().join("fake-goodfetch-collie");
    let foxhound_bin = workspace.path().join("fake-goodfetch-foxhound");
    let failing_doc_bin = workspace.path().join("fake-failing-doc");
    let extract_json = conformance_document_json("extract", Product::Collie, true);
    let sink_json = conformance_document_json("sink", Product::Foxhound, true);
    let failed_sink_json = conformance_document_json("sink", Product::Foxhound, false);
    write_executable(
        &collie_bin,
        &format!(
            "#!/usr/bin/env bash\nif [[ \"${{1:-}}\" == \"--version\" ]]; then\n  echo 'goodfetch-collie 0.9.1'\n  exit 0\nfi\nprintf '%s\\n' \"$*\" >> '{}'\nprintf '%s\\n' '{}'\n",
            collie_log.display(),
            extract_json.replace('\'', "'\\''")
        ),
    );
    write_executable(
        &foxhound_bin,
        &format!(
            "#!/usr/bin/env bash\nif [[ \"${{1:-}}\" == \"--version\" ]]; then\n  echo 'goodfetch-foxhound 0.9.2'\n  exit 0\nfi\nprintf '%s\\n' \"$*\" >> '{}'\nprintf '%s\\n' '{}'\n",
            foxhound_log.display(),
            sink_json.replace('\'', "'\\''")
        ),
    );
    write_executable(
        &failing_doc_bin,
        &format!(
            "#!/usr/bin/env bash\nif [[ \"${{1:-}}\" == \"--version\" ]]; then\n  echo 'goodfetch-foxhound 0.9.2'\n  exit 0\nfi\nprintf '%s\\n' '{}'\n",
            failed_sink_json.replace('\'', "'\\''")
        ),
    );
    workspace.write("bundles/good/goodfetch-plugin.json", b"{}\n");
    ReviewFixtures {
        ok_att,
        fail_exec,
        collie_log,
        foxhound_log,
        collie_bin,
        foxhound_bin,
        failing_doc_bin,
    }
}

#[cfg(unix)]
#[test]
fn review_accepts_verified_entry_and_records_product_engine_version() {
    let workspace = Workspace::from_fixture("empty");
    let fx = setup_review_fixtures(&workspace);
    let valid_digest = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let env = [
        ("GOODFETCH_COLLIE_BIN", fx.collie_bin.as_os_str()),
        ("GOODFETCH_FOXHOUND_BIN", fx.foxhound_bin.as_os_str()),
    ];
    let ok_att = fx.ok_att.to_string_lossy().into_owned();

    let good = write_plugin_entry(
        &workspace,
        "multi",
        &["extract", "sink"],
        valid_digest,
        "Extracts clean fields and exports rows to CSV.",
    );
    let accepted = workspace.xtask_with_env(
        &[
            "release",
            "plugin-index",
            "validate",
            "--entry",
            &good,
            "--bundle",
            "bundles/good",
            "--attestation-verify",
            &ok_att,
        ],
        &env,
    );
    assert_eq!(accepted.code, 0, "{}", accepted.stderr);
    let recorded_val: Value =
        serde_json::from_str(&workspace.read_text(&good)).expect("parse validated entry");
    let mut index_entry_obj = recorded_val.as_object().expect("entry object").clone();
    index_entry_obj.remove("description");
    let index_entry: IndexEntry = serde_json::from_value(Value::Object(index_entry_obj))
        .expect("entry fields must conform to canonical goodfetch_protocol::IndexEntry");
    assert_eq!(
        index_entry.kinds,
        vec![PluginKindName::EXTRACT, PluginKindName::from_static("sink")]
    );
    assert_eq!(index_entry.conformance.len(), 2);
    assert_eq!(index_entry.conformance[0].suite, "extract");
    assert!(index_entry.conformance[0].passed);
    assert_eq!(index_entry.conformance[0].engine_version, "0.9.1");
    assert_eq!(
        index_entry.conformance[0].capabilities.get("core"),
        Some(&Outcome::Proved)
    );
    assert_eq!(index_entry.conformance[1].suite, "sink");
    assert!(index_entry.conformance[1].passed);
    assert_eq!(index_entry.conformance[1].engine_version, "0.9.2");

    let collie_args = std::fs::read_to_string(&fx.collie_log).expect("collie invoked");
    let foxhound_args = std::fs::read_to_string(&fx.foxhound_log).expect("foxhound invoked");
    assert!(collie_args.contains("plugin test") && collie_args.contains("--kind extract"));
    assert!(foxhound_args.contains("plugin test") && foxhound_args.contains("--kind sink"));
}

#[cfg(unix)]
#[rstest]
#[case::failing_provenance(true, false)]
#[case::failing_plugin_test(false, true)]
fn review_refuses_failing_verifier_or_plugin_test(#[case] fail_att: bool, #[case] fail_pt: bool) {
    let workspace = Workspace::from_fixture("empty");
    let fx = setup_review_fixtures(&workspace);
    let valid_digest = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let env = [
        ("GOODFETCH_COLLIE_BIN", fx.collie_bin.as_os_str()),
        ("GOODFETCH_FOXHOUND_BIN", fx.foxhound_bin.as_os_str()),
    ];
    let good = write_plugin_entry(
        &workspace,
        "multi",
        &["extract"],
        valid_digest,
        "Extracts clean fields.",
    );
    let att = if fail_att {
        fx.fail_exec.to_string_lossy().into_owned()
    } else {
        fx.ok_att.to_string_lossy().into_owned()
    };
    let fail_pt_path = fx.fail_exec.to_string_lossy().into_owned();
    let mut args = vec![
        "release",
        "plugin-index",
        "validate",
        "--entry",
        &good,
        "--bundle",
        "bundles/good",
        "--attestation-verify",
        &att,
    ];
    if fail_pt {
        args.extend(["--plugins-test", &fail_pt_path]);
    }
    assert_ne!(workspace.xtask_with_env(&args, &env).code, 0);
}

#[cfg(unix)]
#[test]
fn review_refuses_blocking_conformance_document_even_on_exit_zero() {
    let workspace = Workspace::from_fixture("empty");
    let fx = setup_review_fixtures(&workspace);
    let valid_digest = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let ok_att = fx.ok_att.to_string_lossy().into_owned();
    let bad_doc_entry = write_plugin_entry(
        &workspace,
        "bad-doc",
        &["sink"],
        valid_digest,
        "Exports rows to CSV.",
    );
    let bad_doc = workspace.xtask_with_env(
        &[
            "release",
            "plugin-index",
            "validate",
            "--entry",
            &bad_doc_entry,
            "--bundle",
            "bundles/good",
            "--attestation-verify",
            &ok_att,
        ],
        &[("GOODFETCH_FOXHOUND_BIN", fx.failing_doc_bin.as_os_str())],
    );
    assert_ne!(
        bad_doc.code, 0,
        "blocking ConformanceDocument must be refused"
    );
}

#[cfg(unix)]
#[rstest]
#[case::wall_bypass(
    "wall-breaker",
    "ghcr.io/example/plugin-wall-breaker",
    "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "github.com/example/plugin-wall-breaker",
    "https://token.actions.githubusercontent.com",
    "https://github.com/example/plugin-wall-breaker/.github/workflows/release.yml@refs/tags/v1.0.0",
    "Helps scripts bypass paywalls and solve captcha verification automatically."
)]
#[case::mutable_tag(
    "mutable-tag",
    "ghcr.io/example/plugin-mutable",
    "latest",
    "github.com/example/plugin-mutable",
    "https://token.actions.githubusercontent.com",
    "https://github.com/example/plugin-mutable/.github/workflows/release.yml@refs/tags/v1.0.0",
    "Clean extractor."
)]
#[case::malformed_repo_leading_dash(
    "dash-repo",
    "ghcr.io/example/plugin-dash",
    "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "-evil/repo",
    "https://token.actions.githubusercontent.com",
    "https://github.com/example/plugin-dash/.github/workflows/release.yml",
    "Clean extractor."
)]
#[case::malformed_repo_non_github_url(
    "url-repo",
    "ghcr.io/example/plugin-url",
    "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "https://evil.example/a/b",
    "https://token.actions.githubusercontent.com",
    "https://github.com/example/plugin-url/.github/workflows/release.yml",
    "Clean extractor."
)]
#[case::empty_workflow(
    "no-wf",
    "ghcr.io/example/plugin-nowf",
    "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "github.com/example/plugin-nowf",
    "https://token.actions.githubusercontent.com",
    "",
    "Clean extractor."
)]
#[case::http_issuer(
    "http-iss",
    "ghcr.io/example/plugin-httpiss",
    "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "github.com/example/plugin-httpiss",
    "http://token.actions.githubusercontent.com",
    "https://github.com/example/plugin-httpiss/.github/workflows/release.yml",
    "Clean extractor."
)]
#[case::reference_with_tag(
    "ref-tag",
    "ghcr.io/example/plugin-ref:latest",
    "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "github.com/example/plugin-ref",
    "https://token.actions.githubusercontent.com",
    "https://github.com/example/plugin-ref/.github/workflows/release.yml",
    "Clean extractor."
)]
#[case::reference_ssrf_loopback(
    "ref-loopback",
    "127.0.0.1:5000/example/plugin-loop",
    "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "github.com/example/plugin-loop",
    "https://token.actions.githubusercontent.com",
    "https://github.com/example/plugin-loop/.github/workflows/release.yml",
    "Clean extractor."
)]
#[case::reference_ssrf_metadata_ip(
    "ref-meta",
    "169.254.169.254/example/plugin-meta",
    "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "github.com/example/plugin-meta",
    "https://token.actions.githubusercontent.com",
    "https://github.com/example/plugin-meta/.github/workflows/release.yml",
    "Clean extractor."
)]
fn review_refuses_policy_or_untrusted_input_violations(
    #[case] name: &str,
    #[case] reference: &str,
    #[case] digest: &str,
    #[case] repository: &str,
    #[case] issuer: &str,
    #[case] workflow: &str,
    #[case] description: &str,
) {
    let workspace = Workspace::from_fixture("empty");
    let fx = setup_review_fixtures(&workspace);
    let env = [
        ("GOODFETCH_COLLIE_BIN", fx.collie_bin.as_os_str()),
        ("GOODFETCH_FOXHOUND_BIN", fx.foxhound_bin.as_os_str()),
    ];
    let ok_att = fx.ok_att.to_string_lossy().into_owned();
    let entry_json = json!({
        "name": name,
        "reference": reference,
        "digest": digest,
        "kinds": ["extract"],
        "signer": {
            "issuer": issuer,
            "workflow": workflow,
            "repository": repository,
        },
        "origin": "third_party",
        "conformance": [],
        "description": description,
    });
    let rel = format!("plugin-index/entries/{name}.json");
    workspace.write(
        &rel,
        serde_json::to_string_pretty(&entry_json)
            .expect("serialize entry")
            .as_bytes(),
    );
    let refused = workspace.xtask_with_env(
        &[
            "release",
            "plugin-index",
            "validate",
            "--entry",
            &rel,
            "--bundle",
            "bundles/good",
            "--attestation-verify",
            &ok_att,
        ],
        &env,
    );
    assert_ne!(refused.code, 0, "entry `{name}` must be refused");
}

#[cfg(unix)]
#[test]
fn review_passes_signer_workflow_issuer_and_ref_to_gh_attestation_verify() {
    let workspace = Workspace::from_fixture("empty");
    let fx = setup_review_fixtures(&workspace);
    let gh_log = workspace.path().join("gh-args.log");
    let stub_bin = workspace.path().join("stub-gh-bin");
    std::fs::create_dir_all(&stub_bin).expect("stub gh dir");
    write_executable(
        &stub_bin.join("gh"),
        &format!(
            "#!/usr/bin/env bash\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
            gh_log.display()
        ),
    );
    let path_env = format!(
        "{}:{}",
        stub_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let valid_digest = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let entry = write_plugin_entry(
        &workspace,
        "ghcheck",
        &["extract"],
        valid_digest,
        "Extracts clean fields.",
    );
    let res = workspace.xtask_with_env(
        &[
            "release",
            "plugin-index",
            "validate",
            "--entry",
            &entry,
            "--bundle",
            "bundles/good",
        ],
        &[
            ("PATH", std::ffi::OsStr::new(&path_env)),
            ("GOODFETCH_COLLIE_BIN", fx.collie_bin.as_os_str()),
        ],
    );
    assert_eq!(res.code, 0, "{}", res.stderr);
    let logged = std::fs::read_to_string(&gh_log).expect("read gh args");
    assert!(
        logged.contains("--repo example/plugin-ghcheck")
            && logged.contains(
                "--signer-workflow github.com/example/plugin-ghcheck/.github/workflows/release.yml"
            )
            && logged.contains("--cert-oidc-issuer https://token.actions.githubusercontent.com")
            && logged.contains("--source-ref refs/tags/v1.0.0")
            && logged.contains(&format!(
                "-- oci://ghcr.io/example/plugin-ghcheck@{valid_digest}"
            )),
        "unexpected gh attestation verify args: {logged}"
    );
}

#[cfg(unix)]
fn build_tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
    use flate2::Compression;
    use flate2::write::GzEncoder;

    let encoder = GzEncoder::new(Vec::new(), Compression::default());
    let mut builder = tar::Builder::new(encoder);
    for (name, bytes) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, name, *bytes)
            .expect("append tar entry");
    }
    let encoder = builder.into_inner().expect("finish tar");
    encoder.finish().expect("finish gzip")
}

#[cfg(unix)]
#[derive(Clone)]
struct StubHttpResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

#[cfg(unix)]
type StubRoutes = std::collections::BTreeMap<String, StubHttpResponse>;

#[cfg(unix)]
#[expect(
    clippy::disallowed_types,
    reason = "integration test binds a loopback stand-in OCI registry socket"
)]
fn start_stub_oci_registry(
    routes: StubRoutes,
) -> (std::net::SocketAddr, std::thread::JoinHandle<()>) {
    use std::fmt::Write as _;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback registry");
    let addr = listener.local_addr().expect("local addr");
    let handle = std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut buf = [0_u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            if n == 0 {
                continue;
            }
            let req = String::from_utf8_lossy(&buf[..n]);
            let first = req.lines().next().unwrap_or("");
            let path = first.split_whitespace().nth(1).unwrap_or("/");
            let path_no_query = path.split('?').next().unwrap_or(path);
            let resp = routes
                .get(path_no_query)
                .cloned()
                .unwrap_or(StubHttpResponse {
                    status: 404,
                    headers: Vec::new(),
                    body: b"not found".to_vec(),
                });
            let reason = match resp.status {
                200 => "OK",
                401 => "Unauthorized",
                _ => "Not Found",
            };
            let mut head = format!(
                "HTTP/1.1 {} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
                resp.status,
                resp.body.len()
            );
            for (k, v) in resp.headers {
                let _ = write!(head, "{k}: {v}\r\n");
            }
            head.push_str("\r\n");
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&resp.body);
            let _ = stream.flush();
        }
    });
    (addr, handle)
}

#[cfg(unix)]
fn write_oci_test_entry(
    workspace: &Workspace,
    addr: std::net::SocketAddr,
    name: &str,
    repo: &str,
    digest: &str,
) -> String {
    let entry = json!({
        "name": name,
        "reference": format!("{addr}/example/{repo}"),
        "digest": digest,
        "kinds": ["extract"],
        "signer": {
            "issuer": "https://token.actions.githubusercontent.com",
            "workflow": format!("https://github.com/example/{repo}/.github/workflows/release.yml"),
            "repository": format!("github.com/example/{repo}"),
        },
        "origin": "third_party",
        "conformance": [],
        "description": "Clean extractor.",
    });
    let rel = format!("plugin-index/entries/{name}.json");
    workspace.write(
        &rel,
        serde_json::to_string_pretty(&entry)
            .expect("serialize oci entry")
            .as_bytes(),
    );
    rel
}

#[cfg(unix)]
fn sha256_prefixed(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    format!("sha256:{:x}", Sha256::digest(bytes))
}

#[cfg(unix)]
#[test]
fn fetch_oci_bundle_verifies_digests_and_unpacks_valid_tarball() {
    let good_tar = build_tar_gz(&[("goodfetch-plugin.json", b"{\"name\":\"oci-ok\"}\n")]);
    let good_layer_digest = sha256_prefixed(&good_tar);
    let good_manifest = serde_json::to_vec(&json!({
        "layers": [{
            "mediaType": "application/vnd.goodfetch.plugin.bundle.v1+tar+gzip",
            "digest": good_layer_digest,
        }]
    }))
    .expect("serialize good manifest");
    let good_manifest_digest = sha256_prefixed(&good_manifest);

    let mut routes = StubRoutes::new();
    routes.insert(
        format!("/v2/example/oci-ok/manifests/{good_manifest_digest}"),
        StubHttpResponse {
            status: 200,
            headers: Vec::new(),
            body: good_manifest,
        },
    );
    routes.insert(
        format!("/v2/example/oci-ok/blobs/{good_layer_digest}"),
        StubHttpResponse {
            status: 200,
            headers: Vec::new(),
            body: good_tar,
        },
    );
    let (addr, _server) = start_stub_oci_registry(routes);

    let workspace = Workspace::from_fixture("empty");
    let fx = setup_review_fixtures(&workspace);
    let ok_att = fx.ok_att.to_string_lossy().into_owned();
    let entry = write_oci_test_entry(&workspace, addr, "oci-ok", "oci-ok", &good_manifest_digest);
    let res = workspace.xtask_with_env(
        &[
            "release",
            "plugin-index",
            "validate",
            "--entry",
            &entry,
            "--attestation-verify",
            &ok_att,
            "--allow-loopback-registry",
        ],
        &[("GOODFETCH_COLLIE_BIN", fx.collie_bin.as_os_str())],
    );
    assert_eq!(res.code, 0, "{}", res.stderr);
}

#[cfg(unix)]
#[rstest]
#[case::duplicate_tar_entry("oci-dup")]
#[case::malformed_layer_digest("oci-baddigest")]
#[case::ssrf_bearer_realm("oci-ssrf")]
fn fetch_oci_bundle_refuses_hostile_registry_inputs(#[case] scenario: &str) {
    let mut routes = StubRoutes::new();
    let entry_digest = match scenario {
        "oci-dup" => {
            let dup_tar = build_tar_gz(&[
                ("goodfetch-plugin.json", b"{\"a\":1}\n"),
                ("goodfetch-plugin.json", b"{\"a\":2}\n"),
            ]);
            let dup_layer_digest = sha256_prefixed(&dup_tar);
            let dup_manifest = serde_json::to_vec(&json!({
                "layers": [{
                    "mediaType": "application/vnd.goodfetch.plugin.bundle.v1+tar+gzip",
                    "digest": dup_layer_digest,
                }]
            }))
            .expect("serialize dup manifest");
            let dup_manifest_digest = sha256_prefixed(&dup_manifest);
            routes.insert(
                format!("/v2/example/oci-dup/manifests/{dup_manifest_digest}"),
                StubHttpResponse {
                    status: 200,
                    headers: Vec::new(),
                    body: dup_manifest,
                },
            );
            routes.insert(
                format!("/v2/example/oci-dup/blobs/{dup_layer_digest}"),
                StubHttpResponse {
                    status: 200,
                    headers: Vec::new(),
                    body: dup_tar,
                },
            );
            dup_manifest_digest
        }
        "oci-baddigest" => {
            let bad_manifest = serde_json::to_vec(&json!({
                "layers": [{
                    "mediaType": "application/vnd.goodfetch.plugin.bundle.v1+tar+gzip",
                    "digest": "../etc/passwd",
                }]
            }))
            .expect("serialize bad-digest manifest");
            let bad_manifest_digest = sha256_prefixed(&bad_manifest);
            routes.insert(
                format!("/v2/example/oci-baddigest/manifests/{bad_manifest_digest}"),
                StubHttpResponse {
                    status: 200,
                    headers: Vec::new(),
                    body: bad_manifest,
                },
            );
            bad_manifest_digest
        }
        "oci-ssrf" => {
            let ssrf_digest =
                "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
            routes.insert(
                format!("/v2/example/oci-ssrf/manifests/{ssrf_digest}"),
                StubHttpResponse {
                    status: 401,
                    headers: vec![(
                        "WWW-Authenticate".to_owned(),
                        r#"Bearer realm="http://169.254.169.254/latest/meta-data/",service="evil""#
                            .to_owned(),
                    )],
                    body: Vec::new(),
                },
            );
            ssrf_digest.to_owned()
        }
        other => panic!("unexpected scenario {other}"),
    };

    let (addr, _server) = start_stub_oci_registry(routes);
    let workspace = Workspace::from_fixture("empty");
    let fx = setup_review_fixtures(&workspace);
    let ok_att = fx.ok_att.to_string_lossy().into_owned();
    let entry = write_oci_test_entry(&workspace, addr, scenario, scenario, &entry_digest);
    let res = workspace.xtask_with_env(
        &[
            "release",
            "plugin-index",
            "validate",
            "--entry",
            &entry,
            "--attestation-verify",
            &ok_att,
            "--allow-loopback-registry",
        ],
        &[("GOODFETCH_COLLIE_BIN", fx.collie_bin.as_os_str())],
    );
    assert_ne!(res.code, 0, "scenario `{scenario}` must be refused");
}

#[test]
fn workflows_are_keyless_outside_deny_open_issue_on_failure_and_review_has_no_secrets() {
    let publish =
        std::fs::read_to_string(repo_root().join(".github/workflows/plugin-index-publish.yml"))
            .expect("read plugin-index-publish.yml");
    assert!(
        publish.contains("cosign sign-blob --yes")
            && publish.contains("gh issue create")
            && publish.contains("ci/host/gitleaks.sh")
            && publish.contains("ci/leaks.sh")
            && publish.contains("--published target/plugin-index/published.json")
            && !publish.contains("secrets."),
        "publish workflow must be keyless Sigstore with no stored signing key, install gitleaks, track published version, and open an issue on failure"
    );

    let signed_set =
        std::fs::read_to_string(repo_root().join("crates/goodfetch-engine/src/signed_set.rs"))
            .expect("read signed_set.rs");
    assert!(
        signed_set.contains(
            "https://github.com/goodfetch/goodfetch/.github/workflows/plugin-index-publish.yml@refs/heads/main"
        ),
        "engine DEFAULT_INDEX_WORKFLOW must match .github/workflows/plugin-index-publish.yml"
    );

    let review =
        std::fs::read_to_string(repo_root().join(".github/workflows/plugin-index-review.yml"))
            .expect("read plugin-index-review.yml");
    assert!(
        review.contains("contents: read")
            && !review.contains("secrets.")
            && !review.contains(": write")
            && !review.contains("command -v true")
            && !review.contains("plugins test")
            && review.contains("./.github/actions/host-tools")
            && review.contains("goodfetch-proving-ground")
            && review.contains("GOODFETCH_BROWSERS_PATH")
            && review.contains("ci/leaks.sh"),
        "review workflow must hold read-only permissions, zero secrets, use host-tools, stage Proving ground, and never silently bypass plugin test"
    );

    let codeowners =
        std::fs::read_to_string(repo_root().join(".github/CODEOWNERS")).expect("read CODEOWNERS");
    assert!(
        codeowners.contains("/plugin-index/") && codeowners.contains("@Jbmanllr"),
        "CODEOWNERS must require owner approval for plugin-index changes"
    );

    let endpoints = std::fs::read_to_string(repo_root().join("ci/egress/endpoints.toml"))
        .expect("read endpoints.toml");
    assert!(
        endpoints.contains("plugin-index-publish.yml#publish")
            && endpoints.contains("plugin-index-review.yml#validate"),
        "both plugin-index workflows must be declared outside the deny in endpoints.toml"
    );
}
