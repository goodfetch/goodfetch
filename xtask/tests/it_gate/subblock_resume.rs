//! Integration tests for Level 1 sub-block cache GC and signed ledger
//! compaction (`xtask gate cache-gc`, spec `#4371` / `#4373`).

use std::fmt::Write as _;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(unix)]
fn make_executable(path: &Path) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) {}

#[cfg(windows)]
fn bash_executable() -> PathBuf {
    let git_rel = ["bin/bash.exe", "usr/bin/bash.exe"];
    if let Ok(out) = Command::new("git").arg("--exec-path").output()
        && out.status.success()
    {
        let raw = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        for ancestor in Path::new(&raw).ancestors() {
            for rel in git_rel {
                let candidate = ancestor.join(rel);
                if candidate.is_file() {
                    return candidate;
                }
            }
        }
    }
    let program_files_rel = ["Git/bin/bash.exe", "Git/usr/bin/bash.exe"];
    if let Some(pf) = std::env::var_os("ProgramFiles") {
        for rel in program_files_rel {
            let candidate = PathBuf::from(&pf).join(rel);
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    let fixed_paths = [
        r"C:\Program Files\Git\bin\bash.exe",
        r"C:\Program Files\Git\usr\bin\bash.exe",
    ];
    for fixed in fixed_paths {
        let candidate = PathBuf::from(fixed);
        if candidate.is_file() {
            return candidate;
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let dir_lower = dir.to_string_lossy().to_ascii_lowercase();
            if dir_lower.contains(r"\windows\system32") || dir_lower.contains(r"\windowsapps") {
                continue;
            }
            let candidate = dir.join("bash.exe");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from("bash")
}

#[cfg(not(windows))]
fn bash_executable() -> PathBuf {
    PathBuf::from("bash")
}

fn posix_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn stand_in_cargo_env(stand_in_bin: &Path) -> String {
    #[cfg(windows)]
    {
        stand_in_bin.join("cargo.cmd").display().to_string()
    }
    #[cfg(not(windows))]
    {
        stand_in_bin.join("cargo").display().to_string()
    }
}

/// Writes an executable bash stand-in script under `dir/<name>` and, on
/// Windows, a sibling `<name>.cmd` wrapper invoking it via Git Bash so native
/// Win32 executables (such as `xtask.exe`) can resolve it on `PATH`.
fn write_stand_in_script(dir: &Path, name: &str, script: &str) {
    let script_path = dir.join(name);
    std::fs::write(&script_path, script).unwrap();
    make_executable(&script_path);
    #[cfg(windows)]
    {
        let bash = bash_executable();
        let cmd_wrapper = format!("@echo off\r\n\"{}\" \"%~dp0{name}\" %*\r\n", bash.display());
        std::fs::write(dir.join(format!("{name}.cmd")), cmd_wrapper).unwrap();
    }
}

fn prepend_path(dirs: &[&Path], base_path: &str) -> std::ffi::OsString {
    std::env::join_paths(
        dirs.iter()
            .map(|dir| dir.to_path_buf())
            .chain(std::env::split_paths(base_path)),
    )
    .unwrap()
}

use hmac::{Hmac, Mac as _};
use sha2::{Digest as _, Sha256};

use crate::common::workspace::Workspace;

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

const L1_CARGO_LOCK: &[u8] = br#"version = 4

[[package]]
name = "crate-a"
version = "0.1.0"

[[package]]
name = "crate-b"
version = "0.1.0"

[[package]]
name = "crate-c"
version = "0.1.0"
"#;

struct L1Fixture {
    workspace: Workspace,
    base_head: String,
    head1: String,
    _ext: tempfile::TempDir,
    records: PathBuf,
    key: PathBuf,
    calls_log: PathBuf,
    inventory_log: PathBuf,
    stand_in_bin: PathBuf,
}

fn setup_l1_workspace() -> L1Fixture {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(
        "Cargo.toml",
        b"[workspace]\nresolver = \"2\"\nmembers = [\"crates/crate-a\", \"crates/crate-b\", \"crates/crate-c\"]\n",
    );
    for name in ["crate-a", "crate-b", "crate-c"] {
        workspace.write(
            &format!("crates/{name}/Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n")
                .as_bytes(),
        );
        workspace.write(
            &format!("crates/{name}/src/lib.rs"),
            b"pub fn ok() -> bool { true }\n",
        );
    }
    workspace.write("Cargo.lock", L1_CARGO_LOCK);
    workspace.write(
        ".gitignore",
        b"/target\n/stand-in\n/runner-temp\n/records\n/gate-records\n/gate.key\n",
    );
    workspace.git(&["init", "--quiet"]);
    workspace.git(&["add", "--all"]);
    workspace.git(&["commit", "--quiet", "--no-verify", "--message", "base"]);
    workspace.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    let base_head = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();

    // Commit 1 on branch-1 so a sibling branch-2 from `base_head` is NOT a
    // descendant of `head1` (forcing `gate plan` to schedule all 3 crates, so
    // any reuse proves Level 1 sub-block caching rather than step-level reuse).
    workspace.git(&["checkout", "--quiet", "-b", "branch-1"]);
    workspace.write(
        "crates/crate-a/src/lib.rs",
        b"pub fn ok() -> bool { 1 == 1 }\n",
    );
    workspace.git(&["add", "crates/crate-a/src/lib.rs"]);
    workspace.git(&["commit", "--quiet", "--no-verify", "--message", "commit 1"]);
    let head1 = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();

    let ext = tempfile::TempDir::new().unwrap();
    let records = ext.path().join("gate-records");
    let key = ext.path().join("gate.key");
    let calls_log = ext.path().join("calls.log");
    let inventory_log = ext.path().join("inventory.log");
    let stand_in_bin = ext.path().join("bin");
    std::fs::create_dir_all(&records).unwrap();
    std::fs::create_dir_all(&stand_in_bin).unwrap();
    write_l1_stand_in_just(&stand_in_bin, &calls_log, &inventory_log, &records, &key);

    // Provide complete Cargo dep-info so subblock_key produces unpinned cross-commit keys.
    write_l1_dep_info(&workspace);

    L1Fixture {
        workspace,
        base_head,
        head1,
        _ext: ext,
        records,
        key,
        calls_log,
        inventory_log,
        stand_in_bin,
    }
}

fn write_l1_stand_in_just(
    stand_in_bin: &Path,
    calls_log: &Path,
    inventory_log: &Path,
    records: &Path,
    key: &Path,
) {
    let xtask = posix_path(Path::new(env!("CARGO_BIN_EXE_xtask")));
    let just_script = format!(
        r#"#!/usr/bin/env bash
set -euo pipefail
while [[ ${{1:-}} == *=* ]]; do shift; done
echo "$*" >> "{calls}"
cmd="${{1:-}}"
case "$cmd" in
  _gate-steps)
    exec "{xtask}" gate steps --form "$2"
    ;;
  _gate-plan)
    exec "{xtask}" gate plan --records "{records}" --key "{key}" --now "${{TEST_GATE_NOW:-1700000000}}" --form "$2" --layer "$3" --head-repository "" --runner-image "" --environment ""
    ;;
  _gate-record)
    by="$2"; head="$3"; step="$4"; status="$5"; shift 5
    exec "{xtask}" gate record --records "{records}" --key "{key}" --by "$by" --head "$head" --now "${{TEST_GATE_NOW:-1700000000}}" --step "$step" --status "$status" "$@"
    ;;
  _gate-close)
    head="$2"; shift 2
    exec "{xtask}" gate close --records "{records}" --key "{key}" --head "$head" "$@"
    ;;
  _gate-validate-evidence)
    exec "{xtask}" gate validate-evidence --dir "$2"
    ;;
  _gate-docs-axe)
    shift
    exec "{xtask}" gate docs-axe "$@"
    ;;
  docs-site-build)
    mkdir -p target/docs-site/build
    printf '<?xml version="1.0" encoding="UTF-8"?><urlset><url><loc>https://goodfetch.dev/docs/</loc></url></urlset>\n' >target/docs-site/build/sitemap.xml
    printf '<html><body>ok</body></html>\n' >target/docs-site/build/index.html
    exit 0
    ;;
  docs-site-axe)
    mkdir -p target/junit
    {{
      printf '<?xml version="1.0" encoding="UTF-8"?><testsuites><testsuite name="website/tests/pages.spec.ts">'
      for theme in light dark; do
        for shard in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16; do
          printf '<testcase classname="website/tests/pages.spec.ts" name="in the %s theme › every page of next passes axe (shard %s/16)" time="0.1"><system-out>goodfetch-docs-axe-pass\t%s\t/</system-out></testcase>' "$theme" "$shard" "$theme"
        done
      done
      printf '</testsuite></testsuites>\n'
    }} >target/junit/playwright-docs-axe.xml
    exit 0
    ;;
  _gate-inventory)
    echo "$*" >> "{inv_log}"
    exit 0
    ;;
  _gate-evaluate-ratchet)
    exit 0
    ;;
  _gate-circuit-breaker)
    exit 0
    ;;
  _gate-ingest-results | _skips-report | _os-services | _test-tools | _docs-samples-extract | _docs-samples-check | _test-nextest-prepare | _test-doctests)
    exit 0
    ;;
  _quarantine-exclude)
    echo '{{}}'
    exit 0
    ;;
  _test-unreferenced-snapshots)
    # Verify every requested crate has a reference file (reused or fresh) in references_dir.
    refs_dir="$3"
    shift 3
    all_refs=$(cat "$refs_dir"/*.txt 2>/dev/null || true)
    for krate in "$@"; do
      if ! grep -q "crates/$krate/snapshots/ok.snap" <<< "$all_refs"; then
        echo "missing snapshot ref for $krate in $refs_dir (saw: $all_refs)" >&2
        exit 1
      fi
    done
    exit 0
    ;;
  features-audit)
    # Verify every crate's exercise record is present in target/test-records/.
    for krate in crate-a crate-b crate-c; do
      if [[ ! -f "target/test-records/$krate.jsonl" ]]; then
        echo "missing test-record for $krate in target/test-records/" >&2
        exit 1
      fi
    done
    exit 0
    ;;
  test)
    suite="$2"
    shift 2
    runner="nextest"
    crates=()
    for arg in "$@"; do
      case "$arg" in
        --vitest-only) runner="vitest" ;;
        --playwright-only) runner="playwright" ;;
        --pytest-only) runner="pytest" ;;
        --shuffled-all | --rust-only) ;;
        *) crates+=("$arg") ;;
      esac
    done
    ev_dir="${{GOODFETCH_EVIDENCE_DIR:-}}"
    if [[ -n "$ev_dir" ]]; then
      mkdir -p "$ev_dir"
      if [[ "$runner" == "nextest" ]]; then
        xml_path="$ev_dir/nextest.xml"
        {{
          echo '<?xml version="1.0" encoding="UTF-8"?>'
          echo "<testsuites tests=\"${{#crates[@]}}\" failures=\"0\" errors=\"0\" time=\"0.010\">"
          for krate in "${{crates[@]}}"; do
            echo "  <testsuite name=\"$krate::unit\" tests=\"1\" failures=\"0\" errors=\"0\" time=\"0.005\">"
            echo "    <testcase name=\"ok\" classname=\"$krate::unit\" time=\"0.005\"/>"
            echo "  </testsuite>"
          done
          echo '</testsuites>'
        }} > "$xml_path"
        if [[ -n "${{INSTA_SNAPSHOT_REFERENCES_FILE:-}}" ]]; then
          mkdir -p "$(dirname "$INSTA_SNAPSHOT_REFERENCES_FILE")"
          for krate in "${{crates[@]}}"; do
            echo "$PWD/crates/$krate/snapshots/ok.snap" >> "$INSTA_SNAPSHOT_REFERENCES_FILE"
          done
        fi
        if [[ "$suite" == "pre-merge" ]]; then
          mkdir -p target/test-records
          for krate in "${{crates[@]}}"; do
            printf '{{"test":"%s::unit ok"}}\n' "$krate" > "target/test-records/$krate.jsonl"
          done
        fi
      else
        xml_path="$ev_dir/$runner.xml"
        echo '<?xml version="1.0" encoding="UTF-8"?><testsuites tests="0" failures="0" errors="0"></testsuites>' > "$xml_path"
      fi
      printf '{{"schema_version":1,"invocation_id":"inv","step":"%s","chunk":"%s","exit_status":0,"runners":[{{"runner":"%s","exit_status":0,"junit_paths":["%s.xml"]}}],"non_test_failures":[]}}\n' \
        "${{GOODFETCH_EVIDENCE_STEP:-$suite}}" "${{GOODFETCH_EVIDENCE_CHUNK:-main}}" "$runner" "$runner" \
        > "$ev_dir/manifest.json"
    fi
    exit 0
    ;;
  journeys)
    ev_dir="${{GOODFETCH_EVIDENCE_DIR:-}}"
    if [[ -n "$ev_dir" ]]; then
      mkdir -p "$ev_dir"
      echo '<?xml version="1.0" encoding="UTF-8"?><testsuites tests="1" failures="0" errors="0"><testsuite name="crate-a::smoke" tests="1" failures="0" errors="0"><testcase name="smoke_ok" classname="crate-a::smoke" time="0.001"/></testsuite></testsuites>' > "$ev_dir/nextest.xml"
      printf '{{"schema_version":1,"invocation_id":"smoke","step":"smoke-journeys","chunk":null,"exit_status":0,"runners":[{{"runner":"nextest","exit_status":0,"junit_paths":["nextest.xml"]}}],"non_test_failures":[]}}\n' > "$ev_dir/manifest.json"
    fi
    exit 0
    ;;
  *)
    exit 0
    ;;
esac
"#,
        calls = posix_path(calls_log),
        inv_log = posix_path(inventory_log),
        xtask = xtask,
        records = posix_path(records),
        key = posix_path(key),
    );
    write_stand_in_script(stand_in_bin, "just", &just_script);
}

fn write_l1_dep_info(workspace: &Workspace) {
    for (crate_name, dep_stem) in [
        ("crate-a", "crate_a"),
        ("crate-b", "crate_b"),
        ("crate-c", "crate_c"),
    ] {
        let src = workspace
            .path()
            .join(format!("crates/{crate_name}/src/lib.rs"));
        workspace.write(
            &format!("target/debug/deps/lib{dep_stem}-0000000000000001.d"),
            format!(
                "target/debug/deps/lib{dep_stem}-0000000000000001.rlib: {}\n",
                src.display()
            )
            .as_bytes(),
        );
        workspace.write(
            &format!("target/debug/deps/{dep_stem}-0000000000000001.d"),
            format!(
                "target/debug/deps/{dep_stem}-0000000000000001: {}\n",
                src.display()
            )
            .as_bytes(),
        );
    }
}

fn run_pre_merge_script(
    fx: &L1Fixture,
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> (i32, String, String, Vec<String>, Vec<String>) {
    let _ = std::fs::remove_file(&fx.calls_log);
    let _ = std::fs::remove_file(&fx.inventory_log);
    fx.workspace
        .write("runner-temp/goodfetch-os-services/env", b"");
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let script = repo_root.join("ci/pre-merge.sh");
    let base_path = std::env::var("PATH").unwrap_or_default();
    let path_env = prepend_path(&[&fx.stand_in_bin], &base_path);
    let mut cmd = fx.workspace.command(bash_executable());
    cmd.arg(&script)
        .arg("--xtask")
        .arg(env!("CARGO_BIN_EXE_xtask"))
        .args(args)
        .env("PATH", path_env)
        .env("RUNNER_TEMP", fx.workspace.path().join("runner-temp"))
        .env("CARGO", env!("CARGO"))
        .env("GOODFETCH_GATE_CGROUP", "off")
        .env("GOODFETCH_GATE_MIN_FREE_GB", "0")
        .env("GOODFETCH_GATE_T2_CHUNK_SIZE", "2")
        .env("GOODFETCH_GATE_CORES", "12")
        .env("GOODFETCH_GATE_MEMORY_HIGH_GB", "45")
        .env("GOODFETCH_GATE_RECORDS", &fx.records)
        .env("GOODFETCH_GATE_KEY", &fx.key);
    for &(k, v) in extra_env {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    let code = out.status.code().unwrap_or(1);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let calls = std::fs::read_to_string(&fx.calls_log)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect();
    let inv = std::fs::read_to_string(&fx.inventory_log)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect();
    (code, stdout, stderr, calls, inv)
}

fn checkout_sibling_modifying_crate_a(fx: &L1Fixture, branch: &str, body: &[u8]) -> String {
    fx.workspace
        .git(&["checkout", "--quiet", "-b", branch, &fx.base_head]);
    fx.workspace.write("crates/crate-a/src/lib.rs", body);
    fx.workspace.git(&["add", "crates/crate-a/src/lib.rs"]);
    fx.workspace.git(&[
        "commit",
        "--quiet",
        "--no-verify",
        "--message",
        "modify crate-a on sibling branch",
    ]);
    write_l1_dep_info(&fx.workspace);
    fx.workspace.git(&["rev-parse", "HEAD"]).trim().to_owned()
}

#[test]
fn cross_commit_l1_reuse_in_t2_suite_reuses_untouched_crates_invalidates_edited_crate_and_clamps_record_at()
 {
    let fx = setup_l1_workspace();

    // Run 1 on branch-1 (`head1`) populates signed `<records>/subblocks.tsv`.
    let (code1, out1, err1, calls1, _) =
        run_pre_merge_script(&fx, &["t2"], &[("TEST_GATE_NOW", "1700000000")]);
    assert_eq!(code1, 0, "run 1 failed:\nstdout:\n{out1}\nstderr:\n{err1}");
    assert!(
        calls1
            .iter()
            .any(|c| c.starts_with("test t2") && c.contains("crate-b")),
        "expected cold run 1 to execute crate-b: {calls1:?}"
    );
    let ledger1 = std::fs::read_to_string(fx.records.join("subblocks.tsv")).unwrap();
    for expected in [
        "nextest:crate-a",
        "nextest:crate-b",
        "nextest:crate-c",
        "rustdoc:crate-a",
        "rustdoc:crate-b",
        "rustdoc:crate-c",
    ] {
        assert!(
            ledger1.contains(expected),
            "expected run 1 to persist L1 entry {expected} in subblocks.tsv:\n{ledger1}"
        );
    }

    // Sibling branch-2 edits ONLY `crate-a` and is NOT a descendant of `head1`,
    // so `gate plan` schedules all 3 crates; L1 must reuse `crate-b` & `crate-c`.
    let head2 =
        checkout_sibling_modifying_crate_a(&fx, "branch-2", b"pub fn ok() -> bool { 2 == 2 }\n");
    let far_future_now = "2500000000";
    let (code2, out2, err2, calls2, inv2) =
        run_pre_merge_script(&fx, &["t2"], &[("TEST_GATE_NOW", far_future_now)]);
    assert_eq!(code2, 0, "run 2 failed:\nstdout:\n{out2}\nstderr:\n{err2}");

    let test_t2_rust_calls: Vec<&String> = calls2
        .iter()
        .filter(|c| c.starts_with("test t2 ") && !c.contains("-only"))
        .collect();
    assert!(
        test_t2_rust_calls.iter().any(|c| c.contains("crate-a")),
        "expected modified crate-a to run fresh on head2: {test_t2_rust_calls:?}"
    );
    assert!(
        !test_t2_rust_calls
            .iter()
            .any(|c| c.contains("crate-b") || c.contains("crate-c")),
        "expected untouched crate-b & crate-c to be reused from L1 (never executed): {test_t2_rust_calls:?}"
    );
    assert!(
        out2.contains("reused L1 sub-block nextest:crate-b")
            && out2.contains("reused L1 sub-block nextest:crate-c"),
        "expected L1 reuse diagnostics in stdout:\n{out2}"
    );

    // Inventory MUST run over the union (materialized reused dirs + fresh crate-a dir).
    let t2_inv = inv2
        .iter()
        .find(|line| line.contains("--step t2-suite"))
        .expect("expected _gate-inventory call for t2-suite");
    assert!(
        t2_inv.contains("reused-nextest-crate-b")
            && t2_inv.contains("reused-nextest-crate-c")
            && t2_inv.contains("t2-suite-chunk-1"),
        "expected inventory to cover union of reused + fresh evidence dirs: {t2_inv}"
    );

    // Recorded unit timestamps for reused crates must be clamped below `far_future_now`.
    let record_file = std::fs::read_dir(&fx.records)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                n.starts_with(&head2)
                    && p.extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("tsv"))
            })
        })
        .expect("expected signed gate record for head2");
    let record_text = std::fs::read_to_string(&record_file).unwrap();
    let at_of = |unit: &str| -> u64 {
        record_text
            .lines()
            .rev()
            .find_map(|line| {
                let cols: Vec<&str> = line.split('\t').collect();
                (cols.first().copied() == Some(unit))
                    .then(|| cols.get(4).and_then(|s| s.parse::<u64>().ok()))
                    .flatten()
            })
            .unwrap_or_else(|| panic!("missing recorded unit {unit} in:\n{record_text}"))
    };
    let at_a = at_of("t2-suite:crate-a");
    let at_b = at_of("t2-suite:crate-b");
    let at_c = at_of("t2-suite:crate-c");
    assert_eq!(at_a, 2_500_000_000, "fresh crate-a should record at now");
    assert!(
        at_b < 2_500_000_000 && at_c < 2_500_000_000,
        "reused crate-b ({at_b}) and crate-c ({at_c}) must be clamped to reused subblock timestamp"
    );
    let _ = &fx.head1;
}

#[test]
fn pre_merge_l1_reuse_unions_cached_and_fresh_insta_refs_and_test_records() {
    let fx = setup_l1_workspace();

    // Run 1 (`pre-merge` via Form::All) writes per-crate insta-refs.txt + test-records/.
    let (code1, out1, err1, _, _) =
        run_pre_merge_script(&fx, &["all"], &[("TEST_GATE_NOW", "1700000000")]);
    assert_eq!(
        code1, 0,
        "pre-merge run 1 failed:\nstdout:\n{out1}\nstderr:\n{err1}"
    );

    // Clear target/test-records so run 2 proves cached records are restored from L1.
    let _ = std::fs::remove_dir_all(fx.workspace.path().join("target/test-records"));
    let _head2 = checkout_sibling_modifying_crate_a(
        &fx,
        "branch-pre-merge",
        b"pub fn ok() -> bool { 3 == 3 }\n",
    );

    // Run 2 reuses crate-b & crate-c; our stand-in `_test-unreferenced-snapshots`
    // and `features-audit` fail unless all 3 crates' refs & exercise records exist.
    let (code2, out2, err2, calls2, _) =
        run_pre_merge_script(&fx, &["all"], &[("TEST_GATE_NOW", "1700000060")]);
    assert_eq!(
        code2, 0,
        "pre-merge run 2 failed:\nstdout:\n{out2}\nstderr:\n{err2}"
    );

    let rust_calls: Vec<&String> = calls2
        .iter()
        .filter(|c| c.starts_with("test pre-merge ") && !c.contains("-only"))
        .collect();
    assert!(
        rust_calls.iter().any(|c| c.contains("crate-a")),
        "expected crate-a to run fresh: {rust_calls:?}"
    );
    assert!(
        !rust_calls
            .iter()
            .any(|c| c.contains("crate-b") || c.contains("crate-c")),
        "expected crate-b & crate-c to be reused in pre-merge: {rust_calls:?}"
    );
    assert!(
        calls2.iter().any(|c| {
            c.starts_with("_test-unreferenced-snapshots")
                && c.contains("crate-a")
                && c.contains("crate-b")
                && c.contains("crate-c")
        }),
        "expected _test-unreferenced-snapshots to check union of all 3 crates: {calls2:?}"
    );
    assert!(
        fx.workspace
            .path()
            .join("target/test-records/crate-b.jsonl")
            .is_file()
            && fx
                .workspace
                .path()
                .join("target/test-records/crate-c.jsonl")
                .is_file(),
        "expected L1 materialize to restore crate-b & crate-c exercise records into target/test-records/"
    );
}

struct BypassCase<'a> {
    label: &'a str,
    call_prefix: &'a str,
    args: &'a [&'a str],
    extra_env: &'a [(&'a str, &'a str)],
}

#[test]
fn l1_bypass_under_no_resume_full_observe_t2_and_release_layer() {
    let fx = setup_l1_workspace();

    // Populate L1 cache on head1 for both `t2-suite` and `pre-merge`.
    let (code1, out1, err1, _, _) =
        run_pre_merge_script(&fx, &["t2"], &[("TEST_GATE_NOW", "1700000000")]);
    assert_eq!(
        code1, 0,
        "seed t2 run failed:\nstdout:\n{out1}\nstderr:\n{err1}"
    );
    let (code1_all, out1_all, err1_all, _, _) =
        run_pre_merge_script(&fx, &["all"], &[("TEST_GATE_NOW", "1700000030")]);
    assert_eq!(
        code1_all, 0,
        "seed pre-merge run failed:\nstdout:\n{out1_all}\nstderr:\n{err1_all}"
    );
    let ledger_before = std::fs::read_to_string(fx.records.join("subblocks.tsv")).unwrap();

    let cases = [
        BypassCase {
            label: "cli --no-resume",
            call_prefix: "test t2 ",
            args: &["--no-resume", "t2"],
            extra_env: &[],
        },
        BypassCase {
            label: "env GOODFETCH_GATE_NO_RESUME=1",
            call_prefix: "test t2 ",
            args: &["t2"],
            extra_env: &[("GOODFETCH_GATE_NO_RESUME", "1")],
        },
        BypassCase {
            label: "env GOODFETCH_GATE_FULL=1",
            call_prefix: "test t2 ",
            args: &["t2"],
            extra_env: &[("GOODFETCH_GATE_FULL", "1")],
        },
        BypassCase {
            label: "env GOODFETCH_OBSERVE_T2=1",
            call_prefix: "test t2 ",
            args: &["t2"],
            extra_env: &[("GOODFETCH_OBSERVE_T2", "1")],
        },
        BypassCase {
            label: "layer release",
            call_prefix: "test pre-merge ",
            args: &["all"],
            extra_env: &[("GOODFETCH_GATE_LAYER", "release")],
        },
    ];

    for (idx, case) in cases.iter().enumerate() {
        let BypassCase {
            label,
            call_prefix,
            args,
            extra_env,
        } = *case;
        let branch_name = format!("branch-bypass-{idx}");
        let body = format!("pub fn ok() -> bool {{ {} == {} }}\n", idx + 10, idx + 10);
        let _head = checkout_sibling_modifying_crate_a(&fx, &branch_name, body.as_bytes());
        let mut env_vec = vec![("TEST_GATE_NOW", "1700000120")];
        env_vec.extend_from_slice(extra_env);
        let (code, out, err, calls, _) = run_pre_merge_script(&fx, args, &env_vec);
        assert_eq!(code, 0, "{label} failed:\nstdout:\n{out}\nstderr:\n{err}");
        assert!(
            !out.contains("reused L1 sub-block"),
            "{label} must bypass L1 reuse completely:\n{out}"
        );
        let rust_calls: String = calls
            .iter()
            .filter(|c| c.starts_with(call_prefix) && !c.contains("-only"))
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        for krate in ["crate-a", "crate-b", "crate-c"] {
            assert!(
                rust_calls.contains(krate),
                "{label} must execute {krate} fresh (no L1 skip):\n{rust_calls}"
            );
        }
        let ledger_after = std::fs::read_to_string(fx.records.join("subblocks.tsv")).unwrap();
        assert_eq!(
            ledger_after, ledger_before,
            "{label} must never write new entries to subblocks.tsv"
        );
    }
}

#[test]
fn goodfetch_gate_no_resume_is_host_fingerprint_invariant_and_honored_by_journal_plan() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let vars_script = repo_root.join("ci/gate-variables.sh");

    let without = Command::new(bash_executable())
        .arg(&vars_script)
        .env_remove("GOODFETCH_GATE_NO_RESUME")
        .output()
        .unwrap();
    assert!(without.status.success());
    let with = Command::new(bash_executable())
        .arg(&vars_script)
        .env("GOODFETCH_GATE_NO_RESUME", "1")
        .output()
        .unwrap();
    assert!(with.status.success());
    assert_eq!(
        without.stdout, with.stdout,
        "GOODFETCH_GATE_NO_RESUME must be excluded by ci/gate-variables.sh"
    );

    // Verify `xtask gate journal plan` honors `GOODFETCH_GATE_NO_RESUME=1` via Environment.
    let workspace = Workspace::from_fixture("empty");
    let records = workspace.path().join("records");
    std::fs::create_dir_all(&records).unwrap();
    let key_path = workspace.path().join("gate.key");
    std::fs::write(&key_path, format!("{KEY_HEX}\n")).unwrap();
    let expected_file = workspace.path().join("expected.txt");
    std::fs::write(&expected_file, "crate_a::unit ok\n").unwrap();
    let content_key = "a".repeat(64);

    let out = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .current_dir(workspace.path())
        .env("GOODFETCH_GATE_NO_RESUME", "1")
        .args([
            "gate",
            "journal",
            "plan",
            "--records",
            records.to_str().unwrap(),
            "--key",
            key_path.to_str().unwrap(),
            "--head",
            ORIGIN,
            "--host",
            HOST,
            "--step",
            "t2-suite",
            "--subblock",
            "nextest:crate-a",
            "--runner",
            "nextest",
            "--content-key",
            &content_key,
            "--expected-file",
            expected_file.to_str().unwrap(),
            "--package",
            "crate-a",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "journal plan failed:\nstdout:{}\nstderr:{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("--no-resume bypassed Level 2 journal"),
        "expected GOODFETCH_GATE_NO_RESUME=1 to bypass Level 2 journal:\n{stdout}"
    );
}

fn write_l2_stand_in_cargo(stand_in_bin: &Path) {
    let real_cargo = std::env::var("CARGO").unwrap_or_else(|_| env!("CARGO").to_owned());
    let real_cargo_posix = real_cargo.replace('\\', "/");
    let cargo_script = format!(
        r#"#!/usr/bin/env bash
set -euo pipefail
if [[ "${{1:-}}" == "nextest" && "${{2:-}}" == "list" ]]; then
  cat <<'JSON'
{{"rust-suites":{{"crate-a::unit":{{"package-name":"crate-a","kind":"lib","binary-name":"crate-a","testcases":{{"t1":{{"ignored":false,"filter-match":{{"status":"matches"}}}},"t2":{{"ignored":false,"filter-match":{{"status":"matches"}}}},"t3":{{"ignored":false,"filter-match":{{"status":"matches"}}}},"t4":{{"ignored":false,"filter-match":{{"status":"matches"}}}}}}}}}}}}
JSON
  exit 0
fi
exec "{real_cargo_posix}" "$@"
"#
    );
    write_stand_in_script(stand_in_bin, "cargo", &cargo_script);
}

const L2_JUST_BODY: &str = r#"
  docs-site-build)
    mkdir -p target/docs-site/build
    printf '<?xml version="1.0" encoding="UTF-8"?><urlset><url><loc>https://goodfetch.dev/docs/</loc></url></urlset>\n' >target/docs-site/build/sitemap.xml
    printf '<html><body>ok</body></html>\n' >target/docs-site/build/index.html
    exit 0 ;;
  docs-site-axe)
    mkdir -p target/junit
    {
      printf '<?xml version="1.0" encoding="UTF-8"?><testsuites><testsuite name="website/tests/pages.spec.ts">'
      for theme in light dark; do
        for shard in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16; do
          printf '<testcase classname="website/tests/pages.spec.ts" name="in the %s theme › every page of next passes axe (shard %s/16)" time="0.1"><system-out>goodfetch-docs-axe-pass\t%s\t/</system-out></testcase>' "$theme" "$shard" "$theme"
        done
      done
      printf '</testsuite></testsuites>\n'
    } >target/junit/playwright-docs-axe.xml
    exit 0 ;;
  _gate-inventory)
    echo "$*" >> "__INV_LOG__"
    shift
    inv_step=""
    ev_dirs=()
    while [[ $# -gt 0 ]]; do
      if [[ "$1" == "--step" ]]; then inv_step="$2"; shift 2
      elif [[ "$1" == "--evidence-dir" ]]; then ev_dirs+=("$2"); shift 2
      else shift; fi
    done
    if [[ "$inv_step" == "t2-suite" && ${#ev_dirs[@]} -gt 0 && "${L2_VERIFY_INVENTORY_CRATE_A:-0}" == "1" ]]; then
      combined=""
      for d in "${ev_dirs[@]}"; do
        [[ -f "$d/nextest.xml" ]] && combined+="$(cat "$d/nextest.xml")"
      done
      for t in t1 t2 t3 t4; do
        if ! grep -q "name=\"$t\"" <<< "$combined"; then
          echo "inventory missing test $t in merged evidence dirs: ${ev_dirs[*]}" >&2
          exit 1
        fi
      done
    fi
    exit 0 ;;
  _gate-evaluate-ratchet)
    st=0
    while [[ $# -gt 0 ]]; do
      if [[ "$1" == "--exit-status" ]]; then st="$2"; shift 2; else shift; fi
    done
    exit "$st" ;;
  _gate-circuit-breaker | _gate-ingest-results | _skips-report | _os-services | _test-tools | _docs-samples-extract | _docs-samples-check | _test-nextest-prepare | _test-doctests | _test-unreferenced-snapshots | features-audit)
    exit 0 ;;
  _quarantine-exclude) echo '{}'; exit 0 ;;
  test)
    suite="$2"; shift 2; runner="nextest"; crates=()
    for arg in "$@"; do
      case "$arg" in
        --vitest-only) runner="vitest" ;;
        --playwright-only) runner="playwright" ;;
        --pytest-only) runner="pytest" ;;
        --shuffled-all | --rust-only) ;;
        *) crates+=("$arg") ;;
      esac
    done
    ev_dir="${GOODFETCH_EVIDENCE_DIR:-}"; mkdir -p "$ev_dir"
    if [[ "$runner" == "nextest" ]]; then
      filter_content=""
      if [[ -n "${GOODFETCH_GATE_RUNTIME_RESUME_FILTER_FILE:-}" && -f "$GOODFETCH_GATE_RUNTIME_RESUME_FILTER_FILE" ]]; then
        filter_content=$(cat "$GOODFETCH_GATE_RUNTIME_RESUME_FILTER_FILE")
      fi
      fail_csv=",${L2_FAIL_TESTS:-},"; fail_once_csv=",${L2_FAIL_ONCE_TESTS:-},"; only_csv=",${L2_EMIT_ONLY_TESTS:-},"; failures=0; rc=0
      {
        echo '<?xml version="1.0" encoding="UTF-8"?><testsuites>'
        for krate in "${crates[@]}"; do
          if [[ "$krate" == "crate-a" ]]; then
            ran_tests=()
            for t in t1 t2 t3 t4; do
              if [[ -n "$filter_content" ]]; then
                if [[ "$filter_content" == *"not ("* ]]; then
                  [[ "$filter_content" == *"test(=$t)"* ]] && continue
                else
                  [[ "$filter_content" == *"test(=$t)"* ]] || continue
                fi
              fi
              if [[ "$only_csv" != ",," && "$only_csv" != *",$t,"* ]]; then continue; fi
              ran_tests+=("$t")
            done
            echo "crate-a:${ran_tests[*]}" >> "__TESTS_LOG__"
            echo "  <testsuite name=\"crate-a::unit\" tests=\"${#ran_tests[@]}\">"
            for t in "${ran_tests[@]}"; do
              should_fail=0
              if [[ "$fail_csv" == *",$t,"* ]]; then
                should_fail=1
              elif [[ "$fail_once_csv" == *",$t,"* && -n "${L2_FAIL_ONCE_STATE_FILE:-}" ]]; then
                if [[ ! -f "$L2_FAIL_ONCE_STATE_FILE" ]] || ! grep -qx "$t" "$L2_FAIL_ONCE_STATE_FILE"; then
                  echo "$t" >> "$L2_FAIL_ONCE_STATE_FILE"
                  should_fail=1
                fi
              fi
              if (( should_fail == 1 )); then
                failures=$((failures + 1))
                echo "    <testcase name=\"$t\" classname=\"crate-a::unit\" time=\"0.01\"><failure message=\"boom\">fail $t</failure></testcase>"
              else
                echo "    <testcase name=\"$t\" classname=\"crate-a::unit\" time=\"0.01\"/>"
              fi
            done
            echo '  </testsuite>'
          else
            echo "  <testsuite name=\"$krate::unit\" tests=\"1\"><testcase name=\"ok\" classname=\"$krate::unit\" time=\"0.005\"/></testsuite>"
          fi
        done
        echo '</testsuites>'
      } > "$ev_dir/nextest.xml"
      if (( failures > 0 )); then rc=100; fi
      if [[ -n "${L2_FORCE_EXIT:-}" ]]; then rc="$L2_FORCE_EXIT"; fi
      printf '{"schema_version":1,"invocation_id":"inv","step":"%s","chunk":"%s","exit_status":%s,"runners":[{"runner":"nextest","exit_status":%s,"junit_paths":["nextest.xml"]}],"non_test_failures":[]}\n' \
        "${GOODFETCH_EVIDENCE_STEP:-$suite}" "${GOODFETCH_EVIDENCE_CHUNK:-main}" "$rc" "$rc" > "$ev_dir/manifest.json"
      exit "$rc"
    else
      echo '<?xml version="1.0" encoding="UTF-8"?><testsuites tests="0" failures="0" errors="0"></testsuites>' > "$ev_dir/$runner.xml"
      printf '{"schema_version":1,"invocation_id":"inv","step":"%s","chunk":"%s","exit_status":0,"runners":[{"runner":"%s","exit_status":0,"junit_paths":["%s.xml"]}],"non_test_failures":[]}\n' \
        "${GOODFETCH_EVIDENCE_STEP:-$suite}" "${GOODFETCH_EVIDENCE_CHUNK:-main}" "$runner" "$runner" > "$ev_dir/manifest.json"
      exit 0
    fi ;;
  journeys)
    ev_dir="${GOODFETCH_EVIDENCE_DIR:-}"; mkdir -p "$ev_dir"
    echo '<?xml version="1.0" encoding="UTF-8"?><testsuites tests="1" failures="0" errors="0"><testsuite name="crate-a::smoke" tests="1"><testcase name="smoke_ok" classname="crate-a::smoke" time="0.001"/></testsuite></testsuites>' > "$ev_dir/nextest.xml"
    printf '{"schema_version":1,"invocation_id":"smoke","step":"smoke-journeys","chunk":null,"exit_status":0,"runners":[{"runner":"nextest","exit_status":0,"junit_paths":["nextest.xml"]}],"non_test_failures":[]}\n' > "$ev_dir/manifest.json"
    exit 0 ;;
  *) exit 0 ;;
esac
"#;

fn setup_l2_workspace() -> (L1Fixture, PathBuf) {
    let fx = setup_l1_workspace();
    let ext_root = fx.records.parent().unwrap().to_path_buf();
    let tests_log = ext_root.join("l2-tests-run.log");
    write_l2_stand_in_cargo(&fx.stand_in_bin);
    let xtask = posix_path(Path::new(env!("CARGO_BIN_EXE_xtask")));
    let header = format!(
        r#"#!/usr/bin/env bash
set -euo pipefail
while [[ ${{1:-}} == *=* ]]; do shift; done
echo "$*" >> "{calls}"
cmd="${{1:-}}"
case "$cmd" in
  _gate-steps) exec "{xtask}" gate steps --form "$2" ;;
  _gate-plan) exec "{xtask}" gate plan --records "{records}" --key "{key}" --now "${{TEST_GATE_NOW:-1700000000}}" --form "$2" --layer "$3" --head-repository "" --runner-image "" --environment "" ;;
  _gate-record) by="$2"; head="$3"; step="$4"; status="$5"; shift 5; exec "{xtask}" gate record --records "{records}" --key "{key}" --by "$by" --head "$head" --now "${{TEST_GATE_NOW:-1700000000}}" --step "$step" --status "$status" "$@" ;;
  _gate-close) head="$2"; shift 2; exec "{xtask}" gate close --records "{records}" --key "{key}" --head "$head" "$@" ;;
  _gate-validate-evidence) exec "{xtask}" gate validate-evidence --dir "$2" ;;
  _gate-docs-axe) shift; exec "{xtask}" gate docs-axe "$@" ;;"#,
        calls = posix_path(&fx.calls_log),
        records = posix_path(&fx.records),
        key = posix_path(&fx.key),
    );
    let body = L2_JUST_BODY
        .replace("__INV_LOG__", &posix_path(&fx.inventory_log))
        .replace("__TESTS_LOG__", &posix_path(&tests_log));
    write_stand_in_script(&fx.stand_in_bin, "just", &format!("{header}{body}"));
    (fx, tests_log)
}

fn assert_l2_results_scan_and_verify(fx: &L1Fixture) {
    let results_store = fx.records.parent().unwrap().join("results-store");
    let ingest = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .current_dir(fx.workspace.path())
        .args([
            "results",
            "ingest",
            "--local",
            "--store",
            results_store.to_str().unwrap(),
            "--form",
            "t2",
            "--status",
            "pass",
        ])
        .output()
        .unwrap();
    assert!(
        ingest.status.success(),
        "results ingest --local failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&ingest.stdout),
        String::from_utf8_lossy(&ingest.stderr)
    );
    let scan = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .current_dir(fx.workspace.path())
        .args([
            "results",
            "scan",
            "--local-only",
            "--store",
            results_store.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let scan_text = format!(
        "{}{}",
        String::from_utf8_lossy(&scan.stdout),
        String::from_utf8_lossy(&scan.stderr)
    );
    assert!(
        scan_text.contains("crate-a::unit t3") && scan_text.contains("crate-a::unit t4"),
        "xtask results scan must flag FAIL->PASS tests t3 and t4 as flaky:\n{scan_text}"
    );

    let verify_path = prepend_path(
        &[&fx.stand_in_bin],
        &std::env::var("PATH").unwrap_or_default(),
    );
    let verify = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .current_dir(fx.workspace.path())
        .env("PATH", verify_path)
        .args([
            "gate",
            "verify",
            "--records",
            fx.records.to_str().unwrap(),
            "--key",
            fx.key.to_str().unwrap(),
            "--head",
            &fx.head1,
            "--form",
            "t2",
            "--now",
            "1700000120",
        ])
        .output()
        .unwrap();
    let verify_stdout = String::from_utf8_lossy(&verify.stdout);
    let verify_stderr = String::from_utf8_lossy(&verify.stderr);
    assert!(
        verify.status.success(),
        "gate verify failed:\nstdout:\n{verify_stdout}\nstderr:\n{verify_stderr}"
    );
    assert!(
        verify_stdout.lines().any(|l| {
            l.starts_with("resume-audit\t")
                && l.contains("crate-a::unit t3")
                && l.contains("crate-a::unit t4")
        }),
        "gate verify must emit resume-audit line naming resumed FAIL->PASS tests:\n{verify_stdout}"
    );
}

#[test]
fn l2_nextest_resume_fail_to_pass_blocks_l1_emits_audit_and_ingests_raw_attempts() {
    let (fx, tests_log) = setup_l2_workspace();
    let fake_cargo = stand_in_cargo_env(&fx.stand_in_bin);

    // Run 1: crate-a runs all 4 tests; t3 & t4 fail (exit 100), recording attempt 1 in JournalStore.
    let (code1, out1, err1, _, _) = run_pre_merge_script(
        &fx,
        &["t2"],
        &[
            ("CARGO", &fake_cargo),
            ("TEST_GATE_NOW", "1700000000"),
            ("L2_FAIL_TESTS", "t3,t4"),
            ("GOODFETCH_T2_FAIL_FAST", "0"),
        ],
    );
    assert_ne!(
        code1, 0,
        "run 1 with failing t3,t4 must fail:\nstdout:\n{out1}\nstderr:\n{err1}"
    );
    let run1_tests = std::fs::read_to_string(&tests_log)
        .unwrap_or_else(|e| panic!("missing tests_log ({e}):\nstdout:\n{out1}\nstderr:\n{err1}"));
    assert!(
        run1_tests.contains("crate-a:t1 t2 t3 t4"),
        "run 1 must execute all 4 tests fresh: {run1_tests}"
    );

    // Run 2 (same commit): L2 resumes ONLY R = {t3, t4}, passes them, merges 4/4 for inventory,
    // writes signed resume-audit.tsv, preserves raw-attempts/, and blocks L1 promotion of crate-a.
    std::fs::write(&tests_log, "").unwrap();
    let (code2, out2, err2, _, _) = run_pre_merge_script(
        &fx,
        &["t2"],
        &[
            ("CARGO", &fake_cargo),
            ("TEST_GATE_NOW", "1700000060"),
            ("L2_VERIFY_INVENTORY_CRATE_A", "1"),
            ("GOODFETCH_T2_FAIL_FAST", "0"),
        ],
    );
    assert_eq!(
        code2, 0,
        "run 2 L2 resume failed:\nstdout:\n{out2}\nstderr:\n{err2}"
    );
    let run2_tests = std::fs::read_to_string(&tests_log).unwrap();
    assert!(
        run2_tests.contains("crate-a:t3 t4"),
        "run 2 must run ONLY remaining failed tests t3,t4 (skipping passed t1,t2): {run2_tests}"
    );
    assert!(
        !run2_tests.contains("t1") && !run2_tests.contains("t2"),
        "run 2 must not re-run already-passed tests t1,t2: {run2_tests}"
    );
    assert!(
        err2.contains("warning[adr-0064-resume-fail-to-pass]")
            || out2.contains("warning[adr-0064-resume-fail-to-pass]"),
        "expected ADR 0064 FAIL->PASS warning:\nstdout:\n{out2}\nstderr:\n{err2}"
    );

    let audit_text = std::fs::read_to_string(fx.records.join("resume-audit.tsv")).unwrap();
    assert!(
        audit_text.contains("crate-a::unit t3") && audit_text.contains("crate-a::unit t4"),
        "signed resume-audit.tsv must list both FAIL->PASS tests:\n{audit_text}"
    );
    let subblocks_tsv =
        std::fs::read_to_string(fx.records.join("subblocks.tsv")).unwrap_or_default();
    assert!(
        !subblocks_tsv.contains("nextest:crate-a"),
        "FAIL->PASS crate-a must NOT be promoted into subblocks.tsv:\n{subblocks_tsv}"
    );
    assert_l2_results_scan_and_verify(&fx);
}

#[test]
fn l2_nextest_resume_after_partial_run_promotes_to_l1_and_bypasses_on_no_resume_or_edit() {
    let (fx, tests_log) = setup_l2_workspace();
    let fake_cargo = stand_in_cargo_env(&fx.stand_in_bin);

    // Run 1: partial run (simulating interruption where only t1,t2 completed and passed before non-zero exit).
    let (code1, out1, err1, _, _) = run_pre_merge_script(
        &fx,
        &["t2"],
        &[
            ("CARGO", &fake_cargo),
            ("TEST_GATE_NOW", "1700000000"),
            ("L2_EMIT_ONLY_TESTS", "t1,t2"),
            ("L2_FORCE_EXIT", "100"),
            ("GOODFETCH_T2_FAIL_FAST", "0"),
        ],
    );
    assert_ne!(
        code1, 0,
        "partial run 1 must exit non-zero:\nstdout:\n{out1}\nstderr:\n{err1}"
    );

    // Run 2 with `--no-resume`: bypasses L2 journal and runs all 4 tests fresh (simulated fail so journal stays partial).
    std::fs::write(&tests_log, "").unwrap();
    let (code_no_resume, _, _, _, _) = run_pre_merge_script(
        &fx,
        &["--no-resume", "t2"],
        &[
            ("CARGO", &fake_cargo),
            ("TEST_GATE_NOW", "1700000030"),
            ("L2_FAIL_TESTS", "t4"),
            ("GOODFETCH_T2_FAIL_FAST", "0"),
        ],
    );
    assert_ne!(code_no_resume, 0);
    let no_resume_tests = std::fs::read_to_string(&tests_log).unwrap();
    assert!(
        no_resume_tests.contains("crate-a:t1 t2 t3 t4"),
        "--no-resume must bypass L2 journal and execute all 4 tests fresh: {no_resume_tests}"
    );

    // Run 3 (normal resume on same commit): resumes ONLY unrun {t3, t4}, passes cleanly with ZERO FAIL->PASS -> promotes to L1!
    std::fs::write(&tests_log, "").unwrap();
    let (code3, out3, err3, _, _) = run_pre_merge_script(
        &fx,
        &["t2"],
        &[
            ("CARGO", &fake_cargo),
            ("TEST_GATE_NOW", "1700000060"),
            ("L2_VERIFY_INVENTORY_CRATE_A", "1"),
            ("GOODFETCH_T2_FAIL_FAST", "0"),
        ],
    );
    assert_eq!(
        code3, 0,
        "clean partial L2 resume failed:\nstdout:\n{out3}\nstderr:\n{err3}"
    );
    let run3_tests = std::fs::read_to_string(&tests_log).unwrap();
    assert!(
        run3_tests.contains("crate-a:t3 t4")
            && !run3_tests.contains("t1")
            && !run3_tests.contains("t2"),
        "run 3 must execute ONLY unrun tests t3,t4: {run3_tests}"
    );
    assert!(
        !fx.records.join("resume-audit.tsv").exists(),
        "clean partial resume (no FAIL->PASS) must not write resume-audit.tsv"
    );
    let subblocks_tsv =
        std::fs::read_to_string(fx.records.join("subblocks.tsv")).unwrap_or_default();
    assert!(
        subblocks_tsv.contains("nextest:crate-a"),
        "clean partial L2 resume (0 FAIL->PASS) must promote crate-a into subblocks.tsv:\n{subblocks_tsv}"
    );

    // Run 4 on a sibling commit editing crate-a: content_key changes -> invalidates both L1 & L2 and runs all 4 tests fresh.
    let _head2 = checkout_sibling_modifying_crate_a(
        &fx,
        "branch-l2-edit",
        b"pub fn ok() -> bool { 99 == 99 }\n",
    );
    std::fs::write(&tests_log, "").unwrap();
    let (code4, out4, err4, _, _) = run_pre_merge_script(
        &fx,
        &["t2"],
        &[
            ("CARGO", &fake_cargo),
            ("TEST_GATE_NOW", "1700000120"),
            ("GOODFETCH_T2_FAIL_FAST", "0"),
        ],
    );
    assert_eq!(
        code4, 0,
        "edited crate-a fresh run failed:\nstdout:\n{out4}\nstderr:\n{err4}"
    );
    let run4_tests = std::fs::read_to_string(&tests_log).unwrap();
    assert!(
        run4_tests.contains("crate-a:t1 t2 t3 t4"),
        "code edit changing content_key must invalidate journal and run all 4 tests fresh: {run4_tests}"
    );
}

#[test]
fn t2_isolated_new_failures_up_to_two_trigger_1x_retry_pass_logs_flaky_candidate_and_blocks_l1() {
    let (fx, tests_log) = setup_l2_workspace();
    let fake_cargo = stand_in_cargo_env(&fx.stand_in_bin);
    let fail_once_state = posix_path(&fx.records.parent().unwrap().join("fail-once-state.txt"));

    // Single `t2` run: attempt 1 fails on 2 isolated new failures (t3, t4);
    // targeted 1x retry runs ONLY t3 & t4 and passes them.
    let (code, out, err, _, _) = run_pre_merge_script(
        &fx,
        &["t2"],
        &[
            ("CARGO", &fake_cargo),
            ("TEST_GATE_NOW", "1700000000"),
            ("L2_FAIL_ONCE_TESTS", "t3,t4"),
            ("L2_FAIL_ONCE_STATE_FILE", &fail_once_state),
            ("L2_VERIFY_INVENTORY_CRATE_A", "1"),
            ("GOODFETCH_T2_FAIL_FAST", "0"),
        ],
    );
    assert_eq!(
        code, 0,
        "isolated 1x retry passing on attempt 2 must pass t2-suite:\nstdout:\n{out}\nstderr:\n{err}"
    );
    let log_lines: Vec<String> = std::fs::read_to_string(&tests_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        log_lines,
        vec!["crate-a:t1 t2 t3 t4", "crate-a:t3 t4"],
        "expected attempt 1 (all 4) then exactly one targeted retry of ONLY t3 & t4: {log_lines:?}"
    );
    assert!(
        err.contains("isolated new-failure (2 test(s)) in nextest:crate-a")
            && err.contains("crate-a::unit t3")
            && err.contains("crate-a::unit t4")
            && err.contains("1x targeted retry PASSED for nextest:crate-a"),
        "expected clear stderr diagnostics naming retried tests and flaky-candidate pass:\n{err}"
    );

    // Both raw attempt XMLs must be preserved in `<ev_dir>/raw-attempts/`.
    let ev_root = fx.workspace.path().join("target/gate-evidence");
    let retried_dir = std::fs::read_dir(&ev_root)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.contains("retried-nextest-crate-a"))
        })
        .expect("expected merged retried-nextest-crate-a evidence dir");
    assert!(
        retried_dir
            .join("raw-attempts/nextest-attempt-1.xml")
            .is_file()
            && retried_dir
                .join("raw-attempts/nextest-attempt-2.xml")
                .is_file(),
        "expected BOTH raw attempt XMLs in {}",
        retried_dir.display()
    );

    // Signed resume-audit.tsv must record both FAIL -> PASS transitions.
    let audit_text = std::fs::read_to_string(fx.records.join("resume-audit.tsv")).unwrap();
    assert!(
        audit_text.contains("crate-a::unit t3") && audit_text.contains("crate-a::unit t4"),
        "signed resume-audit.tsv must list both retried FAIL->PASS tests:\n{audit_text}"
    );

    // L1 cross-commit cache promotion must be blocked for retried crate-a, while clean siblings cache.
    let subblocks_tsv =
        std::fs::read_to_string(fx.records.join("subblocks.tsv")).unwrap_or_default();
    assert!(
        !subblocks_tsv.contains("nextest:crate-a"),
        "retried crate-a must NOT be promoted into subblocks.tsv:\n{subblocks_tsv}"
    );
    assert!(
        subblocks_tsv.contains("nextest:crate-b") && subblocks_tsv.contains("nextest:crate-c"),
        "clean sibling crates must still promote into subblocks.tsv:\n{subblocks_tsv}"
    );

    assert_l2_results_scan_and_verify(&fx);
}

#[test]
fn t2_three_new_failures_never_retry_and_fail_immediately() {
    let (fx, tests_log) = setup_l2_workspace();
    let fake_cargo = stand_in_cargo_env(&fx.stand_in_bin);
    let fail_once_state = posix_path(&fx.records.parent().unwrap().join("fail-once-three.txt"));

    // 3 new failures (t2, t3, t4) exceed the <= 2 cap -> MUST fail immediately with 0 retries.
    let (code, out, err, _, _) = run_pre_merge_script(
        &fx,
        &["t2"],
        &[
            ("CARGO", &fake_cargo),
            ("TEST_GATE_NOW", "1700000000"),
            ("L2_FAIL_ONCE_TESTS", "t2,t3,t4"),
            ("L2_FAIL_ONCE_STATE_FILE", &fail_once_state),
            ("GOODFETCH_T2_FAIL_FAST", "0"),
        ],
    );
    assert_ne!(
        code, 0,
        "3 new failures must fail immediately without retry:\nstdout:\n{out}\nstderr:\n{err}"
    );
    let log_lines: Vec<String> = std::fs::read_to_string(&tests_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        log_lines,
        vec!["crate-a:t1 t2 t3 t4"],
        "3 new failures must execute attempt 1 only (zero retries): {log_lines:?}"
    );
    assert!(
        !fx.records.join("resume-audit.tsv").exists(),
        "non-retried failure must not write resume-audit.tsv"
    );
}

#[test]
fn t2_persistent_single_failure_retries_at_most_once_and_fails_immediately() {
    let (fx, tests_log) = setup_l2_workspace();
    let fake_cargo = stand_in_cargo_env(&fx.stand_in_bin);

    // 1 persistent failure (t3) fails on attempt 1 AND attempt 2 -> at most 1x retry, then fail.
    let (code, out, err, _, _) = run_pre_merge_script(
        &fx,
        &["t2"],
        &[
            ("CARGO", &fake_cargo),
            ("TEST_GATE_NOW", "1700000000"),
            ("L2_FAIL_TESTS", "t3"),
            ("GOODFETCH_T2_FAIL_FAST", "0"),
        ],
    );
    assert_ne!(
        code, 0,
        "persistent failure staying red on attempt 2 must fail:\nstdout:\n{out}\nstderr:\n{err}"
    );
    let log_lines: Vec<String> = std::fs::read_to_string(&tests_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        log_lines,
        vec!["crate-a:t1 t2 t3 t4", "crate-a:t3"],
        "persistent failure must execute attempt 1 + at most 1x retry of ONLY t3: {log_lines:?}"
    );
    assert!(
        err.contains("isolated new-failure (1 test(s)) in nextest:crate-a [crate-a::unit t3]")
            && err.contains("1x targeted retry FAILED (stayed red) for nextest:crate-a"),
        "expected stderr diagnostic for 1x retry staying red:\n{err}"
    );
    assert!(
        !fx.records.join("resume-audit.tsv").exists(),
        "persistent red retry (FAIL -> FAIL) must not write resume-audit.tsv"
    );
}

struct T3HarnessFixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    records: PathBuf,
    timings: PathBuf,
    just_log: PathBuf,
    nextest_log: PathBuf,
    stand_in_dir: PathBuf,
    stand_in_just: PathBuf,
    stand_in_xtask: PathBuf,
    stand_in_nextest: PathBuf,
}

const T3_STAND_IN_XTASK: &str = r#"#!/usr/bin/env bash
set -euo pipefail
case "${1:-}" in
  quarantine)
    if [[ ${2:-} == exclude ]]; then
      if [[ -n ${TEST_QUARANTINE_JSON:-} ]]; then
        printf '%s\n' "$TEST_QUARANTINE_JSON"
      else
        printf '{"nextest":[],"vitest":[],"playwright":[],"pytest":[]}\n'
      fi
    fi
    ;;
  journeys)
    if [[ ${2:-} == listings ]]; then
      out_dir=""
      shift 2
      while [[ $# -gt 0 ]]; do
        case "$1" in
          --out) out_dir=$2; shift 2 ;;
          *) shift ;;
        esac
      done
      if [[ -n $out_dir && ${TEST_SKIP_LISTING_WRITES:-0} != 1 ]]; then
        mkdir -p "$out_dir"
        printf '{}\n' >"$out_dir/nextest.json"
        printf '[]\n' >"$out_dir/vitest.json"
        printf '{"tests":[]}\n' >"$out_dir/pytest.json"
      fi
    fi
    ;;
  gate)
    case "${2:-}" in
      host-check) printf 'cores=4\nmemory_high_gb=8\n' ;;
      phase-checkpoint)
        case "${3:-}" in
          check) printf 'hit=false\n' ;;
          record) printf 'recorded=true\n' ;;
        esac
        ;;
      t3)
        case "${3:-}" in
          phase-plan)
            if [[ -n ${TEST_NEXTEST_PHASE_PLAN_OUT:-} && " $* " == *" --phase nextest-t3 "* ]]; then
              printf '%b\n' "$TEST_NEXTEST_PHASE_PLAN_OUT"
            else
              printf 'action=run\nreason=fresh\nmissing_crates=\nresume_exclude_expr=\n'
            fi
            ;;
          phase-record)
            if [[ -n ${TEST_XTASK_PHASE_RECORD_LOG:-} ]]; then
              printf '%s\n' "$*" >>"$TEST_XTASK_PHASE_RECORD_LOG"
            fi
            printf 'recorded=true\n'
            ;;
          verify-journeys | verify-conformance)
            if [[ -n ${TEST_XTASK_VERIFY_LOG:-} ]]; then
              printf '%s\n' "$*" >>"$TEST_XTASK_VERIFY_LOG"
            fi
            ;;
        esac
        ;;
    esac
    ;;
  docs-samples)
    if [[ ${2:-} == check && ${TEST_FAIL_DOCS_SAMPLES_CHECK:-0} == 1 ]]; then
      echo "simulated docs-samples check failure" >&2
      exit 1
    fi
    ;;
  test-tiers)
    if [[ ${2:-} == --print-filter && ${3:-} == container ]]; then
      printf 'none()\n'
    elif [[ ${2:-} == --print-filter && ${3:-} == proptest ]]; then
      if [[ ${TEST_FAIL_PROPTEST_FILTER:-0} == 1 ]]; then
        echo "simulated proptest filter failure" >&2
        exit 2
      fi
      printf 'package(=fake-crate) & test(/^prop_/)\n'
    fi
    ;;
esac
"#;

fn write_t3_stand_ins(
    stand_in_dir: &Path,
    just_log: &Path,
    nextest_log: &Path,
) -> (PathBuf, PathBuf, PathBuf) {
    let stand_in_xtask = stand_in_dir.join("xtask");
    std::fs::write(&stand_in_xtask, T3_STAND_IN_XTASK).unwrap();
    make_executable(&stand_in_xtask);

    let stand_in_just = stand_in_dir.join("just");
    std::fs::write(
        &stand_in_just,
        format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
while [[ ${{1:-}} == *=* ]]; do shift; done
printf '%s\tsuite=%s\tmcp_full=%s\tquarantine_file=%s\n' "$*" "${{GOODFETCH_TEST_SUITE:-}}" "${{GOODFETCH_MCP_MATRIX_FULL:-}}" "${{GOODFETCH_TEST_QUARANTINE_FILE:-}}" >> '{just_log}'
case "${{1:-}}" in
  _test-nextest-prepare)
    meta_dir="$3"
    mkdir -p "$meta_dir"
    printf '{{}}\n' > "$meta_dir/binaries-metadata.json"
    printf '{{}}\n' > "$meta_dir/cargo-metadata.json"
    printf 't3\n' > "$meta_dir/profile.txt"
    printf 'test\n' > "$meta_dir/cargo-profile.txt"
    ;;
  _test-tools)
    mkdir -p target
    printf '{{}}\n' > target/test-tools.json
    ;;
  docs-site-build)
    if [[ ${{TEST_FAIL_DOCS_SITE_BUILD:-0}} == 1 ]]; then
      echo "simulated docs-site-build failure" >&2
      exit 1
    fi
    ;;
esac
if [[ ${{TEST_MUTATE_CGROUP_ON_TS_PYTHON:-0}} == 1 && -n ${{GOODFETCH_GATE_CGROUP_DIR:-}} && " $* " == *" --vitest-only "* ]]; then
  printf 'usage_usec 270000\nuser_usec 200000\nsystem_usec 70000\nnr_throttled 1\nthrottled_usec 500\n' > "$GOODFETCH_GATE_CGROUP_DIR/cpu.stat"
  printf 'anon 62914560\nfile 83886080\nkernel 4096\n' > "$GOODFETCH_GATE_CGROUP_DIR/memory.stat"
  printf 'some avg10=0.00 avg60=0.00 avg300=0.00 total=620\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=12\n' > "$GOODFETCH_GATE_CGROUP_DIR/memory.pressure"
  printf 'some avg10=0.00 avg60=0.00 avg300=0.00 total=1250\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=34\n' > "$GOODFETCH_GATE_CGROUP_DIR/io.pressure"
fi
"#,
            just_log = just_log.display()
        ),
    )
    .unwrap();
    make_executable(&stand_in_just);

    let stand_in_nextest = stand_in_dir.join("cargo-nextest");
    std::fs::write(
        &stand_in_nextest,
        format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
prof=""
filter=""
skips=()
in_skips=false
while [[ $# -gt 0 ]]; do
  if $in_skips; then
    skips+=("$1")
    shift
    continue
  fi
  case "$1" in
    -P | --profile) prof="$2"; shift 2 ;;
    -E) filter="$2"; shift 2 ;;
    --) in_skips=true; skips+=("--"); shift ;;
    *) shift ;;
  esac
done
printf 'profile=%s\tfilter=%s\tsuite=%s\tmcp_full=%s\tskips=%s\n' \
  "$prof" "$filter" "${{GOODFETCH_TEST_SUITE:-}}" "${{GOODFETCH_MCP_MATRIX_FULL:-}}" "${{skips[*]:-}}" >> '{nextest_log}'
if [[ $prof == t3 && $filter != binary_id\(goodfetch-foxhound::it\)* && $filter != *prop_* ]]; then
  mkdir -p target/nextest/t3
  printf '<testsuites tests="1"/>\n' > target/nextest/t3/junit.xml
  if [[ ${{TEST_HANG_NEXTEST_T3:-0}} == 1 ]]; then
    sleep 10
  fi
fi
"#,
            nextest_log = nextest_log.display()
        ),
    )
    .unwrap();
    make_executable(&stand_in_nextest);

    (stand_in_just, stand_in_xtask, stand_in_nextest)
}

fn setup_t3_harness_fixture() -> T3HarnessFixture {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let dir = tempfile::tempdir().unwrap();
    let root = {
        let canonical =
            std::fs::canonicalize(dir.path()).unwrap_or_else(|_| dir.path().to_path_buf());
        #[cfg(windows)]
        let canonical = canonical
            .to_str()
            .and_then(|s| s.strip_prefix(r"\\?\"))
            .map(PathBuf::from)
            .unwrap_or(canonical);
        canonical
    };
    let records = root.join("records");
    let timings = root.join("timings.jsonl");
    let just_log = root.join("just-calls.log");
    let nextest_log = root.join("nextest-calls.log");
    let stand_in_dir = root.join("stand-in");
    std::fs::create_dir_all(root.join("ci/test-health")).unwrap();
    std::fs::create_dir_all(&records).unwrap();
    std::fs::create_dir_all(&stand_in_dir).unwrap();

    // Symlink the real `ci/` orchestration scripts so `ci/t3-run.sh` runs verbatim
    // with `root` pointing to this temp git workspace.
    for script in [
        "t3-run.sh",
        "gate-host.sh",
        "gate-records.sh",
        "gate-variables.sh",
        "output-value.sh",
        "t3-debt.sh",
        "nextest-skips.sh",
        "os-services.sh",
    ] {
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            repo_root.join("ci").join(script),
            root.join("ci").join(script),
        )
        .unwrap();
        #[cfg(not(unix))]
        std::fs::copy(
            repo_root.join("ci").join(script),
            root.join("ci").join(script),
        )
        .unwrap();
    }

    let fuzz_sh = root.join("ci/fuzz-nightly.sh");
    std::fs::write(&fuzz_sh, "#!/usr/bin/env bash\nexit 0\n").unwrap();
    let constrained_sh = root.join("ci/test-health/constrained.sh");
    std::fs::write(&constrained_sh, "#!/usr/bin/env bash\nexit 0\n").unwrap();
    make_executable(&fuzz_sh);
    make_executable(&constrained_sh);

    let (stand_in_just, stand_in_xtask, stand_in_nextest) =
        write_t3_stand_ins(&stand_in_dir, &just_log, &nextest_log);
    for tool in ["valgrind", "gungraun-runner"] {
        let tool_path = stand_in_dir.join(tool);
        std::fs::write(&tool_path, "#!/usr/bin/env bash\nexit 0\n").unwrap();
        make_executable(&tool_path);
    }

    for args in [
        &["init", "--quiet"][..],
        &["config", "user.email", "test@example.com"],
        &["config", "user.name", "Test User"],
        &[
            "commit",
            "--quiet",
            "--allow-empty",
            "--no-verify",
            "-m",
            "base",
        ],
        &[
            "commit",
            "--quiet",
            "--allow-empty",
            "--no-verify",
            "-m",
            "head",
        ],
    ] {
        let status = Command::new("git")
            .current_dir(&root)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }
    std::fs::write(root.join(".git/info/exclude"), "/ci\n/target\n").unwrap();

    T3HarnessFixture {
        _dir: dir,
        root,
        records,
        timings,
        just_log,
        nextest_log,
        stand_in_dir,
        stand_in_just,
        stand_in_xtask,
        stand_in_nextest,
    }
}

fn run_real_t3_script(fx: &T3HarnessFixture, extra_env: &[(&str, &str)]) -> std::process::Output {
    let _ = std::fs::remove_file(&fx.timings);
    let _ = std::fs::remove_file(&fx.just_log);
    let _ = std::fs::remove_file(&fx.nextest_log);
    let mut cmd = Command::new(bash_executable());
    for key in ["CARGO_TARGET_DIR", "GATE_CGROUP_ROOT", "GATE_PROC_CGROUP"] {
        cmd.env_remove(key);
    }
    for (key, _) in std::env::vars() {
        if key.starts_with("GOODFETCH_") || key.starts_with("NEXTEST_") || key.starts_with("INSTA_")
        {
            cmd.env_remove(&key);
        }
    }
    cmd.current_dir(&fx.root)
        .args([
            "ci/t3-run.sh",
            "--mode",
            "quiet-window",
            "--serial",
            "--allow-non-main",
            "--allow-partial",
            "--no-resume",
            "--stress-base",
            "HEAD~1",
            "--records",
        ])
        .arg(&fx.records)
        .env("GOODFETCH_GATE_MIN_FREE_GB", "0")
        .env("GOODFETCH_T3_TIMINGS_FILE", &fx.timings)
        .env("GOODFETCH_XTASK_BIN", &fx.stand_in_xtask)
        .env("JUST", &fx.stand_in_just)
        .env("GOODFETCH_REAL_CARGO_NEXTEST", &fx.stand_in_nextest)
        .env("GOODFETCH_T3_AUTO_TRIAGE", "0")
        .env("GOODFETCH_LAZYFS", "");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output().unwrap()
}

fn parse_timings_jsonl(path: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid JSONL line"))
        .collect()
}

#[test]
fn t3_run_writes_timings_jsonl_summary_table_and_preserves_junit_on_exit_trap() {
    let fx = setup_t3_harness_fixture();

    // 1. Happy path through the real `ci/t3-run.sh`: verifies summary table,
    // timings JSONL schema, `GOODFETCH_TEST_SUITE=pre-merge` + `GOODFETCH_MCP_MATRIX_FULL=1`,
    // `docs-site-build` before concurrent vitest/playwright/pytest, and proptest filter.
    let out = run_real_t3_script(&fx, &[]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "real ci/t3-run.sh failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("=== T3 Phase Summary (quiet-window @") && stdout.contains("TOTAL"),
        "{stdout}"
    );

    let rows = parse_timings_jsonl(&fx.timings);
    assert_eq!(
        rows.len(),
        17,
        "expected 2 startup entries (_test-nextest-prepare, _test-tools) + 15 quiet-window phases"
    );
    assert_eq!(rows[0]["phase"], "_test-nextest-prepare");
    assert_eq!(rows[1]["phase"], "_test-tools");
    let commit = rows[0]["commit"].as_str().expect("commit string");
    for row in &rows {
        for key in [
            "phase",
            "commit",
            "start_utc",
            "end_utc",
            "duration_s",
            "exit_code",
            "reused",
            "log_file",
            "cgroup",
            "memory_stat",
        ] {
            assert!(row.get(key).is_some(), "missing {key} in {row}");
        }
        assert_eq!(row["exit_code"], 0, "unexpected failure in {row}");
        let phase = row["phase"].as_str().expect("phase string");
        let expected_log = fx
            .records
            .join("t3-logs")
            .join(commit)
            .join(format!("{phase}.log"));
        assert_eq!(
            row["log_file"].as_str().map(|s| s.replace('\\', "/")),
            Some(posix_path(&expected_log)),
            "unexpected log_file for {phase}"
        );
        assert!(
            expected_log.is_file(),
            "missing per-phase log file {}",
            expected_log.display()
        );
    }

    let snapshotted = fx.root.join("target/t3-junit/nextest-t3/nextest-t3.xml");
    assert!(snapshotted.is_file(), "missing {}", snapshotted.display());

    let just_calls = std::fs::read_to_string(&fx.just_log).unwrap();
    let docs_pos = just_calls
        .find("docs-site-build\t")
        .expect("docs-site-build must run");
    for flag in ["--vitest-only", "--playwright-only", "--pytest-only"] {
        let pos = just_calls
            .find(flag)
            .unwrap_or_else(|| panic!("missing {flag} in:\n{just_calls}"));
        assert!(docs_pos < pos, "docs-site-build must precede {flag}");
    }

    let nextest_calls = std::fs::read_to_string(&fx.nextest_log).unwrap();
    assert!(
        nextest_calls.contains("suite=pre-merge\tmcp_full=1")
            && nextest_calls.contains("filter=package(=fake-crate) & test(/^prop_/)"),
        "expected pre-merge suite, MCP full matrix, and proptest filter:\n{nextest_calls}"
    );

    // 2. Failing `xtask test-tiers --print-filter proptest` must fail `swarm-dst-proptest`.
    let fail_pt = run_real_t3_script(&fx, &[("TEST_FAIL_PROPTEST_FILTER", "1")]);
    let fail_pt_err = String::from_utf8_lossy(&fail_pt.stderr);
    assert!(!fail_pt.status.success());
    assert!(
        fail_pt_err.contains("xtask test-tiers --print-filter proptest failed")
            && fail_pt_err.contains("swarm-dst-proptest:"),
        "stderr:\n{fail_pt_err}"
    );

    // 3. Timed-out `nextest-t3` is killed (exit 124) and JUnit XML is preserved.
    let timeout_out = run_real_t3_script(
        &fx,
        &[
            ("TEST_HANG_NEXTEST_T3", "1"),
            ("GOODFETCH_T3_TIMEOUT_NEXTEST_T3_S", "1"),
        ],
    );
    assert!(!timeout_out.status.success());
    let timeout_rows = parse_timings_jsonl(&fx.timings);
    let nextest_row = timeout_rows
        .iter()
        .find(|row| row["phase"] == "nextest-t3")
        .expect("nextest-t3 row");
    assert_eq!(nextest_row["exit_code"], 124, "got {nextest_row}");
    assert!(snapshotted.is_file(), "JUnit XML must be preserved");
}

/// Proof #2 (`N-02` + `N-18`): `run_prebuilt_nextest` feeds `ci/nextest-skips.sh`
/// into `cargo-nextest` AND `ci/t3-run.sh` exports `GOODFETCH_TEST_QUARANTINE_FILE`
/// so `ts-python` / `_test-unreferenced-snapshots` see active quarantines.
#[test]
fn t3_n02_n18_wires_quarantine_skips_into_prebuilt_nextest_and_exports_file() {
    let fx = setup_t3_harness_fixture();
    let q_json = r#"{"nextest":["--","--skip","quarantined::demo_case"],"vitest":[],"playwright":[],"pytest":[]}"#;
    let out = run_real_t3_script(&fx, &[("TEST_QUARANTINE_JSON", q_json)]);
    assert!(
        out.status.success(),
        "real ci/t3-run.sh with quarantine JSON failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let nextest_calls = std::fs::read_to_string(&fx.nextest_log).unwrap();
    assert!(
        nextest_calls.contains("skips=-- --skip quarantined::demo_case"),
        "expected nextest-skips.sh args forwarded to prebuilt nextest:\n{nextest_calls}"
    );
    let just_calls = std::fs::read_to_string(&fx.just_log).unwrap();
    let expected_q_path = fx
        .root
        .join("target/t3-nextest-metadata/quarantine-exclusions.json");
    let expected_q_posix = posix_path(&expected_q_path);
    let expected_q_suffix = format!(
        "/{}/target/t3-nextest-metadata/quarantine-exclusions.json",
        fx.root
            .file_name()
            .and_then(|n| n.to_str())
            .expect("temp root basename")
    );
    assert!(
        just_calls.lines().any(|line| {
            line.split('\t').any(|field| {
                field.strip_prefix("quarantine_file=").is_some_and(|val| {
                    let norm = val.replace('\\', "/");
                    norm == expected_q_posix || norm.ends_with(&expected_q_suffix)
                })
            })
        }),
        "expected GOODFETCH_TEST_QUARANTINE_FILE exported to ts-python:\n{just_calls}"
    );
    let written = std::fs::read_to_string(&expected_q_path).unwrap();
    assert!(
        written.contains("quarantined::demo_case"),
        "quarantine file must contain exclusions JSON:\n{written}"
    );
}

fn write_fake_cgroup_fixtures(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let cg_dir = root.join("fake-cgroup");
    std::fs::create_dir_all(&cg_dir).unwrap();
    std::fs::write(
        cg_dir.join("cpu.stat"),
        "usage_usec 120000\nuser_usec 90000\nsystem_usec 30000\nnr_throttled 1\nthrottled_usec 500\n",
    )
    .unwrap();
    std::fs::write(
        cg_dir.join("memory.stat"),
        "anon 52428800\nfile 104857600\nkernel 4096\n",
    )
    .unwrap();
    std::fs::write(cg_dir.join("memory.current"), "157286400\n").unwrap();
    std::fs::write(cg_dir.join("memory.peak"), "209715200\n").unwrap();
    std::fs::write(
        cg_dir.join("memory.pressure"),
        "some avg10=0.00 avg60=0.00 avg300=0.00 total=420\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=12\n",
    )
    .unwrap();
    std::fs::write(
        cg_dir.join("io.pressure"),
        "some avg10=0.00 avg60=0.00 avg300=0.00 total=900\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=34\n",
    )
    .unwrap();

    let cg_root_32 = root.join("fake-cgroup-root-32");
    std::fs::create_dir_all(&cg_root_32).unwrap();
    std::fs::write(cg_root_32.join("cpuset.cpus.effective"), "0-31\n").unwrap();
    let proc_cg_32 = root.join("fake-proc-cgroup-32");
    std::fs::write(&proc_cg_32, "0::/\n").unwrap();
    (cg_dir, cg_root_32, proc_cg_32)
}

fn run_and_find_ts_python(fx: &T3HarnessFixture, extra_env: &[(&str, &str)]) -> serde_json::Value {
    let out = run_real_t3_script(fx, extra_env);
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    parse_timings_jsonl(&fx.timings)
        .into_iter()
        .find(|row| row["phase"] == "ts-python")
        .expect("ts-python row")
}

#[test]
fn t3_run_logs_cgroup_and_memory_stat_telemetry_and_proportional_ts_python_workers() {
    let fx = setup_t3_harness_fixture();
    let (cg_dir, cg_root_32, proc_cg_32) = write_fake_cgroup_fixtures(&fx.root);
    let cg_dir_str = cg_dir.to_string_lossy().into_owned();
    let cg_root_32_str = cg_root_32.to_string_lossy().into_owned();
    let proc_cg_32_str = proc_cg_32.to_string_lossy().into_owned();

    let ts_row = run_and_find_ts_python(
        &fx,
        &[
            ("GOODFETCH_GATE_CGROUP_DIR", &cg_dir_str),
            ("GATE_CGROUP_ROOT", &cg_root_32_str),
            ("GATE_PROC_CGROUP", &proc_cg_32_str),
            ("GOODFETCH_T3_CORES", "32"),
            ("TEST_MUTATE_CGROUP_ON_TS_PYTHON", "1"),
        ],
    );
    assert_eq!(ts_row["cgroup"]["memory_peak_bytes"], 209_715_200);
    assert_eq!(ts_row["cgroup"]["cpu_usage_delta_usec"], 150_000);
    assert_eq!(ts_row["cgroup"]["memory_pressure_some_delta_usec"], 200);
    assert_eq!(ts_row["cgroup"]["io_pressure_some_delta_usec"], 350);
    assert_eq!(ts_row["memory_stat"]["before"]["anon_bytes"], 52_428_800);
    assert_eq!(ts_row["memory_stat"]["after"]["anon_bytes"], 62_914_560);
    assert_eq!(ts_row["memory_stat"]["before"]["file_bytes"], 104_857_600);
    assert_eq!(ts_row["memory_stat"]["after"]["file_bytes"], 83_886_080);
    assert_eq!(ts_row["memory_stat"]["anon_delta_bytes"], 10_485_760);
    assert_eq!(ts_row["memory_stat"]["file_delta_bytes"], -20_971_520);
    let ts_log = std::fs::read_to_string(ts_row["log_file"].as_str().unwrap()).unwrap();
    assert!(
        ts_log.contains("vitest=5 playwright=20 pytest=7 (cores=32)"),
        "expected 20/5/7 split at C=32, got:\n{ts_log}"
    );

    // 24-core Lane T split -> 15/4/5 (pw=15, vt=4, py=5).
    let ts_24 = run_and_find_ts_python(
        &fx,
        &[
            ("GOODFETCH_GATE_CGROUP_DIR", ""),
            ("GATE_CGROUP_ROOT", &cg_root_32_str),
            ("GATE_PROC_CGROUP", &proc_cg_32_str),
            ("GOODFETCH_T3_CORES", "24"),
        ],
    );
    let ts_24_log = std::fs::read_to_string(ts_24["log_file"].as_str().unwrap()).unwrap();
    assert!(
        ts_24_log.contains("vitest=4 playwright=15 pytest=5 (cores=24)"),
        "expected 15/4/5 split at C=24, got:\n{ts_24_log}"
    );

    // Small core count C=5 -> floor >= 1 each, sum <= C (pw=3, vt=1, py=1).
    let ts_small = run_and_find_ts_python(
        &fx,
        &[
            ("GOODFETCH_GATE_CGROUP_DIR", ""),
            ("GATE_CGROUP_ROOT", &cg_root_32_str),
            ("GATE_PROC_CGROUP", &proc_cg_32_str),
            ("GOODFETCH_T3_CORES", "5"),
        ],
    );
    assert!(ts_small["cgroup"].is_null());
    assert!(ts_small["memory_stat"].is_null());
    let ts_small_log = std::fs::read_to_string(ts_small["log_file"].as_str().unwrap()).unwrap();
    assert!(
        ts_small_log.contains("vitest=1 playwright=3 pytest=1 (cores=5)"),
        "expected 3/1/1 split at C=5, got:\n{ts_small_log}"
    );

    // Explicit GOODFETCH_GATE_RUNTIME_GRANT_* overrides are preserved.
    let ts_override = run_and_find_ts_python(
        &fx,
        &[
            ("GATE_CGROUP_ROOT", &cg_root_32_str),
            ("GATE_PROC_CGROUP", &proc_cg_32_str),
            ("GOODFETCH_T3_CORES", "32"),
            ("GOODFETCH_GATE_RUNTIME_GRANT_PLAYWRIGHT_WORKERS", "12"),
        ],
    );
    let ts_override_log =
        std::fs::read_to_string(ts_override["log_file"].as_str().unwrap()).unwrap();
    assert!(
        ts_override_log.contains("vitest=5 playwright=12 pytest=7 (cores=32)"),
        "expected playwright override=12, got:\n{ts_override_log}"
    );

    // Caller overrides are also preserved when started inside an existing gate cgroup.
    let ts_in_cg = run_and_find_ts_python(
        &fx,
        &[
            ("GATE_CGROUP_ROOT", &cg_root_32_str),
            ("GATE_PROC_CGROUP", &proc_cg_32_str),
            ("GOODFETCH_GATE_IN_CGROUP", "1"),
            ("GOODFETCH_GATE_RUNTIME_LAUNCHER_ALLOCATED_CORES", "32"),
            ("GOODFETCH_GATE_RUNTIME_LAUNCHER_ALLOWED_CPUS", "0-31"),
            ("GOODFETCH_GATE_RUNTIME_LAUNCHER_MEMORY_HIGH_GB", "100"),
            ("GOODFETCH_GATE_RUNTIME_LAUNCHER_SLOT_JOB_BUDGET", "1"),
            ("GOODFETCH_GATE_RUNTIME_GRANT_PLAYWRIGHT_WORKERS", "12"),
        ],
    );
    let ts_in_cg_log = std::fs::read_to_string(ts_in_cg["log_file"].as_str().unwrap()).unwrap();
    assert!(
        ts_in_cg_log.contains("vitest=5 playwright=12 pytest=7 (cores=32)"),
        "expected playwright override=12 inside existing gate cgroup, got:\n{ts_in_cg_log}"
    );
}

fn assert_t3_runtime_timeout_headroom(base_path: &str) {
    let fx = setup_t3_harness_fixture();
    let timeout_bin_dir = fx.root.join("timeout-bin");
    std::fs::create_dir_all(&timeout_bin_dir).unwrap();
    let timeout_log = fx.root.join("timeout-calls.log");
    let stand_in_timeout = timeout_bin_dir.join("timeout");
    std::fs::write(
        &stand_in_timeout,
        format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >> '{timeout_log}'
while [[ $# -gt 0 ]]; do
  case "$1" in
    --signal=* | --kill-after=*) shift ;;
    *s) shift; break ;;
    *) break ;;
  esac
done
exec "$@"
"#,
            timeout_log = posix_path(&timeout_log)
        ),
    )
    .unwrap();
    make_executable(&stand_in_timeout);
    let timeout_path = prepend_path(&[&timeout_bin_dir, &fx.stand_in_dir], base_path);
    let timeout_path_str = timeout_path.to_string_lossy();
    let out = run_real_t3_script(&fx, &[("PATH", timeout_path_str.as_ref())]);
    assert!(
        out.status.success(),
        "real ci/t3-run.sh with stand-in timeout failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let timeout_calls = std::fs::read_to_string(&timeout_log).unwrap();
    assert!(
        timeout_calls
            .lines()
            .any(|line| line.contains("--kill-after=30s 6000s") && line.contains(" perf ")),
        "expected perf phase to invoke timeout with 6000s budget:\n{timeout_calls}"
    );
    assert!(
        timeout_calls.lines().any(
            |line| line.contains("--kill-after=360s 9000s") && line.contains("fuzz-nightly.sh")
        ),
        "expected fuzz-32 phase to invoke timeout with --kill-after=360s and 9000s budget:\n{timeout_calls}"
    );
    assert!(
        timeout_calls
            .lines()
            .any(|line| line.contains("--kill-after=30s 3600s") && line.contains(" stress ")),
        "expected heavy-stress phase to invoke timeout with 3600s budget (H1-B):\n{timeout_calls}"
    );
    assert!(
        timeout_calls
            .lines()
            .any(|line| line.contains("--kill-after=30s 300s") && line.contains("journeys check")),
        "expected journeys phase to be wrapped in t3_run_cmd (N-10):\n{timeout_calls}"
    );
    assert!(
        timeout_calls
            .lines()
            .any(|line| line.contains("--kill-after=30s 300s") && line.contains("mcp check")),
        "expected conformance phase to be wrapped in t3_run_cmd (N-10):\n{timeout_calls}"
    );
    assert!(
        timeout_calls
            .lines()
            .any(|line| line.contains("--kill-after=30s 900s") && line.contains("results scan")),
        "expected junit-scan phase to be wrapped in t3_run_cmd with 900s budget (N-10 / X-28):\n{timeout_calls}"
    );
}

fn setup_formal_simulation_fixture(
    repo_root: &Path,
) -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
    let sim_dir = tempfile::tempdir().unwrap();
    let sim_root = sim_dir.path();
    std::fs::create_dir_all(sim_root.join("crates/fake-crate/tests/it/simulation")).unwrap();
    std::fs::write(
        sim_root.join("crates/fake-crate/Cargo.toml"),
        "[package]\nname = \"fake-crate\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(sim_root.join(".config")).unwrap();
    std::fs::copy(
        repo_root.join(".config/nextest.toml"),
        sim_root.join(".config/nextest.toml"),
    )
    .unwrap();
    let formal_path = repo_root
        .join("ci/just/formal.just")
        .to_string_lossy()
        .replace('\\', "/");
    std::fs::write(
        sim_root.join("justfile"),
        format!(
            "test_profile := \"ci\"\n_just_xtask := \"\"\n_xtask := \"true\"\nimport '{formal_path}'\n",
        ),
    )
    .unwrap();
    let sim_bin = sim_root.join("bin");
    std::fs::create_dir_all(&sim_bin).unwrap();
    let fake_cargo = sim_bin.join("cargo");
    let manifest = sim_root
        .join("crates/fake-crate/Cargo.toml")
        .to_string_lossy()
        .replace('\\', "/");
    std::fs::write(
        &fake_cargo,
        format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
if [[ ${{1:-}} == metadata ]]; then
  printf '%s\n' '{{"packages":[{{"name":"fake-crate","manifest_path":"{manifest}"}}]}}'
elif [[ ${{1:-}} == nextest && ${{2:-}} == list ]]; then
  printf '%s\n' '{{}}'
fi
"#,
        ),
    )
    .unwrap();
    make_executable(&fake_cargo);

    let seeds_log = sim_root.join("seeds.log");
    let fake_nextest = sim_bin.join("cargo-nextest");
    let seeds_log_posix = seeds_log.to_string_lossy().replace('\\', "/");
    std::fs::write(
        &fake_nextest,
        format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "${{GOODFETCH_TEST_SEED:-}}" >> '{seeds_log_posix}'
"#,
        ),
    )
    .unwrap();
    make_executable(&fake_nextest);
    (sim_dir, sim_bin, fake_nextest, seeds_log)
}

fn assert_formal_simulation_worker_pool(repo_root: &Path, base_path: &str) {
    let (sim_dir, sim_bin, fake_nextest, seeds_log) = setup_formal_simulation_fixture(repo_root);
    let sim_root = sim_dir.path();
    let run_sim = |path: &std::ffi::OsStr| {
        Command::new("just")
            .current_dir(sim_root)
            .arg("simulation")
            .env("PATH", path)
            .env("GOODFETCH_REAL_CARGO_NEXTEST", &fake_nextest)
            .env("GOODFETCH_SIMULATION_JOBS", "4")
            .env_remove("GOODFETCH_SWARM_T3")
            .env_remove("GOODFETCH_TEST_QUARANTINE_FILE")
            .env_remove("CARGO_TARGET_DIR")
            .output()
            .unwrap()
    };
    let sim_path = prepend_path(&[&sim_bin], base_path);
    let sim_ok = run_sim(&sim_path);
    assert!(
        sim_ok.status.success(),
        "formal.just simulation failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&sim_ok.stdout),
        String::from_utf8_lossy(&sim_ok.stderr)
    );
    let mut ran_seeds: Vec<u32> = std::fs::read_to_string(&seeds_log)
        .unwrap()
        .lines()
        .map(|s| s.parse::<u32>().expect("numeric seed"))
        .collect();
    ran_seeds.sort_unstable();
    assert_eq!(
        ran_seeds,
        (1..=16).collect::<Vec<u32>>(),
        "every seed 1..=16 must execute exactly once"
    );
    assert!(
        !sim_root
            .join("target/simulation/nextest-metadata/queue")
            .exists()
            && !sim_root
                .join("target/simulation/nextest-metadata/rc")
                .exists(),
        "EXIT trap must clean up sim_queue_dir and sim_rc_dir"
    );

    // Simulate a 0-byte `$sim_rc_dir/3` (seed 4) and verify fail-closed reporting.
    let mv_bin = sim_root.join("mv-bin");
    std::fs::create_dir_all(&mv_bin).unwrap();
    let real_mv = Command::new(bash_executable())
        .args(["-c", "command -v mv"])
        .output()
        .unwrap();
    let real_mv_path = String::from_utf8(real_mv.stdout).unwrap().trim().to_owned();
    let fake_mv = mv_bin.join("mv");
    std::fs::write(
        &fake_mv,
        format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
last="${{@: -1}}"
if [[ $last == */rc/3 ]]; then
  : > "$last"
  rm -f "${{@: -2:1}}"
  exit 0
