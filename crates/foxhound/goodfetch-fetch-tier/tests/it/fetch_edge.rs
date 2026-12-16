//! The fetch edge cases of the `http` tier (ADR 0118; spec #579): reqwest
//! and `wreq`, each under the fetch driver, against the Proving ground's `fetch-edge.test`
//! pages. A cut body fails with `response_truncated` and a body ended by
//! its connection's close is whole (pitfall H15); a request the site never
//! processed is sent once more on a new connection, never a second time,
//! and any other transport failure is `navigation_failed` (pitfall H05).

use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::response_limits::Limits;
use goodfetch_fetch_tier::{FetchBounds, FetchFailure, Fetched, Hop, Transport, fetch};
use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_FIRST_BYTE, TIMEOUT_NAVIGATION};
use goodfetch_test_support::{ProvingGround, TestEnv};
use rstest::rstest;
use serde_json::Value;
use url::Url;

use crate::{Stack, requests_for, running_clock_runtime, transport};

/// Any seed: the fetch edge pages are served on every one.
const SEED: u64 = 763;

/// The fetch edge pages' host.
const HOST: &str = "fetch-edge.test";

/// `timeout.first_byte` and `timeout.navigation` at 30 s each.
fn deadlines() -> FetchBounds {
    FetchBounds {
        first_byte: Deadline::given(&TIMEOUT_FIRST_BYTE, 30_000, SettingsLayer::Run),
        navigation: Deadline::given(&TIMEOUT_NAVIGATION, 30_000, SettingsLayer::Run),
        limits: Limits::default(),
    }
}

/// Fetches each of `hops` in turn through `transport`, on one runtime, so
/// a later hop may reuse an earlier one's connection.
fn fetched_in_turn(transport: &dyn Transport, hops: &[Hop]) -> Vec<Result<Fetched, CallError>> {
    running_clock_runtime().block_on(async {
        let mut answers = Vec::new();
        for hop in hops {
            answers.push(
                fetch(transport, hop, &deadlines(), &Clock::system())
                    .await
                    .map_err(FetchFailure::into_error),
            );
        }
        answers
    })
}

/// A `GET` of `path` on `host` over plain HTTP.
fn plain(proving_ground: &ProvingGround, host: &str, path: &str) -> Hop {
    Hop::get(Url::parse(&proving_ground.url(host, path)).unwrap())
}

/// How a hop reaches the Proving ground.
#[derive(Clone, Copy, Debug)]
enum Over {
    /// Plain HTTP/1.1.
    Plain,
    /// TLS, where ALPN offers HTTP/2 first.
    Tls,
}

/// A `GET` of `path` on `host` over `over`.
fn get(proving_ground: &ProvingGround, over: Over, host: &str, path: &str) -> Hop {
    match over {
        Over::Plain => plain(proving_ground, host, path),
        Over::Tls => Hop::get(
            Url::parse(&format!(
                "https://{host}:{}{path}",
                proving_ground.address().port()
            ))
            .unwrap(),
        ),
    }
}

/// Covers: story:5-126, story:5-122
#[rstest]
#[case::a_body_shorter_than_its_content_length("/cut/content-length", true)]
#[case::a_chunked_body_missing_its_last_chunk("/cut/chunked", true)]
#[case::a_body_its_connection_cut("/cut/connection", true)]
#[case::a_compressed_body_whose_transfer_is_cut("/cut/gzip-content-length", true)]
#[case::a_compressed_stream_ending_early_in_a_whole_transfer("/cut/gzip", false)]
fn a_cut_body_fails_with_response_truncated(
    #[case] path: &str,
    #[case] transfer_cut: bool,
    #[values(Stack::Reqwest, Stack::Wreq)] stack: Stack,
) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let transport = transport(stack, &proving_ground, None);
    let hop = plain(&proving_ground, HOST, path);

    let error = fetched_in_turn(transport.as_ref(), std::slice::from_ref(&hop))
        .remove(0)
        .unwrap_err();

    assert_eq!(error.code(), "response_truncated", "{error:?}");
    assert!(error.retryable());
    let details = error.details().unwrap();
    assert_eq!(details["url"], hop.url.as_str());
    let received = details["received"].as_u64().unwrap();
    assert!(received > 0, "{details:?}");
    if let Some(expected) = details["expected"].as_u64() {
        assert_eq!(received < expected, transfer_cut, "{details:?}");
    }
}

