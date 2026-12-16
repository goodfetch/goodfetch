//! The transport conformance gate (pitfall H13's acceptance test; spec
//! #579): reqwest and `wreq`, each under the fetch driver, against the
//! Proving ground's
//! content-coding pages decodes every coding as Chrome does and fails
//! where Chrome fails, follows no redirect itself and stops at the
//! engine's timeouts. Malformed heads are refused and a folded one kept,
//! as the `headers` family asks. Browser-fetch, which sends from a
//! Session's browser context, runs the gate on Foxhound's executable
//! (`goodfetch-foxhound`'s `tests/it/browser_fetch.rs`).
#![expect(
    clippy::disallowed_types,
    reason = "loopback test servers inside integration tests"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "loopback test servers spawn accept loops inside integration tests"
)]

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

use crate::{Stack, running_clock_runtime, transport};

/// Any seed: the families below are served on every one.
const SEED: u64 = 759;

/// `timeout.first_byte` and `timeout.navigation` at `first_byte` and 30 s.
fn deadlines(first_byte: u64) -> FetchBounds {
    FetchBounds {
        first_byte: Deadline::given(&TIMEOUT_FIRST_BYTE, first_byte, SettingsLayer::Run),
        navigation: Deadline::given(&TIMEOUT_NAVIGATION, 30_000, SettingsLayer::Run),
        limits: Limits::default(),
    }
}

/// Fetches `path` on `host` over plain HTTP at the Proving ground, through
/// `transport`, under `deadlines`.
fn fetched(
    proving_ground: &ProvingGround,
    transport: &dyn Transport,
    host: &str,
    path: &str,
    deadlines: &FetchBounds,
) -> Result<Fetched, CallError> {
    let hop = Hop::get(Url::parse(&proving_ground.url(host, path)).unwrap());
    running_clock_runtime()
        .block_on(fetch(transport, &hop, deadlines, &Clock::system()))
        .map_err(FetchFailure::into_error)
}

/// The error's code and its details' network error.
fn code_and_network_error(error: &CallError) -> (String, Option<String>) {
    (
        error.code().to_owned(),
        error
            .details()
            .and_then(|details| details.get("error"))
            .and_then(Value::as_str)
            .map(str::to_owned),
    )
}

/// The page requests the Proving ground received for `host`.
fn requests_to(proving_ground: &ProvingGround, host: &str) -> Vec<Value> {
    proving_ground
        .received_requests()
        .unwrap()
        .every()
        .filter(|request| request.host.starts_with(host))
        .map(|request| serde_json::to_value(request).unwrap())
        .collect()
}

/// The page's text when the fetch decoded it.
#[expect(
    clippy::unnecessary_wraps,
    reason = "the case table reads `decoded` beside `refused`, both an `Answer`"
)]
fn decoded(text: &str) -> Answer<String> {
    Ok(text.to_owned())
}

/// `navigation_failed` with `network_error`, as Chrome fails.
fn refused<T>(network_error: &str) -> Answer<T> {
    Err((
        "navigation_failed".to_owned(),
        Some(network_error.to_owned()),
    ))
}

/// What a fetch answered: its page's part under test, or its Error code and
/// network error.
type Answer<T> = Result<T, (String, Option<String>)>;

/// The text of a `content-coding` page's `<p class="text">`.
fn page_text(page: &Fetched) -> String {
    let body = String::from_utf8(page.body.to_vec()).unwrap();
    body.split("<p class=\"text\">")
        .nth(1)
        .and_then(|rest| rest.split("</p>").next())
        .unwrap_or(&body)
        .to_owned()
}

