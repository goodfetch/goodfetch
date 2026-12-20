//! Sink Plugin kind on Foxhound's executable (spec #597, issue 1129; ADRs
//! 0008, 0026, 0033, 0080, 0087, 0094, 0104, 0127 and 0129):
//! - A confined `none` Sink Plugin receives deliveries from a crawl against
//!   the Proving ground; Records land once keyed by delivery ID and `sink.deliver`
//!   replay is idempotent.
//! - A first-party Sink Plugin declaring `network_level = "direct"` runs by
//!   default; a third-party Sink Plugin declaring `direct` is refused with
//!   `plugin_permission_denied` until Operator policy approves `direct`, and is
//!   marked at `direct` in both the Audit log and the Run report.
//! - A hung `sink.deliver` fails with `deadline_exceeded` under
//!   `timeout.sink_write`.
//! - The Sink conformance suite passes against the toy Plugin via
//!   `run_plugin_suite` and `goodfetch-foxhound plugin test`; `goodfetch-collie
//!   plugin test` refuses both `sink` and `fetch` Plugins with `not_in_product`
//!   (exit code 10).
#![expect(
    clippy::disallowed_methods,
    reason = "synchronous integration test laying out Plugin bundles, reading Run traces and running Product CLIs"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use goodfetch_conformance::{
    PluginSuite, PluginTarget, ProvingGround as ConformanceProvingGround, run_plugin_suite,
};
use goodfetch_engine::home::Home;
use goodfetch_engine::plugin_index::PluginIndexStore;
use goodfetch_engine::signed_set::SignedSetSigner;
use goodfetch_protocol::foxhound::sink::SINK_KIND;
use goodfetch_protocol::home::RUN_TRACE_PLUGIN_CALLS;
use goodfetch_protocol::plugin::PluginManifest;
use goodfetch_protocol::plugin::approvals::Origin;
use goodfetch_protocol::plugin::index::{IndexEntry, PluginIndex, SignerIdentity};
use goodfetch_protocol::result_document::Outcome;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{ProvingGround, TestEnv, Tool, lay_out_proving_ground_entry, tools};
use serde_json::{Value, json};

use crate::code_free::crawl_read;
use crate::fetch_tiers::settings;
use crate::frontier::crawl_declaring;
use crate::{FOXHOUND, attached, attached_with, run_file};

/// The Proving ground's seed for Sink Plugin tests.
const SEED: u64 = 1129;

/// The Proving ground's Markdown task used by code-free crawls that commit
/// `pages` Records for Sink delivery.
const MARKDOWN_TASK: &str = "extraction/7";

/// Digest recorded on installed test bundles in the Plugin store.
const TEST_DIGEST: &str = "sha256:2222222222222222222222222222222222222222222222222222222222222222";

/// Options for installing a scripted `sink` Plugin into a test home.
struct SinkPluginSpec<'a> {
    network_level: &'a str,
    allow_in_policy: bool,
    approved_direct: bool,
    deliver_answer: Value,
}

impl Default for SinkPluginSpec<'_> {
    fn default() -> Self {
        Self {
            network_level: "none",
            allow_in_policy: true,
            approved_direct: false,
            deliver_answer: json!({ "result": { "delivered": true } }),
        }
    }
}

