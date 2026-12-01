//! A Borrowed browser's connection through its `cdp_url` (ADRs 0056 and
//! 0115): the address is resolved by the engine, through the Run's
//! `network.resolve` mapping, and judged by ADR 0056's address rules before
//! any connection, which reaches only the addresses judged; then the
//! browser's CDP WebSocket carries the driver's messages, each a message
//! of its own, as the debugging pipe carries them NUL-terminated. The
//! connection ends with the Run, and only the engine's own connection
//! closes: a Borrowed browser is never closed.
//!
//! This engine reaches a browser's own `ws://…/devtools/browser/<id>`
//! address; the probe that reads `http://host:port`'s `/json/version`,
//! `wss://` and a Secret reference in `headers`, with one Error code per
//! way the address cannot be used, are the `cdp_url` Session's (#743).
#![expect(
    clippy::disallowed_types,
    reason = "a Borrowed browser's connection is opened here alone, to the addresses its `cdp_url` was judged on, so no other lookup chooses where it goes (ADRs 0056 and 0060)"
)]

use std::pin::Pin;

use crate::browser_run::BrowserRun;
use futures_util::{Sink, SinkExt as _, Stream, StreamExt as _};
use goodfetch_cdp::{CommandLog, Connection, Framer, MAX_FRAME};
use goodfetch_counted_work::CountedWork;
use goodfetch_engine::CallError;
use goodfetch_engine::dns::HostMapping;
use goodfetch_engine::egress::{
    CdpUrlOrigin, EndpointPolicy, Policy, cdp_url_address, judge_cdp_url,
};
use goodfetch_engine::http_client;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::settings::{Resolved, RunSettings};
use goodfetch_protocol::page::cdp_url::{
    CDP_URL_UNREACHABLE, CdpUrlConnectFailure, CdpUrlUnreachableDetails,
};
use goodfetch_protocol::page::{BROWSER_LAUNCH_FAILED, BrowserLaunchFailedDetails};
use goodfetch_protocol::settings::{
    CAPABILITY_UNAVAILABLE, CapabilityUnavailableDetails, SESSION_SOURCE, SETTING_INVALID,
    SettingInvalidDetails,
};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, DuplexStream};
use tokio::net::TcpStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Bytes, Error as WsError, Message, Utf8Bytes};
use tokio_util::sync::CancellationToken;
use url::{Host, Url};

/// How many bytes the engine's end and the bridge buffer between them.
const BUFFER: usize = 1024 * 1024;

/// The only scheme this engine reaches a `cdp_url` by.
const WEBSOCKET: &str = "ws";

/// A `cdp_url` and who gave it.
#[derive(Clone, Debug)]
pub(crate) struct CdpUrl {
    /// The address, as given.
    pub(crate) url: String,
    /// Who gave it.
    pub(crate) origin: CdpUrlOrigin,
}

impl CdpUrl {
    /// The address as details and messages name it, without its query or
    /// credentials.
    pub(crate) fn address(&self) -> String {
        cdp_url_address(&self.url)
    }

    /// The host and port the engine reaches it at, a `ws://` address's
    /// alone.
    pub(crate) fn host_and_port(&self) -> Option<(String, u16)> {
        let parsed = Url::parse(&self.url)
            .ok()
            .filter(|parsed| parsed.scheme() == WEBSOCKET)?;
        let host = match parsed.host()? {
            Host::Ipv6(ip) => ip.to_string(),
            host => host.to_string(),
        };
        Some((host, parsed.port_or_known_default().unwrap_or(80)))
    }
}

/// The `network.resolve` mapping of `settings`.
pub(crate) fn resolve_of(settings: Option<&Resolved>) -> HostMapping {
    settings.map(HostMapping::of).unwrap_or_default()
}