fi
exec '{real_mv_path}' "$@"
"#
        ),
    )
    .unwrap();
    make_executable(&fake_mv);
    let _ = std::fs::remove_file(&seeds_log);
    let sim_empty_rc_path = prepend_path(&[&mv_bin, &sim_bin], base_path);
    let sim_empty = run_sim(&sim_empty_rc_path);
    assert!(
        !sim_empty.status.success(),
        "0-byte rc file must fail closed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&sim_empty.stdout),
        String::from_utf8_lossy(&sim_empty.stderr)
    );
    let empty_err = format!(
        "{}\n{}",
        String::from_utf8_lossy(&sim_empty.stdout),
        String::from_utf8_lossy(&sim_empty.stderr)
    );
    assert!(
        empty_err.contains("seed 4") || empty_err.contains("GOODFETCH_TEST_SEED=4"),
        "expected seed 4 (slot 3) reported red on empty rc:\n{empty_err}"
    );
    assert!(
        !sim_root
            .join("target/simulation/nextest-metadata/queue")
            .exists()
            && !sim_root
                .join("target/simulation/nextest-metadata/rc")
                .exists(),
        "EXIT trap must clean up sim_queue_dir and sim_rc_dir even on failure"
    );
}

#[test]
fn w2a_inphase_parallelism_and_timeout_headroom_contracts() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");

    // 1. `.config/nextest.toml`: every `threads-required = "num-test-threads"`
    // override has the highest priority (100), strictly above the LPT group (90),
    // and no override asks for more `threads-required` than its `test-group`'s
    // `max-threads` allows (which would leave the test unschedulable in nextest).
    let nextest_raw = std::fs::read_to_string(repo_root.join(".config/nextest.toml")).unwrap();
    let parsed: toml::Value = toml::from_str(&nextest_raw).unwrap();
    let test_groups = parsed
        .get("test-groups")
        .and_then(toml::Value::as_table)
        .expect("[test-groups] table in .config/nextest.toml");
    let group_max_threads: std::collections::BTreeMap<&str, Option<i64>> = test_groups
        .iter()
        .map(|(name, cfg)| {
            let max_threads = match cfg.get("max-threads") {
                Some(toml::Value::Integer(n)) => Some(*n),
                Some(toml::Value::String(s)) if s == "unlimited" => None,
                _ => None,
            };
            (name.as_str(), max_threads)
        })
        .collect();

    let overrides = parsed["profile"]["default"]["overrides"]
        .as_array()
        .expect("profile.default.overrides");
    let mut exclusive_priorities = Vec::new();
    let mut non_exclusive_priorities = Vec::new();
    for ov in overrides {
        let is_exclusive = ov
            .get("threads-required")
            .and_then(toml::Value::as_str)
            .is_some_and(|v| v == "num-test-threads");
        let prio = ov.get("priority").and_then(toml::Value::as_integer);
        if is_exclusive {
            exclusive_priorities.push(prio.expect("exclusive override must set priority"));
        } else if let Some(p) = prio {
            non_exclusive_priorities.push(p);
        }

        if let (Some(group), Some(threads_required)) = (
            ov.get("test-group").and_then(toml::Value::as_str),
            ov.get("threads-required").and_then(toml::Value::as_integer),
        ) && group != "@global"
        {
            let filter = ov
                .get("filter")
                .and_then(toml::Value::as_str)
                .unwrap_or("<missing filter>");
            let max_threads = group_max_threads.get(group).unwrap_or_else(|| {
                panic!(
                    "profile.default.overrides entry `{filter}` references unknown test-group `{group}`"
                )
            });
            if let Some(max_threads) = *max_threads {
                assert!(
                    threads_required <= max_threads,
                    "unschedulable nextest override `{filter}` in test-group `{group}`: \
                     threads-required = {threads_required} exceeds max-threads = {max_threads}"
                );
            }
        }
    }
    assert_eq!(
        exclusive_priorities.len(),
        6,
        "expected 6 exclusive num-test-threads overrides"
    );
    let min_exclusive = *exclusive_priorities.iter().min().unwrap();
    let max_non_exclusive = *non_exclusive_priorities.iter().max().unwrap();
    assert!(
        min_exclusive > max_non_exclusive,
        "exclusive priority ({min_exclusive}) must exceed long-pole priority ({max_non_exclusive})"
    );

    // 2. Bash 3.2 portability negative lint guard (no `wait -n`).
    let t3_script = std::fs::read_to_string(repo_root.join("ci/t3-run.sh")).unwrap();
    let formal_just = std::fs::read_to_string(repo_root.join("ci/just/formal.just")).unwrap();
    assert!(
        !t3_script.contains("wait -n"),
        "ci/t3-run.sh must remain bash 3.2 portable (no wait -n)"
    );
    assert!(
        !formal_just.contains("wait -n"),
        "ci/just/formal.just must remain bash 3.2 portable (no wait -n)"
    );

    let base_path = std::env::var("PATH").unwrap_or_default();
    assert_t3_runtime_timeout_headroom(&base_path);
    assert_formal_simulation_worker_pool(repo_root, &base_path);
}

