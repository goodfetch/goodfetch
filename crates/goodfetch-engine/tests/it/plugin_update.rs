//! `plugin update`: permission diff (added, widened, removed), approval for new
//! or wider permissions, `plugin_signer_changed` refusal and re-approval, and
//! no automatic update on engine start, Run or Plugin index refresh (ADRs 0033,
//! 0052 and 0059; issue 924).
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests write bundles and read lockfiles outside async workers"
)]

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::Path;

use goodfetch_engine::browser_cache::{BrowserCache, CacheLocation};
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::pinned_download::Digest;
use goodfetch_engine::plugin_add::{self, ProvenancePolicy};
use goodfetch_engine::plugin_index::PluginIndexStore;
use goodfetch_engine::plugin_lockfile;
use goodfetch_engine::plugin_oci::{
    INDEX_MEDIA_TYPE, MANIFEST_MEDIA_TYPE, Platform, SIGSTORE_BUNDLE_MEDIA_TYPE,
    TAR_GZIP_MEDIA_TYPE,
};
use goodfetch_engine::plugin_provenance::AttestationSigner;
use goodfetch_engine::plugin_runtime::RuntimeCatalog;
use goodfetch_engine::plugin_store::PluginStore;
use goodfetch_engine::plugin_update::{self, UpdateOptions};
use goodfetch_engine::settings::{Resolved, SettingsFiles};
use goodfetch_engine::signed_set::SignedSetSigner;
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_engine::transport::{self, Network};
use goodfetch_engine::{Channel, Composition, Dependencies, Engine, Identity, wire};
use goodfetch_protocol::audit::{AUDIT_EXPORT, AuditExportParams, AuditExported};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{HelloParams, ProductVersion, Surface};
use goodfetch_protocol::jsonrpc::RequestId;
use goodfetch_protocol::plugin::PluginKindName;
use goodfetch_protocol::plugin::add::{
    AttestationFailureReason, PLUGIN_ADD, PluginAddParams, PluginAdded, PluginApproval,
    PluginAttestationInvalidDetails,
};
use goodfetch_protocol::plugin::approvals::{Approvals, Origin, Permission, stated};
use goodfetch_protocol::plugin::index::{
    IndexEntry, PluginIndex, ProvenanceAttestation, ProvenanceStatement, SignerIdentity,
};
use goodfetch_protocol::plugin::lockfile::LOCKFILE_NAME;
use goodfetch_protocol::plugin::settings::{PLUGINS, PluginEntry};
use goodfetch_protocol::plugin::update::{PLUGIN_UPDATE, PluginUpdateParams, PluginUpdated};
use goodfetch_test_support::{OciRegistryStandIn, TestEnv};
use hyper::{HeaderMap, StatusCode};
use jiff::Timestamp;
use rstest::rstest;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::downloads::StandIn;
use crate::plugin_install::{REPOSITORY, store};
use crate::plugin_provenance::policy_allowing;

const ATT_KEY_ID: &str = "sigstore-update-key-1";
const ATT_SEED: [u8; 32] = [0x61; 32];
const IDX_KEY_ID: &str = "index-update-key-1";
const IDX_SEED: [u8; 32] = [0x62; 32];
const IDX_ISSUER: &str = "https://token.actions.githubusercontent.com";
const IDX_WORKFLOW: &str = "https://github.com/goodfetch/goodfetch/.github/workflows/plugin-index-publish.yml@refs/heads/main";

fn original_signer() -> SignerIdentity {
    SignerIdentity {
        issuer: IDX_ISSUER.to_owned(),
        workflow: "https://github.com/vendor/kettle/.github/workflows/release.yml@refs/tags/v1.0.0"
            .to_owned(),
        repository: "github.com/vendor/kettle".to_owned(),
    }
}

fn new_owner_signer() -> SignerIdentity {
    SignerIdentity {
        issuer: IDX_ISSUER.to_owned(),
        workflow:
            "https://github.com/hijacker/kettle/.github/workflows/release.yml@refs/tags/v2.0.0"
                .to_owned(),
        repository: "github.com/hijacker/kettle".to_owned(),
    }
}

fn manifest_bundle(manifest: &Value) -> Vec<u8> {
    let manifest_text = manifest.to_string();
    let script = b"#!/bin/sh\nexit 0\n";
    let mut tar_builder = tar::Builder::new(Vec::new());
    for (path, bytes, mode) in [
        ("goodfetch-plugin.json", manifest_text.as_bytes(), 0o644u32),
        ("kettle", script.as_slice(), 0o755u32),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_size(u64::try_from(bytes.len()).unwrap());
        header.set_mode(mode);
        header.set_entry_type(tar::EntryType::Regular);
        tar_builder.append_data(&mut header, path, bytes).unwrap();
    }
    let tar_bytes = tar_builder.into_inner().unwrap();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&tar_bytes).unwrap();
    gz.finish().unwrap()
}

struct RegistryRoutes {
    routes: BTreeMap<String, Vec<u8>>,
}

impl RegistryRoutes {
    fn new() -> Self {
        Self {
            routes: BTreeMap::new(),
        }
    }

