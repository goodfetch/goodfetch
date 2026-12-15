//! `plugin test` integration tests through Collie's executable and Browser
//! cache (ADRs 0033, 0043, 0057, 0087 and 0094; ticket #212):
//! - Collie's `plugin test` refuses Sink (`sink`) and Fetch backend
//!   (`fetch_backend`) Plugins with `not_in_product`, details naming Collie and
//!   its version, `fix` naming Foxhound and its install command, exit code 10;
//! - Under `egress.offline` with no Proving ground copy, `plugin test` fails
//!   with `artifact_unavailable_offline`, `retryable: false`;
//! - A Proving ground supplied through `GOODFETCH_BROWSERS_PATH` is used
//!   without any download (verified under `egress.offline = true`);
//! - Against a local pinned HTTPS mirror:
//!   - first use downloads the Proving ground binary and seed, verifies both
//!     digests and runs locally;
//!   - wrong digest on either binary or seed is refused with
//!     `artifact_download_failed` (`digest_mismatch`);
//!   - pre-fetching with `browser install` (`BrowserCache::install`) means
//!     `plugin test` makes zero requests to the mirror;
//! - Each Product's executable embeds zstd-compressed suites of only the
//!   contracts its Product carries (`PluginSuites::COLLIE`).
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests set up local manifests, prepared caches and mirrors outside async workers"
)]

use std::collections::BTreeMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;

use goodfetch_collie::executable::PluginSuites;
use goodfetch_engine::browser_cache::{
    BrowserCache, CacheError, CacheLocation, PROVING_GROUND, PROVING_GROUND_SEED, PinnedArtifact,
    Pins, content_digest,
};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::dns::HostMapping;
use goodfetch_engine::pinned_download::{Digest, Fetching};
use goodfetch_engine::plugin_shim::host_platform;
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_engine::tls::Trust;
use goodfetch_protocol::browser_cache::{
    ArtifactId, ArtifactKind, DownloadFailure, InstallOutcome, PinnedBy,
};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::result_document::{LoadedDocument, Outcome, read as read_result_document};
use goodfetch_test_support::{
    BROWSERS_PATH_VARIABLE, TestEnv, Tool, assert_cli_snapshot, cli, engine_script,
    lay_out_proving_ground_entry, real_time_runtime, tools,
};
use rstest::rstest;
use serde_json::{Value, json};

use crate::COLLIE;
use crate::clean_up_rules::stand_in::StandIn;

const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

fn write_local_manifest(dir: &Path, name: &str, kind: &str, entrypoint: &str) {
    let manifest = json!({
        "manifest_version": "0.1",
        "name": name,
        "version": "1.0.0",
        "kinds": [kind],
        "protocol": { "min": "0.1", "max": "0.1" },
        "entrypoint": entrypoint,
        "network_level": "none",
    });
    fs::write(dir.join("goodfetch-plugin.json"), manifest.to_string()).unwrap();
}

/// Collie's `plugin test` refuses a Sink or Fetch backend Plugin with
/// `not_in_product`, naming Collie and its version in details and Foxhound and
/// its install command in `fix`, with exit code 10 (ADRs 0069, 0087 and 0094).
///
/// Covers: `story:2-51`, `command:plugin.test`, `error:not_in_product`, `exit:not_in_product`
#[rstest]
#[case::sink("sink")]
#[case::fetch_backend("fetch_backend")]
fn collie_plugin_test_refuses_foxhound_plugin_kinds_with_not_in_product(#[case] kind: &str) {
    let env = TestEnv::new();
    let bundle = env.folder().join(format!("plugin-{kind}"));
    fs::create_dir_all(&bundle).unwrap();
    write_local_manifest(&bundle, &format!("demo-{kind}"), kind, "plugin");

    let output = cli(&env, COLLIE)
        .args(["plugin", "test", bundle.to_str().unwrap(), "--json"])
        .run()
        .unwrap();
    let printed: Value = serde_json::from_str(&output.stdout).unwrap_or(Value::Null);
    let error = &printed["error"];

    assert_eq!(output.exit, Some(10), "{output}");
    assert_eq!(error["code"], json!("not_in_product"), "{printed}");
    assert_eq!(error["retryable"], json!(false), "{printed}");
    assert_eq!(error["product"], json!("collie"), "{printed}");
    assert_eq!(
        error["product_version"],
        json!(env!("CARGO_PKG_VERSION")),
        "{printed}"
    );
    assert_eq!(error["needs"], json!("foxhound"), "{printed}");
    assert_eq!(error["requested"], json!(kind), "{printed}");
    let fix = error["fix"].as_str().unwrap_or_default();
    let install = error["install"].as_str().unwrap_or_default();
    assert!(
        fix.contains("Foxhound") && !install.is_empty() && fix.contains(install),
        "fix must name Foxhound and its install command: fix={fix:?}, install={install:?}"
    );
}