#[test]
fn t3_n12_per_carrier_reuse_preserves_verification_and_missing_listings_fail_closed() {
    let fx = setup_t3_harness_fixture();
    let verify_log = fx.root.join("verify-calls.log");

    // 1. Partial reuse of an unrelated crate (`reused=1`, all Journey and
    //    Conformance producers present in `missing_targets`) must keep BOTH
    //    `--require-result-documents` and `--require-case-logs` enabled.
    let out_unrelated = run_real_t3_script(
        &fx,
        &[
            ("TEST_XTASK_VERIFY_LOG", &verify_log.display().to_string()),
            (
                "TEST_NEXTEST_PHASE_PLAN_OUT",
                "action=run\\nreused=1\\nmissing_crates=goodfetch-collie goodfetch-foxhound goodfetch-conformance goodfetch-collie-client\\nmissing_targets=goodfetch-collie::it goodfetch-foxhound::it goodfetch-conformance::it goodfetch-collie-client::it\\nresume_exclude_expr=\\nreason=partial",
            ),
        ],
    );
    assert!(
        out_unrelated.status.success(),
        "unrelated partial reuse run failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out_unrelated.stdout),
        String::from_utf8_lossy(&out_unrelated.stderr)
    );
    let calls = std::fs::read_to_string(&verify_log).unwrap();
    assert!(
        calls.contains("verify-journeys") && calls.contains("--require-result-documents"),
        "fresh journey producers must keep --require-result-documents:\n{calls}"
    );
    assert!(
        calls.contains("verify-conformance") && calls.contains("--require-case-logs"),
        "fresh conformance producers must keep --require-case-logs:\n{calls}"
    );

    // 2. Reusing `goodfetch-conformance::it` (absent from `missing_targets`)
    //    disables `--require-result-documents` while keeping `--require-case-logs`
    //    because all client conformance case-log producers ran fresh.
    let _ = std::fs::remove_file(&verify_log);
    let out_journey_reused = run_real_t3_script(
        &fx,
        &[
            ("TEST_XTASK_VERIFY_LOG", &verify_log.display().to_string()),
            (
                "TEST_NEXTEST_PHASE_PLAN_OUT",
                "action=run\\nreused=1\\nmissing_crates=goodfetch-collie goodfetch-foxhound goodfetch-collie-client\\nmissing_targets=goodfetch-collie::it goodfetch-foxhound::it goodfetch-collie-client::it\\nresume_exclude_expr=\\nreason=partial",
            ),
        ],
    );
    assert!(
        out_journey_reused.status.success(),
        "partial journey reuse run failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out_journey_reused.stdout),
        String::from_utf8_lossy(&out_journey_reused.stderr)
    );
    let calls_partial = std::fs::read_to_string(&verify_log).unwrap();
    assert!(
        calls_partial.contains("verify-journeys")
            && !calls_partial.contains("--require-result-documents"),
        "reused journey producer should omit --require-result-documents:\n{calls_partial}"
    );
    assert!(
        calls_partial.contains("verify-conformance")
            && calls_partial.contains("--require-case-logs"),
        "fresh client conformance producers must keep --require-case-logs:\n{calls_partial}"
    );

    // 3. Missing listing JSON files must fail closed with clear diagnostics
    //    instead of silently skipping verify-journeys / verify-conformance.
    let _ = std::fs::remove_file(&verify_log);
    let out_missing = run_real_t3_script(
        &fx,
        &[
            ("TEST_XTASK_VERIFY_LOG", &verify_log.display().to_string()),
            ("TEST_SKIP_LISTING_WRITES", "1"),
        ],
    );
    assert!(
        !out_missing.status.success(),
        "missing listing JSON files must fail closed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out_missing.stdout),
        String::from_utf8_lossy(&out_missing.stderr)
    );
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out_missing.stdout),
        String::from_utf8_lossy(&out_missing.stderr)
    );
    assert!(
        combined.contains("missing expected listing JSON file(s)"),
        "expected fail-closed listing diagnostic:\n{combined}"
    );
}