/// Each `content-coding` page by its ordinal, with what Chrome makes of it.
///
/// Covers: `story:5-128`, `story:5-122`
#[rstest]
#[case::plain_labelled_gzip(1, refused("net::ERR_CONTENT_DECODING_FAILED"))]
#[case::invalid_gzip_header(2, refused("net::ERR_CONTENT_DECODING_FAILED"))]
#[case::gzip_then_brotli(3, decoded("Content coding page 3, decoded once and as labelled."))]
#[case::raw_deflate(4, decoded("Content coding page 4, decoded once and as labelled."))]
#[case::unknown(5, decoded("Content coding page 5, decoded once and as labelled."))]
#[case::gzip_twice(6, refused("net::ERR_CONTENT_DECODING_FAILED"))]
#[case::zstd_twice(7, refused("net::ERR_CONTENT_DECODING_FAILED"))]
#[case::gzip(8, decoded("Content coding page 8, decoded once and as labelled."))]
#[case::zlib_deflate(9, decoded("Content coding page 9, decoded once and as labelled."))]
#[case::brotli(10, decoded("Content coding page 10, decoded once and as labelled."))]
#[case::zstd(11, decoded("Content coding page 11, decoded once and as labelled."))]
fn decodes_every_coding_as_chrome_decodes_it_and_fails_where_chrome_fails(
    #[case] ordinal: u64,
    #[case] expected: Answer<String>,
    #[values(Stack::Reqwest, Stack::Wreq)] stack: Stack,
) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let transport = transport(stack, &proving_ground, None);

    let answer = fetched(
        &proving_ground,
        transport.as_ref(),
        &format!("{ordinal}.content-coding.test"),
        "/page",
        &deadlines(30_000),
    );

    assert_eq!(
        answer
            .as_ref()
            .map(page_text)
            .map_err(code_and_network_error),
        expected
    );
}

/// Covers: `story:5-128`, `story:5-122`
#[rstest]
#[case::reqwest(Stack::Reqwest)]
#[case::wreq(Stack::Wreq)]
fn asks_for_every_coding_chrome_asks_for(#[case] stack: Stack) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let transport = transport(stack, &proving_ground, None);

    fetched(
        &proving_ground,
        transport.as_ref(),
        "8.content-coding.test",
        "/page",
        &deadlines(30_000),
    )
    .unwrap();

    let requests = requests_to(&proving_ground, "8.content-coding.test");
    let accept_encoding = requests[0]["headers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|header| {
            header[0]
                .as_str()
                .is_some_and(|name| name.eq_ignore_ascii_case("accept-encoding"))
        })
        .map(|header| header[1].clone());
    assert_eq!(
        accept_encoding,
        Some(Value::from("gzip, deflate, br, zstd")),
        "{requests:?}"
    );
}

/// Covers: `story:5-128`, `story:5-122`
#[rstest]
#[case::reqwest(Stack::Reqwest)]
#[case::wreq(Stack::Wreq)]
fn follows_no_redirect_itself(#[case] stack: Stack) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let transport = transport(stack, &proving_ground, None);

    let page = fetched(
        &proving_ground,
        transport.as_ref(),
        "fetch-edge.test",
        "/redirect/301",
        &deadlines(30_000),
    )
    .unwrap();

    assert_eq!(page.status, 301);
    assert!(
        page.headers.iter().any(|(name, _)| name == "location"),
        "{:?}",
        page.headers
    );
    assert_eq!(requests_to(&proving_ground, "fetch-edge.test").len(), 1);
}

/// Covers: `story:5-128`, `story:5-122`, `setting:timeout.first_byte`
#[rstest]
#[case::reqwest(Stack::Reqwest)]
#[case::wreq(Stack::Wreq)]
fn stops_at_the_engine_s_first_byte_timeout(#[case] stack: Stack) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let transport = transport(stack, &proving_ground, None);

    // The sixth incident's second page answers after 8 s.
    let error = fetched(
        &proving_ground,
        transport.as_ref(),
        "6.incidents.test",
        "/catalog/2",
        &deadlines(1_000),
    )
    .unwrap_err();

    assert_eq!(error.code(), "deadline_exceeded");
    assert_eq!(
        error.details().unwrap()["limit"]["key"],
        "timeout.first_byte"
    );
}

