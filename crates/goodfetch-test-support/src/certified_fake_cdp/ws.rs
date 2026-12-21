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

use super::{CdpPipeHook, CertifiedFakeCdp, RecordedCdpCommand, WsTextOutcome};

/// Generous timeout for the initial WebSocket HTTP Upgrade handshake so loaded
/// runners (such as `macos-x64`) do not abort the upgrade and RST the TCP
/// stream when a client takes more than 50 ms between `connect()` and sending
/// the Upgrade request.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Short read timeout applied after `tungstenite::accept` succeeds so
/// `serve_ws_client` wakes promptly to observe the server's `stop` flag.
const READ_POLL_TIMEOUT: Duration = Duration::from_millis(50);

fn accept_ws(stream: std::net::TcpStream) -> Option<tungstenite::WebSocket<std::net::TcpStream>> {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
    let ws = tungstenite::accept(stream).ok()?;
    let _ = ws.get_ref().set_read_timeout(Some(READ_POLL_TIMEOUT));
    Some(ws)
}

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
                                    if let Some(mut ws) = accept_ws(stream) {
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
                if let Some(mut ws) = accept_ws(stream)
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
                let (outcome, new_commands) = cdp.handle_ws_text(text.as_str(), hook);
                if !new_commands.is_empty()
                    && let Ok(mut out) = received.lock()
                {
                    out.extend(new_commands);
                }
                match outcome {
                    WsTextOutcome::Disconnect => {
                        let _ = ws.close(None);
                        return;
                    }
                    WsTextOutcome::Withhold => {}
                    WsTextOutcome::Reply {
                        messages,
                        close_transport,
                    } => {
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

#[cfg(test)]
mod tests {
    use std::net::TcpStream;
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};
    use tungstenite::Message;

    use super::{CertifiedFakeCdp, CertifiedFakeCdpWs};

    fn assert_delayed_handshake_succeeds(server: CertifiedFakeCdpWs) {
        let url = server.url().to_owned();
        let addr = url
            .strip_prefix("ws://")
            .and_then(|rest| rest.split('/').next())
            .expect("ws://host:port/...");
        let stream = TcpStream::connect(addr).expect("connect to fake CDP listener");
        // Exceed the post-handshake 50ms read poll timeout before sending the
        // HTTP Upgrade request, reproducing loaded macOS-x64 scheduling delay.
        std::thread::sleep(Duration::from_millis(120));
        let (mut ws, _) = tungstenite::client(url.as_str(), stream)
            .expect("WebSocket handshake must not time out during slow upgrade");

        ws.send(Message::Text(
            json!({ "id": 1, "method": "Browser.getVersion" })
                .to_string()
                .into(),
        ))
        .expect("send Browser.getVersion");
        let reply = ws.read().expect("read Browser.getVersion reply");
        let Message::Text(text) = reply else {
            panic!("expected text reply, got {reply:?}");
        };
        let value: Value = serde_json::from_str(text.as_str()).expect("valid JSON");
        assert!(
            value["result"]["product"].is_string(),
            "expected Browser.getVersion product, got {value}"
        );

        // Server shutdown must still complete promptly while a client stays idle,
        // proving the 50ms post-handshake read timeout was applied after accept().
        let shutdown_started = Instant::now();
        server.shutdown();
        assert!(
            shutdown_started.elapsed() < Duration::from_secs(2),
            "shutdown took too long: {:?}",
            shutdown_started.elapsed()
        );
        drop(ws);
    }

    #[test]
    fn start_tolerates_slow_handshake_and_shuts_down_promptly() {
        let server = CertifiedFakeCdpWs::start(CertifiedFakeCdp::new()).expect("start ws");
        assert_delayed_handshake_succeeds(server);
    }

    #[test]
    fn start_factory_tolerates_slow_handshake_and_shuts_down_promptly() {
        let server = CertifiedFakeCdpWs::start_factory(|_| (CertifiedFakeCdp::new(), None))
            .expect("start factory ws");
        assert_delayed_handshake_succeeds(server);
    }
}
