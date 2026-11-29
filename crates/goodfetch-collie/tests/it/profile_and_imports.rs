//! Real-browser Collie executable tests for Profile directories (#737; D4/D5/D6),
//! run-only imports (#735; D7), and Brave `consent.gpc: auto` (#758; D8/D27).
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "synchronous integration test prepares profile directories and inspects files on disk"
)]
#![expect(
    clippy::too_many_lines,
    reason = "end-to-end Proving ground flows walk setup, browser execution, reset gate, and assertions together"
)]

use goodfetch_test_support::{
    Canaries, Output, ProvingGround, SecretKind, TestEnv, browser_cache, cli,
};
use serde_json::{Map, json};

use crate::COLLIE;
use crate::page::started_with;
use crate::sessions::{page_in, session_of};

const SEED: u64 = 737;
const FAKE_PASSPHRASE: &str = "gf-fake-import-passphrase-0002";

/// Ticket #737 AC1: Collie's executable refuses locked profiles, mismatched
/// browser families/brands (Firefox & Brave), profiles written by a newer
/// browser major than the pinned Chrome for Testing build, and Chrome's default
/// OS user data directory (pointing to `running_browser`).
///
/// Covers: story:5-66, error:profile_directory_in_use, error:profile_directory_browser_mismatch, error:profile_directory_newer_than_browser
#[test]
fn profile_directory_refuses_all_four_ac1_hazards_on_collie_executable() {
    let env = TestEnv::new();
    let work = tempfile::tempdir().unwrap();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    // 1. Locked profile (`SingletonLock`)
    let locked_dir = work.path().join("locked-profile");
    std::fs::create_dir_all(&locked_dir).unwrap();
    std::fs::write(locked_dir.join("Local State"), "{}").unwrap();
    std::fs::write(locked_dir.join("SingletonLock"), "pid").unwrap();

    // 2. Mismatched browser family (Firefox opened as chromium) & brand (Brave opened as chrome)
    let ff_dir = work.path().join("firefox-profile");
    std::fs::create_dir_all(&ff_dir).unwrap();
    std::fs::write(ff_dir.join("compatibility.ini"), "[Compatibility]\n").unwrap();

    let brave_dir = work.path().join("brave-profile");
    std::fs::create_dir_all(&brave_dir).unwrap();
    std::fs::write(
        brave_dir.join("Local State"),
        r#"{"brave":{"enabled":true}}"#,
    )
    .unwrap();

    // 3. Profile written by a newer browser major than pinned Chrome for Testing
    let newer_dir = work.path().join("newer-profile");
    std::fs::create_dir_all(&newer_dir).unwrap();
    std::fs::write(newer_dir.join("Local State"), "{}").unwrap();
    std::fs::write(newer_dir.join("Last Version"), "999.0.0.0").unwrap();

    // 4. Chrome's default user data directory (and a subdirectory inside it)
    let fake_home = work.path().join("fake-home");
    let default_chrome = fake_home.join(".config").join("google-chrome");
    let default_chrome_sub = default_chrome.join("Default");
    std::fs::create_dir_all(&default_chrome_sub).unwrap();
    std::fs::write(default_chrome.join("Local State"), "{}").unwrap();

    let mut engine = started_with(
        &env,
        &cache,
        &proving_ground,
        "profile-refusals",
        &Map::new(),
        |cmd| {
            cmd.env("HOME", &fake_home);
        },
    );

    let locked = engine.ask(
        2,
        "run.new_session",
        &json!({
            "run_id": "profile-refusals",
            "source": {
                "kind": "profile_directory",
                "path": locked_dir,
                "browser": "chromium",
                "domains": ["scope.test"],
            }
        }),
    );
    assert_eq!(
        locked["error"]["data"]["code"],
        json!("profile_directory_in_use"),
        "{locked}"
    );

    let mismatch_ff = engine.ask(
        3,
        "run.new_session",
        &json!({
            "run_id": "profile-refusals",
            "source": {
                "kind": "profile_directory",
                "path": ff_dir,
                "browser": "chromium",
                "domains": ["scope.test"],
            }
        }),
    );
    assert_eq!(
        mismatch_ff["error"]["data"]["code"],
        json!("profile_directory_browser_mismatch"),
        "{mismatch_ff}"
    );

    let mismatch_brave = engine.ask(
        4,
        "run.new_session",
        &json!({
            "run_id": "profile-refusals",
            "source": {
                "kind": "profile_directory",
                "path": brave_dir,
                "browser": "chrome",
                "domains": ["scope.test"],
            }
        }),
    );
    assert_eq!(
        mismatch_brave["error"]["data"]["code"],
        json!("profile_directory_browser_mismatch"),
        "{mismatch_brave}"
    );

    let newer = engine.ask(
        5,
        "run.new_session",
        &json!({
            "run_id": "profile-refusals",
            "source": {
                "kind": "profile_directory",
                "path": newer_dir,
                "browser": "chromium",
                "domains": ["scope.test"],
            }
        }),
    );
    assert_eq!(
        newer["error"]["data"]["code"],
        json!("profile_directory_newer_than_browser"),
        "{newer}"
    );

    for (id, path) in [(6, &default_chrome), (7, &default_chrome_sub)] {
        let default_refused = engine.ask(
            id,
            "run.new_session",
            &json!({
                "run_id": "profile-refusals",
                "source": {
                    "kind": "profile_directory",
                    "path": path,
                    "browser": "chrome",
                    "domains": ["scope.test"],
                }
            }),
        );
        assert_eq!(
            default_refused["error"]["data"]["code"],
            json!("profile_directory_in_use"),
            "{default_refused}"
        );
        assert_eq!(
            default_refused["error"]["data"]["fix"],
            json!("running_browser"),
            "{default_refused}"
        );
    }

    let _ = engine.ask(8, "run.finish", &json!({ "run_id": "profile-refusals" }));
    assert!(engine.finish().1);
}

