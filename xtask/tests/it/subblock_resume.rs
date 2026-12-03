//! Integration tests for Level 1 sub-block cache GC and signed ledger
//! compaction (`xtask gate cache-gc`, spec `#4371` / `#4373`).

use std::fmt::Write as _;
use std::path::Path;

use hmac::{Hmac, Mac as _};
use sha2::{Digest as _, Sha256};

use crate::workspace::Workspace;

const NOW: u64 = 1_800_000_000;
const HOST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const HOST_TAG: &str = "aaaaaaaaaaaaaaaa";
const ORIGIN: &str = "1111111111111111111111111111111111111111";
const TREE: &str = "2222222222222222222222222222222222222222";
const KEY_HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn sign_subblock_line(key_bytes: &[u8], payload: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(key_bytes).unwrap();
    mac.update(format!("subblock-v1\n{payload}").as_bytes());
    let bytes = mac.finalize().into_bytes();
    let mut hex = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(hex, "{b:02x}");
    }
    format!("{payload}\t{hex}\n")
}

fn artifact_digest_single_file(rel: &str, contents: &[u8]) -> String {
    let file_sha = format!("{:x}", Sha256::digest(contents));
    let mut hasher = Sha256::new();
    hasher.update(b"goodfetch-subblock-artifacts-v1\n");
    hasher.update(b"file\0");
    hasher.update(rel.as_bytes());
    hasher.update(b"\0");
    hasher.update(file_sha.as_bytes());
    hasher.update(b"\n");
    format!("{:x}", hasher.finalize())
}

fn write_artifact(records: &Path, content_key: &str, payload: &str) -> String {
    let dir = records.join("subblocks").join(HOST_TAG).join(content_key);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("nextest.xml"), payload).unwrap();
    artifact_digest_single_file("nextest.xml", payload.as_bytes())
}

#[test]
fn cache_gc_evicts_expired_and_over_quota_entries_and_compacts_signed_ledger() {
    let workspace = Workspace::from_fixture("empty");
    let records = workspace.path().join("records");
    std::fs::create_dir_all(&records).unwrap();
    let key_path = workspace.path().join("gate.key");
    std::fs::write(&key_path, format!("{KEY_HEX}\n")).unwrap();

    let key_expired = "1".repeat(64);
    let key_old = "2".repeat(64);
    let key_fresh = "3".repeat(64);

    let xml_expired = format!("<testsuites tests=\"0\"/><!-- {} -->", "x".repeat(400));
    let xml_old = format!("<testsuites tests=\"0\"/><!-- {} -->", "y".repeat(600));
    let xml_fresh = format!("<testsuites tests=\"0\"/><!-- {} -->", "z".repeat(600));

    let dig_exp = write_artifact(&records, &key_expired, &xml_expired);
    let dig_old = write_artifact(&records, &key_old, &xml_old);
    let dig_fresh = write_artifact(&records, &key_fresh, &xml_fresh);

    // Plant a stale staging directory that GC must clean up.
    let stale_tmp = records.join("subblocks").join(HOST_TAG).join(".tmp-stale");
    std::fs::create_dir_all(&stale_tmp).unwrap();
    std::fs::write(stale_tmp.join("partial.xml"), "partial").unwrap();

    let mut ledger = String::new();
    for (subblock, ckey, at, digest) in [
        ("nextest:crate-exp", &key_expired, NOW - 50 * 3600, &dig_exp),
        ("nextest:crate-old", &key_old, NOW - 10 * 3600, &dig_old),
        ("nextest:crate-fresh", &key_fresh, NOW - 3600, &dig_fresh),
    ] {
        let payload = format!(
            "subblock\tt2-suite\t{subblock}\t{ckey}\t{HOST}\t{ORIGIN}\t{TREE}\t{at}\tmerge\t{digest}"
        );
        ledger.push_str(&sign_subblock_line(KEY_HEX.as_bytes(), &payload));
    }
    std::fs::write(records.join("subblocks.tsv"), &ledger).unwrap();

    let max_bytes = (xml_fresh.len() + 32).to_string();
    let now_s = NOW.to_string();
    let records_s = records.to_string_lossy().into_owned();
    let key_s = key_path.to_string_lossy().into_owned();
    let outcome = workspace.xtask(&[
        "gate",
        "cache-gc",
        "--records",
        &records_s,
        "--key",
        &key_s,
        "--max-age-hours",
        "48",
        "--max-bytes",
        &max_bytes,
        "--now",
        &now_s,
    ]);
    assert_eq!(outcome.code, 0, "stderr: {}", outcome.stderr);
    assert!(
        outcome.stdout.contains("evicted_dirs=2")
            && outcome.stdout.contains("evicted_expired=1")
            && outcome.stdout.contains("evicted_over_quota=1")
            && outcome.stdout.contains("remaining_dirs=1"),
        "unexpected cache-gc output: {}",
        outcome.stdout
    );

    assert!(!stale_tmp.exists());
    assert!(
        !records
            .join("subblocks")
            .join(HOST_TAG)
            .join(&key_expired)
            .exists()
    );
    assert!(
        !records
            .join("subblocks")
            .join(HOST_TAG)
            .join(&key_old)
            .exists()
    );
    assert!(
        records
            .join("subblocks")
            .join(HOST_TAG)
            .join(&key_fresh)
            .exists()
    );

    let compacted = std::fs::read_to_string(records.join("subblocks.tsv")).unwrap();
    let lines: Vec<&str> = compacted.lines().filter(|l| !l.is_empty()).collect();
    assert_eq!(
        lines.len(),
        1,
        "expected 1 compacted ledger line: {compacted}"
    );
    assert!(
        lines[0].contains(&key_fresh),
        "expected fresh key in ledger: {compacted}"
    );
}