    fn publish(
        &mut self,
        name: &str,
        manifest: &Value,
        att_signer: &AttestationSigner,
        signer_id: SignerIdentity,
    ) -> String {
        let repo = format!("goodfetch-plugin-{name}");
        let layer = manifest_bundle(manifest);
        let oci_manifest = serde_json::to_vec(&json!({
            "schemaVersion": 2,
            "mediaType": MANIFEST_MEDIA_TYPE,
            "config": {
                "mediaType": "application/vnd.oci.empty.v1+json",
                "digest": Digest::of(b"{}").to_string(),
                "size": 2,
            },
            "layers": [{
                "mediaType": TAR_GZIP_MEDIA_TYPE,
                "digest": Digest::of(&layer).to_string(),
                "size": layer.len(),
            }],
        }))
        .unwrap();
        let host = Platform::host();
        let index = serde_json::to_vec(&json!({
            "schemaVersion": 2,
            "mediaType": INDEX_MEDIA_TYPE,
            "manifests": [{
                "mediaType": MANIFEST_MEDIA_TYPE,
                "digest": Digest::of(&oci_manifest).to_string(),
                "size": oci_manifest.len(),
                "platform": { "os": host.os, "architecture": host.architecture },
            }],
        }))
        .unwrap();
        let digest = Digest::of(&index).to_string();
        let attestation: ProvenanceAttestation = att_signer
            .sign(ProvenanceStatement {
                subject_digest: digest.clone(),
                signer: signer_id,
            })
            .unwrap();
        let att_blob = serde_json::to_vec(&attestation).unwrap();
        let att_manifest = serde_json::to_vec(&json!({
            "schemaVersion": 2,
            "mediaType": MANIFEST_MEDIA_TYPE,
            "artifactType": SIGSTORE_BUNDLE_MEDIA_TYPE,
            "config": {
                "mediaType": "application/vnd.oci.empty.v1+json",
                "digest": Digest::of(b"{}").to_string(),
                "size": 2,
            },
            "layers": [{
                "mediaType": SIGSTORE_BUNDLE_MEDIA_TYPE,
                "digest": Digest::of(&att_blob).to_string(),
                "size": att_blob.len(),
            }],
        }))
        .unwrap();
        let referrers = serde_json::to_vec(&json!({
            "schemaVersion": 2,
            "mediaType": INDEX_MEDIA_TYPE,
            "manifests": [{
                "mediaType": MANIFEST_MEDIA_TYPE,
                "artifactType": SIGSTORE_BUNDLE_MEDIA_TYPE,
                "digest": Digest::of(&att_manifest).to_string(),
                "size": att_manifest.len(),
            }],
        }))
        .unwrap();

        self.routes
            .insert(format!("/v2/{repo}/manifests/{digest}"), index);
        self.routes.insert(
            format!("/v2/{repo}/manifests/{}", Digest::of(&oci_manifest)),
            oci_manifest,
        );
        self.routes
            .insert(format!("/v2/{repo}/blobs/{}", Digest::of(&layer)), layer);
        self.routes
            .insert(format!("/v2/{repo}/referrers/{digest}"), referrers);
        self.routes.insert(
            format!("/v2/{repo}/manifests/{}", Digest::of(&att_manifest)),
            att_manifest,
        );
        self.routes.insert(
            format!("/v2/{repo}/blobs/{}", Digest::of(&att_blob)),
            att_blob,
        );
        digest
    }

    fn handler(self) -> impl Fn(&str, &HeaderMap) -> (StatusCode, Vec<u8>) + use<> {
        let routes = self.routes;
        move |path, _| match routes.get(path) {
            Some(bytes) => (StatusCode::OK, bytes.clone()),
            None => (StatusCode::NOT_FOUND, Vec::new()),
        }
    }
}

fn index_entry(authority: &str, digest: &str, signer: SignerIdentity, version: u64) -> PluginIndex {
    PluginIndex {
        version,
        signed_at: "2026-11-27T00:00:00Z".to_owned(),
        expires_at: "2026-12-11T00:00:00Z".to_owned(),
        plugins: vec![IndexEntry {
            name: "kettle".to_owned(),
            reference: format!("{authority}/goodfetch-plugin-kettle"),
            digest: digest.to_owned(),
            kinds: vec![PluginKindName::NOTIFICATION],
            signer,
            origin: Origin::ThirdParty,
            conformance: Vec::new(),
        }],
        revocations: Vec::new(),
    }
}

fn lockfile_of(env: &TestEnv) -> std::path::PathBuf {
    env.folder().join(LOCKFILE_NAME)
}

fn read_lockfile_entry(
    path: &Path,
    name: &str,
) -> Option<goodfetch_protocol::plugin::lockfile::LockedPlugin> {
    let text = std::fs::read_to_string(path).ok()?;
    plugin_lockfile::read(&text).ok()?.locked(name).cloned()
}

fn v1_manifest() -> Value {
    json!({
        "manifest_version": "0.1",
        "name": "kettle",
        "version": "1.0.0",
        "kinds": ["notification"],
        "protocol": { "min": "0.1", "max": "0.1" },
        "entrypoint": "kettle",
        "network_level": "none",
        "permissions": {
            "domains": ["api.shop.test", "old.example"],
            "secrets": ["env:TOKEN"],
            "grants": ["effects"],
        },
    })
}

fn v2_wider_manifest() -> Value {
    json!({
        "manifest_version": "0.1",
        "name": "kettle",
        "version": "2.0.0",
        "kinds": ["notification"],
        "protocol": { "min": "0.1", "max": "0.1" },
        "entrypoint": "kettle",
        "network_level": "proxy_tcp",
        "permissions": {
            "domains": ["*.shop.test", "new.example"],
            "secrets": ["env:TOKEN", "env:EXTRA"],
            "grants": ["effects", "secret_value"],
        },
    })
}