/// Opens the engine's connection to the browser at `cdp_url` for `run`,
/// once ADR 0056's rules allow its address. The connection's driver and
/// its bridge to the WebSocket are tasks of `on`'s owner, the browser's
/// (ADR 0146), whose stop ends the connection.
///
/// # Errors
///
/// `cdp_url_not_allowed` when the rules refuse an address its host
/// resolves to; `capability_unavailable` for an address other than a
/// `ws://` one; `setting_invalid` for a Run whose domain lists hold no
/// host; and `browser_launch_failed` naming the address when nothing
/// answers there as a browser (#743 gives each case its own code).
/// Validates `cdp_url` against ADR 0056's address rules before connecting or
/// waiting on a Human pause approval: parses its host/port, resolves its
/// addresses through `network.resolve`, and judges them with `judge_cdp_url`.
pub(crate) async fn validate_cdp_url(
    run: &BrowserRun,
    cdp_url: &CdpUrl,
) -> Result<Vec<std::net::SocketAddr>, CallError> {
    let address = cdp_url.address();
    let (host, port) = cdp_url
        .host_and_port()
        .ok_or_else(|| unsupported(cdp_url))?;
    let settings = run.identity.settings().map(RunSettings::resolved);
    let addresses = http_client::lookup(&host, port, &resolve_of(settings))
        .await
        .map_err(|_| {
            unreachable(
                &address,
                cdp_url.origin.layer,
                CdpUrlConnectFailure::NameNotResolved,
                "its host has no address",
            )
        })?;
    let policy = session_policy(settings)?;
    let endpoints = settings.map(EndpointPolicy::of).unwrap_or_default();
    judge_cdp_url(&cdp_url.url, &addresses, cdp_url.origin, &policy, endpoints)
        .map_err(|refused| refused.error())?;
    Ok(addresses)
}

pub(crate) async fn connect(
    (run, on): (&BrowserRun, &RunIdentity),
    cdp_url: &CdpUrl,
) -> Result<Connection, CallError> {
    let address = cdp_url.address();
    let addresses = validate_cdp_url(run, cdp_url).await?;
    let stream = TcpStream::connect(addresses.as_slice())
        .await
        .map_err(|error| {
            let failure = if error.kind() == std::io::ErrorKind::ConnectionReset {
                CdpUrlConnectFailure::ConnectionReset
            } else {
                CdpUrlConnectFailure::ConnectionRefused
            };
            unreachable(&address, cdp_url.origin.layer, failure, &error.to_string())
        })?;
    let (socket, _) = tokio_tungstenite::client_async_with_config(
        cdp_url.url.as_str(),
        stream,
        Some(websocket_config()),
    )
    .await
    .map_err(|error| {
        unreachable(
            &address,
            cdp_url.origin.layer,
            CdpUrlConnectFailure::ConnectionReset,
            &error.to_string(),
        )
    })?;
    connect_ws((run, on), &address, socket).await
}

/// Validates that `ws_url` is a loopback `ws://` address (`127.0.0.1` or
/// `::1`) and returns its socket address.
///
/// # Errors
///
/// `browser_launch_failed` when `ws_url` is not a loopback `ws://` address.
pub(crate) fn validate_loopback_ws(ws_url: &str) -> Result<(std::net::IpAddr, u16), CallError> {
    let parsed = Url::parse(ws_url)
        .ok()
        .filter(|parsed| parsed.scheme() == WEBSOCKET)
        .ok_or_else(|| local_unreachable(ws_url, "not a local ws:// address"))?;
    let ip: std::net::IpAddr = match parsed.host() {
        Some(Host::Ipv4(ip)) if ip.is_loopback() => std::net::IpAddr::V4(ip),
        Some(Host::Ipv6(ip)) if ip.is_loopback() => std::net::IpAddr::V6(ip),
        _ => return Err(local_unreachable(ws_url, "not a loopback address")),
    };
    let port = parsed.port_or_known_default().unwrap_or(80);
    Ok((ip, port))
}

/// Connects and upgrades a loopback `ws://` CDP WebSocket using the engine's
/// canonical WebSocket configuration.
///
/// # Errors
///
/// `browser_launch_failed` when `ws_url` is not a loopback `ws://` address or
/// the endpoint refuses the TCP / WebSocket handshake.
pub(crate) async fn open_local_ws(ws_url: &str) -> Result<WebSocketStream<TcpStream>, CallError> {
    let (ip, port) = validate_loopback_ws(ws_url)?;
    let stream = TcpStream::connect((ip, port))
        .await
        .map_err(|error| local_unreachable(ws_url, &error.to_string()))?;
    let (socket, _) =
        tokio_tungstenite::client_async_with_config(ws_url, stream, Some(websocket_config()))
            .await
            .map_err(|error| local_unreachable(ws_url, &error.to_string()))?;
    Ok(socket)
}

