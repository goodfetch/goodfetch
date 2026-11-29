//! Tests for the Plugin index publish and pull-request review workflows and
//! `xtask release plugin-index` commands (ADRs 0033 and 0052; issue 1534).
//! Declares no Feature of its own: the validation and client stories are area 7's.

use std::path::Path;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::plugin::PluginKindName;
use goodfetch_protocol::plugin::index::{IndexEntry, PluginIndex};
use goodfetch_protocol::result_document::{
    CapabilityFacts, CaseCheck, CaseEntry, CaseFacts, ConformanceDocument, ConformanceHeader,
    Evidence, Outcome, Platform, ProvingGroundCopy, ResultDocument, Suite, Target, TargetIdentity,
};
use serde_json::{Value, json};

use crate::workspace::Workspace;
#[cfg(unix)]
use crate::workspace::write_executable;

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
            "#!/usr/bin/env bash\nprintf '%s\\n' \"$*\" >> '{}'\nprintf '%s\\n' '{}'\n",
            collie_log.display(),
            extract_json.replace('\'', "'\\''")
        ),
    );
    write_executable(
        &foxhound_bin,
        &format!(
            "#!/usr/bin/env bash\nprintf '%s\\n' \"$*\" >> '{}'\nprintf '%s\\n' '{}'\n",
            foxhound_log.display(),
            sink_json.replace('\'', "'\\''")
        ),
    );
    write_executable(
        &failing_doc_bin,
        &format!(
            "#!/usr/bin/env bash\nprintf '%s\\n' '{}'\n",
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
fn review_accepts_verified_entry_and_refuses_bad_provenance_failed_suite_or_wall_bypass() {
    let workspace = Workspace::from_fixture("empty");
    let fx = setup_review_fixtures(&workspace);
    let valid_digest = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let env = [
        ("GOODFETCH_COLLIE_BIN", fx.collie_bin.as_os_str()),
        ("GOODFETCH_FOXHOUND_BIN", fx.foxhound_bin.as_os_str()),
    ];
    let ok_att = fx.ok_att.to_string_lossy().into_owned();

    // 1. Valid multi-kind entry (`extract` on Collie + `sink` on Foxhound).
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
    assert_eq!(
        index_entry.conformance[0].capabilities.get("core"),
        Some(&Outcome::Proved)
    );
    assert_eq!(index_entry.conformance[1].suite, "sink");
    assert!(index_entry.conformance[1].passed);

    let collie_args = std::fs::read_to_string(&fx.collie_log).expect("collie invoked");
    let foxhound_args = std::fs::read_to_string(&fx.foxhound_log).expect("foxhound invoked");
    assert!(collie_args.contains("plugin test") && collie_args.contains("--kind extract"));
    assert!(foxhound_args.contains("plugin test") && foxhound_args.contains("--kind sink"));

    assert_review_refusals(&workspace, &fx, &good, valid_digest);
}

#[cfg(unix)]
fn assert_review_refusals(
    workspace: &Workspace,
    fx: &ReviewFixtures,
    good: &str,
    valid_digest: &str,
) {
    let env = [
        ("GOODFETCH_COLLIE_BIN", fx.collie_bin.as_os_str()),
        ("GOODFETCH_FOXHOUND_BIN", fx.foxhound_bin.as_os_str()),
    ];
    let ok_att = fx.ok_att.to_string_lossy().into_owned();
    let fail_exec = fx.fail_exec.to_string_lossy().into_owned();

    // 2. Failing provenance attestation or failing plugins test exit -> refused.
    for (att, pt) in [(&fail_exec, None), (&ok_att, Some(fail_exec.as_str()))] {
        let mut args = vec![
            "release",
            "plugin-index",
            "validate",
            "--entry",
            good,
            "--bundle",
            "bundles/good",
            "--attestation-verify",
            att,
        ];
        if let Some(tester) = pt {
            args.extend(["--plugins-test", tester]);
        }
        assert_ne!(workspace.xtask_with_env(&args, &env).code, 0);
    }

    // 3. Blocking ConformanceDocument -> refused even on exit 0.
    let bad_doc_entry = write_plugin_entry(
        workspace,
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

    // 4. Wall/paywall bypass description (ADR 0052) and unpinned tag -> refused.
    for (name, digest, desc) in [
        (
            "wall-breaker",
            valid_digest,
            "Helps scripts bypass paywalls and solve captcha verification automatically.",
        ),
        ("mutable-tag", "latest", "Clean extractor."),
    ] {
        let entry = write_plugin_entry(workspace, name, &["extract"], digest, desc);
        let refused = workspace.xtask_with_env(
            &[
                "release",
                "plugin-index",
                "validate",
                "--entry",
                &entry,
                "--bundle",
                "bundles/good",
                "--attestation-verify",
                &ok_att,
            ],
            &env,
        );
        assert_ne!(refused.code, 0, "entry `{name}` must be refused");
    }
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
            && review.contains("ci/host/gitleaks.sh")
            && review.contains("ci/leaks.sh"),
        "review workflow must hold read-only permissions, zero secrets, install gitleaks, and never silently bypass plugins test"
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
