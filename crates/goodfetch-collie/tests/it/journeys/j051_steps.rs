//! Shared runner for J-051 (`J-051@cli` and `J-051@foxhound-cli`, ADRs 0033,
//! 0063 and 0094; ticket #1036).
#![expect(
    clippy::disallowed_methods,
    reason = "test-only Journey helper runs synchronously on the test thread, never an async worker"
)]

use std::fmt::Write as _;
use std::path::Path;

use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{
    BROWSERS_PATH_VARIABLE, JourneyRun, ProvingGroundDescription, Tool, browser_cache, cli, tools,
};
use serde_json::{Value, json};

const RUN_ID: &str = "j051-plugin-resume";
const PLUGIN_NAME: &str = "kettle";
const DIGEST_V1: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const DIGEST_V2: &str = "sha256:2222222222222222222222222222222222222222222222222222222222222222";

/// Runs J-051's four steps and two expectations on `run`, shared between
/// `J-051@cli` (Collie) and `J-051@foxhound-cli` (Foxhound).
///
/// # Panics
///
/// Panics if any CLI invocation or assertion fails.
#[expect(
    clippy::too_many_lines,
    reason = "a Journey variant helper runs its steps and checks in catalog order (TESTING.md, Journeys)"
)]
pub(super) fn run_plugin_resume_journey<C>(run: &mut JourneyRun<C>) {
    let layout = HomeLayout::of(run.env().home());
    let policy_path = layout.operator_policy();
    let proving_ground = run
        .proving_ground()
        .expect("J-051 has a Proving ground")
        .description()
        .clone();
    let scripted_bin = std::fs::read(
        tools()
            .expect("invariant: test tools manifest loads")
            .path(Tool::ScriptedPlugin)
            .expect("goodfetch-scripted-plugin is built"),
    )
    .expect("invariant: scripted plugin binary reads");

    let mut refused_exit: Option<i32> = None;
    let mut refused_body = Value::Null;
    let mut resumed_body = Value::Null;
    let mut audit_entries: Vec<Value> = Vec::new();

    run.step(
        "Install and approve a third-party Plugin, start a run that uses it, and pause the run",
        |run| {
            place_plugin_in_store(run.env().home(), "1.0.0", DIGEST_V1, &scripted_bin);
            write_resume_policy(&policy_path, &proving_ground);

            let cache = browser_cache(run.env()).expect("Chrome for Testing is installed");
            let cache_str = cache.to_string_lossy().into_owned();
            let product_url = run
                .proving_ground()
                .expect("J-051 has a Proving ground")
                .url("extraction.test", "/markdown/mixed/product");

            let started_daemon = cli(run.env(), run.engine())
                .env(BROWSERS_PATH_VARIABLE, &cache_str)
                .args(["daemon", "start", "--json"])
                .run()
                .expect("invariant: daemon start runs");
            assert_eq!(started_daemon.exit, Some(0), "{started_daemon:?}");

            let _ = cli_ok_json(
                run,
                &["run", "start", "--run-id", RUN_ID, "--daemon", "--json"],
            );
            let page = cli_ok_json(
                run,
                &[
                    "run",
                    "new-page",
                    RUN_ID,
                    "--set",
                    "content.extractor=kettle",
                    "--daemon",
                    "--json",
                ],
            );
            let page_id = page["page_id"].as_str().expect("page_id string").to_owned();
            let _ = cli_ok_json(
                run,
                &[
                    "page",
                    "goto",
                    &page_id,
                    "--url",
                    &product_url,
                    "--daemon",
                    "--json",
                ],
            );
            let formats = cli_ok_json(
                run,
                &[
                    "page",
                    "formats",
                    &page_id,
                    "--formats",
                    r#"{"text":true}"#,
                    "--daemon",
                    "--json",
                ],
            );
            assert_eq!(formats["text"], json!("Kettle resume text"), "{formats}");
            let pause_out = cli(run.env(), run.engine())
                .args(["run", "pause", RUN_ID, "--daemon", "--json"])
                .run()
                .expect("invariant: run pause runs");
            assert!(
                matches!(pause_out.exit, Some(0 | 20)),
                "run pause exited unexpectedly: {:?}\nstderr={}",
                pause_out.exit,
                pause_out.stderr
            );
            let paused: Value =
                serde_json::from_str(&pause_out.stdout).expect("invariant: run pause JSON parses");
            assert_eq!(paused["lifecycle"], json!("stopped"), "{paused}");
        },
    );

    run.step(
        "Replace the third-party Plugin in the store with a version carrying a different image index digest",
        |run| {
            let plugin_root = run.env().home().join("plugins").join(PLUGIN_NAME);
            std::fs::remove_dir_all(&plugin_root)
                .expect("invariant: old plugin folder removes");
            place_plugin_in_store(run.env().home(), "2.0.0", DIGEST_V2, &scripted_bin);
        },
    );

    run.step(
        "Try to resume the run with `run start --run-id <id>`",
        |run| {
            let output = cli(run.env(), run.engine())
                .args(["run", "start", "--run-id", RUN_ID, "--daemon", "--json"])
                .run()
                .expect("invariant: refused run start executes");
            refused_exit = output.exit;
            let raw = if output.stdout.trim().is_empty() {
                &output.stderr
            } else {
                &output.stdout
            };
            refused_body = serde_json::from_str(raw).unwrap_or_else(|err| {
                panic!(
                    "expected JSON error body ({err}); stdout={} stderr={}",
                    output.stdout, output.stderr
                )
            });
        },
    );

    run.step(
        "Resume the run with `run start --run-id <id> --accept-plugin-change <name>` and finish it",
        |run| {
            resumed_body = cli_ok_json(
                run,
                &[
                    "run",
                    "start",
                    "--run-id",
                    RUN_ID,
                    "--accept-plugin-change",
                    PLUGIN_NAME,
                    "--daemon",
                    "--json",
                ],
            );
            let _ = cli_ok_json(run, &["run", "finish", RUN_ID, "--daemon", "--json"]);
            let audit_out = cli(run.env(), run.engine())
                .args(["audit", "export", "--daemon", "--json"])
                .run()
                .expect("invariant: audit export runs");
            assert_eq!(
                audit_out.exit,
                Some(0),
                "audit export failed: stdout={} stderr={}",
                audit_out.stdout,
                audit_out.stderr
            );
            audit_entries = parse_audit_entries(&audit_out.stdout);
            let stop_daemon = cli(run.env(), run.engine())
                .args(["daemon", "stop", "--json"])
                .run()
                .expect("invariant: daemon stop runs");
            assert_eq!(stop_daemon.exit, Some(0), "{stop_daemon:?}");
        },
    );

    run.check(
        "The first resume is refused with `plugin_changed` whose `fix` names `--accept-plugin-change`",
        |_| {
            assert_ne!(refused_exit, Some(0), "{refused_body}");
            let code = refused_body["error"]["code"]
                .as_str()
                .or_else(|| refused_body["code"].as_str())
                .or_else(|| refused_body["error"]["data"]["code"].as_str());
            assert_eq!(code, Some("plugin_changed"), "{refused_body}");
            let fix = refused_body["error"]["fix"]
                .as_str()
                .or_else(|| refused_body["details"]["fix"].as_str())
                .or_else(|| refused_body["error"]["data"]["details"]["fix"].as_str())
                .unwrap_or_default();
            assert!(
                fix.contains("--accept-plugin-change"),
                "expected `--accept-plugin-change` in fix: {refused_body}"
            );
        },
    );

    run.check(
        "The second resume succeeds and records the accepted change in the run's state and in the Audit log (`plugin_change_accepted`)",
        |run| {
            assert_eq!(resumed_body["run_id"], json!(RUN_ID), "{resumed_body}");

            let run_sqlite = HomeLayout::of(run.env().home()).run_file(RUN_ID);
            let connection = rusqlite::Connection::open(&run_sqlite)
                .unwrap_or_else(|err| panic!("open {}: {err}", run_sqlite.display()));
            let rows: Vec<(String, String, Option<String>)> = connection
                .prepare(
                    "SELECT plugin, previous_digest, new_digest \
                     FROM plugin_change_acceptances ORDER BY run_epoch, plugin",
                )
                .expect("prepare plugin_change_acceptances")
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .expect("query plugin_change_acceptances")
                .map(|row| row.expect("row reads"))
                .collect();
            assert_eq!(
                rows,
                vec![(
                    PLUGIN_NAME.to_owned(),
                    DIGEST_V1.to_owned(),
                    Some(DIGEST_V2.to_owned()),
                )],
                "expected plugin_change_acceptances row in run.sqlite"
            );

            assert!(
                audit_entries.iter().any(|entry| {
                    entry["kind"] == json!("plugin_change_accepted")
                        && entry["details"]["plugin"] == json!(PLUGIN_NAME)
                        && entry["details"]["previous_digest"] == json!(DIGEST_V1)
                        && entry["details"]["new_digest"] == json!(DIGEST_V2)
                }),
                "expected `plugin_change_accepted` in Audit log: {audit_entries:?}"
            );
        },
    );
}

