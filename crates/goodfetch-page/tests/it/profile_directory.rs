//! Profile directory used in place (ADR 0056; ticket #737) against pinned real
//! Chrome for Testing on the local Proving ground:
//! - opens a clean Chromium Profile directory in place, keeps it intact after
//!   close/finish, enables service-worker blocking when
//!   `browser.service_workers: block`, and refuses `session.save_identity`
//!   with `session_not_savable` naming `state_file`;
//! - refuses `page.local_storage` and `page.session_storage` on an origin
//!   outside the Session source's bound `domains` with `domain_not_allowed`.
#![expect(
    clippy::disallowed_methods,
    reason = "real Chrome for Testing runs in real time against the local Proving ground (ADR 0060)"
)]
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use goodfetch_engine::clock::Clock;
use goodfetch_engine::transport::{self, Network};
use goodfetch_protocol::home::RUN_TRACE_CDP_COMMANDS;
use goodfetch_recording_gate::RecordingGate;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{ProvingGround, TestEnv, browser_cache};
use serde_json::{Map, json};

use crate::handler_page::{
    RealRpcClient, dependencies, proving_ground_settings, real_collie_engine,
};

const RUN: &str = "profile-directory";

/// Covers: story:5-66, story:5-51, story:5-76, operation:session.save_identity, error:session_not_savable
#[test]
fn profile_directory_opens_in_place_blocks_workers_refuses_save_and_stays_intact() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let profile = tempfile::tempdir().unwrap();
    let marker = profile.path().join("Default").join("Preferences");
    std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
    std::fs::write(&marker, r#"{"intl":{"accept_languages":"en-US"}}"#).unwrap();
    std::fs::write(profile.path().join("Last Version"), "135.0.0.0").unwrap();

    let engine = real_collie_engine(RecordingGate::new());
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: the runtime starts");

    rt.block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = RealRpcClient::connect(&dialer, "rust").await;
            client
                .call(
                    "run.start",
                    &json!({
                        "run_id": RUN,
                        "settings": { "browser": { "cdp_command_log": true } }
                    }),
                )
                .await;

            // Open a Session on the prepared Profile directory with service workers blocked.
            let session = client
                .call(
                    "run.new_session",
                    &json!({
                        "run_id": RUN,
                        "source": {
                            "kind": "profile_directory",
                            "path": profile.path(),
                            "browser": "chromium",
                            "domains": ["navigation.test"],
                        },
                        "settings": {
                            "browser.service_workers": "block",
                        }
                    }),
                )
                .await;
            let session_id = session["session_id"].as_str().unwrap().to_owned();

            // Opening a page launches real Chrome on the profile directory and enables Fetch interception.
            client
                .call("session.new_page", &json!({ "session_id": session_id }))
                .await;
            let cdp_log = std::fs::read_to_string(
                HomeLayout::of(env.home()).run_trace(RUN, RUN_TRACE_CDP_COMMANDS),
            )
            .unwrap_or_default();
            assert!(
                cdp_log.contains("Fetch.enable"),
                "expected Fetch.enable in CDP log when browser.service_workers: block"
            );

            // session.save_identity is refused with session_not_savable naming state_file.
            let refused = client
                .ask(
                    "session.save_identity",
                    &json!({ "session_id": session_id, "name": "work" }),
                )
                .await;
            assert_eq!(
                refused["error"]["data"]["code"],
                json!("session_not_savable"),
                "{refused}"
            );
            assert_eq!(
                refused["error"]["data"]["alternative"],
                json!("state_file"),
                "{refused}"
            );

            client
                .call("session.close", &json!({ "session_id": session_id }))
                .await;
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

    // Profile directory and its files remain intact after Session close & Run finish.
    assert!(marker.exists(), "profile directory was modified or deleted");
}

/// D33: `page.local_storage` and `page.session_storage` refuse origins outside
/// the Session source's bound `domains` with `domain_not_allowed` (ADR 0092;
/// ticket #746).
///
/// Covers: operation:page.local_storage, operation:page.session_storage, error:domain_not_allowed
#[test]
fn page_web_storage_refuses_origin_outside_bound_source_domains() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 737).expect("the Proving ground starts");
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let profile = tempfile::tempdir().unwrap();
    let marker = profile.path().join("Default").join("Preferences");
    std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
    std::fs::write(&marker, "{}").unwrap();

    let engine = real_collie_engine(RecordingGate::new());
    let settings = proving_ground_settings(&proving_ground, Map::new());
    let other_url = proving_ground.url("2.navigation.test", "/");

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
                            "kind": "profile_directory",
                            "path": profile.path(),
                            "browser": "chromium",
                            "domains": ["access.test"],
                        }
                    }),
                )
                .await;
            let session_id = session["session_id"].as_str().unwrap().to_owned();
            let page = client
                .call("session.new_page", &json!({ "session_id": session_id }))
                .await;
            let page_id = page["page_id"].as_str().unwrap().to_owned();

            // Verify navigation to `2.navigation.test` (outside bound `access.test`) is refused.
            let nav_refused = client
                .ask(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": other_url }),
                )
                .await;
            assert_eq!(
                nav_refused["error"]["data"]["code"],
                json!("domain_not_allowed"),
                "page.goto outside bound domains must fail: {nav_refused}"
            );

            // On the unbound `about:blank` page, `page.local_storage` and `page.session_storage`
            // are refused with `domain_not_allowed`.
            for op in ["page.local_storage", "page.session_storage"] {
                let refused = client
                    .ask(
                        op,
                        &json!({
                            "page_id": page_id,
                            "action": { "kind": "items" },
                        }),
                    )
                    .await;
                assert_eq!(
                    refused["error"]["data"]["code"],
                    json!("domain_not_allowed"),
                    "{op} must fail with domain_not_allowed: {refused}"
                );
            }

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
}