/// Covers: story:5-126, story:5-122
#[rstest]
fn a_body_its_connection_s_close_delimits_is_whole_at_the_close(
    #[values(Stack::Reqwest, Stack::Wreq)] stack: Stack,
) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let transport = transport(stack, &proving_ground, None);
    let hop = plain(&proving_ground, HOST, "/close-delimited");

    let page = fetched_in_turn(transport.as_ref(), &[hop])
        .remove(0)
        .unwrap();

    assert_eq!(page.status, 200);
    let text = String::from_utf8(page.body.to_vec()).unwrap();
    assert!(
        text.contains("Line 40 of the fetch edge page at /close-delimited.")
            && text.ends_with("</html>"),
        "{text}"
    );
}

/// Covers: story:5-126, story:5-122
#[rstest]
fn an_http2_stream_reset_after_its_headers_fails_with_response_truncated(
    #[values(Stack::Reqwest, Stack::Wreq)] stack: Stack,
) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let transport = transport(stack, &proving_ground, None);
    let hop = get(&proving_ground, Over::Tls, HOST, "/cut/reset");

    let error = fetched_in_turn(transport.as_ref(), &[hop])
        .remove(0)
        .unwrap_err();

    assert_eq!(error.code(), "response_truncated", "{error:?}");
    let requests = requests_for(&proving_ground, HOST, "/cut/reset");
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(requests[0]["protocol"], "h2");
    assert_eq!(requests[0]["delivery"]["end"]["kind"], "stream_reset");
}

/// Under `cache.mode: "revalidate"`, a response carrying fresh caching
/// headers (`Cache-Control: public, max-age=60`, `ETag`) whose fetch ended
/// `response_truncated` (cut wire transfer, cut gzip stream in a whole
/// transfer, or HTTP/2 stream reset) is never stored and never served: the
/// next fetch of the URL reaches the Proving ground instead of returning a
/// fresh cache hit, and zero files are written to the Response cache folder
/// (ADR 0118; pitfall H15).
///
/// Note: the TLS HTTP/2 reset case runs against the Proving ground's trusted
/// CA (`custom_tls = true`), which ADR 0046 already excludes from the
/// Response cache; the four plain-HTTP cases exercise `Teed` with
/// `store_in_cache = true` directly against the Proving ground (and
/// `cached::tests::a_cut_body_is_not_stored_and_a_second_fetch_reaches_the_site`
/// exercises `Teed` on mid-stream body errors).
///
/// Covers: story:5-126
#[rstest]
#[case::content_length(Over::Plain, "/cut/cached/content-length")]
#[case::chunked(Over::Plain, "/cut/cached/chunked")]
#[case::gzip(Over::Plain, "/cut/cached/gzip")]
#[case::gzip_content_length(Over::Plain, "/cut/cached/gzip-content-length")]
#[case::http2_reset(Over::Tls, "/cut/cached/reset")]
fn a_cut_response_is_never_stored_or_served_under_revalidate(
    #[case] over: Over,
    #[case] path: &str,
    #[values(Stack::Reqwest, Stack::Wreq)] stack: Stack,
) {
    use std::sync::Arc;

    use goodfetch_counted_work::CountedWork;
    use goodfetch_engine::response_cache::{Caching, ResponseCache, ResponseSource};
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_fetch_tier::cached_transport;
    use goodfetch_protocol::response_cache::CacheMode;
    use goodfetch_protocol::run::RunId;

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache_dir = env.home().join("0.1").join("response-cache");
    let cache = ResponseCache::of(
        cache_dir.clone(),
        None,
        Arc::new(TaskOwner::root(BlockingPolicy::Inline)),
        CountedWork::default(),
    );
    let caching = Caching::of(
        ResponseSource::of(&cache, CacheMode::Revalidate),
        "ada",
        RunId::parse("cut-revalidate").unwrap(),
        Clock::system(),
    )
    .unwrap();
    let transport = cached_transport(&caching, transport(stack, &proving_ground, None).into());
    let hop = get(&proving_ground, over, HOST, path);

    let results = fetched_in_turn(transport.as_ref(), &[hop.clone(), hop]);
    assert_eq!(
        results[0].as_ref().unwrap_err().code(),
        "response_truncated"
    );
    assert_eq!(
        results[1].as_ref().unwrap_err().code(),
        "response_truncated"
    );

    let requests = requests_for(&proving_ground, HOST, path);
    assert_eq!(requests.len(), 2, "{requests:?}");

    let bodies_dir = cache_dir.join("bodies");
    #[expect(
        clippy::disallowed_methods,
        reason = "a test verifies the response cache wrote no body file to disk"
    )]
    let stored_bodies = std::fs::read_dir(&bodies_dir).map_or(0, std::iter::Iterator::count);
    assert_eq!(
        stored_bodies,
        0,
        "a cut response must never write a body file into {}",
        bodies_dir.display()
    );
}

