//! Shared runner for J-052 (`J-052@cli` and `J-052@foxhound-cli`, ADRs 0033,
//! 0062, 0063 and 0094; tickets #1092 and #3679).
#![expect(
    clippy::disallowed_methods,
    reason = "test-only Journey helper runs synchronously on the test thread, never an async worker"
)]

use std::fmt::Write as _;
use std::path::Path;

use goodfetch_engine::plugin_index::PluginIndexStore;
use goodfetch_engine::signed_set::{DEFAULT_INDEX_WORKFLOW, DEFAULT_ISSUER, SignedSetSigner};
use goodfetch_protocol::home::RUN_TRACE_PLUGIN_CALLS;
use goodfetch_protocol::plugin::PluginKindName;
use goodfetch_protocol::plugin::approvals::Origin;
use goodfetch_protocol::plugin::index::{
    ConformanceResult, IndexEntry, PluginIndex, SignerIdentity,
};
use goodfetch_test_support::{
    BROWSERS_PATH_VARIABLE, JourneyRun, OciRegistryStandIn, ProvingGroundDescription, Tool,
    browser_cache, cli, pty, tools,
};
use serde_json::{Value, json};

use goodfetch_test_client::HomeLayout;

/// Runs J-052's search, install, approve, run and update steps on `run`,
/// shared between `J-052@cli` (Collie) and `J-052@foxhound-cli` (Foxhound)
/// (ADR 0094).
///
/// # Panics
///
/// Panics if any assertion or test setup fails.
#[expect(
    clippy::too_many_lines,
    reason = "a Journey variant helper runs its steps and checks in catalog order (TESTING.md, Journeys)"
)]
pub(super) fn run_plugin_journey_add_and_run<C>(run: &mut JourneyRun<C>) {
    let layout = HomeLayout::of(run.env().home());
    let policy_path = layout.operator_policy();
    let trace_path = layout.run_trace("plugin-journey", RUN_TRACE_PLUGIN_CALLS);

    let host = "registry.test";
    let stand_in = OciRegistryStandIn::start(&[host]);
    let ca_file = run.env().folder().join("registry-ca.pem");
    stand_in.write_authority(&ca_file);

    let scripted_bin = std::fs::read(
        tools()
            .expect("invariant: test tools manifest loads")
            .path(Tool::ScriptedPlugin)
            .expect("goodfetch-scripted-plugin is built"),
    )
    .expect("invariant: scripted plugin binary reads");
    let script = json!({
        "hello": {
            "protocol_version": "0.1",
            "name": "kettle",
            "version": "1.0.0",
            "kinds": [{ "kind": "extract", "capabilities": [] }],
            "network_level": "none",
        },
        "answers": {
            "extract.content": {
                "result": {
                    "title": "Kettle",
                    "text": "Kettle extracted text",
                    "markdown": "# Kettle extracted",
                    "metadata": {},
                }
            }
        }
    })
    .to_string();
    let manifest_v1 = json!({
        "manifest_version": "0.1",
        "name": "kettle",
        "version": "1.0.0",
        "kinds": ["extract"],
        "protocol": { "min": "0.1", "max": "0.1" },
        "entrypoint": "kettle",
        "network_level": "none",
        "permissions": {
            "domains": ["api.shop.test"],
            "grants": ["effects"],
        },
    })
    .to_string();
    let v1_digest = stand_in.publish_plugin_bundle(
        "goodfetch-plugin-kettle",
        &[
            ("goodfetch-plugin.json", manifest_v1.as_bytes(), 0o644),
            ("kettle", &scripted_bin, 0o755),
            ("script.json", script.as_bytes(), 0o644),
        ],
    );
    let manifest_v2 = json!({
        "manifest_version": "0.1",
        "name": "kettle",
        "version": "2.0.0",
        "kinds": ["extract"],
        "protocol": { "min": "0.1", "max": "0.1" },
        "entrypoint": "kettle",
        "network_level": "none",
        "permissions": {
            "domains": ["*.shop.test", "extra.shop.test"],
            "grants": ["effects"],
        },
    })
    .to_string();
    let v2_digest = stand_in.publish_plugin_bundle(
        "goodfetch-plugin-kettle",
        &[
            ("goodfetch-plugin.json", manifest_v2.as_bytes(), 0o644),
            ("kettle", &scripted_bin, 0o755),
            ("script.json", script.as_bytes(), 0o644),
        ],
    );

    let index_dir = run.env().home().join("plugin-index");
    let (index_signer, index_trust) = SignedSetSigner::for_root(
        "j052-index-key",
        DEFAULT_ISSUER,
        DEFAULT_INDEX_WORKFLOW,
        [0x52; 32],
    );
    let signed_index = index_signer
        .sign(PluginIndex {
            version: 1,
            signed_at: "2026-11-27T00:00:00Z".to_owned(),
            expires_at: "2099-12-31T00:00:00Z".to_owned(),
            plugins: vec![IndexEntry {
                name: "kettle".to_owned(),
                reference: format!("{}/goodfetch-plugin-kettle", stand_in.origin(host)),
                digest: v1_digest.clone(),
                kinds: vec![PluginKindName::EXTRACT],
                signer: SignerIdentity {
                    issuer: DEFAULT_ISSUER.to_owned(),
                    workflow: "https://github.com/vendor/kettle/.github/workflows/release.yml@refs/tags/v1.0.0"
                        .to_owned(),
                    repository: "github.com/vendor/kettle".to_owned(),
                },
                origin: Origin::ThirdParty,
                conformance: vec![ConformanceResult {
                    suite: "extract".to_owned(),
                    passed: true,
                    engine_version: "0.1.0".to_owned(),
                    capabilities: std::collections::BTreeMap::new(),
                }],
            }],
            revocations: Vec::new(),
        })
        .expect("invariant: J-052 signed Plugin index encodes");
    let index_now: jiff::Timestamp = "2026-11-28T00:00:00Z"
        .parse()
        .expect("invariant: valid J-052 timestamp");
    PluginIndexStore::new(index_dir)
        .apply(signed_index, &index_trust, index_now)
        .expect("invariant: J-052 signed Plugin index verifies and persists");

    let proving_ground = run
        .proving_ground()
        .expect("J-052 has a Proving ground")
        .description()
        .clone();
    write_policy(&policy_path, host, &ca_file, &proving_ground, &v1_digest);
    let policy_before_add =
        std::fs::read_to_string(&policy_path).expect("invariant: pre-add operator policy reads");
    assert!(
        !policy_before_add.contains("approved")
            && !policy_before_add.contains("api.shop.test")
            && !policy_before_add.contains("effects"),
        "pre-add policy must not pre-populate Plugin permission approvals: {policy_before_add}"
    );
    std::fs::write(
        run.env().folder().join("goodfetch.toml"),
        "version = \"0.1\"\n",
    )
    .expect("invariant: project configuration writes");

    let v1_ref = format!(
        "{}/goodfetch-plugin-kettle@{v1_digest}",
        stand_in.origin(host)
    );
    let v2_ref = format!(
        "{}/goodfetch-plugin-kettle@{v2_digest}",
        stand_in.origin(host)
    );
    let mut search_body = Value::Null;
    let mut add_shown = String::new();
    let mut v1_unpacked = false;
    let mut v1_lockfile = String::new();
    let mut v1_policy = String::new();
    let mut policy_before_update = String::new();
    let mut formats = Value::Null;
    let mut update_shown = String::new();

    run.step(
        "Search the Plugin index for the toy Extractor Plugin",
        |run| {
            search_body = run_cli_json(run, &["plugin", "search", "--query", "kettle", "--json"]);
        },
    );

    run.step(
        "Install the toy Extractor Plugin from the local OCI registry and approve its permissions in the Operator policy",
        |run| {
            let mut proc = pty(run.env(), run.engine())
                .args(["plugin", "add", &v1_ref])
                .spawn()
                .expect("invariant: plugin add spawns on PTY");
            proc.expect("[y/N]").expect("install prompt shown");
            proc.send_line("y").expect("send install confirmation");
            if let Err(err) = proc.expect("in the Operator policy? [y/N]") {
                let out = proc.finish().map(|o| (o.exit, o.stripped()));
                panic!("approval prompt not shown: {err:?}; output: {out:?}");
            }
            proc.send_line("y").expect("send approval confirmation");
            let output = proc.finish().expect("invariant: plugin add finishes");
            add_shown = output.stripped();
            assert_eq!(output.exit, Some(0), "{add_shown}");
            let bundle = run.env().home().join("plugins").join("kettle").join("1.0.0");
            v1_unpacked =
                bundle.join("goodfetch-plugin.json").exists() && bundle.join("kettle").exists();
            v1_lockfile =
                std::fs::read_to_string(run.env().folder().join("goodfetch-plugins.lock"))
                    .expect("invariant: v1 lockfile reads");
            v1_policy =
                std::fs::read_to_string(&policy_path).expect("invariant: v1 operator policy reads");
        },
    );

    run.step(
        "Start a run, open a page with the installed Extractor Plugin, read its formats and finish the run",
        |run| {
            let cache = browser_cache(run.env()).expect("Chrome for Testing is installed");
            let cache_str = cache.to_string_lossy().into_owned();
            let product_url = run
                .proving_ground()
                .expect("J-052 has a Proving ground")
                .url("extraction.test", "/markdown/mixed/product");

            let start_daemon = cli(run.env(), run.engine())
                .env(BROWSERS_PATH_VARIABLE, &cache_str)
                .args(["daemon", "start", "--json"])
                .run()
                .expect("invariant: daemon start runs");
            assert_eq!(start_daemon.exit, Some(0), "{start_daemon:?}");

            let started = run_cli_json(
                run,
                &[
                    "run",
                    "start",
                    "--run-id",
                    "plugin-journey",
                    "--daemon",
                    "--json",
                ],
            );
            assert!(started["run_id"].is_string(), "{started}");

            let page = run_cli_json(
                run,
                &[
                    "run",
                    "new-page",
                    "plugin-journey",
                    "--set",
                    "content.extractor=kettle",
                    "--daemon",
                    "--json",
                ],
            );
            let page_id = page["page_id"].as_str().expect("page_id string").to_owned();

            let _ = run_cli_json(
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
            formats = run_cli_json(
                run,
                &[
                    "page",
                    "formats",
                    &page_id,
                    "--formats",
                    r#"{"markdown":true,"text":true}"#,
                    "--daemon",
                    "--json",
                ],
            );
            let _ = run_cli_json(
                run,
                &["run", "finish", "plugin-journey", "--daemon", "--json"],
            );
            let stop_daemon = cli(run.env(), run.engine())
                .args(["daemon", "stop", "--json"])
                .run()
                .expect("invariant: daemon stop runs");
            assert_eq!(stop_daemon.exit, Some(0), "{stop_daemon:?}");
        },
    );

    run.step(
        "Update the installed Plugin to a new release with wider permissions and approve the permission diff",
        |run| {
            // The local OCI stand-in ships an unattested v2 artifact while
            // bundled release attestation keys are empty pre-first-publish, so
            // update the exact-digest override without touching permissions;
            // the post-update checks prove `plugin update` itself wrote the
            // widened permission approvals into Operator policy.
            let current_policy = std::fs::read_to_string(&policy_path)
                .expect("invariant: operator policy reads before update");
            let updated_policy = current_policy.replace(&v1_digest, &v2_digest);
            std::fs::write(&policy_path, &updated_policy)
                .expect("invariant: operator policy writes before update");
            policy_before_update = updated_policy;
            assert!(
                !policy_before_update.contains("*.shop.test")
                    && !policy_before_update.contains("extra.shop.test"),
                "pre-update policy must not pre-populate v2 permissions: {policy_before_update}"
            );

            let mut proc = pty(run.env(), run.engine())
                .args(["plugin", "update", &v2_ref])
                .spawn()
                .expect("invariant: plugin update spawns on PTY");
            if let Err(err) = proc.expect("[y/N]") {
                let out = proc.finish().map(|o| (o.exit, o.stripped()));
                panic!("update prompt not shown: {err:?}; output: {out:?}");
            }
            proc.send_line("y").expect("send update confirmation");
            let output = proc.finish().expect("invariant: plugin update finishes");
            update_shown = output.stripped();
            assert_eq!(output.exit, Some(0), "{update_shown}");
        },
    );

    run.check(
        "The Plugin index search finds the toy Plugin with its kinds, signer and conformance results",
        |_| {
            assert_eq!(
                search_body["plugins"][0]["name"],
                json!("kettle"),
                "{search_body}"
            );
            assert_eq!(
                search_body["plugins"][0]["digest"],
                json!(v1_digest),
                "{search_body}"
            );
            assert_eq!(
                search_body["plugins"][0]["kinds"],
                json!(["extract"]),
                "{search_body}"
            );
            assert_eq!(
                search_body["plugins"][0]["signer"]["repository"],
                json!("github.com/vendor/kettle"),
                "{search_body}"
            );
            assert_eq!(
                search_body["plugins"][0]["conformance"][0]["passed"],
                json!(true),
                "{search_body}"
            );
        },
    );

    run.check(
        "The Plugin is unpacked in the store, pinned in the lockfile and approved in the Operator policy",
        |_| {
            assert!(v1_unpacked, "{add_shown}");
            assert!(v1_lockfile.contains(&v1_digest), "{v1_lockfile}");
            assert_ne!(
                v1_policy, policy_before_add,
                "plugin add must write approved permissions to Operator policy"
            );
            assert!(v1_policy.contains("approved"), "{v1_policy}");
            assert!(v1_policy.contains("api.shop.test"), "{v1_policy}");
            assert!(v1_policy.contains("effects"), "{v1_policy}");
            assert!(
                add_shown.contains("Approved the Plugin kettle"),
                "{add_shown}"
            );
        },
    );

    run.check(
        "The page's formats come from the installed Extractor Plugin and the Run trace records its `extract.content` call",
        |_| {
            assert_eq!(
                formats["markdown"],
                json!("# Kettle extracted"),
                "{formats}"
            );
            assert_eq!(
                formats["text"],
                json!("Kettle extracted text"),
                "{formats}"
            );
            let trace_text = std::fs::read_to_string(&trace_path)
                .unwrap_or_else(|err| panic!("{}: {err}", trace_path.display()));
            let lines: Vec<Value> = trace_text
                .lines()
                .map(|line| serde_json::from_str(line).expect("invariant: trace line is JSON"))
                .collect();
            assert!(
                lines.iter().any(|entry| {
                    entry["plugin"] == json!("kettle")
                        && entry["kind"] == json!("extract")
                        && entry["method"] == json!("extract.content")
                        && entry["class"] == json!("read")
                        && entry["failed"].is_null()
                }),
                "{trace_text}"
            );
        },
    );

    run.check(
        "The update showed the new digest, signer and permission diff once, and after approval the store, lockfile and Operator policy hold the new release",
        |run| {
            assert_eq!(update_shown.matches("[y/N]").count(), 1, "{update_shown}");
            assert_eq!(
                update_shown.matches("New digest:").count(),
                1,
                "{update_shown}"
            );
            assert_eq!(
                update_shown.matches("Signer:").count(),
                1,
                "{update_shown}"
            );
            assert!(update_shown.contains(&v2_digest), "{update_shown}");
            assert!(update_shown.contains("Added (1):"), "{update_shown}");
            assert!(update_shown.contains("Widened (1):"), "{update_shown}");

            let v2_bundle = run.env().home().join("plugins").join("kettle").join("2.0.0");
            let lockfile =
                std::fs::read_to_string(run.env().folder().join("goodfetch-plugins.lock"))
                    .expect("invariant: v2 lockfile reads");
            let policy =
                std::fs::read_to_string(&policy_path).expect("invariant: v2 operator policy reads");
            assert!(
                v2_bundle.join("goodfetch-plugin.json").exists(),
                "{update_shown}"
            );
            assert!(lockfile.contains(&v2_digest), "{lockfile}");
            assert_ne!(
                policy, policy_before_update,
                "plugin update must write the widened permission diff to Operator policy"
            );
            assert!(policy.contains("*.shop.test"), "{policy}");
            assert!(policy.contains("extra.shop.test"), "{policy}");
        },
    );
}

fn run_cli_json<C>(run: &JourneyRun<C>, args: &[&str]) -> Value {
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

fn write_policy(
    policy_path: &Path,
    registry_host: &str,
    registry_ca: &Path,
    pg: &ProvingGroundDescription,
    allowed_digest: &str,
) {
    std::fs::create_dir_all(
        policy_path
            .parent()
            .expect("invariant: policy path has a parent"),
    )
    .expect("invariant: policy directory creates");
    let mut toml = String::from("version = \"0.1\"\n\n[settings.network.resolve]\n");
    let _ = writeln!(toml, "\"{registry_host}\" = [\"127.0.0.1\"]");
    for (host, addr) in &pg.resolve {
        let _ = writeln!(toml, "\"{host}\" = [\"{addr}\"]");
    }
    toml.push_str("\n[settings.tls.trusted_cas]\n");
    let _ = writeln!(toml, "\"{registry_host}\" = ['{}']", registry_ca.display());
    for host in pg.resolve.keys() {
        let _ = writeln!(toml, "\"{host}\" = ['{}']", pg.ca.display());
    }
    toml.push_str("\n[settings.egress]\nprivate_ranges = [");
    let hosts: Vec<String> = pg.resolve.keys().map(|h| format!("\"{h}\"")).collect();
    toml.push_str(&hosts.join(", "));
    toml.push_str("]\n\n[settings.plugins.kettle]\nallow = true\ndigest = \"");
    toml.push_str(allowed_digest);
    toml.push_str("\"\n");
    std::fs::write(policy_path, toml).expect("invariant: policy file writes");
}
