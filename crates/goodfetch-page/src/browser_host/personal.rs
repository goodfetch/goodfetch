//! Engine-side listener and token registry for a person's own outbound
//! `browser-host --connect` process (ADRs 0056 and 0096; ticket #756).
//!
//! Each `browser.host = { address, token/token_file, mode = "personal" }` Run
//! registers its Session-scoped token against the loopback address it listens
//! on. When the person's Browser host connects out, sends its `hello`
//! (`Surface::BrowserHost`), and authenticates with that token, the listener
//! replies with the settled lower minor and hands the live connection to the
//! Session (or wakes an `Offline` Session on reconnect).
#![expect(
    clippy::disallowed_types,
    reason = "the personal host waiter map is locked only for insert/lookup/remove, never across `.await` (ADR 0060)"
)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};

use goodfetch_engine::framing::{MAX_MESSAGE_BYTES, decode};
use goodfetch_engine::tasks::{TaskOwner, TaskStarter};
use goodfetch_engine::transport::{Connection, DaemonListener, Network};
use goodfetch_engine::{CallError, Identity, wire};
use goodfetch_protocol::catalog::PROTOCOL_VERSION;
use goodfetch_protocol::connection::{EngineInstance, HELLO, HelloParams, HelloResult, Surface};
use goodfetch_protocol::jsonrpc::{
    ErrorData, ErrorObject, ErrorResponse, ProtocolFailure, RequestId, Version,
};
use serde_json::{Map, Value};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::negotiation::NegotiatedProtocol;
use super::unreachable_error;

/// One authenticated outbound `browser-host --connect` connection after its
/// `hello` exchange succeeded.
pub(super) struct AcceptedPersonalHost {
    pub(super) connection: Connection,
    pub(super) negotiated: NegotiatedProtocol,
}

struct RegisteredWaiter {
    id: u64,
    token: String,
    tx: mpsc::Sender<AcceptedPersonalHost>,
}

struct ListenerEntry {
    shutdown: CancellationToken,
    waiters: Arc<Mutex<Vec<RegisteredWaiter>>>,
}

/// Unregisters a personal Browser host waiter (and shuts down the listener if
/// it was the last waiter on that address) when dropped.
pub(super) struct PersonalWaiterGuard {
    registry: Arc<PersonalHostRegistry>,
    addr: SocketAddr,
    waiter_id: u64,
}

impl Drop for PersonalWaiterGuard {
    fn drop(&mut self) {
        self.registry.unregister(self.addr, self.waiter_id);
    }
}

/// Engine-wide registry of loopback listeners accepting outbound
/// `browser-host --connect` connections.
#[derive(Default)]
pub(super) struct PersonalHostRegistry {
    state: Mutex<RegistryState>,
}

#[derive(Default)]
struct RegistryState {
    next_id: u64,
    listeners: BTreeMap<SocketAddr, ListenerEntry>,
}

