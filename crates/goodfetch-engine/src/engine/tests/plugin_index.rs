//! `plugin.search` and `plugin.index_import` over JSON-RPC (ADR 0033,
//! issue 919): offline import verified against the engine's injected trust
//! root, audited as `plugin_index_imported`, refusing stale/badly signed
//! indexes with `plugin_index_stale`, refusing non-person surfaces with
//! `person_required`, and searchable on every surface with kinds, signer
//! identity and conformance results.

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::plugin::PluginKindName;
use goodfetch_protocol::plugin::approvals::Origin;
use goodfetch_protocol::plugin::index::{
    ConformanceResult, IndexEntry, PluginIndex, Revocation, SignerIdentity,
};
use goodfetch_test_support::TestEnv;
use jiff::Timestamp;
use serde_json::{Value, json};

use super::consent_walls::audit_entries;
use super::run::call;
use super::{attached_on, engine_with};
use crate::signed_set::{SignedSetSigner, TrustRoot};

const ISSUER: &str = "https://token.actions.githubusercontent.com";
const WORKFLOW: &str = "https://github.com/goodfetch/goodfetch/.github/workflows/plugin-index-publish.yml@refs/heads/main";
const KEY_ID: &str = "airgap-test-key-1";
const SEED_TRUSTED: [u8; 32] = [0x31; 32];
const SEED_ROGUE: [u8; 32] = [0x32; 32];
const DIGEST_KETTLE: &str =
    "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const DIGEST_VAULT: &str =
    "sha256:2222222222222222222222222222222222222222222222222222222222222222";

fn signer_and_trust() -> (SignedSetSigner, TrustRoot) {
    SignedSetSigner::for_root(KEY_ID, ISSUER, WORKFLOW, SEED_TRUSTED)
}