/// Under `egress.offline` with no Proving ground copy in the cache, `plugin
/// test` fails with `artifact_unavailable_offline`, which is not retryable
/// (ADRs 0043 and 0115).
///
/// Covers: `story:2-77`, `command:plugin.test`, `error:artifact_unavailable_offline`
#[test]
fn plugin_test_offline_without_proving_ground_fails_with_artifact_unavailable_offline() {
    let env = TestEnv::new();
    env.user_configuration("egress.offline = true\n");
    let bundle = env.folder().join("local-plugin");
    fs::create_dir_all(&bundle).unwrap();
    write_local_manifest(&bundle, "offline-store", "sample_store", "plugin");

    let output = cli(&env, COLLIE)
        .args(["plugin", "test", bundle.to_str().unwrap(), "--json"])
        .run()
        .unwrap();
    let printed: Value = serde_json::from_str(&output.stdout).unwrap_or(Value::Null);
    let error = &printed["error"];

    assert_ne!(output.exit, Some(0), "{output}");
    assert_eq!(
        error["code"],
        json!("artifact_unavailable_offline"),
        "{printed}"
    );
    assert_eq!(error["retryable"], json!(false), "{printed}");
    assert_eq!(
        error["artifact"]["kind"],
        json!("proving_ground"),
        "{printed}"
    );
    assert_eq!(
        error["artifact"]["name"],
        json!(PROVING_GROUND),
        "{printed}"
    );
}

fn prepared_cache(env: &TestEnv) -> std::path::PathBuf {
    env.user_configuration("egress.offline = true\n");
    let cache = env.folder().join("prepared-cache");
    let pg_binary = tools()
        .unwrap()
        .path(Tool::ProvingGround)
        .unwrap()
        .to_owned();
    lay_out_proving_ground_entry(&cache, &pg_binary, env!("CARGO_PKG_VERSION"), 212);
    cache
}

