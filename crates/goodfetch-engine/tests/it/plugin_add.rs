//! `plugin.add` (ADR 0033, issue 889): a Plugin installed from its OCI
//! reference and pinned in the Plugin lockfile, against a stand-in registry
//! on loopback over HTTPS.
#![expect(
    clippy::disallowed_methods,
    reason = "the tests write and read the lockfile outside any async worker"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use goodfetch_engine::CallError;
use goodfetch_engine::pinned_download::Digest;
use goodfetch_engine::plugin_add;
use goodfetch_engine::plugin_lockfile;
use goodfetch_engine::plugin_oci::TAR_GZIP_MEDIA_TYPE;
use goodfetch_engine::plugin_store::PluginStore;
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_protocol::plugin::add::PluginAdded;
use goodfetch_protocol::plugin::lockfile::{LOCKFILE_NAME, LockedPlugin, PluginLockfile};
use goodfetch_protocol::plugin::{NetworkLevel, PluginKindName};
use goodfetch_test_support::TestEnv;

use crate::downloads::{Received, StandIn};
use crate::plugin_install::{Artifact, bundle, gzip, store};

/// The Plugin `kettle`'s artifact, its bundle unpacked into the home of
/// `env`.
fn kettle(env: &TestEnv) -> Artifact {
    Artifact::of(gzip(&bundle(&env.home().join("ran"))), TAR_GZIP_MEDIA_TYPE)
}

/// A lockfile path in a project folder of `env` that does not exist yet.
fn lockfile(env: &TestEnv, project: &str) -> PathBuf {
    env.home().join(project).join(LOCKFILE_NAME)
}

/// Adds `artifact` from a stand-in registry that serves it, once for each
/// lockfile of `lockfiles` in turn, into the store of `env`; answers each
/// outcome with the requests the registry received for it.
fn add(
    env: &TestEnv,
    artifact: &Artifact,
    lockfiles: &[&Path],
) -> Vec<(Result<PluginAdded, CallError>, Vec<Received>)> {
    let store = PluginStore::new(store(env));
    let blocking = TaskOwner::root(BlockingPolicy::Inline).blocking_threads();
    goodfetch_test_support::runtime().block_on(async {
        let mut stand_in = StandIn::serve_with(artifact.answer(artifact.clone())).await;
        let reference = artifact.reference(&stand_in);
        let fetching = stand_in.fetching();
        let mut outcomes = Vec::new();
        for lockfile in lockfiles {
            let added = plugin_add::add(&reference, &fetching, &blocking, &store, lockfile).await;
            outcomes.push((added, stand_in.requests()));
        }
        outcomes
    })
}

