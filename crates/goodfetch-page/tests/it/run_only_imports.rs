//! Run-only Session imports (`state_file` and `cookie_header`, ADR 0056;
//! ticket #735) against pinned real Chrome for Testing on the local Proving
//! ground:
//! - Playwright 1.64 `storageState` carries cookies, `localStorage`,
//!   `indexedDB`, and `opfs` into a real Chromium Session;
//! - Netscape `cookies.txt`, CDP `Network.Cookie` array, and an `age`-sealed
//!   `session-export` bundle are each auto-detected and imported (with
//!   `session_imported` audited for the bundle);
//! - imported state is sealed in `page_sessions.state`, absent in clear on
//!   disk (verified by the canary oracle over Goodfetch home);
//! - `cookie_header` seeds cookies for its one listed domain only.
#![expect(
    clippy::disallowed_methods,
    reason = "real Chrome for Testing runs in real time against the local Proving ground (ADR 0060)"
)]
#![expect(
    clippy::too_many_lines,
    reason = "each integration test drives one multi-step JSON-RPC scenario end to end"
)]

use goodfetch_engine::clock::Clock;
use goodfetch_engine::session_bundle::{self, To};
use goodfetch_engine::transport::{self, Network};
use goodfetch_protocol::catalog::ProtocolVersion;
use goodfetch_protocol::home::AUDIT_LOG;
use goodfetch_protocol::session_export::{
    ExportedCookie, ExportedOrigin, SameSite, SessionExport, SessionValue, StorageItem,
};
use goodfetch_recording_gate::RecordingGate;
use goodfetch_test_support::{Canaries, Output, ProvingGround, SecretKind, TestEnv, browser_cache};
use rusqlite::Connection;
use secrecy::SecretString;
use serde_json::{Map, json};

use crate::handler_page::{
    RealRpcClient, dependencies, proving_ground_settings, real_collie_engine,
};

const RUN: &str = "run-only-imports";

