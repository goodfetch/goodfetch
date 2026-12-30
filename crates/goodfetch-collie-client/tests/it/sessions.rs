//! A program's Sessions through the client crate (ADRs 0092 and 0078): the
//! corpus's script of the `sessions-open-from-their-source` client
//! conformance case, which the TypeScript and Python SDKs play too, with
//! the Scripted engine as the Daemon. `run.new_session` sends its `source`
//! beside its `settings`, each Session's pages are its own, and closing one
//! closes its pages while the others open pages still. The script fails on
//! a message it does not expect and on a step left unused, so its clean
//! exit says the crate sent exactly what it holds. This is Rust's `daemon`
//! mode play. So is the `a-page-reaches-its-session` case's: each page
//! reaches its Session without a call, the Run's pages sharing its default
//! one.

use goodfetch_collie_client::settings::{Settings, browser};
use goodfetch_collie_client::transport::{Endpoint, Network};
use goodfetch_collie_client::{ClientConnection, ConnectionRuntime, Error, ErrorCode};
use goodfetch_conformance::{ClientCaseRun, RustMode};
use goodfetch_protocol::catalog::ErrorGroup;
use goodfetch_protocol::connection::DaemonEndpoint;
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::settings::session_source::SessionSource;
use goodfetch_protocol::settings::{SettingInvalidDetails, SettingsLayer};
use goodfetch_test_support::{TestEnv, case_logs};

use crate::scripted_daemon::{daemon_hello, scripted_daemon};
use crate::start::failure;

const SHOP_URL: &str = "https://shop.test/";

/// What the script's refused calls failed with, in its order.
struct Refused {
    /// The closed Session's page's `goto`, then the Session's `new_page`.
    after_close: [Error; 2],
    /// A Session whose `cdp_url` source names `www.example.com` in
    /// `domains`.
    not_registrable: Error,
}

/// Plays the script's calls on a Connection to the Daemon at `endpoint`.
async fn play(endpoint: DaemonEndpoint) -> Refused {
    let (connection, _said) = ClientConnection::open(
        ConnectionRuntime::driven(tokio::runtime::Handle::current()),
        &Network::Os,
        &Endpoint::Daemon(endpoint),
        daemon_hello(),
    )
    .await
    .unwrap();
    let run = connection.start().await.unwrap();
    let saved = run
        .new_session()
        .source(Some(SessionSource::SavedIdentity {
            name: "shop".to_owned(),
        }))
        .settings(Settings::new().set(browser::ACCESS_MODE, browser::AccessMode::Standard))
        .await
        .unwrap();
    let saved_page = saved.new_page().await.unwrap();
    let fresh = run.new_session().source(None).await.unwrap();
    // Each page is held to the Connection's close: dropping an unclosed
    // value would send its close (ADR 0078).
    let fresh_page = fresh.new_page().await.unwrap();

    saved.close().await.unwrap();
    let after_close = [
        failure(saved_page.goto(SHOP_URL).await),
        failure(saved.new_page().await),
    ];
    let fresh_second_page = fresh.new_page().await.unwrap();
    let run_page = run.new_page().await.unwrap();
    let not_registrable = failure(
        run.new_session()
            .source(Some(SessionSource::CdpUrl {
                url: "http://127.0.0.1:9222".to_owned(),
                headers: None,
                domains: Some(vec!["www.example.com".to_owned()]),
                exclusive: None,
            }))
            .await,
    );
    run.finish().await.unwrap();
    connection.close().await.unwrap();
    drop((fresh_page, fresh_second_page, run_page));
    Refused {
        after_close,
        not_registrable,
    }
}