fn v3_narrower_manifest() -> Value {
    json!({
        "manifest_version": "0.1",
        "name": "kettle",
        "version": "3.0.0",
        "kinds": ["notification"],
        "protocol": { "min": "0.1", "max": "0.1" },
        "entrypoint": "kettle",
        "network_level": "none",
        "permissions": {
            "domains": ["*.shop.test"],
            "secrets": [],
            "grants": ["effects"],
        },
    })
}

fn cli_call<R: DeserializeOwned>(env: &TestEnv, method: &str, params: &impl Serialize) -> R {
    goodfetch_test_support::real_time_runtime().block_on(attached_call(env, method, params))
}

/// Run the person-only RPC through the same handler that edits Operator policy.
async fn attached_call<R: DeserializeOwned>(
    env: &TestEnv,
    method: &str,
    params: &impl Serialize,
) -> R {
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    let version = ProductVersion::parse("0.0.0").unwrap();
    let identity = Identity {
        product: Product::Collie,
        product_version: version.clone(),
        channel: Channel::CratesIo,
    };
    let composition = Composition::default().with(goodfetch_engine::contribution());
    let engine = Engine::new(identity, &composition).unwrap();
    let dependencies = Dependencies {
        home: Home::new(env.home().to_owned()),
        environment: BTreeMap::new(),
        keychain: goodfetch_engine::secrets::Keychain::absent(),
        clock: goodfetch_engine::clock::Clock::system(),
        entropy: goodfetch_engine::entropy::Entropy::seeded(env.seed()),
        blocking: BlockingPolicy::Inline,
        run_state_location: RunStateLocation::PerMajor,
        run_state: goodfetch_engine::run_state::RunStateOptions::default(),
        politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
    };
    let (network, dialer) = transport::in_memory();
    let serve = engine.run_attached(Network::InMemory(network), dependencies);
    let client = async {
        let (reader, mut writer) = dialer.connect().await.unwrap().split();
        let mut replies = BufReader::new(reader).lines();
        let hello = HelloParams {
            needs: Some(Product::Collie),
            ..HelloParams::new(Surface::Cli, version)
        };
        let mut call = async |id, name: &str, input: Value| {
            let request = wire::request_line(&RequestId::Number(id), name, &input).unwrap();
            writer.write_all(&request).await.unwrap();
            loop {
                let line = replies.next_line().await.unwrap().unwrap();
                let mut message: Value = serde_json::from_str(&line).unwrap();
                if message["id"] == id {
                    assert!(message.get("result").is_some(), "{name}: {message}");
                    break message["result"].take();
                }
            }
        };
        call(0, "hello", json!(hello)).await;
        let result = call(1, method, json!(params)).await;
        writer.shutdown().await.unwrap();
        serde_json::from_value(result).unwrap()
    };
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        let (served, result) = tokio::join!(serve, client);
        served.unwrap();
        result
    })
    .await
    .expect("the attached engine and Client finish")
}

/// Two unsigned releases admitted only by their exact Operator policy digests.
struct DigestUpdate {
    env: TestEnv,
    files: SettingsFiles,
    _registry: OciRegistryStandIn,
    params: PluginUpdateParams,
}

impl DigestUpdate {
    fn new(target: &Value, policy: &str) -> Self {
        Self::between(&v1_manifest(), target, policy)
    }

    fn between(installed: &Value, target: &Value, policy: &str) -> Self {
        let env = TestEnv::new();
        let home = Home::new(env.home().to_owned());
        let files = SettingsFiles::of(&home, &ProductVersion::parse("0.0.0").unwrap());
        let path = files.operator_policy();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let host = "registry.test";
        let registry = OciRegistryStandIn::start(&[host]);
        let ca = env.folder().join("registry-ca.pem");
        registry.write_authority(&ca);
        let pin = |manifest: &Value, extra: &str| {
            let manifest = manifest.to_string();
            let bundle = [
                ("goodfetch-plugin.json", manifest.as_bytes(), 0o644),
                ("kettle", b"#!/bin/sh\nexit 0\n", 0o755),
            ];
            let digest = registry.publish_plugin_bundle(REPOSITORY, &bundle);
            let text = format!(
                r#"version = "0.1"
[settings]
network.resolve."registry.test" = ["127.0.0.1"]
tls.trusted_cas."registry.test" = ['{}']
egress.private_ranges = ["registry.test"]
[settings.plugins.kettle]
allow = true
digest = "{digest}"
{extra}
"#,
                ca.display()
            );
            std::fs::write(path, text).unwrap();
            format!("{}/{REPOSITORY}@{digest}", registry.origin(host))
        };
        let add = PluginAddParams {
            reference: pin(installed, ""),
            project: None,
            approve: false,
        };
        let added: PluginAdded = cli_call(&env, PLUGIN_ADD.name, &add);
        assert_eq!(added.approval, None);
        let params = PluginUpdateParams {
            reference: pin(target, policy),
            project: None,
            preview: false,
            approve: true,
            approve_signer_change: false,
        };
        Self {
            env,
            files,
            _registry: registry,
            params,
        }
    }

    fn entry(&self) -> PluginEntry {
        let settings = self.files.machine_settings(Product::Collie).unwrap();
        PluginEntry::read(&settings.value(&PLUGINS)["kettle"]).unwrap()
    }

    fn update(&self) -> PluginUpdated {
        cli_call(&self.env, PLUGIN_UPDATE.name, &self.params)
    }

