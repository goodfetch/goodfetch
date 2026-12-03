use std::os::unix::fs::PermissionsExt as _;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::bail;

use super::{at_once, size_limit};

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
