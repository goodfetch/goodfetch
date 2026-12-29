//! The relay against fake proxies on loopback, driven as the browser
//! drives it, an HTTP proxy client: a client without the Session's relay
//! credentials gets a `407` and no relayed byte, a wrong one in the Audit
//! log; the relay passes its column of the endpoint table; it opens a
//! SOCKS5 tunnel for a `CONNECT` and for a plain request; whether the proxy
//! refused the Session's credentials is the answer of the latest connection
//! for the same authority, never a refusal another connection met; and, on
//! Tokio's paused clock, the accept loop backs off after an error that is
//! not one connection's own instead of spinning, and a client that sends
//! no head is dropped at the head deadline.
#![expect(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "loopback relay tests run on test clocks, local TCP listeners/streams, and test atomics (ADR 0059)"
)]

use std::collections::{BTreeMap, VecDeque};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use goodfetch_engine::audit::AuditLog;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::endpoint::{Refusals, new_token};
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::runs::{EndedBy, Start, Started};
use goodfetch_engine::sync::AsyncMutex as Mutex;
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_engine::tls::Trust;
use goodfetch_engine::transport::{self, Network};
use goodfetch_engine::{
    CallContext, CallError, Channel, Composition, Contribution, Dependencies, Engine, Handler,
    Identity,
};
use goodfetch_protocol::catalog::{
    Operation, OperationClass, OperationKind, Product, Reach, Stability, schema_of,
};
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::page::proxy::ProxyKind;
use goodfetch_protocol::run::{RunId, RunKind, Tags};
use goodfetch_test_support::{Endpoint, EndpointRunner, Listener, ListenerKind, Rule, TestEnv};
use rstest::rstest;
use secrecy::SecretString;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::{ACCEPT_BACKOFF, Credentials, Mode, Upstream, UpstreamTls, accepting, basic, relay};
use crate::egress_relay::answers::USERNAME;
use crate::egress_relay::deadlines::HEAD_DEADLINE;
use crate::egress_relay::{ByAuthority, Outcomes};
use crate::proxy_provider::ProxyUsage;

/// What a fake SOCKS5 proxy met: the connections it accepted, the first
/// bytes each tunnel it opened carried, and a wake-up for each of those.
#[derive(Default)]
struct Met {
    connections: AtomicUsize,
    carried: Mutex<Vec<Vec<u8>>>,
    carried_more: Notify,
}

/// A fake SOCKS5 proxy on loopback that asks for credentials and answers
/// each connection's with the next status of `statuses`, 0 taking them,
/// then opens the tunnel to the IPv4 address the relay asks for.
async fn fake_proxy(owner: &TaskOwner, statuses: Vec<u8>) -> (SocketAddr, Arc<Met>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let statuses = Arc::new(Mutex::new(VecDeque::from(statuses)));
    let met = Arc::new(Met::default());
    let meeting = Arc::clone(&met);
    owner.spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            meeting.connections.fetch_add(1, Ordering::Relaxed);
            let status = statuses.lock().await.pop_front().unwrap_or(0);
            let mut greeting = [0; 3];
            stream.read_exact(&mut greeting).await.unwrap();
            stream.write_all(&[5, 2]).await.unwrap();
            let mut head = [0; 2];
            stream.read_exact(&mut head).await.unwrap();
            let mut username = vec![0; usize::from(head[1])];
            stream.read_exact(&mut username).await.unwrap();
            let mut length = [0; 1];
            stream.read_exact(&mut length).await.unwrap();
            let mut password = vec![0; usize::from(length[0])];
            stream.read_exact(&mut password).await.unwrap();
            stream.write_all(&[1, status]).await.unwrap();
            if status != 0 {
                continue;
            }
            let mut request = [0; 10];
            stream.read_exact(&mut request).await.unwrap();
            stream
                .write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])
                .await
                .unwrap();
            let mut carried = vec![0; 4096];
            let read = stream.read(&mut carried).await.unwrap_or(0);
            carried.truncate(read);
            meeting.carried.lock().await.push(carried);
            meeting.carried_more.notify_one();
        }
    });
    (address, met)
}

/// The Audit log of `env`'s home, and the refusals a relay records in it.
fn audit(env: &TestEnv, owner: &TaskOwner) -> (AuditLog, Refusals) {
    let log = AuditLog::of(
        &Home::new(env.home().to_path_buf()),
        None,
        Arc::new(owner.child()),
    );
    let refusals = Refusals::new(
        log.clone(),
        Clock::paused(UNIX_EPOCH + Duration::from_hours(491_001)),
        Arc::new(owner.child()),
    );
    (log, refusals)
}

/// How many entries of `log` record the relay refusing a wrong token.
fn refused_tokens(log: &AuditLog) -> usize {
    log.export().map_or(0, |entries| {
        entries
            .iter()
            .filter(|exported| {
                exported.entry.kind == "endpoint_authentication_failed"
                    && exported.entry.details
                        == serde_json::json!({ "listener": "proxy_relay", "reason": "token_wrong" })
            })
            .count()
    })
}

/// The relay's upstream: the proxy at `address` reached as `mode`, taking
/// the client credentials of `password`.
fn upstream(address: SocketAddr, mode: Mode, password: &str, refusals: Refusals) -> Upstream {
    Upstream {
        addresses: vec![address],
        mode,
        client: basic(USERNAME, password),
        refusals,
        outcomes: Outcomes::default(),
        usage: None,
        refusal: None,
        clock: Clock::system(),
        delays: goodfetch_engine::happy_eyeballs::Delays::default(),
        connect_deadline: Duration::from_secs(10),
    }
}

/// The Session's SOCKS5 credentials, which the relay gives the proxy.
fn socks5() -> Mode {
    Mode::Socks5 {
        credentials: Some(Credentials {
            username: "user".to_owned(),
            password: SecretString::from("secret"),
        }),
    }
}

/// One client connection through the relay to `upstream`: `request`, then
/// `after` once the relay answered, until the answer head came back.
async fn through(upstream: &Upstream, request: &str, after: &[u8]) -> String {
    let clients = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let mut client = TcpStream::connect(clients.local_addr().unwrap())
        .await
        .unwrap();
    let (relayed, _) = clients.accept().await.unwrap();
    let driving = async {
        client.write_all(request.as_bytes()).await.unwrap();
        let mut answer = Vec::new();
        let mut byte = [0; 1];
        while !answer.ends_with(b"\r\n\r\n") {
            if client.read_exact(&mut byte).await.is_err() {
                break;
            }
            answer.push(byte[0]);
        }
        if !after.is_empty() {
            let _ = client.write_all(after).await;
        }
        drop(client);
        String::from_utf8(answer).unwrap()
    };
    let ((), answer) = tokio::join!(relay(relayed, upstream), driving);
    answer
}

/// A `CONNECT` to `127.0.0.1:80` with `authorization`, if any.
fn connect(authorization: Option<&str>) -> String {
    connect_to("127.0.0.1:80", authorization)
}

/// A `CONNECT` to `authority` with `authorization`, if any.
fn connect_to(authority: &str, authorization: Option<&str>) -> String {
    let authorization = authorization
        .map(|value| format!("Proxy-Authorization: {value}\r\n"))
        .unwrap_or_default();
    format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n{authorization}\r\n")
}

/// Covers: `story:5-88`
#[rstest]
#[case::no_credentials(None, 0)]
#[case::another_password(Some("another"), 1)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_without_the_relays_credentials_gets_a_407_and_no_relayed_byte(
    #[case] password: Option<&str>,
    #[case] audited: usize,
) {
    let env = TestEnv::new();
    let owner = TaskOwner::root(BlockingPolicy::Threads);
    let (log, refusals) = audit(&env, &owner);
    let (address, met) = fake_proxy(&owner, vec![]).await;
    let upstream = upstream(address, socks5(), "relay-password", refusals);
    let given = password.map(|password| basic(USERNAME, password));

    let answer = through(
        &upstream,
        &connect(given.as_deref()),
        b"GET / HTTP/1.1\r\n\r\n",
    )
    .await;

    owner.cancel();
    assert_eq!(
        (
            answer.starts_with("HTTP/1.1 407"),
            met.connections.load(Ordering::Relaxed),
            refused_tokens(&log)
        ),
        (true, 0, audited)
    );
}