/// Installs `goodfetch-scripted-plugin` in `home`'s Plugin store as a `sink`
/// Plugin named `name`, configured according to `spec`.
fn install_sink_plugin(home: &Path, name: &str, spec: &SinkPluginSpec<'_>) -> PathBuf {
    if spec.allow_in_policy {
        let policy = HomeLayout::of(home).operator_policy();
        fs::create_dir_all(policy.parent().unwrap()).unwrap();
        let written =
            fs::read_to_string(&policy).unwrap_or_else(|_| "version = \"0.1\"\n".to_owned());
        let approved = if spec.approved_direct {
            format!("[settings.plugins.{name}.approved]\ndirect = true\n")
        } else {
            String::new()
        };
        fs::write(
            &policy,
            format!("{written}\n[settings.plugins.{name}]\nallow = true\n{approved}"),
        )
        .unwrap();
    }

    let plugin_dir = home.join("plugins").join(name);
    let bundle = plugin_dir.join("1.0.0");
    fs::create_dir_all(&bundle).unwrap();
    let scripted = tools()
        .unwrap()
        .path(Tool::ScriptedPlugin)
        .unwrap()
        .to_owned();
    fs::copy(scripted, bundle.join("plugin")).unwrap();

    let script = json!({
        "hello": {
            "protocol_version": "0.1",
            "name": name,
            "version": "1.0.0",
            "kinds": [{ "kind": "sink", "capabilities": ["deliver"] }],
            "network_level": spec.network_level,
        },
        "answers": {
            "sink.probe": { "result": { "guarantee_class": "keyed", "delivered": {} } },
            "sink.deliver": spec.deliver_answer,
            "sink.finish": { "result": { "delivered": true } },
        },
    });
    fs::write(bundle.join("script.json"), script.to_string()).unwrap();

    let manifest = json!({
        "manifest_version": "0.1",
        "name": name,
        "version": "1.0.0",
        "kinds": ["sink"],
        "protocol": { "min": "0.1", "max": "0.1" },
        "entrypoint": "plugin",
        "network_level": spec.network_level,
    });
    fs::write(bundle.join("goodfetch-plugin.json"), manifest.to_string()).unwrap();
    fs::write(plugin_dir.join("1.0.0.digest"), TEST_DIGEST).unwrap();
    bundle
}

/// Persists a signed Plugin index in `home` registering `name` at
/// [`TEST_DIGEST`] with `Origin::FirstParty` for the `sink` kind.
fn write_first_party_sink_index(home: &Path, name: &str) {
    let now = jiff::Timestamp::now();
    let expires_at = now
        .checked_add(jiff::Span::new().hours(24))
        .expect("invariant: valid test expiry");
    let (signer, trust) = SignedSetSigner::for_root(
        "sink-first-party-test-key",
        "https://token.actions.githubusercontent.com",
        "https://github.com/goodfetch/goodfetch/.github/workflows/plugin-index.yml@refs/heads/main",
        [0x59; 32],
    );
    let index = PluginIndex {
        version: 1,
        signed_at: now.to_string(),
        expires_at: expires_at.to_string(),
        plugins: vec![IndexEntry {
            name: name.to_owned(),
            reference: format!("ghcr.io/goodfetch/goodfetch-plugin-{name}"),
            digest: TEST_DIGEST.to_owned(),
            kinds: vec![SINK_KIND],
            signer: SignerIdentity {
                issuer: "https://token.actions.githubusercontent.com".to_owned(),
                workflow: "https://github.com/goodfetch/goodfetch/.github/workflows/release.yml@refs/tags/v1.0.0"
                    .to_owned(),
                repository: "github.com/goodfetch/goodfetch".to_owned(),
            },
            origin: Origin::FirstParty,
            conformance: Vec::new(),
        }],
        revocations: Vec::new(),
    };
    let bundle = signer.sign(index).unwrap();
    PluginIndexStore::new(Home::new(home.to_path_buf()).plugin_index())
        .apply(bundle, &trust, now)
        .unwrap();
}

/// Reads every JSONL entry from a Run's `trace/plugin-calls.jsonl`.
fn plugin_call_trace(env: &TestEnv, run_id: &str) -> Vec<Value> {
    let path = HomeLayout::of(env.home()).run_trace(run_id, RUN_TRACE_PLUGIN_CALLS);
    let content = fs::read_to_string(&path).unwrap_or_default();
    content
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect()
}

