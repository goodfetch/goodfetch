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
use goodfetch_engine::transport::{self, Network};
use goodfetch_protocol::home::{AUDIT_LOG, RUN_TRACE_PROVENANCE};
use goodfetch_recording_gate::RecordingGate;
use goodfetch_test_support::{Canaries, Output, ProvingGround, SecretKind, TestEnv, browser_cache};
use rusqlite::Connection;
use serde_json::{Map, Value, json};

use crate::handler_page::{
    RealRpcClient, dependencies, proving_ground_settings, real_collie_engine,
};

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

/// Covers: story:5-63, setting:saved_identity.max_unused_age, operation:session.save_identity, operation:identity.list, operation:identity.delete, error:saved_identity_mismatch, error:saved_identity_not_found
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
                mode_err["error"]["data"]["code"], "saved_identity_mismatch",
                "{mode_err}"
            );
            assert_eq!(
                mode_err["error"]["data"]["field"], "access_mode",
                "{mode_err}"
            );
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
                proxy_err["error"]["data"]["code"], "saved_identity_mismatch",
                "{proxy_err}"
            );
            assert_eq!(proxy_err["error"]["data"]["field"], "proxy", "{proxy_err}");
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

fn audit_entries(home: &Path) -> Vec<Value> {
    let conn = Connection::open(home.join(AUDIT_LOG)).unwrap();
    let mut stmt = conn.prepare("SELECT entry FROM entries").unwrap();
    stmt.query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|raw| serde_json::from_str(&raw.unwrap()).unwrap())
        .collect()
}