/// Covers: `story:5-88`
#[rstest]
#[case::a_tunnel(
    "CONNECT 127.0.0.1:80 HTTP/1.1\r\nHost: 127.0.0.1:80\r\n",
    "HTTP/1.1 200",
    "ping"
)]
#[case::a_plain_request(
    "GET http://127.0.0.1:80/page?q=1 HTTP/1.1\r\nHost: 127.0.0.1\r\n",
    "",
    "GET /page?q=1 HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
)]
#[tokio::test]
async fn a_client_with_the_relays_credentials_reaches_the_site_through_the_socks5_proxy(
    #[case] head: &str,
    #[case] answered: &str,
    #[case] carried: &str,
) {
    let env = TestEnv::new();
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let (_, refusals) = audit(&env, &owner);
    let (address, met) = fake_proxy(&owner, vec![0]).await;
    let upstream = upstream(address, socks5(), "relay-password", refusals);
    let request = format!(
        "{head}Proxy-Authorization: {}\r\n\r\n",
        basic(USERNAME, "relay-password")
    );
    let after: &[u8] = if answered.is_empty() { b"" } else { b"ping" };

    let answer = through(&upstream, &request, after).await;
    // The fake proxy reads the tunnel's first bytes once the relay passed
    // them on; a relay that passes none fails at this deadline.
    tokio::time::timeout(Duration::from_secs(60), met.carried_more.notified())
        .await
        .expect("the tunnel carries the client's first bytes");
    let seen = met.carried.lock().await.clone();

    owner.cancel();
    assert_eq!(
        (
            answer.starts_with(answered),
            seen.iter()
                .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
                .collect::<Vec<_>>()
        ),
        (true, vec![carried.to_owned()])
    );
}

/// Whether the proxy refused the credentials is each connection's own
/// answer, kept for the authority it asked for (deep review finding 577-5):
/// a connection the proxy took after one it refused leaves the refused
/// one's request the proxy's credentials failure, and only a later
/// connection to the same authority changes its answer.
///
/// Covers: `story:5-88`, `error:proxy_auth_failed`
#[tokio::test]
async fn whether_the_proxy_refused_the_credentials_is_each_connections_own_answer() {
    let env = TestEnv::new();
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let (_, refusals) = audit(&env, &owner);
    let (address, _) = fake_proxy(&owner, vec![1, 0, 0]).await;
    let upstream = upstream(address, socks5(), "relay-password", refusals);
    let credentials = basic(USERNAME, "relay-password");
    let refused = || upstream.outcomes.refused("https://127.0.0.1:80/");
    let other = || upstream.outcomes.refused("https://127.0.0.2:80/");

    through(
        &upstream,
        &connect_to("127.0.0.1:80", Some(&credentials)),
        b"",
    )
    .await;
    through(
        &upstream,
        &connect_to("127.0.0.2:80", Some(&credentials)),
        b"",
    )
    .await;
    let after_another_connection = (refused(), other());
    through(
        &upstream,
        &connect_to("127.0.0.1:80", Some(&credentials)),
        b"",
    )
    .await;
    let after_its_own_next = refused();

    owner.cancel();
    assert_eq!(
        (after_another_connection, after_its_own_next),
        ((true, false), false)
    );
}

/// A fake HTTP proxy on loopback that answers each connection's `CONNECT`
/// with the next answer head of `answers`, and keeps each request head.
async fn fake_http_proxy(
    owner: &TaskOwner,
    answers: Vec<&'static str>,
) -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let answers = Arc::new(Mutex::new(VecDeque::from(answers)));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&requests);
    owner.spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let answer = answers
                .lock()
                .await
                .pop_front()
                .unwrap_or("HTTP/1.1 200 OK\r\n\r\n");
            let mut request = Vec::new();
            let mut byte = [0; 1];
            while !request.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).await.unwrap();
                request.push(byte[0]);
            }
            kept.lock()
                .await
                .push(String::from_utf8_lossy(&request).into_owned());
            stream.write_all(answer.as_bytes()).await.unwrap();
        }
    });
    (address, requests)
}

/// Covers: `story:8-89`, `story:8-108`
#[tokio::test]
async fn the_relay_keeps_a_hosted_providers_refusal_of_the_latest_connect_for_its_adapter() {
    let env = TestEnv::new();
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let (_, refusals) = audit(&env, &owner);
    let (address, requests) = fake_http_proxy(
        &owner,
        vec![
            "HTTP/1.1 502 Bad Gateway\r\nX-Brd-Err-Code: client_10064\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 200 Connection established\r\n\r\n",
        ],
    )
    .await;
    let mode = Mode::Http {
        authorization: Some(SecretString::from(basic("customer", "provider-secret"))),
        tls: None,
    };
    let upstream = Upstream {
        refusal: Some(ByAuthority::default()),
        ..upstream(address, mode, "relay-password", refusals)
    };
    let latest = |upstream: &Upstream| {
        upstream
            .refusal
            .as_ref()
            .unwrap()
            .get("site.test:443")
            .map(|answer| {
                (
                    answer.status,
                    answer.header("x-brd-err-code").map(str::to_owned),
                )
            })
    };
    let request = format!(
        "CONNECT site.test:443 HTTP/1.1\r\nHost: site.test:443\r\nProxy-Authorization: {}\r\n\r\n",
        basic(USERNAME, "relay-password")
    );

    let refused = through(&upstream, &request, b"").await;
    let after_a_refusal = latest(&upstream);
    let taken = through(&upstream, &request, b"").await;
    let after_a_tunnel = latest(&upstream);
    // The provider gets its own credentials, never the relay's.
    let credentials: Vec<bool> = requests
        .lock()
        .await
        .iter()
        .map(|head| {
            head.contains(&basic("customer", "provider-secret"))
                && !head.contains(&basic(USERNAME, "relay-password"))
        })
        .collect();

    owner.cancel();
    assert_eq!(
        (
            refused.starts_with("HTTP/1.1 502"),
            after_a_refusal,
            taken.starts_with("HTTP/1.1 200"),
            after_a_tunnel,
            credentials,
        ),
        (
            true,
            Some((502, Some("client_10064".to_owned()))),
            true,
            None,
            vec![true, true],
        )
    );
}

/// Covers: `story:5-88`
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_relay_passes_its_column_of_the_endpoint_table() {
    let env = TestEnv::new();
    let owner = TaskOwner::root(BlockingPolicy::Threads);
    let (log, refusals) = audit(&env, &owner);
    let (address, _) = fake_proxy(&owner, vec![]).await;
    let password = new_token().unwrap();
    let upstream = Arc::new(upstream(address, socks5(), &password, refusals));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let relay_address = listener.local_addr().unwrap();
    let serving = owner.child();
    owner.spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let upstream = Arc::clone(&upstream);
            serving.spawn(async move { relay(client, &upstream).await });
        }
    });
    let described = Listener::new(
        ListenerKind::ProxyRelay,
        Endpoint::HttpProxy {
            address: relay_address,
            username: USERNAME.to_owned(),
            target: "127.0.0.1:80".to_owned(),
        },
        password,
    )
    // Another Session's relay's password.
    .with_other_listener_token(new_token().unwrap());

    let ran = owner
        .blocking(move || {
            let mut seen = 0;
            EndpointRunner::new(move |_, _: Rule| {
                let now = refused_tokens(&log);
                let audited = now > seen;
                seen = now;
                Ok(audited)
            })
            .run(&described)
        })
        .await;

    owner.cancel();
    assert_eq!(ran, Ok(()));
}

/// Covers: `story:5-88`
#[tokio::test(start_paused = true)]
async fn an_accept_error_that_is_not_one_connections_backs_off_before_the_next_accept() {
    let clock = Clock::paused(UNIX_EPOCH + Duration::from_hours(491_001));
    let (stop, ending) = (CancellationToken::new(), CancellationToken::new());
    let accepts = AtomicU32::new(0);
    let seconds = 10;

    let looping = accepting(
        || {
            let accepted = accepts.fetch_add(1, Ordering::Relaxed);
            async move {
                // A loop that never yields stops being offered errors, so
                // the test ends either way.
                if accepted >= 1_000 {
                    std::future::pending::<()>().await;
                }
                // Too many open files: the process's, never one connection's.
                Err::<(), _>(std::io::Error::from_raw_os_error(24))
            }
        },
        &clock,
        &stop,
        &ending,
        |()| {},
    );
    let _ = tokio::time::timeout(Duration::from_secs(seconds), looping).await;

    let most = u32::try_from(Duration::from_secs(seconds).as_millis() / ACCEPT_BACKOFF.as_millis())
        .unwrap()
        + 1;
    assert!(accepts.load(Ordering::Relaxed) <= most);
}

/// A client that sends no request head is dropped at the head deadline,
/// holding no task past it (deep review finding 577-8): on Tokio's paused
/// clock, the relay ends the connection once [`HEAD_DEADLINE`] passed.
///
/// Covers: `story:5-88`
#[tokio::test(start_paused = true)]
async fn a_client_that_sends_no_head_is_dropped_at_the_head_deadline() {
    let env = TestEnv::new();
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let (_, refusals) = audit(&env, &owner);
    let clock = Clock::paused(UNIX_EPOCH + Duration::from_hours(491_001));
    let upstream = Upstream {
        clock,
        ..upstream(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 9)),
            socks5(),
            "relay-password",
            refusals,
        )
    };
    let clients = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let silent = TcpStream::connect(clients.local_addr().unwrap())
        .await
        .unwrap();
    let (relayed, _) = clients.accept().await.unwrap();
    let started = clock.now();

    let dropped = tokio::time::timeout(Duration::from_mins(10), relay(relayed, &upstream)).await;

    owner.cancel();
    drop(silent);
    assert_eq!(
        (dropped.is_ok(), clock.now().duration_since(started)),
        (true, HEAD_DEADLINE)
    );
}

