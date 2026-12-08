//! Saved identities (`session.save_identity`, `session.source: saved_identity`,
//! and `identity.*`, ADRs 0015, 0035, 0056 and 0092; ticket #736) against
//! pinned real Chrome for Testing on the local Proving ground:
//! - `session.save_identity` encrypts real Chromium cookies, `localStorage`,
//!   and identity metadata into `<home>/<major>/saved-identities.sqlite`
//!   (Unix mode 0600), leaving zero plaintext leaks on disk (canary oracle);
//! - reusing via `session.source: { kind: "saved_identity", name }` restores
//!   cookies and `localStorage` into real Chromium, records
//!   `saved_identity_reused` in the Audit log, and enforces Access mode and
//!   proxy consistency;
//! - unused identities expire after `saved_identity.max_unused_age` (30 days
//!   default), returning `saved_identity_not_found` and auditing
//!   `saved_identity_deleted` (`reason: "expired"`);
//! - `identity.list`, `identity.import`, `identity.delete`, `identity.export`
//!   (encrypted `age` bundle), and person-only `identity.export_storage_state`
//!   (`person_required` on SDK surfaces).
#![expect(
    clippy::disallowed_methods,
    reason = "real Chrome for Testing runs in real time against the local Proving ground (ADR 0060)"
)]
#![expect(
    clippy::unwrap_used,
    reason = "test code, where STYLE.md allows unwrap"
)]
#![expect(
    clippy::too_many_lines,
    reason = "each integration test drives one multi-step JSON-RPC scenario end to end"
)]
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use std::path::Path;
use std::time::{Duration, SystemTime};

use goodfetch_engine::clock::Clock;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::transport::{self, Network};
use goodfetch_page::Launcher;
use goodfetch_protocol::catalog::ErrorGroup;
use goodfetch_protocol::home::AUDIT_LOG;
use goodfetch_recording_gate::RecordingGate;
use goodfetch_test_support::{
    Canaries, CertifiedFakeCdp, CertifiedFakeCdpWs, Output, ProvingGround, SecretKind, TestEnv,
    browser_cache,
};
use rusqlite::Connection;
use serde_json::{Map, Value, json};

use crate::handler_page::{
    RealRpcClient, dependencies, proving_ground_settings, real_collie_engine,
};
use crate::session_counts::session::{dependencies as fake_dependencies, engine as fake_engine};

const FAKE_EXPORT_PASSPHRASE: &str = "gf-fake-export-passphrase-0001";

fn audit_kinds(home: &Path) -> Vec<String> {
    let conn = Connection::open(home.join(AUDIT_LOG)).unwrap();
    let mut stmt = conn.prepare("SELECT entry FROM entries").unwrap();
    stmt.query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|raw| {
            let doc: Value = serde_json::from_str(&raw.unwrap()).unwrap();
            doc["kind"].as_str().unwrap_or_default().to_owned()
        })
        .collect()
}

