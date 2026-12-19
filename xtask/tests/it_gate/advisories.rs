//! The advisory snapshot the gate's audit reads (ADR 0064): `xtask
//! advisories fetch` keeps RustSec's database at its pinned commit and OSV's
//! databases at their pinned SHA-256, so `ci/audit.sh` checks the lockfiles
//! against data that only a commit moves. RustSec's stand-in is a local Git
//! repository, and OSV's a local stand-in of its release host.

use rstest::rstest;

use crate::common::github::GitHub;
use crate::common::workspace::{Workspace, finding};

const PINS_FILE: &str = "ci/advisories.toml";

/// Where cargo-deny 0.20 looks for RustSec's database under its `db-path`,
/// and cargo-audit is pointed with `--db`.
const CHECKOUT: &str = "target/advisories/rustsec/advisory-db-3157b0e258782691";

/// An advisory of the RustSec stand-in, and the SHA-256 of `NPM_DATABASE`
/// (`shasum -a 256`).
const ADVISORY: &str = "crates/smallvec/RUSTSEC-2021-0003.md";
const NPM_DATABASE: &str = "stand-in npm all.zip";
const NPM_DATABASE_SHA256: &str =
    "94caeb9e9d79e7f4a22b7af149cb9cbba92dbc6e5816e64fdde642a2148a1b3e";

/// A Git repository standing in for RustSec's, whose one commit holds
/// `ADVISORY` with `text`; returns it with the commit.
fn rustsec(text: &str) -> (Workspace, String) {
    let repository = Workspace::from_fixture("empty");
    repository.write(ADVISORY, text.as_bytes());
    let commit = repository.commit_all();
    (repository, commit)
}

/// Formats `path` as a valid `file://` URL (`file:///C:/...` on Windows,
/// `file:///...` on Unix, and `file://server/share/...` for verbatim UNC paths).
fn file_url(path: &std::path::Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    if let Some(unc) = raw
        .strip_prefix("//?/UNC/")
        .or_else(|| raw.strip_prefix("//?/unc/"))
    {
        return format!("file://{unc}");
    }
    let trimmed = raw.strip_prefix("//?/").unwrap_or(&raw);
    let prefix = if trimmed.starts_with('/') {
        "file://"
    } else {
        "file:///"
    };
    format!("{prefix}{trimmed}")
}

/// A workspace whose pins file pins `commit` of `repository` and the npm
/// database `host` serves.
fn pinned(repository: &Workspace, commit: &str, host: &GitHub) -> Workspace {
    let workspace = Workspace::from_fixture("empty");
    let url = host.url();
    let repo_url = toml::Value::String(file_url(repository.path()));
    workspace.write(
        PINS_FILE,
        format!(
            "[rustsec]\nrepository = {repo_url}\ncommit = \"{commit}\"\n\n\
             [[osv]]\nname = \"npm.zip\"\nurl = \"{url}/npm/all.zip\"\nsha256 = \"{NPM_DATABASE_SHA256}\"\n",
        )
        .as_bytes(),
    );
    workspace
}

fn osv_host() -> GitHub {
    GitHub::serving(&[("/npm/all.zip", NPM_DATABASE)])
}

/// Runs `git <args>` in the kept checkout as [`Workspace::git`] runs it: a
/// cleared environment, so a `GIT_DIR` the test inherits (a pre-push hook's)
/// never points it at another repository, no user or system configuration
/// and a fixed author. Returns its output.
fn in_checkout(workspace: &Workspace, args: &[&str]) -> String {
    workspace.git(&[&["-C", CHECKOUT], args].concat())
}

/// The commit the kept checkout has checked out.
fn checked_out(workspace: &Workspace) -> String {
    in_checkout(workspace, &["rev-parse", "HEAD"])
        .trim()
        .to_owned()
}

