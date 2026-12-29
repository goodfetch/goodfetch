//! A Client's wire Link to an engine (ADRs 0024, 0069, 0080, 0093 and 0098):
//! opening a Connection with `hello`, sending JSON-RPC requests and credit
//! notifications, reading replies and notifications while listening for
//! `SIGINT`/`SIGTERM`, and building the `daemon_unreachable` and
//! `connection_lost` errors shared by [`super::daemon`] and
//! [`super::engine_choice`].

use std::fmt;
use std::future::Future;
use std::io;
use std::path::PathBuf;

use goodfetch_engine::transport::{self, Connection};
use goodfetch_engine::{CallError, Identity};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{
    CONNECTION_LOST, EngineInstance, HELLO, HelloParams, Surface,
};
use goodfetch_protocol::daemon::{
    DAEMON_UNREACHABLE, DaemonEndpoint, DaemonToken, DaemonUnreachableDetails,
};
use goodfetch_protocol::events::{CREDIT, CreditParams};
use goodfetch_protocol::jsonrpc::{
    ErrorObject, Message, Notification, Request, RequestId, Version,
};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader, Lines,
};

use super::exit_codes;
use super::wire_record::{RECEIVED, SENT, record_wire};

/// How the CLI or MCP server connects to a Daemon: either a plain local/loopback
/// [`DaemonEndpoint`], or a TLS-wrapped newline-delimited JSON-RPC connection
/// (`wss://` or a local TLS foreground Daemon, ADR 0049).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DaemonTarget {
    Plain(DaemonEndpoint),
    Tls {
        host: String,
        port: u16,
        /// Display label (`wss://...`) shown in diagnostics.
        label: String,
        /// Extra PEM root bundle (`SSL_CERT_FILE` or `daemon.tls.cert_file`).
        ca_file: Option<PathBuf>,
        /// For local loopback `daemon health` probes where the self-signed
        /// certificate names `localhost` rather than `127.0.0.1`.
        loopback_localhost_fallback: bool,
    },
}

impl DaemonTarget {
    /// The underlying plain endpoint when this target is not TLS-wrapped.
    pub(super) fn plain_endpoint(&self) -> Option<&DaemonEndpoint> {
        match self {
            Self::Plain(endpoint) => Some(endpoint),
            Self::Tls { .. } => None,
        }
    }
}

impl fmt::Display for DaemonTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Plain(endpoint) => write!(f, "{endpoint}"),
            Self::Tls { label, .. } => write!(f, "{label}"),
        }
    }
}

/// Opens a newline-delimited JSON-RPC [`Connection`] to `target`.
pub(super) async fn connect_target(target: &DaemonTarget) -> io::Result<Connection> {
    match target {
        DaemonTarget::Plain(endpoint) => transport::connect_daemon(endpoint).await,
        DaemonTarget::Tls {
            host,
            port,
            ca_file,
            loopback_localhost_fallback,
            ..
        } => {
            let first = transport::connect_daemon_tls(host, *port, host, ca_file.as_deref()).await;
            if first.is_ok() || !*loopback_localhost_fallback || host == "localhost" {
                return first;
            }
            transport::connect_daemon_tls(host, *port, "localhost", ca_file.as_deref()).await
        }
    }
}

/// The id of `hello`.
const HELLO_ID: i64 = 0;

/// How a call that answered no result failed, as [`super::engine_choice::Answer`] says it.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Failed {
    /// The engine's error, or its refusal of `hello`.
    #[error("{}", .0.message)]
    Error(ErrorObject),
    /// Under `--daemon`, the Daemon's refusal of `hello` by Product or by
    /// protocol version.
    #[error("{}", .0.message)]
    Refused(ErrorObject),
    /// No call was made, for the reason its Error code says.
    #[error("{}", .0.message)]
    Unanswered(ErrorObject),
    /// The command was interrupted, or sent `SIGTERM`.
    #[error("the command was interrupted")]
    Interrupted(Interrupt),
}

