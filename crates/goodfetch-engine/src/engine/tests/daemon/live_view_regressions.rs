//! Regression tests for #1314 Live view blockers:
//! - B1: 2-channel relay deadlock across Attached private endpoint (`run_private_live_view_relay`
//!   <-> `serve_relayed` and `pump_relay` <-> `relay_websocket`) under >= 150 tiny `{}` frames
//!   and immediate close on `session.revoke_live_view`.
//! - B2: Pre-auth idle-stop reset `DoS` on `Door::LiveView` (`LiveViewAt::Address`) and
//!   post-auth idle hold symmetry across both `Door::LiveView` and `Door::Listener`.
#![expect(
    clippy::disallowed_methods,
    reason = "B1 uses real OS Unix sockets and wall-clock timeouts to prove no relay deadlock; B2 writes TestEnv config"
)]

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::PrivateEndpoint;
use goodfetch_protocol::daemon::DaemonEndpoint;
use goodfetch_protocol::live_view::{CHANNEL_PATH, LiveViewTier};
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::run::{RunId, RunOwner};
use goodfetch_test_support::TestEnv;
use rstest::rstest;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::client::generate_key;
use tokio_tungstenite::tungstenite::http::Request;

use super::super::run::call;
use super::super::{Client, dependencies, engine, engine_with};
use super::{TOKEN, answers, cli_hello, hello_with, on_daemon_runtime, opened, the_pick};
use crate::clock::Clock;
use crate::composition::Contribution;
use crate::daemon::{DaemonEnd, DaemonOptions, LiveViewAt};
use crate::endpoint::Authorities;
use crate::engine::Dependencies;
use crate::live_view::{
    FrameSize, FrameSource, LiveView, SourceFrame, WatchFailure, WatchedSession, WatchedSessions,
    Watching,
};
use crate::tasks::{BlockingPolicy, TaskOwner};
use crate::transport::{self, InMemoryDialer, Network};

struct SilentSource;

impl FrameSource for SilentSource {
    fn tier(&self) -> LiveViewTier {
        LiveViewTier::Screencast
    }

    fn start<'a>(
        &'a mut self,
        _page: &'a PageId,
        _size: FrameSize,
    ) -> Watching<'a, Result<(), WatchFailure>> {
        Box::pin(async { Ok(()) })
    }

    fn next(&mut self) -> Watching<'_, Result<SourceFrame, WatchFailure>> {
        Box::pin(std::future::pending())
    }

    fn stop(&mut self) -> Watching<'_, ()> {
        Box::pin(async {})
    }
}

struct SilentWatchedSessions {
    session: SessionId,
    run_id: Option<RunId>,
    tabs: watch::Sender<Vec<PageId>>,
    pause: watch::Sender<Option<crate::live_view::WatchedPause>>,
}

impl SilentWatchedSessions {
    fn new(session: &str, run_id: Option<&str>) -> Self {
        let (tabs, _) = watch::channel(vec![PageId("p1".to_owned())]);
        let (pause, _) = watch::channel(None);
        Self {
            session: SessionId(session.to_owned()),
            run_id: run_id.map(|raw| RunId::parse(raw).unwrap()),
            tabs,
            pause,
        }
    }
}

impl WatchedSessions for SilentWatchedSessions {
    fn watch(&self, session: &SessionId) -> Option<WatchedSession> {
        if *session != self.session {
            return None;
        }
        Some(WatchedSession {
            tabs: self.tabs.subscribe(),
            sources: vec![Box::new(SilentSource)],
            pause: self.pause.subscribe(),
            pause_responder: None,
            input_dispatcher: None,
            control_timings: None,
            run_id: self.run_id.clone(),
        })
    }
}

type WsStream = tokio_tungstenite::WebSocketStream<
    tokio::io::Join<transport::ConnectionReader, transport::ConnectionWriter>,
>;