/// A Plugin's own error and a successful `hello` the harness rejects both
/// carry the group that sets the exit code.
///
/// Covers: `story:2-51`, `command:plugin.test`
#[rstest]
#[case::unsupported_version(
    json!({ "result": {
        "protocol_version": "9.0", "name": "new-store", "version": "1.0.0",
        "kinds": [{ "kind": "sample_store", "capabilities": [] }]
    } }),
    "plugin_protocol_unsupported", "unavailable", 8,
)]
#[case::plugin_refused(
    json!({ "error": {
        "code": -32006, "message": "no shared protocol version",
        "data": { "code": "plugin_protocol_unsupported", "retryable": false }
    } }),
    "plugin_protocol_unsupported", "unavailable", 8,
)]
#[case::new_plugin_code(
    json!({ "error": {
        "code": -32001, "message": "invalid hello",
        "data": {
            "code": "future_failure", "retryable": true,
            "message": "shadow", "group": "internal", "operation": "run.finish",
            "fix": "check the manifest", "cause": { "message": "missing version" }
        }
    } }),
    "future_failure", "program", 3,
)]
#[case::invalid_hello(
    json!({ "error": { "code": -32602, "message": "invalid hello" } }),
    "invalid_params", "program", 3,
)]
#[case::unknown_class_without_a_name(
    json!({ "error": { "code": -32099, "message": "unknown failure" } }),
    "internal", "internal", 1,
)]
fn plugin_hello_failure_prints_the_group_it_exits_by(
    #[case] reply: Value,
    #[case] code: &str,
    #[case] group: &str,
    #[case] exit: i32,
) {
    let env = TestEnv::new();
    let cache = prepared_cache(&env);
    let bundle = env.folder().join("refusing-plugin");
    fs::create_dir_all(&bundle).unwrap();
    // The Scripted engine can return an error to hello over stdio. The
    // Scripted Plugin always wraps its hello in a successful result.
    let engine = tools()
        .unwrap()
        .path(Tool::ScriptedEngine)
        .unwrap()
        .to_owned();
    fs::copy(engine, bundle.join("store")).unwrap();
    write_local_manifest(&bundle, "new-store", "sample_store", "store");
    let path = engine_script("daemon/cli-hello-refused.json");
    let mut script: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    script["steps"][0]["expect"]["params"] = json!({
        "protocol": goodfetch_protocol::plugin::PLUGIN_PROTOCOL,
        "product": "collie", "run_id": "conformance", "network_level": "none"
    });
    script["steps"][1]["reply"] = reply.clone();
    fs::write(bundle.join("script.json"), script.to_string()).unwrap();

    let checked = cli(&env, COLLIE)
        .args([
            "plugin",
            "test",
            bundle.to_str().unwrap(),
            "--json",
            "--",
            "--script",
            "script.json",
            "--mode",
            "stdio",
        ])
        .env(BROWSERS_PATH_VARIABLE, &cache)
        .json("CommandFailed")
        .unwrap();

    let error = &checked.documents[0]["error"];
    assert_eq!(error["code"], code);
    assert_eq!(error["group"], group);
    assert!(error.get("operation").is_none());
    if let Some(response) = reply.get("error") {
        assert_eq!(error["message"], response["message"]);
        assert_eq!(
            error["retryable"],
            response["data"]["retryable"].as_bool().unwrap_or(false)
        );
        assert_eq!(error.get("fix"), response.pointer("/data/fix"));
        assert_eq!(error.get("cause"), response.pointer("/data/cause"));
    }
    assert_eq!(checked.output.exit, Some(exit));
    let kind = if reply.get("error").is_some() {
        "error"
    } else {
        "result"
    };
    assert_cli_snapshot!(format!("plugin_hello_{kind}_{code}"), checked.output);
}

/// A Proving ground supplied through `GOODFETCH_BROWSERS_PATH` is used without
/// any download (verified with `egress.offline = true`), producing a valid
/// conformance document (ADRs 0033 and 0043).
///
/// Covers: `story:2-51`, `story:2-77`, `command:plugin.test`
#[test]
fn plugin_test_uses_proving_ground_from_goodfetch_browsers_path_without_download() {
    let env = TestEnv::new();
    let cache = prepared_cache(&env);

    let bundle = env.folder().join("scripted-bundle");
    fs::create_dir_all(&bundle).unwrap();
    let scripted = tools()
        .unwrap()
        .path(Tool::ScriptedPlugin)
        .unwrap()
        .to_owned();
    fs::copy(&scripted, bundle.join("store")).unwrap();
    write_local_manifest(&bundle, "good-store", "sample_store", "store");
    let script = json!({
        "hello": {
            "protocol_version": "0.1",
            "name": "good-store",
            "version": "1.0.0",
            "kinds": [{ "kind": "sample_store", "capabilities": ["put", "newer_params"] }],
            "network_level": "none",
        },
        "answers": {
            "sample_store.put": { "result": { "replaced": false } }
        }
    });
    fs::write(bundle.join("script.json"), script.to_string()).unwrap();

    let out_file = env.folder().join("conformance-out.json");
    let output = cli(&env, COLLIE)
        .args([
            "plugin",
            "test",
            bundle.to_str().unwrap(),
            "--out",
            out_file.to_str().unwrap(),
            "--json",
        ])
        .env(BROWSERS_PATH_VARIABLE, &cache)
        .run()
        .unwrap();

    assert_eq!(output.exit, Some(0), "{output}");
    let LoadedDocument::Conformance(document) =
        read_result_document(output.stdout.as_bytes()).unwrap()
    else {
        panic!("expected conformance document: {}", output.stdout);
    };
    let capabilities: BTreeMap<&str, Outcome> = document
        .capabilities()
        .iter()
        .map(|cap| (cap.name(), cap.outcome()))
        .collect();
    assert_eq!(
        capabilities,
        BTreeMap::from([
            ("put", Outcome::Proved),
            ("replace", Outcome::Unproved),
            ("newer_params", Outcome::Proved),
        ])
    );
    assert!(out_file.is_file());
    let file_bytes = fs::read(&out_file).unwrap();
    assert!(matches!(
        read_result_document(&file_bytes).unwrap(),
        LoadedDocument::Conformance(_)
    ));
}