/// Cross-tier full-header hygiene: the Session proxy relay strips static
/// hop-by-hop headers (`Keep-Alive`, `Proxy-Connection`, `TE`, `Trailer`,
/// `Trailers`, `Upgrade`), `Connection`- and `Proxy-Connection`-nominated
/// headers, and the client's relay `Proxy-Authorization` credentials on
/// forwarded plain HTTP requests for both HTTP and SOCKS5 upstreams.
#[tokio::test]
async fn proxy_relay_strips_hop_by_hop_nominated_and_relay_auth_headers_across_modes() {
    let env = TestEnv::new();
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let (_, refusals) = audit(&env, &owner);
    let relay_password = "relay-only-secret-token";
    let relay_auth = basic(USERNAME, relay_password);
    let upstream_auth = basic("provider-user", "provider-secret");

    // 1. Upstream HTTP proxy mode: receives upstream Proxy-Authorization only,
    //    never relay credentials or hop-by-hop / Connection-nominated headers.
    let http_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    let seen_http = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_http_writer = Arc::clone(&seen_http);
    owner.spawn(async move {
        if let Ok((mut stream, _)) = http_listener.accept().await {
            let mut buf = vec![0_u8; 4096];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            buf.truncate(n);
            seen_http_writer
                .lock()
                .await
                .push(String::from_utf8_lossy(&buf).into_owned());
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await;
        }
    });

    let http_upstream = upstream(
        http_addr,
        Mode::Http {
            authorization: Some(SecretString::from(upstream_auth.clone())),
            tls: None,
        },
        relay_password,
        refusals.clone(),
    );
    let request = format!(
        concat!(
            "GET http://192.31.196.1/hygiene HTTP/1.1\r\n",
            "Host: 192.31.196.1\r\n",
            "Proxy-Authorization: {}\r\n",
            "Connection: X-Relay-Leak, x-second-leak\r\n",
            "Proxy-Connection: keep-alive, X-Proxy-Leak\r\n",
            "Keep-Alive: timeout=5\r\n",
            "TE: trailers\r\n",
            "Trailer: X-Checksum\r\n",
            "Trailers: X-Trail\r\n",
            "Upgrade: h2c\r\n",
            "X-Relay-Leak: secret\r\n",
            "X-SECOND-LEAK: secret\r\n",
            "x-proxy-leak: secret\r\n",
            "Accept: text/html\r\n",
            "\r\n"
        ),
        relay_auth
    );
    let _ = through(&http_upstream, &request, b"").await;
    let forwarded_http = seen_http.lock().await.first().cloned().unwrap_or_default();
    assert_eq!(
        forwarded_http,
        format!(
            concat!(
                "GET http://192.31.196.1/hygiene HTTP/1.1\r\n",
                "Host: 192.31.196.1\r\n",
                "Accept: text/html\r\n",
                "Proxy-Authorization: {}\r\n",
                "Connection: close\r\n",
                "\r\n"
            ),
            upstream_auth
        )
    );
    assert!(!forwarded_http.contains(&relay_auth));

    // 2. Upstream SOCKS5 proxy mode: origin-form request with zero
    //    Proxy-Authorization and zero hop-by-hop / Connection-nominated leaks.
    let (socks_addr, socks_met) = fake_proxy(&owner, vec![0]).await;
    let socks_upstream = upstream(socks_addr, socks5(), relay_password, refusals);
    let _ = through(&socks_upstream, &request, b"").await;
    socks_met.carried_more.notified().await;
    let forwarded_socks = String::from_utf8(socks_met.carried.lock().await[0].clone()).unwrap();
    assert_eq!(
        forwarded_socks,
        concat!(
            "GET /hygiene HTTP/1.1\r\n",
            "Host: 192.31.196.1\r\n",
            "Accept: text/html\r\n",
            "Connection: close\r\n",
            "\r\n"
        )
    );
    assert!(
        !forwarded_socks
            .to_ascii_lowercase()
            .contains("proxy-authorization")
    );

    owner.cancel();
}

/// Upstream HTTP `CONNECT` error responses relayed by the Session proxy relay
/// strip static hop-by-hop headers (including RFC 9110 singular `Trailer`) and
/// `Connection`- / `Proxy-Connection`-nominated headers before returning the
/// response head to the client.
#[tokio::test]
async fn proxy_relay_strips_hop_by_hop_and_nominated_headers_on_connect_response() {
    let env = TestEnv::new();
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let (_, refusals) = audit(&env, &owner);
    let relay_password = "relay-connect-hygiene";
    let relay_auth = basic(USERNAME, relay_password);
    let upstream_auth = basic("provider-user", "provider-secret");

    let connect_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let connect_addr = connect_listener.local_addr().unwrap();
    owner.spawn(async move {
        if let Ok((mut stream, _)) = connect_listener.accept().await {
            let _ = read_http_head(&mut stream).await;
            let _ = stream
                .write_all(
                    concat!(
                        "HTTP/1.1 502 Bad Gateway\r\n",
                        "Connection: X-Upstream-Hop\r\n",
                        "Proxy-Connection: X-Proxy-Hop\r\n",
                        "Keep-Alive: timeout=5\r\n",
                        "TE: trailers\r\n",
                        "Trailer: X-Checksum\r\n",
                        "Trailers: X-Trail\r\n",
                        "Upgrade: h2c\r\n",
                        "X-Upstream-Hop: secret-1\r\n",
                        "X-Proxy-Hop: secret-2\r\n",
                        "Proxy-Status: provider; error=connection_refused\r\n",
                        "X-Error-Description: session expired\r\n",
                        "Content-Length: 19\r\n",
                        "\r\n",
                    )
                    .as_bytes(),
                )
                .await;
        }
    });
    let connect_upstream = upstream(
        connect_addr,
        Mode::Http {
            authorization: Some(SecretString::from(upstream_auth)),
            tls: None,
        },
        relay_password,
        refusals,
    );
    let connect_answer = through(
        &connect_upstream,
        &connect_to("site.test:443", Some(&relay_auth)),
        b"",
    )
    .await;
    assert_eq!(
        connect_answer,
        concat!(
            "HTTP/1.1 502 Bad Gateway\r\n",
            "Proxy-Status: provider; error=connection_refused\r\n",
            "X-Error-Description: session expired\r\n",
            "Content-Length: 0\r\n",
            "Connection: close\r\n",
            "\r\n"
        )
    );

    owner.cancel();
}

/// Host name presented by the in-process `https://` proxy fixture.
const TLS_PROXY_HOST: &str = "proxy.test";

/// Builds a loopback TLS proxy `ServerConfig` signed by a fresh CA for
/// [`TLS_PROXY_HOST`] together with that CA's DER bytes and PEM text.
fn tls_proxy_identity_pem() -> (Arc<rustls::ServerConfig>, Vec<u8>, String) {
    use rcgen::{
        BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair,
        KeyUsagePurpose,
    };

    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "Proxy Relay CA");
    ca_params.distinguished_name = dn;
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let ca_der = ca_cert.der().to_vec();
    let ca_pem = ca_cert.pem();

    let leaf_key = KeyPair::generate().unwrap();
    let leaf_params = CertificateParams::new(vec![TLS_PROXY_HOST.to_owned()]).unwrap();
    let issuer = Issuer::from_params(&ca_params, &ca_key);
    let leaf_cert = leaf_params.signed_by(&leaf_key, &issuer).unwrap();
    let leaf_der = leaf_cert.der().to_vec();
    let key_der = leaf_key.serialize_der();

    let config = Arc::new(
        rustls::ServerConfig::builder_with_provider(Arc::new(
            goodfetch_test_support::ring_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf_der.into()],
            rustls::pki_types::PrivateKeyDer::Pkcs8(key_der.into()),
        )
        .unwrap(),
    );
    (config, ca_der, ca_pem)
}

/// Builds a loopback TLS proxy `ServerConfig` signed by a fresh CA for
/// [`TLS_PROXY_HOST`] together with that CA's DER bytes.
fn tls_proxy_identity() -> (Arc<rustls::ServerConfig>, Vec<u8>) {
    let (config, ca_der, _) = tls_proxy_identity_pem();
    (config, ca_der)
}

/// Reads a single HTTP request head ending in `\r\n\r\n` from `stream`.
async fn read_http_head(stream: &mut (impl tokio::io::AsyncRead + Unpin)) -> Option<String> {
    let mut head = Vec::new();
    let mut byte = [0; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if stream.read_exact(&mut byte).await.is_err() {
            return None;
        }
        head.push(byte[0]);
    }
    String::from_utf8(head).ok()
}