    fn approvals(&self) -> Vec<Value> {
        let audit: AuditExported = cli_call(&self.env, AUDIT_EXPORT.name, &AuditExportParams {});
        audit
            .entries
            .into_iter()
            .filter(|item| item.entry.kind == "plugin_approved")
            .map(|item| item.entry.details)
            .collect()
    }
}

#[rstest]
#[case::without_approval(false)]
#[case::ordinary_cli_confirmation(true)]
fn digest_update_keeps_unchanged_permissions_withheld(#[case] approve: bool) {
    let mut target = v1_manifest();
    target["version"] = json!("2.0.0");
    let mut update = DigestUpdate::new(&target, "");
    let policy = update.files.operator_policy();
    let before = std::fs::read(policy).unwrap();
    assert!(update.entry().approved.is_empty());
    update.params.preview = true;
    update.params.approve = false;
    let preview = update.update();
    assert!(!preview.applied && !preview.diff.requires_approval && preview.diff.is_empty());
    update.params.preview = false;
    update.params.approve = approve;

    let applied = update.update();

    assert!(applied.applied && applied.diff.is_empty());
    assert_eq!(applied.signer, None);
    let locked = read_lockfile_entry(Path::new(&applied.lockfile), "kettle").unwrap();
    assert_eq!(locked.digest, applied.digest);
    assert_eq!(locked.signer, None);
    assert!(update.entry().approved.is_empty(), "{applied:?}");
    assert_eq!(applied.approval, None);
    assert_eq!(std::fs::read(policy).unwrap(), before);
    assert_eq!(update.approvals(), Vec::<Value>::new());
}

fn domain_update(policy: &str) -> DigestUpdate {
    let mut installed = v1_manifest();
    installed["network_level"] = json!("direct");
    installed["permissions"]["grants"] = json!(["effects", "page_script", "session_credentials"]);
    installed["permissions"]["domains"] = json!([
        "api.shop.test",
        "old.example",
        "ship.old.example",
        "api.other.example"
    ]);
    let mut target = installed.clone();
    target["version"] = json!("2.0.0");
    target["permissions"]["secrets"] = json!(["env:TOKEN", "env:EXTRA"]);
    let grants = r#"
approved.effects = ["shop.test", "orders.ship.old.example", "*.other.example"]
approved.page_script = ["API.SHOP.TEST", "cart.old.example"]
approved.session_credentials = ["shop.test", "old.example"]
approved.direct = true"#;
    DigestUpdate::between(&installed, &target, &format!("{grants}\n{policy}"))
}

fn approved_domains() -> Approvals {
    Approvals {
        effects: ["api.shop.test", "orders.ship.old.example"]
            .map(str::to_owned)
            .into(),
        page_script: ["api.shop.test", "cart.old.example"]
            .map(str::to_owned)
            .into(),
        session_credentials: ["old.example".to_owned()].into(),
        secrets: ["env:EXTRA".to_owned()].into(),
        direct: true,
        ..Approvals::default()
    }
}

#[test]
fn digest_update_preserves_effective_domains_in_policy_and_audit() {
    let mut update = domain_update("");
    let extra = stated(Permission::Secret {
        reference: "env:EXTRA".to_owned(),
    });
    update.params.preview = true;
    update.params.approve = false;
    let preview = update.update();
    assert!(!preview.applied && preview.diff.requires_approval);
    assert_eq!(preview.diff.added, std::slice::from_ref(&extra));
    assert!(preview.diff.widened.is_empty() && preview.diff.removed.is_empty());
    update.params.preview = false;
    update.params.approve = true;

    let applied = update.update();

    assert!(applied.applied);
    assert_eq!(applied.diff, preview.diff);
    assert_eq!(update.entry().approved, approved_domains());
    assert_eq!(
        update.approvals(),
        [json!({
            "plugin": "kettle",
            "digest": applied.digest,
            "permissions": [
                stated(Permission::Effects { domain: "api.shop.test".to_owned() }),
                stated(Permission::Effects { domain: "orders.ship.old.example".to_owned() }),
                stated(Permission::PageScript { domain: "api.shop.test".to_owned() }),
                stated(Permission::PageScript { domain: "cart.old.example".to_owned() }),
                stated(Permission::SessionCredentials { domain: "old.example".to_owned() }),
                extra,
                stated(Permission::Direct),
            ],
        })]
    );
}

fn mixed_update(policy: &str) -> DigestUpdate {
    let mut target = v1_manifest();
    target["version"] = json!("2.0.0");
    target["permissions"]["domains"] = json!(["*.shop.test", "old.example", "new.example"]);
    let grants = r#"approved.effects = ["api.shop.test", "old.example"]"#;
    DigestUpdate::new(&target, &format!("{grants}\n{policy}"))
}

fn assert_approved_effects(plugin: &PluginEntry, digest: &str) {
    let domains = ["*.shop.test", "old.example", "new.example"];
    assert_eq!(plugin.allow, Some(true));
    assert_eq!(plugin.digest.as_deref(), Some(digest));
    let expected = Approvals {
        effects: domains.map(str::to_owned).into(),
        ..Approvals::default()
    };
    assert_eq!(plugin.approved, expected);
}