fn fixture_index(version: u64, signed_at: Timestamp, expires_at: Timestamp) -> PluginIndex {
    PluginIndex {
        version,
        signed_at: signed_at.to_string(),
        expires_at: expires_at.to_string(),
        plugins: vec![
            IndexEntry {
                name: "kettle".to_owned(),
                reference: "ghcr.io/vendor/goodfetch-plugin-kettle".to_owned(),
                digest: DIGEST_KETTLE.to_owned(),
                kinds: vec![PluginKindName::EXTRACT],
                signer: SignerIdentity {
                    issuer: ISSUER.to_owned(),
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
            },
            IndexEntry {
                name: "vault-bridge".to_owned(),
                reference: "ghcr.io/corp/goodfetch-plugin-vault-bridge".to_owned(),
                digest: DIGEST_VAULT.to_owned(),
                kinds: vec![PluginKindName::SECRET],
                signer: SignerIdentity {
                    issuer: ISSUER.to_owned(),
                    workflow: "https://github.com/corp/vault-bridge/.github/workflows/release.yml@refs/tags/v2.0.0"
                        .to_owned(),
                    repository: "github.com/corp/vault-bridge".to_owned(),
                },
                origin: Origin::Private,
                conformance: vec![ConformanceResult {
                    suite: "secret".to_owned(),
                    passed: true,
                    engine_version: "0.1.0".to_owned(),
                    capabilities: std::collections::BTreeMap::new(),
                }],
            },
        ],
        revocations: vec![Revocation {
            digest: Some(
                "sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
                    .to_owned(),
            ),
            signer: None,
            reason: "compromised release".to_owned(),
            revoked_at: signed_at.to_string(),
        }],
    }
}

fn import_audit_entries(env: &TestEnv) -> Vec<Value> {
    audit_entries(env)
        .into_iter()
        .filter(|entry| entry["kind"] == "plugin_index_imported")
        .collect()
}

fn hello_msg(surface: &str) -> Value {
    json!({
        "jsonrpc": "2.0", "id": 0, "method": "hello",
        "params": { "protocol_version": "0.1", "surface": surface, "needs": "collie", "product_version": "1.4.0" },
    })
}

/// `plugin.index_import` accepts a fresh fixture index verified offline under
/// the test trust root, audits it as `plugin_index_imported`, refuses stale,
/// badly signed or expired indexes with `plugin_index_stale`, and refuses a
/// non-person surface with `person_required`.
///
/// Covers: `story:7-9`, `operation:plugin.index_import`
#[test]
fn plugin_index_import_accepts_fresh_refuses_stale_or_bad_signature_and_is_audited() {
    let env = TestEnv::new();
    let (signer, trust) = signer_and_trust();
    let (rogue, _) = SignedSetSigner::for_root(KEY_ID, ISSUER, WORKFLOW, SEED_ROGUE);
    let now: Timestamp = "2026-01-05T09:00:00Z".parse().unwrap();
    let fresh_exp = Timestamp::from_second(now.as_second() + 14 * 86_400).unwrap();
    let past_exp = Timestamp::from_second(now.as_second() - 3600).unwrap();

    let v2 = serde_json::to_value(signer.sign(fixture_index(2, now, fresh_exp)).unwrap()).unwrap();
    let v1_stale =
        serde_json::to_value(signer.sign(fixture_index(1, now, fresh_exp)).unwrap()).unwrap();
    let v3_bad_sig =
        serde_json::to_value(rogue.sign(fixture_index(3, now, fresh_exp)).unwrap()).unwrap();
    let v3_expired =
        serde_json::to_value(signer.sign(fixture_index(3, now, past_exp)).unwrap()).unwrap();

    let engine = engine_with(Product::Collie, None).with_plugin_index_trust_root(trust);

    // Non-person surface (SDK) is refused with `person_required`.
    let sdk_refused = attached_on(&engine, &env, |mut client| {
        let v2_val = v2.clone();
        async move {
            client.send(&[hello_msg("sdk_typescript")]).await;
            client.next().await.unwrap();
            call(
                &mut client,
                1,
                "plugin.index_import",
                json!({ "bundle": v2_val }),
            )
            .await
        }
    });
    assert_eq!(
        sdk_refused["error"]["data"]["code"],
        json!("person_required")
    );
    assert_eq!(import_audit_entries(&env), Vec::<Value>::new());

    // Person surface (CLI): fresh v2 succeeds; stale, bad-sig and expired are refused.
    let (imported, stale_err, bad_sig_err, expired_err) =
        attached_on(&engine, &env, |mut client| async move {
            client.send(&[hello_msg("cli")]).await;
            client.next().await.unwrap();
            let ok = call(
                &mut client,
                1,
                "plugin.index_import",
                json!({ "bundle": v2 }),
            )
            .await;
            let stale = call(
                &mut client,
                2,
                "plugin.index_import",
                json!({ "bundle": v1_stale }),
            )
            .await;
            let bad = call(
                &mut client,
                3,
                "plugin.index_import",
                json!({ "bundle": v3_bad_sig }),
            )
            .await;
            let expired = call(
                &mut client,
                4,
                "plugin.index_import",
                json!({ "bundle": v3_expired }),
            )
            .await;
            (ok, stale, bad, expired)
        });

    assert_eq!(imported["result"]["version"], json!(2));
    assert_eq!(imported["result"]["plugins"], json!(2));
    assert_eq!(imported["result"]["revocations"], json!(1));
    assert_eq!(
        stale_err["error"]["data"]["code"],
        json!("plugin_index_stale")
    );
    assert_eq!(stale_err["error"]["data"]["reason"], json!("stale"));
    assert_eq!(
        bad_sig_err["error"]["data"]["code"],
        json!("plugin_index_stale")
    );
    assert_eq!(
        bad_sig_err["error"]["data"]["reason"],
        json!("bad_signature")
    );
    assert_eq!(
        expired_err["error"]["data"]["code"],
        json!("plugin_index_stale")
    );
    assert_eq!(expired_err["error"]["data"]["reason"], json!("expired"));

    // Exactly one Audit log entry recorded (the accepted v2 import).
    let audits = import_audit_entries(&env);
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0]["actor"]["kind"], json!("person"));
    assert_eq!(audits[0]["details"]["version"], json!(2));
    assert_eq!(audits[0]["details"]["plugins"], json!(2));
    assert_eq!(audits[0]["details"]["revocations"], json!(1));
}