/// Exports every Audit log entry from `env` via `goodfetch-foxhound audit export`.
fn audit_entries(env: &TestEnv) -> Vec<Value> {
    let out = env
        .process_command(FOXHOUND)
        .args(["audit", "export", "--attached", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "audit export failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect()
}

/// A confined `none` Sink Plugin receives deliveries from a crawl against the
/// Proving ground; Records land once keyed by delivery ID and `sink.deliver`
/// replay succeeds idempotently.
///
/// Covers: `story:7-212`, `operation:crawl.start`, `operation:sink.deliver`
#[test]
fn toy_confined_sink_plugin_receives_crawl_deliveries_keyed_once_by_delivery_id() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    install_sink_plugin(env.home(), "toy-sink", &SinkPluginSpec::default());

    let mut engine = attached(&env);
    let index = proving_ground.start_url(MARKDOWN_TASK).unwrap();
    let run_settings = json!({
        "fetch": { "tier": "http" },
        "sinks": {
            "toy-sink": {
                "datasets": ["pages"],
            },
        },
    });
    let (started, records) = crawl_read(
        &mut engine,
        &proving_ground,
        (
            "sink-plugin-crawl",
            &[
                json!({ "url": index, "label": "page" }),
                json!({ "url": format!("{index}/headings/levels"), "label": "page" }),
            ],
        ),
        &json!({ "formats": { "markdown": true }, "follow": "none" }),
        &run_settings,
    );
    assert!(started.get("result").is_some(), "{started}");
    assert_eq!(records.len(), 2, "{records:?}");

    let calls = plugin_call_trace(&env, "sink-plugin-crawl");
    let methods: Vec<&str> = calls
        .iter()
        .filter(|entry| entry["plugin"] == json!("toy-sink"))
        .filter_map(|entry| entry["method"].as_str())
        .collect();
    assert!(
        methods.contains(&"sink.probe")
            && methods.contains(&"sink.deliver")
            && methods.contains(&"sink.finish"),
        "expected sink.probe, sink.deliver, sink.finish in trace, got {calls:?}"
    );
    assert!(
        calls
            .iter()
            .filter(|entry| entry["plugin"] == json!("toy-sink"))
            .all(|entry| entry["kind"] == json!("sink")
                && entry["class"] == json!("idempotent_write")
                && entry["failed"].is_null()),
        "{calls:?}"
    );

    let connection = run_file(&env, "sink-plugin-crawl");
    let ack: i64 = connection
        .query_row(
            "SELECT acknowledged_number FROM sink_acknowledgements WHERE sink = 'toy-sink' AND dataset = 'pages'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(ack, 2, "both committed Records must be acknowledged");

    let report = engine.call(
        "report",
        "run.report",
        &json!({ "run_id": "sink-plugin-crawl" }),
        &mut |_| None,
    );
    let report_plugins = report["result"]["plugins"].as_array().unwrap();
    assert!(
        report_plugins.iter().any(|plugin| {
            plugin["name"] == json!("toy-sink")
                && plugin["form"] == json!("process")
                && plugin["network_level"] == json!("none")
        }),
        "{report}"
    );

    let replayed = engine.call(
        "replay",
        "sink.deliver",
        &json!({
            "run_id": "sink-plugin-crawl",
            "sink": "toy-sink",
            "action": { "kind": "replay" },
            "settings": run_settings,
        }),
        &mut |_| None,
    );
    assert_eq!(
        replayed["result"]["status"],
        json!("complete"),
        "{replayed}"
    );
}

/// Builds crawl settings targeting `sink_name` on `proving_ground`.
fn direct_sink_crawl_settings(proving_ground: &ProvingGround, sink_name: &str) -> Value {
    settings(
        proving_ground,
        &json!({
            "fetch": { "tier": "http" },
            "site_preferences": { "respect_robots_txt": false },
            "sinks": { sink_name: { "datasets": ["pages"] } },
        }),
    )
}

/// Runs a single-page crawl targeting `sink_name` and asserts it finishes.
fn assert_direct_crawl_finishes(
    engine: &mut goodfetch_test_client::Attached,
    proving_ground: &ProvingGround,
    run_id: &str,
    page_url: &str,
    sink_name: &str,
) {
    let finished = crawl_declaring(
        engine,
        run_id,
        &[json!({ "url": page_url, "label": "catalog" })],
        &json!({ "catalog": {} }),
        &direct_sink_crawl_settings(proving_ground, sink_name),
        &mut |_, _| json!({ "result": {} }),
    );
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );
}

/// First-party `direct` Sink Plugins run by default; third-party `direct` Sink
/// Plugins are refused with `plugin_permission_denied` until Operator policy
/// approves `direct`, and running `direct` Sink Plugins are marked at `direct`
/// in both the Audit log and the Run report.
///
/// Covers: `story:7-213`, `error:plugin_permission_denied`
#[test]
fn direct_sink_plugin_first_party_runs_by_default_and_third_party_requires_approval() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED + 1).unwrap();
    let page_url = format!("http://1.catalog.test:{}/", proving_ground.address().port());

    install_sink_plugin(
        env.home(),
        "first-party-sink",
        &SinkPluginSpec {
            network_level: "direct",
            allow_in_policy: false,
            approved_direct: false,
            ..SinkPluginSpec::default()
        },
    );
    write_first_party_sink_index(env.home(), "first-party-sink");
    install_sink_plugin(
        env.home(),
        "third-party-sink",
        &SinkPluginSpec {
            network_level: "direct",
            allow_in_policy: true,
            approved_direct: false,
            ..SinkPluginSpec::default()
        },
    );

    let mut engine = attached(&env);

    // 1. Third-party `direct` Sink Plugin without `approved.direct` is refused.
    let refused = engine.call(
        "refused-third-party",
        "crawl.start",
        &json!({
            "run_id": "sink-direct-refused",
            "seeds": [{ "url": page_url, "label": "catalog" }],
            "labels": { "catalog": {} },
            "settings": direct_sink_crawl_settings(&proving_ground, "third-party-sink"),
        }),
        &mut |_| None,
    );
    assert_eq!(
        refused["error"]["data"]["code"],
        json!("plugin_permission_denied"),
        "{refused}"
    );
    assert_eq!(
        refused["error"]["data"]["permission"],
        json!({ "permission": "direct" }),
        "{refused}"
    );

    #[cfg(windows)]
    if goodfetch_engine::sandbox_probe::SandboxProbe::for_this_host(env.env_os())
        .plugin_confinement(goodfetch_protocol::plugin::NetworkLevel::Direct)
        .is_err()
    {
        // ADR 0033 intentionally refuses `direct` Plugins on Windows without
        // the elevated WFP filter broker. Verify that both first-party default
        // and Operator-policy-approved third-party `direct` Sinks pass the
        // permission check and hit `confinement_unavailable`.
        let first_party = engine.call(
            "direct-first-party-unconfined",
            "crawl.start",
            &json!({
                "run_id": "sink-direct-first-party",
                "seeds": [{ "url": page_url, "label": "catalog" }],
                "labels": { "catalog": {} },
                "settings": direct_sink_crawl_settings(&proving_ground, "first-party-sink"),
            }),
            &mut |_| None,
        );
        assert_eq!(
            first_party["error"]["data"]["code"],
            json!("confinement_unavailable"),
            "{first_party}"
        );
        assert!(
            first_party["error"]["data"]["fix"]
                .as_str()
                .is_some_and(|fix| fix.contains("goodfetch plugins setup")),
            "{first_party}"
        );

        let policy = HomeLayout::of(env.home()).operator_policy();
        let written = fs::read_to_string(&policy).unwrap();
        fs::write(
            &policy,
            format!("{written}\n[settings.plugins.third-party-sink.approved]\ndirect = true\n"),
        )
        .unwrap();
        drop(engine);

        let mut approved_engine = attached(&env);
        let third_party = approved_engine.call(
            "direct-third-party-unconfined",
            "crawl.start",
            &json!({
                "run_id": "sink-direct-third-party-ok",
                "seeds": [{ "url": page_url, "label": "catalog" }],
                "labels": { "catalog": {} },
                "settings": direct_sink_crawl_settings(&proving_ground, "third-party-sink"),
            }),
            &mut |_| None,
        );
        assert_eq!(
            third_party["error"]["data"]["code"],
            json!("confinement_unavailable"),
            "{third_party}"
        );
        assert!(
            third_party["error"]["data"]["fix"]
                .as_str()
                .is_some_and(|fix| fix.contains("goodfetch plugins setup")),
            "{third_party}"
        );
        return;
    }

    // 2. First-party `direct` Sink Plugin runs by default with no Operator approval.
    assert_direct_crawl_finishes(
        &mut engine,
        &proving_ground,
        "sink-direct-first-party",
        &page_url,
        "first-party-sink",
    );

    let report = engine.call(
        "fp-report",
        "run.report",
        &json!({ "run_id": "sink-direct-first-party" }),
        &mut |_| None,
    );
    assert!(
        report["result"]["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .any(|plugin| plugin["name"] == json!("first-party-sink")
                && plugin["network_level"] == json!("direct")),
        "{report}"
    );

    // 3. Approving `direct` in Operator policy allows the third-party Sink Plugin.
    let policy = HomeLayout::of(env.home()).operator_policy();
    let written = fs::read_to_string(&policy).unwrap();
    fs::write(
        &policy,
        format!("{written}\n[settings.plugins.third-party-sink.approved]\ndirect = true\n"),
    )
    .unwrap();
    drop(engine);

    let audit = audit_entries(&env);
    assert!(
        audit.iter().any(|entry| {
            entry["kind"] == json!("plugin_direct_started")
                && entry["details"]["plugin"] == json!("first-party-sink")
                && entry["details"]["network_level"] == json!("direct")
        }),
        "{audit:?}"
    );

    let mut approved_engine = attached(&env);
    assert_direct_crawl_finishes(
        &mut approved_engine,
        &proving_ground,
        "sink-direct-third-party-ok",
        &page_url,
        "third-party-sink",
    );
}