#[test]
fn formal_simulation_forwards_quarantine_skips_from_env_file() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let (sim_dir, sim_bin, _fake_nextest, _seeds_log) = setup_formal_simulation_fixture(repo_root);
    let sim_root = sim_dir.path();
    std::fs::create_dir_all(sim_root.join("ci")).unwrap();
    for script in ["nextest-skips.sh", "os-services.sh"] {
        let src = repo_root.join("ci").join(script);
        let dst = sim_root.join("ci").join(script);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&src, &dst).unwrap();
        #[cfg(not(unix))]
        std::fs::copy(&src, &dst).unwrap();
    }
    let args_log = sim_root.join("nextest-args.log");
    let args_log_posix = args_log.to_string_lossy().replace('\\', "/");
    let capture_nextest = sim_bin.join("cargo-nextest-args");
    std::fs::write(
        &capture_nextest,
        format!(
            "#!/usr/bin/env bash\nset -euo pipefail\nprintf '%s\\n' \"$*\" >> '{args_log_posix}'\n",
        ),
    )
    .unwrap();
    make_executable(&capture_nextest);

    let quarantine_file = sim_root.join("quarantine.json");
    std::fs::write(
        &quarantine_file,
        r#"{"nextest":["--","--skip","simulation::quarantined_case"],"vitest":[],"playwright":[],"pytest":[]}"#,
    )
    .unwrap();
    let base_path = std::env::var("PATH").unwrap_or_default();
    let sim_path = prepend_path(&[&sim_bin], &base_path);
    let out = Command::new("just")
        .current_dir(sim_root)
        .arg("simulation")
        .env("PATH", &sim_path)
        .env("GOODFETCH_REAL_CARGO_NEXTEST", &capture_nextest)
        .env("GOODFETCH_TEST_QUARANTINE_FILE", &quarantine_file)
        .env("GOODFETCH_SIMULATION_JOBS", "2")
        .env_remove("GOODFETCH_SWARM_T3")
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "just simulation with quarantine file failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let logged = std::fs::read_to_string(&args_log).unwrap();
    assert_eq!(
        logged.lines().count(),
        16,
        "expected 16 seed runs:\n{logged}"
    );
    assert!(
        logged
            .lines()
            .all(|line| line.contains("-- --skip simulation::quarantined_case")),
        "every simulation seed must receive quarantine skip args:\n{logged}"
    );
}