/// Covers: story:5-64
#[test]
fn state_file_imports_all_four_formats_and_seals_in_run_state() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 735).expect("the Proving ground starts");
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let mut canaries = Canaries::new(env.seed());
    let storage_canary = canaries.plant(SecretKind::TypedPassword).value().to_owned();
    let txt_canary = canaries.plant(SecretKind::TypedPassword).value().to_owned();
    let cdp_canary = canaries.plant(SecretKind::TypedPassword).value().to_owned();
    let bundle_canary = canaries.plant(SecretKind::TypedPassword).value().to_owned();
    let passphrase = "gf-fake-bundle-passphrase-0001";

    let sources = tempfile::tempdir().unwrap();
    let shop_url = proving_ground.url("1.access.test", "/");
    let shop_origin = shop_url.trim_end_matches('/').to_owned();
    let bundle_url = proving_ground.url("consent.test", "/");
    let bundle_origin = bundle_url.trim_end_matches('/').to_owned();

    // 1. Playwright 1.64 storageState (cookies + localStorage + indexedDB + opfs).
    let storage_path = sources.path().join("state.json");
    std::fs::write(
        &storage_path,
        serde_json::to_vec(&json!({
            "cookies": [{
                "name": "pw_sid",
                "value": storage_canary,
                "domain": "1.access.test",
                "path": "/",
                "httpOnly": true,
                "secure": false,
                "sameSite": "Lax",
            }],
            "origins": [{
                "origin": shop_origin,
                "localStorage": [{ "name": "tok", "value": storage_canary }],
                "indexedDB": [{ "name": "auth_db", "version": 1, "stores": [] }],
                "opfs": [{ "path": "auth.bin", "contentBase64": "AQID" }],
            }],
        }))
        .unwrap(),
    )
    .unwrap();

    // 2. Netscape cookies.txt.
    let txt_path = sources.path().join("cookies.txt");
    std::fs::write(
        &txt_path,
        format!(
            "# Netscape HTTP Cookie File\n#HttpOnly_2.navigation.test\tFALSE\t/\tFALSE\t0\ttxt_sid\t{txt_canary}\n"
        ),
    )
    .unwrap();

    // 3. CDP Network.Cookie array.
    let cdp_path = sources.path().join("cdp.json");
    std::fs::write(
        &cdp_path,
        serde_json::to_vec(&json!([{
            "name": "cdp_sid",
            "value": cdp_canary,
            "domain": "clean-up.test",
            "path": "/",
            "httpOnly": false,
            "secure": false,
        }]))
        .unwrap(),
    )
    .unwrap();

    // 4. age-encrypted session-export bundle.
    let bundle_path = sources.path().join("session.age");
    let export = SessionExport {
        format_version: ProtocolVersion { major: 0, minor: 1 },
        cookies: vec![ExportedCookie {
            name: "bundle_sid".to_owned(),
            value: SessionValue::new(bundle_canary.clone()),
            domain: "consent.test".to_owned(),
            path: "/".to_owned(),
            expires: None,
            http_only: true,
            secure: false,
            same_site: Some(SameSite::Lax),
        }],
        origins: vec![ExportedOrigin {
            origin: bundle_origin,
            local_storage: vec![StorageItem {
                name: "k".to_owned(),
                value: SessionValue::new("v"),
            }],
            session_storage: Vec::new(),
        }],
        identity: None,
    };
    let sealed = session_bundle::seal(
        &export,
        &To::Passphrase {
            passphrase: SecretString::from(passphrase.to_owned()),
            work_factor: 10,
        },
    );
    std::fs::write(&bundle_path, sealed).unwrap();

    let engine = real_collie_engine(RecordingGate::new());
    let settings = proving_ground_settings(&proving_ground, Map::new());

    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: the runtime starts");
    rt.block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = RealRpcClient::connect(&dialer, "rust").await;
            client
                .call("run.start", &json!({ "run_id": RUN, "settings": settings }))
                .await;

            // Open 4 real-Chromium Sessions, one per format (all auto-detected).
            let mut session_ids = Vec::new();
            for source in [
                json!({ "kind": "state_file", "path": storage_path }),
                json!({ "kind": "state_file", "path": txt_path }),
                json!({ "kind": "state_file", "path": cdp_path }),
                json!({
                    "kind": "state_file",
                    "path": bundle_path,
                    "key": "env:BUNDLE_KEY",
                }),
            ] {
                let s = client
                    .call(
                        "run.new_session",
                        &json!({ "run_id": RUN, "source": source }),
                    )
                    .await;
                session_ids.push(s["session_id"].as_str().unwrap().to_owned());
            }

            // Verify all 4 cookies exist in their real Chromium browser contexts.
            let expected = [
                (&session_ids[0], "pw_sid", storage_canary.as_str()),
                (&session_ids[1], "txt_sid", txt_canary.as_str()),
                (&session_ids[2], "cdp_sid", cdp_canary.as_str()),
                (&session_ids[3], "bundle_sid", bundle_canary.as_str()),
            ];
            for (sid, cookie_name, cookie_val) in expected {
                let cookies = client
                    .call("session.cookies", &json!({ "session_id": sid }))
                    .await;
                let list = cookies["cookies"].as_array().unwrap();
                assert!(
                    list.iter().any(|c| {
                        c["name"] == json!(cookie_name) && c["value"] == json!(cookie_val)
                    }),
                    "missing real Chromium cookie {cookie_name} in {cookies}"
                );
            }

            // Verify real localStorage and indexedDB were restored in Chromium for Session 0.
            let page = client
                .call(
                    "session.new_page",
                    &json!({ "session_id": session_ids[0] }),
                )
                .await;
            let page_id = page["page_id"].as_str().unwrap().to_owned();
            client
                .call(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": shop_url }),
                )
                .await;
            let restored = client
                .call(
                    "page.evaluate",
                    &json!({
                        "page_id": page_id,
                        "function": "async () => ({
                            tok: localStorage.getItem('tok'),
                            dbs: (await indexedDB.databases()).map(d => d.name)
                        })"
                    }),
                )
                .await;
            assert_eq!(restored["value"]["tok"], json!(storage_canary), "{restored}");
            assert!(
                restored["value"]["dbs"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|d| d == "auth_db"),
                "expected auth_db in real Chromium indexedDB: {restored}"
            );

            // Verify real localStorage for the age-sealed bundle in Session 3.
            let bundle_page = client
                .call(
                    "session.new_page",
                    &json!({ "session_id": session_ids[3] }),
                )
                .await;
            let bundle_page_id = bundle_page["page_id"].as_str().unwrap().to_owned();
            client
                .call(
                    "page.goto",
                    &json!({ "page_id": bundle_page_id, "url": bundle_url }),
                )
                .await;
            let bundle_ls = client
                .call(
                    "page.evaluate",
                    &json!({ "page_id": bundle_page_id, "function": "() => localStorage.getItem('k')" }),
                )
                .await;
            assert_eq!(bundle_ls["value"], json!("v"), "{bundle_ls}");

            // Verify Audit log recorded `session_imported` for the bundle.
            let audit = Connection::open(env.home().join(AUDIT_LOG)).unwrap();
            let imported_count: i64 = audit
                .query_row(
                    "SELECT COUNT(*) FROM entries WHERE entry LIKE '%session_imported%'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(imported_count >= 1, "expected session_imported audit entry");

            // Close Run before canary check so Chrome's temp profile folder is removed.
            client.call("run.finish", &json!({ "run_id": RUN })).await;
            client.close().await;
        };
        let mut deps = dependencies(env.home(), &cache, Clock::system());
        deps.environment
            .insert("BUNDLE_KEY".into(), passphrase.into());
        let (ended, ()) = tokio::join!(engine.run_attached(Network::InMemory(network), deps), driver);
        ended.unwrap();
    });

    // Canary oracle: ZERO plaintext cookies/storage anywhere in Goodfetch home!
    let leaks = canaries.leaks(&[Output::Path(env.home())]).unwrap();
    assert!(
        leaks.is_empty(),
        "run-only import leaked plaintext onto disk: {leaks:?}"
    );
}