struct MirrorPins {
    binary: PinnedArtifact,
    seed: PinnedArtifact,
}

fn mirror_pins(
    host: &str,
    stand_in: &StandIn,
    binary_bytes: &[u8],
    seed_bytes: &[u8],
) -> (MirrorPins, Fetching) {
    let version = ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap();
    let platform = host_platform();
    let bin_name = if cfg!(windows) {
        "goodfetch-proving-ground.exe"
    } else {
        "goodfetch-proving-ground"
    };
    let bin_path = format!("/v{version}/{platform}/{bin_name}");
    let seed_path = format!("/v{version}/seed.txt");
    stand_in.serve(&bin_path, binary_bytes.to_vec());
    stand_in.serve(&seed_path, seed_bytes.to_vec());

    let bin_tmp = tempfile::tempdir().unwrap();
    fs::write(bin_tmp.path().join(bin_name), binary_bytes).unwrap();
    let bin_tree = content_digest(bin_tmp.path()).unwrap();

    let seed_tmp = tempfile::tempdir().unwrap();
    fs::write(seed_tmp.path().join("seed.txt"), seed_bytes).unwrap();
    let seed_tree = content_digest(seed_tmp.path()).unwrap();

    let pins = MirrorPins {
        binary: PinnedArtifact {
            id: ArtifactId {
                kind: ArtifactKind::ProvingGround,
                name: PROVING_GROUND.to_owned(),
                build: format!("{version}-{platform}"),
            },
            platform: None,
            url: format!("https://{}{bin_path}", stand_in.origin(host)),
            archive_digest: Some(Digest::of(binary_bytes)),
            digest: bin_tree,
            application_settings: BTreeMap::new(),
        },
        seed: PinnedArtifact {
            id: ArtifactId {
                kind: ArtifactKind::ProvingGround,
                name: PROVING_GROUND_SEED.to_owned(),
                build: version.to_string(),
            },
            platform: None,
            url: format!("https://{}{seed_path}", stand_in.origin(host)),
            archive_digest: Some(Digest::of(seed_bytes)),
            digest: seed_tree,
            application_settings: BTreeMap::new(),
        },
    };

    let ca_dir = tempfile::tempdir().unwrap();
    let ca_file = ca_dir.path().join("ca.pem");
    stand_in.write_authority(&ca_file);
    let ca_pem = fs::read(&ca_file).unwrap();
    let ca_certs: Vec<_> =
        <rustls::pki_types::CertificateDer<'static> as rustls::pki_types::pem::PemObject>::pem_slice_iter(
            &ca_pem,
        )
        .collect::<Result<Vec<_>, _>>()
        .unwrap();

    let fetching = Fetching {
        resolve: HostMapping::default().with(host, vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]),
        trust: Trust::default_roots()
            .with_trusted_cas(host, ca_certs)
            .unwrap(),
        ..Fetching::new(Clock::system())
    };
    (pins, fetching)
}

