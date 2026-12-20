//! The TLC job's own logic (ADR 0060): `xtask tlc fetch` keeps the pinned
//! pair of TLA+ tools only when each download's SHA-256 is its pin, so a
//! changed download fails the job before the deny. Its downloads come from a
//! local stand-in of their release host. `xtask affected` selects the job,
//! and the models a change reaches through their own files or the modules
//! they trace.

use rstest::rstest;

use crate::common::github::GitHub;
use crate::common::helpers::{commit_all, repository, value};
use crate::common::workspace::{Workspace, finding};

/// The SHA-256 of `TLA2TOOLS` and of `COMMUNITY_MODULES`, from `shasum -a 256`.
const TLA2TOOLS: &str = "stand-in tla2tools.jar";
const TLA2TOOLS_SHA256: &str = "e0829182c2c599608f165e38fa0416c094fb7ad4bbb5949eab3df602123158f9";
const COMMUNITY_MODULES: &str = "stand-in CommunityModules-deps.jar";
const COMMUNITY_MODULES_SHA256: &str =
    "81debe735be5448aee4addccfa418e815a9a57baecde7040b8856af26b27848a";

const TOOLS_FILE: &str = "test-support/models/tools.toml";

fn release_host() -> GitHub {
    GitHub::serving(&[
        ("/tla2tools.jar", TLA2TOOLS),
        ("/CommunityModules-deps.jar", COMMUNITY_MODULES),
    ])
}

/// A workspace whose tools file pins both stand-in downloads, the first at
/// `tla2tools_sha256`.
fn pinned(host: &GitHub, tla2tools_sha256: &str) -> Workspace {
    let workspace = Workspace::from_fixture("empty");
    let url = host.url();
    workspace.write(
        TOOLS_FILE,
        format!(
            "[[tool]]\nname = \"tla2tools.jar\"\nurl = \"{url}/tla2tools.jar\"\nsha256 = \"{tla2tools_sha256}\"\n\n\
             [[tool]]\nname = \"CommunityModules-deps.jar\"\nurl = \"{url}/CommunityModules-deps.jar\"\nsha256 = \"{COMMUNITY_MODULES_SHA256}\"\n"
        )
        .as_bytes(),
    );
    workspace
}

#[test]
fn fetch_keeps_each_download_whose_digest_is_its_pin() {
    let host = release_host();
    let workspace = pinned(&host, TLA2TOOLS_SHA256);

    let outcome = workspace.xtask(&["tlc", "fetch"]);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(
        (
            workspace.read("target/tla-tools/tla2tools.jar"),
            workspace.read("target/tla-tools/CommunityModules-deps.jar"),
        ),
        (
            Some(TLA2TOOLS.as_bytes().to_vec()),
            Some(COMMUNITY_MODULES.as_bytes().to_vec()),
        )
    );
}

#[test]
fn fetch_fails_on_a_download_whose_digest_differs_from_its_pin() {
    let host = release_host();
    let workspace = pinned(&host, COMMUNITY_MODULES_SHA256);

    let outcome = workspace.xtask(&["tlc", "fetch"]);

    assert_eq!(
        (
            outcome.code,
            outcome.findings(),
            workspace.read("target/tla-tools/tla2tools.jar")
        ),
        (1, vec![finding("digest-mismatch", "tla2tools.jar")], None)
    );
}

#[test]
fn fetch_downloads_nothing_when_each_kept_file_has_its_pinned_digest() {
    let host = release_host();
    let workspace = pinned(&host, TLA2TOOLS_SHA256);
    assert_eq!(workspace.xtask(&["tlc", "fetch"]).code, 0);
    let downloads = host.requests().len();

    let outcome = workspace.xtask(&["tlc", "fetch"]);

    assert_eq!(
        (outcome.code, host.requests().len()),
        (0, downloads),
        "{}",
        outcome.stderr
    );
}