/// Covers: story:5-65
#[test]
fn cookie_header_seeds_session_for_one_domain_only() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 7350).expect("the Proving ground starts");
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let mut canaries = Canaries::new(env.seed());
    let token = canaries.plant(SecretKind::TypedPassword).value().to_owned();
    let engine = real_collie_engine(RecordingGate::new());
    let settings = proving_ground_settings(&proving_ground, Map::new());

    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: the runtime starts");
    rt.block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = RealRpcClient::connect(&dialer, "rust").await;
            client
                .call("run.start", &json!({ "run_id": RUN, "settings": settings }))
                .await;
            let session = client
                .call(
                    "run.new_session",
                    &json!({
                        "run_id": RUN,
                        "source": {
                            "kind": "cookie_header",
                            "header": format!("Cookie: sid={token}; theme=dark"),
                            "domain": "2.navigation.test",
                        }
                    }),
                )
                .await;
            let session_id = session["session_id"].as_str().unwrap().to_owned();

            let cookies = client
                .call("session.cookies", &json!({ "session_id": session_id }))
                .await;
            let list = cookies["cookies"].as_array().unwrap();
            assert_eq!(list.len(), 2, "expected 2 cookies, got {list:?}");
            assert!(list.iter().all(|c| c["domain"] == "2.navigation.test"));
            assert!(
                list.iter()
                    .any(|c| c["name"] == "sid" && c["value"] == token)
            );

            client.call("run.finish", &json!({ "run_id": RUN })).await;
            client.close().await;
        };
        let deps = dependencies(env.home(), &cache, Clock::system());
        let (ended, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            driver
        );
        ended.unwrap();
    });

    // Canary oracle: zero plaintext on disk.
    let leaks = canaries.leaks(&[Output::Path(env.home())]).unwrap();
    assert!(
        leaks.is_empty(),
        "cookie_header leaked onto disk: {leaks:?}"
    );
}