impl PersonalHostRegistry {
    fn lock(&self) -> std::sync::MutexGuard<'_, RegistryState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Registers `token` on `addr`, starting a loopback listener on `addr` if
    /// none is active yet, and returns a bounded receiver for authenticated
    /// connections plus a guard that unregisters on drop.
    pub(super) async fn register(
        self: &Arc<Self>,
        addr: SocketAddr,
        token: String,
        identity: Identity,
        parent_owner: &TaskStarter,
    ) -> Result<(mpsc::Receiver<AcceptedPersonalHost>, PersonalWaiterGuard), CallError> {
        let (tx, rx) = mpsc::channel::<AcceptedPersonalHost>(8);

        let maybe_waiter_id = {
            let mut state = self.lock();
            if let Some(waiters) = state.listeners.get(&addr).map(|e| Arc::clone(&e.waiters)) {
                state.next_id = state.next_id.saturating_add(1);
                let id = state.next_id;
                waiters
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(RegisteredWaiter {
                        id,
                        token: token.clone(),
                        tx: tx.clone(),
                    });
                Some(id)
            } else {
                None
            }
        };

        if let Some(waiter_id) = maybe_waiter_id {
            return Ok((
                rx,
                PersonalWaiterGuard {
                    registry: Arc::clone(self),
                    addr,
                    waiter_id,
                },
            ));
        }

        let (listener, _endpoint) = Network::Os.listen_at(addr).await.map_err(|error| {
            unreachable_error(format!(
                "could not bind personal Browser host listener at `{addr}`: {error}"
            ))
        })?;

        let shutdown = CancellationToken::new();
        let waiters = Arc::new(Mutex::new(Vec::new()));
        let owner = parent_owner.child();

        let waiter_id = {
            let mut state = self.lock();
            state.next_id = state.next_id.saturating_add(1);
            let id = state.next_id;
            if let Some(existing) = state.listeners.get(&addr) {
                // Another task raced and bound the listener first; join it.
                drop(listener);
                existing
                    .waiters
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(RegisteredWaiter { id, token, tx });
                return Ok((
                    rx,
                    PersonalWaiterGuard {
                        registry: Arc::clone(self),
                        addr,
                        waiter_id: id,
                    },
                ));
            }
            waiters
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(RegisteredWaiter { id, token, tx });
            state.listeners.insert(
                addr,
                ListenerEntry {
                    shutdown: shutdown.clone(),
                    waiters: Arc::clone(&waiters),
                },
            );
            id
        };

        spawn_accept_loop(parent_owner, owner, listener, shutdown, waiters, identity);

        Ok((
            rx,
            PersonalWaiterGuard {
                registry: Arc::clone(self),
                addr,
                waiter_id,
            },
        ))
    }

    fn unregister(&self, addr: SocketAddr, waiter_id: u64) {
        let mut state = self.lock();
        let should_remove = if let Some(entry) = state.listeners.get(&addr) {
            let mut waiters = entry.waiters.lock().unwrap_or_else(PoisonError::into_inner);
            waiters.retain(|w| w.id != waiter_id);
            waiters.is_empty()
        } else {
            false
        };
        if should_remove && let Some(entry) = state.listeners.remove(&addr) {
            entry.shutdown.cancel();
        }
    }
}

fn spawn_accept_loop(
    parent: &TaskStarter,
    owner: TaskOwner,
    mut listener: DaemonListener,
    shutdown: CancellationToken,
    waiters: Arc<Mutex<Vec<RegisteredWaiter>>>,
    identity: Identity,
) {
    parent.spawn(async move {
        let tasks = owner.clone();
        loop {
            let connection = tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                accepted = listener.accept() => match accepted {
                    Ok(connection) => connection,
                    Err(_) => continue,
                },
            };
            let waiters = Arc::clone(&waiters);
            let identity = identity.clone();
            let conn_shutdown = shutdown.clone();
            tasks.spawn(async move {
                let _ =
                    handle_inbound_connection(connection, waiters, identity, conn_shutdown).await;
            });
        }
        owner.stop().await;
    });
}

async fn read_hello_line(
    reader: &mut goodfetch_engine::transport::ConnectionReader,
    shutdown: &CancellationToken,
) -> Result<Vec<u8>, ()> {
    let mut line = Vec::new();
    let mut byte = [0_u8; 1];
    loop {
        let read = tokio::select! {
            biased;
            () = shutdown.cancelled() => return Err(()),
            res = reader.read(&mut byte) => res,
        };
        match read {
            Ok(0) | Err(_) => return Err(()),
            Ok(_) if byte[0] == b'\n' => return Ok(line),
            Ok(_) => {
                line.push(byte[0]);
                if line.len() > MAX_MESSAGE_BYTES {
                    return Err(());
                }
            }
        }
    }
}

async fn handle_inbound_connection(
    connection: Connection,
    waiters: Arc<Mutex<Vec<RegisteredWaiter>>>,
    identity: Identity,
    shutdown: CancellationToken,
) -> Result<(), ()> {
    let (mut reader, mut writer) = connection.split();
    let line = read_hello_line(&mut reader, &shutdown).await?;
    let (id, params) = parse_hello(&mut writer, line).await?;
    let (tx, negotiated) = verify_hello(&mut writer, &id, &params, &waiters).await?;

    let result = HelloResult {
        protocol_version: PROTOCOL_VERSION.min(params.protocol_version),
        product: identity.product,
        product_version: identity.product_version,
        engine_instance: EngineInstance::new("personal-browser-host-listener"),
        private_endpoint: None,
        max_calls_in_flight: std::num::NonZeroU64::new(256),
        timeouts: Vec::new(),
    };
    let reply_line = wire::success_line(&id, &result).map_err(|_| ())?;
    writer.write_all(&reply_line).await.map_err(|_| ())?;
    writer.flush().await.map_err(|_| ())?;

    let connection = Connection::rejoin(reader, writer);
    let _ = tx
        .send(AcceptedPersonalHost {
            connection,
            negotiated,
        })
        .await;
    Ok(())
}