/// Covers: story:5-127, story:5-122
#[rstest]
#[case::refused_stream(Over::Tls, HOST, &[], "/refused")]
#[case::http_1_1_required(Over::Tls, HOST, &[], "/http1-required")]
#[case::a_goaway_below_its_stream(Over::Tls, "goaway.fetch-edge.test", &["/target"], "/target")]
#[case::misdirected(Over::Plain, HOST, &[], "/misdirected")]
#[case::a_reused_connection_closing(Over::Plain, HOST, &["/target"], "/reuse/close")]
#[case::a_reused_connection_answering_408(Over::Plain, HOST, &["/target"], "/reuse/408")]
fn a_request_the_site_never_processed_is_sent_once_more_on_a_new_connection(
    #[case] over: Over,
    #[case] host: &str,
    #[case] earlier: &[&str],
    #[case] path: &str,
    #[values(Stack::Reqwest, Stack::Wreq)] stack: Stack,
) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let transport = transport(stack, &proving_ground, None);
    let mut hops: Vec<Hop> = earlier
        .iter()
        .map(|earlier| get(&proving_ground, over, host, earlier))
        .collect();
    hops.push(get(&proving_ground, over, host, path));

    let answer = fetched_in_turn(transport.as_ref(), &hops)
        .pop()
        .unwrap()
        .unwrap();

    assert_eq!(answer.status, 200);
    let requests = requests_for(&proving_ground, host, path);
    let last_two = &requests[requests.len().saturating_sub(2)..];
    assert_eq!(
        last_two.len(),
        2,
        "the request is sent once more: {requests:?}"
    );
    assert_ne!(
        last_two[0]["connection"], last_two[1]["connection"],
        "on a new connection: {requests:?}"
    );
}

/// Covers: story:5-127, story:5-122
#[rstest]
fn http_1_1_required_keeps_its_origin_on_http_1_1(
    #[values(Stack::Reqwest, Stack::Wreq)] stack: Stack,
) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let transport = transport(stack, &proving_ground, None);
    let hops = [
        get(&proving_ground, Over::Tls, HOST, "/http1-required"),
        get(&proving_ground, Over::Tls, HOST, "/target"),
    ];

    let answers = fetched_in_turn(transport.as_ref(), &hops);

    assert!(answers.iter().all(Result::is_ok), "{answers:?}");
    let protocols: Vec<Value> = requests_for(&proving_ground, HOST, "/http1-required")
        .into_iter()
        .chain(requests_for(&proving_ground, HOST, "/target"))
        .map(|request| request["protocol"].clone())
        .collect();
    assert_eq!(protocols, ["h2", "http/1.1", "http/1.1"]);
}