/// What stopped a command before its call was answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interrupt {
    /// `SIGINT` (Ctrl-C), or `CTRL_BREAK_EVENT` on Windows.
    Interrupted,
    /// `SIGTERM`, as a service manager or `kill` sends.
    Terminated,
}

impl Interrupt {
    /// Its row of the exit-code table: `130` or `143`, the shell's `128`
    /// plus the signal's number.
    pub fn exit_code(self) -> u8 {
        match self {
            Self::Interrupted => exit_codes::INTERRUPTED,
            Self::Terminated => exit_codes::TERMINATED,
        }
    }
}

/// The failure of a command that reached no Daemon, as `message` says,
/// and what to do, `fix`: `daemon_unreachable`, which exits its group's
/// row, `8`.
pub fn unreachable(message: String, fix: &str) -> ErrorObject {
    let details = DaemonUnreachableDetails {
        fix: fix.to_owned(),
    };
    CallError::new(&DAEMON_UNREACHABLE, message, &details).to_error_object()
}

/// The `hello` of a Client of the executable `identity` names that needs
/// `needs`, carrying `token`, the Daemon's, which an Attached engine takes
/// none of.
pub(crate) fn hello(
    identity: &Identity,
    needs: Product,
    token: Option<&DaemonToken>,
) -> HelloParams {
    HelloParams {
        token: token.map(|token| token.expose().to_owned()),
        needs: Some(needs),
        ..HelloParams::new(Surface::Cli, identity.product_version.clone())
    }
}

/// The failure of a call whose Connection to the Daemon at `endpoint`
/// dropped before `method` was answered: `connection_lost`, which exits
/// its group's row, `8`.
pub fn connection_lost(endpoint: &DaemonEndpoint, method: &str) -> ErrorObject {
    connection_lost_at(endpoint, method)
}

/// Internal variant of [`connection_lost`] accepting any displayable Daemon
/// target (including TLS `wss://` endpoints).
pub(super) fn connection_lost_at(endpoint: &dyn std::fmt::Display, method: &str) -> ErrorObject {
    let details = json!({
        "fix": "Check whether the call took effect, then run the command again; `daemon status` shows whether the Daemon still runs.",
    });
    CallError::new(
        &CONNECTION_LOST,
        format!(
            "The Connection to the Daemon at {endpoint} dropped before it answered `{method}`, so whether the call took effect is unknown."
        ),
        &details,
    )
    .to_error_object()
}

/// Why opening a Connection with `hello` failed.
pub(crate) enum Opening {
    /// Nothing answered at the endpoint.
    Unreachable,
    /// The engine closed the Connection before it answered.
    Gone,
    /// The engine refused this Client.
    Refused(ErrorObject),
    /// The Daemon refused this Client and hands over to its major's pick.
    HandOver(ErrorObject),
    /// The command was interrupted first.
    Interrupted(Interrupt),
}

/// The next event on a [`Link`] that also polls an input stream.
pub(super) enum Turn<T> {
    /// An interrupt signal arrived.
    Interrupted(Interrupt),
    /// Input values are ready to send.
    Input(T),
    /// A JSON-RPC message arrived, or `None` once the Connection closed.
    Message(Option<Message>),
}

/// The Client's end of the Connection: the one Daemon client, which a
/// generated command and the `daemon` commands both open.
pub(crate) struct Link {
    lines: Lines<BufReader<Box<dyn AsyncRead + Send + Unpin>>>,
    writer: Box<dyn AsyncWrite + Send + Unpin>,
    /// The operation of the call in flight, or last made.
    method: String,
    /// The engine instance returned in `hello`, used to build `after: LastRead`
    /// when following an `events.subscribe` `StreamRedirect` (ADR 0055).
    engine_instance: Option<EngineInstance>,
    /// The signals that interrupt the command, listened for from the
    /// Connection's opening to its end; none for a Link that leaves them
    /// to their default, as a `daemon` command's does.
    interrupts: Interrupts,
}

