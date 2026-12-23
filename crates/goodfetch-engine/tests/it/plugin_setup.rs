//! Integration tests for `plugin setup` attestation verification and
//! installation (ADRs 0033, 0039 and 0099; issue 884).
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests create temporary files and inspect permissions outside any async worker"
)]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::Duration;

use data_encoding::HEXLOWER;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::plugin_provenance::{AttestationSigner, AttestationTrustRoot};
use goodfetch_engine::plugin_setup::{SetupTarget, release_signer};
use goodfetch_engine::politeness::PolitenessOptions;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::secrets::Keychain;
use goodfetch_engine::tasks::BlockingPolicy;
use goodfetch_engine::transport::{self, Network};
use goodfetch_engine::{Channel, Composition, Dependencies, Engine, Identity, wire};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{HelloParams, ProductVersion, Surface};
use goodfetch_protocol::jsonrpc::RequestId;
use goodfetch_protocol::plugin::index::{ProvenanceStatement, SignerIdentity};
use goodfetch_protocol::plugin::setup::{
    PLUGIN_SETUP, PluginSetupComponent, PluginSetupParams, PluginSetupResult,
};
use goodfetch_test_support::{TestEnv, real_time_runtime};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

const TEST_KEY_ID: &str = "sigstore-sandbox-test-key-1";

fn sha256_of(bytes: &[u8]) -> String {
    format!("sha256:{}", HEXLOWER.encode(&Sha256::digest(bytes)))
}

fn sign_bytes(signer: &AttestationSigner, identity: SignerIdentity, bytes: &[u8], dest: &Path) {
    let att = signer
        .sign(ProvenanceStatement {
            subject_digest: sha256_of(bytes),
            signer: identity,
        })
        .unwrap();
    fs::write(dest, serde_json::to_string_pretty(&att).unwrap()).unwrap();
}

/// Calls `plugin.setup` over the engine's real JSON-RPC transport with an
/// isolated [`SetupTarget`] and optional test [`AttestationTrustRoot`]
/// (ADR 0059), returning the raw JSON-RPC reply.
fn call_plugin_setup(
    env: &TestEnv,
    trust: Option<&AttestationTrustRoot>,
    target: &SetupTarget,
    params: &PluginSetupParams,
) -> Value {
    let trust = trust.cloned();
    let target = target.clone();
    let params_json = json!(params);
    real_time_runtime().block_on(async move {
        let version = ProductVersion::parse("0.0.0").unwrap();
        let identity = Identity {
            product: Product::Collie,
            product_version: version.clone(),
            channel: Channel::CratesIo,
        };
        let composition = Composition::default().with(goodfetch_engine::contribution());
        let mut engine = Engine::new(identity, &composition)
            .unwrap()
            .with_plugin_setup_target(target);
        if let Some(trust) = trust {
            engine = engine.with_plugin_attestation_trust_root(trust);
        }
        let dependencies = Dependencies {
            home: Home::new(env.home().to_owned()),
            environment: BTreeMap::new(),
            keychain: Keychain::absent(),
            clock: Clock::system(),
            entropy: Entropy::seeded(env.seed()),
            blocking: BlockingPolicy::Inline,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: PolitenessOptions::default(),
        };
        let (network, dialer) = transport::in_memory();
        let serve = engine.run_attached(Network::InMemory(network), dependencies);
        let client = async move {
            let (reader, mut writer) = dialer.connect().await.unwrap().split();
            let mut replies = BufReader::new(reader).lines();
            let hello = HelloParams {
                needs: Some(Product::Collie),
                ..HelloParams::new(Surface::Cli, version)
            };
            let hello_req = wire::request_line(&RequestId::Number(0), "hello", &hello).unwrap();
            writer.write_all(&hello_req).await.unwrap();
            loop {
                let line = replies.next_line().await.unwrap().unwrap();
                let message: Value = serde_json::from_str(&line).unwrap();
                if message["id"] == 0 {
                    assert!(message.get("result").is_some(), "hello: {message}");
                    break;
                }
            }
            let setup_req =
                wire::request_line(&RequestId::Number(1), PLUGIN_SETUP.name, &params_json).unwrap();
            writer.write_all(&setup_req).await.unwrap();
            let reply = loop {
                let line = replies.next_line().await.unwrap().unwrap();
                let message: Value = serde_json::from_str(&line).unwrap();
                if message["id"] == 1 {
                    break message;
                }
            };
            writer.shutdown().await.unwrap();
            reply
        };
        tokio::time::timeout(Duration::from_secs(30), async {
            let (served, reply) = tokio::join!(serve, client);
            served.unwrap();
            reply
        })
        .await
        .expect("the attached engine and Client finish")
    })
}

