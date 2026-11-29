//! `ci/mutants.sh run` (ADR 0072, #2251): sets `GOODFETCH_TEST_DROP_KEPT_FOLDER`
//! and a run-private `TMPDIR` for `cargo mutants`, keeps `cargo mutants`'s
//! arguments unchanged, and removes its temporary folder however the run ends
//! (exit 0, exit 1, or SIGTERM).
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::affected::repository;
use crate::workspace::{Workspace, write_executable};

fn mutants_workspace() -> (Workspace, PathBuf, PathBuf) {
    let workspace = repository();
    let repo_ci = Path::new(env!("CARGO_MANIFEST_DIR")).join("../ci");
    for rel in ["ci/mutants.sh", "ci/nextest-skips.sh", "ci/os-services.sh"] {
        let content = std::fs::read(repo_ci.join(rel.strip_prefix("ci/").unwrap())).unwrap();
        workspace.write(rel, &content);
        let full = workspace.path().join(rel);
        std::fs::set_permissions(&full, std::fs::Permissions::from_mode(0o755)).unwrap();
        workspace.git(&["add", rel]);
    }
    workspace.git(&["commit", "--quiet", "--message", "Add mutants scripts"]);
    // Commit a Rust change on top of `main` so `git diff main HEAD -- '*.rs'` is non-empty.
    workspace.write("crates/sample/src/lib.rs", b"pub fn one() -> u32 { 1 }\n");
    workspace.git(&["add", "crates/sample/src/lib.rs"]);
    workspace.git(&["commit", "--quiet", "--message", "Add Rust change"]);

    let stand_in = workspace.path().join("stand-in");
    std::fs::create_dir_all(&stand_in).unwrap();
    let caller_tmp = workspace.path().join("caller-tmp");
    std::fs::create_dir_all(&caller_tmp).unwrap();

    // Stand-in `just` writes `target/test-tools.json`.
    write_executable(
        &stand_in.join("just"),
        &format!(
            "#!/bin/sh\nmkdir -p \"{root}/target\"\nprintf '{{}}' >\"{root}/target/test-tools.json\"\n",
            root = workspace.path().display(),
        ),
    );
    // Stand-in `cargo`:
    // - `cargo run ...` returns empty quarantine exclusions
    // - `cargo mutants ...` records args, env, creates a folder inside $TMPDIR,
    //   and behaves according to CARGO_MUTANTS_MODE (pass|fail|wait).
    write_executable(
        &stand_in.join("cargo"),
        &format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"run\" ]; then exit 0; fi\n\
             if [ \"$1\" = \"mutants\" ]; then\n\
               printf '%s\\n' \"$*\" >\"{stand_in}/mutants-args\"\n\
               printf '%s' \"${{GOODFETCH_TEST_DROP_KEPT_FOLDER:-}}\" >\"{stand_in}/drop-kept\"\n\
               printf '%s' \"${{TMPDIR:-}}\" >\"{stand_in}/mutants-tmpdir\"\n\
               mkdir -p \"$TMPDIR/test-leftover\"\n\
               printf 'x' >\"$TMPDIR/test-leftover/file\"\n\
               case \"${{CARGO_MUTANTS_MODE:-pass}}\" in\n\
                 pass) exit 0 ;;\n\
                 fail) exit 1 ;;\n\
                 wait)\n\
                   : >\"{stand_in}/ready\"\n\
                   exec sleep 30\n\
                   ;;\n\
               esac\n\
             fi\n",
            stand_in = stand_in.display(),
        ),
    );
    (workspace, stand_in, caller_tmp)
}

fn caller_tmp_entries(caller_tmp: &Path) -> Vec<String> {
    std::fs::read_dir(caller_tmp)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

#[test]
fn mutants_run_sets_env_keeps_args_and_cleans_tmpdir_on_pass_and_fail() {
    for (mode, expect_success) in [("pass", true), ("fail", false)] {
        let (workspace, stand_in, caller_tmp) = mutants_workspace();
        let output = workspace
            .command(workspace.path().join("ci/mutants.sh"))
            .args(["run", "main"])
            .env("PATH", format!("{}:/usr/bin:/bin", stand_in.display()))
            .env("JUST", stand_in.join("just"))
            .env("TMPDIR", &caller_tmp)
            .env("CARGO_MUTANTS_MODE", mode)
            .output()
            .unwrap();

        assert_eq!(
            output.status.success(),
            expect_success,
            "mode={mode} stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        let args = std::fs::read_to_string(stand_in.join("mutants-args")).unwrap();
        assert!(
            args.starts_with(
                "mutants --in-diff target/mutants/change.diff --test-tool nextest --shard 0/1 --no-shuffle --in-place --output target/mutants --"
            ),
            "unexpected args: {args}"
        );
        assert_eq!(
            std::fs::read_to_string(stand_in.join("drop-kept")).unwrap(),
            "1"
        );
        let mutants_tmp =
            PathBuf::from(std::fs::read_to_string(stand_in.join("mutants-tmpdir")).unwrap());
        assert_ne!(mutants_tmp, caller_tmp);
        assert!(mutants_tmp.starts_with(&caller_tmp));
        assert!(
            !mutants_tmp.exists(),
            "mutants TMPDIR still exists after {mode}: {}",
            mutants_tmp.display()
        );
        assert_eq!(caller_tmp_entries(&caller_tmp), Vec::<String>::new());
    }
}

#[test]
fn mutants_run_cleans_tmpdir_when_stopped_by_sigterm() {
    let (workspace, stand_in, caller_tmp) = mutants_workspace();
    let mut child = workspace
        .command(workspace.path().join("ci/mutants.sh"))
        .args(["run", "main"])
        .env("PATH", format!("{}:/usr/bin:/bin", stand_in.display()))
        .env("JUST", stand_in.join("just"))
        .env("TMPDIR", &caller_tmp)
        .env("CARGO_MUTANTS_MODE", "wait")
        .spawn()
        .unwrap();

    let ready = stand_in.join("ready");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready.exists() {
        assert!(
            Instant::now() < deadline,
            "stand-in cargo mutants did not start"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let pid = child.id().to_string();
    let killed = std::process::Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .unwrap();
    assert!(killed.success());
    let status = child.wait().unwrap();
    assert!(!status.success());

    let mutants_tmp =
        PathBuf::from(std::fs::read_to_string(stand_in.join("mutants-tmpdir")).unwrap());
    assert_ne!(mutants_tmp, caller_tmp);
    assert!(
        !mutants_tmp.exists(),
        "mutants TMPDIR still exists after SIGTERM: {}",
        mutants_tmp.display()
    );
    assert_eq!(caller_tmp_entries(&caller_tmp), Vec::<String>::new());
}