#[test]
fn fetch_keeps_the_pinned_rustsec_commit_and_osv_database() {
    let (repository, commit) = rustsec("smallvec's advisory");
    let host = osv_host();
    let workspace = pinned(&repository, &commit, &host);

    let outcome = workspace.xtask(&["advisories", "fetch"]);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(
        (
            checked_out(&workspace),
            workspace.read(&format!("{CHECKOUT}/{ADVISORY}")),
            workspace.read("target/advisories/osv/npm.zip"),
        ),
        (
            commit,
            Some(b"smallvec's advisory".to_vec()),
            Some(NPM_DATABASE.as_bytes().to_vec()),
        )
    );
}

/// A checkout moved off its pin, as an online `cargo deny check` moves the
/// database under its `db-path`, or with a file changed, goes back to the
/// pinned commit unchanged.
#[rstest]
#[case::moved_to_a_newer_commit(true)]
#[case::with_a_changed_file(false)]
fn fetch_puts_a_changed_checkout_back_at_its_pinned_commit(#[case] commit_the_change: bool) {
    let (repository, commit) = rustsec("smallvec's advisory");
    let host = osv_host();
    let workspace = pinned(&repository, &commit, &host);
    assert_eq!(workspace.xtask(&["advisories", "fetch"]).code, 0);
    workspace.write(&format!("{CHECKOUT}/{ADVISORY}"), b"a newer advisory");
    if commit_the_change {
        in_checkout(
            &workspace,
            &["commit", "--quiet", "--all", "--message", "Newer"],
        );
    }

    let outcome = workspace.xtask(&["advisories", "fetch"]);

    assert_eq!(
        (
            outcome.code,
            checked_out(&workspace),
            workspace.read(&format!("{CHECKOUT}/{ADVISORY}")),
        ),
        (0, commit, Some(b"smallvec's advisory".to_vec())),
        "{}",
        outcome.stderr
    );
}

#[test]
fn fetch_fails_on_a_commit_the_repository_lacks() {
    let (repository, _) = rustsec("smallvec's advisory");
    let host = osv_host();
    let workspace = pinned(&repository, &"0".repeat(40), &host);

    let outcome = workspace.xtask(&["advisories", "fetch"]);

    assert_eq!(
        (
            outcome.code,
            outcome.findings(),
            workspace.read(&format!("{CHECKOUT}/{ADVISORY}")),
        ),
        (1, vec![finding("missing-commit", "rustsec")], None)
    );
}

#[cfg(unix)]
fn write_executable(path: &std::path::Path, content: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, content).expect("write executable script");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .expect("chmod executable script");
}

#[cfg(unix)]
fn setup_audit_fixture(root: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits in the repository");
    std::fs::create_dir_all(root.join("ci")).expect("mkdir ci");
    std::fs::copy(repo_root.join("ci/audit.sh"), root.join("ci/audit.sh")).expect("copy audit.sh");
    std::fs::set_permissions(
        root.join("ci/audit.sh"),
        std::fs::Permissions::from_mode(0o755),
    )
    .expect("chmod audit.sh");
    write_executable(
        &root.join("ci/tool.sh"),
        "#!/usr/bin/env bash\nshift\nexec \"$@\"\n",
    );
    std::fs::create_dir_all(root.join("target/advisories/osv")).expect("mkdir osv");
    std::fs::write(root.join("target/advisories/osv/npm.zip"), b"zip").expect("write npm.zip");
    std::fs::write(root.join("target/advisories/osv/PyPI.zip"), b"zip").expect("write PyPI.zip");
    std::fs::write(root.join("deny.toml"), b"").expect("write deny.toml");
}