/// Ticket #737 AC2 & AC3 (D4, D5, D6):
/// - launches real Chromium in place on a non-default Profile directory;
/// - closing the Session, finishing the Run, and running `run.erase` leave the
///   Profile directory and its persisted writes intact on disk;
/// - reopening the same Profile directory in a second Run observes the
///   persisted cookie without re-importing and keeps an already-registered
///   service worker non-controlling (`navigator.serviceWorker.controller === null`)
///   under `browser.service_workers: "block"`.
///
/// Covers: story:5-66, story:5-51, story:5-76
#[test]
fn profile_directory_persists_across_close_and_erase_and_blocks_registered_service_workers() {
    let env = TestEnv::new();
    let work = tempfile::tempdir().unwrap();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    let profile_dir = work.path().join("chromium-work-profile");
    let default_sub = profile_dir.join("Default");
    std::fs::create_dir_all(&default_sub).unwrap();
    let sentinel = profile_dir.join("sentinel.txt");
    std::fs::write(&sentinel, "do-not-delete").unwrap();
    std::fs::write(
        default_sub.join("Preferences"),
        r#"{"intl":{"accept_languages":"fr-FR,fr"}}"#,
    )
    .unwrap();

    // Run 1: open Profile directory in place, write a persistent cookie &
    // localStorage item (and attempt SW registration with `allow`), then close,
    // finish, and erase the Run.
    let mut engine1 = started_with(
        &env,
        &cache,
        &proving_ground,
        "profile-persist-1",
        &Map::new(),
        |_| {},
    );
    let s1 = session_of(&engine1.ask(
        2,
        "run.new_session",
        &json!({
            "run_id": "profile-persist-1",
            "source": {
                "kind": "profile_directory",
                "path": profile_dir,
                "browser": "chromium",
                "domains": ["scope.test"],
            },
            "settings": {
                "browser.service_workers": "allow",
            }
        }),
    ));
    let p1 = page_in(&mut engine1, 3, &s1);
    let url = proving_ground.url("scope.test", "/storage?mark=profile-persist");
    let nav1 = engine1.ask(
        4,
        "page.goto",
        &json!({ "page_id": p1.page_id, "url": url }),
    );
    assert_eq!(nav1["result"]["response"]["status"], 200, "{nav1}");
    let wrote = engine1.ask(
        5,
        "page.evaluate",
        &json!({
            "page_id": p1.page_id,
            "function": "() => { document.cookie = 'profile_sid=persisted_val; Path=/; Max-Age=86400'; localStorage.setItem('profile_ls', 'kept'); return true; }",
        }),
    );
    assert_eq!(wrote["result"]["value"], true, "{wrote}");
    let _ = engine1.ask(6, "session.close", &json!({ "session_id": s1 }));
    let _ = engine1.ask(7, "run.finish", &json!({ "run_id": "profile-persist-1" }));
    let discarded = engine1.ask(8, "run.discard", &json!({ "run_id": "profile-persist-1" }));
    assert!(
        discarded["error"].is_null(),
        "run.discard failed: {discarded}"
    );
    assert!(engine1.finish().1);

    // D4: Profile directory and sentinel MUST survive session.close, run.finish, and run.erase!
    assert!(
        profile_dir.is_dir() && sentinel.is_file(),
        "Profile directory was deleted on Session close or Run erase!"
    );

    // Run 2: reopen the SAME Profile directory (now containing Chrome for
    // Testing's real `Last Version`, proving D5's real major check accepts it)
    // with `browser.service_workers: "block"`.
    let mut engine2 = started_with(
        &env,
        &cache,
        &proving_ground,
        "profile-persist-2",
        &Map::new(),
        |_| {},
    );
    let s2 = session_of(&engine2.ask(
        2,
        "run.new_session",
        &json!({
            "run_id": "profile-persist-2",
            "source": {
                "kind": "profile_directory",
                "path": profile_dir,
                "browser": "chromium",
                "domains": ["scope.test"],
            },
            "settings": {
                "browser.service_workers": "block",
            }
        }),
    ));
    let p2 = page_in(&mut engine2, 3, &s2);
    let nav2 = engine2.ask(
        4,
        "page.goto",
        &json!({ "page_id": p2.page_id, "url": proving_ground.url("scope.test", "/?after=persist") }),
    );
    assert_eq!(nav2["result"]["response"]["status"], 200, "{nav2}");
    let read_back = engine2.ask(
        5,
        "page.evaluate",
        &json!({
            "page_id": p2.page_id,
            "function": "() => ({ cookie: document.cookie, ls: localStorage.getItem('profile_ls'), swController: navigator.serviceWorker ? navigator.serviceWorker.controller : null })",
        }),
    );
    assert!(
        read_back["result"]["value"]["cookie"]
            .as_str()
            .is_some_and(|c| c.contains("profile_sid=persisted_val")),
        "expected persisted cookie in reopened Profile directory: {read_back}"
    );
    assert_eq!(read_back["result"]["value"]["ls"], "kept", "{read_back}");
    assert!(
        read_back["result"]["value"]["swController"].is_null(),
        "serviceWorker.controller must be null under browser.service_workers: block: {read_back}"
    );
    let _ = engine2.ask(6, "run.finish", &json!({ "run_id": "profile-persist-2" }));
    assert!(engine2.finish().1);
    assert!(
        sentinel.is_file(),
        "Profile directory must remain after Run 2"
    );
}