#[test]
fn t3_ts_python_docs_samples_check_failure_blocks_l1_promotion() {
    let fx = setup_t3_harness_fixture();
    let record_log = fx.root.join("phase-record.log");
    let manifest_dir = fx.root.join("target/docs-samples");
    std::fs::create_dir_all(&manifest_dir).unwrap();
    std::fs::write(manifest_dir.join("manifest.json"), "{}\n").unwrap();

    let run_phase = |extra_env: &[(&str, &str)]| {
        let _ = std::fs::remove_file(&record_log);
        let mut cmd = Command::new(bash_executable());
        for key in ["CARGO_TARGET_DIR", "GATE_CGROUP_ROOT", "GATE_PROC_CGROUP"] {
            cmd.env_remove(key);
        }
        for (key, _) in std::env::vars() {
            if key.starts_with("GOODFETCH_")
                || key.starts_with("NEXTEST_")
                || key.starts_with("INSTA_")
            {
                cmd.env_remove(&key);
            }
        }
        cmd.current_dir(&fx.root)
            .args([
                "ci/t3-run.sh",
                "--run-phase",
                "ts-python",
                "--allow-non-main",
                "--records",
            ])
            .arg(&fx.records)
            .env("GOODFETCH_GATE_MIN_FREE_GB", "0")
            .env("GOODFETCH_T3_TIMINGS_FILE", &fx.timings)
            .env("GOODFETCH_XTASK_BIN", &fx.stand_in_xtask)
            .env("JUST", &fx.stand_in_just)
            .env("GOODFETCH_REAL_CARGO_NEXTEST", &fx.stand_in_nextest)
            .env("GOODFETCH_GATE_RUNTIME_T3_CORES", "4")
            .env("TEST_XTASK_PHASE_RECORD_LOG", &record_log);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    };

    // 1. When all three runners pass (`0`) and `docs-samples check` fails with
    //    `ds_rc=1`, `ts-python` must still return `1` while passing a fatal
    //    exit status (`2`) to `phase-record` so L1 does not promote passing
    //    packages and allow the next run to reuse & skip `docs-samples check`.
    let out = run_phase(&[("TEST_FAIL_DOCS_SAMPLES_CHECK", "1")]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "ts-python must still return status 1 when docs-samples check exits 1:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let recorded = std::fs::read_to_string(&record_log).unwrap();
    assert!(
        recorded.contains("--phase ts-python --exit-status 2 "),
        "ds_rc=1 must pass non-promotable --exit-status 2 to phase-record:\n{recorded}"
    );

    // 2. When `docs-site-build` fails before runners/docs-samples run, `set -u`
    //    must not abort on an unset `ds_rc`, and status 1 is preserved.
    let build_fail = run_phase(&[("TEST_FAIL_DOCS_SITE_BUILD", "1")]);
    assert_eq!(
        build_fail.status.code(),
        Some(1),
        "docs-site-build failure must exit cleanly with status 1 (no unbound ds_rc):\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build_fail.stdout),
        String::from_utf8_lossy(&build_fail.stderr)
    );
    let recorded_build_fail = std::fs::read_to_string(&record_log).unwrap();
    assert!(
        recorded_build_fail.contains("--phase ts-python --exit-status 1 "),
        "docs-site-build failure should record status 1 without ds_rc override:\n{recorded_build_fail}"
    );
}

#[cfg(unix)]
struct FormalStampFixture {
    tmp: tempfile::TempDir,
    target_dir: PathBuf,
    counts_file: PathBuf,
    just_bin: PathBuf,
    test_path: std::ffi::OsString,
}

#[cfg(unix)]
impl FormalStampFixture {
    fn new() -> Self {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("workspace root");
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("ci")).unwrap();
        std::fs::copy(
            repo_root.join("ci/target-stamp.sh"),
            root.join("ci/target-stamp.sh"),
        )
        .unwrap();
        std::fs::write(
            root.join("ci/miri.toml"),
            "toolchain = \"nightly-2026-10-05\"\n[[module]]\ncrate = \"fake-crate\"\nfilter = \"heap::\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join("ci/loom.toml"),
            "preemptions = 2\n[[module]]\ncrate = \"fake-crate\"\nfilter = \"loom_tests\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join("justfile"),
            format!(
                "test_profile := \"ci\"\n_just_xtask := \"\"\n_xtask := \"true\"\nimport '{}'\n",
                repo_root.join("ci/just/formal.just").display()
            ),
        )
        .unwrap();

        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake_uv = bin.join("uv");
        std::fs::write(
            &fake_uv,
            r#"#!/usr/bin/env bash
set -euo pipefail
shift
while [[ $# -gt 0 ]]; do
  case "$1" in
    --frozen|--quiet) shift ;;
    python) shift; exec python3 "$@" ;;
    *) shift ;;
  esac
done
"#,
        )
        .unwrap();
        make_executable(&fake_uv);

        let fake_rustc = bin.join("rustc");
        std::fs::write(
            &fake_rustc,
            "#!/usr/bin/env bash\nset -euo pipefail\nprintf 'rustc %s\\n' \"${FAKE_RUSTC_VER:-1.90.0}\"\n",
        )
        .unwrap();
        make_executable(&fake_rustc);

        let fake_cargo = bin.join("cargo");
        std::fs::write(
            &fake_cargo,
            r#"#!/usr/bin/env bash
set -euo pipefail
if [[ "${2:-}" == miri && "${3:-}" == -V ]]; then
  printf 'miri %s\n' "${FAKE_MIRI_VER:-0.1.0}"
  exit 0
fi
exit 0
"#,
        )
        .unwrap();
        make_executable(&fake_cargo);

        let target_dir = root.join("custom-target");
        let counts_file = target_dir.join("counts/ephemeral.txt");
        std::fs::create_dir_all(counts_file.parent().unwrap()).unwrap();
        std::fs::write(&counts_file, "keep-untouched-by-formal").unwrap();

        let base_path = std::env::var("PATH").unwrap_or_default();
        let unshimmed_path: Vec<PathBuf> = std::env::split_paths(&base_path)
            .filter(|dir| dir.file_name().and_then(|n| n.to_str()) != Some("shims"))
            .collect();
        let just_bin = unshimmed_path
            .iter()
            .map(|dir| dir.join("just"))
            .find(|candidate| candidate.is_file())
            .unwrap_or_else(|| PathBuf::from("just"));
        let test_path = std::env::join_paths(std::iter::once(bin).chain(unshimmed_path)).unwrap();

        Self {
            tmp,
            target_dir,
            counts_file,
            just_bin,
            test_path,
        }
    }

    fn run(&self, recipe: &str, extra: &[(&str, &str)]) -> std::process::Output {
        let mut cmd = Command::new(&self.just_bin);
        cmd.current_dir(self.tmp.path())
            .arg(recipe)
            .env("PATH", &self.test_path)
            .env("CARGO_TARGET_DIR", &self.target_dir)
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("MIRIFLAGS")
            .env_remove("FAKE_RUSTC_VER")
            .env_remove("FAKE_MIRI_VER");
        for (k, v) in extra {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    }
}