impl Link {
    /// The Client's end of `connection`, listening for `interrupts`; called
    /// on the command's runtime.
    pub(super) fn of(connection: Connection, interrupts: Interrupts) -> Self {
        let (reader, writer) = connection.split();
        Self::from_halves(Box::new(reader), Box::new(writer), interrupts)
    }

    /// Builds a [`Link`] over arbitrary split async streams (such as a
    /// single-hop redirected WebSocket) reusing `interrupts` (ADR 0055).
    pub(super) fn from_halves(
        reader: Box<dyn AsyncRead + Send + Unpin>,
        writer: Box<dyn AsyncWrite + Send + Unpin>,
        interrupts: Interrupts,
    ) -> Self {
        Self {
            lines: BufReader::new(reader).lines(),
            writer,
            method: HELLO.to_owned(),
            engine_instance: None,
            interrupts,
        }
    }

    /// A Connection to the Daemon at `target`, opened with `hello`; once
    /// connected, it listens for the interrupts `interrupts` gives, on the
    /// command's runtime.
    pub(super) async fn open(
        target: &DaemonTarget,
        hello: &HelloParams,
        interrupts: fn() -> Interrupts,
    ) -> Result<Self, Opening> {
        let connection = connect_target(target)
            .await
            .map_err(|_| Opening::Unreachable)?;
        let mut link = Self::of(connection, interrupts());
        match link.hello(hello).await {
            Ok(()) => Ok(link),
            Err(failure) => {
                link.close().await;
                Err(failure)
            }
        }
    }

    /// The operation of the call in flight, or last made.
    pub(super) fn method(&self) -> &str {
        &self.method
    }

    /// Records `method` as the operation of the call now in flight.
    pub(super) fn set_method(&mut self, method: &str) {
        method.clone_into(&mut self.method);
    }

    /// The engine instance reported by `hello`, if available.
    pub(super) fn engine_instance(&self) -> Option<&EngineInstance> {
        self.engine_instance.as_ref()
    }

    /// Moves this Link's signal listener out (leaving [`Interrupts::none`])
    /// so a single-hop redirected [`Link`] shares the exact same
    /// `SIGINT`/`SIGTERM` handles without double-registering OS signal
    /// listeners.
    pub(super) fn take_interrupts(&mut self) -> Interrupts {
        std::mem::replace(&mut self.interrupts, Interrupts::none())
    }

    /// Restores a signal listener previously moved via [`Self::take_interrupts`].
    pub(super) fn restore_interrupts(&mut self, interrupts: Interrupts) {
        self.interrupts = interrupts;
    }

    /// Closes the Connection.
    pub(crate) async fn close(&mut self) {
        let _ = self.writer.shutdown().await;
    }

    /// Calls `method` with `params` as the call `id`, and reads its reply:
    /// its result, its error, or `None` once the engine closed the
    /// Connection. An error whose id is null, the engine's answer to a
    /// message it could not read, is its reply, as it is to a command's
    /// call; events and other replies are not.
    pub(crate) async fn request(
        &mut self,
        id: i64,
        method: &str,
        params: Value,
    ) -> Result<Value, Option<ErrorObject>> {
        method.clone_into(&mut self.method);
        if !self.send(&request(id, method, params)).await {
            return Err(None);
        }
        let id = RequestId::Number(id);
        loop {
            match next(&mut self.lines).await {
                None => return Err(None),
                Some(Message::Response(response)) if response.id == id => {
                    return Ok(response.result);
                }
                Some(Message::Error(failure))
                    if failure.id.is_none() || failure.id.as_ref() == Some(&id) =>
                {
                    return Err(Some(failure.error));
                }
                Some(_) => {}
            }
        }
    }

    /// Sends the call `id` of `method` with `params`, whose answer
    /// [`Self::heard`] gives.
    pub(super) async fn begin(
        &mut self,
        id: i64,
        method: &str,
        params: Value,
    ) -> Result<(), Failed> {
        method.clone_into(&mut self.method);
        if self.send(&request(id, method, params)).await {
            Ok(())
        } else {
            Err(self.gone())
        }
    }