/// Connects one client to `upstream`, sends `request`, reads the full response
/// head (and for `CONNECT`, sends `after` and reads `read_tunnel` bytes back).
async fn through_full(
    upstream: &Upstream,
    request: &str,
    after: &[u8],
    read_tail: bool,
) -> (String, Vec<u8>) {
    let clients = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let mut client = TcpStream::connect(clients.local_addr().unwrap())
        .await
        .unwrap();
    let (relayed, _) = clients.accept().await.unwrap();
    let driving = async {
        client.write_all(request.as_bytes()).await.unwrap();
        let mut answer = Vec::new();
        let mut byte = [0; 1];
        while !answer.ends_with(b"\r\n\r\n") {
            if client.read_exact(&mut byte).await.is_err() {
                break;
            }
            answer.push(byte[0]);
        }
        if !after.is_empty() {
            let _ = client.write_all(after).await;
            let _ = client.shutdown().await;
        }
        let mut tail = Vec::new();
        if read_tail {
            let _ = client.read_to_end(&mut tail).await;
        }
        drop(client);
        (String::from_utf8(answer).unwrap(), tail)
    };
    let ((), result) = tokio::join!(relay(relayed, upstream), driving);
    result
}

/// Spawns a loopback TLS proxy that handles one `CONNECT` tunnel (reading 9
/// bytes and replying `world-tls`) followed by one plain HTTP request (replying
/// `200 OK` / `ok`), recording both heads and the tunnel payload.
async fn spawn_tls_connect_and_plain_proxy(
    owner: &TaskOwner,
    server_config: Arc<rustls::ServerConfig>,
) -> (SocketAddr, Arc<Mutex<Vec<(String, Vec<u8>)>>>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::<(String, Vec<u8>)>::new()));
    let seen_writer = Arc::clone(&seen);
    let acceptor = tokio_rustls::TlsAcceptor::from(server_config);
    owner.spawn(async move {
        for index in 0..2 {
            let Ok((tcp, _)) = listener.accept().await else {
                break;
            };
            let Ok(mut tls) = acceptor.accept(tcp).await else {
                continue;
            };
            let Some(head) = read_http_head(&mut tls).await else {
                continue;
            };
            if index == 0 {
                tls.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                    .await
                    .unwrap();
                tls.flush().await.unwrap();
                let mut payload = vec![0; 9];
                tls.read_exact(&mut payload).await.unwrap();
                seen_writer.lock().await.push((head, payload));
                tls.write_all(b"world-tls").await.unwrap();
            } else {
                seen_writer.lock().await.push((head, Vec::new()));
                tls.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                )
                .await
                .unwrap();
            }
            tls.flush().await.unwrap();
            let _ = tls.shutdown().await;
        }
    });
    (addr, seen)
}

/// An `https://` upstream proxy carries both `CONNECT` tunnels and plain HTTP
/// requests with `Proxy-Authorization` encrypted inside TLS verified against
/// the Run's `Trust` built once and shared across connections.
#[tokio::test]
async fn https_upstream_proxy_carries_connect_and_plain_requests_inside_tls() {
    let env = TestEnv::new();
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let (_, refusals) = audit(&env, &owner);
    let (server_config, ca_der) = tls_proxy_identity();
    let trust = Trust::default_roots()
        .with_trusted_cas(TLS_PROXY_HOST, vec![ca_der.into()])
        .unwrap();
    let client_config = Arc::new(trust.client_config(Clock::system(), None));
    let (addr, seen) = spawn_tls_connect_and_plain_proxy(&owner, server_config).await;

    let relay_password = "relay-tls-secret";
    let relay_auth = basic(USERNAME, relay_password);
    let upstream_auth = basic("provider-user", "provider-tls-secret");
    let mode = Mode::Http {
        authorization: Some(SecretString::from(upstream_auth.clone())),
        tls: Some(UpstreamTls {
            host: TLS_PROXY_HOST.to_owned(),
            config: client_config,
        }),
    };
    let tls_upstream = upstream(addr, mode, relay_password, refusals);

    // Connection 1: CONNECT tunnel through https:// upstream proxy.
    let (connect_head, tunnel_reply) = through_full(
        &tls_upstream,
        &connect_to("site.test:443", Some(&relay_auth)),
        b"hello-tls",
        true,
    )
    .await;
    assert!(connect_head.starts_with("HTTP/1.1 200"), "{connect_head}");
    assert_eq!(tunnel_reply, b"world-tls");

    // Connection 2: plain HTTP request reusing the same shared ClientConfig.
    let plain_req = format!(
        concat!(
            "GET http://192.31.196.1/inside-tls HTTP/1.1\r\n",
            "Host: 192.31.196.1\r\n",
            "Proxy-Authorization: {}\r\n",
            "Connection: X-Hop-Leak\r\n",
            "X-Hop-Leak: drop\r\n",
            "Accept: text/plain\r\n",
            "\r\n"
        ),
        relay_auth
    );
    let (plain_head, plain_body) = through_full(&tls_upstream, &plain_req, b"", true).await;
    assert!(plain_head.starts_with("HTTP/1.1 200"), "{plain_head}");
    assert_eq!(plain_body, b"ok");

    let observed = seen.lock().await.clone();
    assert_eq!(observed.len(), 2);
    assert!(
        observed[0]
            .0
            .starts_with("CONNECT site.test:443 HTTP/1.1\r\n")
    );
    assert!(
        observed[0]
            .0
            .contains(&format!("Proxy-Authorization: {upstream_auth}\r\n"))
    );
    assert!(!observed[0].0.contains(&relay_auth));
    assert_eq!(observed[0].1, b"hello-tls");

    assert!(
        observed[1]
            .0
            .starts_with("GET http://192.31.196.1/inside-tls HTTP/1.1\r\n")
    );
    assert!(
        observed[1]
            .0
            .contains(&format!("Proxy-Authorization: {upstream_auth}\r\n"))
    );
    assert!(!observed[1].0.contains(&relay_auth));
    assert!(!observed[1].0.contains("X-Hop-Leak"));

    owner.cancel();
}

/// An `https://` upstream proxy presenting an untrusted certificate fails
/// closed before any `CONNECT` request or `Proxy-Authorization` header leaves
/// the relay, recording `Met::Unreachable` and returning the relay's `502`
/// (`Proxy-Status`).
#[tokio::test]
async fn https_upstream_proxy_with_untrusted_cert_fails_closed_before_sending_credentials() {
    let env = TestEnv::new();
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let (_, refusals) = audit(&env, &owner);
    let (server_config, _ca_der) = tls_proxy_identity();
    // Default roots only — does NOT trust the fixture's private CA.
    let untrusted_config = Arc::new(Trust::default_roots().client_config(Clock::system(), None));

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handshakes_completed = Arc::new(AtomicUsize::new(0));
    let handshakes_writer = Arc::clone(&handshakes_completed);
    let acceptor = tokio_rustls::TlsAcceptor::from(server_config);
    owner.spawn(async move {
        if let Ok((tcp, _)) = listener.accept().await
            && acceptor.accept(tcp).await.is_ok()
        {
            handshakes_writer.fetch_add(1, Ordering::Relaxed);
        }
    });

    let relay_password = "relay-untrusted-secret";
    let relay_auth = basic(USERNAME, relay_password);
    let upstream_auth = basic("provider-user", "never-leak-this-secret");
    let mode = Mode::Http {
        authorization: Some(SecretString::from(upstream_auth)),
        tls: Some(UpstreamTls {
            host: TLS_PROXY_HOST.to_owned(),
            config: untrusted_config,
        }),
    };
    let tls_upstream = upstream(addr, mode, relay_password, refusals);

    let answer = through(
        &tls_upstream,
        &connect_to("secret.test:443", Some(&relay_auth)),
        b"",
    )
    .await;

    owner.cancel();
    assert!(answer.starts_with("HTTP/1.1 502 Bad Gateway"), "{answer}");
    assert!(
        answer.contains("Proxy-Status: goodfetch-relay; error=connection_refused"),
        "{answer}"
    );
    assert!(
        tls_upstream
            .outcomes
            .unreachable("https://secret.test:443/")
    );
    assert!(!tls_upstream.outcomes.refused("https://secret.test:443/"));
    assert_eq!(handshakes_completed.load(Ordering::Relaxed), 0);
}