#[test]
fn cache_gc_handles_missing_records_dir_and_preserves_tampered_ledger_without_resigning() {
    let workspace = Workspace::from_fixture("empty");
    let missing = workspace.path().join("does-not-exist");
    let missing_s = missing.to_string_lossy().into_owned();
    let outcome = workspace.xtask(&["gate", "cache-gc", "--records", &missing_s]);
    assert_eq!(outcome.code, 0, "stderr: {}", outcome.stderr);
    assert!(
        outcome
            .stdout
            .contains("evicted_dirs=0 evicted_expired=0 evicted_over_quota=0 freed_bytes=0 remaining_dirs=0 remaining_bytes=0"),
        "unexpected output: {}",
        outcome.stdout
    );

    // Tampered ledger must never be silently rewritten/re-signed by GC.
    let records = workspace.path().join("tampered-records");
    std::fs::create_dir_all(&records).unwrap();
    let key_path = workspace.path().join("gate.key");
    std::fs::write(&key_path, format!("{KEY_HEX}\n")).unwrap();
    let tampered = "subblock\tt2-suite\tnextest:a\t1111\tbad-mac\n";
    std::fs::write(records.join("subblocks.tsv"), tampered).unwrap();

    let records_s = records.to_string_lossy().into_owned();
    let key_s = key_path.to_string_lossy().into_owned();
    let outcome = workspace.xtask(&[
        "gate",
        "cache-gc",
        "--records",
        &records_s,
        "--key",
        &key_s,
        "--max-age-hours",
        "48",
        "--max-gib",
        "2",
    ]);
    assert_ne!(
        outcome.code, 0,
        "cache-gc must fail closed on tampered ledger, stdout: {}",
        outcome.stdout
    );
    assert!(
        outcome.stderr.contains("subblocks.tsv") || outcome.stderr.contains("not signed"),
        "stderr: {}",
        outcome.stderr
    );
    assert_eq!(
        std::fs::read_to_string(records.join("subblocks.tsv")).unwrap(),
        tampered
    );
}
