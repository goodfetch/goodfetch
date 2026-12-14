//! Foxhound CLI `identity import|list|export|delete` round-trip test
//! (ADR 0035, ADR 0056, ADR 0092; ticket #736 AC4, finding D30).
#![expect(
    clippy::disallowed_methods,
    reason = "synchronous CLI integration test reads its exported bundle on disk"
)]

use goodfetch_test_support::{TestEnv, cli};
use serde_json::Value;

use crate::FOXHOUND;

const FAKE_PASSPHRASE: &str = "gf-fake-foxhound-export-passphrase-0001";

/// Covers: `story:5-63`, `command:identity.import`, `command:identity.list`, `command:identity.export`, `command:identity.delete`
#[test]
fn foxhound_cli_identity_commands_round_trip() {
    let env = TestEnv::new();
    let work = tempfile::tempdir().unwrap();
    let bundle_file = work.path().join("foxhound-portal.age");

    let imported = cli(&env, FOXHOUND)
        .args([
            "identity",
            "import",
            "fx-portal",
            "--cookie-header",
            "sid=fx_cookie_value",
            "--domain",
            "fx.test",
            "--json",
        ])
        .run()
        .unwrap();
    assert_eq!(imported.exit, Some(0), "{imported}");
    let info: Value = serde_json::from_str(imported.stdout.trim()).unwrap();
    assert_eq!(info["name"], "fx-portal");

    let listed = cli(&env, FOXHOUND)
        .args(["identity", "list", "--json"])
        .run()
        .unwrap();
    assert_eq!(listed.exit, Some(0), "{listed}");
    let list_doc: Value = serde_json::from_str(listed.stdout.trim()).unwrap();
    assert_eq!(list_doc["identities"].as_array().unwrap().len(), 1);
    assert_eq!(list_doc["identities"][0]["name"], "fx-portal");

    let exported = cli(&env, FOXHOUND)
        .env("FX_EXPORT_KEY", FAKE_PASSPHRASE)
        .args([
            "identity",
            "export",
            "fx-portal",
            "--passphrase",
            "env:FX_EXPORT_KEY",
            "--out",
            bundle_file.to_str().unwrap(),
            "--json",
        ])
        .run()
        .unwrap();
    assert_eq!(exported.exit, Some(0), "{exported}");
    let bundle_bytes = std::fs::read_to_string(&bundle_file).unwrap();
    assert!(bundle_bytes.contains("BEGIN AGE ENCRYPTED FILE"));
    assert!(!bundle_bytes.contains("fx_cookie_value"));

    let deleted = cli(&env, FOXHOUND)
        .args(["identity", "delete", "fx-portal", "--json"])
        .run()
        .unwrap();
    assert_eq!(deleted.exit, Some(0), "{deleted}");
    let del_doc: Value = serde_json::from_str(deleted.stdout.trim()).unwrap();
    assert_eq!(del_doc["deleted"], true);
}