fn place_plugin_in_store(home: &Path, version: &str, digest: &str, scripted_bin: &[u8]) {
    let plugin_dir = home.join("plugins").join(PLUGIN_NAME);
    let bundle_dir = plugin_dir.join(version);
    std::fs::create_dir_all(&bundle_dir).expect("invariant: bundle dir creates");
    let manifest = json!({
        "manifest_version": "0.1",
        "name": PLUGIN_NAME,
        "version": version,
        "kinds": ["extract"],
        "protocol": { "min": "0.1", "max": "0.1" },
        "entrypoint": PLUGIN_NAME,
        "network_level": "none",
    })
    .to_string();
    let script = json!({
        "hello": {
            "protocol_version": "0.1",
            "name": PLUGIN_NAME,
            "version": version,
            "kinds": [{ "kind": "extract", "capabilities": [] }],
            "network_level": "none",
        },
        "answers": {
            "extract.content": {
                "result": {
                    "title": "Kettle",
                    "text": "Kettle resume text",
                    "markdown": "# Kettle resume",
                    "metadata": {},
                }
            }
        }
    })
    .to_string();
    std::fs::write(bundle_dir.join("goodfetch-plugin.json"), manifest)
        .expect("invariant: manifest writes");
    let bin_path = bundle_dir.join(PLUGIN_NAME);
    std::fs::write(&bin_path, scripted_bin).expect("invariant: binary writes");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin_path, std::fs::Permissions::from_mode(0o755))
            .expect("invariant: chmod 0755");
    }
    std::fs::write(bundle_dir.join("script.json"), script).expect("invariant: script writes");
    std::fs::write(plugin_dir.join(format!("{version}.digest")), digest)
        .expect("invariant: digest file writes");
}