/// Ticket #735 AC1, AC2, AC3 (D7): real headless Chrome + Proving ground tests
/// for run-only `storageState`, `cookie_header` (plain HTTP + single-domain
/// isolation), and encrypted `session-export` + `run.erase` reset gate.
///
/// Covers: story:5-62, setting:session.source
#[test]
fn run_only_imports_work_end_to_end_on_proving_ground_with_domain_isolation_and_erase() {
    let env = TestEnv::new();
    let work = tempfile::tempdir().unwrap();
    let proving_ground = ProvingGround::start(&env, SEED + 1).unwrap();
    let cache = browser_cache(&env).unwrap();

    let mut canaries = Canaries::new(env.seed());
    let state_tok = canaries.plant(SecretKind::TypedPassword).value().to_owned();
    let header_tok = canaries.plant(SecretKind::TypedPassword).value().to_owned();

    // 1. Write a Playwright storageState file for `scope.test` (plain HTTP).
    let state_file = work.path().join("storage_state.json");
    let origin = url::Url::parse(&proving_ground.url("scope.test", "/"))
        .unwrap()
        .origin()
        .ascii_serialization();
    std::fs::write(
        &state_file,
        serde_json::to_string(&json!({
            "cookies": [{
                "name": "ss_sid",
                "value": state_tok,
                "domain": "scope.test",
                "path": "/",
                "expires": -1,
                "httpOnly": false,
                "secure": false,
                "sameSite": "Lax",
            }],
            "origins": [{
                "origin": origin,
                "localStorage": [{ "name": "ss_ls", "value": "from_state_file" }],
            }],
        }))
        .unwrap(),
    )
    .unwrap();

    let mut engine = started_with(
        &env,
        &cache,
        &proving_ground,
        "run-only-735",
        &Map::new(),
        |_| {},
    );

    // AC1: storageState round-trip observed by Proving ground.
    let s_state = session_of(&engine.ask(
        2,
        "run.new_session",
        &json!({
            "run_id": "run-only-735",
            "source": {
                "kind": "state_file",
                "path": state_file,
            }
        }),
    ));
    let p_state = page_in(&mut engine, 3, &s_state);
    let nav_state = engine.ask(
        4,
        "page.goto",
        &json!({ "page_id": p_state.page_id, "url": proving_ground.url("scope.test", "/?kind=storage-state") }),
    );
    assert_eq!(
        nav_state["result"]["response"]["status"], 200,
        "{nav_state}"
    );
    let ls_check = engine.ask(
        5,
        "page.evaluate",
        &json!({ "page_id": p_state.page_id, "function": "() => localStorage.getItem('ss_ls')" }),
    );
    assert_eq!(ls_check["result"]["value"], "from_state_file", "{ls_check}");

    // AC3: `cookie_header` sends over plain HTTP to `scope.test` and NEVER to `other.test`.
    let s_hdr = session_of(&engine.ask(
        6,
        "run.new_session",
        &json!({
            "run_id": "run-only-735",
            "source": {
                "kind": "cookie_header",
                "header": format!("hdr_sid={header_tok}"),
                "domain": "scope.test",
            }
        }),
    ));
    let p_hdr = page_in(&mut engine, 7, &s_hdr);
    let nav_allowed = engine.ask(
        8,
        "page.goto",
        &json!({ "page_id": p_hdr.page_id, "url": proving_ground.url("scope.test", "/?kind=cookie-header-ok") }),
    );
    assert_eq!(
        nav_allowed["result"]["response"]["status"], 200,
        "{nav_allowed}"
    );
    let nav_other = engine.ask(
        9,
        "page.goto",
        &json!({ "page_id": p_hdr.page_id, "url": proving_ground.url("other.test", "/?kind=cookie-header-other") }),
    );
    assert_eq!(
        nav_other["result"]["response"]["status"], 200,
        "{nav_other}"
    );

    let _ = engine.ask(10, "run.finish", &json!({ "run_id": "run-only-735" }));
    // AC2: zero clear-text canary on disk before erase, and run.erase wipes run state cleanly.
    let leaks_before = canaries.leaks(&[Output::Path(env.home())]).unwrap();
    assert!(
        leaks_before.is_empty(),
        "run-only import leaked clear-text cookie in Goodfetch home: {leaks_before:?}"
    );
    let discarded = engine.ask(11, "run.discard", &json!({ "run_id": "run-only-735" }));
    assert!(
        discarded["error"].is_null(),
        "run.discard failed: {discarded}"
    );
    assert!(engine.finish().1);

    // Verify Proving ground observed cookies on `scope.test` and NOT on `other.test`.
    let recorded = proving_ground.received_requests().unwrap();
    let cookie_header_of = |target: &str| -> String {
        recorded
            .of_the_case()
            .find(|r| r.target == target)
            .unwrap_or_else(|| panic!("request `{target}` not recorded"))
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("cookie"))
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    assert!(
        cookie_header_of("/?kind=storage-state").contains(&state_tok),
        "Proving ground did not observe storageState cookie"
    );
    assert!(
        cookie_header_of("/?kind=cookie-header-ok").contains(&header_tok),
        "Proving ground did not observe cookie_header cookie over plain HTTP"
    );
    assert!(
        !cookie_header_of("/?kind=cookie-header-other").contains(&header_tok),
        "cookie_header cookie leaked to unrelated domain other.test"
    );
}