/// Over an `https://` upstream proxy, `407` responses record
/// `Met::CredentialsRefused` and non-2xx `CONNECT` responses capture their
/// `ProviderAnswer` identically to `http://` upstreams, clearing on success.
#[tokio::test]
async fn https_upstream_proxy_tracks_407_and_captures_provider_answer() {
    let env = TestEnv::new();
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let (_, refusals) = audit(&env, &owner);
    let (server_config, ca_der) = tls_proxy_identity();
    let trust = Trust::default_roots()
        .with_trusted_cas(TLS_PROXY_HOST, vec![ca_der.into()])
        .unwrap();
    let client_config = Arc::new(trust.client_config(Clock::system(), None));

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(server_config);
    let answers = vec![
        "HTTP/1.1 407 Proxy Authentication Required\r\nX-Error-Description: Authentication failed\r\nContent-Length: 0\r\n\r\n",
        "HTTP/1.1 502 Bad Gateway\r\nX-Error-Description: Exit node offline\r\nContent-Length: 0\r\n\r\n",
        "HTTP/1.1 200 Connection established\r\n\r\n",
    ];
    owner.spawn(async move {
        for answer in answers {
            let Ok((tcp, _)) = listener.accept().await else {
                break;
            };
            let Ok(mut tls) = acceptor.accept(tcp).await else {
                continue;
            };
            let _ = read_http_head(&mut tls).await;
            let _ = tls.write_all(answer.as_bytes()).await;
            let _ = tls.flush().await;
            let _ = tls.shutdown().await;
        }
    });

    let relay_password = "relay-auth-tls";
    let relay_auth = basic(USERNAME, relay_password);
    let mode = Mode::Http {
        authorization: Some(SecretString::from(basic("customer", "bad-secret"))),
        tls: Some(UpstreamTls {
            host: TLS_PROXY_HOST.to_owned(),
            config: client_config,
        }),
    };
    let tls_upstream = Upstream {
        refusal: Some(ByAuthority::default()),
        ..upstream(addr, mode, relay_password, refusals)
    };
    let req = connect_to("site.test:443", Some(&relay_auth));
    let latest = |u: &Upstream| {
        u.refusal
            .as_ref()
            .unwrap()
            .get("site.test:443")
            .map(|a| (a.status, a.header("x-error-description").map(str::to_owned)))
    };

    let ans_407 = through(&tls_upstream, &req, b"").await;
    let refused_after_407 = tls_upstream.outcomes.refused("https://site.test:443/");
    let captured_407 = latest(&tls_upstream);

    let ans_502 = through(&tls_upstream, &req, b"").await;
    let refused_after_502 = tls_upstream.outcomes.refused("https://site.test:443/");
    let captured_502 = latest(&tls_upstream);

    let ans_200 = through(&tls_upstream, &req, b"").await;
    let captured_200 = latest(&tls_upstream);

    owner.cancel();
    assert!(ans_407.starts_with("HTTP/1.1 407"), "{ans_407}");
    assert!(refused_after_407);
    assert_eq!(
        captured_407,
        Some((407, Some("Authentication failed".to_owned())))
    );
    assert!(ans_502.starts_with("HTTP/1.1 502"), "{ans_502}");
    assert!(!refused_after_502);
    assert_eq!(
        captured_502,
        Some((502, Some("Exit node offline".to_owned())))
    );
    assert!(ans_200.starts_with("HTTP/1.1 200"), "{ans_200}");
    assert_eq!(captured_200, None);
}

/// Test operation that opens a Run, wires its `ProxyUsage` into an `https://`
/// upstream relay, and tunnels one `CONNECT` exchange so ahead-charged byte
/// metering and `Limit` cutoffs over TLS can be verified against `run.usage`.
const HTTPS_RELAY_USAGE: Operation = Operation {
    name: "test.https_relay_usage",
    description: "Relays one CONNECT tunnel over https:// with ProxyUsage metering.",
    class: OperationClass::Effect,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<Value>,
    result: schema_of::<Value>,
    events: &[],
    cancellable: false,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
};

/// Response head sent by the loopback TLS proxy fixture on `CONNECT` success.
const TLS_CONNECT_OK: &[u8] = b"HTTP/1.1 200 Connection established\r\n\r\n";

/// Upload payload sent through the metered `https://` `CONNECT` tunnel.
const TLS_UPLOAD: &[u8] = b"hello-tls";

/// Spawns a loopback TLS proxy that accepts one `CONNECT`, records the raw
/// `CONNECT` head, answers [`TLS_CONNECT_OK`], reads [`TLS_UPLOAD`], and writes
/// `download_bytes` bytes back (ignoring early close on a `Limit` cutoff).
async fn spawn_tls_capture_proxy(
    owner: &TaskOwner,
    server_config: Arc<rustls::ServerConfig>,
    download_bytes: usize,
) -> (SocketAddr, Arc<Mutex<Option<String>>>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(server_config);
    let seen_head = Arc::new(Mutex::new(None::<String>));
    let seen_head_writer = Arc::clone(&seen_head);
    owner.spawn(async move {
        let Ok((tcp, _)) = listener.accept().await else {
            return;
        };
        let Ok(mut tls) = acceptor.accept(tcp).await else {
            return;
        };
        let Some(head) = read_http_head(&mut tls).await else {
            return;
        };
        *seen_head_writer.lock().await = Some(head);
        if tls.write_all(TLS_CONNECT_OK).await.is_err() || tls.flush().await.is_err() {
            return;
        }
        let mut upload = vec![0; TLS_UPLOAD.len()];
        if tls.read_exact(&mut upload).await.is_err() {
            return;
        }
        let payload = vec![b'x'; download_bytes];
        let _ = tls.write_all(&payload).await;
        let _ = tls.flush().await;
        let _ = tls.shutdown().await;
    });
    (addr, seen_head)
}

/// Handler for [`HTTPS_RELAY_USAGE`].
async fn https_relay_usage(params: Value, context: CallContext) -> Result<Value, CallError> {
    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let download_bytes = usize::try_from(params["download_bytes"].as_u64().unwrap()).unwrap();
    let home = Home::new(PathBuf::from(params["home"].as_str().unwrap()));

    let started = context
        .runs()
        .start(Start {
            run_id: Some(run_id),
            tags: Tags::default(),
            kind: RunKind::Collie,
            needs: Product::Collie,
            inputs: BTreeMap::new(),
            ended_by: EndedBy::Finish,
            initialize: None,
            policy_version: None,
            weakened: Vec::new(),
            binding: None,
            clean_up_digest: None,
            checkpoint_interval: None,
            timeout: None,
            settings: None,
            detached: false,
        })
        .await
        .map_err(goodfetch_engine::run::start_error)?;
    let Started::New(run) = started else {
        panic!("the Run began before");
    };

    let usage = Arc::new(ProxyUsage::new(
        run.identity.clone(),
        run.charging.clone(),
        ProxyKind::Residential,
        None,
    ));
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let log = AuditLog::of(&home, None, Arc::new(owner.child()));
    let refusals = Refusals::new(
        log,
        Clock::paused(UNIX_EPOCH + Duration::from_hours(491_001)),
        Arc::new(owner.child()),
    );
    let (server_config, ca_der) = tls_proxy_identity();
    let trust = Trust::default_roots()
        .with_trusted_cas(TLS_PROXY_HOST, vec![ca_der.into()])
        .unwrap();
    let client_config = Arc::new(trust.client_config(Clock::system(), None));
    let (addr, seen_head) = spawn_tls_capture_proxy(&owner, server_config, download_bytes).await;

    let relay_password = "relay-usage-tls";
    let relay_auth = basic(USERNAME, relay_password);
    let mode = Mode::Http {
        authorization: Some(SecretString::from(basic(
            "provider-user",
            "provider-secret",
        ))),
        tls: Some(UpstreamTls {
            host: TLS_PROXY_HOST.to_owned(),
            config: client_config,
        }),
    };
    let tls_upstream = Upstream {
        usage: Some(Arc::clone(&usage)),
        ..upstream(addr, mode, relay_password, refusals)
    };
    let (connect_head, tail) = through_full(
        &tls_upstream,
        &connect_to("site.test:443", Some(&relay_auth)),
        TLS_UPLOAD,
        true,
    )
    .await;
    owner.cancel();
    drop(tls_upstream);
    let refusal_code = usage.refusal().map(|error| error.code().to_owned());
    drop(usage);

    let upstream_connect_head_bytes = seen_head.lock().await.as_deref().map_or(0, str::len);
    Ok(json!({
        "connect_head": connect_head,
        "received_bytes": tail.len(),
        "upstream_connect_head_bytes": upstream_connect_head_bytes,
        "refusal_code": refusal_code,
    }))
}