/// Covers: story:5-127, story:5-122
#[rstest]
fn a_request_refused_again_is_never_sent_a_third_time(
    #[values(Stack::Reqwest, Stack::Wreq)] stack: Stack,
) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let transport = transport(stack, &proving_ground, None);
    let hop = get(&proving_ground, Over::Tls, HOST, "/refused/always");

    let error = fetched_in_turn(transport.as_ref(), &[hop])
        .remove(0)
        .unwrap_err();

    assert_eq!(error.code(), "navigation_failed");
    assert_eq!(
        error.details().unwrap()["error"],
        "net::ERR_HTTP2_SERVER_REFUSED_STREAM"
    );
    assert_eq!(
        requests_for(&proving_ground, HOST, "/refused/always").len(),
        2
    );
}

/// A POST of `path` on the fetch edge host over plain HTTP, a read or not.
fn post(proving_ground: &ProvingGround, path: &str, read: bool) -> Hop {
    let mut post = plain(proving_ground, HOST, path);
    post.method = http::Method::POST;
    post.body = Some(bytes::Bytes::from_static(b"q=1"));
    post.read = read;
    post
}

/// Covers: story:5-127, story:5-122
#[rstest]
fn a_post_that_is_no_read_is_not_sent_again_when_its_reused_connection_closes(
    #[values(Stack::Reqwest, Stack::Wreq)] stack: Stack,
) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let transport = transport(stack, &proving_ground, None);
    // A handler's `page.request` POST on the `http` tier.
    let hops = [
        plain(&proving_ground, HOST, "/target"),
        post(&proving_ground, "/reuse/close", false),
    ];

    let error = fetched_in_turn(transport.as_ref(), &hops)
        .pop()
        .unwrap()
        .unwrap_err();

    assert_eq!(error.code(), "navigation_failed", "{error:?}");
    assert_eq!(error.details().unwrap()["error"], "net::ERR_EMPTY_RESPONSE");
    assert_eq!(requests_for(&proving_ground, HOST, "/reuse/close").len(), 1);
}

/// Covers: story:5-127, story:5-122
#[rstest]
fn a_crawl_request_s_post_is_a_read_sent_again_when_its_reused_connection_closes(
    #[values(Stack::Reqwest, Stack::Wreq)] stack: Stack,
) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let transport = transport(stack, &proving_ground, None);
    // A crawl request's own POST, a read whatever its method (ADR 0106).
    let hops = [
        plain(&proving_ground, HOST, "/target"),
        post(&proving_ground, "/reuse/close", true),
    ];

    let answer = fetched_in_turn(transport.as_ref(), &hops)
        .pop()
        .unwrap()
        .unwrap();

    assert_eq!(answer.status, 200);
    assert_eq!(requests_for(&proving_ground, HOST, "/reuse/close").len(), 2);
}

/// Covers: story:5-127
#[test]
fn a_hop_is_a_read_for_an_idempotent_method_alone() {
    let reads: Vec<bool> = [
        "GET", "HEAD", "OPTIONS", "TRACE", "PUT", "DELETE", "POST", "PATCH",
    ]
    .into_iter()
    .map(|method| Hop::idempotent(&http::Method::from_bytes(method.as_bytes()).unwrap()))
    .collect();

    assert_eq!(reads, [true, true, true, true, true, true, false, false]);
}