/// `plugin.search` works on every surface and returns each matching Plugin's
/// kinds, signer identity and conformance results from the imported index,
/// supporting optional `query` and `kind` filters.
///
/// Covers: `story:7-1`, `operation:plugin.search`
#[test]
fn plugin_search_lists_kinds_signer_and_conformance_results_on_every_surface() {
    let env = TestEnv::new();
    let (signer, trust) = signer_and_trust();
    let now: Timestamp = "2026-01-05T09:00:00Z".parse().unwrap();
    let fresh_exp = Timestamp::from_second(now.as_second() + 14 * 86_400).unwrap();
    let bundle = signer.sign(fixture_index(5, now, fresh_exp)).unwrap();
    let engine = engine_with(Product::Collie, None).with_plugin_index_trust_root(trust);

    // Import as person first.
    let imported = attached_on(&engine, &env, |mut client| {
        let bundle_val = serde_json::to_value(&bundle).unwrap();
        async move {
            client
                .send(&[json!({
                    "jsonrpc": "2.0", "id": 0, "method": "hello",
                    "params": { "protocol_version": "0.1", "surface": "cli", "needs": "collie", "product_version": "1.4.0" },
                })])
                .await;
            client.next().await.unwrap();
            call(
                &mut client,
                1,
                "plugin.index_import",
                json!({ "bundle": bundle_val }),
            )
            .await
        }
    });
    assert_eq!(imported["result"]["version"], json!(5));

    // Search from a non-person SDK surface (every surface).
    let (all, by_query, by_kind) = attached_on(&engine, &env, |mut client| async move {
        client
            .send(&[json!({
                "jsonrpc": "2.0", "id": 0, "method": "hello",
                "params": { "protocol_version": "0.1", "surface": "sdk_typescript", "needs": "collie", "product_version": "1.4.0" },
            })])
            .await;
        client.next().await.unwrap();
        let all = call(&mut client, 1, "plugin.search", json!({})).await;
        let by_query = call(
            &mut client,
            2,
            "plugin.search",
            json!({ "query": "kettle" }),
        )
        .await;
        let by_kind = call(&mut client, 3, "plugin.search", json!({ "kind": "secret" })).await;
        (all, by_query, by_kind)
    });

    assert_eq!(all["result"]["index_version"], json!(5));
    let plugins = all["result"]["plugins"].as_array().unwrap();
    assert_eq!(plugins.len(), 2);
    assert_eq!(plugins[0]["name"], json!("kettle"));
    assert_eq!(plugins[0]["kinds"], json!(["extract"]));
    assert_eq!(
        plugins[0]["signer"]["repository"],
        json!("github.com/vendor/kettle")
    );
    assert_eq!(plugins[0]["conformance"][0]["suite"], json!("extract"));
    assert_eq!(plugins[0]["conformance"][0]["passed"], json!(true));
    assert_eq!(plugins[1]["name"], json!("vault-bridge"));
    assert_eq!(plugins[1]["kinds"], json!(["secret"]));

    assert_eq!(by_query["result"]["plugins"].as_array().unwrap().len(), 1);
    assert_eq!(by_query["result"]["plugins"][0]["name"], json!("kettle"));

    assert_eq!(by_kind["result"]["plugins"].as_array().unwrap().len(), 1);
    assert_eq!(
        by_kind["result"]["plugins"][0]["name"],
        json!("vault-bridge")
    );
}