/// Covers: `story:5-128`, `story:5-122`
#[rstest]
#[case::a_nul("/nul", refused("net::ERR_INVALID_HTTP_RESPONSE"))]
#[case::a_bare_cr("/bare-cr", refused("net::ERR_INVALID_HTTP_RESPONSE"))]
#[case::no_colon("/no-colon", refused("net::ERR_INVALID_HTTP_RESPONSE"))]
#[case::a_folded_header("/folded", Ok(200))]
fn refuses_a_malformed_head_and_keeps_a_folded_one(
    #[case] path: &str,
    #[case] expected: Answer<u16>,
    #[values(Stack::Reqwest, Stack::Wreq)] stack: Stack,
) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let transport = transport(stack, &proving_ground, None);

    let answer = fetched(
        &proving_ground,
        transport.as_ref(),
        "headers.test",
        path,
        &deadlines(30_000),
    );

    assert_eq!(
        answer
            .as_ref()
            .map(|page| page.status)
            .map_err(code_and_network_error),
        expected
    );
}

/// Both HTTP transports distinguish zstd window > 8 MiB, 10 vs 11 valid gzip
/// layers, valid mixed-coding passthrough, and a cut gzip stream with zero
/// transport resend on coding failures (ADR 0119, #4913).
#[rstest]
#[case::reqwest(Stack::Reqwest)]
#[case::wreq(Stack::Wreq)]
fn distinguishes_coding_failure_ten_layer_bound_mixed_codings_and_cut_over_http(
    #[case] stack: Stack,
) {
    use std::io::Write as _;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use flate2::Compression;
    use flate2::write::GzEncoder;
    use goodfetch_engine::dns::{HostMapping, ResolverSource};
    use goodfetch_engine::egress::Policy;
    use goodfetch_engine::tls::{CertificateExceptions, Trust};
    use goodfetch_fetch_tier::TransportConfig;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    fn gzip_layers(bytes: &[u8], layers: usize) -> Vec<u8> {
        let mut current = bytes.to_vec();
        for _ in 0..layers {
            let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(&current).unwrap();
            current = encoder.finish().unwrap();
        }
        current
    }

    fn zstd_window_16_mib() -> Vec<u8> {
        let text: Vec<u8> = (0_u32..64 * 1024)
            .map(|i| u8::try_from(i.wrapping_mul(2_654_435_761) >> 24).unwrap())
            .collect();
        let mut encoder = zstd::stream::Encoder::new(Vec::new(), 1).unwrap();
        encoder.window_log(24).unwrap();
        encoder.include_contentsize(false).unwrap();
        encoder.write_all(&text).unwrap();
        encoder.finish().unwrap()
    }

    let runtime = running_clock_runtime();
    let (addr, hits, server) = runtime.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let server_hits = Arc::clone(&hits);
        let zstd_16 = zstd_window_16_mib();
        let gzip_10 = gzip_layers(b"ok-10-layers", 10);
        let gzip_11 = gzip_layers(b"no-11-layers", 11);
        let mut gzip_cut = gzip_layers(&[b'x'; 4096], 1);
        gzip_cut.truncate(gzip_cut.len() / 2);

        let server = tokio::spawn(async move {
            for _ in 0..5 {
                let (mut stream, _) = listener.accept().await.unwrap();
                server_hits.fetch_add(1, Ordering::SeqCst);
                let mut req = [0_u8; 2048];
                let n = stream.read(&mut req).await.unwrap();
                let first_line = std::str::from_utf8(&req[..n])
                    .unwrap()
                    .lines()
                    .next()
                    .unwrap_or("");
                let (encoding, body): (&str, &[u8]) = if first_line.contains("/zstd16") {
                    ("zstd", &zstd_16)
                } else if first_line.contains("/gzip10") {
                    (
                        "gzip, gzip, gzip, gzip, gzip, gzip, gzip, gzip, gzip, gzip",
                        &gzip_10,
                    )
                } else if first_line.contains("/gzip11") {
                    (
                        "gzip, gzip, gzip, gzip, gzip, gzip, gzip, gzip, gzip, gzip, gzip",
                        &gzip_11,
                    )
                } else if first_line.contains("/mixed") {
                    ("gzip, utf-8", b"raw-mixed-body")
                } else {
                    ("gzip", &gzip_cut)
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Encoding: {encoding}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(body).await;
                let _ = stream.shutdown().await;
            }
        });
        (addr, hits, server)
    });

    let config = TransportConfig {
        trust: Trust::default_roots(),
        exceptions: CertificateExceptions::default(),
        client_certificates: None,
        proxy: None,
        egress: Policy::new(&["*"], &[] as &[&str])
            .unwrap()
            .with_private_ranges(&["coding.test"])
            .unwrap(),
        resolve: HostMapping::new(vec![("coding.test".to_owned(), vec![addr.ip()])]),
        clock: Clock::system(),
        resolver: ResolverSource::system(),
        local: None,
        delays: goodfetch_engine::happy_eyeballs::Delays::default(),
    };
    let transport = crate::built(stack, config);
    let bounds = FetchBounds {
        first_byte: Deadline::given(&TIMEOUT_FIRST_BYTE, 30_000, SettingsLayer::Run),
        navigation: Deadline::given(&TIMEOUT_NAVIGATION, 30_000, SettingsLayer::Run),
        limits: Limits {
            max_body_size: 16 * 1024 * 1024,
            max_decompression_ratio: 1_000_000,
            ..Limits::default()
        },
    };
    let call = |path: &str| {
        let hop =
            Hop::get(Url::parse(&format!("http://coding.test:{}{path}", addr.port())).unwrap());
        runtime
            .block_on(fetch(transport.as_ref(), &hop, &bounds, &Clock::system()))
            .map_err(FetchFailure::into_error)
    };

    assert_eq!(
        call("/zstd16").map_err(|e| code_and_network_error(&e)),
        Err((
            "navigation_failed".to_owned(),
            Some("net::ERR_ZSTD_WINDOW_SIZE_TOO_BIG".to_owned())
        ))
    );
    assert_eq!(call("/gzip10").unwrap().body.as_ref(), b"ok-10-layers");
    assert_eq!(
        call("/gzip11").map_err(|e| code_and_network_error(&e)),
        Err((
            "navigation_failed".to_owned(),
            Some("net::ERR_CONTENT_DECODING_FAILED".to_owned())
        ))
    );
    assert_eq!(call("/mixed").unwrap().body.as_ref(), b"raw-mixed-body");
    assert_eq!(call("/cut").unwrap_err().code(), "response_truncated");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        5,
        "each case must send exactly once with zero transport resends"
    );
    runtime.block_on(server).unwrap();
}

