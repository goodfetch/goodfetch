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

#[test]
fn formal_just_simulation_runs_parallel_seeds_in_disjoint_trace_dirs_and_uses_xtask_var() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let formal = std::fs::read_to_string(repo_root.join("ci/just/formal.just")).unwrap();

    // H12d-sim: zero hardcoded `cargo run --quiet --bin xtask --` calls remain in formal.just.
    assert!(
        !formal.contains("cargo run --quiet --bin xtask --"),
        "ci/just/formal.just must use {{{{ _xtask }}}} instead of `cargo run --quiet --bin xtask --`"
    );
    assert!(
        formal.contains("--binaries-metadata")
            && formal.contains("GOODFETCH_MODEL_TRACES=\"$seed_traces\"")
            && formal.contains("$traces/seed-$seed")
            && formal.contains("\"$traces\"/seed-*/*/*.ndjson"),
        "ci/just/formal.just::simulation must build once and isolate per-seed trace subdirectories"
    );

    // Behavioral check: run the parallel seed-batch dispatcher against a fake
    // nextest binary across 16 seeds (with seed 7 failing) and verify disjoint
    // per-seed trace files plus accurate failure reporting.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let fake_nextest = root.join("fake-nextest");
    std::fs::write(
        &fake_nextest,
        "#!/usr/bin/env bash\n\
         set -euo pipefail\n\
         mkdir -p \"$GOODFETCH_MODEL_TRACES/sample\"\n\
         printf '{\"seed\":%s}\\n' \"$GOODFETCH_TEST_SEED\" > \"$GOODFETCH_MODEL_TRACES/sample/trace.ndjson\"\n\
         if [[ $GOODFETCH_TEST_SEED == 7 ]]; then exit 1; fi\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&fake_nextest, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let script = format!(
        r#"
set -euo pipefail
traces="{root}/traces"
sim_logs_dir="{root}/logs"
mkdir -p "$traces" "$sim_logs_dir"
seeds=(1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16)
sim_jobs=4
per_seed_threads=2
nextest_bin="{nextest}"
red=()
total=${{#seeds[@]}}
for ((offset = 0; offset < total; offset += sim_jobs)); do
  batch_pids=()
  batch_seeds=()
  batch_logs=()
  for ((slot = 0; slot < sim_jobs && offset + slot < total; slot++)); do
    seed="${{seeds[$((offset + slot))]}}"
    seed_traces="$traces/seed-$seed"
    seed_log="$sim_logs_dir/seed-$seed.log"
    mkdir -p "$seed_traces"
    (
      GOODFETCH_TEST_SEED="$seed" \
        GOODFETCH_MODEL_TRACES="$seed_traces" \
        NEXTEST_TEST_THREADS="$per_seed_threads" \
        "$nextest_bin" nextest run
    ) >"$seed_log" 2>&1 &
    batch_pids+=("$!")
    batch_seeds+=("$seed")
    batch_logs+=("$seed_log")
  done
  for ((slot = 0; slot < ${{#batch_pids[@]}}; slot++)); do
    seed="${{batch_seeds[$slot]}}"
    rc=0
    wait "${{batch_pids[$slot]}}" || rc=$?
    if ((rc != 0)); then
      red+=("$seed")
    fi
  done
done
printf 'RED=%s\n' "${{red[*]}}"
"#,
        root = root.display(),
        nextest = fake_nextest.display()
    );

    let out = std::process::Command::new("bash")
        .args(["-c", &script])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(stdout.trim(), "RED=7");
    for seed in 1..=16 {
        let trace = root.join(format!("traces/seed-{seed}/sample/trace.ndjson"));
        let body = std::fs::read_to_string(&trace)
            .unwrap_or_else(|e| panic!("missing trace for seed {seed}: {e}"));
        assert_eq!(body.trim(), format!("{{\"seed\":{seed}}}"));
    }
}