/// Runs an in-process engine with [`HTTPS_RELAY_USAGE`] and executes `calls`
/// in turn, returning each JSON-RPC reply.
fn usage_calls(env: &TestEnv, calls: &[(&str, Value)]) -> Vec<Value> {
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("1.4.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(
            Contribution::new("test")
                .with_handler(Handler::new(&HTTPS_RELAY_USAGE, https_relay_usage))
                .with_handler(Handler::new(&HTTPS_PROVIDER_PROXY, https_provider_proxy)),
        );
    let engine = Engine::new(identity, &composition).unwrap();
    goodfetch_test_support::runtime().block_on(async {
        let mut environment = BTreeMap::new();
        environment.insert(
            std::ffi::OsString::from("PROXY_PASSWORD"),
            std::ffi::OsString::from("provider-tls-secret"),
        );
        let dependencies = Dependencies {
            environment,
            keychain: goodfetch_engine::secrets::Keychain::absent(),
            home: Home::new(env.home().to_owned()),
            clock: Clock::paused(env.start_time()),
            entropy: Entropy::seeded(env.seed()),
            blocking: BlockingPolicy::Inline,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
        };
        let (network, dialer) = transport::in_memory();
        let client = async {
            let (reader, mut writer) = dialer.connect().await.unwrap().split();
            let mut lines = BufReader::new(reader).lines();
            let mut reply = async |id: i64, method: &str, params: Value| {
                let mut line = serde_json::to_vec(
                    &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
                )
                .unwrap();
                line.push(b'\n');
                writer.write_all(&line).await.unwrap();
                loop {
                    let line = lines.next_line().await.unwrap().unwrap();
                    let message: Value = serde_json::from_str(&line).unwrap();
                    if message["id"] == json!(id) {
                        return message;
                    }
                }
            };
            let hello = reply(
                0,
                "hello",
                json!({
                    "protocol_version": "0.1",
                    "surface": "rust",
                    "needs": "collie",
                    "product_version": "1.4.0",
                }),
            )
            .await;
            assert_eq!(hello["result"]["product"], "collie");
            let mut answers = Vec::new();
            for (id, (method, params)) in (1..).zip(calls) {
                answers.push(reply(id, method, params.clone()).await);
            }
            drop(reply);
            writer.shutdown().await.unwrap();
            answers
        };
        let (served, answers) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            client
        );
        served.unwrap();
        answers
    })
}

/// Ahead-charged byte metering (`ProxyUsage`) over an `https://` upstream proxy
/// settles the exact bytes carried in both directions (handshake and payload)
/// under the Session's proxy kind.
#[test]
fn https_upstream_proxy_meters_ahead_charged_proxy_usage_by_kind() {
    let env = TestEnv::new();
    let download_bytes = 9_usize;
    let answers = usage_calls(
        &env,
        &[
            (
                "test.https_relay_usage",
                json!({
                    "run_id": "https-metered",
                    "download_bytes": download_bytes,
                    "home": env.home(),
                }),
            ),
            ("run.finish", json!({ "run_id": "https-metered" })),
            ("run.usage", json!({ "run_id": "https-metered" })),
        ],
    );

    let relayed = &answers[0]["result"];
    assert!(
        relayed["connect_head"]
            .as_str()
            .is_some_and(|head| head.starts_with("HTTP/1.1 200")),
        "{answers:?}"
    );
    assert_eq!(relayed["received_bytes"], json!(download_bytes));
    assert_eq!(relayed["refusal_code"], Value::Null);

    let connect_head_bytes = relayed["upstream_connect_head_bytes"].as_u64().unwrap();
    let expected_bytes = connect_head_bytes
        + u64::try_from(TLS_UPLOAD.len() + TLS_CONNECT_OK.len() + download_bytes).unwrap();
    assert_eq!(
        (
            &answers[2]["result"]["proxy_bytes"],
            &answers[2]["result"]["proxy_bytes_by_kind"],
        ),
        (
            &json!(expected_bytes),
            &json!([{ "kind": "residential", "bytes": expected_bytes }]),
        ),
        "{answers:?}"
    );
}

/// A `proxy_bytes` `Limit` cuts off an `https://` upstream tunnel mid-transfer,
/// records `limit_reached` on `ProxyUsage`, stops the Run on the Limit, and
/// never charges beyond the Limit's cap.
#[test]
fn https_upstream_proxy_cuts_off_tunnel_when_proxy_bytes_limit_is_reached() {
    let env = TestEnv::new();
    let cap: u64 = 40 * 1024;
    let download_bytes: u64 = 96 * 1024;
    let answers = usage_calls(
        &env,
        &[
            (
                "usage.set",
                json!({
                    "scope": "install",
                    "usage_kind": "proxy_bytes",
                    "amount": cap,
                }),
            ),
            (
                "test.https_relay_usage",
                json!({
                    "run_id": "https-capped",
                    "download_bytes": download_bytes,
                    "home": env.home(),
                }),
            ),
            ("run.finish", json!({ "run_id": "https-capped" })),
            ("run.usage", json!({ "run_id": "https-capped" })),
        ],
    );

    let relayed = &answers[1]["result"];
    let received_bytes = relayed["received_bytes"].as_u64().unwrap();
    let charged_bytes = answers[3]["result"]["proxy_bytes"].as_u64().unwrap();
    assert!(
        relayed["connect_head"]
            .as_str()
            .is_some_and(|head| head.starts_with("HTTP/1.1 200")),
        "{answers:?}"
    );
    assert_eq!(
        relayed["refusal_code"],
        json!("limit_reached"),
        "{answers:?}"
    );
    assert!(
        received_bytes < download_bytes,
        "expected Limit cutoff before {download_bytes} bytes, got {received_bytes}"
    );
    assert!(
        charged_bytes > 0 && charged_bytes <= cap,
        "expected 0 < charged_bytes <= {cap}, got {charged_bytes}"
    );
    assert_eq!(
        (
            &answers[2]["result"]["stop_reason"]["kind"],
            &answers[2]["result"]["stop_reason"]["usage_kind"],
        ),
        (&json!("limit"), &json!("proxy_bytes")),
        "{answers:?}"
    );
}

/// Test operation opening either a browser [`SessionProxy`] or an HTTP
/// fetch-tier [`TransportProxy`] against an `https://` Proxy provider on
/// loopback and sending one `CONNECT` exchange through its loopback relay.
const HTTPS_PROVIDER_PROXY: Operation = Operation {
    name: "test.https_provider_proxy",
    description: "Exercises SessionProxy or TransportProxy with an https:// Proxy provider.",
    class: OperationClass::Effect,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<Value>,
    result: schema_of::<Value>,
    events: &[],
    cancellable: false,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
};