/// `plugin setup` verifies the helper's attestation under a test trust root
/// and installs a non-setuid copy of the helper plus its AppArmor profile
/// granting `userns` exclusively to the installed helper path.
///
/// Covers: `story:7-23`, `operation:plugin.setup`
#[test]
fn plugin_setup_installs_helper_and_profile_after_attestation_verifies() {
    let env = TestEnv::new();
    let src_dir = env.folder().join("release");
    let dst_dir = env.folder().join("installed");
    fs::create_dir_all(&src_dir).unwrap();

    let helper_bytes = b"#!/bin/sh\n# verified goodfetch-sandbox test binary\n";
    let helper_src = src_dir.join("goodfetch-sandbox");
    let att_src = src_dir.join("goodfetch-sandbox.att.json");
    fs::write(&helper_src, helper_bytes).unwrap();

    let (signer, trust) = AttestationSigner::for_root(TEST_KEY_ID, [0x42; 32]);
    let expected_signer = release_signer();
    sign_bytes(&signer, expected_signer.clone(), helper_bytes, &att_src);

    let target = SetupTarget {
        helper_dest: dst_dir.join("libexec/goodfetch-sandbox"),
        profile_dest: dst_dir.join("apparmor.d/goodfetch-sandbox"),
        expected_signer: expected_signer.clone(),
        load_profile: false,
        register_service: false,
    };
    let params = PluginSetupParams {
        component: Some(PluginSetupComponent::SandboxHelper),
        helper: helper_src.display().to_string(),
        attestation: att_src.display().to_string(),
        profile: None,
        profile_attestation: None,
    };

    let reply = call_plugin_setup(&env, Some(&trust), &target, &params);
    assert!(reply.get("result").is_some(), "plugin.setup: {reply}");
    let installed: PluginSetupResult = serde_json::from_value(reply["result"].clone()).unwrap();

    assert_eq!(installed.helper_digest, sha256_of(helper_bytes));
    assert_eq!(installed.signer, expected_signer);
    assert_eq!(fs::read(&target.helper_dest).unwrap(), helper_bytes);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(&target.helper_dest)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(mode, 0o755, "helper must be 0755 and never setuid/setgid");
        let pmode = fs::metadata(&target.profile_dest)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(pmode, 0o644);
    }
    let profile = fs::read_to_string(&target.profile_dest).unwrap();
    assert!(
        profile.contains(&target.helper_dest.display().to_string()),
        "profile must name installed helper path:\n{profile}"
    );
    assert!(
        profile.contains("userns,"),
        "profile must grant userns:\n{profile}"
    );
}

fn assert_refused(
    env: &TestEnv,
    params: &PluginSetupParams,
    trust: Option<&AttestationTrustRoot>,
    target: &SetupTarget,
    expected_reason: &str,
) {
    let reply = call_plugin_setup(env, trust, target, params);
    let data = &reply["error"]["data"];
    assert_eq!(data["code"], "plugin_attestation_invalid", "{reply}");
    assert_eq!(data["reason"], expected_reason, "{reply}");
    assert!(!target.helper_dest.exists());
    assert!(!target.profile_dest.exists());
}

/// `plugin setup` refuses any helper whose attestation does not verify —
/// tampered helper bytes, wrong signing key, wrong signer identity, missing or
/// malformed attestation, or custom profile with missing/bad attestation —
/// with `plugin_attestation_invalid` and writes nothing to disk.
///
/// Covers: `story:7-23`, `operation:plugin.setup`
#[test]
fn plugin_setup_refuses_unverified_helper_or_profile_and_writes_nothing() {
    let env = TestEnv::new();
    let src_dir = env.folder().join("release");
    let dst_dir = env.folder().join("installed");
    fs::create_dir_all(&src_dir).unwrap();

    let helper_bytes = b"genuine-goodfetch-sandbox-bytes";
    let helper_src = src_dir.join("goodfetch-sandbox");
    fs::write(&helper_src, helper_bytes).unwrap();

    let (good_signer, trust) = AttestationSigner::for_root(TEST_KEY_ID, [0x11; 32]);
    let (rogue_signer, _) = AttestationSigner::for_root(TEST_KEY_ID, [0x99; 32]);
    let expected_signer = release_signer();
    let target = SetupTarget {
        helper_dest: dst_dir.join("libexec/goodfetch-sandbox"),
        profile_dest: dst_dir.join("apparmor.d/goodfetch-sandbox"),
        expected_signer: expected_signer.clone(),
        load_profile: false,
        register_service: false,
    };
    let params_for = |att: &Path, profile: Option<&Path>| PluginSetupParams {
        component: Some(PluginSetupComponent::SandboxHelper),
        helper: helper_src.display().to_string(),
        attestation: att.display().to_string(),
        profile: profile.map(|p| p.display().to_string()),
        profile_attestation: None,
    };

    // 1. Tampered helper / digest mismatch.
    let mismatch_att = src_dir.join("mismatch.att.json");
    sign_bytes(
        &good_signer,
        expected_signer.clone(),
        b"different-bytes",
        &mismatch_att,
    );
    assert_refused(
        &env,
        &params_for(&mismatch_att, None),
        Some(&trust),
        &target,
        "digest_mismatch",
    );

    // 2. Signed by untrusted key.
    let bad_sig_att = src_dir.join("bad-sig.att.json");
    sign_bytes(
        &rogue_signer,
        expected_signer.clone(),
        helper_bytes,
        &bad_sig_att,
    );
    assert_refused(
        &env,
        &params_for(&bad_sig_att, None),
        Some(&trust),
        &target,
        "bad_signature",
    );

    // 3. Signed under wrong signer identity.
    let wrong_signer_att = src_dir.join("wrong-signer.att.json");
    sign_bytes(
        &good_signer,
        SignerIdentity {
            repository: "attacker/fork".to_owned(),
            workflow: ".github/workflows/release.yml".to_owned(),
            issuer: expected_signer.issuer.clone(),
        },
        helper_bytes,
        &wrong_signer_att,
    );
    assert_refused(
        &env,
        &params_for(&wrong_signer_att, None),
        Some(&trust),
        &target,
        "signer_mismatch",
    );

    // 4. Empty bundled trust root refuses everything.
    let valid_att = src_dir.join("valid.att.json");
    sign_bytes(&good_signer, expected_signer, helper_bytes, &valid_att);
    assert_refused(
        &env,
        &params_for(&valid_att, None),
        None,
        &target,
        "bad_signature",
    );

    // 5. Custom profile without attestation refuses and installs neither file.
    let custom_profile = src_dir.join("custom.profile");
    fs::write(&custom_profile, "abi <abi/4.0>,\n").unwrap();
    assert_refused(
        &env,
        &params_for(&valid_att, Some(&custom_profile)),
        Some(&trust),
        &target,
        "missing",
    );
}