/// The `sessions-open-from-their-source` client conformance case, played
/// by the Scripted engine's Daemon: a Session opens from a Saved identity
/// under its own Access mode and another fresh, each opening its own page;
/// the closed one's page and the Session itself refuse with `closed`, while
/// the other and the Run's default Session open pages still; a `cdp_url`
/// source whose `domains` names a host, not its registrable domain, fails
/// with `setting_invalid` whose fix names the registrable domain.
/// Covers: story:11-92
#[test]
fn sessions_open_from_their_source_and_close_with_their_pages() {
    let _case = ClientCaseRun::start(
        case_logs().as_deref(),
        "sessions-open-from-their-source",
        RustMode::Daemon,
    )
    .unwrap();
    let env = TestEnv::new();
    let (process, endpoint) = scripted_daemon(&env, "run/sessions-open-from-their-source.json");
    let refused = goodfetch_test_support::real_time_runtime().block_on(play(endpoint));

    for error in &refused.after_close {
        assert_eq!(
            (error.code(), error.group()),
            (ErrorCode::CLOSED, ErrorGroup::Program),
            "{error:?}"
        );
    }
    let error = &refused.not_registrable;
    assert_eq!(
        (error.code(), error.group(), error.retryable()),
        (ErrorCode::SETTING_INVALID, ErrorGroup::Program, false)
    );
    assert_eq!(error.fix(), Some("Give `example.com` in `domains`"));
    let details = error.details::<SettingInvalidDetails>().unwrap();
    assert_eq!(
        (details.key.as_str(), details.layer, details.reason.as_str()),
        (
            "session.source",
            Some(SettingsLayer::Run),
            "`www.example.com` in `domains` is no registrable domain, whose is `example.com`",
        )
    );
    assert!(
        process.child().wait().unwrap().success(),
        "the Scripted engine played its script whole"
    );
}

/// What the `a-page-reaches-its-session` play saw, in its order.
struct Reached {
    /// The IDs of the Sessions the Run's two pages, then the page of the
    /// program's own Session, reach.
    sessions: [SessionId; 3],
    /// The second page's `goto` once the default Session is closed.
    after_close: Error,
    /// The `run.new_page` sent once the default Session is closed.
    reopened: Error,
}

/// Plays the `a-page-reaches-its-session` script's calls on a Connection
/// to the Daemon at `endpoint`.
async fn play_reached(endpoint: DaemonEndpoint) -> Reached {
    let (connection, _said) = ClientConnection::open(
        ConnectionRuntime::driven(tokio::runtime::Handle::current()),
        &Network::Os,
        &Endpoint::Daemon(endpoint),
        daemon_hello(),
    )
    .await
    .unwrap();
    let run = connection.start().await.unwrap();
    let first = run.new_page().await.unwrap();
    let second = run.new_page().await.unwrap();
    let own = run.new_session().source(None).await.unwrap();
    // Held to the Connection's close: dropping an unclosed value would send
    // its close (ADR 0078).
    let own_page = own.new_page().await.unwrap();
    let sessions = [
        first.session().id().clone(),
        second.session().id().clone(),
        own_page.session().id().clone(),
    ];
    // A page's Session is a clone of the one its opener holds: dropping it
    // sends nothing, which the script would refuse.
    drop((first.session(), own_page.session()));

    first.session().close().await.unwrap();
    let after_close = failure(second.goto(SHOP_URL).await);
    let reopened = failure(run.new_page().await);
    let own_second_page = own_page.session().new_page().await.unwrap();
    run.finish().await.unwrap();
    connection.close().await.unwrap();
    drop((own, own_page, own_second_page));
    Reached {
        sessions,
        after_close,
        reopened,
    }
}

/// The `a-page-reaches-its-session` client conformance case, played by the
/// Scripted engine's Daemon: the Run's two pages reach its default Session
/// and a page of the program's own Session that Session, each without a
/// call; closing the default Session through one page closes the other,
/// whose `goto` raises `closed` without a message, and a later
/// `run.new_page` raises the engine's `closed`, while the program's Session,
/// reached from its page, opens a page still. Dropping a page's Session
/// sends no `session.close`.
/// Covers: story:11-92
#[test]
fn a_page_reaches_its_session_without_a_call() {
    let _case = ClientCaseRun::start(
        case_logs().as_deref(),
        "a-page-reaches-its-session",
        RustMode::Daemon,
    )
    .unwrap();
    let env = TestEnv::new();
    let (process, endpoint) = scripted_daemon(&env, "run/a-page-reaches-its-session.json");
    let reached = goodfetch_test_support::real_time_runtime().block_on(play_reached(endpoint));

    assert_eq!(
        reached.sessions,
        ["session-1", "session-1", "session-2"].map(|id| SessionId(id.to_owned()))
    );
    for error in [&reached.after_close, &reached.reopened] {
        assert_eq!(
            (error.code(), error.group()),
            (ErrorCode::CLOSED, ErrorGroup::Program),
            "{error:?}"
        );
    }
    assert!(
        process.child().wait().unwrap().success(),
        "the Scripted engine played its script whole"
    );
}