/// Covers: story:5-63, setting:saved_identity.max_unused_age, operation:session.save_identity, operation:identity.list, error:saved_identity_mismatch, error:saved_identity_not_found
#[test]
fn save_reuse_mismatches_and_expiry_work_with_encrypted_store() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 736).expect("the Proving ground starts");
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let mut canaries = Canaries::new(env.seed());
    let login_canary = canaries.plant(SecretKind::TypedPassword).value().to_owned();
    let nav_url = proving_ground.url("2.navigation.test", "/");
    let base_settings = proving_ground_settings(&proving_ground, Map::new());

    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: the runtime starts");

    // Phase 1: Real Chrome save, reuse, and mismatch checks on wall clock.
    let engine = real_collie_engine(RecordingGate::new());
    rt.block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = RealRpcClient::connect(&dialer, "rust").await;

            // Run 1: open Session, seed cookie via cookie_header, set localStorage on
            // real Chromium page, and call session.save_identity("portal").
            client
                .call(
                    "run.start",
                    &json!({ "run_id": "save-run-1", "settings": base_settings }),
                )
                .await;
            let s1 = client
                .call(
                    "run.new_session",
                    &json!({
                        "run_id": "save-run-1",
                        "source": {
                            "kind": "cookie_header",
                            "header": format!("acct_sid={login_canary}"),
                            "domain": "2.navigation.test",
                        }
                    }),
                )
                .await;
            let session_id = s1["session_id"].as_str().unwrap().to_owned();
            let p1 = client
                .call("session.new_page", &json!({ "session_id": session_id }))
                .await;
            let p1_id = p1["page_id"].as_str().unwrap().to_owned();
            client
                .call("page.goto", &json!({ "page_id": p1_id, "url": nav_url }))
                .await;
            client
                .call(
                    "page.evaluate",
                    &json!({
                        "page_id": p1_id,
                        "function": "() => { localStorage.setItem('acct_ls', 'restored-ok'); }"
                    }),
                )
                .await;

            let saved = client
                .call(
                    "session.save_identity",
                    &json!({ "session_id": session_id, "name": "portal" }),
                )
                .await;
            assert_eq!(saved["name"], "portal");
            client
                .call("run.finish", &json!({ "run_id": "save-run-1" }))
                .await;

            // Store file exists with 0600 permissions on Unix.
            let store_path = goodfetch_engine::home::Home::new(env.home().to_path_buf())
                .saved_identities(
                    &goodfetch_protocol::connection::ProductVersion::parse("0.0.0").unwrap(),
                );
            assert!(store_path.exists(), "expected {}", store_path.display());
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = std::fs::metadata(&store_path).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "saved-identities.sqlite must be 0600");
            }

            // Canary oracle: zero plaintext cookies anywhere under Goodfetch home.
            let leaks = canaries.leaks(&[Output::Path(env.home())]).unwrap();
            assert!(
                leaks.is_empty(),
                "Saved identity leaked plaintext on disk: {leaks:?}"
            );

            // identity.list shows metadata only.
            let listed = client.call("identity.list", &json!({})).await;
            let items = listed["identities"].as_array().unwrap();
            assert_eq!(items.len(), 1);
            assert_eq!(items[0]["name"], "portal");
            assert_eq!(items[0]["access_mode"], "standard");
            assert_eq!(items[0]["was_lent"], false);
            assert!(
                items[0]["domains"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|d| d.as_str().is_some_and(|s| s.ends_with("navigation.test"))),
                "expected navigation.test domain in {listed}"
            );
            assert!(!listed.to_string().contains(&login_canary));

            // Run 2: reuse Saved identity under matching Access mode -> restores cookie & localStorage in real Chrome.
            let mut reuse_settings = base_settings.clone();
            reuse_settings.insert(
                "session".to_owned(),
                json!({ "source": { "kind": "saved_identity", "name": "portal" } }),
            );
            client
                .call(
                    "run.start",
                    &json!({ "run_id": "reuse-run-2", "settings": reuse_settings }),
                )
                .await;
            let s2 = client
                .call("run.new_session", &json!({ "run_id": "reuse-run-2" }))
                .await;
            let s2_id = s2["session_id"].as_str().unwrap().to_owned();
            let cookies = client
                .call("session.cookies", &json!({ "session_id": s2_id }))
                .await;
            assert!(
                cookies["cookies"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|c| c["name"] == "acct_sid" && c["value"] == login_canary),
                "expected acct_sid cookie restored in real Chromium: {cookies}"
            );
            let p2 = client
                .call("session.new_page", &json!({ "session_id": s2_id }))
                .await;
            let p2_id = p2["page_id"].as_str().unwrap().to_owned();
            client
                .call("page.goto", &json!({ "page_id": p2_id, "url": nav_url }))
                .await;
            let ls = client
                .call(
                    "page.evaluate",
                    &json!({
                        "page_id": p2_id,
                        "function": "() => localStorage.getItem('acct_ls')"
                    }),
                )
                .await;
            assert_eq!(ls["value"], json!("restored-ok"), "{ls}");
            client
                .call("run.finish", &json!({ "run_id": "reuse-run-2" }))
                .await;

            // Run 3: Access mode mismatch (`stealth` vs saved `standard`) -> saved_identity_mismatch.
            client
                .call(
                    "run.start",
                    &json!({
                        "run_id": "mismatch-mode-run",
                        "settings": {
                            "browser": { "access_mode": "stealth" },
                            "session": { "source": { "kind": "saved_identity", "name": "portal" } }
                        }
                    }),
                )
                .await;
            let mode_err = client
                .ask("run.new_session", &json!({ "run_id": "mismatch-mode-run" }))
                .await;
            assert_eq!(
                mode_err["error"]["code"],
                ErrorGroup::Program.json_rpc_class(),
                "{mode_err}"
            );
            assert_eq!(
                mode_err["error"]["data"]["code"], "saved_identity_mismatch",
                "{mode_err}"
            );
            assert_eq!(mode_err["error"]["data"]["retryable"], false, "{mode_err}");
            assert_eq!(
                mode_err["error"]["data"]["field"], "access_mode",
                "{mode_err}"
            );
            assert_eq!(
                mode_err["error"]["data"]["expected"], "standard",
                "{mode_err}"
            );
            assert_eq!(mode_err["error"]["data"]["actual"], "stealth", "{mode_err}");
            client
                .call("run.finish", &json!({ "run_id": "mismatch-mode-run" }))
                .await;

            // Run 4: proxy mismatch (direct saved vs configured proxy) -> saved_identity_mismatch.
            client
                .call(
                    "run.start",
                    &json!({
                        "run_id": "mismatch-proxy-run",
                        "settings": {
                            "proxy": { "server": "http://127.0.0.1:18080" },
                            "session": { "source": { "kind": "saved_identity", "name": "portal" } }
                        }
                    }),
                )
                .await;
            let proxy_err = client
                .ask(
                    "run.new_session",
                    &json!({ "run_id": "mismatch-proxy-run" }),
                )
                .await;
            assert_eq!(
                proxy_err["error"]["code"],
                ErrorGroup::Program.json_rpc_class(),
                "{proxy_err}"
            );
            assert_eq!(
                proxy_err["error"]["data"]["code"], "saved_identity_mismatch",
                "{proxy_err}"
            );
            assert_eq!(
                proxy_err["error"]["data"]["retryable"], false,
                "{proxy_err}"
            );
            assert_eq!(proxy_err["error"]["data"]["field"], "proxy", "{proxy_err}");
            assert_eq!(
                proxy_err["error"]["data"]["expected"], "direct",
                "{proxy_err}"
            );
            client
                .call("run.finish", &json!({ "run_id": "mismatch-proxy-run" }))
                .await;

            client.close().await;
        };
        let deps = dependencies(env.home(), &cache, Clock::system());
        let (ended, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            driver
        );
        ended.unwrap();
    });

    // Phase 2: 31 days later on the same home -> identity expires before any browser launches.
    let engine_future = real_collie_engine(RecordingGate::new());
    rt.block_on(async {
        let future_clock = Clock::paused(SystemTime::now() + Duration::from_hours(31 * 24));
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = RealRpcClient::connect(&dialer, "rust").await;
            let after_expiry = client.call("identity.list", &json!({})).await;
            assert_eq!(after_expiry["identities"].as_array().unwrap().len(), 0);

            client
                .call(
                    "run.start",
                    &json!({
                        "run_id": "expired-run",
                        "settings": { "session": { "source": { "kind": "saved_identity", "name": "portal" } } }
                    }),
                )
                .await;
            let not_found = client
                .ask("run.new_session", &json!({ "run_id": "expired-run" }))
                .await;
            assert_eq!(
                not_found["error"]["data"]["code"], "saved_identity_not_found",
                "{not_found}"
            );
            client
                .call("run.finish", &json!({ "run_id": "expired-run" }))
                .await;

            let kinds = audit_kinds(env.home());
            assert!(
                kinds.iter().any(|k| k == "saved_identity_saved"),
                "{kinds:?}"
            );
            assert!(
                kinds.iter().any(|k| k == "saved_identity_reused"),
                "{kinds:?}"
            );
            assert!(
                kinds.iter().any(|k| k == "saved_identity_deleted"),
                "{kinds:?}"
            );

            client.close().await;
        };
        let deps = dependencies(env.home(), &cache, future_clock);
        let (ended, ()) = tokio::join!(
            engine_future.run_attached(Network::InMemory(network), deps),
            driver
        );
        ended.unwrap();
    });
}

