//! Relays Live view grants and viewer channels from a Daemon to a local
//! Attached engine over the Attached engine's private endpoint (ADR 0031).
//!
//! When a Client calls `session.grant_live_view` on an Attached engine, the
//! Attached engine forwards the call to its major's Daemon (auto-starting it
//! if none runs). The Daemon looks up the Session's owning Attached engine via
//! the Run index and writer lock (`Runs::attached_owner`), confirms the
//! Session is open via `$/live_view.watch_session`, watches for Session close
//! via `$/live_view.wait_session_closed`, and later relays any viewer channel
//! over `$/live_view.relay`.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{HELLO, HelloParams, PrivateEndpoint, Surface};
use goodfetch_protocol::jsonrpc::{ErrorObject, Message, ProtocolFailure, RequestId};
use goodfetch_protocol::live_view::LiveViewScreen;
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::run::RunId;
use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, Lines};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::attached::read_token;
use crate::call_error::CallError;
use crate::clock::Clock;
use crate::composition::CallContext;
use crate::engine_context::{AttachedLiveViewRouter, LiveViewRelay, RelayedViewerRole};
use crate::live_view::{
    LiveView, PRIVATE_RELAY, PRIVATE_WAIT_SESSION_CLOSED, PRIVATE_WATCH_SESSION,
    PrivateRelayParams, PrivateWatchSessionParams,
};
use crate::product::Identity;
use crate::runs::Runs;
use crate::settings::Settings;
use crate::tasks::TaskStarter;
use crate::transport::{self, ConnectionReader, ConnectionWriter};
use crate::wire;

/// Bounded buffer depth for relayed Live view channel lines between the Daemon
/// and an Attached engine.
const RELAY_CHANNEL_CAPACITY: usize = 64;

/// JSON-RPC request IDs used on a short-lived private-endpoint session.
const HELLO_ID: i64 = 0;
const FIRST_CALL_ID: i64 = 1;
const WAIT_CLOSED_ID: i64 = 2;

/// Extracts the owning [`RunId`] from a Session ID formatted as
/// `<run_id>.session-<digits>` (`crates/goodfetch-page/src/sessions.rs`).
pub(super) fn parse_session_run_id(session: &SessionId) -> Option<RunId> {
    let (run, suffix) = session.0.rsplit_once(".session-")?;
    if suffix.is_empty() || !suffix.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    RunId::parse(run).ok()
}

/// Checks whether a local Attached engine owns `session` and, if so, starts a
/// tracked watcher on `live_view.owner()` that closes the returned `watch`
/// receiver as soon as that Session ends or the Attached engine disconnects.
///
/// Returns `Ok(None)` when no live Attached engine owns `session`.
pub(super) async fn watch_attached_session(
    session: &SessionId,
    context: &CallContext,
    live_view: &LiveView,
) -> Result<Option<(watch::Receiver<Vec<PageId>>, Option<RunId>)>, CallError> {
    let Some(run_id) = parse_session_run_id(session) else {
        return Ok(None);
    };
    let Some(private) = context.runs().attached_owner(&run_id).await else {
        return Ok(None);
    };
    let settings = context.engine().settings();
    let clock = context.engine().clock();
    let deadline = settings.waits().await.forward_hello_deadline;
    let tasks: &TaskStarter = live_view.owner();
    let cancel = tasks.child_token();
    let (mut lines, mut writer) = match open_private_endpoint(
        &private,
        context.identity(),
        clock,
        deadline,
        tasks,
        &cancel,
    )
    .await
    {
        Ok(connection) => connection,
        Err(error) => {
            tracing::warn!(
                session = %session.0,
                run_id = %run_id,
                %error,
                "failed to open Attached engine private endpoint to watch Live view session"
            );
            return Ok(None);
        }
    };
    let params = PrivateWatchSessionParams {
        session_id: session.clone(),
    };
    if send_request(&mut writer, FIRST_CALL_ID, PRIVATE_WATCH_SESSION, &params)
        .await
        .is_err()
    {
        tracing::warn!(
            session = %session.0,
            run_id = %run_id,
            "failed to send watch_session request to Attached engine private endpoint"
        );
        return Ok(None);
    }
    let answer = read_reply_within(&mut lines, FIRST_CALL_ID, clock, deadline, &cancel).await;
    let result = match answer {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => return Ok(None),
        Err(()) => {
            tracing::warn!(
                session = %session.0,
                run_id = %run_id,
                "Attached engine private endpoint did not answer watch_session"
            );
            return Ok(None);
        }
    };
    let resolved_run_id = result
        .get("run_id")
        .and_then(Value::as_str)
        .and_then(|raw| RunId::parse(raw).ok())
        .or(Some(run_id));
    let (tabs_tx, tabs_rx) = watch::channel(Vec::<PageId>::new());
    tasks.spawn(watch_session_close_loop(
        lines, writer, params, tabs_tx, cancel,
    ));
    Ok(Some((tabs_rx, resolved_run_id)))
}