async fn parse_hello(
    writer: &mut goodfetch_engine::transport::ConnectionWriter,
    line: Vec<u8>,
) -> Result<(RequestId, HelloParams), ()> {
    let Ok(goodfetch_engine::framing::Incoming::Request { id, call }) = decode(line) else {
        return Err(());
    };
    if call.method() != HELLO {
        let _ = send_error(
            writer,
            id,
            ProtocolFailure::InvalidRequest.code(),
            ProtocolFailure::InvalidRequest.name(),
            "expected `hello` as first message from Browser host",
        )
        .await;
        return Err(());
    }
    let Some(params) = call
        .params()
        .and_then(|raw| serde_json::from_str::<HelloParams>(raw).ok())
    else {
        let _ = send_error(
            writer,
            id,
            ProtocolFailure::InvalidParams.code(),
            ProtocolFailure::InvalidParams.name(),
            "unreadable `hello` params from Browser host",
        )
        .await;
        return Err(());
    };
    if params.surface != Surface::BrowserHost {
        let _ = send_error(
            writer,
            id,
            ProtocolFailure::InvalidParams.code(),
            ProtocolFailure::InvalidParams.name(),
            "only `surface = \"browser_host\"` may connect to the personal Browser host listener",
        )
        .await;
        return Err(());
    }
    Ok((id, params))
}

async fn verify_hello(
    writer: &mut goodfetch_engine::transport::ConnectionWriter,
    id: &RequestId,
    params: &HelloParams,
    waiters: &Mutex<Vec<RegisteredWaiter>>,
) -> Result<(mpsc::Sender<AcceptedPersonalHost>, NegotiatedProtocol), ()> {
    let presented = params.token.as_deref().unwrap_or_default();
    let matched_tx = {
        let guard = waiters.lock().unwrap_or_else(PoisonError::into_inner);
        guard
            .iter()
            .find(|w| constant_time_eq(w.token.as_bytes(), presented.as_bytes()))
            .map(|w| w.tx.clone())
    };
    let Some(tx) = matched_tx else {
        let _ = send_error(
            writer,
            id.clone(),
            ProtocolFailure::InvalidRequest.code(),
            "unauthenticated",
            "Browser host token was not recognized for any active Session",
        )
        .await;
        return Err(());
    };
    if let Some((message, _)) =
        goodfetch_engine::rpc::version_refusal(params.protocol_version, true)
    {
        let _ = send_error(
            writer,
            id.clone(),
            ProtocolFailure::InvalidRequest.code(),
            "protocol_version_unsupported",
            &message,
        )
        .await;
        return Err(());
    }
    let Ok(negotiated) = NegotiatedProtocol::settle(PROTOCOL_VERSION, params.protocol_version)
    else {
        let _ = send_error(
            writer,
            id.clone(),
            ProtocolFailure::InvalidRequest.code(),
            "protocol_version_unsupported",
            "Browser host protocol major differs from engine",
        )
        .await;
        return Err(());
    };
    Ok((tx, negotiated))
}

async fn send_error(
    writer: &mut goodfetch_engine::transport::ConnectionWriter,
    id: RequestId,
    jsonrpc_code: i32,
    code: &str,
    message: &str,
) -> Result<(), ()> {
    let line = wire::line(&ErrorResponse {
        jsonrpc: Version,
        id: Some(id),
        error: ErrorObject {
            code: jsonrpc_code,
            message: message.to_owned(),
            data: ErrorData {
                code: code.to_owned(),
                retryable: false,
                details: Map::<String, Value>::new(),
            },
        },
    });
    writer.write_all(&line).await.map_err(|_| ())?;
    writer.flush().await.map_err(|_| ())?;
    Ok(())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
