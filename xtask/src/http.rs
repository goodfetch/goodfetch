//! Shared bounded HTTP client configuration for `xtask` so no network call can
//! hang indefinitely on a stalled DNS lookup, TCP handshake, or half-open
//! socket.

use std::sync::LazyLock;
use std::time::Duration;

/// Per-phase network timeouts applied to every `ureq::Agent` in `xtask`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HttpTimeouts {
    pub(crate) resolve: Duration,
    pub(crate) connect: Duration,
    pub(crate) send_request: Duration,
    pub(crate) send_body: Duration,
    pub(crate) recv_response: Duration,
    pub(crate) recv_body: Duration,
}

impl HttpTimeouts {
    /// Default phase timeouts for `xtask` HTTP calls.
    ///
    /// `recv_body` is 120 seconds to allow large downloads (such as npm's
    /// ~219 MB OSV advisory archive) while still bounding stalled streams.
    pub(crate) const DEFAULT: Self = Self {
        resolve: Duration::from_secs(15),
        connect: Duration::from_secs(15),
        send_request: Duration::from_secs(30),
        send_body: Duration::from_secs(60),
        recv_response: Duration::from_secs(30),
        recv_body: Duration::from_secs(120),
    };
}

static SHARED_AGENT: LazyLock<ureq::Agent> =
    LazyLock::new(|| agent_with_timeouts(HttpTimeouts::DEFAULT));

/// Returns a `ureq` agent config builder pre-populated with `timeouts`.
///
/// Callers that need custom agent options (such as `http_status_as_error(false)`
/// or `max_redirects(0)`) start from this builder rather than
/// `ureq::Agent::config_builder()` so every agent keeps bounded timeouts.
pub(crate) fn config_builder(
    timeouts: HttpTimeouts,
) -> ureq::config::ConfigBuilder<ureq::typestate::AgentScope> {
    ureq::Agent::config_builder()
        .timeout_resolve(Some(timeouts.resolve))
        .timeout_connect(Some(timeouts.connect))
        .timeout_send_request(Some(timeouts.send_request))
        .timeout_send_body(Some(timeouts.send_body))
        .timeout_recv_response(Some(timeouts.recv_response))
        .timeout_recv_body(Some(timeouts.recv_body))
}

/// Builds a `ureq::Agent` configured with `timeouts`.
pub(crate) fn agent_with_timeouts(timeouts: HttpTimeouts) -> ureq::Agent {
    ureq::Agent::new_with_config(config_builder(timeouts).build())
}

/// Returns the process-wide `ureq::Agent` configured with
/// [`HttpTimeouts::DEFAULT`].
pub(crate) fn shared_agent() -> &'static ureq::Agent {
    &SHARED_AGENT
}

#[cfg(test)]
#[expect(
    clippy::disallowed_types,
    reason = "unit test binds a local loopback TcpListener to simulate a silent peer"
)]
#[expect(
    clippy::disallowed_methods,
    reason = "unit test spawns a local loopback server thread and measures timeout in synchronous xtask"
)]
mod tests {
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn http_agent_sets_bounded_timeouts() {
        let timeouts = shared_agent().config().timeouts();
        assert_eq!(timeouts.resolve, Some(HttpTimeouts::DEFAULT.resolve));
        assert_eq!(timeouts.connect, Some(HttpTimeouts::DEFAULT.connect));
        assert_eq!(
            timeouts.send_request,
            Some(HttpTimeouts::DEFAULT.send_request)
        );
        assert_eq!(timeouts.send_body, Some(HttpTimeouts::DEFAULT.send_body));
        assert_eq!(
            timeouts.recv_response,
            Some(HttpTimeouts::DEFAULT.recv_response)
        );
        assert_eq!(timeouts.recv_body, Some(HttpTimeouts::DEFAULT.recv_body));
    }

    #[test]
    fn http_agent_times_out_on_silent_tcp_peer() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local tcp listener");
        let addr = listener.local_addr().expect("read local addr");
        let (stop_tx, stop_rx) = mpsc::channel::<()>();

        let server = thread::spawn(move || {
            if let Ok((_stream, _)) = listener.accept() {
                // Hold the accepted socket open without writing any bytes until
                // the client times out and signals shutdown.
                let _ = stop_rx.recv_timeout(Duration::from_secs(5));
            }
        });

        let tiny = Duration::from_millis(150);
        let agent = agent_with_timeouts(HttpTimeouts {
            resolve: tiny,
            connect: tiny,
            send_request: tiny,
            send_body: tiny,
            recv_response: tiny,
            recv_body: tiny,
        });
        let start = Instant::now();
        let result = agent.get(&format!("http://{addr}/stalled")).call();
        let elapsed = start.elapsed();

        let _ = stop_tx.send(());
        server.join().expect("server thread finishes cleanly");

        assert!(
            matches!(result, Err(ureq::Error::Timeout(_))),
            "expected ureq::Error::Timeout, got {result:?}"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "silent socket took too long to time out: {elapsed:?}"
        );
    }
}