async fn watch_session_close_loop(
    mut lines: Lines<BufReader<ConnectionReader>>,
    mut writer: ConnectionWriter,
    params: PrivateWatchSessionParams,
    tabs_tx: watch::Sender<Vec<PageId>>,
    cancel: CancellationToken,
) {
    if send_request(
        &mut writer,
        WAIT_CLOSED_ID,
        PRIVATE_WAIT_SESSION_CLOSED,
        &params,
    )
    .await
    .is_err()
    {
        return;
    }
    tokio::select! {
        biased;
        () = cancel.cancelled() => {}
        () = tabs_tx.closed() => {}
        _ = read_reply(&mut lines, WAIT_CLOSED_ID) => {}
    }
    let _ = writer.shutdown().await;
}

/// Daemon-side router relaying Live view viewer channels to local Attached
/// engines over their private endpoints (ADR 0031).
pub(super) struct AttachedLiveView {
    runs: Runs,
    identity: Arc<Identity>,
    clock: Clock,
    settings: Settings,
    tasks: TaskStarter,
}

impl AttachedLiveView {
    pub(super) fn new(
        runs: Runs,
        identity: Arc<Identity>,
        clock: Clock,
        settings: Settings,
        tasks: TaskStarter,
    ) -> Self {
        Self {
            runs,
            identity,
            clock,
            settings,
            tasks,
        }
    }
}

impl AttachedLiveViewRouter for AttachedLiveView {
    fn open_relay(
        &self,
        session: SessionId,
        screen: LiveViewScreen,
        person: String,
        role: RelayedViewerRole,
    ) -> Pin<Box<dyn Future<Output = Result<Option<LiveViewRelay>, CallError>> + Send>> {
        let runs = self.runs.clone();
        let identity = Arc::clone(&self.identity);
        let clock = self.clock;
        let settings = self.settings.clone();
        let tasks = self.tasks.clone();
        Box::pin(async move {
            let Some(run_id) = parse_session_run_id(&session) else {
                return Ok(None);
            };
            let Some(private) = runs.attached_owner(&run_id).await else {
                return Ok(None);
            };
            let deadline = settings.waits().await.forward_hello_deadline;
            let cancel = tasks.child_token();
            let (mut lines, mut writer) = match open_private_endpoint(
                &private, &identity, clock, deadline, &tasks, &cancel,
            )
            .await
            {
                Ok(connection) => connection,
                Err(error) => {
                    tracing::warn!(
                        session = %session.0,
                        run_id = %run_id,
                        %error,
                        "failed to open Attached engine private endpoint to relay Live view channel"
                    );
                    return Ok(None);
                }
            };
            let params = PrivateRelayParams {
                session_id: session.clone(),
                screen,
                person,
                role,
            };
            if send_request(&mut writer, FIRST_CALL_ID, PRIVATE_RELAY, &params)
                .await
                .is_err()
            {
                tracing::warn!(
                    session = %session.0,
                    run_id = %run_id,
                    "failed to send relay open request to Attached engine private endpoint"
                );
                return Ok(None);
            }
            match read_reply_within(&mut lines, FIRST_CALL_ID, clock, deadline, &cancel).await {
                Ok(Ok(_)) => {}
                Ok(Err(_)) => return Ok(None),
                Err(()) => {
                    tracing::warn!(
                        session = %session.0,
                        run_id = %run_id,
                        "Attached engine private endpoint did not answer relay open"
                    );
                    return Ok(None);
                }
            }
            let (to_owner, from_viewer) = mpsc::channel(RELAY_CHANNEL_CAPACITY);
            let (to_viewer, from_owner) = mpsc::channel(RELAY_CHANNEL_CAPACITY);
            spawn_relay_pumps(&tasks, lines, writer, from_viewer, to_viewer, cancel);
            Ok(Some(LiveViewRelay {
                to_owner,
                from_owner,
            }))
        })
    }
}

/// Spawns independent tracked read and write relay tasks over the already-split
/// private-endpoint halves so backpressure in one direction never deadlocks
/// the other.
fn spawn_relay_pumps(
    tasks: &TaskStarter,
    lines: Lines<BufReader<ConnectionReader>>,
    writer: ConnectionWriter,
    from_viewer: mpsc::Receiver<String>,
    to_viewer: mpsc::Sender<String>,
    cancel: CancellationToken,
) {
    tasks.spawn(pump_relay_from_owner(lines, to_viewer, cancel.clone()));
    tasks.spawn(pump_relay_to_owner(writer, from_viewer, cancel));
}