/// In-memory duplex peer serving `hello`, `run.start`, `run.new_session`,
/// `session.grant_live_view`, `session.revoke_live_view`, and `run.finish` so
/// the Rust client crate's async and blocking `Session::grant_live_view` and
/// `Session::revoke_live_view` are verified end-to-end on wire shapes,
/// `Duration` -> ms, RFC 3339 -> `SystemTime`, secret-free `url`, and
/// revocation.
struct LiveViewGrantPeer {
    recorded: tokio::sync::mpsc::Sender<(String, serde_json::Value)>,
    tasks: tokio_util::task::TaskTracker,
    spawn_on: tokio::runtime::Handle,
    expires_at_iso: &'static str,
    grant_token: &'static str,
    grant_url: &'static str,
}

impl LiveViewGrantPeer {
    fn reply_for(
        method: &str,
        params: &serde_json::Value,
        revoked_once: &mut bool,
        expires_at_iso: &str,
        grant_token: &str,
        grant_url: &str,
    ) -> serde_json::Value {
        match method {
            "hello" => serde_json::json!({
                "protocol_version": goodfetch_protocol::catalog::PROTOCOL_VERSION,
                "product": "collie",
                "product_version": "0.0.0",
                "engine_instance": "test-inst",
                "max_in_flight": 64,
                "timeouts": [],
            }),
            "run.start" => serde_json::json!({
                "run_id": "r_lvg_test",
                "started_as": "new",
                "lifecycle": "running",
                "needs": "collie",
            }),
            "run.new_session" => serde_json::json!({
                "session_id": "r_lvg_test.session-1",
            }),
            "session.grant_live_view" => serde_json::json!({
                "id": "lvg_01testgrant",
                "session_id": params["session_id"],
                "token": grant_token,
                "url": grant_url,
                "expires_at": expires_at_iso,
            }),
            "session.revoke_live_view" => {
                let revoked = !*revoked_once;
                *revoked_once = true;
                serde_json::json!({
                    "id": params["grant_id"],
                    "revoked": revoked,
                })
            }
            "run.finish" => serde_json::json!({
                "run_id": "r_lvg_test",
                "lifecycle": "finished",
                "verdict": "verified",
                "completeness": "complete",
                "started_at": "2026-11-19T12:30:00Z",
                "ended_at": "2026-11-19T12:31:00Z",
                "usage": {
                    "model": {
                        "calls": 0,
                        "tokens": 0,
                        "input_tokens": 0,
                        "cache_read_tokens": 0,
                        "cache_write_tokens": 0,
                        "output_tokens": 0,
                        "reasoning_tokens": 0,
                        "price": null,
                    },
                    "browser_time": 0,
                    "proxy_bytes": 0,
                    "requests": 0,
                },
            }),
            _ => serde_json::json!({}),
        }
    }
}

