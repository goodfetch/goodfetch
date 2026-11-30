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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use tungstenite::Message;

use super::{CertifiedFakeCdp, RecordedCdpCommand};

/// Running loopback WebSocket server for [`CertifiedFakeCdp`], matching the
/// transport surface of `chrome_for_testing_debugged`.
pub struct CertifiedFakeCdpWs {
    url: String,
    state: Arc<Mutex<CertifiedFakeCdp>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl CertifiedFakeCdpWs {
    pub(super) fn start(cdp: CertifiedFakeCdp) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let url = format!("ws://{address}/devtools/browser/certified-fake");
        let state = Arc::new(Mutex::new(cdp));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_state = Arc::clone(&state);
        let thread_stop = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("certified-fake-cdp-ws".to_owned())
            .spawn(move || serve_ws_loop(&listener, &thread_state, &thread_stop))?;
        Ok(Self {
            url,
            state,
            stop,
            handle: Some(handle),
        })
    }

    /// The `ws://127.0.0.1:<port>/devtools/browser/...` URL of this server.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Snapshot of all commands received by the fake CDP server so far.
    #[must_use]
    pub fn received(&self) -> Vec<RecordedCdpCommand> {
        self.state
            .lock()
            .map(|guard| guard.received().to_vec())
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

fn serve_ws_loop(
    listener: &TcpListener,
    state: &Arc<Mutex<CertifiedFakeCdp>>,
    stop: &Arc<AtomicBool>,
) {
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
                if let Ok(mut ws) = tungstenite::accept(stream) {
                    serve_ws_client(&mut ws, state, stop);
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
    state: &Arc<Mutex<CertifiedFakeCdp>>,
    stop: &Arc<AtomicBool>,
) {
    while !stop.load(Ordering::SeqCst) {
        match ws.read() {
            Ok(Message::Text(text)) => {
                let exchange = {
                    let Ok(mut guard) = state.lock() else {
                        return;
                    };
                    guard.handle_raw(text.as_str())
                };
                for message in exchange.messages {
                    if ws.send(Message::Text(message.to_string().into())).is_err() {
                        return;
                    }
                }
                if exchange.close_transport {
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