#[test]
fn digest_update_records_only_prior_grants_and_approved_changes() {
    let update = mixed_update("");

    let applied = update.update();

    assert!(applied.applied && applied.diff.requires_approval);
    let policy = update.files.operator_policy().display().to_string();
    assert_eq!(applied.approval, Some(PluginApproval::Written { policy }));
    assert_approved_effects(&update.entry(), &applied.digest);
    let effect = |domain: &str| {
        stated(Permission::Effects {
            domain: domain.to_owned(),
        })
    };
    assert_eq!(
        update.approvals(),
        [json!({
            "plugin": "kettle",
            "digest": applied.digest,
            "permissions": [effect("*.shop.test"), effect("old.example"), effect("new.example")],
        })]
    );
}

#[test]
fn digest_update_preserves_an_operator_pin_changed_before_the_approval_write() {
    let update = mixed_update("");
    let path = update.files.operator_policy().to_owned();
    let lockfile = update
        .files
        .user_configuration()
        .with_file_name(LOCKFILE_NAME);
    let previous = read_lockfile_entry(&lockfile, "kettle").unwrap();
    let target = update.entry().digest.unwrap();
    assert_ne!(previous.digest, target);
    // Another writer holds the settings lock (ADR 0031) while the release
    // is installed. Restore the original Operator pin before letting go.
    let lock = std::fs::File::create(path.with_file_name("operator-policy.lock")).unwrap();
    lock.lock().unwrap();
    let changed = std::fs::read_to_string(&path)
        .unwrap()
        .replace(&target, &previous.digest);
    let writer = move || {
        let clock = goodfetch_engine::clock::Clock::system();
        let deadline = clock.now() + std::time::Duration::from_secs(30);
        while read_lockfile_entry(&lockfile, "kettle").is_none_or(|pin| pin.digest != target) {
            assert!(clock.now() < deadline, "waiting for the new Plugin pin");
            std::thread::yield_now();
        }
        std::fs::write(path, &changed).unwrap();
        drop(lock);
        changed
    };

    let (changed, applied) = goodfetch_test_support::real_time_runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Threads);
        let apply = attached_call::<PluginUpdated>(&update.env, PLUGIN_UPDATE.name, &update.params);
        let result = tokio::join!(biased; owner.blocking(writer), apply);
        owner.wait().await;
        result
    });

    assert!(applied.applied && applied.diff.requires_approval);
    let pinned = read_lockfile_entry(Path::new(&applied.lockfile), "kettle").unwrap();
    assert_eq!(pinned.digest, applied.digest);
    let store = PluginStore::new(Home::new(update.env.home().to_owned()).plugins());
    assert_eq!(
        store.installed("kettle").unwrap().digest.as_ref(),
        Some(&applied.digest)
    );
    assert_eq!(update.entry().digest, Some(previous.digest));
    assert_eq!(
        std::fs::read_to_string(update.files.operator_policy()).unwrap(),
        changed
    );
    assert_eq!(applied.approval, None);
    assert_eq!(update.approvals(), Vec::<Value>::new());
}

#[test]
fn digest_update_leaves_managed_policy_intact_and_proposes_only_approved_rights() {
    let update = mixed_update("[managed]");
    let policy = update.files.operator_policy();
    let before = std::fs::read(policy).unwrap();

    let applied = update.update();

    let Some(PluginApproval::Managed { entry }) = applied.approval else {
        panic!("expected a managed policy entry");
    };
    let plugin = proposed_plugin(&entry);
    assert_approved_effects(&plugin, &applied.digest);
    assert_eq!(std::fs::read(policy).unwrap(), before);
    assert_eq!(update.approvals(), Vec::<Value>::new());
}

fn proposed_plugin(entry: &str) -> PluginEntry {
    let proposed = goodfetch_engine::settings::operator_policy(
        &format!("version = \"0.1\"\n{entry}"),
        Product::Collie,
        &ProductVersion::parse("0.0.0").unwrap(),
    )
    .unwrap();
    PluginEntry::read(&proposed.settings.get(PLUGINS.name).unwrap()["kettle"]).unwrap()
}

#[test]
fn digest_update_proposes_only_effective_domains_under_managed_policy() {
    let update = domain_update("[managed]");
    let policy = update.files.operator_policy();
    let before = std::fs::read(policy).unwrap();

    let applied = update.update();

    let Some(PluginApproval::Managed { entry }) = applied.approval else {
        panic!("expected a managed policy entry");
    };
    assert_eq!(proposed_plugin(&entry).approved, approved_domains());
    assert_eq!(std::fs::read(policy).unwrap(), before);
    assert_eq!(update.approvals(), Vec::<Value>::new());
}

struct UpdateHarness {
    rt: tokio::runtime::Runtime,
    env: TestEnv,
    server: StandIn,
    plugin_store: PluginStore,
    lockfile: std::path::PathBuf,
    blocking: goodfetch_engine::tasks::BlockingThreads,
    cache: BrowserCache,
    catalog: RuntimeCatalog,
    policy: Option<Resolved>,
    now: Timestamp,
}

impl UpdateHarness {
    fn new(reg: RegistryRoutes) -> Self {
        let rt = goodfetch_test_support::runtime();
        let env = TestEnv::new();
        let server = rt.block_on(StandIn::serve_with(reg.handler()));
        let blocking = TaskOwner::root(BlockingPolicy::Inline).blocking_threads();
        let plugin_store = PluginStore::new(store(&env));
        let lockfile = lockfile_of(&env);
        let cache = BrowserCache::new(&CacheLocation::new(env.home(), None), blocking.clone());
        let catalog = RuntimeCatalog::built_in();
        let now: Timestamp = "2026-11-27T12:00:00Z".parse().unwrap();
        Self {
            rt,
            env,
            server,
            plugin_store,
            lockfile,
            blocking,
            cache,
            catalog,
            policy: None,
            now,
        }
    }