fn write_resume_policy(policy_path: &Path, pg: &ProvingGroundDescription) {
    std::fs::create_dir_all(
        policy_path
            .parent()
            .expect("invariant: policy path has a parent"),
    )
    .expect("invariant: policy dir creates");
    let mut toml = String::from("version = \"0.1\"\n\n[settings.network.resolve]\n");
    for (host, addr) in &pg.resolve {
        let _ = writeln!(toml, "\"{host}\" = [\"{addr}\"]");
    }
    toml.push_str("\n[settings.tls.trusted_cas]\n");
    for host in pg.resolve.keys() {
        let _ = writeln!(toml, "\"{host}\" = ['{}']", pg.ca.display());
    }
    let hosts: Vec<String> = pg.resolve.keys().map(|h| format!("\"{h}\"")).collect();
    let _ = writeln!(
        toml,
        "\n[settings.egress]\nprivate_ranges = [{}]\n\n[settings.plugins.{PLUGIN_NAME}]\nallow = true",
        hosts.join(", ")
    );
    std::fs::write(policy_path, toml).expect("invariant: policy writes");
}

fn parse_audit_entries(stdout: &str) -> Vec<Value> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if let Ok(value) = serde_json::from_str::<Value>(trimmed)
        && let Some(entries) = value["entries"].as_array()
    {
        return entries.clone();
    }
    trimmed
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line)
                .unwrap_or_else(|err| panic!("audit export NDJSON line failed ({err}): {line}"))
        })
        .collect()
}

fn cli_ok_json<C>(run: &JourneyRun<C>, args: &[&str]) -> Value {
    let output = cli(run.env(), run.engine())
        .args(args)
        .run()
        .expect("invariant: CLI command runs");
    assert_eq!(
        output.exit,
        Some(0),
        "args={args:?}\nstdout={}\nstderr={}",
        output.stdout,
        output.stderr
    );
    serde_json::from_str(&output.stdout).expect("invariant: CLI JSON output parses")
}