#[cfg(unix)]
#[test]
fn formal_miri_target_stamp_preserves_warm_and_invalidates_on_input_change() {
    let fx = FormalStampFixture::new();
    let miri_dir = fx.target_dir.join("miri");
    let miri_stamp = miri_dir.join(".goodfetch-input-stamp");
    let miri_warm = miri_dir.join("warm.o");

    let out = fx.run("miri", &[]);
    assert!(
        out.status.success(),
        "just miri failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(miri_stamp.is_file());
    std::fs::write(&miri_warm, "warm-miri-artifact").unwrap();

    assert!(fx.run("miri", &[]).status.success());
    assert!(
        miri_warm.is_file(),
        "unchanged miri inputs must preserve warm artifacts"
    );

    let out_flags = fx.run("miri", &[("RUSTFLAGS", "-C debuginfo=1")]);
    assert!(out_flags.status.success());
    assert!(
        !miri_warm.exists(),
        "changing RUSTFLAGS must invalidate and wipe target/miri"
    );
    assert!(miri_stamp.is_file());
    assert!(String::from_utf8_lossy(&out_flags.stderr).contains("target-stamp: invalidated"));

    std::fs::write(&miri_warm, "warm-miri-artifact-2").unwrap();
    let out_ver = fx.run(
        "miri",
        &[("RUSTFLAGS", "-C debuginfo=1"), ("FAKE_MIRI_VER", "0.2.0")],
    );
    assert!(out_ver.status.success());
    assert!(
        !miri_warm.exists(),
        "changing miri version must invalidate and wipe target/miri"
    );
    assert!(miri_stamp.is_file());
    assert!(fx.counts_file.is_file());
    assert!(!fx.target_dir.join("counts/.goodfetch-input-stamp").exists());
}

#[cfg(unix)]
#[test]
fn formal_loom_target_stamp_preserves_warm_and_invalidates_on_input_change() {
    let fx = FormalStampFixture::new();
    let loom_dir = fx.target_dir.join("loom");
    let loom_stamp = loom_dir.join(".goodfetch-input-stamp");
    let loom_warm = loom_dir.join("warm.o");

    let out = fx.run("loom", &[]);
    assert!(
        out.status.success(),
        "just loom failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(loom_stamp.is_file());
    std::fs::write(&loom_warm, "warm-loom-artifact").unwrap();

    assert!(fx.run("loom", &[]).status.success());
    assert!(
        loom_warm.is_file(),
        "unchanged loom inputs must preserve warm artifacts"
    );

    std::fs::write(
        fx.tmp.path().join("ci/loom.toml"),
        "preemptions = 3\n[[module]]\ncrate = \"fake-crate\"\nfilter = \"loom_tests\"\n",
    )
    .unwrap();
    let out_preemptions = fx.run("loom", &[]);
    assert!(out_preemptions.status.success());
    assert!(
        !loom_warm.exists(),
        "changing loom preemptions must invalidate and wipe target/loom"
    );
    assert!(loom_stamp.is_file());
    assert!(String::from_utf8_lossy(&out_preemptions.stderr).contains("target-stamp: invalidated"));

    std::fs::write(&loom_warm, "warm-loom-artifact-2").unwrap();
    let out_flags = fx.run("loom", &[("RUSTFLAGS", "-C opt-level=1")]);
    assert!(out_flags.status.success());
    assert!(
        !loom_warm.exists(),
        "changing RUSTFLAGS must invalidate and wipe target/loom"
    );
    assert!(loom_stamp.is_file());
    assert!(fx.counts_file.is_file());
    assert!(!fx.target_dir.join("counts/.goodfetch-input-stamp").exists());
}