/// Verifies `ci/audit.sh each` (`H12e`, Spec H-C):
/// 1. Multiple `rust=...` targets execute sequentially inside one background
///    subshell so `cargo-deny` never contends on the shared RustSec DB lock.
/// 2. OSV lockfiles without a sibling `osv-scanner.toml` are batched into a
///    single `osv-scanner scan source --offline -L ...` invocation.
/// 3. Any OSV lockfile with a sibling `osv-scanner.toml` runs in its own
///    isolated `osv-scanner` invocation so its exceptions stay scoped to it.
#[cfg(unix)]
#[test]
fn audit_each_serializes_rust_and_batches_only_osv_without_sibling_config() {
    use std::process::Command;

    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    setup_audit_fixture(root);

    for dir in ["pkg-a", "pkg-b", "plain-npm", "plain-py", "scoped-py"] {
        std::fs::create_dir_all(root.join(dir)).expect("mkdir fixture");
    }
    for dir in ["pkg-a", "pkg-b"] {
        std::fs::write(
            root.join(dir).join("Cargo.toml"),
            b"[package]\nname=\"p\"\n",
        )
        .expect("write Cargo.toml");
        std::fs::write(root.join(dir).join("Cargo.lock"), b"").expect("write Cargo.lock");
    }
    let plain_npm = root.join("plain-npm/pnpm-lock.yaml");
    let plain_py = root.join("plain-py/uv.lock");
    let scoped_py = root.join("scoped-py/uv.lock");
    std::fs::write(&plain_npm, b"").expect("write pnpm-lock.yaml");
    std::fs::write(&plain_py, b"").expect("write plain uv.lock");
    std::fs::write(&scoped_py, b"").expect("write scoped uv.lock");
    std::fs::write(root.join("scoped-py/osv-scanner.toml"), b"").expect("write osv-scanner.toml");

    let stub_bin = root.join("stub-bin");
    std::fs::create_dir_all(&stub_bin).expect("mkdir stub-bin");
    let rust_lock_dir = root.join("cargo-deny.lockdir");
    let cargo_log = root.join("cargo.log");
    let osv_log = root.join("osv.log");
    write_executable(
        &stub_bin.join("cargo"),
        &format!(
            "#!/usr/bin/env bash\nset -euo pipefail\n\
             if [[ $1 == deny ]]; then\n\
               mkdir \"{lock}\" || {{ echo 'CONCURRENT cargo-deny DETECTED' >&2; exit 99; }}\n\
               sleep 0.15\n\
               rmdir \"{lock}\"\n\
             fi\n\
             printf '%s\\n' \"$*\" >> \"{log}\"\n",
            lock = rust_lock_dir.display(),
            log = cargo_log.display(),
        ),
    );
    write_executable(
        &stub_bin.join("osv-scanner"),
        &format!(
            "#!/usr/bin/env bash\nprintf '%s\\n' \"$*\" >> \"{}\"\n",
            osv_log.display()
        ),
    );

    let path_env = format!(
        "{}:{}",
        stub_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = Command::new(root.join("ci/audit.sh"))
        .args([
            "each",
            &format!("rust={}", root.join("pkg-a/Cargo.toml").display()),
            &format!("rust={}", root.join("pkg-b/Cargo.toml").display()),
            &format!("npm={}", plain_npm.display()),
            &format!("python={}", plain_py.display()),
            &format!("python={}", scoped_py.display()),
        ])
        .env("PATH", &path_env)
        .env("GOODFETCH_ADVISORIES_FETCHED", "1")
        .output()
        .expect("run ci/audit.sh each");
    assert!(
        output.status.success(),
        "ci/audit.sh each failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let cargo_calls = std::fs::read_to_string(&cargo_log).expect("read cargo.log");
    assert!(
        cargo_calls.contains(&root.join("pkg-a/Cargo.toml").display().to_string())
            && cargo_calls.contains(&root.join("pkg-b/Cargo.toml").display().to_string()),
        "both rust manifests must be audited sequentially: {cargo_calls}"
    );
    let osv_calls: Vec<String> = std::fs::read_to_string(&osv_log)
        .expect("read osv.log")
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        osv_calls.len(),
        2,
        "expected 1 batch + 1 isolated osv call: {osv_calls:?}"
    );

    let batch_call = osv_calls
        .iter()
        .find(|line| line.contains(&format!("-L {}", plain_npm.display())))
        .expect("batched osv-scanner call");
    assert!(batch_call.contains(&format!("-L {}", plain_py.display())));
    assert!(!batch_call.contains(&scoped_py.display().to_string()));

    let isolated_call = osv_calls
        .iter()
        .find(|line| line.contains(&scoped_py.display().to_string()))
        .expect("isolated osv-scanner call for scoped-py");
    assert!(!isolated_call.contains(&plain_npm.display().to_string()));
    assert!(!isolated_call.contains(&plain_py.display().to_string()));
}

/// Verifies `ci/audit.sh` honors `GOODFETCH_XTASK_BIN` in `fetch()` (`H11`).
#[cfg(unix)]
#[test]
fn audit_fetch_honors_goodfetch_xtask_bin() {
    use std::process::Command;

    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    setup_audit_fixture(root);
    std::fs::write(root.join("pnpm-lock.yaml"), b"").expect("write pnpm-lock.yaml");

    let stub_bin = root.join("stub-bin");
    std::fs::create_dir_all(&stub_bin).expect("mkdir stub-bin");
    let xtask_log = root.join("xtask.log");
    let stub_xtask = stub_bin.join("stub-xtask");
    write_executable(
        &stub_xtask,
        &format!(
            "#!/usr/bin/env bash\nprintf '%s\\n' \"$*\" >> \"{}\"\n",
            xtask_log.display()
        ),
    );
    write_executable(
        &stub_bin.join("osv-scanner"),
        "#!/usr/bin/env bash\nexit 0\n",
    );

    let path_env = format!(
        "{}:{}",
        stub_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = Command::new(root.join("ci/audit.sh"))
        .args(["npm"])
        .env("PATH", &path_env)
        .env("GOODFETCH_XTASK_BIN", &stub_xtask)
        .env_remove("GOODFETCH_ADVISORIES_FETCHED")
        .output()
        .expect("run ci/audit.sh npm");
    assert!(
        output.status.success(),
        "ci/audit.sh npm failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let xtask_calls = std::fs::read_to_string(&xtask_log).expect("read xtask.log");
    assert_eq!(xtask_calls.trim(), "advisories fetch");
}

/// Verifies `ci/audit.sh each` propagates failures cleanly (`H12e`, Spec H-C):
/// 1. When one Rust target fails, `each` exits non-zero, names the failed
///    target, and still runs the sibling Rust target.
/// 2. When `osv-batch` fails, `each` exits non-zero and names `osv-batch`.
#[cfg(unix)]
#[test]
fn audit_each_propagates_rust_and_osv_batch_failures() {
    use std::process::Command;

    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    setup_audit_fixture(root);

    for dir in ["pkg-a", "pkg-b", "plain-npm"] {
        std::fs::create_dir_all(root.join(dir)).expect("mkdir fixture");
    }
    for dir in ["pkg-a", "pkg-b"] {
        std::fs::write(
            root.join(dir).join("Cargo.toml"),
            b"[package]\nname=\"p\"\n",
        )
        .expect("write Cargo.toml");
        std::fs::write(root.join(dir).join("Cargo.lock"), b"").expect("write Cargo.lock");
    }
    let plain_npm = root.join("plain-npm/pnpm-lock.yaml");
    std::fs::write(&plain_npm, b"").expect("write pnpm-lock.yaml");

    let stub_bin = root.join("stub-bin");
    std::fs::create_dir_all(&stub_bin).expect("mkdir stub-bin");
    let cargo_log = root.join("cargo.log");
    write_executable(
        &stub_bin.join("cargo"),
        &format!(
            "#!/usr/bin/env bash\n\
             printf '%s\\n' \"$*\" >> \"{log}\"\n\
             if [[ \"$*\" == *\"pkg-a\"* ]]; then exit 42; fi\n\
             exit 0\n",
            log = cargo_log.display()
        ),
    );
    write_executable(
        &stub_bin.join("osv-scanner"),
        "#!/usr/bin/env bash\nexit 0\n",
    );

    let path_env = format!(
        "{}:{}",
        stub_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    // 1. Rust failure: exits non-zero, names pkg-a, still runs pkg-b
    let rust_fail = Command::new(root.join("ci/audit.sh"))
        .args([
            "each",
            &format!("rust={}", root.join("pkg-a/Cargo.toml").display()),
            &format!("rust={}", root.join("pkg-b/Cargo.toml").display()),
            &format!("npm={}", plain_npm.display()),
        ])
        .env("PATH", &path_env)
        .env("GOODFETCH_ADVISORIES_FETCHED", "1")
        .output()
        .expect("run ci/audit.sh each with rust failure");
    assert!(
        !rust_fail.status.success(),
        "expected non-zero exit on rust failure"
    );
    let rust_stderr = String::from_utf8_lossy(&rust_fail.stderr);
    assert!(
        rust_stderr.contains("pkg-a/Cargo.toml"),
        "expected stderr to name failed rust target, got:\n{rust_stderr}"
    );
    let cargo_calls = std::fs::read_to_string(&cargo_log).expect("read cargo.log");
    assert!(
        cargo_calls.contains(&root.join("pkg-b/Cargo.toml").display().to_string()),
        "expected sibling rust target pkg-b to still run after pkg-a failed:\n{cargo_calls}"
    );

    // 2. osv-batch failure: exits non-zero and names osv-batch
    write_executable(&stub_bin.join("cargo"), "#!/usr/bin/env bash\nexit 0\n");
    write_executable(
        &stub_bin.join("osv-scanner"),
        "#!/usr/bin/env bash\necho 'advisory found'\nexit 17\n",
    );
    let osv_fail = Command::new(root.join("ci/audit.sh"))
        .args([
            "each",
            &format!("rust={}", root.join("pkg-b/Cargo.toml").display()),
            &format!("npm={}", plain_npm.display()),
        ])
        .env("PATH", &path_env)
        .env("GOODFETCH_ADVISORIES_FETCHED", "1")
        .output()
        .expect("run ci/audit.sh each with osv-batch failure");
    assert!(
        !osv_fail.status.success(),
        "expected non-zero exit on osv-batch failure"
    );
    let osv_stderr = String::from_utf8_lossy(&osv_fail.stderr);
    assert!(
        osv_stderr.contains("osv-batch (exit 17)"),
        "expected stderr to name osv-batch (exit 17), got:\n{osv_stderr}"
    );
}

fn setup_inventory_workspace(snapshot_date: &str, audit_ignore: &str) -> Workspace {
    let workspace = Workspace::from_fixture("empty");
    workspace.write("Cargo.toml", b"[workspace]\n");
    workspace.write("Cargo.lock", b"version = 4\n");
    workspace.write("pnpm-lock.yaml", b"lockfileVersion: '9.0'\n");
    workspace.write("uv.lock", b"version = 1\n");
    workspace.write(
        "deny.toml",
        b"[advisories]\nignore = [\n  { id = \"RUSTSEC-2026-0374\", reason = \"build-time\" },\n]\n",
    );
    workspace.write(
        ".cargo/audit.toml",
        format!("[advisories]\nignore = [{audit_ignore}]\n").as_bytes(),
    );
    workspace.write(
        PINS_FILE,
        format!(
            "[snapshot]\ndate = \"{snapshot_date}\"\nmax_age_days = 30\n\n\
             [rustsec]\nrepository = \"https://example.invalid/rustsec\"\ncommit = \"{}\"\n\n\
             [[osv]]\nname = \"npm.zip\"\nurl = \"https://example.invalid/npm.zip\"\nsha256 = \"{NPM_DATABASE_SHA256}\"\n",
            "a".repeat(40)
        )
        .as_bytes(),
    );
    workspace.write(
        "ci/deny/lockfiles.toml",
        b"exclude_prefixes = [\"ci/proofs/\"]\n\n\
          [[lockfile]]\necosystem = \"rust\"\npath = \"Cargo.lock\"\n\n\
          [[lockfile]]\necosystem = \"npm\"\npath = \"pnpm-lock.yaml\"\n\n\
          [[lockfile]]\necosystem = \"python\"\npath = \"uv.lock\"\n",
    );
    workspace.commit_all();
    workspace
}

#[test]
fn advisories_check_passes_for_complete_inventory_synced_audit_toml_and_fresh_snapshot() {
    let workspace = setup_inventory_workspace("2026-12-01", "\"RUSTSEC-2026-0374\"");

    let outcome = workspace.xtask(&["advisories", "check", "--today", "2026-12-14"]);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(outcome.findings(), vec![]);
    assert_eq!(
        outcome.notes(),
        vec![finding("advisories-snapshot-age", PINS_FILE)]
    );

    let targets = workspace.xtask(&["advisories", "targets"]);
    assert_eq!(targets.code, 0, "{}", targets.stderr);
    assert_eq!(
        targets.stdout.lines().collect::<Vec<_>>(),
        vec!["rust=Cargo.toml", "npm=pnpm-lock.yaml", "python=uv.lock"]
    );
}

#[test]
fn advisories_check_fails_when_tracked_lockfile_is_omitted_or_audit_toml_drifts() {
    let workspace = setup_inventory_workspace("2026-12-01", "\"RUSTSEC-9999-0001\"");
    workspace.write("extra/uv.lock", b"version = 1\n");
    workspace.write("ci/proofs/ignored/uv.lock", b"version = 1\n");
    workspace.commit_all();

    let outcome = workspace.xtask(&["advisories", "check", "--today", "2026-12-14"]);

    assert_eq!(outcome.code, 1);
    assert_eq!(
        outcome.findings(),
        vec![
            finding("lockfile-unlisted", "extra/uv.lock"),
            finding("audit-toml-drift", ".cargo/audit.toml"),
        ]
    );
}

#[test]
fn advisories_check_reports_stale_snapshot_normally_and_fails_with_fail_stale() {
    let workspace = setup_inventory_workspace("2026-11-01", "\"RUSTSEC-2026-0374\"");

    let normal = workspace.xtask(&["advisories", "check", "--today", "2026-12-14"]);
    assert_eq!(normal.code, 0, "{}", normal.stderr);
    assert_eq!(
        normal.notes(),
        vec![finding("advisories-snapshot-age", PINS_FILE)]
    );

    let strict = workspace.xtask(&[
        "advisories",
        "check",
        "--today",
        "2026-12-14",
        "--fail-stale",
    ]);
    assert_eq!(strict.code, 1);
    assert_eq!(
        strict.findings(),
        vec![finding("advisories-snapshot-stale", PINS_FILE)]
    );
}

#[cfg(unix)]
#[test]
fn audit_all_runs_targets_from_repository_root_regardless_of_caller_cwd() {
    use std::process::Command;

    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    setup_audit_fixture(root);
    std::fs::create_dir_all(root.join("website")).expect("mkdir website");
    std::fs::write(root.join("Cargo.toml"), b"[package]\nname=\"p\"\n").expect("write Cargo.toml");
    std::fs::write(root.join("Cargo.lock"), b"").expect("write Cargo.lock");
    std::fs::write(root.join("pnpm-lock.yaml"), b"").expect("write pnpm-lock.yaml");

    let stub_bin = root.join("stub-bin");
    std::fs::create_dir_all(&stub_bin).expect("mkdir stub-bin");
    let stub_xtask = stub_bin.join("stub-xtask");
    write_executable(
        &stub_xtask,
        "#!/usr/bin/env bash\n\
         if [[ $1 == advisories && $2 == targets ]]; then\n\
           printf 'rust=Cargo.toml\\nnpm=pnpm-lock.yaml\\n'\n\
         fi\n\
         exit 0\n",
    );
    write_executable(
        &stub_bin.join("cargo"),
        "#!/usr/bin/env bash\n\
         set -euo pipefail\n\
         [[ -f Cargo.toml && -f Cargo.lock ]]\n\
         exit 0\n",
    );
    write_executable(
        &stub_bin.join("osv-scanner"),
        "#!/usr/bin/env bash\n\
         set -euo pipefail\n\
         [[ -f pnpm-lock.yaml ]]\n\
         exit 0\n",
    );

    let path_env = format!(
        "{}:{}",
        stub_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = Command::new("../ci/audit.sh")
        .arg("all")
        .current_dir(root.join("website"))
        .env("PATH", &path_env)
        .env("GOODFETCH_XTASK_BIN", &stub_xtask)
        .env("GOODFETCH_ADVISORIES_FETCHED", "1")
        .output()
        .expect("run ../ci/audit.sh all from website/");
    assert!(
        output.status.success(),
        "../ci/audit.sh all failed from non-root CWD:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
