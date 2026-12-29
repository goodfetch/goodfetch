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

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use futures_util::{SinkExt as _, StreamExt as _};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::home::Home;
use goodfetch_engine::saved_identities::SavedIdentityStore;
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_engine::transport::{self, Network};
use goodfetch_engine::{Channel, Composition, Engine, Identity};
use goodfetch_page::Launcher;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::home::{AUDIT_LOG, RUN_TRACE_PROVENANCE};
use goodfetch_recording_gate::RecordingGate;
use goodfetch_sync::Mutex;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{
    Canaries, CdpPipeAction, CertifiedFakeCdp, CertifiedFakeCdpWs, Output, ProvingGround,
    RecordedCdpCommand, SecretKind, TestEnv, browser_cache,
};
use rusqlite::Connection;
use secrecy::SecretString;
use serde_json::{Map, Value, json};
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::{Message, Utf8Bytes};

use crate::handler_page::{
    NoBlocks, RealRpcClient, dependencies, pins, proving_ground_settings, real_collie_engine,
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

/// Covers: `story:5-63`, `setting:saved_identity.max_unused_age`, `operation:session.save_identity`, `operation:identity.list`, `error:saved_identity_mismatch`, `error:saved_identity_not_found`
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

            // An attach does not update the Saved identity automatically.
            // Only an explicit save after restoration records the loan.
            let lent = client.call("page.lend", &json!({ "page_id": p2_id })).await;
            client
                .call(
                    "cdp_endpoint.close",
                    &json!({ "cdp_endpoint_id": lent["cdp_endpoint_id"] }),
                )
                .await;
            let listed = client.call("identity.list", &json!({})).await;
            assert_eq!(listed["identities"][0]["was_lent"], false, "{listed}");
            client
                .call(
                    "session.save_identity",
                    &json!({ "session_id": s2_id, "name": "portal" }),
                )
                .await;
            let listed = client.call("identity.list", &json!({})).await;
            assert_eq!(listed["identities"][0]["was_lent"], true, "{listed}");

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

/// Covers: `story:5-63`, `operation:identity.import`, `operation:identity.export`, `operation:identity.export_storage_state`, `error:person_required`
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

/// RFC 9421 Ed25519 test key used for `identified` Access mode checks.
const RFC_BOT_SIGNING_KEY: &str = r#"{"kty":"OKP","crv":"Ed25519","d":"n4Ni-HpISpVObnQMW0wOhCKROaIKqKtW_2ZYb2p9KcU","x":"JrQLj5P_89iXES9-vFgrIy29clF9CC_oPPsw3c5D0bs"}"#;

/// Shared in-memory `io::Write` sink for capturing tracing logs during a test.
#[derive(Clone)]
struct LogWriter(Arc<Mutex<Vec<u8>>>);

impl io::Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Builds an in-process Collie engine backed by a custom [`Launcher`] (such as
/// a scripted loopback [`CertifiedFakeCdpWs`] endpoint).
fn scripted_collie_engine(launcher: Launcher) -> Engine {
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("0.0.0").expect("invariant: a literal version"),
        channel: Channel::CratesIo,
    };
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_page::contribution_with(
            (pins(), launcher),
            RecordingGate::new(),
            Arc::new(NoBlocks),
        ));
    Engine::new(identity, &composition)
        .expect("invariant: one handler each")
        .with_metrics(goodfetch_engine::metrics::Metrics::none())
}

fn cdp_ok_reply(cmd: &RecordedCdpCommand, result: &Value) -> Value {
    let mut obj = json!({ "id": cmd.id, "result": result });
    if let Some(sid) = &cmd.session_id {
        obj["sessionId"] = json!(sid);
    }
    obj
}

/// Starts a scripted [`CertifiedFakeCdpWs`] reporting `product` from
/// `Browser.getVersion` and answering cookie/storage capture commands so
/// `session.save_identity` and Saved identity reuse run cleanly in process.
fn start_scripted_cdp(product: &str) -> CertifiedFakeCdpWs {
    CertifiedFakeCdpWs::start_with_hook(
        CertifiedFakeCdp::new().with_product(product),
        Box::new(|cmd, fake| match cmd.method.as_str() {
            "Storage.getCookies" => CdpPipeAction::Respond {
                messages: vec![cdp_ok_reply(cmd, &json!({ "cookies": [] }))],
                close_transport: false,
            },
            "Storage.setCookies"
            | "Browser.resetPermissions"
            | "Browser.grantPermissions"
            | "Emulation.clearDeviceMetricsOverride"
            | "Emulation.clearGeolocationOverride"
            | "Network.emulateNetworkConditions" => CdpPipeAction::Respond {
                messages: vec![cdp_ok_reply(cmd, &json!({}))],
                close_transport: false,
            },
            "Runtime.callFunctionOn" => CdpPipeAction::Respond {
                messages: vec![cdp_ok_reply(
                    cmd,
                    &json!({
                        "result": {
                            "type": "object",
                            "value": { "origin": "about:blank", "items": [] }
                        }
                    }),
                )],
                close_transport: false,
            },
            "Page.navigate" => {
                let frame_id = cmd
                    .session_id
                    .as_deref()
                    .and_then(|sid| fake.frame_id_for_session(sid))
                    .unwrap_or("TARGET-1");
                CdpPipeAction::Respond {
                    messages: vec![cdp_ok_reply(cmd, &json!({ "frameId": frame_id }))],
                    close_transport: false,
                }
            }
            _ => CdpPipeAction::Forward,
        }),
    )
    .expect("CertifiedFakeCdp WebSocket starts")
}

fn audit_entries(home: &Path) -> Vec<Value> {
    let conn = Connection::open(home.join(AUDIT_LOG)).unwrap();
    let mut stmt = conn
        .prepare("SELECT entry FROM entries ORDER BY sequence")
        .unwrap();
    stmt.query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|raw| serde_json::from_str::<Value>(&raw.unwrap()).unwrap())
        .collect()
}

fn provenance_entries(home: &Path, run_id: &str) -> Vec<Value> {
    let path = HomeLayout::of(home).run_trace(run_id, RUN_TRACE_PROVENANCE);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("provenance {} missing: {error}", path.display()))
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect()
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

fn assert_seed_absent(label: &str, haystack: &[u8], seed: u64) {
    let decimal = seed.to_string();
    let hex_lower = format!("{seed:x}");
    let hex_lower_padded = format!("{seed:016x}");
    let hex_upper = format!("{seed:X}");
    let hex_upper_padded = format!("{seed:016X}");
    let le_bytes = seed.to_le_bytes();
    let be_bytes = seed.to_be_bytes();
    assert!(
        !contains_subslice(haystack, decimal.as_bytes()),
        "identity seed (decimal) leaked in {label}"
    );
    assert!(
        !contains_subslice(haystack, hex_lower.as_bytes()),
        "identity seed (lowercase hex) leaked in {label}"
    );
    assert!(
        !contains_subslice(haystack, hex_lower_padded.as_bytes()),
        "identity seed (padded lowercase hex) leaked in {label}"
    );
    assert!(
        !contains_subslice(haystack, hex_upper.as_bytes()),
        "identity seed (uppercase hex) leaked in {label}"
    );
    assert!(
        !contains_subslice(haystack, hex_upper_padded.as_bytes()),
        "identity seed (padded uppercase hex) leaked in {label}"
    );
    assert!(
        !contains_subslice(haystack, &le_bytes),
        "identity seed (little-endian bytes) leaked in {label}"
    );
    assert!(
        !contains_subslice(haystack, &be_bytes),
        "identity seed (big-endian bytes) leaked in {label}"
    );
}

