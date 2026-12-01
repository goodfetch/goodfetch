//! Shared runner for J-075 (`J-075@cli` and `J-075@foxhound-cli`, ADRs 0033,
//! 0043, 0063 and 0094; ticket #212).
#![expect(
    clippy::disallowed_methods,
    reason = "test-only Journey helper runs synchronously on the test thread, never an async worker"
)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use goodfetch_protocol::result_document::{LoadedDocument, Outcome, read as read_result_document};
use goodfetch_test_support::{
    BROWSERS_PATH_VARIABLE, JourneyRun, OciRegistryStandIn, Tool, cli,
    lay_out_proving_ground_entry, pty, tools,
};
use serde_json::{Value, json};

use crate::HomeLayout;

const STEP_INSTALL: &str = "Install a process Plugin that proves one declared capability, fails another and omits a third from a local OCI registry";
const STEP_TEST: &str = "Run `plugin test` from the installed executable using a Proving ground supplied through `GOODFETCH_BROWSERS_PATH` under `egress.offline`";
const STEP_LIST: &str = "Inspect the installed Plugin with `plugin list`";

const CHECK_DOCUMENT: &str = "The `plugin test` result document is a valid conformance document showing `put` as `proved`, `replace` as `failed` and `newer_params` as `unproved`";
const CHECK_LIST: &str = "`plugin list` reports the Plugin's conformance result with all three capability states (`proved`, `unproved` and `failed`)";

fn write_operator_policy(
    policy_path: &Path,
    registry_host: &str,
    registry_ca: &Path,
    allowed_digest: &str,
    offline: bool,
) {
    fs::create_dir_all(
        policy_path
            .parent()
            .expect("invariant: policy path has a parent"),
    )
    .expect("invariant: policy directory creates");
    let mut toml = String::from("version = \"0.1\"\n\n[settings.network.resolve]\n");
    let _ = writeln!(toml, "\"{registry_host}\" = [\"127.0.0.1\"]");
    toml.push_str("\n[settings.tls.trusted_cas]\n");
    let _ = writeln!(toml, "\"{registry_host}\" = ['{}']", registry_ca.display());
    toml.push_str("\n[settings.egress]\n");
    let _ = writeln!(toml, "private_ranges = [{registry_host:?}]");
    if offline {
        toml.push_str("offline = true\n");
    }
    toml.push_str("\n[settings.plugins.partial-store]\nallow = true\n");
    let _ = writeln!(toml, "digest = \"{allowed_digest}\"");
    fs::write(policy_path, toml).expect("invariant: policy file writes");
}