async fn open_live_view_ws(dialer: &InMemoryDialer, host: &str, origin: &str) -> WsStream {
    let request = Request::builder()
        .uri(format!("ws://{host}{CHANNEL_PATH}"))
        .header("Host", host)
        .header("Origin", origin)
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", generate_key())
        .body(())
        .unwrap();
    let (reader, writer) = dialer.connect().await.unwrap().split();
    let (socket, _) = tokio_tungstenite::client_async(request, tokio::io::join(reader, writer))
        .await
        .expect("Live view WebSocket handshake succeeds");
    socket
}

async fn next_ws_json(ws: &mut WsStream) -> Option<Value> {
    loop {
        match ws.next().await? {
            Ok(Message::Text(text)) => return Some(serde_json::from_str(text.as_str()).unwrap()),
            Ok(Message::Ping(payload)) => {
                let _ = ws.send(Message::Pong(payload)).await;
            }
            Ok(Message::Close(_)) | Err(_) => return None,
            Ok(_) => {}
        }
    }
}

/// Regression for B2: unauthenticated TCP probes (`NOT HTTP\r\n\r\n`) and
/// failed-token WebSocket opens on the dedicated Live view listener
/// (`Door::LiveView`) must never reset `runs_held` or delay `DaemonEnd::Idle`.
#[test]
fn unauthenticated_live_view_listener_traffic_never_delays_idle_stop() {
    let env = TestEnv::new();
    env.user_configuration("live_view.enabled = true\n");
    let daemon_engine = engine(Product::Collie);
    let idle_timeout = Duration::from_secs(2);
    let lv_addr: SocketAddr = "127.0.0.1:7901".parse().unwrap();

    let (ended, ended_at, probes_sent) = on_daemon_runtime(
        &env,
        BlockingPolicy::Inline,
        |deps, listener, _dialer| async move {
            let clock = deps.clock;
            let started_at = clock.now();
            let (lv_network, lv_dialer) = transport::in_memory();
            let (lv_listener, _) = Network::InMemory(lv_network)
                .listen(Path::new("live-view.sock"))
                .unwrap();
            let options = DaemonOptions {
                idle_timeout,
                live_view: Some(LiveViewAt::Address(lv_listener, lv_addr)),
                ..the_pick()
            };

            let serving = async {
                let end = tokio::select! {
                    end = daemon_engine.run_daemon(listener, deps, options) => Some(end),
                    () = clock.sleep(Duration::from_secs(10)) => None,
                };
                (end, clock.now().duration_since(started_at))
            };
            let probing = async {
                let mut probes = 0_u32;
                for i in 0..15_u32 {
                    clock.sleep(Duration::from_millis(400)).await;
                    if i == 1 {
                        // Also exercise a valid WebSocket handshake that fails token auth.
                        let Ok(conn) = lv_dialer.connect().await else {
                            break;
                        };
                        let (reader, writer) = conn.split();
                        let request = Request::builder()
                            .uri(format!("ws://{lv_addr}{CHANNEL_PATH}"))
                            .header("Host", lv_addr.to_string())
                            .header("Origin", format!("http://{lv_addr}"))
                            .header("Connection", "Upgrade")
                            .header("Upgrade", "websocket")
                            .header("Sec-WebSocket-Version", "13")
                            .header("Sec-WebSocket-Key", generate_key())
                            .body(())
                            .unwrap();
                        if let Ok((mut ws, _)) = tokio_tungstenite::client_async(
                            request,
                            tokio::io::join(reader, writer),
                        )
                        .await
                        {
                            let _ = ws
                                .send(Message::text(
                                    json!({
                                        "kind": "open",
                                        "token": "wrong-token",
                                        "session": "s1",
                                        "screen": { "width": 800, "height": 600, "device_pixel_ratio": 1.0 },
                                    })
                                    .to_string(),
                                ))
                                .await;
                            let _ = next_ws_json(&mut ws).await;
                        }
                        probes += 1;
                        continue;
                    }
                    let Ok(conn) = lv_dialer.connect().await else {
                        break;
                    };
                    let (mut reader, mut writer) = conn.split();
                    let _ = writer.write_all(b"NOT HTTP\r\n\r\n").await;
                    let _ = writer.shutdown().await;
                    let mut sink = [0_u8; 64];
                    while reader.read(&mut sink).await.unwrap_or(0) > 0 {}
                    probes += 1;
                }
                probes
            };
            let ((ended, ended_at), probes) = tokio::join!(serving, probing);
            (ended, ended_at, probes)
        },
    );

    assert!(
        probes_sent >= 4,
        "expected at least 4 pre-idle probes before t=2s, got {probes_sent}"
    );
    assert!(
        matches!(ended, Some(DaemonEnd::Idle)),
        "expected DaemonEnd::Idle, got {ended:?} at {ended_at:?}"
    );
    assert_eq!(
        ended_at, idle_timeout,
        "unauthenticated Live view probes must not delay DaemonEnd::Idle past {idle_timeout:?} (ended at {ended_at:?} after {probes_sent} probes)"
    );
}