fn collect_files_recursive(root: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_files_recursive(&path, out);
        } else {
            out.push(path);
        }
    }
}

fn last_cdp_params(received: &[RecordedCdpCommand], method: &str) -> Value {
    received
        .iter()
        .rfind(|cmd| cmd.method == method)
        .unwrap_or_else(|| panic!("expected CDP command `{method}` in {received:?}"))
        .params
        .clone()
}

#[expect(
    clippy::disallowed_types,
    reason = "ADR 0060: integration test connects a WebSocket client over TcpStream to the loopback lending listener"
)]
async fn ws_connect_lend(
    url: &str,
    auth_header: &str,
) -> tokio_tungstenite::WebSocketStream<tokio::net::TcpStream> {
    let parsed = url::Url::parse(url).expect("valid lending ws URL");
    let host = parsed.host_str().unwrap_or("127.0.0.1");
    let port = parsed.port().unwrap_or(80);
    let stream = tokio::net::TcpStream::connect((host, port))
        .await
        .expect("connect to loopback lending endpoint");
    let mut request = url.into_client_request().expect("valid ws client request");
    request.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(auth_header).expect("valid auth header"),
    );
    let (ws, _) = tokio_tungstenite::client_async(request, stream)
        .await
        .expect("lending WebSocket handshake succeeds");
    ws
}

#[expect(
    clippy::disallowed_types,
    reason = "ADR 0060: integration test speaks CDP over a lending WebSocket client"
)]
async fn ws_cdp_call(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    id: u64,
    method: &str,
    params: Value,
) -> Value {
    let frame = json!({ "id": id, "method": method, "params": params });
    ws.send(Message::Text(Utf8Bytes::from(frame.to_string())))
        .await
        .expect("send lending CDP command");
    loop {
        let message = ws
            .next()
            .await
            .expect("lending ws open")
            .expect("lending ws frame");
        if let Message::Text(text) = message {
            let parsed: Value = serde_json::from_str(text.as_str()).expect("valid CDP JSON");
            if parsed.get("id") == Some(&json!(id)) {
                return parsed;
            }
        }
    }
}