fn write_mirror_plugin_bundle(env: &TestEnv) -> std::path::PathBuf {
    let bundle = env.folder().join("mirror-plugin");
    fs::create_dir_all(&bundle).unwrap();
    let scripted = tools()
        .unwrap()
        .path(Tool::ScriptedPlugin)
        .unwrap()
        .to_owned();
    fs::copy(&scripted, bundle.join("store")).unwrap();
    write_local_manifest(&bundle, "mirror-store", "sample_store", "store");
    let script = json!({
        "hello": {
            "protocol_version": "0.1",
            "name": "mirror-store",
            "version": "1.0.0",
            "kinds": [{ "kind": "sample_store", "capabilities": ["put"] }],
            "network_level": "none",
        },
        "answers": {
            "sample_store.put": { "result": { "replaced": false } }
        }
    });
    fs::write(bundle.join("script.json"), script.to_string()).unwrap();
    bundle
}

fn assert_digest_mismatch(
    owner: &TaskOwner,
    artifact: &PinnedArtifact,
    pinned_by: &PinnedBy,
    fetching: &Fetching,
    expected_artifact: &str,
) {
    let env = TestEnv::new();
    let cache = BrowserCache::new(
        &CacheLocation::new(env.home(), None),
        owner.blocking_threads(),
    );
    let err = real_time_runtime()
        .block_on(cache.prepare(
            artifact,
            pinned_by,
            fetching,
            Clock::system().timestamp(),
            &mut |_| {},
        ))
        .err()
        .expect("wrong digest must fail");
    assert!(
        matches!(
            err,
            CacheError::DownloadFailed { ref details, .. }
                if details.failure == DownloadFailure::DigestMismatch
                    && details.artifact.name == expected_artifact
        ),
        "expected DigestMismatch for {expected_artifact}, got {err:?}"
    );
}

/// With an empty cache and a local pinned mirror, first use downloads both the
/// Proving ground binary and seed, verifies both digests, runs the embedded
/// suite locally via `plugin test`, and a second use (or one after `browser
/// install`) makes zero downloads; a wrong digest on either binary or seed is
/// refused with `artifact_download_failed` (`digest_mismatch`) (ADRs 0033,
/// 0043 and 0115).
///
/// Covers: `story:2-77`, `error:artifact_download_failed`
#[test]
fn first_use_downloads_proving_ground_binary_and_seed_and_refuses_wrong_digest() {
    let env = TestEnv::new();
    let host = "pg-mirror.goodfetch.test";
    let stand_in = StandIn::start(&[host]);
    let pg_bytes = fs::read(tools().unwrap().path(Tool::ProvingGround).unwrap()).unwrap();
    let seed_bytes = b"212\n";
    let (pins, fetching) = mirror_pins(host, &stand_in, &pg_bytes, seed_bytes);

    let version = ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap();
    let pinned_by = PinnedBy {
        product: Product::Collie,
        product_version: version,
    };
    let owner = TaskOwner::root(BlockingPolicy::Threads);
    let cache_root = env.folder().join("mirror-cache");
    let cache = BrowserCache::new(
        &CacheLocation::new(env.home(), Some(cache_root.clone())),
        owner.blocking_threads(),
    );
    let now = Clock::system().timestamp();

    // 1. First use with empty cache downloads both binary and seed, verifies digests,
    //    and `plugin test` runs offline against that downloaded cache.
    let bin_prepared = real_time_runtime()
        .block_on(cache.prepare(&pins.binary, &pinned_by, &fetching, now, &mut |_| {}))
        .unwrap();
    let seed_prepared = real_time_runtime()
        .block_on(cache.prepare(&pins.seed, &pinned_by, &fetching, now, &mut |_| {}))
        .unwrap();
    assert!(bin_prepared.downloaded);
    assert!(seed_prepared.downloaded);
    drop((bin_prepared, seed_prepared));

    env.user_configuration("egress.offline = true\n");
    let bundle = write_mirror_plugin_bundle(&env);
    let output = cli(&env, COLLIE)
        .args(["plugin", "test", bundle.to_str().unwrap(), "--json"])
        .env(BROWSERS_PATH_VARIABLE, &cache_root)
        .run()
        .unwrap();
    assert_eq!(output.exit, Some(0), "{output}");
    let LoadedDocument::Conformance(document) =
        read_result_document(output.stdout.as_bytes()).unwrap()
    else {
        panic!("expected conformance document: {}", output.stdout);
    };
    assert_eq!(document.header().proving_ground.seed, 212);
    assert_eq!(
        document
            .capabilities()
            .iter()
            .find(|c| c.name() == "put")
            .unwrap()
            .outcome(),
        Outcome::Proved
    );

    // 2. Second use uses the cached copy without downloading.
    let second_bin = real_time_runtime()
        .block_on(cache.prepare(&pins.binary, &pinned_by, &fetching, now, &mut |_| {}))
        .unwrap();
    let second_seed = real_time_runtime()
        .block_on(cache.prepare(&pins.seed, &pinned_by, &fetching, now, &mut |_| {}))
        .unwrap();
    assert!(!second_bin.downloaded);
    assert!(!second_seed.downloaded);
    drop((second_bin, second_seed));

    // 3. Pre-fetching via `BrowserCache::install` (what `browser install proving-ground` runs)
    //    downloads both artifacts into a fresh cache so subsequent prepare makes no download.
    let install_env = TestEnv::new();
    let install_cache = BrowserCache::new(
        &CacheLocation::new(install_env.home(), None),
        owner.blocking_threads(),
    );
    let install_pins = Pins {
        pinned_by: pinned_by.clone(),
        artifacts: vec![pins.binary.clone(), pins.seed.clone()],
    };
    let outcomes = real_time_runtime()
        .block_on(install_cache.install(&install_pins, None, &fetching, now, &mut |_| {}))
        .unwrap();
    assert_eq!(outcomes.len(), 2);
    assert!(
        outcomes
            .iter()
            .all(|(_, o)| *o == InstallOutcome::Installed)
    );
    let from_installed_bin = real_time_runtime()
        .block_on(install_cache.prepare(&pins.binary, &pinned_by, &fetching, now, &mut |_| {}))
        .unwrap();
    let from_installed_seed = real_time_runtime()
        .block_on(install_cache.prepare(&pins.seed, &pinned_by, &fetching, now, &mut |_| {}))
        .unwrap();
    assert!(!from_installed_bin.downloaded);
    assert!(!from_installed_seed.downloaded);
    drop((from_installed_bin, from_installed_seed));

    // 4 & 5. Wrong digest on binary or seed is refused with `artifact_download_failed`.
    let mut wrong_bin = pins.binary.clone();
    wrong_bin.archive_digest = Some(Digest::of(b"tampered-binary"));
    assert_digest_mismatch(&owner, &wrong_bin, &pinned_by, &fetching, PROVING_GROUND);

    let mut wrong_seed = pins.seed;
    wrong_seed.archive_digest = Some(Digest::of(b"tampered-seed"));
    assert_digest_mismatch(
        &owner,
        &wrong_seed,
        &pinned_by,
        &fetching,
        PROVING_GROUND_SEED,
    );
}