    fn add_kettle(
        &mut self,
        index: &PluginIndex,
        trust: &goodfetch_engine::plugin_provenance::AttestationTrustRoot,
    ) -> goodfetch_protocol::plugin::add::PluginAdded {
        let fetching = self.server.fetching();
        let prov = ProvenancePolicy {
            index: Some(index),
            settings: self.policy.as_ref(),
            trust,
        };
        let env = plugin_add::InstallEnv {
            provenance: &prov,
            fetching: &fetching,
            blocking: &self.blocking,
            store: &self.plugin_store,
            lockfile: &self.lockfile,
            cache: &self.cache,
            catalog: &self.catalog,
            now: self.now,
        };
        let out = self
            .rt
            .block_on(plugin_add::add_checked("kettle", &env))
            .unwrap();
        let _ = self.server.requests();
        out
    }

    fn update_kettle(
        &mut self,
        options: UpdateOptions,
        index: &PluginIndex,
        trust: &goodfetch_engine::plugin_provenance::AttestationTrustRoot,
    ) -> Result<goodfetch_protocol::plugin::update::PluginUpdated, goodfetch_engine::CallError>
    {
        let fetching = self.server.fetching();
        let prov = ProvenancePolicy {
            index: Some(index),
            settings: self.policy.as_ref(),
            trust,
        };
        let env = plugin_add::InstallEnv {
            provenance: &prov,
            fetching: &fetching,
            blocking: &self.blocking,
            store: &self.plugin_store,
            lockfile: &self.lockfile,
            cache: &self.cache,
            catalog: &self.catalog,
            now: self.now,
        };
        let out = self
            .rt
            .block_on(plugin_update::update_checked("kettle", options, &env))
            .map(|(updated, _)| updated);
        let _ = self.server.requests();
        out
    }
}

/// `plugin update` computes added, widened and removed permissions, requires
/// approval for any new or wider permission (leaving the store and lockfile
/// untouched on preview or unapproved apply), applies once approved, and
/// requires no new permission approval when an update only removes permissions.
///
/// Covers: `story:7-11`
#[test]
fn plugin_update_shows_permission_diff_and_requires_approval_for_new_or_wider() {
    let (att_signer, trust) = AttestationSigner::for_root(ATT_KEY_ID, ATT_SEED);
    let mut reg = RegistryRoutes::new();
    let d1 = reg.publish("kettle", &v1_manifest(), &att_signer, original_signer());
    let d2 = reg.publish(
        "kettle",
        &v2_wider_manifest(),
        &att_signer,
        original_signer(),
    );
    let d3 = reg.publish(
        "kettle",
        &v3_narrower_manifest(),
        &att_signer,
        original_signer(),
    );
    let mut h = UpdateHarness::new(reg);

    // Install v1.0.0.
    let idx_v1 = index_entry(&h.server.authority(), &d1, original_signer(), 1);
    assert_eq!(h.add_kettle(&idx_v1, &trust).digest, d1);

    // Preview update to v2.0.0: lists added, widened and removed, leaves v1 untouched.
    let idx_v2 = index_entry(&h.server.authority(), &d2, original_signer(), 2);
    let preview_opts = UpdateOptions {
        preview: true,
        ..UpdateOptions::default()
    };
    let preview = h.update_kettle(preview_opts, &idx_v2, &trust).unwrap();
    assert!(!preview.applied && !preview.signer_changed && preview.diff.requires_approval);
    assert_eq!(preview.digest, d2);
    assert_eq!(preview.signer, Some(original_signer()));
    assert_v2_diff(&preview.diff);
    assert_eq!(
        read_lockfile_entry(&h.lockfile, "kettle").unwrap().digest,
        d1
    );

    // Applying without `approve: true` is refused with `plugin_permission_denied`.
    let refused = h
        .update_kettle(UpdateOptions::default(), &idx_v2, &trust)
        .unwrap_err();
    assert_eq!(refused.code(), "plugin_permission_denied");
    assert_eq!(
        read_lockfile_entry(&h.lockfile, "kettle").unwrap().digest,
        d1
    );

    // Applying with `approve: true` updates store and lockfile.
    let approve_opts = UpdateOptions {
        approve: true,
        ..UpdateOptions::default()
    };
    let applied = h.update_kettle(approve_opts, &idx_v2, &trust).unwrap();
    assert!(applied.applied);
    assert_eq!(applied.version, "2.0.0");
    assert_eq!(
        read_lockfile_entry(&h.lockfile, "kettle").unwrap().digest,
        d2
    );
    assert!(store(&h.env).join("kettle").join("2.0.0").exists());
    assert!(!store(&h.env).join("kettle").join("1.0.0").exists());

    // Shrinking-only update to v3.0.0 applies without requiring new permission approval.
    let idx_v3 = index_entry(&h.server.authority(), &d3, original_signer(), 3);
    let shrunk = h
        .update_kettle(UpdateOptions::default(), &idx_v3, &trust)
        .unwrap();
    assert!(shrunk.applied && !shrunk.diff.requires_approval);
    assert_ne!(shrunk.diff.removed, []);
    assert_eq!(
        read_lockfile_entry(&h.lockfile, "kettle").unwrap().digest,
        d3
    );
}