#[test]
fn fetch_replaces_a_kept_file_whose_digest_differs_from_its_pin() {
    let host = release_host();
    let workspace = pinned(&host, TLA2TOOLS_SHA256);
    workspace.write("target/tla-tools/tla2tools.jar", b"a changed jar");

    let outcome = workspace.xtask(&["tlc", "fetch"]);

    assert_eq!(
        (
            outcome.code,
            workspace.read("target/tla-tools/tla2tools.jar")
        ),
        (0, Some(TLA2TOOLS.as_bytes().to_vec())),
        "{}",
        outcome.stderr
    );
}

/// The release of the repository that keeps a copy of the tools, as GitHub's
/// API lists it: asset 7 is `tla2tools.jar`, whose content GitHub serves by
/// redirecting to its storage, as `STORAGE` stands in for.
const RELEASE: &str = "/repos/goodfetch/goodfetch/releases/tags/tla-tools-1";
const RELEASE_LISTING: &str =
    r#"{"tag_name":"tla-tools-1","assets":[{"id":7,"name":"tla2tools.jar"}]}"#;
const ASSET: &str = "/repos/goodfetch/goodfetch/releases/assets/7";
const STORAGE: &str = "/storage/tla2tools.jar";

/// A stand-in of GitHub's API whose release lists asset 7, redirecting its
/// download to storage that serves `content`.
fn release_serving(content: &str) -> GitHub {
    GitHub::serving_with_redirects(
        &[(RELEASE, RELEASE_LISTING), (STORAGE, content)],
        &[(ASSET, STORAGE)],
    )
}

/// A workspace whose tools file pins `tla2tools.jar` as `asset` of the
/// repository's `tla-tools-1` release, at its stand-in's SHA-256.
fn pinned_to_release(asset: &str) -> Workspace {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(
        TOOLS_FILE,
        format!(
            "[[tool]]\nname = \"tla2tools.jar\"\n\
             release = {{ repository = \"goodfetch/goodfetch\", tag = \"tla-tools-1\", asset = \"{asset}\" }}\n\
             sha256 = \"{TLA2TOOLS_SHA256}\"\n"
        )
        .as_bytes(),
    );
    workspace
}

/// GitHub's storage answers a request that also carries the token with an
/// error, so the token goes to the API only, never across the redirect.
#[test]
fn fetch_downloads_a_release_asset_through_the_api_with_the_token() {
    let github = release_serving(TLA2TOOLS);
    let workspace = pinned_to_release("tla2tools.jar");

    let outcome = workspace.xtask_with_env(
        &["tlc", "fetch", "--api-url", github.url()],
        &[("GITHUB_TOKEN", "a-read-token".as_ref())],
    );

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let headers_at = |path: &str| {
        github
            .requests()
            .into_iter()
            .find(|request| request.path == path)
            .map(|request| (request.authorization, request.accept))
    };
    assert_eq!(
        (
            workspace.read("target/tla-tools/tla2tools.jar"),
            headers_at(ASSET),
            headers_at(STORAGE).map(|(authorization, _)| authorization),
        ),
        (
            Some(TLA2TOOLS.as_bytes().to_vec()),
            Some((
                Some("Bearer a-read-token".to_owned()),
                Some("application/octet-stream".to_owned())
            )),
            Some(None),
        )
    );
}

#[test]
fn fetch_fails_on_a_release_asset_whose_digest_differs_from_its_pin() {
    let github = release_serving("a rebuilt tla2tools.jar");
    let workspace = pinned_to_release("tla2tools.jar");

    let outcome = workspace.xtask(&["tlc", "fetch", "--api-url", github.url()]);

    assert_eq!(
        (
            outcome.code,
            outcome.findings(),
            workspace.read("target/tla-tools/tla2tools.jar")
        ),
        (1, vec![finding("digest-mismatch", "tla2tools.jar")], None)
    );
}