    /// Grants the call `id` `credits` more events.
    pub(super) async fn grant(&mut self, id: i64, credits: u32) -> Result<(), Failed> {
        if self.credit(id, credits).await {
            Ok(())
        } else {
            Err(self.gone())
        }
    }

    /// The next message the engine sends, or how the conversation failed:
    /// interrupted, or its Connection closed.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses no message and no signal.
    pub(super) async fn heard(&mut self) -> Result<Message, Failed> {
        tokio::select! {
            interrupt = self.interrupts.next() => Err(Failed::Interrupted(interrupt)),
            message = next(&mut self.lines) => message.ok_or_else(|| self.gone()),
        }
    }

    /// Waits for the next interrupt, engine message, or (when `wants_input`)
    /// `input` batch.
    pub(super) async fn next_or_input<T>(
        &mut self,
        input: impl Future<Output = T>,
        wants_input: bool,
    ) -> Turn<T> {
        tokio::select! {
            interrupt = self.interrupts.next() => Turn::Interrupted(interrupt),
            ready = input, if wants_input => Turn::Input(ready),
            message = next(&mut self.lines) => Turn::Message(message),
        }
    }

    /// The failure of a conversation whose Connection ended before the last
    /// call made was answered.
    fn gone(&self) -> Failed {
        Failed::Unanswered(unanswered(&self.method))
    }

    /// Says `hello` (request ID `0`) and reads its answer.
    pub(super) async fn hello(&mut self, hello: &HelloParams) -> Result<(), Opening> {
        self.hello_with_id(HELLO_ID, hello).await
    }

    /// Says `hello` with explicit request ID `id` and reads its answer.
    pub(super) async fn hello_with_id(
        &mut self,
        id: i64,
        hello: &HelloParams,
    ) -> Result<(), Opening> {
        let hello = serde_json::to_value(hello).expect("invariant: hello encodes");
        if !self.send(&request(id, HELLO, hello)).await {
            return Err(Opening::Gone);
        }
        let expected = RequestId::Number(id);
        loop {
            tokio::select! {
                interrupt = self.interrupts.next() => return Err(Opening::Interrupted(interrupt)),
                message = next(&mut self.lines) => match message {
                    None => return Err(Opening::Gone),
                    Some(Message::Response(response)) if response.id == expected => {
                        self.engine_instance = response
                            .result
                            .get("engine_instance")
                            .and_then(Value::as_str)
                            .map(EngineInstance::new);
                        return Ok(());
                    }
                    // An error whose id is null answers a message the
                    // engine could not read, which can only be `hello`.
                    Some(Message::Error(failure)) if failure.id.is_none() || failure.id.as_ref() == Some(&expected) => {
                        let handover = failure.error.data.details.get("handover").and_then(Value::as_bool);
                        return Err(if handover == Some(true) {
                            Opening::HandOver(failure.error)
                        } else {
                            Opening::Refused(failure.error)
                        });
                    }
                    Some(_) => {}
                },
            }
        }
    }

    /// Grants the call `id` `credits` more events or chunks.
    pub(super) async fn credit(&mut self, id: i64, credits: u32) -> bool {
        let id = RequestId::Number(id);
        self.send(&notification(CREDIT, &CreditParams { id, credits }))
            .await
    }

    /// Writes `message` as one line; `false` when the engine is gone.
    pub(super) async fn send(&mut self, message: &impl Serialize) -> bool {
        let mut line = serde_json::to_vec(message).expect("invariant: a message encodes");
        record_wire(SENT, &line);
        line.push(b'\n');
        self.writer.write_all(&line).await.is_ok() && self.writer.flush().await.is_ok()
    }
}

/// The next message the engine sends on `lines`, or `None` once it closed
/// the Connection; a line that is no message is passed over.
///
/// # Cancel safety
///
/// Dropping the future loses no message: `Lines::next_line` keeps a line
/// it read part of.
async fn next(lines: &mut Lines<BufReader<Box<dyn AsyncRead + Send + Unpin>>>) -> Option<Message> {
    loop {
        let line = lines.next_line().await.ok()??;
        if let Ok(message) = serde_json::from_str(&line) {
            record_wire(RECEIVED, line.as_bytes());
            return Some(message);
        }
    }
}