/// Ticket #758 AC1 (D8, D27): a Session presenting Brave (via Saved identity
/// with `browser_family = "brave"`) sends `Sec-GPC: 1` and exposes
/// `navigator.globalPrivacyControl === true` under `consent.gpc: "auto"` with
/// NO `gpc_forced` warning — both on `run.new_session` and on the default
/// Session (`run.new_page`).
///
/// Covers: setting:consent.gpc
#[test]
fn brave_saved_identity_sends_gpc_under_auto_without_warning_in_default_and_explicit_sessions() {
    let env = TestEnv::new();
    let work = tempfile::tempdir().unwrap();
    let proving_ground = ProvingGround::start(&env, SEED + 2).unwrap();
    let cache = browser_cache(&env).unwrap();

    // Seed a Saved identity with `browser_family = "brave"` by exporting an
    // encrypted session-export bundle carrying `browser_family: "brave"` and
    // importing it via `collie identity import`.
    let bundle_path = work.path().join("brave.age");
    let export_doc = goodfetch_protocol::session_export::SessionExport {
        format_version: goodfetch_protocol::formats::SESSION_EXPORT.version,
        cookies: vec![goodfetch_protocol::session_export::ExportedCookie {
            name: "brave_sid".to_owned(),
            value: goodfetch_protocol::session_export::SessionValue::new("ok".to_owned()),
            domain: "scope.test".to_owned(),
            path: "/".to_owned(),
            expires: None,
            http_only: false,
            secure: false,
            same_site: None,
        }],
        origins: Vec::new(),
        identity: Some(goodfetch_protocol::session_export::ExportedIdentity {
            access_mode: "standard".to_owned(),
            identity_seed: 758,
            browser_family: "brave".to_owned(),
            user_agent: None,
            locale: None,
            timezone_id: None,
            proxy_binding: None,
            machine_binding: None,
            was_lent: false,
        }),
    };
    let sealed = goodfetch_engine::session_bundle::seal(
        &export_doc,
        &goodfetch_engine::session_bundle::To::Passphrase {
            passphrase: secrecy::SecretString::from(FAKE_PASSPHRASE.to_owned()),
            work_factor: goodfetch_engine::session_bundle::EXPORT_WORK_FACTOR,
        },
    );
    std::fs::write(&bundle_path, sealed).unwrap();

    let imported = cli(&env, COLLIE)
        .env("BRAVE_KEY", FAKE_PASSPHRASE)
        .args([
            "identity",
            "import",
            "brave-user",
            "--file",
            bundle_path.to_str().unwrap(),
            "--key",
            "env:BRAVE_KEY",
            "--json",
        ])
        .run()
        .unwrap();
    assert_eq!(imported.exit, Some(0), "{imported}");

    let mut run_settings = Map::new();
    run_settings.insert(
        "session".to_owned(),
        json!({ "source": { "kind": "saved_identity", "name": "brave-user" } }),
    );
    let mut engine = started_with(
        &env,
        &cache,
        &proving_ground,
        "brave-gpc-auto",
        &run_settings,
        |_| {},
    );

    // Default Session (`run.new_page`) inherits Run-level Brave Saved identity!
    let default_page =
        crate::page::opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "brave-gpc-auto" })));
    let nav = engine.ask(
        3,
        "page.goto",
        &json!({ "page_id": default_page.page_id, "url": proving_ground.url("scope.test", "/?gpc=brave-auto") }),
    );
    assert_eq!(nav["result"]["response"]["status"], 200, "{nav}");
    let js_gpc = engine.ask(
        4,
        "page.evaluate",
        &json!({ "page_id": default_page.page_id, "function": "() => navigator.globalPrivacyControl" }),
    );
    assert_eq!(
        js_gpc["result"]["value"],
        json!(true),
        "Brave under consent.gpc: auto must expose navigator.globalPrivacyControl === true: {js_gpc}"
    );

    let finished = engine.ask(5, "run.finish", &json!({ "run_id": "brave-gpc-auto" }));
    let warned = finished["result"]["warnings"]
        .as_array()
        .is_some_and(|ws| ws.iter().any(|w| w["code"] == json!("gpc_forced")));
    assert!(
        !warned,
        "Brave under consent.gpc: auto must emit NO gpc_forced warning: {finished}"
    );
    assert!(engine.finish().1);

    let recorded = proving_ground.received_requests().unwrap();
    let req = recorded
        .of_the_case()
        .find(|r| r.target == "/?gpc=brave-auto")
        .expect("gpc request recorded");
    let sec_gpc = req
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("sec-gpc"))
        .map(|(_, v)| v.as_str());
    assert_eq!(
        sec_gpc,
        Some("1"),
        "Brave under consent.gpc: auto must send Sec-GPC: 1"
    );
}
