//! The tool-version parity check (`ci/tool-versions.sh`, run by `just lint`):
//! every tool pinned in more than one place agrees across the CI image, the
//! Windows Wine container, the hosted host-tools action and its sibling files.

use std::path::Path;

use crate::common::workspace::{Workspace, repo_root};

const TOOL_VERSION_FILES: &[&str] = &[
    "ci/tool-versions.sh",
    "ci/image/Containerfile",
    "ci/windows/Containerfile",
    ".github/actions/host-tools/action.yml",
    "ci/host/runtimes.sh",
    "ci/runtimes.toml",
    "ci/alpine/image.toml",
    "package.json",
    "Cargo.toml",
    "pnpm-workspace.yaml",
    "ci/host/gitleaks.sh",
    "ci/host/osv-scanner.sh",
    "ci/sanitizer-toolchain.toml",
    "proving-ground/deploy/deploy.sh",
    "ci/integration-accounts.sh",
];

fn copy_tool_version_inputs(workspace: &Workspace) {
    let root = repo_root();
    for relative in TOOL_VERSION_FILES {
        let source = root.join(relative);
        let destination = workspace.path().join(relative);
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::copy(&source, &destination)
            .unwrap_or_else(|error| panic!("copy {}: {error}", source.display()));
    }
}

fn run_tool_versions(workspace: &Workspace) -> std::process::Output {
    let script = workspace.path().join("ci/tool-versions.sh");
    workspace
        .command("bash")
        .arg(script)
        .env("PATH", std::env::var_os("PATH").unwrap())
        .output()
        .unwrap()
}

fn replace_in_file(path: &Path, from: &str, to: &str) {
    let original = std::fs::read_to_string(path).unwrap();
    assert!(
        original.contains(from),
        "expected {from:?} in {}",
        path.display()
    );
    let updated = original.replacen(from, to, 1);
    std::fs::write(path, updated).unwrap();
}

#[test]
fn aligned_repository_pins_pass_tool_versions_check() {
    let workspace = Workspace::from_fixture("empty");
    copy_tool_version_inputs(&workspace);

    let output = run_tool_versions(&workspace);

    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn divergent_windows_containerfile_nextest_pin_fails_tool_versions_check() {
    let workspace = Workspace::from_fixture("empty");
    copy_tool_version_inputs(&workspace);

    let windows_containerfile = workspace.path().join("ci/windows/Containerfile");
    let contents = std::fs::read_to_string(&windows_containerfile).unwrap();
    let pin_line = contents
        .lines()
        .find(|line| line.starts_with("ARG NEXTEST_VERSION="))
        .expect("ci/windows/Containerfile declares ARG NEXTEST_VERSION")
        .to_owned();
    replace_in_file(
        &windows_containerfile,
        &pin_line,
        "ARG NEXTEST_VERSION=0.0.1",
    );

    let output = run_tool_versions(&workspace);
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(
        !output.status.success(),
        "expected ci/tool-versions.sh to fail when ci/windows/Containerfile diverges; stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("error[tool-versions]") && stdout.contains("ci/windows/Containerfile"),
        "expected error[tool-versions] naming ci/windows/Containerfile, got:\n{stdout}"
    );
}