/// Both HTTP transports wrapped in a cookie jar and redirect-following driver
/// (`chain::follow`) reject bare CR (including cookie-injection and
/// redirect-injection variants), NUL, and missing-colon heads with
/// `navigation_failed` (`net::ERR_INVALID_HTTP_RESPONSE`), leave zero injected
/// cookies or redirect visits on subsequent requests, accept lone-LF, folded,
/// and control responses, and prove non-vacuously that valid `Set-Cookie` and
/// `302 Location` responses ARE stored/followed (ADRs 0067 and 0118, #4911).
#[rstest]
#[case::reqwest(Stack::Reqwest)]
#[case::wreq(Stack::Wreq)]
fn bare_cr_refusal_prevents_cookie_and_redirect_side_effects_while_keeping_lone_lf_and_folded(
    #[case] stack: Stack,
) {
    use std::collections::BTreeSet;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, SystemTime};

    use goodfetch_counted_work::CountedWork;
    use goodfetch_engine::dns::{HostMapping, ResolverSource};
    use goodfetch_engine::egress::Policy;
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_engine::tls::{CertificateExceptions, Trust};
    use goodfetch_fetch_tier::{
        FollowRuntime, Following, Gating, Headers, HopGate, Permit, Reuse, Sending, Sent, Stop,
        Transport, TransportConfig, follow,
    };
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    /// Real cookie-jar Transport wrapper exercising `Set-Cookie` capture and
    /// `Cookie` replay across requests (non-vacuous: verified by `/valid-cookie`).
    struct JarWrapped {
        inner: Box<dyn Transport>,
        cookies: std::sync::Mutex<Vec<String>>,
    }

    impl Transport for JarWrapped {
        fn send<'a>(&'a self, hop: &'a Hop, reuse: Reuse) -> Sending<'a, Sent> {
            Box::pin(async move {
                let sent = self.inner.send(hop, reuse).await?;
                for raw in sent.headers.all("set-cookie") {
                    if let Some(pair) = raw.split(';').next() {
                        let pair = pair.trim();
                        if !pair.is_empty() {
                            self.cookies.lock().unwrap().push(pair.to_owned());
                        }
                    }
                }
                Ok(sent)
            })
        }

        fn presents(&self, url: &Url) -> Headers {
            let mut headers = self.inner.presents(url);
            let stored = self.cookies.lock().unwrap();
            if !stored.is_empty() {
                headers.push("cookie", stored.join("; "));
            }
            headers
        }
    }

    struct PassGate;
    impl HopGate for PassGate {
        fn admit<'a>(&'a self, _hop: &'a Hop) -> Gating<'a, Result<Permit, Stop>> {
            Box::pin(async { Ok(Permit::new(|| {})) })
        }
        fn wait_until<'a>(&'a self, _hop: &'a Hop, _until: SystemTime) -> Gating<'a, ()> {
            Box::pin(async {})
        }
        fn unparsable_retry_after<'a>(
            &'a self,
            _hop: &'a Hop,
            _status: u16,
            _value: &'a str,
        ) -> Gating<'a, ()> {
            Box::pin(async {})
        }
        fn sending<'a>(&'a self, _hop: &'a Hop, _lead: bool) -> Gating<'a, Result<(), Stop>> {
            Box::pin(async { Ok(()) })
        }
        fn answered<'a>(&'a self, _hop: &'a Hop, _latency: Duration) -> Gating<'a, ()> {
            Box::pin(async {})
        }
        fn reached<'a>(&'a self, _hop: &'a Hop) -> Gating<'a, Result<(), Stop>> {
            Box::pin(async { Ok(()) })
        }
    }

    let runtime = running_clock_runtime();
    let (addr, redirect_hits, seen_cookies, server) = runtime.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let redirect_hits = Arc::new(AtomicUsize::new(0));
        let seen_cookies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let server_redirects = Arc::clone(&redirect_hits);
        let server_cookies = Arc::clone(&seen_cookies);

        let server = tokio::spawn(async move {
            for _ in 0..12 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut req = [0_u8; 4096];
                let n = stream.read(&mut req).await.unwrap();
                let raw_req = String::from_utf8_lossy(&req[..n]);
                let path = raw_req
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/");
                if path == "/redirected" {
                    server_redirects.fetch_add(1, Ordering::SeqCst);
                }
                if path == "/control" {
                    for line in raw_req.lines() {
                        if line.to_ascii_lowercase().starts_with("cookie:") {
                            server_cookies.lock().unwrap().push(line.to_owned());
                        }
                    }
                }
                let response: &[u8] = match path {
                    "/bare-cr-cookie" => b"HTTP/1.1 200 OK\r\nX-Note: one\rSet-Cookie: injected=1; Path=/\r\nContent-Length: 4\r\nConnection: close\r\n\r\nevil",
                    "/bare-cr-redirect" => b"HTTP/1.1 302 Found\r\nX-Note: one\rLocation: /redirected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    "/nul" => b"HTTP/1.1 200 OK\r\nX-Note: one\0two\r\nContent-Length: 4\r\nConnection: close\r\n\r\nevil",
                    "/no-colon" => b"HTTP/1.1 200 OK\r\nX-Note one two\r\nContent-Length: 4\r\nConnection: close\r\n\r\nevil",
                    "/lone-lf" => b"HTTP/1.1 200 OK\nX-Note: one\nContent-Length: 7\nConnection: close\n\nlone-lf",
                    "/folded" => b"HTTP/1.1 200 OK\r\nX-Note: one\r\n two\r\nContent-Length: 6\r\nConnection: close\r\n\r\nfolded",
                    "/control" => b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\ncontrol",
                    "/valid-cookie" => b"HTTP/1.1 200 OK\r\nSet-Cookie: legit=1; Path=/\r\nContent-Length: 5\r\nConnection: close\r\n\r\nlegit",
                    "/valid-redirect" => b"HTTP/1.1 302 Found\r\nLocation: /redirected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    "/redirected" => b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nredirected",
                    _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                };
                let _ = stream.write_all(response).await;
                let _ = stream.shutdown().await;
            }
        });
        (addr, redirect_hits, seen_cookies, server)
    });

    let config = TransportConfig {
        trust: Trust::default_roots(),
        exceptions: CertificateExceptions::default(),
        client_certificates: None,
        proxy: None,
        egress: Policy::new(&["*"], &[] as &[&str])
            .unwrap()
            .with_private_ranges(&["barecr.test"])
            .unwrap(),
        resolve: HostMapping::new(vec![("barecr.test".to_owned(), vec![addr.ip()])]),
        clock: Clock::system(),
        resolver: ResolverSource::system(),
        local: None,
        delays: goodfetch_engine::happy_eyeballs::Delays::default(),
    };
    let transport = JarWrapped {
        inner: crate::built(stack, config),
        cookies: std::sync::Mutex::new(Vec::new()),
    };
    let bounds = FetchBounds {
        first_byte: Deadline::given(&TIMEOUT_FIRST_BYTE, 30_000, SettingsLayer::Run),
        navigation: Deadline::given(&TIMEOUT_NAVIGATION, 30_000, SettingsLayer::Run),
        limits: Limits::default(),
    };
    let following = Following {
        max: 5,
        refresh: false,
        refresh_max_delay: None,
        handled: BTreeSet::new(),
        retry_after_max: None,
        conditional_revisit: false,
    };
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let work = CountedWork::default();
    let clock = Clock::system();
    let call = |path: &str| {
        let url = Url::parse(&format!("http://barecr.test:{}{path}", addr.port())).unwrap();
        let hop = Hop::get(url);
        runtime.block_on(async {
            follow(
                hop,
                &following,
                &PassGate,
                FollowRuntime {
                    clock: &clock,
                    owner: &owner,
                    work: &work,
                },
                |next| {
                    let (transport, bounds, clock) = (&transport, &bounds, &clock);
                    async move { fetch(transport, &next, bounds, clock).await }
                },
            )
            .await
            .map_err(|stop| match stop {
                Stop::Failed(failure) => failure.into_error(),
                other => panic!("unexpected chain stop: {other:?}"),
            })
        })
    };

    for path in ["/bare-cr-cookie", "/bare-cr-redirect", "/nul", "/no-colon"] {
        assert_eq!(
            call(path).map_err(|e| code_and_network_error(&e)),
            Err((
                "navigation_failed".to_owned(),
                Some("net::ERR_INVALID_HTTP_RESPONSE".to_owned())
            )),
            "path {path} must fail with ERR_INVALID_HTTP_RESPONSE"
        );
    }

    // Subsequent control request must carry zero injected cookies and zero
    // redirects, while lone-LF and folded responses succeed cleanly.
    assert_eq!(call("/control").unwrap().body.as_ref(), b"control");
    assert_eq!(call("/lone-lf").unwrap().body.as_ref(), b"lone-lf");
    assert_eq!(call("/folded").unwrap().body.as_ref(), b"folded");
    assert_eq!(call("/control").unwrap().body.as_ref(), b"control");
    assert_eq!(
        redirect_hits.load(Ordering::SeqCst),
        0,
        "bare-CR redirect must never be followed"
    );
    assert!(
        seen_cookies.lock().unwrap().is_empty(),
        "no injected cookie may appear on subsequent requests: {:?}",
        seen_cookies.lock().unwrap()
    );

    // Non-vacuous positive controls: valid Set-Cookie IS stored and sent on
    // `/control`, and valid 302 Location IS followed to `/redirected`.
    assert_eq!(call("/valid-cookie").unwrap().body.as_ref(), b"legit");
    assert_eq!(call("/control").unwrap().body.as_ref(), b"control");
    let after_valid_cookie = seen_cookies.lock().unwrap().clone();
    assert!(
        after_valid_cookie
            .iter()
            .any(|line| line.contains("legit=1") && !line.contains("injected=1")),
        "positive control proves cookie jar is active while injected cookie stayed absent: {after_valid_cookie:?}"
    );
    assert_eq!(
        call("/valid-redirect").unwrap().body.as_ref(),
        b"redirected"
    );
    assert_eq!(
        redirect_hits.load(Ordering::SeqCst),
        1,
        "positive control proves redirect driver follows valid 302 Location"
    );
    runtime.block_on(owner.stop());
    runtime.block_on(server).unwrap();
}