fn assert_v2_diff(diff: &goodfetch_protocol::plugin::update::PermissionDiff) {
    let added_effect = Permission::Effects {
        domain: "new.example".to_owned(),
    };
    let removed_effect = Permission::Effects {
        domain: "old.example".to_owned(),
    };
    assert!(diff.added.iter().any(|p| p.permission == added_effect));
    assert!(
        diff.widened
            .iter()
            .any(|w| w.kind == "network_level" && w.from == "none" && w.to == "proxy_tcp")
    );
    assert!(
        diff.widened
            .iter()
            .any(|w| w.kind == "effects" && w.from == "api.shop.test" && w.to == "*.shop.test")
    );
    assert!(diff.removed.iter().any(|p| p.permission == removed_effect));
}

/// A previous pin and even explicit rotation approval cannot authenticate
/// a release whose signer disagrees with the current index.
///
/// Covers: `story:7-7`, `story:7-12`, `error:plugin_attestation_invalid`
#[rstest]
#[case::stale_signer(original_signer(), new_owner_signer(), false)]
#[case::approved_but_unlisted_signer(new_owner_signer(), original_signer(), false)]
#[case::preview(new_owner_signer(), original_signer(), true)]
fn update_checks_the_index_signer_before_accepting_a_rotation(
    #[case] found: SignerIdentity,
    #[case] expected: SignerIdentity,
    #[case] preview: bool,
) {
    let (att_signer, trust) = AttestationSigner::for_root(ATT_KEY_ID, ATT_SEED);
    let mut reg = RegistryRoutes::new();
    let d1 = reg.publish("kettle", &v1_manifest(), &att_signer, original_signer());
    let d2 = reg.publish("kettle", &v2_wider_manifest(), &att_signer, found.clone());
    let mut h = UpdateHarness::new(reg);
    let first = index_entry(&h.server.authority(), &d1, original_signer(), 1);
    h.add_kettle(&first, &trust);
    let target = index_entry(&h.server.authority(), &d2, expected.clone(), 2);
    h.policy = Some(policy_allowing("kettle", &d1));

    let refused = h
        .update_kettle(
            UpdateOptions {
                preview,
                approve: true,
                approve_signer_change: true,
            },
            &target,
            &trust,
        )
        .unwrap_err();
    assert_eq!(refused.code(), "plugin_attestation_invalid");
    let details: PluginAttestationInvalidDetails =
        serde_json::from_value(Value::Object(refused.details().unwrap().clone())).unwrap();
    assert_eq!(details.reason, AttestationFailureReason::SignerMismatch);
    assert_eq!(details.expected_signer, Some(expected));
    assert_eq!(details.found_signer, Some(found));
    assert_eq!(details.digest, d2);
    let locked = read_lockfile_entry(&h.lockfile, "kettle").unwrap();
    assert_eq!(locked.digest, d1);
    assert_eq!(locked.signer, Some(original_signer().to_string()));
    assert_eq!(h.plugin_store.installed("kettle").unwrap().digest, Some(d1));
}

/// An exact digest permits this artifact only. It cannot confer a verified
/// signer or approve the wider permissions declared by the new release.
///
/// Covers: `story:7-7`, `story:7-11`, `error:plugin_permission_denied`
#[test]
fn update_by_digest_neither_records_an_unverified_signer_nor_approves_permissions() {
    let (att_signer, trust) = AttestationSigner::for_root(ATT_KEY_ID, ATT_SEED);
    let mut reg = RegistryRoutes::new();
    let d1 = reg.publish("kettle", &v1_manifest(), &att_signer, original_signer());
    let d2 = reg.publish(
        "kettle",
        &v2_wider_manifest(),
        &att_signer,
        new_owner_signer(),
    );
    let mut h = UpdateHarness::new(reg);
    let first = index_entry(&h.server.authority(), &d1, original_signer(), 1);
    h.add_kettle(&first, &trust);
    let target = index_entry(&h.server.authority(), &d2, original_signer(), 2);
    h.policy = Some(policy_allowing("kettle", &d2));

    let preview = h
        .update_kettle(
            UpdateOptions {
                preview: true,
                ..UpdateOptions::default()
            },
            &target,
            &trust,
        )
        .unwrap();
    assert_eq!(preview.signer, None);
    assert!(!preview.signer_changed);
    assert!(preview.diff.requires_approval);
    let refused = h
        .update_kettle(UpdateOptions::default(), &target, &trust)
        .unwrap_err();
    assert_eq!(refused.code(), "plugin_permission_denied");
    assert_eq!(
        read_lockfile_entry(&h.lockfile, "kettle").unwrap().digest,
        d1
    );

    let applied = h
        .update_kettle(
            UpdateOptions {
                approve: true,
                ..UpdateOptions::default()
            },
            &target,
            &trust,
        )
        .unwrap();
    assert!(applied.applied);
    assert_eq!(applied.signer, None);
    let locked = read_lockfile_entry(&h.lockfile, "kettle").unwrap();
    assert_eq!(locked.digest, d2);
    assert_eq!(locked.signer, None);
    assert_eq!(h.plugin_store.installed("kettle").unwrap().signer, None);
}