/// Embedded conformance suites in Collie's executable are stored compressed
/// with zstd, embed only Collie-product suites (no Foxhound-only suites), and
/// decompress to valid `PluginSuite`s (ADRs 0057 and 0087).
///
/// Covers: `story:2-78`
#[test]
fn collie_embeds_only_collie_suites_compressed_with_zstd() {
    let suites = PluginSuites::COLLIE.suites();
    assert!(!suites.is_empty(), "Collie must embed its Plugin suites");
    for embedded in suites {
        assert_eq!(
            embedded.product,
            Product::Collie,
            "Collie must never embed Foxhound-only suite `{}`",
            embedded.kind
        );
        assert!(
            embedded.zstd_cases.starts_with(&ZSTD_MAGIC),
            "suite `{}` must be stored compressed with zstd",
            embedded.kind
        );
        let loaded = PluginSuites::COLLIE
            .load(embedded.kind)
            .unwrap()
            .expect("embedded suite loads");
        assert_eq!(loaded.kind(), embedded.kind);
        assert_eq!(loaded.product(), Product::Collie);
    }
    assert!(
        PluginSuites::COLLIE.load("sink").unwrap().is_none(),
        "Collie must not embed the Sink suite"
    );
    assert!(
        PluginSuites::COLLIE
            .load("fetch_backend")
            .unwrap()
            .is_none(),
        "Collie must not embed the Fetch backend suite"
    );
}
