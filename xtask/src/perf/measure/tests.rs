use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::bail;

use crate::counts::{BENCH_FEATURE_UNIFIER_MANIFEST, BENCH_FEATURE_UNIFIER_PACKAGE};

use super::{at_once, cargo_bench, size_limit};

/// Once the base's build fails, the head's starts no further command, and
/// the build fails with the base's failure alone: the head stopped, it did
/// not fail.
#[test]
fn once_one_build_fails_the_other_starts_no_further_command() {
    let result = at_once(
        |_| -> anyhow::Result<()> { bail!("building the base's goodfetch-frontier/heap failed") },
        |builds| {
            let started = Instant::now();
            let mut commands = 0;
            while builds
                .run(
                    "head",
                    &mut Command::new("true"),
                    "building the head's target",
                )
                .is_ok()
            {
                commands += 1;
                if started.elapsed() > Duration::from_secs(10) {
                    bail!("the head ran {commands} commands after the base failed");
                }
            }
            Ok(())
        },
    );

    let error = result.unwrap_err();
    assert_eq!(
        format!("{error:#}"),
        "building the base's goodfetch-frontier/heap failed"
    );
}

fn relative_from_cwd(target: &Path) -> PathBuf {
    let cwd = std::env::current_dir().expect("invariant: process has a current directory");
    let mut relative = PathBuf::new();
    for component in cwd.components() {
        if matches!(component, Component::Normal(_)) {
            relative.push("..");
        }
    }
    let stripped = target
        .strip_prefix("/")
        .expect("invariant: unix temp path is absolute");
    relative.push(stripped);
    relative
}

fn write_fake_size_limit(root: &Path) {
    let bin = root.join("node_modules/.bin");
    std::fs::create_dir_all(&bin).expect("invariant: create fake node_modules/.bin");
    let script = bin.join("size-limit");
    std::fs::write(
        &script,
        "#!/bin/sh\nset -e\ntest -f node_modules/.bin/size-limit\nprintf '[{\"name\":\"collie\",\"size\":100}]\\n'\n",
    )
    .expect("invariant: write fake size-limit");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("invariant: chmod fake size-limit");
}

#[test]
fn size_limit_links_node_modules_from_relative_root() {
    let temp = tempfile::tempdir().expect("invariant: tempdir");
    write_fake_size_limit(temp.path());
    let base = temp.path().join("base");
    std::fs::create_dir_all(&base).expect("invariant: create base dir");
    let rel_root = relative_from_cwd(temp.path());
    let rel_base = rel_root.join("base");
    let report = temp.path().join("size-base.json");

    let written = size_limit(&rel_root, &rel_base, &report)
        .expect("size_limit should succeed with a relative workspace root");
    assert_eq!(written, report);
    let target = std::fs::read_link(base.join("node_modules"))
        .expect("base/node_modules should be a symlink");
    assert!(
        target.is_absolute(),
        "symlink target should be absolute, got {}",
        target.display()
    );
}

#[test]
fn size_limit_replaces_stale_self_loop_symlink() {
    let temp = tempfile::tempdir().expect("invariant: tempdir");
    write_fake_size_limit(temp.path());
    let base = temp.path().join("base");
    std::fs::create_dir_all(&base).expect("invariant: create base dir");
    std::os::unix::fs::symlink("./node_modules", base.join("node_modules"))
        .expect("invariant: seed stale self-loop symlink");
    let rel_root = relative_from_cwd(temp.path());
    let rel_base = rel_root.join("base");
    let report = temp.path().join("size-base.json");

    let written = size_limit(&rel_root, &rel_base, &report)
        .expect("size_limit should replace a stale self-loop symlink");
    assert_eq!(written, report);
    let body = std::fs::read_to_string(&report).expect("invariant: read report");
    assert!(body.contains("\"collie\""), "unexpected report: {body}");
}

/// When one side fails while the other has an in-flight child (`sleep 60`),
/// `at_once` kills the sibling's process group immediately (well under 2 s)
/// and surfaces only the failing side's error.
#[cfg(unix)]
#[test]
fn at_once_kills_in_flight_sibling_when_the_other_side_fails() {
    let temp = tempfile::tempdir().expect("invariant: tempdir");
    let started_marker = temp.path().join("sibling-started");
    let marker_for_head = started_marker.clone();
    let marker_for_base = started_marker.clone();

    let result = at_once(
        move |_| -> anyhow::Result<()> {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !marker_for_base.exists() {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for sibling sleep process to start"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            bail!("base build failed immediately");
        },
        move |builds| {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "touch \"$1\" && exec sleep 60", "sh"])
                .arg(&marker_for_head);
            builds.run("head", &mut cmd, "long-running head build")
        },
    );

    let elapsed_after_marker = started_marker
        .metadata()
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|mtime| mtime.elapsed().ok())
        .unwrap_or_default();
    assert!(
        elapsed_after_marker < Duration::from_secs(2),
        "in-flight sibling took {elapsed_after_marker:?} to terminate after failure (limit 2 s)"
    );
    let error = result.unwrap_err();
    assert_eq!(format!("{error:#}"), "base build failed immediately");
}

/// When both sides fail independently (without one being cancelled by the
/// other), `at_once` reports both failures.
#[test]
fn when_both_sides_fail_independently_each_failure_is_reported() {
    let barrier = std::sync::Barrier::new(2);
    let result = at_once(
        |_| -> anyhow::Result<()> {
            barrier.wait();
            bail!("base failed")
        },
        |_| -> anyhow::Result<()> {
            barrier.wait();
            bail!("head failed")
        },
    );

    let message = format!("{:#}", result.unwrap_err());
    assert!(message.contains("both builds failed:"), "{message}");
    assert!(message.contains("base failed"), "{message}");
    assert!(message.contains("head failed"), "{message}");
}

/// `cargo_bench` selects `BENCH_FEATURE_UNIFIER_PACKAGE` alongside the target
/// crate when the workspace contains it, so `[head]` reuses `counts --deep`'s
/// warm `--profile bench` artifacts, and omits it in minimal workspaces that
/// do not contain the unifier crate.
#[test]
fn cargo_bench_includes_feature_unifier_when_present_in_workspace() {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("invariant: xtask has workspace parent");
    let cmd = cargo_bench(
        OsStr::new("cargo"),
        workspace_root,
        &workspace_root.join("target"),
        "goodfetch-engine/instructions",
    );
    let args: Vec<&OsStr> = cmd.get_args().collect();
    let packages: Vec<String> = args
        .windows(2)
        .filter(|pair| pair[0] == OsStr::new("--package"))
        .map(|pair| pair[1].to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        packages,
        vec![
            "goodfetch-engine".to_owned(),
            BENCH_FEATURE_UNIFIER_PACKAGE.to_owned()
        ],
        "cargo_bench must include {BENCH_FEATURE_UNIFIER_PACKAGE} in workspace: {args:?}"
    );

    let minimal = tempfile::tempdir().expect("invariant: tempdir");
    let minimal_cmd = cargo_bench(
        OsStr::new("cargo"),
        minimal.path(),
        &minimal.path().join("target"),
        "goodfetch-frontier/instructions",
    );
    let minimal_args: Vec<&OsStr> = minimal_cmd.get_args().collect();
    let minimal_packages: Vec<String> = minimal_args
        .windows(2)
        .filter(|pair| pair[0] == OsStr::new("--package"))
        .map(|pair| pair[1].to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        minimal_packages,
        vec!["goodfetch-frontier".to_owned()],
        "minimal workspace without {BENCH_FEATURE_UNIFIER_MANIFEST} must omit unifier: {minimal_args:?}"
    );
}