/// Covers: `story:7-12`, `error:plugin_signer_changed`
#[test]
fn an_exact_digest_does_not_approve_an_authenticated_rotation() {
    let (att_signer, trust) = AttestationSigner::for_root(ATT_KEY_ID, ATT_SEED);
    let mut reg = RegistryRoutes::new();
    let d1 = reg.publish("kettle", &v1_manifest(), &att_signer, original_signer());
    let d2 = reg.publish(
        "kettle",
        &v2_wider_manifest(),
        &att_signer,
        new_owner_signer(),
    );
    let mut h = UpdateHarness::new(reg);
    let first = index_entry(&h.server.authority(), &d1, original_signer(), 1);
    h.add_kettle(&first, &trust);
    let target = index_entry(&h.server.authority(), &d2, new_owner_signer(), 2);
    h.policy = Some(policy_allowing("kettle", &d2));

    let refused = h
        .update_kettle(
            UpdateOptions {
                approve: true,
                ..UpdateOptions::default()
            },
            &target,
            &trust,
        )
        .unwrap_err();
    assert_eq!(refused.code(), "plugin_signer_changed");
    assert_eq!(
        read_lockfile_entry(&h.lockfile, "kettle").unwrap().digest,
        d1
    );
}

/// A release whose verified signer changed from the previously installed
/// release is refused with `plugin_signer_changed` (leaving store and lockfile
/// untouched) and accepted once the operator approves the signer change.
///
/// Covers: `story:7-12`, `error:plugin_signer_changed`
#[test]
fn plugin_update_refuses_changed_signer_and_accepts_after_approval() {
    let (att_signer, trust) = AttestationSigner::for_root(ATT_KEY_ID, ATT_SEED);
    let mut reg = RegistryRoutes::new();
    let d1 = reg.publish("kettle", &v1_manifest(), &att_signer, original_signer());
    let mut v2 = v1_manifest();
    v2["version"] = json!("2.0.0");
    let d2 = reg.publish("kettle", &v2, &att_signer, new_owner_signer());
    let mut h = UpdateHarness::new(reg);

    // Install v1.0.0 signed by `original_signer`.
    let idx_v1 = index_entry(&h.server.authority(), &d1, original_signer(), 1);
    h.add_kettle(&idx_v1, &trust);

    // Index now points at v2.0.0 signed by `new_owner_signer`.
    let idx_v2 = index_entry(&h.server.authority(), &d2, new_owner_signer(), 2);

    // Preview flags `signer_changed: true` with both signers named.
    let preview = h
        .update_kettle(
            UpdateOptions {
                preview: true,
                ..UpdateOptions::default()
            },
            &idx_v2,
            &trust,
        )
        .unwrap();
    assert!(preview.signer_changed);
    assert_eq!(preview.previous_signer, Some(original_signer().to_string()));
    assert_eq!(preview.signer, Some(new_owner_signer()));

    // Applying without `approve_signer_change: true` fails with `plugin_signer_changed`.
    let refused = h
        .update_kettle(
            UpdateOptions {
                approve: true,
                ..UpdateOptions::default()
            },
            &idx_v2,
            &trust,
        )
        .unwrap_err();
    assert_eq!(refused.code(), "plugin_signer_changed");
    assert_eq!(
        read_lockfile_entry(&h.lockfile, "kettle").unwrap().digest,
        d1
    );

    // Accepting after approval replaces the Plugin and records the new signer.
    let accepted = h
        .update_kettle(
            UpdateOptions {
                approve: true,
                approve_signer_change: true,
                ..UpdateOptions::default()
            },
            &idx_v2,
            &trust,
        )
        .unwrap();
    assert!(accepted.applied);
    assert!(accepted.signer_changed);
    let locked = read_lockfile_entry(&h.lockfile, "kettle").unwrap();
    assert_eq!(locked.digest, d2);
    assert_eq!(locked.signer, Some(new_owner_signer().to_string()));
}

/// Importing a newer Plugin index that advertises a newer release and digest
/// never automatically updates an already-installed Plugin's bundle or
/// lockfile entry.
///
/// Covers: `story:7-11`, `story:7-12`
#[test]
fn index_refresh_never_auto_updates_an_installed_plugin() {
    let (att_signer, att_trust) = AttestationSigner::for_root(ATT_KEY_ID, ATT_SEED);
    let (idx_signer, idx_trust) =
        SignedSetSigner::for_root(IDX_KEY_ID, IDX_ISSUER, IDX_WORKFLOW, IDX_SEED);
    let mut reg = RegistryRoutes::new();
    let d1 = reg.publish("kettle", &v1_manifest(), &att_signer, original_signer());
    let d2 = reg.publish(
        "kettle",
        &v2_wider_manifest(),
        &att_signer,
        original_signer(),
    );
    let mut h = UpdateHarness::new(reg);

    // Install v1.0.0.
    let idx_v1 = index_entry(&h.server.authority(), &d1, original_signer(), 1);
    h.add_kettle(&idx_v1, &att_trust);

    // Refresh the Plugin index store with v2 advertising `d2`.
    let idx_v2 = index_entry(&h.server.authority(), &d2, original_signer(), 2);
    let bundle_v2 = idx_signer.sign(idx_v2).unwrap();
    let index_store = PluginIndexStore::new(h.env.home().join("plugin-index"));
    index_store.apply(bundle_v2, &idx_trust, h.now).unwrap();

    // Installed bundle and lockfile remain pinned to v1.0.0 (`d1`).
    assert_eq!(
        read_lockfile_entry(&h.lockfile, "kettle").unwrap().digest,
        d1
    );
    assert!(store(&h.env).join("kettle").join("1.0.0").exists());
    assert!(!store(&h.env).join("kettle").join("2.0.0").exists());
}
