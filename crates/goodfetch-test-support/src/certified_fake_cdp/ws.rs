//! Loopback WebSocket server transport for [`CertifiedFakeCdp`], matching the
//! transport surface of `chrome_for_testing_debugged`.
#![expect(
    clippy::disallowed_methods,
    reason = "test support starts local loopback sockets and threads for test stand-ins"
)]
#![expect(
    clippy::disallowed_types,
    reason = "test stand-in binds a local loopback WebSocket listener and shares state with its server thread outside production lock order (ADR 0060)"
)]

use std::io::{self, ErrorKind};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use tungstenite::Message;

use super::{CdpPipeAction, CdpPipeHook, CertifiedFakeCdp, RecordedCdpCommand};

/// Running loopback WebSocket server for [`CertifiedFakeCdp`], matching the
/// transport surface of `chrome_for_testing_debugged`.
pub struct CertifiedFakeCdpWs {
    url: String,
    received: Arc<Mutex<Vec<RecordedCdpCommand>>>,
    connections: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl CertifiedFakeCdpWs {
    /// Starts a loopback WebSocket server backed by `cdp`, matching the
    /// transport of `chrome_for_testing_debugged`.
    ///
    /// # Errors
    ///
    /// When the loopback listener cannot bind.
    pub fn start(cdp: CertifiedFakeCdp) -> io::Result<Self> {
        Self::start_inner(cdp, None)
    }

    /// Starts a loopback WebSocket server backed by `cdp` with a
    /// transport-level [`CdpPipeHook`] (for flooding events, withholding
    /// frames, or forcing abrupt disconnects without faking JS evaluation).
    ///
    /// # Errors
    ///
    /// When the loopback listener cannot bind.
    pub fn start_with_hook(cdp: CertifiedFakeCdp, hook: CdpPipeHook) -> io::Result<Self> {
        Self::start_inner(cdp, Some(hook))
    }

    fn start_inner(cdp: CertifiedFakeCdp, hook: Option<CdpPipeHook>) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let url = format!("ws://{address}/devtools/browser/certified-fake");
        let received = Arc::new(Mutex::new(Vec::new()));
        let connections = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_received = Arc::clone(&received);
        let thread_conns = Arc::clone(&connections);
        let thread_stop = Arc::clone(&stop);
        let state = Arc::new(Mutex::new((cdp, hook)));
        let handle = thread::Builder::new()
            .name("certified-fake-cdp-ws".to_owned())
            .spawn(move || {
                serve_ws_single(
                    &listener,
                    &state,
                    &thread_received,
                    &thread_conns,
                    &thread_stop,
                );
            })?;
        Ok(Self {
            url,
            received,
            connections,
            stop,
            handle: Some(handle),
        })
    }