/// Bridges an upgraded loopback WebSocket onto a [`goodfetch_cdp::Connection`]
/// without spawning tasks, returning the connection, stoppable driver future,
/// and stoppable WebSocket bridge future for supervised shutdown (issue 2594).
pub(crate) fn bridge_local_ws(
    socket: WebSocketStream<TcpStream>,
    work: CountedWork,
    log: Option<CommandLog>,
    hook: goodfetch_cdp::OwnerHook,
    stop: CancellationToken,
) -> (
    Connection,
    super::launch::Driving,
    Pin<Box<dyn Future<Output = ()> + Send>>,
) {
    let (engine, bridge_end) = tokio::io::duplex(BUFFER);
    let (reader, writer) = tokio::io::split(engine);
    let (connection, driver) = Connection::new_owned(reader, writer, work, log, hook);
    let driving = Box::pin(driver.run_until(stop.clone().cancelled_owned()));
    let bridging = Box::pin(bridge(socket, bridge_end, stop));
    (connection, driving, bridging)
}

/// Opens a CDP connection over WebSocket to an engine-managed loopback
/// server (`ws://127.0.0.1:<port>/`, such as `lightpanda serve`, issue 1653),
/// reusing `goodfetch-cdp`'s `Connection` and the WebSocket bridge without
/// launching a second CDP client.
///
/// # Errors
///
/// `browser_launch_failed` when `ws_url` is not a loopback `ws://` address,
/// the server refuses the connection or the Run trace's CDP log cannot start.
pub(crate) async fn connect_local(
    (run, on): (&BrowserRun, &RunIdentity),
    ws_url: &str,
) -> Result<Connection, CallError> {
    let socket = open_local_ws(ws_url).await?;
    connect_ws((run, on), ws_url, socket).await
}

fn local_unreachable(address: &str, why: &str) -> CallError {
    CallError::new(
        &BROWSER_LAUNCH_FAILED,
        format!("the local browser at {address} cannot be reached: {why}"),
        &BrowserLaunchFailedDetails {
            executable: address.to_owned(),
            exit: None,
        },
    )
}

/// Bridges an already-upgraded CDP WebSocket `socket` onto a
/// [`goodfetch_cdp::Connection`] owned by `on`.
async fn connect_ws(
    (run, on): (&BrowserRun, &RunIdentity),
    address: &str,
    socket: WebSocketStream<TcpStream>,
) -> Result<Connection, CallError> {
    let log = super::command_log::command_log(run)
        .await
        .map_err(|error| {
            CallError::new(
                &BROWSER_LAUNCH_FAILED,
                format!("the Run trace's CDP log cannot start: {error}"),
                &BrowserLaunchFailedDetails {
                    executable: address.to_owned(),
                    exit: None,
                },
            )
        })?;
    let (engine, bridge_end) = tokio::io::duplex(BUFFER);
    let (reader, writer) = tokio::io::split(engine);
    let owner = on.owner().state_owner();
    let hook: goodfetch_cdp::OwnerHook = std::sync::Arc::new(move || owner.interrupted());
    let (connection, driver) = Connection::new_owned(
        reader,
        writer,
        run.identity.metrics().counted_work().clone(),
        log,
        hook,
    );
    on.spawn(async move {
        let ended = driver.run().await;
        tracing::debug!(?ended, "a WebSocket CDP browser connection ended");
    });
    on.spawn(bridge(socket, bridge_end, on.owner().child_token()));
    Ok(connection)
}

/// The WebSocket's limits: a frame and a message as long as the debugging
/// pipe's ([`MAX_FRAME`]), since Chromium sends each CDP message as one
/// frame, and tungstenite's own 16 MiB frame cap ended the connection on a
/// body of about 12 MiB (finding 563-3).
fn websocket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_FRAME))
        .max_frame_size(Some(MAX_FRAME))
}

/// The Session policy a Run's settings give, whose private ranges a
/// `cdp_url` that is an address a page can reach may use.
fn session_policy(settings: Option<&Resolved>) -> Result<Policy, CallError> {
    match settings {
        Some(settings) => Policy::of(settings),
        None => Policy::new(&["*"], &[] as &[&str]),
    }
    .map_err(|invalid| {
        CallError::new(
            &SETTING_INVALID,
            format!(
                "`{}` holds `{}`, which is no host",
                invalid.setting, invalid.entry
            ),
            &SettingInvalidDetails {
                key: invalid.setting.to_owned(),
                layer: None,
                reason: format!("`{}` is no host", invalid.entry),
                limit: None,
                fix: None,
            },
        )
    })
}