impl goodfetch_collie_client::transport::Dial for LiveViewGrantPeer {
    fn dial(
        &self,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = std::io::Result<goodfetch_collie_client::transport::Link>,
                > + Send
                + '_,
        >,
    > {
        let recorded = self.recorded.clone();
        let tasks = self.tasks.clone();
        let spawn_on = self.spawn_on.clone();
        let expires_at_iso = self.expires_at_iso;
        let grant_token = self.grant_token;
        let grant_url = self.grant_url;
        Box::pin(async move {
            use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            tasks.spawn_on(
                async move {
                    let (reader, mut writer) = tokio::io::split(server_io);
                    let mut lines = BufReader::new(reader).lines();
                    let mut revoked_once = false;
                    while let Ok(Some(line)) = lines.next_line().await {
                        let msg: serde_json::Value = serde_json::from_str(&line).unwrap();
                        let method = msg["method"].as_str().unwrap_or("").to_owned();
                        let params = msg["params"].clone();
                        if method != "hello" {
                            let _ = recorded.try_send((method.clone(), params.clone()));
                        }
                        let result = Self::reply_for(
                            &method,
                            &params,
                            &mut revoked_once,
                            expires_at_iso,
                            grant_token,
                            grant_url,
                        );
                        let reply = serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": msg["id"],
                            "result": result,
                        });
                        let mut out = serde_json::to_vec(&reply).unwrap();
                        out.push(b'\n');
                        if writer.write_all(&out).await.is_err() || writer.flush().await.is_err() {
                            break;
                        }
                    }
                },
                &spawn_on,
            );
            let (reader, writer) = tokio::io::split(client_io);
            Ok(goodfetch_collie_client::transport::Link::new(
                reader, writer,
            ))
        })
    }
}

const LIVE_VIEW_EXPIRES_ISO: &str = "2026-11-19T12:31:00.500Z";
const LIVE_VIEW_TOKEN_SECRET: &str = "gf-grant-secret-token-xyz";
const LIVE_VIEW_GRANT_URL: &str = "ws://127.0.0.1:41234/live-view";

fn expected_live_view_expires() -> std::time::SystemTime {
    use std::time::{Duration, SystemTime};
    SystemTime::UNIX_EPOCH + Duration::from_mins(29_918_191) + Duration::from_millis(500)
}

fn drain_recorded(
    rx: &mut tokio::sync::mpsc::Receiver<(String, serde_json::Value)>,
) -> Vec<(String, serde_json::Value)> {
    let mut entries = Vec::new();
    while let Ok(entry) = rx.try_recv() {
        entries.push(entry);
    }
    entries
}

fn check_async_live_view_grant() {
    use std::time::Duration;

    use goodfetch_collie_client::{
        Answer, DaemonToken, LiveViewGrant, LiveViewGrantId, LiveViewGrantMode,
        LiveViewGrantRevoked,
    };

    let async_rt = goodfetch_test_support::real_time_runtime();
    let async_tasks = tokio_util::task::TaskTracker::new();
    let (recorded_tx, mut recorded_rx) = tokio::sync::mpsc::channel(16);
    let async_network = Network::in_memory(LiveViewGrantPeer {
        recorded: recorded_tx,
        tasks: async_tasks.clone(),
        spawn_on: async_rt.handle().clone(),
        expires_at_iso: LIVE_VIEW_EXPIRES_ISO,
        grant_token: LIVE_VIEW_TOKEN_SECRET,
        grant_url: LIVE_VIEW_GRANT_URL,
    });
    let (grant, first, second): (
        Answer<LiveViewGrant>,
        Answer<LiveViewGrantRevoked>,
        Answer<LiveViewGrantRevoked>,
    ) = async_rt.block_on(async {
        let (connection, _) = ClientConnection::open(
            ConnectionRuntime::driven(tokio::runtime::Handle::current()),
            &async_network,
            &Endpoint::InMemory,
            crate::connection::hello(),
        )
        .await
        .unwrap();
        let run = connection.start().await.unwrap();
        let session = run.new_session().source(None).await.unwrap();
        let grant = session
            .grant_live_view(LiveViewGrantMode::Control, Duration::from_secs(60))
            .origins(vec!["https://app.example".to_owned()])
            .await
            .unwrap();
        let first = session.revoke_live_view(grant.id.clone()).await.unwrap();
        let second = session.revoke_live_view(grant.id.clone()).await.unwrap();
        run.finish().await.unwrap();
        connection.close().await.unwrap();
        drop(session);
        async_tasks.close();
        async_tasks.wait().await;
        (grant, first, second)
    });

    assert_eq!(grant.id, LiveViewGrantId("lvg_01testgrant".to_owned()));
    assert_eq!(
        grant.session_id,
        SessionId("r_lvg_test.session-1".to_owned())
    );
    let token_ref: &DaemonToken = &grant.token;
    assert_eq!(token_ref.expose(), LIVE_VIEW_TOKEN_SECRET);
    assert_eq!(grant.url, LIVE_VIEW_GRANT_URL);
    assert!(!grant.url.contains(LIVE_VIEW_TOKEN_SECRET));
    assert_eq!(grant.expires_at, expected_live_view_expires());
    assert!(first.revoked);
    assert!(!second.revoked);

    let wire = drain_recorded(&mut recorded_rx);
    let grant_call = wire
        .iter()
        .find(|(method, _)| method == "session.grant_live_view")
        .expect("recorded session.grant_live_view");
    assert_eq!(grant_call.1["mode"], serde_json::json!("control"));
    assert_eq!(grant_call.1["ttl"], serde_json::json!(60_000));
    assert_eq!(
        grant_call.1["origins"],
        serde_json::json!(["https://app.example"])
    );
}