/// Importing a signed Plugin index via `plugin.index_import` immediately stops
/// any live running Plugin matching a revocation in active Runs and records
/// `plugin_revoked` in the Audit log (ADR 0033, issue 911).
///
/// Covers: `story:7-11`
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end RPC test tracking a live in-memory Plugin instance across plugin.index_import"
)]
#[test]
fn plugin_index_import_immediately_stops_live_revoked_plugin_and_audits() {
    use std::sync::Arc;

    use goodfetch_protocol::catalog::{
        Operation, OperationClass, OperationKind, ProtocolVersion, Reach, Stability, schema_of,
    };
    use goodfetch_protocol::plugin::PluginManifest;
    use goodfetch_protocol::plugin::index::PLUGIN_REVOKED_AUDIT;
    use goodfetch_protocol::run::RunId;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    use crate::composition::{Contribution, Handler};
    use crate::plugin_gate::PluginFetch;
    use crate::plugin_host::instance::{InMemoryPlugin, PluginInstance, Scope};
    use crate::settings::{Layers, resolve};

    let env = TestEnv::new();
    let (signer, trust) = signer_and_trust();
    let now: Timestamp = "2026-01-05T09:00:00Z".parse().unwrap();
    let fresh_exp = Timestamp::from_second(now.as_second() + 14 * 86_400).unwrap();
    let mut rev_index = fixture_index(6, now, fresh_exp);
    let target_signer = rev_index.plugins[0].signer.clone();
    let target_digest = rev_index.plugins[0].digest.clone();
    rev_index.revocations.push(Revocation {
        digest: None,
        signer: Some(target_signer.clone()),
        reason: "compromised release signer".to_owned(),
        revoked_at: now.to_string(),
    });
    let bundle = signer.sign(rev_index).unwrap();

    let tracked_slot: Arc<crate::sync::AsyncMutex<Option<PluginInstance>>> =
        Arc::new(crate::sync::AsyncMutex::new(None));
    let slot_for_op = Arc::clone(&tracked_slot);
    let signer_for_op = target_signer;
    let digest_for_op = target_digest;
    let track_op: &'static Operation = Box::leak(Box::new(Operation {
        name: "test.track_live_plugin",
        description: "Tracks a live in-memory Plugin instance on an active Run.",
        class: OperationClass::Read,
        kind: OperationKind::RoundTrip,
        reach: Reach::AllSurfaces,
        params: schema_of::<Value>,
        result: schema_of::<Value>,
        events: &[],
        cancellable: false,
        input: None,
        bound: None,
        stability: Stability::Experimental,
        deprecated: None,
        arrived_in: ProtocolVersion { major: 0, minor: 1 },
    }));
    let contribution = Contribution::new("test-track-live-plugin").with_handler(Handler::new(
        track_op,
        move |params: Value, context| {
            let slot = Arc::clone(&slot_for_op);
            let signer_id = signer_for_op.clone();
            let digest_val = digest_for_op.clone();
            async move {
                let run_id: RunId = serde_json::from_value(params["run_id"].clone()).unwrap();
                let parts = context.runs().live(run_id.clone()).await.unwrap();
                let resolved =
                    resolve(&Layers::default(), Product::Collie, Product::Collie).unwrap();
                let fetch = Arc::new(
                    PluginFetch::of(
                        &resolved,
                        "kettle",
                        context.engine().clock(),
                        context.engine().owner().blocking_threads(),
                    )
                    .unwrap(),
                );
                let manifest = PluginManifest::read(
                    json!({
                        "manifest_version": "0.1",
                        "name": "kettle",
                        "version": "1.0.0",
                        "kinds": ["extract"],
                        "protocol": { "min": "0.1", "max": "0.1" },
                        "entrypoint": "kettle",
                        "network_level": "none",
                    })
                    .to_string()
                    .as_bytes(),
                )
                .unwrap();
                let (instance, mut peer) = PluginInstance::start_in_memory(
                    context.engine().owner(),
                    InMemoryPlugin {
                        manifest,
                        product: Product::Collie,
                        fetch,
                        clock: context.engine().clock(),
                        spend: None,
                    },
                    Scope::Run(run_id),
                );
                context.engine().owner().spawn(async move {
                    let mut lines = BufReader::new(peer.from_engine).lines();
                    if let Ok(Some(line)) = lines.next_line().await
                        && let Ok(msg) = serde_json::from_str::<Value>(&line)
                    {
                        let reply = json!({
                            "jsonrpc": "2.0",
                            "id": msg["id"],
                            "result": {
                                "protocol_version": "0.1",
                                "name": "kettle",
                                "version": "1.0.0",
                                "kinds": [{ "kind": "extract", "capabilities": [] }],
                                "network_level": "none",
                            }
                        });
                        let _ = peer
                            .to_engine
                            .write_all(format!("{reply}\n").as_bytes())
                            .await;
                        while let Ok(Some(_)) = lines.next_line().await {}
                    }
                });
                parts
                    .plugins
                    .track_instance(
                        "kettle".to_owned(),
                        Some(digest_val),
                        Some(signer_id),
                        instance.clone(),
                    )
                    .await;
                *slot.lock().await = Some(instance);
                Ok::<_, crate::CallError>(json!({ "tracked": true }))
            }
        },
    ));

    let engine =
        engine_with(Product::Collie, Some(contribution)).with_plugin_index_trust_root(trust);
    let (imported, ended_code, audit) = attached_on(&engine, &env, |mut client| {
        let bundle_val = serde_json::to_value(&bundle).unwrap();
        let slot = Arc::clone(&tracked_slot);
        async move {
            client
                .send(&[json!({
                    "jsonrpc": "2.0", "id": 0, "method": "hello",
                    "params": { "protocol_version": "0.1", "surface": "cli", "needs": "collie", "product_version": "1.4.0" },
                })])
                .await;
            client.next().await.unwrap();
            let _ = call(&mut client, 1, "run.start", json!({ "run_id": "rev-live" })).await;
            let tracked = call(
                &mut client,
                2,
                "test.track_live_plugin",
                json!({ "run_id": "rev-live" }),
            )
            .await;
            assert_eq!(tracked["result"]["tracked"], json!(true), "{tracked}");

            let imported = call(
                &mut client,
                3,
                "plugin.index_import",
                json!({ "bundle": bundle_val }),
            )
            .await;
            let ended_code = slot
                .lock()
                .await
                .as_ref()
                .and_then(|inst| inst.ended().map(|err| err.code().to_owned()));
            let _ = call(
                &mut client,
                4,
                "run.finish",
                json!({ "run_id": "rev-live" }),
            )
            .await;
            let audit = call(&mut client, 5, "audit.export", json!({})).await;
            (imported, ended_code, audit)
        }
    });

    assert_eq!(imported["result"]["version"], json!(6), "{imported}");
    assert_eq!(
        ended_code.as_deref(),
        Some("plugin_revoked"),
        "plugin.index_import must stop live revoked Plugin immediately"
    );
    let entries = audit["result"]["entries"].as_array().unwrap();
    assert!(
        entries.iter().any(|entry| {
            entry["kind"] == json!(PLUGIN_REVOKED_AUDIT.name)
                && entry["details"]["plugin"] == json!("kettle")
                && entry["details"]["stopped_running"] == json!(true)
        }),
        "expected plugin_revoked audit entry: {audit}"
    );
}