async fn pump_relay_from_owner(
    mut lines: Lines<BufReader<ConnectionReader>>,
    to_viewer: mpsc::Sender<String>,
    cancel: CancellationToken,
) {
    loop {
        let line = tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            () = to_viewer.closed() => break,
            line = lines.next_line() => line,
        };
        let Ok(Some(text)) = line else {
            break;
        };
        let sent = tokio::select! {
            biased;
            () = cancel.cancelled() => false,
            res = to_viewer.send(text) => res.is_ok(),
        };
        if !sent {
            break;
        }
    }
    cancel.cancel();
}

async fn pump_relay_to_owner(
    mut writer: ConnectionWriter,
    mut from_viewer: mpsc::Receiver<String>,
    cancel: CancellationToken,
) {
    loop {
        let incoming = tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            incoming = from_viewer.recv() => incoming,
        };
        let Some(text) = incoming else {
            break;
        };
        let mut single_line = sanitize_json_line(text);
        single_line.push('\n');
        let wrote = tokio::select! {
            biased;
            () = cancel.cancelled() => false,
            res = async {
                writer.write_all(single_line.as_bytes()).await?;
                writer.flush().await
            } => res.is_ok(),
        };
        if !wrote {
            break;
        }
    }
    let _ = writer.shutdown().await;
    cancel.cancel();
}

/// Ensures a viewer JSON message occupies a single line on the newline-framed
/// private endpoint (unescaped CR/LF are whitespace outside JSON strings and
/// illegal inside strings per RFC 8259).
fn sanitize_json_line(text: String) -> String {
    if !text.contains(['\n', '\r']) {
        return text;
    }
    text.chars()
        .map(|ch| if ch == '\n' || ch == '\r' { ' ' } else { ch })
        .collect()
}

async fn open_private_endpoint(
    private: &PrivateEndpoint,
    identity: &Identity,
    clock: Clock,
    deadline: Duration,
    tasks: &TaskStarter,
    cancel: &CancellationToken,
) -> Result<(Lines<BufReader<ConnectionReader>>, ConnectionWriter), CallError> {
    let token_file = private.token_file.clone();
    let token = tasks
        .blocking(move || read_token(&token_file))
        .await
        .map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                format!("cannot read Attached engine's private token: {error}"),
            )
        })?;
    let connection = transport::connect_daemon(&private.address)
        .await
        .map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                format!("cannot connect to Attached engine's private endpoint: {error}"),
            )
        })?;
    let (reader, mut writer) = connection.split();
    let mut lines = BufReader::new(reader).lines();
    let hello = HelloParams {
        token: Some(token),
        needs: Some(Product::Collie),
        ..HelloParams::new(Surface::Rust, identity.product_version.clone())
    };
    send_request(&mut writer, HELLO_ID, HELLO, &hello)
        .await
        .map_err(|()| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                "cannot send `hello` to Attached engine's private endpoint",
            )
        })?;
    match read_reply_within(&mut lines, HELLO_ID, clock, deadline, cancel).await {
        Ok(Ok(_)) => Ok((lines, writer)),
        Ok(Err(error)) => Err(CallError::protocol(
            ProtocolFailure::InternalError,
            format!(
                "Attached engine refused private-endpoint `hello`: {}",
                error.message
            ),
        )),
        Err(()) => Err(CallError::protocol(
            ProtocolFailure::InternalError,
            "Attached engine did not answer private-endpoint `hello`",
        )),
    }
}

async fn send_request(
    writer: &mut ConnectionWriter,
    id: i64,
    method: &str,
    params: &impl Serialize,
) -> Result<(), ()> {
    let line = wire::request_line(&RequestId::Number(id), method, params)
        .expect("invariant: private-endpoint request encodes as JSON");
    writer.write_all(&line).await.map_err(|_| ())?;
    writer.flush().await.map_err(|_| ())
}

async fn read_reply_within(
    lines: &mut Lines<BufReader<ConnectionReader>>,
    id: i64,
    clock: Clock,
    deadline: Duration,
    cancel: &CancellationToken,
) -> Result<Result<Value, ErrorObject>, ()> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(()),
        () = clock.sleep(deadline) => Err(()),
        reply = read_reply(lines, id) => reply,
    }
}