/// Real `stealth` Session through a Proving ground hosted proxy (`bright_data`):
/// saving and reusing in a fresh engine keeps the exact sticky username/token
/// observed by the proxy, regenerates the exact UA/platform/screen/cores/languages
/// and cookie, and never leaks the 64-bit `identity_seed` (decimal, hex, LE, or
/// BE) in Run reports, Provenance, Audit, logs, or `saved-identities.sqlite`.
///
/// Covers: `story:8-52`, `operation:session.save_identity`, `operation:run.new_session`
#[test]
fn stealth_saved_identity_reuses_hosted_sticky_proxy_profile_and_redacts_seed() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 852).expect("the Proving ground starts");
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let mut canaries = Canaries::new(env.seed());
    let login_canary = canaries.plant(SecretKind::TypedPassword).value().to_owned();
    let kek_canary = canaries.plant(SecretKind::RunDataKey).value().to_owned();

    let fixtures = proving_ground.description().fixtures;
    let residential_proxy = fixtures.proxies["residential"].clone();
    let proxy_username = fixtures.proxy_credentials.username;
    let proxy_password = fixtures.proxy_credentials.password;

    env.user_configuration(&format!(
        "browser.headless_shell = false\n\
         run_state.key_reference = \"env:SAVE_KEK_852\"\n\
         [settings.proxy.providers.bright_data]\n\
         username = \"{proxy_username}\"\n\
         password = \"env:PROXY_PASS_852\"\n\
         endpoint = \"http://{residential_proxy}\"\n"
    ));

    let captured_logs = Arc::new(Mutex::new(Vec::<u8>::new()));
    let log_sink = LogWriter(Arc::clone(&captured_logs));
    let clock = Clock::system();
    let log_clock = clock;
    let _subscriber =
        tracing::subscriber::set_default(goodfetch_test_support::subscriber_writing_to(
            move || log_clock.wall(),
            move || log_sink.clone(),
        ));

    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: the runtime starts");

    let read_fp_js = "() => ({ \
        ua: navigator.userAgent, \
        platform: navigator.platform, \
        screenWidth: screen.width, \
        screenHeight: screen.height, \
        cores: navigator.hardwareConcurrency, \
        languages: Array.from(navigator.languages) \
    })";

    let mut run1_settings = Map::new();
    run1_settings.insert(
        "browser".to_owned(),
        json!({ "access_mode": "stealth", "headless": true, "headless_shell": false }),
    );
    run1_settings.insert(
        "stealth".to_owned(),
        json!({
            "fingerprint_method": "basic",
            "human_input": false,
            "identity": { "device": ["desktop"], "brand": ["chrome"] }
        }),
    );
    run1_settings.insert(
        "proxy".to_owned(),
        json!({ "provider": "bright_data", "kind": "residential", "country": "US" }),
    );
    let run1_settings = proving_ground_settings(&proving_ground, run1_settings);

    let (fp1, run1_report) = rt.block_on(async {
        let engine = real_collie_engine(RecordingGate::new());
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = RealRpcClient::connect(&dialer, "rust").await;
            client
                .call(
                    "run.start",
                    &json!({ "run_id": "save-stealth-852", "settings": run1_settings }),
                )
                .await;
            let s1 = client
                .call("run.new_session", &json!({ "run_id": "save-stealth-852" }))
                .await;
            let s1_id = s1["session_id"].as_str().unwrap().to_owned();
            let p1 = client
                .call("session.new_page", &json!({ "session_id": s1_id }))
                .await;
            let p1_id = p1["page_id"].as_str().unwrap().to_owned();

            let seed_url = proving_ground.url("scope.test", "/storage?mark=save-852-seed");
            client
                .call("page.goto", &json!({ "page_id": p1_id, "url": seed_url }))
                .await;
            client
                .call(
                    "page.evaluate",
                    &json!({
                        "page_id": p1_id,
                        "function": "(tok) => { document.cookie = 'sid_852=' + tok + '; Path=/; Max-Age=86400; SameSite=Lax'; return true; }",
                        "arg": login_canary,
                    }),
                )
                .await;
            let fp1 = client
                .call(
                    "page.evaluate",
                    &json!({ "page_id": p1_id, "function": read_fp_js }),
                )
                .await["value"]
                .clone();
            assert!(
                !fp1["ua"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("HeadlessChrome"),
                "stealth UA leaked HeadlessChrome: {fp1}"
            );

            let check_url1 = proving_ground.url("scope.test", "/?mark=save-852-check");
            client
                .call("page.goto", &json!({ "page_id": p1_id, "url": check_url1 }))
                .await;

            let saved = client
                .call(
                    "session.save_identity",
                    &json!({ "session_id": s1_id, "name": "stealth-hosted-852" }),
                )
                .await;
            assert_eq!(saved["name"], "stealth-hosted-852");
            let report = client
                .call("run.finish", &json!({ "run_id": "save-stealth-852" }))
                .await;
            client.close().await;
            (fp1, report)
        };
        let mut deps = dependencies(env.home(), &cache, clock);
        deps.environment
            .insert("PROXY_PASS_852".into(), proxy_password.clone().into());
        deps.environment
            .insert("SAVE_KEK_852".into(), kek_canary.clone().into());
        let (ended, out) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            driver
        );
        ended.unwrap();
        out
    });

    // Run 2 on a fresh engine instance (omitting `stealth.identity` narrowing to prove
    // saved narrowing + seed + sticky token round-trip through `saved-identities.sqlite`).
    let mut run2_settings = Map::new();
    run2_settings.insert(
        "browser".to_owned(),
        json!({ "access_mode": "stealth", "headless": true, "headless_shell": false }),
    );
    run2_settings.insert(
        "stealth".to_owned(),
        json!({ "fingerprint_method": "basic", "human_input": false }),
    );
    run2_settings.insert(
        "proxy".to_owned(),
        json!({ "provider": "bright_data", "kind": "residential", "country": "US" }),
    );
    run2_settings.insert(
        "session".to_owned(),
        json!({ "source": { "kind": "saved_identity", "name": "stealth-hosted-852" } }),
    );
    let run2_settings = proving_ground_settings(&proving_ground, run2_settings);

    let (fp2, run2_report) = rt.block_on(async {
        let engine = real_collie_engine(RecordingGate::new());
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = RealRpcClient::connect(&dialer, "rust").await;
            client
                .call(
                    "run.start",
                    &json!({ "run_id": "reuse-stealth-852", "settings": run2_settings }),
                )
                .await;
            let s2 = client
                .call("run.new_session", &json!({ "run_id": "reuse-stealth-852" }))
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
                    .any(|c| c["name"] == "sid_852" && c["value"] == login_canary),
                "expected restored sid_852 cookie: {cookies}"
            );

            let p2 = client
                .call("session.new_page", &json!({ "session_id": s2_id }))
                .await;
            let p2_id = p2["page_id"].as_str().unwrap().to_owned();
            let check_url2 = proving_ground.url("scope.test", "/?mark=reuse-852-check");
            client
                .call("page.goto", &json!({ "page_id": p2_id, "url": check_url2 }))
                .await;
            let fp2 = client
                .call(
                    "page.evaluate",
                    &json!({ "page_id": p2_id, "function": read_fp_js }),
                )
                .await["value"]
                .clone();

            let report = client
                .call("run.finish", &json!({ "run_id": "reuse-stealth-852" }))
                .await;
            client.close().await;
            (fp2, report)
        };
        let mut deps = dependencies(env.home(), &cache, clock);
        deps.environment
            .insert("PROXY_PASS_852".into(), proxy_password.clone().into());
        deps.environment
            .insert("SAVE_KEK_852".into(), kek_canary.clone().into());
        let (ended, out) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            driver
        );
        ended.unwrap();
        out
    });

    // Regenerated stealth Identity profile matches on every observed browser field.
    assert_eq!(
        fp2["ua"], fp1["ua"],
        "UA changed across reuse: {fp1} vs {fp2}"
    );
    assert_eq!(
        fp2["platform"], fp1["platform"],
        "platform changed across reuse: {fp1} vs {fp2}"
    );
    assert_eq!(
        fp2["screenWidth"], fp1["screenWidth"],
        "screen.width changed across reuse: {fp1} vs {fp2}"
    );
    assert_eq!(
        fp2["screenHeight"], fp1["screenHeight"],
        "screen.height changed across reuse: {fp1} vs {fp2}"
    );
    assert_eq!(
        fp2["cores"], fp1["cores"],
        "hardwareConcurrency changed across reuse: {fp1} vs {fp2}"
    );
    assert_eq!(
        fp2["languages"], fp1["languages"],
        "languages changed across reuse: {fp1} vs {fp2}"
    );

    // Proving ground saw identical cookie + UA on the reused request.
    let recorded = proving_ground.received_requests().unwrap();
    let req1 = recorded
        .of_the_case()
        .find(|r| r.target == "/?mark=save-852-check")
        .expect("save-852-check request recorded");
    let req2 = recorded
        .of_the_case()
        .find(|r| r.target == "/?mark=reuse-852-check")
        .expect("reuse-852-check request recorded");
    let header_of = |headers: &[(String, String)], name: &str| -> Option<String> {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    };
    assert_eq!(
        header_of(&req1.headers, "user-agent"),
        header_of(&req2.headers, "user-agent")
    );
    assert!(
        header_of(&req2.headers, "cookie")
            .as_deref()
            .is_some_and(|c| c.contains(&login_canary)),
        "expected login cookie on reused request, got {:?}",
        header_of(&req2.headers, "cookie")
    );

    // Proving ground proxy observed the EXACT same sticky username, sticky token,
    // provider, country, and exit across the two distinct Runs/Sessions.
    let observations = proving_ground.observations().unwrap();
    let relays = observations["relays"].as_array().unwrap();
    let relay_for = |marker: &str| -> Vec<&Value> {
        relays
            .iter()
            .filter(|relay| {
                relay["outcome"] == json!("relayed")
                    && relay["target"]
                        .as_str()
                        .is_some_and(|target| target.contains(marker))
            })
            .collect()
    };
    let save_relays = relay_for("mark=save-852-check");
    let reuse_relays = relay_for("mark=reuse-852-check");
    assert!(
        !save_relays.is_empty() && !reuse_relays.is_empty(),
        "expected relayed requests for save ({save_relays:?}) and reuse ({reuse_relays:?})"
    );
    let u1 = save_relays[0]["username"]
        .as_str()
        .expect("save relay username");
    let u2 = reuse_relays[0]["username"]
        .as_str()
        .expect("reuse relay username");
    let tok1 = save_relays[0]["sticky"]["session"]
        .as_str()
        .expect("save sticky session");
    let tok2 = reuse_relays[0]["sticky"]["session"]
        .as_str()
        .expect("reuse sticky session");
    assert_eq!(
        u1, u2,
        "hosted proxy sticky username must match across reuse"
    );
    assert_eq!(
        tok1, tok2,
        "hosted proxy sticky token must match across reuse"
    );
    assert_eq!(reuse_relays[0]["sticky"]["provider"], json!("bright_data"));
    assert!(
        reuse_relays[0]["sticky"]["country"]
            .as_str()
            .is_some_and(|c| c.eq_ignore_ascii_case("us")),
        "expected US country in sticky relay: {}",
        reuse_relays[0]
    );
    assert_eq!(save_relays[0]["exit"], reuse_relays[0]["exit"]);

    // Decrypt the stored row directly to obtain the exact 64-bit identity_seed,
    // then prove zero seed representations (decimal, hex, LE, BE) appear in Run
    // reports, Provenance, Audit, logs, or saved-identities.sqlite.
    let version = ProductVersion::parse("0.0.0").unwrap();
    let home = Home::new(env.home().to_path_buf());
    let store_path = home.saved_identities(&version);
    let seed = rt.block_on(async {
        let store = SavedIdentityStore::of(
            store_path.clone(),
            home.saved_identities_lock(&version),
            &version,
            None,
            Arc::new(TaskOwner::root(BlockingPolicy::Inline)),
        );
        let (sealed, _) = store
            .load_sealed(
                "stealth-hosted-852".to_owned(),
                SystemTime::now(),
                None,
                false,
            )
            .await
            .unwrap();
        let loaded = sealed
            .expect("saved identity exists")
            .open(&SecretString::from(kek_canary.clone()))
            .expect("saved identity decrypts with configured KEK");
        assert!(
            loaded
                .proxy_binding
                .as_ref()
                .and_then(|b| b.sticky_session.as_deref())
                == Some(tok1),
            "sealed proxy_binding must hold the exact sticky token"
        );
        loaded.identity_seed
    });
    assert_ne!(seed, 0, "identity seed must be non-zero");

    assert_seed_absent("run1 report", run1_report.to_string().as_bytes(), seed);
    assert_seed_absent("run2 report", run2_report.to_string().as_bytes(), seed);

    let prov1_path = HomeLayout::of(env.home()).run_trace("save-stealth-852", RUN_TRACE_PROVENANCE);
    let prov2_path =
        HomeLayout::of(env.home()).run_trace("reuse-stealth-852", RUN_TRACE_PROVENANCE);
    let prov1_bytes = std::fs::read(&prov1_path).expect("run1 provenance exists");
    let prov2_bytes = std::fs::read(&prov2_path).expect("run2 provenance exists");
    assert_seed_absent("run1 provenance", &prov1_bytes, seed);
    assert_seed_absent("run2 provenance", &prov2_bytes, seed);
    assert!(
        provenance_entries(env.home(), "reuse-stealth-852")
            .iter()
            .any(|entry| {
                entry["action"] == json!("saved_identity_reused")
                    && entry["name"] == json!("stealth-hosted-852")
                    && entry["was_lent"] == json!(false)
            }),
        "expected saved_identity_reused provenance entry"
    );

    let audit_bytes = std::fs::read(env.home().join(AUDIT_LOG)).expect("audit.sqlite exists");
    assert_seed_absent("audit.sqlite raw", &audit_bytes, seed);
    let audit_json = serde_json::to_vec(&audit_entries(env.home())).unwrap();
    assert_seed_absent("audit entries JSON", &audit_json, seed);

    let log_bytes = captured_logs.lock().clone();
    assert_seed_absent("captured tracing logs", &log_bytes, seed);

    let sqlite_bytes = std::fs::read(&store_path).expect("saved-identities.sqlite exists");
    assert_seed_absent("saved-identities.sqlite", &sqlite_bytes, seed);
    let mut home_files = Vec::new();
    collect_files_recursive(env.home(), &mut home_files);
    for path in home_files {
        // `run.sqlite` (and its WAL/SHM) legitimately stores `SessionRow.seed`
        // for `run.resume`; every other file under Goodfetch home (including
        // `saved-identities.sqlite*`, `audit.sqlite*`, Provenance, and logs)
        // must hold zero seed representations.
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if file_name.starts_with("run.sqlite") {
            continue;
        }
        let raw = std::fs::read(&path).unwrap_or_default();
        assert_seed_absent(&path.display().to_string(), &raw, seed);
    }

    let leaks = canaries.leaks(&[Output::Path(env.home())]).unwrap();
    assert!(
        leaks.is_empty(),
        "Saved identity or KEK leaked plaintext on disk: {leaks:?}"
    );
}