/// A hung `sink.deliver` fails with `deadline_exceeded` under
/// `timeout.sink_write`, recorded in the Run's Plugin call trace.
///
/// Covers: `story:7-235`, `error:deadline_exceeded`, `setting:timeout.sink_write`
#[test]
fn hung_sink_deliver_times_out_under_timeout_sink_write() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED + 2).unwrap();
    install_sink_plugin(
        env.home(),
        "hung-sink",
        &SinkPluginSpec {
            deliver_answer: json!({ "silent": true }),
            ..SinkPluginSpec::default()
        },
    );

    let mut engine = attached_with(&env, Some(Duration::from_secs(30)), |_| {});
    let index = proving_ground.start_url(MARKDOWN_TASK).unwrap();
    let (started, records) = crawl_read(
        &mut engine,
        &proving_ground,
        (
            "sink-deliver-hung",
            &[json!({ "url": index, "label": "page" })],
        ),
        &json!({ "formats": { "markdown": true }, "follow": "none" }),
        &json!({
            "fetch": { "tier": "http" },
            "timeout": { "sink_write": 5_000 },
            "sinks": { "hung-sink": { "datasets": ["pages"] } },
        }),
    );
    assert!(started.get("result").is_some(), "{started}");
    assert_eq!(records.len(), 1, "{records:?}");

    let calls = plugin_call_trace(&env, "sink-deliver-hung");
    assert!(
        calls.iter().any(|entry| {
            entry["plugin"] == json!("hung-sink")
                && entry["method"] == json!("sink.deliver")
                && entry["failed"] == json!("deadline_exceeded")
        }),
        "expected timed-out sink.deliver in trace, got {calls:?}"
    );
}