/// `capability_unavailable` for a `cdp_url` this engine does not reach.
fn unsupported(cdp_url: &CdpUrl) -> CallError {
    let address = cdp_url.address();
    CallError::new(
        &CAPABILITY_UNAVAILABLE,
        format!(
            "This engine reaches a `cdp_url` only at the browser's own `ws://…/devtools/browser/<id>` address, not `{address}`: give that address, which the browser's `/json/version` lists."
        ),
        &CapabilityUnavailableDetails {
            key: SESSION_SOURCE.name.to_owned(),
            layer: cdp_url.origin.layer,
            kind: "cdp_url".to_owned(),
            fix: "a `ws://…/devtools/browser/<id>` address".to_owned(),
        },
    )
}

/// The failure of reaching the browser at `address` while opening a Borrowed
/// Session (`cdp_url_unreachable`, ADR 0115; tickets #742 and #743).
pub(crate) fn unreachable(
    address: &str,
    layer: goodfetch_protocol::settings::SettingsLayer,
    failure: CdpUrlConnectFailure,
    why: &str,
) -> CallError {
    CallError::new(
        &CDP_URL_UNREACHABLE,
        format!("the browser at {address} cannot be reached: {why}"),
        &CdpUrlUnreachableDetails {
            url: address.to_owned(),
            layer,
            failure,
            fix: "start the browser with remote debugging enabled or check the address".to_owned(),
        },
    )
}

/// Carries the driver's messages between `end`, the engine's side, where
/// each is NUL-terminated, and the browser's WebSocket `socket`, where each
/// is a message, until either side ends or `stopping`; then the engine's
/// own connection closes, and the browser stays. Each way is carried apart
/// and waits only on its own writes, so a large command the engine writes
/// and a large message the browser sends cross without either waiting on
/// the other (finding 563-2), and either way stops at `stopping` whatever
/// it was writing.
///
/// # Cancel safety
///
/// Dropping the future drops the connection; the browser stays.
async fn bridge<S: AsyncRead + AsyncWrite + Unpin>(
    socket: WebSocketStream<S>,
    end: DuplexStream,
    stopping: CancellationToken,
) {
    let (from_engine, to_engine) = tokio::io::split(end);
    let (mut to_browser, from_browser) = socket.split();
    // Either way's end ends the other.
    let ended = stopping.child_token();
    tokio::join!(
        async {
            carry_to_browser(from_engine, &mut to_browser, &ended).await;
            ended.cancel();
        },
        async {
            carry_to_engine(from_browser, to_engine, &ended).await;
            ended.cancel();
        },
    );
    if let Err(error) = to_browser.close().await {
        tracing::debug!(%error, "a Borrowed browser's connection was gone already");
    }
}

/// Carries each message the engine writes to `from_engine`, NUL-terminated,
/// to the browser as one WebSocket message, until either side ends or
/// `ended`.
async fn carry_to_browser<S: Sink<Message> + Unpin>(
    mut from_engine: impl AsyncRead + Unpin,
    to_browser: &mut S,
    ended: &CancellationToken,
) {
    let mut framer = Framer::with_limit(MAX_FRAME);
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = tokio::select! {
            () = ended.cancelled() => return,
            read = from_engine.read(&mut buffer) => read,
        };
        let Ok(read @ 1..) = read else { return };
        framer.push(&buffer[..read]);
        let sent = tokio::select! {
            () = ended.cancelled() => return,
            sent = send_frames(to_browser, &mut framer) => sent,
        };
        if !sent {
            return;
        }
    }
}

/// Carries each WebSocket message the browser sends on `from_browser` to
/// the engine, NUL-terminated, until either side ends or `ended`.
async fn carry_to_engine(
    mut from_browser: impl Stream<Item = Result<Message, WsError>> + Unpin,
    mut to_engine: impl AsyncWrite + Unpin,
    ended: &CancellationToken,
) {
    loop {
        let message = tokio::select! {
            () = ended.cancelled() => return,
            message = from_browser.next() => message,
        };
        let text = match message {
            Some(Ok(Message::Text(text))) => Bytes::from(text),
            Some(Ok(Message::Binary(bytes))) => bytes,
            Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => continue,
            Some(Ok(Message::Close(_)) | Err(_)) | None => return,
        };
        let written = tokio::select! {
            () = ended.cancelled() => return,
            written = async {
                to_engine.write_all(&text).await?;
                to_engine.write_all(&[0]).await
            } => written,
        };
        if written.is_err() {
            return;
        }
    }
}