/// The signals that interrupt a command (`SIGINT`, or Ctrl-C and
/// `CTRL_BREAK_EVENT` on Windows) or end it (`SIGTERM`), each listened for
/// from its creation on, so one that arrives while the command handles the
/// last, such as a second interrupt while a stop is sent, waits for the
/// next look; a signal the CLI cannot listen for never arrives.
pub(crate) struct Interrupts {
    #[cfg(unix)]
    interrupt: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    terminate: Option<tokio::signal::unix::Signal>,
    #[cfg(windows)]
    ctrl_c: Option<tokio::signal::windows::CtrlC>,
    /// `CTRL_BREAK_EVENT`, which a process group gets where Unix sends
    /// `SIGINT` (ADR 0093).
    #[cfg(windows)]
    ctrl_break: Option<tokio::signal::windows::CtrlBreak>,
}

impl Interrupts {
    /// None: the signals keep their default, which ends the process, as
    /// they do for a `daemon` command, which installs no listener.
    pub(crate) fn none() -> Self {
        Self {
            #[cfg(unix)]
            interrupt: None,
            #[cfg(unix)]
            terminate: None,
            #[cfg(windows)]
            ctrl_c: None,
            #[cfg(windows)]
            ctrl_break: None,
        }
    }

    /// Listens for them; called on the command's runtime.
    #[cfg(unix)]
    pub(super) fn listening() -> Self {
        use tokio::signal::unix::{SignalKind, signal};
        Self {
            interrupt: signal(SignalKind::interrupt()).ok(),
            terminate: signal(SignalKind::terminate()).ok(),
        }
    }

    /// Listens for them; called on the command's runtime.
    #[cfg(windows)]
    pub(super) fn listening() -> Self {
        Self {
            ctrl_c: tokio::signal::windows::ctrl_c().ok(),
            ctrl_break: tokio::signal::windows::ctrl_break().ok(),
        }
    }

    /// The next one, once it arrives.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses no signal.
    #[cfg(unix)]
    pub(super) async fn next(&mut self) -> Interrupt {
        tokio::select! {
            () = received(self.interrupt.as_mut().map(tokio::signal::unix::Signal::recv)) => Interrupt::Interrupted,
            () = received(self.terminate.as_mut().map(tokio::signal::unix::Signal::recv)) => Interrupt::Terminated,
        }
    }

    /// The next one, once it arrives.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses no signal.
    #[cfg(windows)]
    pub(super) async fn next(&mut self) -> Interrupt {
        tokio::select! {
            () = received(self.ctrl_c.as_mut().map(tokio::signal::windows::CtrlC::recv)) => Interrupt::Interrupted,
            () = received(self.ctrl_break.as_mut().map(tokio::signal::windows::CtrlBreak::recv)) => Interrupt::Interrupted,
        }
    }
}

/// Resolves once the signal `listening` waits for arrives; never when the
/// CLI cannot listen for it.
async fn received(listening: Option<impl Future<Output = Option<()>>>) {
    let arrived = match listening {
        Some(listening) => listening.await.is_some(),
        None => false,
    };
    if !arrived {
        std::future::pending::<()>().await;
    }
}

pub(super) fn request(id: i64, method: &str, params: Value) -> Request {
    Request {
        jsonrpc: Version,
        id: RequestId::Number(id),
        method: method.to_owned(),
        params: Some(params),
    }
}

pub(super) fn notification(method: &str, params: &impl Serialize) -> Notification {
    Notification {
        jsonrpc: Version,
        method: method.to_owned(),
        params: Some(serde_json::to_value(params).expect("invariant: params encode")),
    }
}

/// The failure of a Connection that ended before `method` was answered.
pub(super) fn unanswered(method: &str) -> ErrorObject {
    exit_codes::internal(format!(
        "The engine closed the Connection before it answered `{method}`."
    ))
}
