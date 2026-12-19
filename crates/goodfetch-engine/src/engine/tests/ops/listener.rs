//! The ops listener's bounds through a Daemon's real ops listener on
//! loopback (ADR 0050; spec #213's Seam 3): a connection that sends no
//! request head is closed after the header-read timeout, five seconds, and
//! a connection past the 64 open at once is closed as it is accepted.
//!
//! The probes use real loopback sockets on an unpaused runtime (so OS socket
//! readiness does not race a paused clock) and verify closure structurally
//! without wall-clock duration assertions (ADR 0064): awaiting EOF before the
//! Daemon stops proves timeout closure, and `WouldBlock` on an earlier open
//! socket proves the 65th connection closed while the first 64 remained open.
#![expect(
    clippy::disallowed_types,
    reason = "the probes connect to the ops listener as a kubelet would, from outside the engine (ADR 0060)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "readyz_caches_writability_for_short_ttl_then_returns_503_when_unwritable uses std::fs::{remove_dir_all, write} to make the test run-state folder unwritable"
)]

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::catalog::Product;
use goodfetch_test_support::TestEnv;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

use super::super::daemon::the_pick;
use super::super::run::run_folder;
use super::super::{dependencies, engine};
use crate::clock::Clock;
use crate::daemon::{DaemonOptions, Drain};
use crate::engine::Dependencies;
use crate::ops::{Ops, OpsOptions, Scrape};
use crate::transport::{self, Network};

/// How many ops connections may be open at once.
const OPEN_AT_MOST: usize = 64;

struct NoMetrics;

impl Scrape for NoMetrics {
    fn text(&self) -> String {
        String::new()
    }
}

/// Runs a Daemon with an ops listener on a free loopback port while `body`
/// probes it, and answers what `body` answered. Uses an unpaused runtime
/// because real loopback TCP waits on OS readiness (`kqueue` on macOS), which
/// would otherwise let Tokio's paused clock auto-advance timers mid-handshake.
fn probed<F, Fut, T>(body: F) -> T
where
    F: FnOnce(SocketAddr) -> Fut,
    Fut: Future<Output = T>,
{
    let env = TestEnv::new();
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let listener = transport::listen_ops("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let address = listener.local_address().unwrap();
        let stop = CancellationToken::new();
        let options = DaemonOptions {
            drain: Drain {
                asked: Some(stop.clone()),
                grace: Duration::from_secs(1),
            },
            ops: Ops {
                listener: Some(OpsOptions {
                    listener,
                    token: "the-ops-token".to_owned(),
                    scrape: Arc::new(NoMetrics),
                }),
                browsers: None,
            },
            ..the_pick()
        };
        let (network, _dialer) = transport::in_memory();
        let (daemon_listener, _) = Network::InMemory(network)
            .listen(std::path::Path::new("daemon.sock"))
            .unwrap();
        let engine = engine(Product::Collie);
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(&env)
        };
        let (_, answered) =
            tokio::join!(engine.run_daemon(daemon_listener, deps, options), async {
                let answered = body(address).await;
                stop.cancel();
                answered
            });
        answered
    })
}

/// Waits for the listener to close `connection` without sending any bytes.
async fn expect_eof(mut connection: TcpStream) {
    let mut byte = [0_u8; 1];
    let read = connection.read(&mut byte).await;
    assert!(
        matches!(read, Ok(0)),
        "expected EOF from listener on silent connection, got {read:?}"
    );
}

/// A connection that sends no request head holds a socket and a task only
/// until the header-read timeout, never until the Daemon stops.
/// Covers: story:3-102
#[test]
fn a_connection_that_sends_no_request_head_is_closed_after_the_header_read_timeout() {
    probed(|address| async move {
        let connection = TcpStream::connect(address).await.unwrap();
        expect_eof(connection).await;
    });
}

/// Past the connections open at once, the listener closes a new one as it
/// accepts it, while the others stay open until their timeout.
/// Covers: story:3-102
#[test]
fn a_connection_past_the_ones_open_at_once_is_closed_as_it_is_accepted() {
    probed(|address| async move {
        let mut open = Vec::new();
        for _ in 0..OPEN_AT_MOST {
            open.push(TcpStream::connect(address).await.unwrap());
        }
        let past = TcpStream::connect(address).await.unwrap();
        expect_eof(past).await;
        let still_open = open[0].try_read(&mut [0_u8; 1]);
        assert!(
            matches!(still_open, Err(ref error) if error.kind() == io::ErrorKind::WouldBlock),
            "expected first open connection to still be open after 65th connection closed, got {still_open:?}"
        );
        expect_eof(open.remove(0)).await;
    });
}

async fn readyz_status(address: SocketAddr) -> String {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let request = format!("GET /readyz HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    response.lines().next().unwrap_or_default().to_owned()
}

/// `/readyz` returns 200 while ready, reuses the cached writability result
/// within its short TTL without creating a temporary file on every scrape, and
/// switches to 503 once the TTL elapses after the data directory becomes
/// unwritable.
/// Covers: story:3-102
#[test]
fn readyz_caches_writability_for_short_ttl_then_returns_503_when_unwritable() {
    let env = TestEnv::new();
    let runs = run_folder(&env, "any").parent().unwrap().to_owned();
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (initial, within_ttl, after_ttl) = runtime.block_on(async {
        let listener = transport::listen_ops("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let address = listener.local_address().unwrap();
        let stop = CancellationToken::new();
        let options = DaemonOptions {
            drain: Drain {
                asked: Some(stop.clone()),
                grace: Duration::from_secs(1),
            },
            ops: Ops {
                listener: Some(OpsOptions {
                    listener,
                    token: "the-ops-token".to_owned(),
                    scrape: Arc::new(NoMetrics),
                }),
                browsers: None,
            },
            ..the_pick()
        };
        let (network, _dialer) = transport::in_memory();
        let (daemon_listener, _) = Network::InMemory(network)
            .listen(std::path::Path::new("daemon.sock"))
            .unwrap();
        let engine = engine(Product::Collie);
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(&env)
        };
        let probe = async move {
            let initial = readyz_status(address).await;
            std::fs::remove_dir_all(&runs).unwrap();
            std::fs::write(&runs, "not a folder").unwrap();
            let within_ttl = readyz_status(address).await;
            tokio::time::sleep(Duration::from_secs(6)).await;
            let after_ttl = readyz_status(address).await;
            stop.cancel();
            (initial, within_ttl, after_ttl)
        };
        let (_, statuses) = tokio::join!(engine.run_daemon(daemon_listener, deps, options), probe);
        statuses
    });

    assert_eq!(initial, "HTTP/1.1 200 OK");
    assert_eq!(within_ttl, "HTTP/1.1 200 OK");
    assert_eq!(after_ttl, "HTTP/1.1 503 Service Unavailable");
}