/// Runs J-075's install, `plugin test` and `plugin list` steps on `run`,
/// shared between `J-075@cli` (Collie) and `J-075@foxhound-cli` (Foxhound)
/// (ADR 0094).
///
/// # Panics
///
/// Panics if any CLI invocation or assertion fails.
#[expect(
    clippy::too_many_lines,
    reason = "a Journey variant helper runs its steps and checks in catalog order (TESTING.md, Journeys)"
)]
pub fn run_plugin_test_journey<C>(run: &mut JourneyRun<C>) {
    let layout = HomeLayout::of(run.env().home());
    let policy_path = layout.operator_policy();

    let host = "registry.test";
    let stand_in = OciRegistryStandIn::start(&[host]);
    let ca_file = run.env().folder().join("registry-ca.pem");
    stand_in.write_authority(&ca_file);

    let scripted_bin = fs::read(
        tools()
            .expect("invariant: test tools manifest loads")
            .path(Tool::ScriptedPlugin)
            .expect("goodfetch-scripted-plugin is built"),
    )
    .expect("invariant: scripted plugin binary reads");

    // Declares `put` (passes) and `replace` (fails because `replaced` is always
    // false), and leaves out `newer_params` (stays `unproved`).
    let script = json!({
        "hello": {
            "protocol_version": "0.1",
            "name": "partial-store",
            "version": "1.0.0",
            "kinds": [{ "kind": "sample_store", "capabilities": ["put", "replace"] }],
            "network_level": "none",
        },
        "answers": {
            "sample_store.put": {
                "result": { "replaced": false }
            }
        }
    })
    .to_string();
    let manifest = json!({
        "manifest_version": "0.1",
        "name": "partial-store",
        "version": "1.0.0",
        "kinds": ["sample_store"],
        "protocol": { "min": "0.1", "max": "0.1" },
        "entrypoint": "partial-store",
        "network_level": "none",
    })
    .to_string();
    let digest = stand_in.publish_plugin_bundle(
        "goodfetch-plugin-partial-store",
        &[
            ("goodfetch-plugin.json", manifest.as_bytes(), 0o644),
            ("partial-store", &scripted_bin, 0o755),
            ("script.json", script.as_bytes(), 0o644),
        ],
    );

    write_operator_policy(&policy_path, host, &ca_file, &digest, false);
    fs::write(
        run.env().folder().join("goodfetch.toml"),
        "version = \"0.1\"\n",
    )
    .expect("invariant: project configuration writes");

    let cache_dir = run.env().folder().join("prepared-browsers");
    let pg_binary = tools()
        .expect("invariant: test tools manifest loads")
        .path(Tool::ProvingGround)
        .expect("goodfetch-proving-ground is built")
        .to_owned();
    lay_out_proving_ground_entry(&cache_dir, &pg_binary, env!("CARGO_PKG_VERSION"), 75);

    let reference = format!(
        "{}/goodfetch-plugin-partial-store@{digest}",
        stand_in.origin(host)
    );

    run.step(STEP_INSTALL, |run| {
        let mut session = pty(run.env(), run.engine())
            .args(["plugin", "add", "--attached", &reference])
            .spawn()
            .expect("plugin add starts");
        session.expect("[y/N]").expect("install prompt");
        session.send_line("y").expect("confirm install");
        session
            .expect("in the Operator policy? [y/N]")
            .expect("approve prompt");
        session.send_line("y").expect("confirm approve");
        let ended = session.finish().expect("plugin add finishes");
        assert_eq!(
            ended.exit,
            Some(0),
            "plugin add failed:\n{}",
            ended.stripped()
        );
    });

    // Switch to `egress.offline = true` before running `plugin test` to prove
    // zero network download when supplied through `GOODFETCH_BROWSERS_PATH`.
    write_operator_policy(&policy_path, host, &ca_file, &digest, true);

    let mut test_stdout = String::new();
    run.step(STEP_TEST, |run| {
        let output = cli(run.env(), run.engine())
            .args(["plugin", "test", "partial-store", "--json"])
            .env(BROWSERS_PATH_VARIABLE, &cache_dir)
            .run()
            .expect("plugin test runs");
        assert_eq!(output.exit, Some(0), "plugin test failed:\n{output}");
        test_stdout = output.stdout;
    });

    let mut list_json = Value::Null;
    run.step(STEP_LIST, |run| {
        let output = cli(run.env(), run.engine())
            .args(["plugin", "list", "--attached", "--json"])
            .run()
            .expect("plugin list runs");
        assert_eq!(output.exit, Some(0), "plugin list failed:\n{output}");
        list_json = serde_json::from_str(&output.stdout)
            .unwrap_or_else(|error| panic!("plugin list JSON: {error}: {}", output.stdout));
    });

    run.check(CHECK_DOCUMENT, |_| {
        let LoadedDocument::Conformance(document) = read_result_document(test_stdout.as_bytes())
            .expect("valid conformance result document")
        else {
            panic!("expected conformance result document, got: {test_stdout}");
        };
        let outcomes: BTreeMap<&str, Outcome> = document
            .capabilities()
            .iter()
            .map(|cap| (cap.name(), cap.outcome()))
            .collect();
        assert_eq!(
            outcomes,
            BTreeMap::from([
                ("put", Outcome::Proved),
                ("replace", Outcome::Failed),
                ("newer_params", Outcome::Unproved),
            ]),
            "unexpected capability outcomes: {outcomes:?}"
        );
        assert!(document.blocks());
    });

    run.check(CHECK_LIST, |_| {
        let plugins = list_json["plugins"]
            .as_array()
            .expect("plugins array in plugin list");
        let entry = plugins
            .iter()
            .find(|entry| entry["name"] == json!("partial-store"))
            .unwrap_or_else(|| panic!("partial-store missing from plugin list: {list_json}"));
        let conformance = entry["conformance"]
            .as_array()
            .expect("conformance array in plugin list");
        let sample_store = conformance
            .iter()
            .find(|item| item["suite"] == json!("sample-store"))
            .unwrap_or_else(|| panic!("sample-store suite missing from conformance: {entry}"));
        assert_eq!(sample_store["passed"], json!(false));
        assert_eq!(
            sample_store["capabilities"],
            json!({
                "put": "proved",
                "replace": "failed",
                "newer_params": "unproved",
            }),
            "plugin list must show proved, unproved and failed: {entry}"
        );
    });
}
