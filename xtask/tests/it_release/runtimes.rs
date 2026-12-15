//! Seam A of #412: the runtime matrix `ci/runtimes.toml` held to ADR 0069's
//! placement. A runtime the ADR lists that is missing, or a runtime in a
//! suite the ADR does not run it in, fails the check; so does a pin that
//! does not match its line, and a job step that names no set or installs no
//! runtime of one. Both `xtask runtimes export` and `ci/host/runtimes.sh`
//! read the matrix via TOML parsing rather than line-oriented text scraping.

use rstest::rstest;

use crate::common::workspace::{Workspace, finding, repo_root};

const FILE: &str = "ci/runtimes.toml";
const KIND: &str = "runtime-matrix";

/// The fixture's matrix with `id` gone: its runtime's line, and its place in
/// every set.
fn without(workspace: &Workspace, id: &str) {
    let text = workspace.read_text(FILE);
    let kept: Vec<String> = text
        .lines()
        .filter(|line| {
            !line.starts_with(&format!("{id} = {{")) && !line.starts_with(&format!("\"{id}\" = {{"))
        })
        .map(|line| {
            line.replace(&format!(", \"{id}\""), "")
                .replace(&format!("\"{id}\", "), "")
        })
        .collect();
    workspace.write(FILE, format!("{}\n", kept.join("\n")).as_bytes());
}

/// The fixture's matrix with the set `name` holding `ids`.
fn with_set(workspace: &Workspace, name: &str, ids: &[&str]) {
    let text = workspace.read_text(FILE);
    let line = text
        .lines()
        .find(|line| line.starts_with(&format!("{name} = [")))
        .unwrap();
    let quoted: Vec<String> = ids.iter().map(|id| format!("\"{id}\"")).collect();
    workspace.edit(FILE, line, &format!("{name} = [{}]", quoted.join(", ")));
}