/// Sends one `CONNECT` request to the loopback relay at `relay_url` (`http://host:port`)
/// using `credentials`, then writes `upload` and reads the response head and tail.
async fn connect_via_loopback_relay(
    relay_url: &str,
    credentials: (&str, &str),
    authority: &str,
    upload: &[u8],
) -> (String, Vec<u8>) {
    let addr = relay_url.strip_prefix("http://").unwrap();
    let mut client = TcpStream::connect(addr).await.unwrap();
    let auth = basic(credentials.0, credentials.1);
    let request = connect_to(authority, Some(&auth));
    client.write_all(request.as_bytes()).await.unwrap();
    let mut head = Vec::new();
    let mut byte = [0; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if client.read_exact(&mut byte).await.is_err() {
            break;
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).unwrap();
    let mut tail = Vec::new();
    if head.starts_with("HTTP/1.1 200") {
        client.write_all(upload).await.unwrap();
        let _ = client.shutdown().await;
        let _ = client.read_to_end(&mut tail).await;
    }
    (head, tail)
}

/// Builds resolved Collie user configuration targeting `proxy_url` (`oxylabs`
/// for `"session"`, `list` otherwise), optionally trusting `ca_file`.
fn https_provider_settings(
    mode: &str,
    proxy_url: &str,
    trust_ca: bool,
    ca_file: &std::path::Path,
) -> goodfetch_engine::settings::Resolved {
    use goodfetch_engine::settings::{Layers, Values, resolve};
    use goodfetch_protocol::settings::SettingsLayer;

    let mut config = serde_json::Map::new();
    config.insert(
        "network".to_owned(),
        json!({ "resolve": { TLS_PROXY_HOST: ["127.0.0.1"] } }),
    );
    if trust_ca {
        config.insert(
            "tls".to_owned(),
            json!({ "trusted_cas": { TLS_PROXY_HOST: [ca_file.display().to_string()] } }),
        );
    }
    let provider_config = if mode == "session" {
        json!({
            "provider": "oxylabs",
            "providers": {
                "oxylabs": {
                    "username": "me",
                    "password": "env:PROXY_PASSWORD",
                    "endpoint": proxy_url,
                }
            }
        })
    } else {
        json!({
            "provider": "list",
            "providers": {
                "list": {
                    "servers": [{
                        "server": proxy_url,
                        "kind": "datacenter",
                    }]
                }
            }
        })
    };
    config.insert("proxy".to_owned(), provider_config);
    let user_configuration =
        Values::read(SettingsLayer::UserConfiguration, &config, Product::Collie).unwrap();
    resolve(
        &Layers {
            user_configuration,
            ..Layers::default()
        },
        Product::Collie,
        Product::Collie,
    )
    .unwrap()
}

/// Opens either a browser [`crate::proxy::SessionProxy`] or an HTTP fetch-tier
/// [`crate::proxy::TransportProxy`] from `resolved`, tunnels one `CONNECT`,
/// and returns `(connect_head, tail, failure_code)`.
async fn exercise_https_provider_proxy(
    browser_run: &Arc<crate::browser_run::BrowserRun>,
    resolved: &goodfetch_engine::settings::Resolved,
    mode: &str,
) -> Result<(String, Vec<u8>, Option<String>), CallError> {
    use goodfetch_protocol::page::SessionId;
    use secrecy::ExposeSecret as _;

    let session_id = SessionId("run.session-1".to_owned());
    if mode == "session" {
        let powers = crate::proxy::RunPowers {
            identity: browser_run.identity.clone(),
            secrets: browser_run.keys.secrets().clone(),
            politeness: browser_run.politeness.clone(),
            charging: browser_run.charging.clone(),
            refusals: browser_run.engine.refusals(),
            plugins: Arc::clone(&browser_run.plugins),
        };
        let opening = crate::proxy::Opening {
            session: &session_id,
            ordinal: 1,
            currencies: &[],
            proxy_kind: None,
        };
        let session_proxy = crate::proxy::SessionProxy::open(resolved, &powers, &opening)
            .await?
            .expect("SessionProxy must open for https:// oxylabs provider");
        let relay_url = session_proxy.browser_server();
        let (user, pass) = session_proxy.credentials().unwrap();
        let pass = pass.unwrap().expose_secret().to_owned();
        let (head, tail) =
            connect_via_loopback_relay(&relay_url, (user, &pass), "site.test:443", TLS_UPLOAD)
                .await;
        let failure_code = session_proxy
            .failure(
                "https://site.test/",
                &goodfetch_engine::net_error::NetError::TunnelRefused,
            )
            .map(|error| error.code().to_owned());
        Ok((head, tail, failure_code))
    } else {
        let transport_proxy =
            crate::proxy::TransportProxy::open(browser_run, resolved, session_id, 1, None)
                .await?
                .expect("TransportProxy must open for https:// list provider");
        let route = transport_proxy.route();
        let (user, pass) = route.credentials.as_ref().unwrap();
        let (head, tail) = connect_via_loopback_relay(
            &route.url,
            (user, pass.expose_secret()),
            "site.test:443",
            TLS_UPLOAD,
        )
        .await;
        let failure_code = transport_proxy
            .failure("https://site.test/", "net::ERR_TUNNEL_CONNECTION_FAILED")
            .map(|error| error.code().to_owned());
        Ok((head, tail, failure_code))
    }
}

/// Handler for [`HTTPS_PROVIDER_PROXY`].
async fn https_provider_proxy(params: Value, context: CallContext) -> Result<Value, CallError> {
    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let mode = params["mode"].as_str().unwrap();
    let trust_ca = params["trust_ca"].as_bool().unwrap();
    let download_bytes = usize::try_from(params["download_bytes"].as_u64().unwrap()).unwrap();
    let home = PathBuf::from(params["home"].as_str().unwrap());

    let started = context
        .runs()
        .start(Start {
            run_id: Some(run_id),
            tags: Tags::default(),
            kind: RunKind::Collie,
            needs: Product::Collie,
            inputs: BTreeMap::new(),
            ended_by: EndedBy::Finish,
            initialize: None,
            policy_version: None,
            weakened: Vec::new(),
            binding: None,
            clean_up_digest: None,
            checkpoint_interval: None,
            timeout: None,
            settings: None,
            detached: false,
        })
        .await
        .map_err(goodfetch_engine::run::start_error)?;
    let Started::New(run) = started else {
        panic!("the Run began before");
    };
    let browser_run = crate::browser_run::BrowserRun::of(&run, context.engine());

    let (server_config, _ca_der, ca_pem) = tls_proxy_identity_pem();
    let ca_file = home.join("proxy-ca.pem");
    std::fs::write(&ca_file, ca_pem).unwrap();
    let proxy_owner = TaskOwner::root(BlockingPolicy::Inline);
    let (proxy_addr, seen_head) =
        spawn_tls_capture_proxy(&proxy_owner, server_config, download_bytes).await;
    let proxy_url = format!("https://{TLS_PROXY_HOST}:{}", proxy_addr.port());
    let resolved = https_provider_settings(mode, &proxy_url, trust_ca, &ca_file);

    let (connect_head, tail, failure_code) =
        exercise_https_provider_proxy(&browser_run, &resolved, mode).await?;
    proxy_owner.cancel();
    let upstream_head = seen_head.lock().await.clone();
    let expected_auth = basic(
        "customer-me-sessid-79f5a6526323bee7-sesstime-1440",
        "provider-tls-secret",
    );
    let upstream_matched_auth = upstream_head
        .as_deref()
        .is_some_and(|head| head.contains(&format!("Proxy-Authorization: {expected_auth}\r\n")));
    Ok(json!({
        "connect_head": connect_head,
        "received_bytes": tail.len(),
        "upstream_head_bytes": upstream_head.as_ref().map(String::len),
        "upstream_matched_auth": upstream_matched_auth,
        "failure_code": failure_code,
    }))
}

/// A browser [`SessionProxy`] configured with an `https://` hosted provider
/// (`oxylabs`) opens its loopback relay with TLS built once from `tls.trusted_cas`,
/// transmits the Oxylabs sticky `Proxy-Authorization` inside TLS, and meters
/// bytes under `residential` (spec #4615, ticket #4625).
///
/// Covers: `setting:proxy.providers`, `setting:tls.trusted_cas`
#[test]
fn session_proxy_opens_https_hosted_provider_and_meters_usage() {
    let env = TestEnv::new();
    let download_bytes = 12_usize;
    let answers = usage_calls(
        &env,
        &[
            (
                "test.https_provider_proxy",
                json!({
                    "run_id": "https-session-provider",
                    "mode": "session",
                    "trust_ca": true,
                    "download_bytes": download_bytes,
                    "home": env.home(),
                }),
            ),
            ("run.finish", json!({ "run_id": "https-session-provider" })),
            ("run.usage", json!({ "run_id": "https-session-provider" })),
        ],
    );

    let relayed = &answers[0]["result"];
    let connect_head = relayed["connect_head"].as_str().unwrap();
    let upstream_head_bytes = relayed["upstream_head_bytes"].as_u64().unwrap();
    assert!(connect_head.starts_with("HTTP/1.1 200"), "{answers:?}");
    assert_eq!(relayed["received_bytes"], json!(download_bytes));
    assert_eq!(
        relayed["upstream_matched_auth"],
        json!(true),
        "expected Oxylabs sticky credentials inside TLS: {answers:?}"
    );
    let expected_bytes = upstream_head_bytes
        + u64::try_from(TLS_UPLOAD.len() + TLS_CONNECT_OK.len() + download_bytes).unwrap();
    assert_eq!(
        (
            &answers[2]["result"]["proxy_bytes"],
            &answers[2]["result"]["proxy_bytes_by_kind"],
        ),
        (
            &json!(expected_bytes),
            &json!([{ "kind": "residential", "bytes": expected_bytes }]),
        ),
        "{answers:?}"
    );
}

/// An HTTP fetch-tier [`TransportProxy`] configured with an `https://` `list`
/// provider tunnels and meters bytes when `tls.trusted_cas` trusts the proxy
/// CA, and fails closed with `502` + `Proxy-Status` and zero upstream bytes
/// when the CA is untrusted (spec #4615, ticket #4625).
///
/// Covers: `setting:proxy.providers`, `setting:tls.trusted_cas`
#[test]
fn transport_proxy_https_list_provider_tunnels_when_trusted_and_fails_closed_when_untrusted() {
    let env = TestEnv::new();
    let download_bytes = 11_usize;
    let answers = usage_calls(
        &env,
        &[
            (
                "test.https_provider_proxy",
                json!({
                    "run_id": "https-transport-trusted",
                    "mode": "transport",
                    "trust_ca": true,
                    "download_bytes": download_bytes,
                    "home": env.home(),
                }),
            ),
            ("run.finish", json!({ "run_id": "https-transport-trusted" })),
            ("run.usage", json!({ "run_id": "https-transport-trusted" })),
            (
                "test.https_provider_proxy",
                json!({
                    "run_id": "https-transport-untrusted",
                    "mode": "transport",
                    "trust_ca": false,
                    "download_bytes": download_bytes,
                    "home": env.home(),
                }),
            ),
            (
                "run.finish",
                json!({ "run_id": "https-transport-untrusted" }),
            ),
        ],
    );

    let trusted = &answers[0]["result"];
    let trusted_head = trusted["connect_head"].as_str().unwrap();
    let trusted_upstream_bytes = trusted["upstream_head_bytes"].as_u64().unwrap();
    assert!(trusted_head.starts_with("HTTP/1.1 200"), "{answers:?}");
    assert_eq!(trusted["received_bytes"], json!(download_bytes));
    let expected_bytes = trusted_upstream_bytes
        + u64::try_from(TLS_UPLOAD.len() + TLS_CONNECT_OK.len() + download_bytes).unwrap();
    assert_eq!(
        (
            &answers[2]["result"]["proxy_bytes"],
            &answers[2]["result"]["proxy_bytes_by_kind"],
        ),
        (
            &json!(expected_bytes),
            &json!([{ "kind": "datacenter", "bytes": expected_bytes }]),
        ),
        "{answers:?}"
    );

    let untrusted = &answers[3]["result"];
    let untrusted_head = untrusted["connect_head"].as_str().unwrap();
    assert!(untrusted_head.starts_with("HTTP/1.1 502"), "{answers:?}");
    assert!(
        untrusted_head.contains("Proxy-Status:") && untrusted_head.contains("connection_refused"),
        "{untrusted_head}"
    );
    assert_eq!(untrusted["upstream_head_bytes"], Value::Null);
    assert_eq!(untrusted["failure_code"], json!("proxy_unavailable"));
}

/// Upstream TCP connections opened by `proxy::relay::Upstream::connect` enable
/// `TCP_NODELAY` so Nagle + delayed-ACK never stalls relayed proxy traffic.
#[tokio::test]
async fn upstream_connect_enables_tcp_nodelay() {
    use crate::egress_relay::leg::Leg;

    let env = TestEnv::new();
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let (_, refusals) = audit(&env, &owner);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let upstream = upstream(address, socks5(), "relay-password", refusals);

    let (leg, accepted) = tokio::join!(upstream.connect(), listener.accept());
    let _accepted = accepted.unwrap();
    let Some(Leg::Plain(stream)) = leg else {
        panic!("expected Plain upstream TCP leg");
    };
    let nodelay = stream.nodelay().unwrap();

    owner.cancel();
    assert!(
        nodelay,
        "proxy relay upstream TcpStream must enable TCP_NODELAY"
    );
}

/// Entering `proxy::relay::relay` enables `TCP_NODELAY` on the accepted client
/// socket, verified deterministically via a cloned OS socket handle.
#[tokio::test]
async fn accepted_client_socket_enables_tcp_nodelay_on_relay_entry() {
    let env = TestEnv::new();
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let (_, refusals) = audit(&env, &owner);
    let relay_password = "relay-nodelay-password";
    let relay_auth = basic(USERNAME, relay_password);
    let (proxy_addr, _) =
        fake_http_proxy(&owner, vec!["HTTP/1.1 200 Connection Established\r\n\r\n"]).await;
    let upstream = upstream(
        proxy_addr,
        Mode::Http {
            authorization: None,
            tls: None,
        },
        relay_password,
        refusals,
    );

    let clients = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let (client_res, accepted_res) = tokio::join!(
        TcpStream::connect(clients.local_addr().unwrap()),
        clients.accept()
    );
    let mut client = client_res.unwrap();
    let (relayed, _) = accepted_res.unwrap();

    // Clone the accepted OS socket handle so we can query `TCP_NODELAY` on the
    // exact descriptor before and after `relay` handles the connection.
    let std_relayed = relayed.into_std().unwrap();
    let observer = std_relayed.try_clone().unwrap();
    let relayed = TcpStream::from_std(std_relayed).unwrap();
    assert!(
        !observer.nodelay().unwrap(),
        "accepted loopback socket must start with TCP_NODELAY disabled"
    );

    let driving = async {
        let req = connect_to("127.0.0.1:443", Some(&relay_auth));
        client.write_all(req.as_bytes()).await.unwrap();
        let head = read_http_head(&mut client).await.unwrap();
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        drop(client);
    };
    tokio::join!(relay(relayed, &upstream), driving);
    let nodelay_after = observer.nodelay().unwrap();

    owner.cancel();
    assert!(
        nodelay_after,
        "proxy::relay must enable TCP_NODELAY on the accepted client socket"
    );
}

/// Loopback TCP listener whose listen backlog of 1 is filled without calling
/// `accept`, so Linux drops subsequent SYNs until the client's deadline fires.
#[cfg(target_os = "linux")]
struct Blackhole {
    address: SocketAddr,
    _listener: std::net::TcpListener,
    _held: Vec<std::net::TcpStream>,
}

#[cfg(target_os = "linux")]
impl Blackhole {
    fn bind() -> Self {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
            .unwrap();
        let listener = rt.block_on(async {
            let socket = tokio::net::TcpSocket::new_v4().unwrap();
            socket
                .bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
                .unwrap();
            socket.listen(1).unwrap().into_std().unwrap()
        });
        let address = listener.local_addr().unwrap();
        let mut held = Vec::new();
        while held.len() < 16 {
            match std::net::TcpStream::connect_timeout(&address, Duration::from_millis(25)) {
                Ok(stream) => held.push(stream),
                Err(_) => break,
            }
        }
        Self {
            address,
            _listener: listener,
            _held: held,
        }
    }
}

/// Linux: a stalled first proxy address in `proxy::relay::Upstream::connect`
/// starts the second proxy address after `resolver.attempt_delay` on the
/// paused clock and connects to it (ADR 0118, #5218).
///
/// Covers: `story:3-148`, `setting:resolver.attempt_delay`
#[cfg(target_os = "linux")]
#[test]
fn upstream_connect_starts_second_address_after_attempt_delay() {
    let blackhole = Blackhole::bind();
    let env = TestEnv::new();
    let delays = goodfetch_engine::happy_eyeballs::Delays {
        resolution: Duration::from_millis(50),
        attempt: Duration::from_millis(250),
    };

    let (connected_peer, live_addr, waited) = goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(UNIX_EPOCH);
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let (_, refusals) = audit(&env, &owner);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let live_addr = listener.local_addr().unwrap();
        let upstream = Upstream {
            addresses: vec![blackhole.address, live_addr],
            clock,
            delays,
            connect_deadline: Duration::from_secs(10),
            ..upstream(live_addr, socks5(), "relay-password", refusals)
        };
        let started = clock.now();
        let (leg, accepted) = tokio::join!(upstream.connect(), listener.accept());
        let waited = clock.now().duration_since(started);
        let _ = accepted.unwrap();
        let peer = match leg {
            Some(crate::egress_relay::leg::Leg::Plain(stream)) => stream.peer_addr().unwrap(),
            other => panic!("expected Plain upstream leg, got {}", other.is_some()),
        };
        owner.cancel();
        (peer, live_addr, waited)
    });

    assert_eq!(connected_peer, live_addr);
    assert_eq!(waited, delays.attempt);
}