fn check_blocking_live_view_grant() {
    use std::time::Duration;

    use goodfetch_collie_client::{LiveViewGrantMode, blocking};

    let one = std::num::NonZeroUsize::MIN;
    let blocking_tasks = tokio_util::task::TaskTracker::new();
    let (recorded_tx, mut recorded_rx) = tokio::sync::mpsc::channel(16);
    let server_rt = goodfetch_runtime::named(goodfetch_runtime::Threads {
        workers: Some(one),
        blocking: one,
    })
    .unwrap();
    let owned_runtime = goodfetch_runtime::named(goodfetch_runtime::Threads {
        workers: Some(one),
        blocking: one,
    })
    .unwrap();
    let blocking_network = Network::in_memory(LiveViewGrantPeer {
        recorded: recorded_tx,
        tasks: blocking_tasks.clone(),
        spawn_on: server_rt.handle().clone(),
        expires_at_iso: LIVE_VIEW_EXPIRES_ISO,
        grant_token: LIVE_VIEW_TOKEN_SECRET,
        grant_url: LIVE_VIEW_GRANT_URL,
    });
    let (opened, _) = server_rt
        .block_on(ClientConnection::open(
            ConnectionRuntime::owned(owned_runtime),
            &blocking_network,
            &Endpoint::InMemory,
            crate::connection::hello(),
        ))
        .unwrap();
    let connection = blocking::ClientConnection::from(opened);
    let run = connection.start().send().unwrap();
    let session = run.new_session().source(None).send().unwrap();
    let grant = session
        .grant_live_view(LiveViewGrantMode::View, Duration::from_secs(30))
        .origins(vec!["https://viewer.example".to_owned()])
        .send()
        .unwrap();
    let revoked = session.revoke_live_view(grant.id.clone()).send().unwrap();
    run.finish().send().unwrap();
    connection.close().unwrap();
    drop(session);
    blocking_tasks.close();
    server_rt.block_on(blocking_tasks.wait());
    drop(server_rt);

    assert_eq!(grant.expires_at, expected_live_view_expires());
    assert!(!grant.url.contains(LIVE_VIEW_TOKEN_SECRET));
    assert!(revoked.revoked);
    let wire = drain_recorded(&mut recorded_rx);
    let grant_call = wire
        .iter()
        .find(|(method, _)| method == "session.grant_live_view")
        .expect("recorded blocking session.grant_live_view");
    assert_eq!(grant_call.1["mode"], serde_json::json!("view"));
    assert_eq!(grant_call.1["ttl"], serde_json::json!(30_000));
}

/// Async and blocking `Session::grant_live_view` and `Session::revoke_live_view`:
/// sends `ttl` as milliseconds from `Duration`, returns `expires_at` as a
/// `SystemTime`, keeps credentials out of `url`, and revokes idempotently.
///
/// Covers: story:11-95
#[test]
fn session_grant_and_revoke_live_view_async_and_blocking() {
    check_async_live_view_grant();
    check_blocking_live_view_grant();
}