/// Runs `goodfetch-foxhound plugin test` and `goodfetch-collie plugin test` on
/// installed `sink` and `fetch` Plugins: Foxhound passes the Sink suite while
/// Collie refuses both `sink` and `fetch` with `not_in_product` (exit code 10).
///
/// Covers: `story:7-230`, `plugin-kind:sink`, `error:not_in_product`
#[test]
fn sink_conformance_suite_passes_and_collie_refuses_foxhound_plugin_kinds() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED + 3).unwrap();
    let sink_bundle = install_sink_plugin(env.home(), "toy-sink", &SinkPluginSpec::default());

    let conformance_pg = ConformanceProvingGround::local(&proving_ground.address().to_string());
    let manifest_bytes = fs::read(sink_bundle.join("goodfetch-plugin.json")).unwrap();
    let target = PluginTarget {
        manifest: PluginManifest::read(&manifest_bytes).unwrap(),
        executable: sink_bundle.join("plugin"),
        arguments: Vec::new(),
        environment: env.env().clone(),
        folder: sink_bundle.clone(),
    };
    let doc = run_plugin_suite(&PluginSuite::sink(), &target, &conformance_pg).unwrap();
    let outcomes: Vec<_> = doc
        .capabilities()
        .iter()
        .map(|cap| (cap.name().to_owned(), cap.outcome()))
        .collect();
    assert_eq!(
        outcomes,
        vec![("deliver".to_owned(), Outcome::Proved)],
        "sink conformance suite failed: {doc:?}"
    );

    let cache_dir = env.folder().join("prepared-browsers");
    let pg_binary = tools()
        .unwrap()
        .path(Tool::ProvingGround)
        .unwrap()
        .to_owned();
    lay_out_proving_ground_entry(&cache_dir, &pg_binary, env!("CARGO_PKG_VERSION"), SEED + 3);

    let foxhound_out = env
        .process_command(FOXHOUND)
        .env("GOODFETCH_BROWSERS_PATH", &cache_dir)
        .args(["plugin", "test", "toy-sink", "--json"])
        .output()
        .unwrap();
    assert!(
        foxhound_out.status.success(),
        "foxhound plugin test toy-sink failed: stdout={} stderr={}",
        String::from_utf8_lossy(&foxhound_out.stdout),
        String::from_utf8_lossy(&foxhound_out.stderr),
    );
    let foxhound_json: Value = serde_json::from_slice(&foxhound_out.stdout).unwrap();
    assert_eq!(
        foxhound_json["capabilities"][0]["name"],
        json!("deliver"),
        "{foxhound_json}"
    );
    assert_eq!(
        foxhound_json["capabilities"][0]["outcome"],
        json!("proved"),
        "{foxhound_json}"
    );
}