/// Linux: multiple stalled proxy addresses in `proxy::relay::Upstream::connect`
/// time out together within one shared `connect_deadline` rather than one
/// deadline per address (ADR 0118, #5218).
///
/// Covers: `story:3-148`, `story:5-88`
#[cfg(target_os = "linux")]
#[test]
fn upstream_connect_multiple_stalled_addresses_time_out_within_one_connect_deadline() {
    let first = Blackhole::bind();
    let second = Blackhole::bind();
    let env = TestEnv::new();
    let deadline = Duration::from_secs(10);
    let delays = goodfetch_engine::happy_eyeballs::Delays {
        resolution: Duration::from_millis(50),
        attempt: Duration::from_millis(250),
    };

    let (leg_is_none, waited) = goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(UNIX_EPOCH);
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let (_, refusals) = audit(&env, &owner);
        let upstream = Upstream {
            addresses: vec![first.address, second.address],
            clock,
            delays,
            connect_deadline: deadline,
            ..upstream(first.address, socks5(), "relay-password", refusals)
        };
        let started = clock.now();
        let leg = upstream.connect().await;
        let waited = clock.now().duration_since(started);
        owner.cancel();
        (leg.is_none(), waited)
    });

    assert!(leg_is_none);
    assert_eq!(waited, deadline);
}

/// An `https://` upstream proxy whose TLS handshake stalls is bounded by the
/// same single shared `connect_deadline` on the paused clock across all OSes
/// (ADR 0118, #5218).
#[test]
fn upstream_connect_https_proxy_handshake_shares_connect_deadline() {
    let env = TestEnv::new();
    let deadline = Duration::from_secs(10);
    let (leg_is_none, waited) = goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(UNIX_EPOCH);
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let (_, refusals) = audit(&env, &owner);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Accept TCP and stall the TLS handshake forever.
        owner.spawn(async move {
            let Ok((_stream, _)) = listener.accept().await else {
                return;
            };
            std::future::pending::<()>().await;
        });
        let (_server_config, ca_der) = tls_proxy_identity();
        let trust = Trust::default_roots()
            .with_trusted_cas(TLS_PROXY_HOST, vec![ca_der.into()])
            .unwrap();
        let client_config = Arc::new(trust.client_config(clock, None));
        let mode = Mode::Http {
            authorization: None,
            tls: Some(UpstreamTls {
                host: TLS_PROXY_HOST.to_owned(),
                config: client_config,
            }),
        };
        let upstream = Upstream {
            addresses: vec![addr],
            clock,
            connect_deadline: deadline,
            ..upstream(addr, mode, "relay-password", refusals)
        };
        let started = clock.now();
        let leg = upstream.connect().await;
        let waited = clock.now().duration_since(started);
        owner.cancel();
        (leg.is_none(), waited)
    });

    assert!(leg_is_none);
    assert_eq!(waited, deadline);
}