/// Regression for B2 listener symmetry: an authenticated non-grant Live view
/// viewer (Daemon token) must hold off `DaemonEnd::Idle` on BOTH the dedicated
/// `Door::LiveView` (`LiveViewAt::Address`) and the shared `Door::Listener`
/// (`LiveViewAt::Listener`), releasing the hold once the viewer disconnects.
#[rstest]
#[case::dedicated_live_view_door(false)]
#[case::shared_exposed_listener_door(true)]
fn authenticated_non_grant_live_view_channel_holds_daemon_alive_on_both_listeners(
    #[case] shared_listener: bool,
) {
    let env = TestEnv::new();
    env.user_configuration("live_view.enabled = true\n");
    let daemon_engine = engine_with(
        Product::Collie,
        Some(
            Contribution::new("test_live_view")
                .with_watched_sessions(Arc::new(SilentWatchedSessions::new("s1", None))),
        ),
    );
    let idle_timeout = Duration::from_secs(2);
    let addr: SocketAddr = "127.0.0.1:7902".parse().unwrap();

    let (ended, ended_at, alive_past_idle) = on_daemon_runtime(
        &env,
        BlockingPolicy::Inline,
        |deps, listener, dialer| async move {
            let clock = deps.clock;
            let started_at = clock.now();
            let (lv_dialer, options) = if shared_listener {
                (
                    dialer.clone(),
                    DaemonOptions {
                        endpoint: DaemonEndpoint::Tcp(addr),
                        websocket: Some(Authorities::loopback(addr).into()),
                        live_view: Some(LiveViewAt::Listener(addr)),
                        idle_timeout,
                        ..the_pick()
                    },
                )
            } else {
                let (lv_network, lv_dialer) = transport::in_memory();
                let (lv_listener, _) = Network::InMemory(lv_network)
                    .listen(Path::new("live-view.sock"))
                    .unwrap();
                (
                    lv_dialer,
                    DaemonOptions {
                        live_view: Some(LiveViewAt::Address(lv_listener, addr)),
                        idle_timeout,
                        ..the_pick()
                    },
                )
            };

            let serving = async {
                let end = tokio::select! {
                    end = daemon_engine.run_daemon(listener, deps, options) => Some(end),
                    () = clock.sleep(Duration::from_secs(15)) => None,
                };
                (end, clock.now().duration_since(started_at))
            };
            let viewing = async {
                let mut ws =
                    open_live_view_ws(&lv_dialer, &addr.to_string(), &format!("http://{addr}"))
                        .await;
                ws.send(Message::text(
                    json!({
                        "kind": "open",
                        "token": TOKEN,
                        "session": "s1",
                        "screen": { "width": 800, "height": 600, "device_pixel_ratio": 1.0 },
                    })
                    .to_string(),
                ))
                .await
                .unwrap();
                let opened_msg = next_ws_json(&mut ws)
                    .await
                    .expect("authenticated Live view channel must open");
                assert_eq!(opened_msg["kind"], json!("opened"), "{opened_msg}");

                // Stay connected well past idle_timeout (5s > 2s).
                clock.sleep(Duration::from_secs(5)).await;
                let still_alive = answers(&dialer).await;
                let _ = ws.close(None).await;
                drop(ws);
                still_alive
            };
            let ((ended, ended_at), still_alive) = tokio::join!(serving, viewing);
            (ended, ended_at, still_alive)
        },
    );

    assert!(
        alive_past_idle,
        "authenticated non-grant Live view viewer must keep Daemon alive past idle_timeout (shared_listener={shared_listener}, ended={ended:?} at {ended_at:?})"
    );
    assert!(
        matches!(ended, Some(DaemonEnd::Idle)),
        "Daemon must stop idle once viewer disconnects: {ended:?}"
    );
    assert!(
        ended_at >= Duration::from_secs(7),
        "expected Daemon to stay alive while viewer was open (5s) plus idle_timeout (2s), ended at {ended_at:?}"
    );
}