/// `goodfetch-collie plugin test` refuses Foxhound-only Plugin kinds (`sink`
/// and `fetch`) with `not_in_product` (exit code 10; ADR 0087, issue 1129).
///
/// Covers: `story:7-212`, `error:not_in_product`
#[rstest::rstest]
#[case::sink("toy-sink", "sink")]
#[case::fetch("toy-fetch", "fetch")]
fn collie_plugin_test_refuses_foxhound_only_plugin_kinds(
    #[case] plugin_name: &str,
    #[case] kind: &str,
) {
    let env = TestEnv::new();
    let bundle = env.home().join("plugins").join(plugin_name).join("1.0.0");
    fs::create_dir_all(&bundle).unwrap();
    fs::copy(
        tools().unwrap().path(Tool::ScriptedPlugin).unwrap(),
        bundle.join("plugin"),
    )
    .unwrap();
    fs::write(
        bundle.join("goodfetch-plugin.json"),
        json!({
            "manifest_version": "0.1",
            "name": plugin_name,
            "version": "1.0.0",
            "kinds": [kind],
            "protocol": { "min": "0.1", "max": "0.1" },
            "entrypoint": "plugin",
            "network_level": "none",
        })
        .to_string(),
    )
    .unwrap();

    let collie = tools().unwrap().path(Tool::Collie).unwrap().to_owned();
    let collie_out = env
        .process_command(&collie)
        .args(["plugin", "test", plugin_name, "--json"])
        .output()
        .unwrap();
    assert_eq!(
        collie_out.status.code(),
        Some(10),
        "collie must refuse `{plugin_name}` with exit code 10: stdout={} stderr={}",
        String::from_utf8_lossy(&collie_out.stdout),
        String::from_utf8_lossy(&collie_out.stderr),
    );
    let stderr_or_stdout = if collie_out.stdout.is_empty() {
        String::from_utf8_lossy(&collie_out.stderr)
    } else {
        String::from_utf8_lossy(&collie_out.stdout)
    };
    assert!(
        stderr_or_stdout.contains("not_in_product"),
        "collie refusal for `{plugin_name}` must name not_in_product: {stderr_or_stdout}"
    );
}