#[test]
fn the_matrix_adr_0069_places_passes() {
    let workspace = Workspace::from_fixture("runtimes");

    let outcome = workspace.xtask(&["runtimes"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0);
}

/// Each case removes a runtime and names the one the check says is missing:
/// any Bun line, or the very line ADR 0069 and the manifests require.
#[rstest]
#[case::the_oldest_supported_node_line("node-24", "node-24")]
#[case::bun("bun-1", "bun")]
#[case::deno_2("deno-2", "deno-2")]
#[case::workerd("workerd", "workerd")]
#[case::vercels_edge_runtime("vercel-edge", "vercel-edge")]
#[case::a_cpython_line_between_the_ends("cpython-3.12", "cpython-3.12")]
#[case::the_oldest_supported_cpython_line("cpython-3.11", "cpython-3.11")]
#[case::the_free_threaded_build("cpython-3.14t", "cpython-3.14t")]
fn a_missing_runtime_fails(#[case] id: &str, #[case] missing: &str) {
    let workspace = Workspace::from_fixture("runtimes");
    without(&workspace, id);

    let outcome = workspace.xtask(&["runtimes"]);

    assert!(
        outcome
            .findings()
            .contains(&finding(KIND, &format!("{FILE}#{missing}"))),
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1);
}

#[rstest]
#[case::pre_merge_on_the_oldest_node_line("pre-merge", &["node-24", "cpython-3.14"])]
#[case::pre_merge_on_the_oldest_cpython("pre-merge", &["node-26", "cpython-3.11"])]
#[case::pre_merge_with_bun("pre-merge", &["node-26", "bun-1", "cpython-3.14"])]
#[case::linux_x64_without_a_middle_line("release-linux-x64-gnu", &["node-24", "node-26", "bun-1", "deno-2", "workerd", "vercel-edge", "cpython-3.11", "cpython-3.14", "cpython-3.14t"])]
#[case::linux_without_free_threading("release-linux", &["node-24", "node-26", "bun-1", "deno-2", "cpython-3.11", "cpython-3.14"])]
#[case::linux_without_deno("release-linux", &["node-24", "node-26", "bun-1", "cpython-3.11", "cpython-3.14", "cpython-3.14t"])]
#[case::other_platforms_with_free_threading("release-other", &["node-24", "node-26", "bun-1", "deno-2", "cpython-3.11", "cpython-3.14", "cpython-3.14t"])]
#[case::other_platforms_with_a_middle_line("release-other", &["node-24", "node-26", "bun-1", "deno-2", "cpython-3.11", "cpython-3.13", "cpython-3.14"])]
#[case::other_platforms_with_an_edge_runtime("release-other", &["node-24", "node-26", "bun-1", "deno-2", "workerd", "cpython-3.11", "cpython-3.14"])]
#[case::nightly_with_a_gil_build("nightly", &["cpython-3.14", "cpython-3.14t"])]
#[case::a_runtime_that_is_not_one("nightly", &["cpython-3.14t", "cpython-3.15t"])]
fn a_runtime_in_the_wrong_suite_fails(#[case] set: &str, #[case] ids: &[&str]) {
    let workspace = Workspace::from_fixture("runtimes");
    with_set(&workspace, set, ids);

    let outcome = workspace.xtask(&["runtimes"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(KIND, &format!("{FILE}#{set}"))]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn a_missing_set_fails() {
    let workspace = Workspace::from_fixture("runtimes");
    let text = workspace.read_text(FILE);
    let line = text
        .lines()
        .find(|line| line.starts_with("nightly = ["))
        .unwrap();
    workspace.edit(FILE, line, "");

    let outcome = workspace.xtask(&["runtimes"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(KIND, &format!("{FILE}#nightly"))]
    );
    assert_eq!(outcome.code, 1);
}

#[rstest]
#[case::a_pin_of_another_line(
    "node-26 = { version = \"26.13.0\", lts = true }",
    "node-26 = { version = \"24.19.0\", lts = true }",
    "node-26"
)]
#[case::no_pin("deno-2 = { version = \"2.9.7\" }", "deno-2 = {}", "deno-2")]
#[case::an_unknown_field(
    "bun-1 = { version = \"1.4.2\" }",
    "bun-1 = { version = \"1.4.2\", canary = true }",
    "bun-1"
)]
#[case::a_node_line_below_package_jsons_engines(
    "node-24 = { version = \"24.19.0\", lts = true }",
    "node-24 = { version = \"24.19.0\", lts = true }\nnode-22 = { version = \"22.22.0\", lts = true }",
    "node-22"
)]
#[case::an_id_of_no_runtime("workerd = {}", "workerd = {}\nminiflare-4 = {}", "miniflare-4")]
fn a_runtime_that_is_not_pinned_to_its_line_fails(
    #[case] from: &str,
    #[case] to: &str,
    #[case] id: &str,
) {
    let workspace = Workspace::from_fixture("runtimes");
    workspace.edit(FILE, from, to);

    let outcome = workspace.xtask(&["runtimes"]);

    assert!(
        outcome
            .findings()
            .contains(&finding(KIND, &format!("{FILE}#{id}"))),
        "{}",
        outcome.stdout
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn multiline_matrix_passes_and_exports_via_toml_parser() {
    let workspace = Workspace::from_fixture("runtimes");
    workspace.edit(
        FILE,
        "nightly = [\"cpython-3.14t\"]",
        "nightly = [\n  \"cpython-3.14t\",\n]",
    );
    workspace.edit(FILE, "bun-1 = { version = \"1.4.2\" }\n", "");
    workspace.edit(
        FILE,
        "[sets]",
        "[runtimes.bun-1]\nversion = \"1.4.2\"\n\n[sets]",
    );

    let check = workspace.xtask(&["runtimes"]);
    assert_eq!(check.findings(), vec![], "{}", check.stderr);
    assert_eq!(check.code, 0);

    let ids = workspace.xtask(&["runtimes", "export", "ids", "nightly"]);
    assert_eq!(ids.code, 0, "{}", ids.stderr);
    assert_eq!(ids.stdout, "cpython-3.14t\n");

    let version = workspace.xtask(&["runtimes", "export", "version", "bun-1"]);
    assert_eq!(version.code, 0, "{}", version.stderr);
    assert_eq!(version.stdout, "1.4.2\n");

    let unpinned = workspace.xtask(&["runtimes", "export", "version", "workerd"]);
    assert_eq!(unpinned.code, 0, "{}", unpinned.stderr);
    assert_eq!(unpinned.stdout, "");

    let outputs = workspace.xtask(&["runtimes", "export", "outputs", "pre-merge"]);
    assert_eq!(outputs.code, 0, "{}", outputs.stderr);
    assert_eq!(outputs.stdout, "node-26=26.13.0\ncpython-3.14=3.14.2\n");

    let missing_set = workspace.xtask(&["runtimes", "export", "ids", "no-such-set"]);
    assert_eq!(missing_set.code, 2, "{}", missing_set.stdout);
}

#[rstest]
#[case::via_xtask(true)]
#[case::via_python_fallback(false)]
fn runtimes_shell_script_exports_multiline_toml(#[case] use_xtask: bool) {
    let workspace = Workspace::from_fixture("runtimes");
    workspace.edit(
        FILE,
        "nightly = [\"cpython-3.14t\"]",
        "nightly = [\n  \"cpython-3.14t\",\n]",
    );
    workspace.edit(
        FILE,
        "pre-merge = [\"node-26\", \"cpython-3.14\"]",
        "pre-merge = [\n  \"node-26\",\n  \"cpython-3.14\",\n]",
    );
    let script_src = std::fs::read(repo_root().join("ci/host/runtimes.sh")).unwrap();
    workspace.write("ci/host/runtimes.sh", &script_src);

    let run = |args: &[&str]| {
        let mut command = workspace.command("bash");
        command
            .arg(workspace.path().join("ci/host/runtimes.sh"))
            .args(args)
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env_remove("CARGO_TARGET_DIR");
        if use_xtask {
            command.env("GOODFETCH_XTASK_BIN", env!("CARGO_BIN_EXE_xtask"));
        } else {
            command.env_remove("GOODFETCH_XTASK_BIN");
        }
        command.output().unwrap()
    };

    let ids = run(&["ids", "nightly"]);
    assert!(
        ids.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&ids.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&ids.stdout), "cpython-3.14t\n");

    let version = run(&["version", "node-26"]);
    assert!(version.status.success());
    assert_eq!(String::from_utf8_lossy(&version.stdout), "26.13.0\n");

    let unpinned = run(&["version", "workerd"]);
    assert!(unpinned.status.success());
    assert_eq!(String::from_utf8_lossy(&unpinned.stdout), "");

    let outputs = run(&["outputs", "pre-merge"]);
    assert!(outputs.status.success());
    assert_eq!(
        String::from_utf8_lossy(&outputs.stdout),
        "node-26=26.13.0\ncpython-3.14=3.14.2\n"
    );

    let unknown = run(&["ids", "no-such-set"]);
    assert_eq!(unknown.status.code(), Some(2));
}

#[rstest]
#[case::via_xtask(true)]
#[case::via_python_fallback(false)]
fn runtimes_shell_script_emits_lf_only_and_passes_shellcheck(#[case] use_xtask: bool) {
    let workspace = Workspace::from_fixture("runtimes");
    let crlf_toml = workspace.read_text(FILE).replace('\n', "\r\n");
    workspace.write(FILE, crlf_toml.as_bytes());
    let script_path = repo_root().join("ci/host/runtimes.sh");
    let script_src = std::fs::read(&script_path).unwrap();
    let script_text = std::str::from_utf8(&script_src).unwrap();
    assert!(
        script_text.contains("sys.stdout.reconfigure(newline=\"\\n\")"),
        "ci/host/runtimes.sh Python fallback must force LF stdout on Windows"
    );
    workspace.write("ci/host/runtimes.sh", &script_src);

    let run = |args: &[&str]| {
        let mut command = workspace.command("bash");
        command
            .arg(workspace.path().join("ci/host/runtimes.sh"))
            .args(args)
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env_remove("CARGO_TARGET_DIR");
        if use_xtask {
            command.env("GOODFETCH_XTASK_BIN", env!("CARGO_BIN_EXE_xtask"));
        } else {
            command.env_remove("GOODFETCH_XTASK_BIN");
        }
        command.output().unwrap()
    };

    let assert_lf = |args: &[&str], expected: &str| {
        let out = run(args);
        assert!(
            out.status.success(),
            "args={args:?} stderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !out.stdout.contains(&b'\r'),
            "args={args:?} emitted CR byte in {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
    };
    assert_lf(&["ids", "pre-merge"], "node-26\ncpython-3.14\n");
    assert_lf(&["version", "cpython-3.11"], "3.11.14\n");
    assert_lf(
        &["outputs", "pre-merge"],
        "node-26=26.13.0\ncpython-3.14=3.14.2\n",
    );

    let syntax = workspace
        .command("bash")
        .arg("-n")
        .arg(&script_path)
        .env("PATH", std::env::var_os("PATH").unwrap())
        .output()
        .unwrap();
    assert!(
        syntax.status.success(),
        "bash -n failed:\n{}",
        String::from_utf8_lossy(&syntax.stderr)
    );

    if let Ok(checked) = workspace
        .command("shellcheck")
        .arg(&script_path)
        .env("PATH", std::env::var_os("PATH").unwrap())
        .output()
    {
        assert!(
            checked.status.success(),
            "shellcheck failed:\n{}\n{}",
            String::from_utf8_lossy(&checked.stdout),
            String::from_utf8_lossy(&checked.stderr)
        );
    }
}

#[test]
fn a_job_that_installs_no_set_fails() {
    let workspace = Workspace::from_fixture("runtimes");
    workspace.edit(
        ".github/workflows/release-suite.yml",
        "runtimes: release-other",
        "runtimes: ends",
    );

    let outcome = workspace.xtask(&["runtimes"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(KIND, "release-suite.yml#windows")]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn a_runtime_the_job_steps_never_install_fails() {
    let workspace = Workspace::from_fixture("runtimes");
    workspace.edit(
        ".github/actions/host-tools/action.yml",
        "bun-version: ${{ steps.runtimes.outputs.bun-1 }}",
        "bun-version: latest",
    );
    workspace.edit(
        ".github/actions/host-tools/action.yml",
        "if: steps.runtimes.outputs.bun-1 != ''",
        "if: true",
    );

    let outcome = workspace.xtask(&["runtimes"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(KIND, ".github/actions/host-tools/action.yml#bun-1")]
    );
    assert_eq!(outcome.code, 1);
}