/// Regression for B1: bursting >= 150 tiny `{}` frames over a relayed Attached
/// Live view channel must never deadlock the 2-channel relay (`relay_websocket`
/// <-> `pump_relay` <-> `run_private_live_view_relay` <-> `serve_relayed`), and
/// `session.revoke_live_view` must close the viewer channel immediately.
#[test]
fn relayed_live_view_viewer_survives_150_frame_burst_and_closes_on_revoke() {
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .unwrap();
    let env = TestEnv::new();
    env.user_configuration("live_view.enabled = true\n");
    let sock_dir = transport::socket_folder("gf-b1-relay-", "priv.sock").unwrap();
    let priv_token = "attached-private-relay-token";
    let priv_token_file = env.folder().join("attached-private.token");
    std::fs::write(&priv_token_file, priv_token).unwrap();

    runtime.block_on(async {
        let (priv_listener, priv_addr) = Network::Os
            .listen(&sock_dir.path().join("priv.sock"))
            .unwrap();
        let private_endpoint = PrivateEndpoint {
            address: priv_addr.clone(),
            token_file: priv_token_file,
        };
        let run_id = "run-b1";
        let session_id = "run-b1.session-1";

        let attached_engine = engine_with(
            Product::Collie,
            Some(
                Contribution::new("test_attached_watched").with_watched_sessions(Arc::new(
                    SilentWatchedSessions::new(session_id, Some(run_id)),
                )),
            ),
        );
        let attached_owner = TaskOwner::root(BlockingPolicy::Threads);
        let attached_deps = Dependencies {
            clock: Clock::system(),
            blocking: BlockingPolicy::Threads,
            ..dependencies(&env)
        };
        let (attached_runs, attached_events, attached_ctx) = attached_engine
            .start_runs(
                attached_deps,
                &attached_owner,
                Some(RunOwner::Attached(private_endpoint)),
                None,
            )
            .await;
        let attached_lv = LiveView::with_settings(
            Arc::clone(&attached_engine.dispatch.watched_sessions),
            &attached_owner.part("Live view"),
            Clock::system(),
            Some(attached_ctx.settings().clone()),
        );
        attached_ctx.set_attached_live_view_handle(Some(Arc::new(attached_lv)));
        let priv_accepting = attached_owner.part("private endpoint");
        crate::engine::serve_private_endpoint(
            &priv_accepting,
            Arc::clone(&attached_engine.dispatch),
            priv_listener,
            Arc::from(priv_token),
            attached_runs,
            attached_events,
            attached_ctx,
        );

        // Open a Run on the Attached engine so the Run index + writer lock
        // publish `RunOwner::Attached(private_endpoint)` to the Daemon.
        let (priv_reader, priv_writer) = transport::connect_daemon(&priv_addr)
            .await
            .unwrap()
            .split();
        let mut attached_client = Client {
            lines: BufReader::new(priv_reader).lines(),
            writer: priv_writer,
        };
        attached_client
            .send(&[hello_with("collie", "0.1", "cli", Some(priv_token))])
            .await;
        let attached_hello = attached_client.next().await.unwrap();
        assert!(
            attached_hello.get("result").is_some(),
            "attached private hello failed: {attached_hello}"
        );
        let started = call(
            &mut attached_client,
            1,
            "run.start",
            json!({ "run_id": run_id }),
        )
        .await;
        assert!(started.get("result").is_some(), "{started}");

        // Direct deterministic repro of `run_private_live_view_relay` <-> `serve_relayed`:
        // open `$/live_view.relay` and write 200 tiny `{}\n` lines (~600 bytes) in one
        // `write_all` so `reading.read` delivers all 200 frames in a single batch,
        // exceeding both 64-slot channels (64 + 64 < 200) before the peer drains replies.
        {
            const DIRECT_BURST: usize = 200;
            let (relay_reader, mut relay_writer) = transport::connect_daemon(&priv_addr)
                .await
                .unwrap()
                .split();
            let mut relay_lines = BufReader::new(relay_reader).lines();
            let hello_line = format!(
                "{}\n",
                hello_with("collie", "0.1", "rust", Some(priv_token))
            );
            relay_writer.write_all(hello_line.as_bytes()).await.unwrap();
            relay_writer.flush().await.unwrap();
            let hello_resp: Value =
                serde_json::from_str(&relay_lines.next_line().await.unwrap().unwrap()).unwrap();
            assert!(hello_resp.get("result").is_some(), "{hello_resp}");

            let open_relay_line = format!(
                "{}\n",
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "$/live_view.relay",
                    "params": {
                        "session_id": session_id,
                        "screen": { "width": 800, "height": 600, "device_pixel_ratio": 1.0 },
                        "person": "burst-viewer",
                        "role": "viewer",
                    }
                })
            );
            relay_writer
                .write_all(open_relay_line.as_bytes())
                .await
                .unwrap();
            relay_writer.flush().await.unwrap();
            let open_resp: Value =
                serde_json::from_str(&relay_lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(open_resp["result"]["opened"], json!(true), "{open_resp}");

            // Write 200 tiny `{}\n` lines in ONE chunk without reading any replies first.
            let payload = "{}\n".repeat(DIRECT_BURST);
            relay_writer.write_all(payload.as_bytes()).await.unwrap();
            relay_writer.flush().await.unwrap();

            let mut direct_errors = 0_usize;
            while direct_errors < DIRECT_BURST {
                let line = tokio::time::timeout(Duration::from_secs(3), relay_lines.next_line())
                    .await
                    .unwrap_or_else(|_| {
                        panic!(
                            "run_private_live_view_relay deadlocked after {direct_errors}/{DIRECT_BURST} error replies"
                        )
                    })
                    .unwrap()
                    .expect("private relay closed mid-burst");
                let msg: Value = serde_json::from_str(&line).unwrap();
                if msg["kind"] == json!("error") {
                    direct_errors += 1;
                }
            }
            let _ = relay_writer.shutdown().await;
        }

        // Start the Daemon (with NO local WatchedSessions, forcing Attached relay).
        let daemon_engine = engine(Product::Collie);
        let daemon_deps = Dependencies {
            clock: Clock::system(),
            blocking: BlockingPolicy::Threads,
            ..dependencies(&env)
        };
        let (daemon_net, daemon_dialer) = transport::in_memory();
        let (daemon_listener, _) = Network::InMemory(daemon_net)
            .listen(Path::new("daemon.sock"))
            .unwrap();
        let (lv_net, lv_dialer) = transport::in_memory();
        let (lv_listener, _) = Network::InMemory(lv_net)
            .listen(Path::new("live-view.sock"))
            .unwrap();
        let lv_addr: SocketAddr = "127.0.0.1:7903".parse().unwrap();
        let daemon_options = DaemonOptions {
            keep_alive: true,
            live_view: Some(LiveViewAt::Address(lv_listener, lv_addr)),
            ..the_pick()
        };

        let serving = daemon_engine.run_daemon(daemon_listener, daemon_deps, daemon_options);
        let driving = async {
            const BURST: usize = 200;
            let mut client = opened(&daemon_dialer, cli_hello()).await;
            let issued = call(
                &mut client,
                1,
                "session.grant_live_view",
                json!({
                    "session_id": session_id,
                    "mode": "view",
                    "ttl": 30_000,
                    "origins": ["http://127.0.0.1:4321"],
                }),
            )
            .await;
            assert!(issued.get("result").is_some(), "{issued}");
            let grant_id = issued["result"]["id"].as_str().unwrap().to_owned();
            let grant_token = issued["result"]["token"].as_str().unwrap().to_owned();

            let mut ws =
                open_live_view_ws(&lv_dialer, &lv_addr.to_string(), "http://127.0.0.1:4321").await;
            ws.send(Message::text(
                json!({
                    "kind": "open",
                    "token": grant_token,
                    "session": session_id,
                    "screen": { "width": 800, "height": 600, "device_pixel_ratio": 1.0 },
                })
                .to_string(),
            ))
            .await
            .unwrap();

            let opened_msg = tokio::time::timeout(Duration::from_secs(5), next_ws_json(&mut ws))
                .await
                .expect("timed out waiting for relayed opened")
                .expect("relayed WebSocket closed before opened");
            assert_eq!(opened_msg["kind"], json!("opened"), "{opened_msg}");

            // 1. Pipeline 200 tiny `{}` frames in a single WebSocket flush without
            //    reading in between: delivers all ~600 bytes in one `reading.read`
            //    batch, filling both 64-slot bounded channels in the old single-task
            //    loops and deterministically deadlocking `run_private_live_view_relay`
            //    <-> `serve_relayed` and `pump_relay` <-> `relay_websocket`.
            for _ in 0..BURST {
                tokio::time::timeout(Duration::from_secs(5), ws.feed(Message::text("{}")))
                    .await
                    .expect("timed out feeding burst frame (relay deadlocked)")
                    .unwrap();
            }
            tokio::time::timeout(Duration::from_secs(5), ws.flush())
                .await
                .expect("timed out flushing burst frames (relay deadlocked)")
                .unwrap();
            let mut errors_received = 0_usize;
            while errors_received < BURST {
                let msg = tokio::time::timeout(Duration::from_secs(5), next_ws_json(&mut ws))
                    .await
                    .unwrap_or_else(|_| {
                        panic!("relay deadlocked after {errors_received}/{BURST} error replies")
                    })
                    .expect("relayed WebSocket closed mid-burst");
                if msg["kind"] == json!("error") {
                    errors_received += 1;
                }
            }

            // 2. Pipeline another 200 tiny `{}` frames without reading, then revoke:
            //    `grant_revoked` must preempt immediately and close the viewer channel.
            for _ in 0..BURST {
                tokio::time::timeout(Duration::from_secs(5), ws.feed(Message::text("{}")))
                    .await
                    .expect("timed out feeding second burst frame")
                    .unwrap();
            }
            tokio::time::timeout(Duration::from_secs(5), ws.flush())
                .await
                .expect("timed out flushing second burst frames")
                .unwrap();
            let revoked = call(
                &mut client,
                2,
                "session.revoke_live_view",
                json!({ "session_id": session_id, "grant_id": grant_id }),
            )
            .await;
            assert_eq!(revoked["result"]["revoked"], json!(true), "{revoked}");

            let ended = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let msg = next_ws_json(&mut ws)
                        .await
                        .expect("relayed WebSocket closed without `ended` frame");
                    if msg["kind"] == json!("ended") {
                        return msg;
                    }
                }
            })
            .await
            .expect("revocation failed to close relayed viewer channel within 5s");
            assert_eq!(ended["reason"], json!("grant_revoked"), "{ended}");

            let closed = tokio::time::timeout(Duration::from_secs(5), next_ws_json(&mut ws))
                .await
                .expect("relayed WebSocket did not close after `ended`");
            assert_eq!(closed, None);

            let _ = call(&mut client, 3, "daemon.stop", json!({})).await;
            client.close().await;
        };

        let (end, ()) = tokio::join!(serving, driving);
        assert!(matches!(end, DaemonEnd::Stopped), "unexpected end: {end:?}");

        let _ = call(
            &mut attached_client,
            2,
            "run.finish",
            json!({ "run_id": run_id }),
        )
        .await;
        attached_client.close().await;
        priv_accepting.stop().await;
        attached_owner.stop().await;
    });
}