/// The lockfile at `path`, read as the engine reads it.
fn pins(path: &Path) -> PluginLockfile {
    plugin_lockfile::read(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// `plugin add` installs the Plugin and pins its index's digest in a
/// lockfile it makes, its folder with it; adding it again answers the same
/// without a pull.
///
/// Covers: story:7-5
#[test]
fn a_plugin_added_is_installed_and_pinned_and_a_repeat_pulls_nothing() {
    let env = TestEnv::new();
    let artifact = kettle(&env);
    let lockfile = lockfile(&env, "project");

    let [(first, pulled), (again, repeated)]: [_; 2] =
        add(&env, &artifact, &[&lockfile, &lockfile])
            .try_into()
            .unwrap();

    let digest = Digest::of(&artifact.index).to_string();
    let added = first.unwrap();
    assert_eq!(
        added,
        PluginAdded {
            name: "kettle".to_owned(),
            version: "1.0.0".to_owned(),
            digest: digest.clone(),
            lockfile: lockfile.display().to_string(),
            kinds: BTreeSet::from([PluginKindName::EXTRACT]),
            network_level: NetworkLevel::None,
            env: BTreeMap::new(),
            files: vec![],
            processes: vec![],
            browsers: vec![],
            spend: BTreeMap::new(),
            permissions: vec![],
            signer: None,
            approval: None,
        }
    );
    assert_eq!(pulled.len(), 3);
    assert_eq!(
        pins(&lockfile).locked("kettle"),
        Some(&LockedPlugin {
            name: "kettle".to_owned(),
            version: "1.0.0".to_owned(),
            digest,
            signer: None,
            approvals: None,
        })
    );
    assert_eq!(again.unwrap(), added);
    assert_eq!(repeated, []);
}

/// A lockfile that pins the Plugin to another digest refuses the add with
/// `plugin_digest_mismatch` before anything is pulled, and the lockfile
/// and the store stay as they were.
///
/// Covers: story:7-81, error:plugin_digest_mismatch, format:plugin-lockfile
#[test]
fn a_lockfile_pinning_another_digest_refuses_the_add_before_any_pull() {
    let env = TestEnv::new();
    let artifact = kettle(&env);
    let lockfile = lockfile(&env, "project");
    let other = Digest::of(b"another index").to_string();
    let mut pinned = PluginLockfile::empty();
    pinned
        .lock(LockedPlugin {
            name: "kettle".to_owned(),
            version: "0.9.0".to_owned(),
            digest: other.clone(),
            signer: None,
            approvals: None,
        })
        .unwrap();
    let text = plugin_lockfile::text(&pinned);
    std::fs::create_dir_all(lockfile.parent().unwrap()).unwrap();
    std::fs::write(&lockfile, &text).unwrap();

    let [(refused, requests)]: [_; 1] = add(&env, &artifact, &[&lockfile]).try_into().unwrap();

    let refused = refused.unwrap_err();
    assert_eq!(refused.code(), "plugin_digest_mismatch");
    let details = refused.details().unwrap();
    assert_eq!(details["locked"], other.as_str());
    assert_eq!(
        details["found"],
        Digest::of(&artifact.index).to_string().as_str()
    );
    assert_eq!(requests, []);
    assert_eq!(std::fs::read_to_string(&lockfile).unwrap(), text);
    assert!(!store(&env).exists());
}

/// A Plugin the store holds that another lockfile does not pin is refused
/// with `plugin_installed`, without a pull, and that lockfile is not
/// written.
///
/// Covers: story:7-5, error:plugin_installed
#[test]
fn a_plugin_installed_that_the_lockfile_does_not_pin_is_refused() {
    let env = TestEnv::new();
    let artifact = kettle(&env);
    let (first, second) = (lockfile(&env, "first"), lockfile(&env, "second"));

    let [(added, _), (refused, requests)]: [_; 2] =
        add(&env, &artifact, &[&first, &second]).try_into().unwrap();

    added.unwrap();
    assert_eq!(refused.unwrap_err().code(), "plugin_installed");
    assert_eq!(requests, []);
    assert!(!second.exists());
}

/// A Plugin bundle that cannot be unpacked (not a valid tar archive) is
/// refused whole with `plugin_artifact_refused`, leaving the store and
/// lockfile untouched.
///
/// Covers: story:7-5, error:plugin_artifact_refused
#[test]
fn a_malformed_plugin_bundle_is_refused_with_plugin_artifact_refused() {
    let env = TestEnv::new();
    let artifact = Artifact::of(gzip(b"not a tar archive"), TAR_GZIP_MEDIA_TYPE);
    let lockfile = lockfile(&env, "project");

    let [(refused, _requests)]: [_; 1] = add(&env, &artifact, &[&lockfile]).try_into().unwrap();

    assert_eq!(refused.unwrap_err().code(), "plugin_artifact_refused");
    assert!(!lockfile.exists());
    assert!(!store(&env).exists());
}

/// When another project updated the shared Plugin store to a different digest
/// (or left an un-digested bundle), repeating `plugin add` with a stale
/// project pin refuses with `plugin_digest_mismatch` before pulling or
/// offering permissions, naming both the locked and installed digests.
///
/// Covers: story:7-5, story:7-81, error:plugin_digest_mismatch
#[test]
fn a_stale_project_pin_beside_another_installed_build_returns_digest_mismatch() {
    let env = TestEnv::new();
    let artifact_v1 = kettle(&env);
    let digest_v1 = Digest::of(&artifact_v1.index).to_string();
    let digest_v2 = Digest::of(b"second build installed by another project").to_string();
    let lockfile = lockfile(&env, "project-a");

    // Project A installs and pins v1.
    let [(first, pulled)]: [_; 1] = add(&env, &artifact_v1, &[&lockfile]).try_into().unwrap();
    first.unwrap();
    assert_eq!(pulled.len(), 3);
    assert!(!env.home().join("ran").exists());

    // Another project replaces the installed build in the shared Plugin store with v2.
    std::fs::write(store(&env).join("kettle").join("1.0.0.digest"), &digest_v2).unwrap();

    // Project A repeats its pinned add after restart: must refuse with
    // `plugin_digest_mismatch` and zero pulls instead of pretending v2 is v1.
    let [(refused, requests)]: [_; 1] = add(&env, &artifact_v1, &[&lockfile]).try_into().unwrap();
    let refused = refused.unwrap_err();
    assert_eq!(refused.code(), "plugin_digest_mismatch");
    let details = refused.details().unwrap();
    assert_eq!(details["locked"], digest_v1.as_str());
    assert_eq!(details["found"], digest_v2.as_str());
    assert_eq!(requests, []);

    // An installed bundle with no recorded digest cannot satisfy a pin either.
    std::fs::remove_file(store(&env).join("kettle").join("1.0.0.digest")).unwrap();
    let [(missing_digest, requests_missing)]: [_; 1] =
        add(&env, &artifact_v1, &[&lockfile]).try_into().unwrap();
    let missing_digest = missing_digest.unwrap_err();
    assert_eq!(missing_digest.code(), "plugin_digest_mismatch");
    assert_eq!(
        missing_digest.details().unwrap()["locked"],
        digest_v1.as_str()
    );
    assert_eq!(missing_digest.details().unwrap()["found"], "unknown");
    assert_eq!(requests_missing, []);
}

/// Repeating an exact attested add after restart (even with no cached index)
/// pulls nothing and reports the actual installed verified signer recorded
/// beside the bundle; conflicting signer evidence between the lockfile and
/// installed bundle is refused.
///
/// Covers: story:7-5, story:7-7
#[test]
fn repeat_add_returns_installed_signer_after_restart_and_refuses_signer_conflict() {
    use goodfetch_engine::browser_cache::{BrowserCache, CacheLocation};
    use goodfetch_engine::plugin_add::ProvenancePolicy;
    use goodfetch_engine::plugin_provenance::AttestationTrustRoot;
    use goodfetch_engine::plugin_runtime::RuntimeCatalog;
    use goodfetch_protocol::plugin::index::SignerIdentity;

    let env = TestEnv::new();
    let artifact = kettle(&env);
    let digest = Digest::of(&artifact.index).to_string();
    let lockfile = lockfile(&env, "project");

    let [(first, pulled)]: [_; 1] = add(&env, &artifact, &[&lockfile]).try_into().unwrap();
    first.unwrap();
    assert_eq!(pulled.len(), 3);

    let installed_signer = SignerIdentity {
        issuer: "https://token.actions.githubusercontent.com".to_owned(),
        workflow: "https://github.com/vendor/kettle/.github/workflows/release.yml@refs/tags/v1.0.0"
            .to_owned(),
        repository: "github.com/vendor/kettle".to_owned(),
    };
    let plugin_store = PluginStore::new(store(&env));
    let held = plugin_store.installed("kettle").unwrap();
    plugin_store
        .record_signer(&held.bundle, &installed_signer)
        .unwrap();

    // Update lockfile to record the matching verified signer.
    let mut locked = pins(&lockfile);
    locked.replace(LockedPlugin {
        name: "kettle".to_owned(),
        version: "1.0.0".to_owned(),
        digest: digest.clone(),
        signer: Some(installed_signer.to_string()),
        approvals: None,
    });
    std::fs::write(&lockfile, plugin_lockfile::text(&locked)).unwrap();

    // Restart: new TaskOwner, no cached Plugin index (`index: None`).
    let blocking = TaskOwner::root(BlockingPolicy::Inline).blocking_threads();
    let cache = BrowserCache::new(&CacheLocation::new(env.home(), None), blocking.clone());
    let catalog = RuntimeCatalog::built_in();
    let trust = AttestationTrustRoot::bundled();
    let provenance = ProvenancePolicy {
        index: None,
        settings: None,
        trust: &trust,
    };

    let (repeated, requests) = goodfetch_test_support::runtime().block_on(async {
        let mut stand_in = StandIn::serve_with(artifact.answer(artifact.clone())).await;
        let reference = artifact.reference(&stand_in).to_string();
        let fetching = stand_in.fetching();
        let now = fetching.now();
        let outcome = plugin_add::add_checked(
            &reference,
            &provenance,
            &fetching,
            &blocking,
            &plugin_store,
            &lockfile,
            &cache,
            &catalog,
            now,
        )
        .await;
        (outcome, stand_in.requests())
    });
    let repeated = repeated.unwrap();
    assert_eq!(requests, []);
    assert_eq!(repeated.digest, digest);
    assert_eq!(repeated.signer, Some(installed_signer.clone()));

    // Now corrupt the lockfile's recorded signer to a different identity:
    // conflicting signer evidence must be refused before offering rights.
    let other_signer = SignerIdentity {
        issuer: "https://token.actions.githubusercontent.com".to_owned(),
        workflow: "https://github.com/other/kettle/.github/workflows/release.yml@refs/tags/v1.0.0"
            .to_owned(),
        repository: "github.com/other/kettle".to_owned(),
    };
    locked.replace(LockedPlugin {
        name: "kettle".to_owned(),
        version: "1.0.0".to_owned(),
        digest,
        signer: Some(other_signer.to_string()),
        approvals: None,
    });
    std::fs::write(&lockfile, plugin_lockfile::text(&locked)).unwrap();

    let (conflicted, conflict_requests) = goodfetch_test_support::runtime().block_on(async {
        let mut stand_in = StandIn::serve_with(artifact.answer(artifact.clone())).await;
        let reference = artifact.reference(&stand_in).to_string();
        let fetching = stand_in.fetching();
        let now = fetching.now();
        let outcome = plugin_add::add_checked(
            &reference,
            &provenance,
            &fetching,
            &blocking,
            &plugin_store,
            &lockfile,
            &cache,
            &catalog,
            now,
        )
        .await;
        (outcome, stand_in.requests())
    });
    assert_eq!(conflicted.unwrap_err().code(), "plugin_attestation_invalid");
    assert_eq!(conflict_requests, []);
}