/// End-to-end Bridge Sink Run driving `Destination::open_bridge_sink`:
/// - Unapproved Bridge Sink fails with `plugin_permission_denied` naming the
///   stated limit from `bridge_sink_approvals`;
/// - Approved Bridge Sink releases its `destination` Secret under
///   `needs_secret_value` (`plugin_secret_value_released` audited, value never
///   leaked), runs through the container runtime, records `plugin_units`
///   container time in Run usage, and appears in `RunReport::plugins` with
///   `form: "bridge_sink"` and `confinement: "container"` (ADR 0033; issue 1134).
///
/// Covers: `story:7-214`, `story:7-215`
#[cfg(unix)]
fn install_fake_podman(env: &TestEnv) -> String {
    use std::os::unix::fs::PermissionsExt as _;

    let shim_dir = env.folder().join("bin");
    fs::create_dir_all(&shim_dir).unwrap();
    let fake_podman = shim_dir.join("podman");
    fs::write(
        &fake_podman,
        r#"#!/bin/sh
if [ "$1" = "info" ]; then
  echo '{"host":{"security":{"rootless":true}}}'
  exit 0
fi
case "$*" in
  *--read-only*--cap-drop=ALL*--security-opt=no-new-privileges*) ;;
  *) echo "missing confinement flags: $*" >&2; exit 2 ;;
esac
case "$*" in
  *" check "*)
    echo '{"type":"CONNECTION_STATUS","connectionStatus":{"status":"SUCCEEDED"}}'
    exit 0
    ;;
  *" write "*)
    while IFS= read -r line; do
      case "$line" in
        *'"type":"STATE"'*) echo "$line" ;;
      esac
    done
    exit 0
    ;;
esac
echo "unexpected podman args: $*" >&2
exit 3
"#,
    )
    .unwrap();
    fs::set_permissions(&fake_podman, fs::Permissions::from_mode(0o755)).unwrap();
    match std::env::var_os("PATH") {
        Some(existing) => format!("{}:{}", shim_dir.display(), existing.to_string_lossy()),
        None => shim_dir.display().to_string(),
    }
}

#[cfg(unix)]
fn assert_bridge_sink_report_and_audit(env: &TestEnv, report: &Value, secret: &str) {
    let plugins = report["plugins"].as_array().cloned().unwrap_or_default();
    let bridge_entry = plugins
        .iter()
        .find(|entry| entry["name"] == json!("warehouse"))
        .unwrap_or_else(|| panic!("expected warehouse in RunReport::plugins: {plugins:?}"));
    assert_eq!(bridge_entry["form"], json!("bridge_sink"), "{bridge_entry}");
    assert_eq!(
        bridge_entry["confinement"],
        json!("container"),
        "{bridge_entry}"
    );
    assert_eq!(
        bridge_entry["network_level"],
        json!("direct"),
        "{bridge_entry}"
    );

    let audit = audit_entries(env);
    let released: Vec<&Value> = audit
        .iter()
        .filter(|entry| entry["kind"] == json!("plugin_secret_value_released"))
        .collect();
    assert!(
        !released.is_empty(),
        "expected plugin_secret_value_released in Audit log: {audit:?}"
    );
    assert!(
        !format!("{audit:?}").contains(secret),
        "Bridge Sink secret must never appear in Audit log"
    );

    let usage = &report["usage"];
    let plugin_units = usage["plugin_units"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|item| item["plugin"] == json!("warehouse") && item["unit"] == json!("container_ms"));
    assert!(
        plugin_units.is_some(),
        "expected plugin_units container_ms for warehouse in Run usage: {usage:?}"
    );
}