/// Covers: story:8-52, story:8-53, story:8-54, story:8-57, error:saved_identity_mismatch
#[test]
fn stealth_saved_identity_regenerates_profile_records_lent_and_hides_seed() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 1042).expect("the Proving ground starts");
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let mut canaries = Canaries::new(env.seed());
    let login_canary = canaries.plant(SecretKind::SessionCookie).value().to_owned();
    let nav_url = proving_ground.url("2.navigation.test", "/");
    let base_settings = proving_ground_settings(&proving_ground, Map::new());

    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: the runtime starts");

    let engine = real_collie_engine(RecordingGate::new());
    rt.block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = RealRpcClient::connect(&dialer, "rust").await;

            // Run 1: open a stealth Session, observe its generated Identity
            // profile, lend the page (`Runtime` enabled), and save the Saved
            // identity while lent.
            let mut stealth_settings = base_settings.clone();
            stealth_settings.insert(
                "browser".to_owned(),
                json!({ "access_mode": "stealth", "headless": true }),
            );
            stealth_settings.insert(
                "stealth".to_owned(),
                json!({ "fingerprint_method": "basic", "allow_runtime": true }),
            );
            client
                .call(
                    "run.start",
                    &json!({ "run_id": "stealth-save-1", "settings": stealth_settings }),
                )
                .await;
            let s1 = client
                .call(
                    "run.new_session",
                    &json!({
                        "run_id": "stealth-save-1",
                        "source": {
                            "kind": "cookie_header",
                            "header": format!("stealth_sid={login_canary}"),
                            "domain": "2.navigation.test",
                        }
                    }),
                )
                .await;
            let s1_id = s1["session_id"].as_str().unwrap().to_owned();
            let p1 = client
                .call("session.new_page", &json!({ "session_id": s1_id }))
                .await;
            let p1_id = p1["page_id"].as_str().unwrap().to_owned();
            client
                .call("page.goto", &json!({ "page_id": p1_id, "url": nav_url }))
                .await;
            let fp1 = client
                .call(
                    "page.evaluate",
                    &json!({
                        "page_id": p1_id,
                        "function": "() => ({ ua: navigator.userAgent, platform: navigator.platform, cores: navigator.hardwareConcurrency, w: screen.width, h: screen.height })"
                    }),
                )
                .await;
            let fp1_val = fp1["value"].clone();

            // Lend the page so Runtime may be enabled, then save while lent.
            let lent = client
                .call("page.lend", &json!({ "page_id": p1_id }))
                .await;
            let endpoint_id = lent["cdp_endpoint_id"].as_str().unwrap().to_owned();
            let saved = client
                .call(
                    "session.save_identity",
                    &json!({ "session_id": s1_id, "name": "stealth-lent" }),
                )
                .await;
            assert_eq!(saved["name"], "stealth-lent");
            client
                .call(
                    "cdp_endpoint.close",
                    &json!({ "cdp_endpoint_id": endpoint_id }),
                )
                .await;
            let report1 = client
                .call("run.finish", &json!({ "run_id": "stealth-save-1" }))
                .await;
            assert!(!report1.to_string().contains("identity_seed"));

            // Store uses encrypted `sealed_binding` (no plaintext seed or proxy columns).
            let store_path = goodfetch_engine::home::Home::new(env.home().to_path_buf())
                .saved_identities(
                    &goodfetch_protocol::connection::ProductVersion::parse("0.0.0").unwrap(),
                );
            let conn = Connection::open(&store_path).unwrap();
            let mut stmt = conn.prepare("PRAGMA table_info(saved_identities)").unwrap();
            let cols: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(1))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            assert!(
                cols.iter().any(|c| c == "sealed_binding"),
                "expected encrypted sealed_binding column: {cols:?}"
            );
            assert!(
                !cols.iter().any(|c| c == "identity_seed" || c == "proxy_binding"),
                "seed and proxy_binding must not live in plaintext columns: {cols:?}"
            );
            let sealed_len: i64 = conn
                .query_row(
                    "SELECT length(sealed_binding) FROM saved_identities WHERE name = 'stealth-lent'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(sealed_len > 25, "sealed_binding must hold AEAD ciphertext");
            drop(stmt);
            drop(conn);

            // Canary oracle: zero plaintext cookie leaks anywhere under Goodfetch home.
            let leaks = canaries.leaks(&[Output::Path(env.home())]).unwrap();
            assert!(leaks.is_empty(), "Saved identity leaked on disk: {leaks:?}");

            // identity.list shows access_mode: stealth and was_lent: true.
            let listed = client.call("identity.list", &json!({})).await;
            let items = listed["identities"].as_array().unwrap();
            assert_eq!(items.len(), 1);
            assert_eq!(items[0]["name"], "stealth-lent");
            assert_eq!(items[0]["access_mode"], "stealth");
            assert_eq!(items[0]["was_lent"], true);

            // Run 2: reuse Saved identity under matching stealth Access mode.
            let mut reuse_settings = base_settings.clone();
            reuse_settings.insert(
                "browser".to_owned(),
                json!({ "access_mode": "stealth", "headless": true }),
            );
            reuse_settings.insert(
                "stealth".to_owned(),
                json!({ "fingerprint_method": "basic" }),
            );
            reuse_settings.insert(
                "session".to_owned(),
                json!({ "source": { "kind": "saved_identity", "name": "stealth-lent" } }),
            );
            client
                .call(
                    "run.start",
                    &json!({ "run_id": "stealth-reuse-2", "settings": reuse_settings }),
                )
                .await;
            let s2 = client
                .call("run.new_session", &json!({ "run_id": "stealth-reuse-2" }))
                .await;
            let s2_id = s2["session_id"].as_str().unwrap().to_owned();
            let p2 = client
                .call("session.new_page", &json!({ "session_id": s2_id }))
                .await;
            let p2_id = p2["page_id"].as_str().unwrap().to_owned();
            client
                .call("page.goto", &json!({ "page_id": p2_id, "url": nav_url }))
                .await;
            let fp2 = client
                .call(
                    "page.evaluate",
                    &json!({
                        "page_id": p2_id,
                        "function": "() => ({ ua: navigator.userAgent, platform: navigator.platform, cores: navigator.hardwareConcurrency, w: screen.width, h: screen.height })"
                    }),
                )
                .await;
            assert_eq!(
                fp2["value"], fp1_val,
                "reused Saved identity must regenerate the exact same Identity profile"
            );
            let cookies = client
                .call("session.cookies", &json!({ "session_id": s2_id }))
                .await;
            assert!(
                cookies["cookies"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|c| c["name"] == "stealth_sid" && c["value"] == login_canary),
                "expected stealth_sid cookie restored: {cookies}"
            );

            // Re-saving without lending again preserves was_lent: true.
            client
                .call(
                    "session.save_identity",
                    &json!({ "session_id": s2_id, "name": "stealth-lent-resaved" }),
                )
                .await;
            let report2 = client
                .call("run.finish", &json!({ "run_id": "stealth-reuse-2" }))
                .await;
            assert!(!report2.to_string().contains("identity_seed"));

            let listed2 = client.call("identity.list", &json!({})).await;
            let resaved = listed2["identities"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["name"] == "stealth-lent-resaved")
                .expect("resaved identity present");
            assert_eq!(resaved["was_lent"], true);

            // Run 2's Provenance log records `saved_identity_reused` with `was_lent: true`
            // and `runtime_previously_enabled: true`, and never mentions `identity_seed`.
            let prov_path = goodfetch_engine::home::Home::new(env.home().to_path_buf())
                .runs(
                    &goodfetch_protocol::connection::ProductVersion::parse("0.0.0").unwrap(),
                )
                .join("stealth-reuse-2")
                .join(RUN_TRACE_PROVENANCE);
            let prov_raw = std::fs::read_to_string(&prov_path).unwrap_or_default();
            assert!(!prov_raw.contains("identity_seed"));
            let prov_entries: Vec<Value> = prov_raw
                .lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect();
            assert!(
                prov_entries.iter().any(|entry| {
                    entry["action"] == "saved_identity_reused"
                        && entry["name"] == "stealth-lent"
                        && entry["was_lent"] == true
                        && entry["runtime_previously_enabled"] == true
                }),
                "expected saved_identity_reused provenance with was_lent=true in {prov_entries:?}"
            );

            // Audit log records `was_lent: true` on `saved_identity_reused` and no seed.
            let entries = audit_entries(env.home());
            assert!(
                entries.iter().any(|entry| {
                    entry["kind"] == "saved_identity_reused"
                        && entry["details"]["name"] == "stealth-lent"
                        && entry["details"]["was_lent"] == true
                }),
                "expected saved_identity_reused audit with was_lent=true: {entries:?}"
            );
            assert!(
                !entries
                    .iter()
                    .any(|entry| entry.to_string().contains("identity_seed")),
                "identity_seed must never appear in Audit log"
            );

            // Run 3: Access mode mismatch (`standard` vs saved `stealth`) ->
            // `saved_identity_mismatch` (`ProgramError`, not retryable) naming
            // what it was saved with and what was asked.
            client
                .call(
                    "run.start",
                    &json!({
                        "run_id": "stealth-mismatch-3",
                        "settings": {
                            "browser": { "access_mode": "standard" },
                            "session": { "source": { "kind": "saved_identity", "name": "stealth-lent" } }
                        }
                    }),
                )
                .await;
            let mismatch = client
                .ask("run.new_session", &json!({ "run_id": "stealth-mismatch-3" }))
                .await;
            assert_eq!(
                mismatch["error"]["data"]["code"], "saved_identity_mismatch",
                "{mismatch}"
            );
            assert_eq!(
                mismatch["error"]["code"], -32001,
                "saved_identity_mismatch must be ProgramError (-32001): {mismatch}"
            );
            assert_eq!(mismatch["error"]["data"]["retryable"], false, "{mismatch}");
            assert_eq!(
                mismatch["error"]["data"]["field"], "access_mode",
                "{mismatch}"
            );
            assert_eq!(mismatch["error"]["data"]["expected"], "stealth", "{mismatch}");
            assert_eq!(mismatch["error"]["data"]["actual"], "standard", "{mismatch}");
            client
                .call("run.finish", &json!({ "run_id": "stealth-mismatch-3" }))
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
}