    /// Starts a loopback WebSocket server that constructs a fresh
    /// [`CertifiedFakeCdp`] (and optional [`CdpPipeHook`]) per accepted
    /// browser connection, for multi-browser pool / recycle tests.
    ///
    /// # Errors
    ///
    /// When the loopback listener cannot bind.
    pub fn start_factory<F>(mut factory: F) -> io::Result<Self>
    where
        F: FnMut(usize) -> (CertifiedFakeCdp, Option<CdpPipeHook>) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let url = format!("ws://{address}/devtools/browser/certified-fake");
        let received = Arc::new(Mutex::new(Vec::new()));
        let connections = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_received = Arc::clone(&received);
        let thread_conns = Arc::clone(&connections);
        let thread_stop = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("certified-fake-cdp-ws-pool".to_owned())
            .spawn(move || {
                let mut children = Vec::new();
                while !thread_stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let idx = thread_conns.fetch_add(1, Ordering::SeqCst);
                            let (cdp, hook) = factory(idx);
                            let child_received = Arc::clone(&thread_received);
                            let child_stop = Arc::clone(&thread_stop);
                            if let Ok(child) = thread::Builder::new()
                                .name(format!("certified-fake-cdp-conn-{idx}"))
                                .spawn(move || {
                                    let _ = stream.set_nonblocking(false);
                                    let _ = stream.set_nodelay(true);
                                    let _ =
                                        stream.set_read_timeout(Some(Duration::from_millis(50)));
                                    if let Ok(mut ws) = tungstenite::accept(stream) {
                                        let mut cdp = cdp;
                                        let mut hook = hook;
                                        serve_ws_client(
                                            &mut ws,
                                            &mut cdp,
                                            &mut hook,
                                            &child_received,
                                            &child_stop,
                                        );
                                    }
                                })
                            {
                                children.push(child);
                            }
                        }
                        Err(error) if error.kind() == ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
                for child in children {
                    let _ = child.join();
                }
            })?;
        Ok(Self {
            url,
            received,
            connections,
            stop,
            handle: Some(handle),
        })
    }

    /// The `ws://127.0.0.1:<port>/devtools/browser/...` URL of this server.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Number of client WebSocket connections accepted so far.
    #[must_use]
    pub fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    /// Snapshot of all commands received by the fake CDP server so far.
    #[must_use]
    pub fn received(&self) -> Vec<RecordedCdpCommand> {
        self.received
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// Signals the server thread to stop and joins it.
    pub fn shutdown(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for CertifiedFakeCdpWs {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

fn serve_ws_single(
    listener: &TcpListener,
    state: &Arc<Mutex<(CertifiedFakeCdp, Option<CdpPipeHook>)>>,
    received: &Arc<Mutex<Vec<RecordedCdpCommand>>>,
    connections: &Arc<AtomicUsize>,
    stop: &Arc<AtomicBool>,
) {
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                connections.fetch_add(1, Ordering::SeqCst);
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_nodelay(true);
                let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
                if let Ok(mut ws) = tungstenite::accept(stream)
                    && let Ok(mut guard) = state.lock()
                {
                    let (cdp, hook) = &mut *guard;
                    serve_ws_client(&mut ws, cdp, hook, received, stop);
                }
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => break,
        }
    }
}

fn serve_ws_client(
    ws: &mut tungstenite::WebSocket<std::net::TcpStream>,
    cdp: &mut CertifiedFakeCdp,
    hook: &mut Option<CdpPipeHook>,
    received: &Arc<Mutex<Vec<RecordedCdpCommand>>>,
    stop: &Arc<AtomicBool>,
) {
    while !stop.load(Ordering::SeqCst) {
        match ws.read() {
            Ok(Message::Text(text)) => {
                let prev_len = cdp.received().len();
                let handled = if let Some(action) = cdp.maybe_hook(text.as_str(), hook) {
                    match action {
                        CdpPipeAction::Forward => None,
                        CdpPipeAction::Respond {
                            messages,
                            close_transport,
                        } => Some((messages, close_transport)),
                        CdpPipeAction::Disconnect => {
                            record_new(cdp, prev_len, received);
                            let _ = ws.close(None);
                            return;
                        }
                        CdpPipeAction::Withhold => {
                            record_new(cdp, prev_len, received);
                            continue;
                        }
                    }
                } else {
                    None
                };
                let (messages, close_transport) = if let Some(pair) = handled {
                    pair
                } else {
                    let exchange = cdp.handle_raw(text.as_str());
                    (exchange.messages, exchange.close_transport)
                };
                record_new(cdp, prev_len, received);
                for message in messages {
                    if ws.write(Message::Text(message.to_string().into())).is_err() {
                        return;
                    }
                }
                if ws.flush().is_err() {
                    return;
                }
                if close_transport {
                    let _ = ws.close(None);
                    return;
                }
            }
            Ok(Message::Ping(payload)) => {
                if ws.send(Message::Pong(payload)).is_err() {
                    return;
                }
            }
            Ok(Message::Close(_)) => {
                let _ = ws.close(None);
                return;
            }
            Ok(_) => {}
            Err(tungstenite::Error::Io(ref error))
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => return,
        }
    }
    let _ = ws.close(None);
}

fn record_new(
    cdp: &CertifiedFakeCdp,
    prev_len: usize,
    received: &Arc<Mutex<Vec<RecordedCdpCommand>>>,
) {
    let all = cdp.received();
    if all.len() > prev_len
        && let Ok(mut out) = received.lock()
    {
        out.extend_from_slice(&all[prev_len..]);
    }
}