/// Reusing a `stealth` Saved identity on a newer browser major
/// (`HeadlessChrome/145.0.7500.12` via scripted `Launcher::cdp_endpoint`)
/// refreshes ONLY browser-version fields (`Emulation.setUserAgentOverride`
/// `userAgent` and `userAgentMetadata` version fields) while keeping platform,
/// `acceptLanguage`, screen, hardware concurrency, and locale identical.
///
/// Covers: `story:8-53`, `operation:session.save_identity`, `operation:run.new_session`
#[test]
fn reused_stealth_identity_refreshes_only_browser_version_fields_on_new_major() {
    let env = TestEnv::new();
    env.user_configuration("browser.headless_shell = false\nbrowser.headless = false\n");
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");

    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: the runtime starts");

    // Run 1: save stealth identity against Chrome 131.
    let fake_old = start_scripted_cdp("HeadlessChrome/131.0.6778.85");
    rt.block_on(async {
        let engine = scripted_collie_engine(Launcher::cdp_endpoint(fake_old.url(), None));
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = RealRpcClient::connect(&dialer, "rust").await;
            client
                .call(
                    "run.start",
                    &json!({
                        "run_id": "ver-save-131",
                        "settings": {
                            "browser": { "access_mode": "stealth", "headless": false, "headless_shell": false },
                            "stealth": {
                                "fingerprint_method": "basic",
                                "human_input": false,
                                "identity": { "device": ["desktop"], "brand": ["chrome"] }
                            }
                        }
                    }),
                )
                .await;
            let s1 = client
                .call("run.new_session", &json!({ "run_id": "ver-save-131" }))
                .await;
            let s1_id = s1["session_id"].as_str().unwrap().to_owned();
            client
                .call("session.new_page", &json!({ "session_id": s1_id }))
                .await;
            client
                .call(
                    "session.save_identity",
                    &json!({ "session_id": s1_id, "name": "major-upgrade-853" }),
                )
                .await;
            client
                .call("run.finish", &json!({ "run_id": "ver-save-131" }))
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
    let old_cmds = fake_old.received();
    fake_old.shutdown();

    // Run 2: reuse the same stealth Saved identity against Chrome 145.
    let fake_new = start_scripted_cdp("HeadlessChrome/145.0.7500.12");
    rt.block_on(async {
        let engine = scripted_collie_engine(Launcher::cdp_endpoint(fake_new.url(), None));
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = RealRpcClient::connect(&dialer, "rust").await;
            client
                .call(
                    "run.start",
                    &json!({
                        "run_id": "ver-reuse-145",
                        "settings": {
                            "browser": { "access_mode": "stealth", "headless": false, "headless_shell": false },
                            "stealth": { "fingerprint_method": "basic", "human_input": false },
                            "session": { "source": { "kind": "saved_identity", "name": "major-upgrade-853" } }
                        }
                    }),
                )
                .await;
            let s2 = client
                .call("run.new_session", &json!({ "run_id": "ver-reuse-145" }))
                .await;
            let s2_id = s2["session_id"].as_str().unwrap().to_owned();
            client
                .call("session.new_page", &json!({ "session_id": s2_id }))
                .await;
            client
                .call("run.finish", &json!({ "run_id": "ver-reuse-145" }))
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
    let new_cmds = fake_new.received();
    fake_new.shutdown();

    let ua_old = last_cdp_params(&old_cmds, "Emulation.setUserAgentOverride");
    let ua_new = last_cdp_params(&new_cmds, "Emulation.setUserAgentOverride");
    let screen_old = last_cdp_params(&old_cmds, "Emulation.setDeviceMetricsOverride");
    let screen_new = last_cdp_params(&new_cmds, "Emulation.setDeviceMetricsOverride");
    let cores_old = last_cdp_params(&old_cmds, "Emulation.setHardwareConcurrencyOverride");
    let cores_new = last_cdp_params(&new_cmds, "Emulation.setHardwareConcurrencyOverride");
    let locale_old = last_cdp_params(&old_cmds, "Emulation.setLocaleOverride");
    let locale_new = last_cdp_params(&new_cmds, "Emulation.setLocaleOverride");

    let old_ua_str = ua_old["userAgent"].as_str().unwrap();
    let new_ua_str = ua_new["userAgent"].as_str().unwrap();
    assert!(
        old_ua_str.contains("Chrome/131.0.0.0"),
        "expected Chrome/131.0.0.0 in old UA: {ua_old}"
    );
    assert!(
        new_ua_str.contains("Chrome/145.0.0.0") && !new_ua_str.contains("Chrome/131"),
        "expected refreshed Chrome/145.0.0.0 in new UA: {ua_new}"
    );
    assert_eq!(
        new_ua_str,
        old_ua_str.replace("Chrome/131.0.0.0", "Chrome/145.0.0.0"),
        "only the major version token may change in userAgent"
    );

    let meta_old = &ua_old["userAgentMetadata"];
    let meta_new = &ua_new["userAgentMetadata"];
    assert_eq!(meta_old["fullVersion"], json!("131.0.6778.85"), "{ua_old}");
    assert_eq!(meta_new["fullVersion"], json!("145.0.7500.12"), "{ua_new}");
    assert!(
        meta_new["brands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["brand"] == json!("Chromium") && b["version"] == json!("145")),
        "expected refreshed Chromium major 145 in brands: {meta_new}"
    );
    assert!(
        meta_new["fullVersionList"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["brand"] == json!("Chromium") && b["version"] == json!("145.0.7500.12")),
        "expected refreshed Chromium 145.0.7500.12 in fullVersionList: {meta_new}"
    );
    // Non-version client hint fields remain identical.
    assert_eq!(meta_new["platform"], meta_old["platform"]);
    assert_eq!(meta_new["platformVersion"], meta_old["platformVersion"]);
    assert_eq!(meta_new["architecture"], meta_old["architecture"]);
    assert_eq!(meta_new["model"], meta_old["model"]);
    assert_eq!(meta_new["mobile"], meta_old["mobile"]);
    assert_eq!(meta_new["bitness"], meta_old["bitness"]);
    assert_eq!(meta_new["wow64"], meta_old["wow64"]);

    // Non-version emulation overrides remain identical across the browser major upgrade.
    assert_eq!(ua_new["platform"], ua_old["platform"]);
    assert_eq!(ua_new["acceptLanguage"], ua_old["acceptLanguage"]);
    assert_eq!(screen_new, screen_old);
    assert_eq!(cores_new, cores_old);
    assert_eq!(locale_new, locale_old);
}

async fn assert_saved_identity_mismatch(
    client: &mut RealRpcClient,
    run_id: &str,
    settings: Value,
    expected_name: &str,
    expected_field: &str,
    expected_substr: &str,
    actual_substr: &str,
) {
    client
        .call(
            "run.start",
            &json!({ "run_id": run_id, "settings": settings }),
        )
        .await;
    let reply = client
        .ask("run.new_session", &json!({ "run_id": run_id }))
        .await;
    let data = &reply["error"]["data"];
    assert_eq!(
        reply["error"]["code"],
        json!(goodfetch_protocol::catalog::ErrorGroup::Program.json_rpc_class()),
        "expected Program error class (-32001) for {run_id}: {reply}"
    );
    assert_eq!(
        data["code"],
        json!("saved_identity_mismatch"),
        "expected saved_identity_mismatch for {run_id}: {reply}"
    );
    assert_eq!(
        data["name"],
        json!(expected_name),
        "mismatch name for {run_id}: {reply}"
    );
    assert_eq!(
        data["field"],
        json!(expected_field),
        "mismatch field for {run_id}: {reply}"
    );
    let expected = data["expected"].as_str().unwrap_or_default();
    let actual = data["actual"].as_str().unwrap_or_default();
    assert!(
        expected.contains(expected_substr),
        "expected `{expected}` to contain `{expected_substr}` in {run_id}: {reply}"
    );
    assert!(
        actual.contains(actual_substr),
        "expected `{actual}` to contain `{actual_substr}` in {run_id}: {reply}"
    );
    client
        .call("run.finish", &json!({ "run_id": run_id }))
        .await;
}

/// Access mode (`stealth` <-> `standard` <-> `identified`) and proxy binding
/// (direct <-> proxy, hosted provider/kind/country, and `list` same
/// kind+country allowed across servers vs different kind/country refused)
/// mismatch checks name the saved `expected` and requested `actual`.
///
/// Covers: `story:8-54`, `error:saved_identity_mismatch`, `operation:session.save_identity`, `operation:run.new_session`
#[test]
fn saved_identity_reuse_enforces_access_mode_and_proxy_binding_matrix() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 854).expect("the Proving ground starts");
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let fixtures = proving_ground.description().fixtures;
    let proxy_user = fixtures.proxy_credentials.username;
    let proxy_pass = fixtures.proxy_credentials.password;
    let open_proxy = fixtures.proxies["open"].clone();
    let dc_proxy = fixtures.proxies["datacenter"].clone();
    let isp_proxy = fixtures.proxies["isp"].clone();
    let res_proxy = fixtures.proxies["residential"].clone();

    env.user_configuration(&format!(
        "browser.headless_shell = false\n\
         browser.headless = false\n\
         [settings.proxy.providers.bright_data]\n\
         username = \"{proxy_user}\"\n\
         password = \"env:PROXY_PASS_854\"\n\
         endpoint = \"http://{res_proxy}\"\n\
         [settings.proxy.providers.oxylabs]\n\
         username = \"{proxy_user}\"\n\
         password = \"env:PROXY_PASS_854\"\n\
         endpoint = \"http://{res_proxy}\"\n\
         [settings.proxy.providers.list]\n\
         username = \"{proxy_user}\"\n\
         password = \"env:PROXY_PASS_854\"\n\
         servers = [\
           {{ server = \"http://{dc_proxy}\", kind = \"datacenter\", country = \"US\" }}, \
           {{ server = \"http://{open_proxy}\", kind = \"datacenter\", country = \"US\" }}, \
           {{ server = \"http://{isp_proxy}\", kind = \"isp\", country = \"US\" }}, \
           {{ server = \"http://{res_proxy}\", kind = \"datacenter\", country = \"DE\" }}\
         ]\n"
    ));

    let fake = start_scripted_cdp("HeadlessChrome/131.0.6778.85");
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: the runtime starts");

    rt.block_on(async {
        let engine = scripted_collie_engine(Launcher::cdp_endpoint(fake.url(), None));
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = RealRpcClient::connect(&dialer, "rust").await;
            let save_with = async |client: &mut RealRpcClient,
                                   run_id: &str,
                                   settings: Value,
                                   name: &str| {
                client
                    .call(
                        "run.start",
                        &json!({ "run_id": run_id, "settings": settings }),
                    )
                    .await;
                let s = client
                    .call("run.new_session", &json!({ "run_id": run_id }))
                    .await;
                let sid = s["session_id"].as_str().unwrap().to_owned();
                client
                    .call(
                        "session.save_identity",
                        &json!({ "session_id": sid, "name": name }),
                    )
                    .await;
                client
                    .call("run.finish", &json!({ "run_id": run_id }))
                    .await;
            };

            // Save one identity per Access mode: stealth, standard, identified.
            save_with(
                &mut client,
                "save-stealth-854",
                json!({
                    "browser": { "access_mode": "stealth", "headless": false, "headless_shell": false },
                    "stealth": { "fingerprint_method": "basic", "human_input": false }
                }),
                "mode-stealth",
            )
            .await;
            save_with(
                &mut client,
                "save-standard-854",
                json!({ "browser": { "access_mode": "standard" } }),
                "mode-standard",
            )
            .await;
            save_with(
                &mut client,
                "save-identified-854",
                json!({
                    "browser": { "access_mode": "identified" },
                    "identified": {
                        "signing_key": "env:BOT_KEY_854",
                        "signature_agent": "https://bot.example"
                    }
                }),
                "mode-identified",
            )
            .await;

            // Access mode mismatches across stealth <-> standard <-> identified.
            assert_saved_identity_mismatch(
                &mut client,
                "mm-stealth-as-standard",
                json!({
                    "browser": { "access_mode": "standard" },
                    "session": { "source": { "kind": "saved_identity", "name": "mode-stealth" } }
                }),
                "mode-stealth",
                "access_mode",
                "stealth",
                "standard",
            )
            .await;
            assert_saved_identity_mismatch(
                &mut client,
                "mm-stealth-as-identified",
                json!({
                    "browser": { "access_mode": "identified" },
                    "identified": {
                        "signing_key": "env:BOT_KEY_854",
                        "signature_agent": "https://bot.example"
                    },
                    "session": { "source": { "kind": "saved_identity", "name": "mode-stealth" } }
                }),
                "mode-stealth",
                "access_mode",
                "stealth",
                "identified",
            )
            .await;
            assert_saved_identity_mismatch(
                &mut client,
                "mm-standard-as-stealth",
                json!({
                    "browser": { "access_mode": "stealth", "headless": false, "headless_shell": false },
                    "stealth": { "fingerprint_method": "basic", "human_input": false },
                    "session": { "source": { "kind": "saved_identity", "name": "mode-standard" } }
                }),
                "mode-standard",
                "access_mode",
                "standard",
                "stealth",
            )
            .await;
            assert_saved_identity_mismatch(
                &mut client,
                "mm-standard-as-identified",
                json!({
                    "browser": { "access_mode": "identified" },
                    "identified": {
                        "signing_key": "env:BOT_KEY_854",
                        "signature_agent": "https://bot.example"
                    },
                    "session": { "source": { "kind": "saved_identity", "name": "mode-standard" } }
                }),
                "mode-standard",
                "access_mode",
                "standard",
                "identified",
            )
            .await;
            assert_saved_identity_mismatch(
                &mut client,
                "mm-identified-as-standard",
                json!({
                    "browser": { "access_mode": "standard" },
                    "session": { "source": { "kind": "saved_identity", "name": "mode-identified" } }
                }),
                "mode-identified",
                "access_mode",
                "identified",
                "standard",
            )
            .await;
            assert_saved_identity_mismatch(
                &mut client,
                "mm-identified-as-stealth",
                json!({
                    "browser": { "access_mode": "stealth", "headless": false, "headless_shell": false },
                    "stealth": { "fingerprint_method": "basic", "human_input": false },
                    "session": { "source": { "kind": "saved_identity", "name": "mode-identified" } }
                }),
                "mode-identified",
                "access_mode",
                "identified",
                "stealth",
            )
            .await;

            // Direct <-> raw proxy mismatches.
            assert_saved_identity_mismatch(
                &mut client,
                "mm-direct-as-proxy",
                json!({
                    "proxy": { "server": format!("http://{open_proxy}") },
                    "session": { "source": { "kind": "saved_identity", "name": "mode-standard" } }
                }),
                "mode-standard",
                "proxy",
                "direct",
                &open_proxy,
            )
            .await;
            save_with(
                &mut client,
                "save-raw-proxy-854",
                json!({ "proxy": { "server": format!("http://{open_proxy}") } }),
                "proxy-raw",
            )
            .await;
            assert_saved_identity_mismatch(
                &mut client,
                "mm-proxy-as-direct",
                json!({
                    "session": { "source": { "kind": "saved_identity", "name": "proxy-raw" } }
                }),
                "proxy-raw",
                "proxy",
                &open_proxy,
                "direct",
            )
            .await;
            assert_saved_identity_mismatch(
                &mut client,
                "mm-proxy-other-server",
                json!({
                    "proxy": { "server": format!("http://{dc_proxy}") },
                    "session": { "source": { "kind": "saved_identity", "name": "proxy-raw" } }
                }),
                "proxy-raw",
                "proxy",
                &open_proxy,
                &dc_proxy,
            )
            .await;

            // Hosted provider / kind / country mismatches.
            save_with(
                &mut client,
                "save-hosted-854",
                json!({
                    "proxy": { "provider": "bright_data", "kind": "residential", "country": "US" }
                }),
                "proxy-hosted-bd",
            )
            .await;
            assert_saved_identity_mismatch(
                &mut client,
                "mm-hosted-provider",
                json!({
                    "proxy": { "provider": "oxylabs", "kind": "residential", "country": "US" },
                    "session": { "source": { "kind": "saved_identity", "name": "proxy-hosted-bd" } }
                }),
                "proxy-hosted-bd",
                "proxy",
                "provider=bright_data",
                "provider=oxylabs",
            )
            .await;
            assert_saved_identity_mismatch(
                &mut client,
                "mm-hosted-kind",
                json!({
                    "proxy": { "provider": "bright_data", "kind": "datacenter", "country": "US" },
                    "session": { "source": { "kind": "saved_identity", "name": "proxy-hosted-bd" } }
                }),
                "proxy-hosted-bd",
                "proxy",
                "kind=residential",
                "kind=datacenter",
            )
            .await;
            assert_saved_identity_mismatch(
                &mut client,
                "mm-hosted-country",
                json!({
                    "proxy": { "provider": "bright_data", "kind": "residential", "country": "DE" },
                    "session": { "source": { "kind": "saved_identity", "name": "proxy-hosted-bd" } }
                }),
                "proxy-hosted-bd",
                "proxy",
                "country=US",
                "country=DE",
            )
            .await;

            // `list` provider: same kind+country across a different list server succeeds,
            // while different kind or different country is refused with saved_identity_mismatch.
            save_with(
                &mut client,
                "save-list-854",
                json!({
                    "proxy": { "provider": "list", "kind": "datacenter", "country": "US" }
                }),
                "proxy-list-dc-us",
            )
            .await;
            client
                .call(
                    "run.start",
                    &json!({
                        "run_id": "ok-list-same-kind-country",
                        "settings": {
                            "proxy": { "provider": "list", "kind": "datacenter", "country": "US" }
                        }
                    }),
                )
                .await;
            // Session ordinal 1 takes server[0] (dc_proxy); ordinal 2 takes server[1] (open_proxy),
            // proving another server of the same kind+country is accepted for `list`.
            client
                .call(
                    "run.new_session",
                    &json!({ "run_id": "ok-list-same-kind-country" }),
                )
                .await;
            let reused_list = client
                .call(
                    "run.new_session",
                    &json!({
                        "run_id": "ok-list-same-kind-country",
                        "source": { "kind": "saved_identity", "name": "proxy-list-dc-us" }
                    }),
                )
                .await;
            assert!(
                reused_list["session_id"].is_string(),
                "expected list same kind+country reuse to succeed: {reused_list}"
            );
            client
                .call(
                    "run.finish",
                    &json!({ "run_id": "ok-list-same-kind-country" }),
                )
                .await;

            assert_saved_identity_mismatch(
                &mut client,
                "mm-list-kind",
                json!({
                    "proxy": { "provider": "list", "kind": "isp", "country": "US" },
                    "session": { "source": { "kind": "saved_identity", "name": "proxy-list-dc-us" } }
                }),
                "proxy-list-dc-us",
                "proxy",
                "kind=datacenter",
                "kind=isp",
            )
            .await;
            assert_saved_identity_mismatch(
                &mut client,
                "mm-list-country",
                json!({
                    "proxy": { "provider": "list", "kind": "datacenter", "country": "DE" },
                    "session": { "source": { "kind": "saved_identity", "name": "proxy-list-dc-us" } }
                }),
                "proxy-list-dc-us",
                "proxy",
                "country=US",
                "country=DE",
            )
            .await;

            client.close().await;
        };
        let mut deps = dependencies(env.home(), &cache, Clock::system());
        deps.environment
            .insert("PROXY_PASS_854".into(), proxy_pass.clone().into());
        deps.environment
            .insert("BOT_KEY_854".into(), RFC_BOT_SIGNING_KEY.into());
        let (ended, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            driver
        );
        ended.unwrap();
    });
    fake.shutdown();
}

/// Saving a `stealth` Session WHILE `page.lend()` is actively attached
/// (`SessionState::Lent`) AND after detach both record `was_lent: true`;
/// reusing in a subsequent Run records `saved_identity_reused` (`was_lent`,
/// `runtime_was_enabled`) in Provenance, `saved_identity_reused.was_lent` in
/// Audit, emits `stealth_runtime_allowed` in the Run report when
/// `stealth.allow_runtime` is off, and preserves `was_lent: true` on re-save
/// without re-lending.
///
/// Covers: `story:8-57`, `operation:page.lend`, `operation:session.save_identity`, `operation:cdp_endpoint.close`
#[test]
fn lent_saved_identity_records_provenance_audit_stealth_warning_and_persists_on_resave() {
    let env = TestEnv::new();
    env.user_configuration("browser.headless_shell = false\n");
    let proving_ground = ProvingGround::start(&env, 857).expect("the Proving ground starts");
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let nav_url = proving_ground.url("2.navigation.test", "/");

    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: the runtime starts");

    rt.block_on(async {
        let engine = real_collie_engine(RecordingGate::new());
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = RealRpcClient::connect(&dialer, "rust").await;

            // Run 1: open stealth Session with allow_runtime: true so page.lend() is permitted,
            // attach a real WebSocket CDP client, save WHILE actively attached (SessionState::Lent),
            // detach via cdp_endpoint.close, and save again after detach.
            let mut run1_settings = Map::new();
            run1_settings.insert(
                "browser".to_owned(),
                json!({ "access_mode": "stealth", "headless": true, "headless_shell": false }),
            );
            run1_settings.insert(
                "stealth".to_owned(),
                json!({
                    "fingerprint_method": "basic",
                    "human_input": false,
                    "allow_runtime": true
                }),
            );
            let run1_settings = proving_ground_settings(&proving_ground, run1_settings);
            client
                .call(
                    "run.start",
                    &json!({ "run_id": "lend-save-857", "settings": run1_settings }),
                )
                .await;
            let s1 = client
                .call("run.new_session", &json!({ "run_id": "lend-save-857" }))
                .await;
            let s1_id = s1["session_id"].as_str().unwrap().to_owned();
            let p1 = client
                .call("session.new_page", &json!({ "session_id": s1_id }))
                .await;
            let p1_id = p1["page_id"].as_str().unwrap().to_owned();
            client
                .call("page.goto", &json!({ "page_id": p1_id, "url": nav_url }))
                .await;

            let lent = client
                .call("page.lend", &json!({ "page_id": p1_id }))
                .await;
            let lend_url = lent["url"].as_str().unwrap().to_owned();
            let lend_auth = lent["headers"]["Authorization"].as_str().unwrap().to_owned();
            let endpoint_id = lent["cdp_endpoint_id"].as_str().unwrap().to_owned();

            // Actively attach over WebSocket while saving in SessionState::Lent.
            let mut ws = ws_connect_lend(&lend_url, &lend_auth).await;
            let targets = ws_cdp_call(&mut ws, 1, "Target.getTargets", json!({})).await;
            assert_eq!(
                targets["result"]["targetInfos"].as_array().unwrap().len(),
                1,
                "lent library attached to page: {targets}"
            );

            client
                .call(
                    "session.save_identity",
                    &json!({ "session_id": s1_id, "name": "lent-active-857" }),
                )
                .await;
            let listed_active = client.call("identity.list", &json!({})).await;
            assert!(
                listed_active["identities"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|item| item["name"] == "lent-active-857" && item["was_lent"] == true),
                "save while actively attached must record was_lent: true: {listed_active}"
            );

            // Detach library and close the lending endpoint, then save again after detach.
            drop(ws);
            client
                .call(
                    "cdp_endpoint.close",
                    &json!({ "cdp_endpoint_id": endpoint_id }),
                )
                .await;
            client
                .call(
                    "session.save_identity",
                    &json!({ "session_id": s1_id, "name": "lent-detached-857" }),
                )
                .await;
            let listed_detached = client.call("identity.list", &json!({})).await;
            assert!(
                listed_detached["identities"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|item| item["name"] == "lent-detached-857" && item["was_lent"] == true),
                "save after detach must record was_lent: true: {listed_detached}"
            );
            client
                .call("run.finish", &json!({ "run_id": "lend-save-857" }))
                .await;

            // Run 2: reuse "lent-active-857" in a stealth Run WITHOUT stealth.allow_runtime.
            // Re-save without re-lending and assert was_lent: true persists.
            let mut run2_settings = Map::new();
            run2_settings.insert(
                "browser".to_owned(),
                json!({ "access_mode": "stealth", "headless": true, "headless_shell": false }),
            );
            run2_settings.insert(
                "stealth".to_owned(),
                json!({ "fingerprint_method": "basic", "human_input": false }),
            );
            run2_settings.insert(
                "session".to_owned(),
                json!({ "source": { "kind": "saved_identity", "name": "lent-active-857" } }),
            );
            let run2_settings = proving_ground_settings(&proving_ground, run2_settings);
            client
                .call(
                    "run.start",
                    &json!({ "run_id": "reuse-lent-857", "settings": run2_settings }),
                )
                .await;
            let s2 = client
                .call("run.new_session", &json!({ "run_id": "reuse-lent-857" }))
                .await;
            let s2_id = s2["session_id"].as_str().unwrap().to_owned();
            // Re-save without calling page.lend() in Run 2.
            client
                .call(
                    "session.save_identity",
                    &json!({ "session_id": s2_id, "name": "lent-resaved-857" }),
                )
                .await;
            let listed_resaved = client.call("identity.list", &json!({})).await;
            assert!(
                listed_resaved["identities"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|item| item["name"] == "lent-resaved-857" && item["was_lent"] == true),
                "re-save without re-lending must preserve was_lent: true: {listed_resaved}"
            );
            let run2_report = client
                .call("run.finish", &json!({ "run_id": "reuse-lent-857" }))
                .await;

            assert!(
                run2_report["warnings"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|w| {
                        w["code"] == json!("stealth_runtime_allowed")
                            && w["sessions"]
                                .as_array()
                                .is_some_and(|s| s.iter().any(|id| id == &json!(s2_id)))
                    }),
                "expected stealth_runtime_allowed warning for lent reuse in Run 2: {run2_report}"
            );
            let prov2 = provenance_entries(env.home(), "reuse-lent-857");
            assert!(
                prov2.iter().any(|entry| {
                    entry["action"] == json!("saved_identity_reused")
                        && entry["name"] == json!("lent-active-857")
                        && entry["session_id"] == json!(s2_id)
                        && entry["was_lent"] == json!(true)
                        && entry["runtime_was_enabled"] == json!(true)
                }),
                "expected Provenance saved_identity_reused with was_lent & runtime_was_enabled: {prov2:?}"
            );

            // Run 3: reuse both "lent-detached-857" and "lent-resaved-857" without allow_runtime.
            let mut run3_settings = Map::new();
            run3_settings.insert(
                "browser".to_owned(),
                json!({ "access_mode": "stealth", "headless": true, "headless_shell": false }),
            );
            run3_settings.insert(
                "stealth".to_owned(),
                json!({ "fingerprint_method": "basic", "human_input": false }),
            );
            let run3_settings = proving_ground_settings(&proving_ground, run3_settings);
            client
                .call(
                    "run.start",
                    &json!({ "run_id": "reuse-resaved-857", "settings": run3_settings }),
                )
                .await;
            let s3a = client
                .call(
                    "run.new_session",
                    &json!({
                        "run_id": "reuse-resaved-857",
                        "source": { "kind": "saved_identity", "name": "lent-detached-857" }
                    }),
                )
                .await;
            let detached_reused_id = s3a["session_id"].as_str().unwrap().to_owned();
            let s3b = client
                .call(
                    "run.new_session",
                    &json!({
                        "run_id": "reuse-resaved-857",
                        "source": { "kind": "saved_identity", "name": "lent-resaved-857" }
                    }),
                )
                .await;
            let resaved_reused_id = s3b["session_id"].as_str().unwrap().to_owned();
            let run3_report = client
                .call("run.finish", &json!({ "run_id": "reuse-resaved-857" }))
                .await;

            let run3_warnings = run3_report["warnings"].as_array().unwrap();
            assert!(
                run3_warnings.iter().any(|w| {
                    w["code"] == json!("stealth_runtime_allowed")
                        && w["sessions"]
                            .as_array()
                            .is_some_and(|s| s.iter().any(|id| id == &json!(detached_reused_id)))
                }),
                "expected stealth_runtime_allowed for lent-detached-857: {run3_report}"
            );
            assert!(
                run3_warnings.iter().any(|w| {
                    w["code"] == json!("stealth_runtime_allowed")
                        && w["sessions"]
                            .as_array()
                            .is_some_and(|s| s.iter().any(|id| id == &json!(resaved_reused_id)))
                }),
                "expected stealth_runtime_allowed for lent-resaved-857: {run3_report}"
            );

            let prov3 = provenance_entries(env.home(), "reuse-resaved-857");
            assert!(
                prov3.iter().any(|entry| {
                    entry["action"] == json!("saved_identity_reused")
                        && entry["name"] == json!("lent-detached-857")
                        && entry["was_lent"] == json!(true)
                        && entry["runtime_was_enabled"] == json!(true)
                }),
                "expected Provenance for lent-detached-857: {prov3:?}"
            );
            assert!(
                prov3.iter().any(|entry| {
                    entry["action"] == json!("saved_identity_reused")
                        && entry["name"] == json!("lent-resaved-857")
                        && entry["was_lent"] == json!(true)
                        && entry["runtime_was_enabled"] == json!(true)
                }),
                "expected Provenance for lent-resaved-857: {prov3:?}"
            );

            let audits = audit_entries(env.home());
            assert!(
                audits.iter().any(|entry| {
                    entry["kind"] == json!("saved_identity_reused")
                        && entry["details"]["name"] == json!("lent-active-857")
                        && entry["details"]["was_lent"] == json!(true)
                }),
                "expected Audit saved_identity_reused.was_lent for lent-active-857: {audits:?}"
            );
            assert!(
                audits.iter().any(|entry| {
                    entry["kind"] == json!("saved_identity_reused")
                        && entry["details"]["name"] == json!("lent-detached-857")
                        && entry["details"]["was_lent"] == json!(true)
                }),
                "expected Audit saved_identity_reused.was_lent for lent-detached-857: {audits:?}"
            );
            assert!(
                audits.iter().any(|entry| {
                    entry["kind"] == json!("saved_identity_reused")
                        && entry["details"]["name"] == json!("lent-resaved-857")
                        && entry["details"]["was_lent"] == json!(true)
                }),
                "expected Audit saved_identity_reused.was_lent for lent-resaved-857: {audits:?}"
            );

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

/// Importing from an uploaded `state_file` body and exporting clear-text
/// `storageState` on a single-user engine need no passkey and record the
/// clear-text export in the Audit log with `clear_text: true` and `domains`
/// (ADR 0056; ticket #1075).
/// Covers: `story:12-91`, `story:12-92`, `operation:identity.import`, `operation:identity.export_storage_state`
#[test]
fn state_file_upload_import_and_clear_text_export_audit() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let mut canaries = Canaries::new(env.seed());
    let cookie_canary = canaries.plant(SecretKind::TypedPassword).value().to_owned();
    let engine = real_collie_engine(RecordingGate::new());

    let upload_body = serde_json::to_string(&json!({
        "cookies": [{
            "name": "uploaded_tok",
            "value": cookie_canary,
            "domain": "shop.test",
            "path": "/",
            "expires": -1,
            "httpOnly": true,
            "secure": false,
            "sameSite": "Lax"
        }],
        "origins": []
    }))
    .unwrap();

    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: the runtime starts");
    rt.block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut cli = RealRpcClient::connect(&dialer, "cli").await;
            let imported = cli
                .call(
                    "identity.import",
                    &json!({
                        "name": "uploaded-shop",
                        "source": {
                            "kind": "state_file",
                            "upload": upload_body,
                            "format": "storage_state",
                        }
                    }),
                )
                .await;
            assert_eq!(imported["name"], "uploaded-shop");
            assert_eq!(imported["cookie_count"], 1);

            let exported = cli
                .call(
                    "identity.export_storage_state",
                    &json!({ "name": "uploaded-shop" }),
                )
                .await;
            let state: Value =
                serde_json::from_str(exported["storage_state"].as_str().unwrap()).unwrap();
            assert_eq!(state["cookies"][0]["name"], "uploaded_tok");
            assert_eq!(state["cookies"][0]["value"], cookie_canary);
            cli.close().await;
        };
        let deps = dependencies(env.home(), &cache, Clock::system());
        let (ended, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            driver
        );
        ended.unwrap();
    });

    let exported_audits: Vec<Value> = audit_entries(env.home())
        .into_iter()
        .filter(|entry| entry["kind"] == json!("saved_identity_exported"))
        .collect();
    assert_eq!(exported_audits.len(), 1, "{exported_audits:?}");
    let details = &exported_audits[0]["details"];
    assert_eq!(details["format"], "storage_state");
    assert_eq!(details["clear_text"], true);
    assert_eq!(details["domains"], json!(["shop.test"]));
}