/// Covers: story:5-63, operation:identity.import, operation:identity.export, operation:identity.export_storage_state, error:person_required
#[test]
fn identity_import_export_and_person_only_storage_state() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let mut canaries = Canaries::new(env.seed());
    let cookie_canary = canaries.plant(SecretKind::TypedPassword).value().to_owned();
    let export_dir = tempfile::tempdir().unwrap();
    let engine = real_collie_engine(RecordingGate::new());

    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: the runtime starts");
    rt.block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            // SDK surface: import + export encrypted bundle succeed; export_storage_state is refused!
            let mut sdk = RealRpcClient::connect(&dialer, "sdk_typescript").await;
            let imported = sdk
                .call(
                    "identity.import",
                    &json!({
                        "name": "shop",
                        "source": {
                            "kind": "cookie_header",
                            "header": format!("session_tok={cookie_canary}"),
                            "domain": "shop.test",
                        }
                    }),
                )
                .await;
            assert_eq!(imported["name"], "shop");

            // Encrypted bundle export succeeds on SDK surface.
            let exported = sdk
                .call(
                    "identity.export",
                    &json!({ "name": "shop", "passphrase": "env:EXPORT_PASS" }),
                )
                .await;
            let bundle_text = exported["bundle"].as_str().unwrap().to_owned();
            assert!(bundle_text.contains("BEGIN AGE ENCRYPTED FILE"));
            assert!(!bundle_text.contains(&cookie_canary));
            assert_eq!(exported["cookie_count"], 1);

            // Re-import from the encrypted bundle file under a new name.
            let bundle_path = export_dir.path().join("shop.age");
            std::fs::write(&bundle_path, &bundle_text).unwrap();
            let reimported = sdk
                .call(
                    "identity.import",
                    &json!({
                        "name": "shop-copy",
                        "source": {
                            "kind": "state_file",
                            "path": bundle_path.to_str().unwrap(),
                            "key": "env:EXPORT_PASS",
                        }
                    }),
                )
                .await;
            assert_eq!(reimported["name"], "shop-copy");

            // Clear-text storageState export is refused on SDK surface with person_required.
            let refused = sdk
                .ask("identity.export_storage_state", &json!({ "name": "shop" }))
                .await;
            assert_eq!(
                refused["error"]["data"]["code"], "person_required",
                "{refused}"
            );
            sdk.close().await;
        };
        let mut deps = dependencies(env.home(), &cache, Clock::system());
        deps.environment
            .insert("EXPORT_PASS".into(), FAKE_EXPORT_PASSPHRASE.into());
        let (ended, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            driver
        );
        ended.unwrap();

        // Second engine on the same home over CLI surface (PersonOnly) may call
        // identity.export_storage_state and reads what the first engine persisted.
        let engine2 = real_collie_engine(RecordingGate::new());
        let (network2, dialer2) = transport::in_memory();
        let driver2 = async {
            let mut cli = RealRpcClient::connect(&dialer2, "cli").await;
            let clear = cli
                .call(
                    "identity.export_storage_state",
                    &json!({ "name": "shop-copy" }),
                )
                .await;
            let state: Value =
                serde_json::from_str(clear["storage_state"].as_str().unwrap()).unwrap();
            assert_eq!(state["cookies"][0]["name"], "session_tok");
            assert_eq!(state["cookies"][0]["value"], cookie_canary);

            let deleted = cli
                .call("identity.delete", &json!({ "name": "shop" }))
                .await;
            assert_eq!(deleted["deleted"], true);

            let kinds = audit_kinds(env.home());
            assert!(
                kinds.iter().any(|k| k == "saved_identity_exported"),
                "{kinds:?}"
            );
            assert!(
                kinds.iter().any(|k| k == "saved_identity_deleted"),
                "{kinds:?}"
            );

            cli.close().await;
        };
        let deps2 = dependencies(env.home(), &cache, Clock::system());
        let (ended2, ()) = tokio::join!(
            engine2.run_attached(Network::InMemory(network2), deps2),
            driver2
        );
        ended2.unwrap();
    });
}