/// Live loopback tests for ADR 0118 positive-evidence-only resend (#4916):
/// HTTP/2 `GOAWAY` (`stream_id` above/equal/below `last_stream_id` and error
/// shutdowns), HTTP/2 `408` refusal, fresh HTTP/1.1 `408` refusal, concurrent
/// uncertain HTTP/1.1 reuse fail-closed, and dedicated-origin `421` resend
/// with `fetch.transport_resend` Run trace verification on both `Reqwest` and `Wreq`.
#[expect(
    clippy::disallowed_types,
    reason = "loopback HTTP/1.1 and HTTP/2 test peer inside integration test"
)]
#[expect(
    clippy::disallowed_methods,
    reason = "loopback test peer spawns tasks and reads Run trace file after stopping the task owner"
)]
mod positive_evidence_loopback {
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use goodfetch_counted_work::CountedWork;
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::dns::{HostMapping, ResolverSource};
    use goodfetch_engine::egress::Policy;
    use goodfetch_engine::mask::{Masks, Redaction};
    use goodfetch_engine::run_trace::{RequestLog, RunTrace, TRANSPORT_RESEND};
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_engine::tls::{CertificateExceptions, Trust, read_certificates};
    use goodfetch_fetch_tier::{
        Hop, HttpProfile, Reqwest, Transport, TransportConfig, Wreq, fetch,
    };
    use goodfetch_protocol::home::RUN_TRACE_REQUESTS;
    use goodfetch_test_support::TestEnv;
    use rstest::rstest;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;
    use url::Url;

    use crate::{Stack, running_clock_runtime};

    use super::deadlines;

    const H2_HOST: &str = "h2-edge.test";

    #[derive(Clone, Copy)]
    enum H2Behavior {
        /// Remote graceful `GOAWAY(NO_ERROR)` with `last_stream_id = 0` (< stream 1),
        /// then 200 OK on the 2nd connection -> resends once.
        GoAwayAbove,
        /// Remote graceful `GOAWAY(NO_ERROR)` with `last_stream_id = 1` (== stream 1)
        /// then close -> forbidden, zero resend.
        GoAwayEqual,
        /// Remote graceful `GOAWAY(NO_ERROR)` with `last_stream_id = 3` (> stream 1)
        /// then close -> forbidden, zero resend.
        GoAwayBelow,
        /// Remote error `GOAWAY(INTERNAL_ERROR)` with `last_stream_id = 0` -> zero resend.
        GoAwayError,
        /// Remote error `GOAWAY(REFUSED_STREAM)` with `last_stream_id = 0` -> zero resend.
        GoAwayRefusedStream,
        /// Stream 1 answers 200 OK; stream 3 on the reused H2 connection answers 408 -> zero resend.
        ReusedH2Status408,
        /// First connection answers 421; second (dedicated) connection answers 200 -> resends once.
        Status421Then200,
    }