/// Sends each whole message `framer` holds; false once the socket or a
/// message failed.
async fn send_frames<S: Sink<Message> + Unpin>(to_browser: &mut S, framer: &mut Framer) -> bool {
    loop {
        match framer.next_frame() {
            Ok(Some(frame)) => {
                let Ok(text) = Utf8Bytes::try_from(frame) else {
                    return false;
                };
                if to_browser.send(Message::Text(text)).await.is_err() {
                    return false;
                }
            }
            Ok(None) => return true,
            Err(_) => return false,
        }
    }
}

/// The engine -> client half of a `run.borrow()` CDP relay: reads NUL-delimited
/// CDP commands emitted by `goodfetch-cdp::Connection` as raw UTF-8 strings
/// without parsing them into a `Value`.
pub(crate) struct RelayedOutgoing {
    from_engine: tokio::io::ReadHalf<DuplexStream>,
    framer: Framer,
    buffer: Vec<u8>,
}

impl RelayedOutgoing {
    /// Reads the next complete CDP command frame as raw UTF-8 JSON text;
    /// returns `None` once the engine's connection closes or a frame is
    /// invalid.
    pub(crate) async fn next_frame(&mut self) -> Option<String> {
        loop {
            match self.framer.next_frame() {
                Ok(Some(frame)) => return String::from_utf8(frame.to_vec()).ok(),
                Ok(None) => {}
                Err(_) => return None,
            }
            let read = self.from_engine.read(&mut self.buffer).await.ok()?;
            if read == 0 {
                return None;
            }
            self.framer.push(&self.buffer[..read]);
        }
    }
}

/// The client -> engine half of a `run.borrow()` CDP relay: writes raw CDP
/// JSON frames from the client's borrowed browser into `goodfetch-cdp`'s
/// NUL-delimited pipe without parsing them into a `Value`.
pub(crate) struct RelayedIncoming {
    to_engine: tokio::io::WriteHalf<DuplexStream>,
}

impl RelayedIncoming {
    /// Writes one raw CDP JSON frame into the engine's `Connection` pipe.
    pub(crate) async fn write_frame(&mut self, frame: &str) -> std::io::Result<()> {
        self.to_engine.write_all(frame.as_bytes()).await?;
        self.to_engine.write_all(&[0]).await?;
        self.to_engine.flush().await
    }
}

/// Creates a `goodfetch-cdp::Connection` backed by an in-process duplex pipe
/// for a `run.borrow()` relay (ADRs 0056, 0089, 0140): commands cross
/// `Connection::send_raw` once and each frame crosses as raw UTF-8 text.
pub(crate) async fn connect_relayed(
    (run, on): (&BrowserRun, &RunIdentity),
    label: &str,
) -> Result<(Connection, RelayedOutgoing, RelayedIncoming), CallError> {
    let log = super::command_log::command_log(run)
        .await
        .map_err(|error| {
            CallError::new(
                &BROWSER_LAUNCH_FAILED,
                format!("the Run trace's CDP log cannot start: {error}"),
                &BrowserLaunchFailedDetails {
                    executable: label.to_owned(),
                    exit: None,
                },
            )
        })?;
    let (engine, relay_end) = tokio::io::duplex(BUFFER);
    let (reader, writer) = tokio::io::split(engine);
    let (connection, driver) = Connection::new(
        reader,
        writer,
        run.identity.metrics().counted_work().clone(),
        log,
    );
    on.spawn(async move {
        let ended = driver.run().await;
        tracing::debug!(?ended, "a run.borrow() relayed browser connection ended");
    });
    let (from_engine, to_engine) = tokio::io::split(relay_end);
    let outgoing = RelayedOutgoing {
        from_engine,
        framer: Framer::with_limit(MAX_FRAME),
        buffer: vec![0; 64 * 1024],
    };
    let incoming = RelayedIncoming { to_engine };
    Ok((connection, outgoing, incoming))
}

#[cfg(test)]
mod tests;