fn emulation_snapshot(fake: &CertifiedFakeCdpWs) -> (Value, Value, Value) {
    let cmds = fake.received();
    let ua = cmds
        .iter()
        .find(|c| c.method == "Emulation.setUserAgentOverride")
        .expect("Emulation.setUserAgentOverride sent")
        .params
        .clone();
    let metrics = cmds
        .iter()
        .find(|c| c.method == "Emulation.setDeviceMetricsOverride")
        .expect("Emulation.setDeviceMetricsOverride sent")
        .params
        .clone();
    let cores = cmds
        .iter()
        .find(|c| c.method == "Emulation.setHardwareConcurrencyOverride")
        .expect("Emulation.setHardwareConcurrencyOverride sent")
        .params
        .clone();
    (ua, metrics, cores)
}

fn run_dir(home: &Path, run_id: &str) -> std::path::PathBuf {
    goodfetch_engine::home::Home::new(home.to_path_buf())
        .runs(&goodfetch_protocol::connection::ProductVersion::parse("0.0.0").unwrap())
        .join(run_id)
}

fn read_run_identity_seed(home: &Path, run_id: &str) -> u64 {
    let run_db = run_dir(home, run_id).join("run.sqlite");
    let conn = Connection::open(run_db).unwrap();
    let seed_i64: i64 = conn
        .query_row(
            "SELECT identity_seed FROM page_sessions ORDER BY position LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    u64::from_le_bytes(seed_i64.to_le_bytes())
}

fn read_provenance(home: &Path, run_id: &str) -> Vec<Value> {
    let path = run_dir(home, run_id).join("trace").join("provenance.jsonl");
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn audit_entries(home: &Path) -> Vec<Value> {
    let conn = Connection::open(home.join(AUDIT_LOG)).unwrap();
    let mut stmt = conn.prepare("SELECT entry FROM entries").unwrap();
    stmt.query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|raw| serde_json::from_str(&raw.unwrap()).unwrap())
        .collect()
}

/// Saving a `stealth` Session keeps its Identity profile seed (and narrowing)
/// encrypted on disk: reusing on the same browser major regenerates the exact
/// same Identity profile; reusing after the browser moves to a new major
/// refreshes ONLY the version fields (`userAgent`, client hints brands and
/// full version) while keeping screen, platform, hardwareConcurrency and
/// non-version hints unchanged; contradicting Access mode is refused with
/// `saved_identity_mismatch` (`ProgramError`, not retryable); and the seed
/// never appears in `saved-identities.sqlite`, Run reports, Provenance, or the
/// Audit log.
///
/// Covers: story:8-52, story:8-53, story:8-54, error:saved_identity_mismatch
#[test]
fn stealth_saved_identity_regenerates_profile_refreshes_new_major_and_hides_seed() {
    let env = TestEnv::new();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: runtime starts");

    // Run 1: open stealth (basic, headless: true) Session on Chrome/145.0.7632.10
    // with `stealth.identity.brand: ["edge"]`, open a page, and save identity.
    let fake_145_a =
        CertifiedFakeCdpWs::start(CertifiedFakeCdp::new().with_product("Chrome/145.0.7632.10"))
            .unwrap();
    let report_1 = rt.block_on(async {
        let eng = fake_engine(
            Metrics::none(),
            Launcher::cdp_endpoint(fake_145_a.url(), None),
        );
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = RealRpcClient::connect(&dialer, "rust").await;
            client
                .call(
                    "run.start",
                    &json!({
                        "run_id": "stealth-save-145",
                        "settings": {
                            "browser": { "access_mode": "stealth", "headless": false },
                            "stealth": {
                                "fingerprint_method": "basic",
                                "human_input": false,
                                "identity": { "brand": ["edge"] }
                            }
                        }
                    }),
                )
                .await;
            let s1 = client
                .call("run.new_session", &json!({ "run_id": "stealth-save-145" }))
                .await;
            let s1_id = s1["session_id"].as_str().unwrap().to_owned();
            let _ = client
                .call("session.new_page", &json!({ "session_id": s1_id }))
                .await;
            let saved = client
                .call(
                    "session.save_identity",
                    &json!({ "session_id": s1_id, "name": "stealth-portal" }),
                )
                .await;
            assert_eq!(saved["name"], "stealth-portal");
            let report = client
                .call("run.finish", &json!({ "run_id": "stealth-save-145" }))
                .await;
            client.close().await;
            report
        };
        let (ended, report) = tokio::join!(
            eng.run_attached(Network::InMemory(network), fake_dependencies(env.home())),
            driver
        );
        ended.unwrap();
        report
    });
    let (ua_145_a, metrics_145_a, cores_145_a) = emulation_snapshot(&fake_145_a);
    fake_145_a.shutdown();
    assert!(
        ua_145_a["userAgent"]
            .as_str()
            .is_some_and(|ua| ua.contains("Chrome/145.0.0.0") && ua.contains("Edg/145.0.0.0")),
        "expected Edge/145 UA on Run 1: {ua_145_a}"
    );

    // Run 2: reuse on the same major (145) WITHOUT repeating `stealth.identity.brand` ->
    // regenerates the EXACT same Identity profile!
    let fake_145_b =
        CertifiedFakeCdpWs::start(CertifiedFakeCdp::new().with_product("Chrome/145.0.7632.10"))
            .unwrap();
    let report_2 = rt.block_on(async {
        let eng = fake_engine(Metrics::none(), Launcher::cdp_endpoint(fake_145_b.url(), None));
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = RealRpcClient::connect(&dialer, "rust").await;
            client
                .call(
                    "run.start",
                    &json!({
                        "run_id": "stealth-reuse-145",
                        "settings": {
                            "browser": { "access_mode": "stealth", "headless": false },
                            "stealth": { "fingerprint_method": "basic", "human_input": false },
                            "session": { "source": { "kind": "saved_identity", "name": "stealth-portal" } }
                        }
                    }),
                )
                .await;
            let s2 = client
                .call("run.new_session", &json!({ "run_id": "stealth-reuse-145" }))
                .await;
            let s2_id = s2["session_id"].as_str().unwrap().to_owned();
            let _ = client
                .call("session.new_page", &json!({ "session_id": s2_id }))
                .await;
            let report = client
                .call("run.finish", &json!({ "run_id": "stealth-reuse-145" }))
                .await;
            client.close().await;
            report
        };
        let (ended, report) = tokio::join!(
            eng.run_attached(Network::InMemory(network), fake_dependencies(env.home())),
            driver
        );
        ended.unwrap();
        report
    });
    let (ua_145_b, metrics_145_b, cores_145_b) = emulation_snapshot(&fake_145_b);
    fake_145_b.shutdown();
    assert_eq!(
        ua_145_b, ua_145_a,
        "same major must regenerate exact UA & hints"
    );
    assert_eq!(
        metrics_145_b, metrics_145_a,
        "same major must regenerate exact screen"
    );
    assert_eq!(
        cores_145_b, cores_145_a,
        "same major must regenerate exact cores"
    );

    // Run 3: browser moves to a new major (156) -> ONLY version fields refresh;
    // every other Identity profile value stays fixed. Also verify contradicting
    // `standard` Access mode is refused with `saved_identity_mismatch` (`ProgramError`).
    let fake_156 =
        CertifiedFakeCdpWs::start(CertifiedFakeCdp::new().with_product("Chrome/156.0.8078.4"))
            .unwrap();
    let report_3 = rt.block_on(async {
        let eng = fake_engine(Metrics::none(), Launcher::cdp_endpoint(fake_156.url(), None));
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = RealRpcClient::connect(&dialer, "rust").await;
            client
                .call(
                    "run.start",
                    &json!({
                        "run_id": "stealth-reuse-156",
                        "settings": {
                            "browser": { "access_mode": "stealth", "headless": false },
                            "stealth": { "fingerprint_method": "basic", "human_input": false },
                            "session": { "source": { "kind": "saved_identity", "name": "stealth-portal" } }
                        }
                    }),
                )
                .await;
            let s3 = client
                .call("run.new_session", &json!({ "run_id": "stealth-reuse-156" }))
                .await;
            let s3_id = s3["session_id"].as_str().unwrap().to_owned();
            let _ = client
                .call("session.new_page", &json!({ "session_id": s3_id }))
                .await;
            let report = client
                .call("run.finish", &json!({ "run_id": "stealth-reuse-156" }))
                .await;

            // Contradicting Access mode (`standard` vs saved `stealth`) -> ProgramError.
            client
                .call(
                    "run.start",
                    &json!({
                        "run_id": "stealth-mismatch-standard",
                        "settings": {
                            "browser": { "access_mode": "standard" },
                            "session": { "source": { "kind": "saved_identity", "name": "stealth-portal" } }
                        }
                    }),
                )
                .await;
            let mismatch = client
                .ask(
                    "run.new_session",
                    &json!({ "run_id": "stealth-mismatch-standard" }),
                )
                .await;
            assert_eq!(
                mismatch["error"]["code"],
                ErrorGroup::Program.json_rpc_class(),
                "{mismatch}"
            );
            assert_eq!(
                mismatch["error"]["data"]["code"], "saved_identity_mismatch",
                "{mismatch}"
            );
            assert_eq!(mismatch["error"]["data"]["retryable"], false, "{mismatch}");
            assert_eq!(
                mismatch["error"]["data"]["field"], "access_mode",
                "{mismatch}"
            );
            assert_eq!(
                mismatch["error"]["data"]["expected"], "stealth",
                "{mismatch}"
            );
            assert_eq!(
                mismatch["error"]["data"]["actual"], "standard",
                "{mismatch}"
            );
            let _ = client
                .call(
                    "run.finish",
                    &json!({ "run_id": "stealth-mismatch-standard" }),
                )
                .await;

            client.close().await;
            report
        };
        let (ended, report) = tokio::join!(
            eng.run_attached(Network::InMemory(network), fake_dependencies(env.home())),
            driver
        );
        ended.unwrap();
        report
    });
    let (ua_156, metrics_156, cores_156) = emulation_snapshot(&fake_156);
    fake_156.shutdown();

    // Version fields updated to 156:
    let ua_156_str = ua_156["userAgent"].as_str().unwrap();
    assert!(
        ua_156_str.contains("Chrome/156.0.0.0") && ua_156_str.contains("Edg/156.0.0.0"),
        "expected refreshed major 156 UA: {ua_156}"
    );
    assert!(!ua_156_str.contains("145.0.0.0"));
    assert_eq!(
        ua_156["userAgentMetadata"]["fullVersion"], "156.0.8078.4",
        "{ua_156}"
    );
    assert_ne!(
        ua_156["userAgentMetadata"]["brands"],
        ua_145_a["userAgentMetadata"]["brands"]
    );
    assert_ne!(
        ua_156["userAgentMetadata"]["fullVersionList"],
        ua_145_a["userAgentMetadata"]["fullVersionList"]
    );
    // Every other value stayed identical:
    assert_eq!(ua_156["platform"], ua_145_a["platform"]);
    assert_eq!(ua_156["acceptLanguage"], ua_145_a["acceptLanguage"]);
    for key in [
        "mobile",
        "platform",
        "platformVersion",
        "architecture",
        "bitness",
        "model",
    ] {
        assert_eq!(
            ua_156["userAgentMetadata"][key], ua_145_a["userAgentMetadata"][key],
            "non-version client hint `{key}` must stay unchanged"
        );
    }
    assert_eq!(metrics_156, metrics_145_a, "screen must stay unchanged");
    assert_eq!(
        cores_156, cores_145_a,
        "hardwareConcurrency must stay unchanged"
    );

    // Secret canary: the Saved identity's seed must NOT appear in
    // saved-identities.sqlite (LE/BE/dec/hex), Run reports, Provenance, or Audit log.
    let seed = read_run_identity_seed(env.home(), "stealth-save-145");
    assert_eq!(
        read_run_identity_seed(env.home(), "stealth-reuse-145"),
        seed,
        "reused Session must keep the exact saved seed"
    );
    assert_eq!(
        read_run_identity_seed(env.home(), "stealth-reuse-156"),
        seed,
        "new-major reused Session must keep the exact saved seed"
    );
    let seed_dec = seed.to_string();
    let seed_hex = format!("{seed:x}");
    let little_endian_seed = seed.to_le_bytes();
    let big_endian_seed = seed.to_be_bytes();

    let store_path = goodfetch_engine::home::Home::new(env.home().to_path_buf())
        .saved_identities(&goodfetch_protocol::connection::ProductVersion::parse("0.0.0").unwrap());
    let store_bytes = std::fs::read(&store_path).unwrap();
    for (label, needle) in [
        ("seed_le", little_endian_seed.as_slice()),
        ("seed_be", big_endian_seed.as_slice()),
        ("seed_dec", seed_dec.as_bytes()),
        ("seed_hex", seed_hex.as_bytes()),
    ] {
        assert!(
            !store_bytes.windows(needle.len()).any(|w| w == needle),
            "{label} leaked in plaintext into {}",
            store_path.display()
        );
    }
    for (label, text) in [
        ("report_1", report_1.to_string()),
        ("report_2", report_2.to_string()),
        ("report_3", report_3.to_string()),
        (
            "audit",
            serde_json::to_string(&audit_entries(env.home())).unwrap(),
        ),
        (
            "provenance_1",
            serde_json::to_string(&read_provenance(env.home(), "stealth-save-145")).unwrap(),
        ),
        (
            "provenance_2",
            serde_json::to_string(&read_provenance(env.home(), "stealth-reuse-145")).unwrap(),
        ),
        (
            "provenance_3",
            serde_json::to_string(&read_provenance(env.home(), "stealth-reuse-156")).unwrap(),
        ),
    ] {
        assert!(
            !text.contains(&seed_dec) && !text.contains(&seed_hex),
            "identity seed leaked into {label}: {text}"
        );
    }
}