/// A release that does not exist, or that a missing token cannot see, and a
/// release without the pinned asset are told apart, so the finding names
/// what to create or correct.
#[rstest]
#[case::a_release_without_the_asset(true, "tla2tools-renamed.jar", "missing-asset")]
#[case::no_such_release(false, "tla2tools.jar", "missing-release")]
fn fetch_fails_on_a_release_asset_it_cannot_find(
    #[case] release_exists: bool,
    #[case] asset: &str,
    #[case] kind: &str,
) {
    let github = if release_exists {
        release_serving(TLA2TOOLS)
    } else {
        GitHub::serving(&[])
    };
    let workspace = pinned_to_release(asset);

    let outcome = workspace.xtask(&["tlc", "fetch", "--api-url", github.url()]);

    assert_eq!(
        (
            outcome.code,
            outcome.findings(),
            workspace.read("target/tla-tools/tla2tools.jar")
        ),
        (1, vec![finding(kind, "tla2tools.jar")], None)
    );
}

/// `xtask affected`'s `jobs` and `models` for one change of the `affected`
/// fixture, whose `fencing` model traces the engine's `lease.rs` and the
/// frontier's `claim/` folder, and whose `sample` model traces nothing.
fn selection_for(path: &str) -> (String, String) {
    let workspace = repository();
    workspace.write(path, b"\\* Changed.\n");
    commit_all(&workspace, "Change one file");

    let outcome = workspace.xtask(&["affected", "--base", "main", "--head", "change"]);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    (value(&outcome, "jobs"), value(&outcome, "models"))
}

#[rstest]
#[case::the_model_itself("test-support/models/fencing/Fencing.tla", r#"["tlc"]"#, "fencing")]
#[case::a_traced_file(
    "crates/goodfetch-engine/src/lease.rs",
    r#"["pre-merge","sinks","perf","tlc"]"#,
    "fencing"
)]
#[case::a_file_in_a_traced_folder(
    "crates/foxhound/goodfetch-frontier/src/claim/slice.rs",
    r#"["pre-merge","sinks","tlc"]"#,
    "fencing"
)]
#[case::the_pinned_tools("test-support/models/tools.toml", r#"["tlc"]"#, "fencing sample")]
#[case::the_trace_validation_template(
    "test-support/models/trace-validation/TraceValidation.tla",
    r#"["tlc"]"#,
    "fencing sample"
)]
fn change_selects_the_models_it_reaches(
    #[case] path: &str,
    #[case] jobs: &str,
    #[case] models: &str,
) {
    assert_eq!(selection_for(path), (jobs.to_owned(), models.to_owned()));
}