/// `plugin setup` installs the Windows `goodfetch-filter-broker` only after
/// verifying its Sigstore provenance attestation under a test trust root
/// (ADR 0059) and refuses any unattested, tampered, or rogue-signed binary
/// with `plugin_attestation_invalid`, writing nothing to disk (ADRs 0033,
/// 0039 and 0099; issue 879).
///
/// Covers: `story:7-24`, `operation:plugin.setup`
#[test]
fn plugin_setup_installs_windows_filter_broker_only_after_attestation_verifies() {
    let env = TestEnv::new();
    let src_dir = env.folder().join("release");
    let dst_dir = env.folder().join("installed");
    fs::create_dir_all(&src_dir).unwrap();

    let broker_bytes = b"MZ-verified-goodfetch-filter-broker-test-binary";
    let broker_src = src_dir.join("goodfetch-filter-broker.exe");
    let good_att = src_dir.join("goodfetch-filter-broker.att.json");
    let bad_att = src_dir.join("rogue.att.json");
    let wrong_digest_att = src_dir.join("wrong-digest.att.json");
    fs::write(&broker_src, broker_bytes).unwrap();

    let (signer, trust) = AttestationSigner::for_root("broker-setup-key", [0x24; 32]);
    let (rogue, _) = AttestationSigner::for_root("broker-setup-key", [0x88; 32]);
    let expected_signer = release_signer();
    sign_bytes(&signer, expected_signer.clone(), broker_bytes, &good_att);
    sign_bytes(&rogue, expected_signer.clone(), broker_bytes, &bad_att);
    sign_bytes(
        &signer,
        expected_signer.clone(),
        b"other-bytes",
        &wrong_digest_att,
    );

    let target = SetupTarget {
        helper_dest: dst_dir.join("Goodfetch/goodfetch-filter-broker.exe"),
        profile_dest: dst_dir.join("unused"),
        expected_signer: expected_signer.clone(),
        load_profile: false,
        register_service: false,
    };

    // Unverified (rogue key) and tampered (digest mismatch) attestations are refused and write nothing.
    for (att_path, expected_reason) in [
        (&bad_att, "bad_signature"),
        (&wrong_digest_att, "digest_mismatch"),
    ] {
        let params = PluginSetupParams {
            component: Some(PluginSetupComponent::FilterBroker),
            helper: broker_src.display().to_string(),
            attestation: att_path.display().to_string(),
            profile: None,
            profile_attestation: None,
        };
        assert_refused(&env, &params, Some(&trust), &target, expected_reason);
    }

    // Valid attestation installs the verified broker binary.
    let valid_params = PluginSetupParams {
        component: Some(PluginSetupComponent::FilterBroker),
        helper: broker_src.display().to_string(),
        attestation: good_att.display().to_string(),
        profile: None,
        profile_attestation: None,
    };
    let reply = call_plugin_setup(&env, Some(&trust), &target, &valid_params);
    assert!(reply.get("result").is_some(), "plugin.setup: {reply}");
    let installed: PluginSetupResult = serde_json::from_value(reply["result"].clone()).unwrap();
    assert_eq!(installed.component, PluginSetupComponent::FilterBroker);
    assert_eq!(installed.helper_digest, sha256_of(broker_bytes));
    assert_eq!(
        installed.service_name.as_deref(),
        Some("GoodfetchFilterBroker")
    );
    assert_eq!(installed.signer, expected_signer);
    assert_eq!(fs::read(&target.helper_dest).unwrap(), broker_bytes);
}