/// Saving a Session while a library is attached to it as a Lent page records
/// `was_lent: true` in its Saved identity; the next run reads `was_lent: true`
/// into its Audit log and Run trace Provenance and preserves `was_lent: true`
/// if re-saved without another lend (ADR 0089).
///
/// Covers: story:8-57, operation:page.lend, operation:session.save_identity, operation:identity.list
#[test]
fn lent_page_saved_identity_records_and_propagates_was_lent_to_next_run() {
    let env = TestEnv::new();
    let fake = CertifiedFakeCdpWs::start_factory(|_| (CertifiedFakeCdp::new(), None)).unwrap();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: runtime starts");

    rt.block_on(async {
        let eng = fake_engine(Metrics::none(), Launcher::cdp_endpoint(fake.url(), None));
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = RealRpcClient::connect(&dialer, "rust").await;

            // Run 1: open Session + page, lend the page, and save while attached!
            client
                .call(
                    "run.start",
                    &json!({
                        "run_id": "lent-save-1",
                        "settings": { "browser": { "headless": false } }
                    }),
                )
                .await;
            let s1 = client
                .call(
                    "run.new_session",
                    &json!({ "run_id": "lent-save-1" }),
                )
                .await;
            let s1_id = s1["session_id"].as_str().unwrap().to_owned();
            let p1 = client
                .call("session.new_page", &json!({ "session_id": s1_id }))
                .await;
            let p1_id = p1["page_id"].as_str().unwrap().to_owned();
            let lent = client
                .call("page.lend", &json!({ "page_id": p1_id }))
                .await;
            assert!(lent["url"].is_string(), "{lent}");

            // Save while the Lent page endpoint is active (Session in Lent state).
            let saved = client
                .call(
                    "session.save_identity",
                    &json!({ "session_id": s1_id, "name": "lent-portal" }),
                )
                .await;
            assert_eq!(saved["name"], "lent-portal");
            let listed = client.call("identity.list", &json!({})).await;
            assert_eq!(listed["identities"][0]["name"], "lent-portal");
            assert_eq!(listed["identities"][0]["was_lent"], true, "{listed}");
            let _ = client
                .call("run.finish", &json!({ "run_id": "lent-save-1" }))
                .await;

            // Run 2: reuse the Saved identity -> next run reads `was_lent: true`
            // and preserves it on re-save without lending again.
            client
                .call(
                    "run.start",
                    &json!({
                        "run_id": "lent-reuse-2",
                        "settings": {
                            "browser": { "headless": false },
                            "session": { "source": { "kind": "saved_identity", "name": "lent-portal" } }
                        }
                    }),
                )
                .await;
            let s2 = client
                .call("run.new_session", &json!({ "run_id": "lent-reuse-2" }))
                .await;
            let s2_id = s2["session_id"].as_str().unwrap().to_owned();
            let _ = client
                .call(
                    "session.save_identity",
                    &json!({ "session_id": s2_id, "name": "lent-portal" }),
                )
                .await;
            let listed_after_resave = client.call("identity.list", &json!({})).await;
            assert_eq!(
                listed_after_resave["identities"][0]["was_lent"], true,
                "re-saving a previously lent identity must preserve was_lent: {listed_after_resave}"
            );
            let _ = client
                .call("run.finish", &json!({ "run_id": "lent-reuse-2" }))
                .await;

            client.close().await;
        };
        let (ended, ()) = tokio::join!(
            eng.run_attached(Network::InMemory(network), fake_dependencies(env.home())),
            driver
        );
        ended.unwrap();
    });
    fake.shutdown();

    // Run 2's Provenance and Audit log both recorded `was_lent: true` on reuse!
    let prov = read_provenance(env.home(), "lent-reuse-2");
    assert!(
        prov.iter().any(|entry| {
            entry["action"] == "saved_identity_reused"
                && entry["name"] == "lent-portal"
                && entry["was_lent"] == true
        }),
        "expected Run 2 Provenance to record saved_identity_reused with was_lent=true: {prov:?}"
    );
    let audits = audit_entries(env.home());
    assert!(
        audits.iter().any(|entry| {
            entry["kind"] == "saved_identity_reused"
                && entry["details"]["name"] == "lent-portal"
                && entry["details"]["was_lent"] == true
        }),
        "expected Audit log to record saved_identity_reused with was_lent=true: {audits:?}"
    );
}