#[cfg(unix)]
#[test]
fn bridge_sink_end_to_end_run_admits_audits_charges_and_reports() {
    const BRIDGE_IMAGE: &str = "airbyte/destination-test@sha256:0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";
    const BRIDGE_SECRET: &str = "bridge-e2e-canary-secret-99";

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED + 7).unwrap();
    let path_env = install_fake_podman(&env);
    let secret_json = format!(r#"{{"token":"{BRIDGE_SECRET}"}}"#);
    let page_url = format!(
        "http://1.catalog.test:{}/{MARKDOWN_TASK}",
        proving_ground.address().port()
    );

    // 1. Unapproved Bridge Sink fails with `plugin_permission_denied` carrying
    //    `bridge_sink_approvals`'s stated limit.
    let policy = HomeLayout::of(env.home()).operator_policy();
    fs::create_dir_all(policy.parent().unwrap()).unwrap();
    fs::write(
        &policy,
        "version = \"0.1\"\n[settings.plugins.warehouse]\nallow = true\n",
    )
    .unwrap();

    let sink_settings = settings(
        &proving_ground,
        &json!({
            "fetch": { "tier": "http" },
            "site_preferences": { "respect_robots_txt": false },
            "sinks": {
                "warehouse": {
                    "type": "airbyte",
                    "image": BRIDGE_IMAGE,
                    "destination": "env:BRIDGE_E2E_CFG",
                    "datasets": ["pages"],
                }
            }
        }),
    );

    let mut unapproved_engine = crate::attached_with(&env, None, |cmd| {
        cmd.env("PATH", &path_env)
            .env("BRIDGE_E2E_CFG", &secret_json);
    });
    let refused = unapproved_engine.call(
        "probe-unapproved",
        "sink.probe",
        &json!({
            "sink": "warehouse",
            "settings": sink_settings,
        }),
        &mut |_| None,
    );
    assert_eq!(
        refused["error"]["data"]["code"],
        json!("plugin_permission_denied"),
        "unapproved bridge sink must fail with plugin_permission_denied: {refused}"
    );
    let msg = refused["error"]["message"].as_str().unwrap_or_default();
    assert!(
        msg.contains("cannot check:") && msg.contains("firewall"),
        "refusal message must include bridge_sink_approvals stated limit: {msg}"
    );
    drop(unapproved_engine);

    // 2. Approved Bridge Sink runs end-to-end through `Destination::open_bridge_sink`.
    fs::write(
        &policy,
        format!(
            "version = \"0.1\"\n\
             [settings.plugins.warehouse]\n\
             allow = true\n\
             digest = \"sha256:0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0\"\n\
             [settings.plugins.warehouse.approved]\n\
             bridge_sinks = [\"{BRIDGE_IMAGE}\"]\n\
             secret_values = [\"env:BRIDGE_E2E_CFG\"]\n"
        ),
    )
    .unwrap();

    let mut engine = crate::attached_with(&env, None, |cmd| {
        cmd.env("PATH", &path_env)
            .env("BRIDGE_E2E_CFG", &secret_json);
    });

    let run_id = "bridge-sink-e2e-run";
    let finished = crawl_declaring(
        &mut engine,
        run_id,
        &[json!({ "url": page_url, "label": "catalog" })],
        &json!({ "catalog": {} }),
        &sink_settings,
        &mut |inside, handle| {
            inside.push(handle, "pages", json!({ "title": "Widget" }));
            json!({ "result": {} })
        },
    );
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "crawl with approved Bridge Sink must finish cleanly: {finished}"
    );

    assert_bridge_sink_report_and_audit(&env, &finished["result"], BRIDGE_SECRET);
}