async fn read_reply(
    lines: &mut Lines<BufReader<ConnectionReader>>,
    id: i64,
) -> Result<Result<Value, ErrorObject>, ()> {
    loop {
        let Some(line) = lines.next_line().await.map_err(|_| ())? else {
            return Err(());
        };
        match serde_json::from_str::<Message>(&line) {
            Ok(Message::Response(response)) if response.id == RequestId::Number(id) => {
                return Ok(Ok(response.result));
            }
            Ok(Message::Error(failure)) if failure.id == Some(RequestId::Number(id)) => {
                return Ok(Err(failure.error));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::sync::mpsc;

    use super::{RELAY_CHANNEL_CAPACITY, spawn_relay_pumps};
    use crate::clock::Clock;
    use crate::tasks::{BlockingPolicy, TaskOwner};
    use crate::transport;

    #[test]
    fn pump_relay_epipe_drains_owner_ended_frame() {
        goodfetch_test_support::runtime().block_on(async {
            let owner_tasks = TaskOwner::root(BlockingPolicy::Inline);
            let clock = Clock::paused(SystemTime::UNIX_EPOCH);
            let (daemon_io, mut owner_io) = tokio::io::duplex(64 * 1024);

            // Owner writes 64 status lines (filling RELAY_CHANNEL_CAPACITY) + final Ended line,
            // then closes its socket immediately (exact Attached-engine shutdown sequence).
            for i in 0..RELAY_CHANNEL_CAPACITY {
                let line = format!("{{\"kind\":\"tabs\",\"tabs\":[],\"seq\":{i}}}\n");
                owner_io.write_all(line.as_bytes()).await.unwrap();
            }
            let ended_line = "{\"kind\":\"ended\",\"reason\":\"session_ended\"}\n";
            owner_io.write_all(ended_line.as_bytes()).await.unwrap();
            owner_io.flush().await.unwrap();
            drop(owner_io);

            let (reader, writer) = transport::Connection::over(daemon_io, None).split();
            let lines = BufReader::new(reader).lines();
            let (to_owner, from_viewer) = mpsc::channel(RELAY_CHANNEL_CAPACITY);
            let (to_viewer, mut from_owner) = mpsc::channel(RELAY_CHANNEL_CAPACITY);
            let cancel = owner_tasks.child_token();

            spawn_relay_pumps(&owner_tasks, lines, writer, from_viewer, to_viewer, cancel);

            // Viewer sends one frame concurrently with owner close, triggering EPIPE in
            // `pump_relay_to_owner` while `pump_relay_from_owner` is blocked sending line 65.
            to_owner
                .send("{\"kind\":\"acknowledge\",\"frame\":1}".to_owned())
                .await
                .unwrap();
            clock.sleep(Duration::from_millis(20)).await;

            let mut received = Vec::new();
            while let Some(line) = from_owner.recv().await {
                received.push(line);
            }

            assert_eq!(
                received.len(),
                RELAY_CHANNEL_CAPACITY + 1,
                "EPIPE in pump_relay_to_owner must not abort pump_relay_from_owner before draining final Ended"
            );
            assert_eq!(
                received.last().map(String::as_str),
                Some("{\"kind\":\"ended\",\"reason\":\"session_ended\"}"),
                "final drained line must be the owner's Ended frame"
            );
            owner_tasks.stop().await;
        });
    }

    #[test]
    fn pump_relay_viewer_disconnect_cancels_owner_reader() {
        goodfetch_test_support::runtime().block_on(async {
            let owner_tasks = TaskOwner::root(BlockingPolicy::Inline);
            let clock = Clock::paused(SystemTime::UNIX_EPOCH);
            let (daemon_io, mut owner_io) = tokio::io::duplex(64 * 1024);

            let (reader, writer) = transport::Connection::over(daemon_io, None).split();
            let lines = BufReader::new(reader).lines();
            let (to_owner, from_viewer) = mpsc::channel(RELAY_CHANNEL_CAPACITY);
            let (to_viewer, mut from_owner) = mpsc::channel(RELAY_CHANNEL_CAPACITY);
            let cancel = owner_tasks.child_token();

            spawn_relay_pumps(
                &owner_tasks,
                lines,
                writer,
                from_viewer,
                to_viewer,
                cancel.clone(),
            );

            // Viewer disconnects (`from_viewer.recv() == None`) while owner stays open and silent.
            drop(to_owner);

            let cancelled = tokio::select! {
                () = cancel.cancelled() => true,
                () = clock.sleep(Duration::from_secs(1)) => false,
            };
            assert!(
                cancelled,
                "viewer disconnect must cancel pump_relay_from_owner"
            );
            assert_eq!(
                from_owner.recv().await,
                None,
                "cancelled pump_relay_from_owner must close from_owner"
            );
            let mut buf = [0u8; 16];
            let read_len = owner_io.read(&mut buf).await.unwrap();
            assert_eq!(read_len, 0, "pump_relay_to_owner must shut down writer");
            owner_tasks.stop().await;
        });
    }
}