#[test]
fn change_reaching_no_model_selects_none() {
    assert_eq!(
        selection_for("crates/goodfetch-engine/src/lib.rs"),
        (r#"["pre-merge","sinks","perf"]"#.to_owned(), String::new())
    );
}

/// A model tracing a module that no longer exists, as after a rename, would
/// silently stop being selected: reading the models fails instead.
#[test]
fn a_model_tracing_a_path_that_does_not_exist_fails_the_selection() {
    let workspace = repository();
    workspace.git(&[
        "mv",
        "crates/goodfetch-engine/src/lease.rs",
        "crates/goodfetch-engine/src/leases.rs",
    ]);
    commit_all(&workspace, "Rename a traced module");

    let outcome = workspace.xtask(&["affected", "--base", "main", "--head", "change"]);

    assert_eq!(outcome.code, 2, "{}", outcome.stdout);
    assert!(
        outcome
            .stderr
            .contains("crates/goodfetch-engine/src/lease.rs"),
        "{}",
        outcome.stderr
    );
}

struct SimulationJustFixture {
    _dir: tempfile::TempDir,
    root: std::path::PathBuf,
    bash_exe: std::path::PathBuf,
    fake_xtask: std::path::PathBuf,
    fake_nextest: std::path::PathBuf,
    xtask_calls: std::path::PathBuf,
    nextest_calls: std::path::PathBuf,
}

fn bash_path(path: &std::path::Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn setup_simulation_just_workspace() -> SimulationJustFixture {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let formal_just = repo_root.join("ci/just/formal.just");
    let bash_exe = crate::bash_executable();

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    std::fs::create_dir_all(root.join("crates/fake-sim/tests/it/simulation")).unwrap();
    std::fs::create_dir_all(root.join(".config")).unwrap();
    std::fs::create_dir_all(root.join("ci")).unwrap();
    std::fs::create_dir_all(root.join("bin")).unwrap();

    std::fs::copy(
        repo_root.join(".config/nextest.toml"),
        root.join(".config/nextest.toml"),
    )
    .unwrap();
    std::fs::write(
        root.join("justfile"),
        format!(
            "set shell := [\"{}\", \"-euo\", \"pipefail\", \"-c\"]\n\
             test_profile := \"test\"\n\
             xtask_bin := \"\"\n\
             _xtask := if xtask_bin != \"\" {{ quote(xtask_bin) }} else {{ \"cargo run --quiet --bin xtask --\" }}\n\
             _just_xtask := if xtask_bin != \"\" {{ \"xtask_bin=\" + quote(xtask_bin) }} else {{ \"\" }}\n\
             import '{}'\n",
            bash_path(&bash_exe),
            bash_path(&formal_just)
        ),
    )
    .unwrap();

    let tool_sh = root.join("ci/tool.sh");
    std::fs::write(
        &tool_sh,
        "#!/usr/bin/env bash\nset -euo pipefail\nshift\nexec \"$@\"\n",
    )
    .unwrap();

    let xtask_calls = root.join("xtask-calls.log");
    let fake_xtask = root.join("bin/fake-xtask");
    std::fs::write(
        &fake_xtask,
        format!(
            "#!/usr/bin/env bash\nset -euo pipefail\nprintf '%s\\n' \"$*\" >> '{}'\n",
            bash_path(&xtask_calls)
        ),
    )
    .unwrap();

    let fake_cargo = root.join("bin/cargo");
    std::fs::write(
        &fake_cargo,
        "#!/usr/bin/env bash\n\
         set -euo pipefail\n\
         case \"${1:-}\" in\n\
           metadata) jq -nc --arg manifest \"$PWD/crates/fake-sim/Cargo.toml\" '{\"packages\":[{\"name\":\"fake-sim\",\"manifest_path\":$manifest}]}' ;;\n\
           nextest) printf '{}\\n' ;;\n\
           *) echo \"unexpected cargo invocation: $*\" >&2; exit 99 ;;\n\
         esac\n",
    )
    .unwrap();

    let nextest_calls = root.join("nextest-calls.log");
    let fake_nextest = root.join("bin/fake-nextest");
    std::fs::write(
        &fake_nextest,
        format!(
            "#!/usr/bin/env bash\n\
             set -euo pipefail\n\
             cfg=\"\"; prof=\"\"\n\
             while [[ $# -gt 0 ]]; do\n\
               case \"$1\" in\n\
                 --config-file) cfg=\"$2\"; shift 2 ;;\n\
                 --profile) prof=\"$2\"; shift 2 ;;\n\
                 *) shift ;;\n\
               esac\n\
             done\n\
             [[ -n $cfg && -f $cfg && -n $prof ]] || {{ echo \"missing cfg/prof\" >&2; exit 98; }}\n\
             grep -Fq \"[profile.$prof.junit]\" \"$cfg\" || {{ echo \"missing junit section\" >&2; exit 97; }}\n\
             printf '%s\\t%s\\t%s\\n' \"$GOODFETCH_TEST_SEED\" \"$prof\" \"$cfg\" >> '{}'\n\
             mkdir -p \"$GOODFETCH_MODEL_TRACES/sample\"\n\
             printf '{{\"seed\":%s}}\\n' \"$GOODFETCH_TEST_SEED\" > \"$GOODFETCH_MODEL_TRACES/sample/trace.ndjson\"\n\
             if [[ $GOODFETCH_TEST_SEED == 7 ]]; then exit 1; fi\n",
            bash_path(&nextest_calls)
        ),
    )
    .unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        for path in [&tool_sh, &fake_xtask, &fake_cargo, &fake_nextest] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    SimulationJustFixture {
        _dir: dir,
        root,
        bash_exe,
        fake_xtask,
        fake_nextest,
        xtask_calls,
        nextest_calls,
    }
}

#[test]
fn formal_just_simulation_runs_parallel_seeds_in_disjoint_trace_dirs_and_uses_xtask_var() {
    let fx = setup_simulation_just_workspace();
    let root = &fx.root;
    let mut path_entries = vec![root.join("bin")];
    if let Some(bash_dir) = fx
        .bash_exe
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
    {
        path_entries.push(bash_dir.to_path_buf());
    }
    if let Some(existing) = std::env::var_os("PATH") {
        path_entries.extend(std::env::split_paths(&existing));
    }
    let path_env = std::env::join_paths(path_entries).unwrap();
    let out = std::process::Command::new("just")
        .current_dir(root)
        .args([
            &format!("xtask_bin={}", bash_path(&fx.fake_xtask)),
            "simulation",
        ])
        .env("PATH", path_env)
        .env("GOODFETCH_REAL_CARGO_NEXTEST", bash_path(&fx.fake_nextest))
        .env("GOODFETCH_SIMULATION_JOBS", "4")
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("GOODFETCH_SWARM_T3")
        .env_remove("GOODFETCH_SWARM_BASE_SEED")
        .env_remove("GOODFETCH_TEST_QUARANTINE_FILE")
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "seed 7 failure must fail `just simulation`\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("fails from the seeds 7;"),
        "expected seed 7 failure diagnostic, got stderr:\n{stderr}"
    );

    // Every seed 1..=16 produced a disjoint trace file and received a distinct
    // nextest profile + config file so parallel seeds never race on junit.xml.
    for seed in 1..=16 {
        let trace = root.join(format!(
            "target/simulation/model-traces/seed-{seed}/sample/trace.ndjson"
        ));
        let body = std::fs::read_to_string(&trace)
            .unwrap_or_else(|e| panic!("missing trace for seed {seed}: {e}"));
        assert_eq!(body.trim(), format!("{{\"seed\":{seed}}}"));
    }

    let nextest_log = std::fs::read_to_string(&fx.nextest_calls).unwrap();
    let mut profiles = std::collections::BTreeSet::new();
    let mut configs = std::collections::BTreeSet::new();
    for line in nextest_log.lines() {
        let mut cols = line.split('\t');
        let _seed = cols.next().unwrap();
        profiles.insert(cols.next().unwrap().to_owned());
        configs.insert(cols.next().unwrap().to_owned());
    }
    assert_eq!(
        profiles.len(),
        16,
        "expected 16 disjoint profiles: {profiles:?}"
    );
    assert_eq!(
        configs.len(),
        16,
        "expected 16 disjoint nextest configs: {configs:?}"
    );

    // `tlc-fetch` and all 16 `tlc validate` calls ran via prebuilt `xtask_bin`
    // (never `cargo run --bin xtask`).
    let xtask_log = std::fs::read_to_string(&fx.xtask_calls).unwrap();
    let xtask_lines: Vec<&str> = xtask_log.lines().collect();
    assert!(
        xtask_lines.contains(&"tlc fetch"),
        "expected `tlc fetch` via forwarded xtask_bin, got:\n{xtask_log}"
    );
    let validate_count = xtask_lines
        .iter()
        .filter(|line| line.starts_with("tlc validate sample --trace "))
        .count();
    assert_eq!(
        validate_count, 16,
        "expected 16 `tlc validate` calls, got:\n{xtask_log}"
    );
}