    fn self_signed_tls() -> (TlsAcceptor, Vec<u8>) {
        let cert = rcgen::generate_simple_self_signed(vec![H2_HOST.to_owned()]).unwrap();
        let pem = cert.cert.pem().into_bytes();
        let key =
            rustls::pki_types::PrivateKeyDer::try_from(cert.signing_key.serialize_der()).unwrap();
        #[expect(
            deprecated,
            reason = "test server mirrors the workspace's ring rustls feature"
        )]
        let provider = rustls::crypto::ring::default_provider();
        let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.cert.der().clone()], key)
            .unwrap();
        config.alpn_protocols = vec![b"h2".to_vec()];
        (TlsAcceptor::from(Arc::new(config)), pem)
    }

    fn h2_frame(kind: u8, flags: u8, stream_id: u32, payload: &[u8]) -> Vec<u8> {
        let len = payload.len();
        let len_bytes = u32::try_from(len)
            .expect("test H2 frame length fits in u32")
            .to_be_bytes();
        let mut out = Vec::with_capacity(9 + len);
        out.extend_from_slice(&len_bytes[1..]);
        out.push(kind);
        out.push(flags);
        out.extend_from_slice(&(stream_id & 0x7fff_ffff).to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn goaway_payload(last_stream_id: u32, code: u32) -> [u8; 8] {
        let mut buf = [0u8; 8];
        buf[..4].copy_from_slice(&(last_stream_id & 0x7fff_ffff).to_be_bytes());
        buf[4..8].copy_from_slice(&code.to_be_bytes());
        buf
    }

    async fn serve_h2_conn(
        mut tls: tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
        behavior: H2Behavior,
        conn_index: usize,
        requests: Arc<AtomicUsize>,
    ) {
        let mut preface = [0u8; 24];
        if tls.read_exact(&mut preface).await.is_err() {
            return;
        }
        // Server SETTINGS (empty).
        let _ = tls.write_all(&h2_frame(4, 0, 0, &[])).await;
        let _ = tls.flush().await;
        let mut hdr = [0u8; 9];
        while tls.read_exact(&mut hdr).await.is_ok() {
            let len = ((hdr[0] as usize) << 16) | ((hdr[1] as usize) << 8) | (hdr[2] as usize);
            let kind = hdr[3];
            let flags = hdr[4];
            let stream_id = u32::from_be_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]) & 0x7fff_ffff;
            let mut payload = vec![0u8; len];
            if len > 0 && tls.read_exact(&mut payload).await.is_err() {
                return;
            }
            if kind == 4 && (flags & 1) == 0 {
                let _ = tls.write_all(&h2_frame(4, 1, 0, &[])).await;
                let _ = tls.flush().await;
                continue;
            }
            if kind != 1 {
                continue;
            }
            let seen = requests.fetch_add(1, Ordering::SeqCst);
            match (behavior, conn_index, seen) {
                (H2Behavior::GoAwayAbove, 0, _) => {
                    let _ = tls
                        .write_all(&h2_frame(7, 0, 0, &goaway_payload(0, 0)))
                        .await;
                    let _ = tls.flush().await;
                    let mut drain = [0u8; 64];
                    let _ = tls.read(&mut drain).await;
                    return;
                }
                (H2Behavior::GoAwayEqual, _, _) => {
                    let _ = tls
                        .write_all(&h2_frame(7, 0, 0, &goaway_payload(stream_id, 0)))
                        .await;
                    let _ = tls.flush().await;
                    return;
                }
                (H2Behavior::GoAwayBelow, _, _) => {
                    let _ = tls
                        .write_all(&h2_frame(7, 0, 0, &goaway_payload(stream_id + 2, 0)))
                        .await;
                    let _ = tls.flush().await;
                    return;
                }
                (H2Behavior::GoAwayError, _, _) => {
                    let _ = tls
                        .write_all(&h2_frame(7, 0, 0, &goaway_payload(0, 2)))
                        .await;
                    let _ = tls.flush().await;
                    return;
                }
                (H2Behavior::GoAwayRefusedStream, _, _) => {
                    let _ = tls
                        .write_all(&h2_frame(7, 0, 0, &goaway_payload(0, 7)))
                        .await;
                    let _ = tls.flush().await;
                    return;
                }
                (H2Behavior::ReusedH2Status408, _, 1) => {
                    // Literal `:status: 408` without indexing.
                    let _ = tls
                        .write_all(&h2_frame(
                            1,
                            0x05,
                            stream_id,
                            &[0x08, 0x03, b'4', b'0', b'8'],
                        ))
                        .await;
                    let _ = tls.flush().await;
                }
                (H2Behavior::Status421Then200, 0, _) => {
                    let _ = tls
                        .write_all(&h2_frame(
                            1,
                            0x05,
                            stream_id,
                            &[0x08, 0x03, b'4', b'2', b'1'],
                        ))
                        .await;
                    let _ = tls.flush().await;
                }
                _ => {
                    // Indexed `:status: 200` (`0x88`) with END_STREAM | END_HEADERS.
                    let _ = tls.write_all(&h2_frame(1, 0x05, stream_id, &[0x88])).await;
                    let _ = tls.flush().await;
                }
            }
        }
    }

    async fn start_h2_server(
        behavior: H2Behavior,
    ) -> (SocketAddr, Vec<u8>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let (acceptor, pem) = self_signed_tls();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let connections = Arc::new(AtomicUsize::new(0));
        let reqs = Arc::clone(&requests);
        let conns = Arc::clone(&connections);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let idx = conns.fetch_add(1, Ordering::SeqCst);
                let acceptor = acceptor.clone();
                let reqs = Arc::clone(&reqs);
                tokio::spawn(async move {
                    if let Ok(tls) = acceptor.accept(stream).await {
                        serve_h2_conn(tls, behavior, idx, reqs).await;
                    }
                });
            }
        });
        (addr, pem, requests, connections)
    }

    fn loopback_transport(
        stack: Stack,
        host: &str,
        pem: Option<&[u8]>,
        log: Option<RequestLog>,
    ) -> Box<dyn Transport> {
        let trust = match pem {
            Some(pem) => Trust::default_roots()
                .with_trusted_cas(host, read_certificates(pem).unwrap())
                .unwrap(),
            None => Trust::default_roots(),
        };
        let cfg = TransportConfig {
            trust,
            exceptions: CertificateExceptions::default(),
            client_certificates: None,
            proxy: None,
            resolve: HostMapping::new([(host.to_owned(), vec!["127.0.0.1".parse().unwrap()])]),
            egress: Policy::new(&["*"], &[] as &[&str])
                .unwrap()
                .with_private_ranges(&[host])
                .unwrap(),
            clock: Clock::system(),
            resolver: ResolverSource::system(),
            local: None,
            delays: goodfetch_engine::happy_eyeballs::Delays::default(),
        };
        match stack {
            Stack::Reqwest => {
                let mut t = Reqwest::new(cfg).unwrap();
                if let Some(log) = log {
                    t = t.with_resend_trace(log);
                }
                Box::new(t)
            }
            Stack::Wreq => {
                let mut t = Wreq::new(cfg, HttpProfile::default()).unwrap();
                if let Some(log) = log {
                    t = t.with_resend_trace(log);
                }
                Box::new(t)
            }
        }
    }

    #[rstest]
    #[case::goaway_above_resends_post(H2Behavior::GoAwayAbove, true, 2, Some("goaway_unprocessed"))]
    #[case::goaway_equal_never_resends(H2Behavior::GoAwayEqual, false, 1, None)]
    #[case::goaway_below_never_resends(H2Behavior::GoAwayBelow, false, 1, None)]
    #[case::goaway_error_never_resends(H2Behavior::GoAwayError, false, 1, None)]
    #[case::goaway_refused_error_never_resends(H2Behavior::GoAwayRefusedStream, false, 1, None)]
    #[case::status_421_resends_on_dedicated_conn(
        H2Behavior::Status421Then200,
        true,
        2,
        Some("misdirected_request_421")
    )]
    fn h2_goaway_and_421_positive_evidence_on_both_stacks(
        #[case] behavior: H2Behavior,
        #[case] expect_ok: bool,
        #[case] expected_requests: usize,
        #[case] expected_reason: Option<&str>,
        #[values(Stack::Reqwest, Stack::Wreq)] stack: Stack,
    ) {
        let env = TestEnv::new();
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let trace = RunTrace::new(
            Arc::clone(&owner),
            env.folder(),
            Masks::new().for_run(Redaction::On),
            CountedWork::default(),
            false,
        );
        let log = RequestLog::new(&trace);
        let rt = running_clock_runtime();
        let (result, seen_reqs, seen_conns) = rt.block_on(async {
            let (addr, pem, reqs, conns) = start_h2_server(behavior).await;
            let transport = loopback_transport(stack, H2_HOST, Some(&pem), Some(log));
            let mut hop =
                Hop::get(Url::parse(&format!("https://{H2_HOST}:{}/x", addr.port())).unwrap());
            hop.method = http::Method::POST;
            hop.body = Some(bytes::Bytes::from_static(b"a=1"));
            hop.read = false;
            let result = fetch(transport.as_ref(), &hop, &deadlines(), &Clock::system()).await;
            owner.stop().await;
            (
                result,
                reqs.load(Ordering::SeqCst),
                conns.load(Ordering::SeqCst),
            )
        });

        assert_eq!(result.is_ok(), expect_ok, "{result:?}");
        assert_eq!(seen_reqs, expected_requests);
        if expect_ok {
            assert_eq!(result.unwrap().status, 200);
            assert_eq!(seen_conns, 2);
            let lines: Vec<serde_json::Value> =
                std::fs::read_to_string(env.folder().join(RUN_TRACE_REQUESTS))
                    .unwrap()
                    .lines()
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect();
            assert_eq!(lines.len(), 1);
            assert_eq!(lines[0]["event"], TRANSPORT_RESEND);
            assert_eq!(lines[0]["data"]["reason"], expected_reason.unwrap());
        } else {
            assert!(!env.folder().join(RUN_TRACE_REQUESTS).exists());
        }
    }

    #[rstest]
    fn http2_408_on_reused_connection_is_never_resent(
        #[values(Stack::Reqwest, Stack::Wreq)] stack: Stack,
    ) {
        let rt = running_clock_runtime();
        let (second_status, seen_reqs, seen_conns) = rt.block_on(async {
            let (addr, pem, reqs, conns) = start_h2_server(H2Behavior::ReusedH2Status408).await;
            let transport = loopback_transport(stack, H2_HOST, Some(&pem), None);
            let url = Url::parse(&format!("https://{H2_HOST}:{}/h2", addr.port())).unwrap();
            let first = fetch(
                transport.as_ref(),
                &Hop::get(url.clone()),
                &deadlines(),
                &Clock::system(),
            )
            .await
            .unwrap();
            assert_eq!(first.status, 200);
            let second = fetch(
                transport.as_ref(),
                &Hop::get(url),
                &deadlines(),
                &Clock::system(),
            )
            .await
            .unwrap();
            (
                second.status,
                reqs.load(Ordering::SeqCst),
                conns.load(Ordering::SeqCst),
            )
        });

        assert_eq!(second_status, 408);
        assert_eq!(seen_reqs, 2, "HTTP/2 408 must never be resent");
        assert_eq!(seen_conns, 1);
    }

    #[rstest]
    fn fresh_http1_408_is_never_resent(#[values(Stack::Reqwest, Stack::Wreq)] stack: Stack) {
        let rt = running_clock_runtime();
        let (status, seen_reqs) = rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let reqs = Arc::new(AtomicUsize::new(0));
            let count = Arc::clone(&reqs);
            tokio::spawn(async move {
                while let Ok((mut sock, _)) = listener.accept().await {
                    let count = Arc::clone(&count);
                    tokio::spawn(async move {
                        let mut buf = [0u8; 1024];
                        if sock.read(&mut buf).await.unwrap_or(0) > 0 {
                            count.fetch_add(1, Ordering::SeqCst);
                            let _ = sock
                                .write_all(
                                    b"HTTP/1.1 408 Request Timeout\r\nContent-Length: 0\r\n\r\n",
                                )
                                .await;
                        }
                    });
                }
            });
            let transport = loopback_transport(stack, "h1-fresh.test", None, None);
            let hop =
                Hop::get(Url::parse(&format!("http://h1-fresh.test:{}/x", addr.port())).unwrap());
            let fetched = fetch(transport.as_ref(), &hop, &deadlines(), &Clock::system())
                .await
                .unwrap();
            (fetched.status, reqs.load(Ordering::SeqCst))
        });

        assert_eq!(status, 408);
        assert_eq!(seen_reqs, 1, "fresh HTTP/1.1 408 must never be resent");
    }
}
