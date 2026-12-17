//! Covers: story:5-128

use std::net::Ipv4Addr;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::dns::{HostMapping, ResolverConfiguration, Route};
use goodfetch_engine::egress::Policy;
use goodfetch_engine::tls::{CertificateExceptions, Trust};
use url::Url;

use super::{
    HTTP1_ORIGINS, Http1Origins, LocalSource, OriginPoolState, Resolver, TransportConfig, classify,
    is_keep_alive_http1,
};
use crate::driver::TransportFailure;
use crate::headers::Headers;

/// A failure no library named.
#[derive(Debug, thiserror::Error)]
#[error("something else went wrong")]
struct Unknown;

#[test]
fn an_unknown_failure_maps_to_the_generic_case() {
    let failure = classify(&Unknown);

    assert_eq!(failure, TransportFailure::Other);
}

#[test]
fn an_unknown_failure_wrapped_in_an_io_error_maps_to_the_generic_case() {
    let wrapped = std::io::Error::other(Unknown);

    let failure = classify(&wrapped);

    assert_eq!(failure, TransportFailure::Other);
}

/// Drives an in-memory HTTP/2 handshake over `tokio::io::duplex` where the
/// remote server responds to the client's first stream with either a
/// per-stream `RST_STREAM(reason)` or a connection-level `GOAWAY(reason)`
/// whose `last_stream_id` includes the request stream.
#[expect(
    clippy::disallowed_methods,
    reason = "in-memory h2 duplex peer task in unit test"
)]
fn remote_h2_error(reason: h2::Reason, go_away: bool) -> h2::Error {
    goodfetch_test_support::runtime().block_on(async {
        let (client_io, server_io) = tokio::io::duplex(4096);
        let server = tokio::spawn(async move {
            let mut conn = h2::server::handshake(server_io).await.unwrap();
            if let Some(Ok((_req, mut respond))) = conn.accept().await {
                if go_away {
                    conn.abrupt_shutdown(reason);
                } else {
                    respond.send_reset(reason);
                }
            }
            while let Some(Ok(_)) = conn.accept().await {}
        });
        let (mut send_request, conn) = h2::client::handshake(client_io).await.unwrap();
        let conn_task = tokio::spawn(async move {
            let _ = conn.await;
        });
        let request = http::Request::builder()
            .uri("https://site.test/")
            .body(())
            .unwrap();
        let (response, _) = send_request.send_request(request, true).unwrap();
        let error = response
            .await
            .expect_err("peer reset/goaway must fail the stream");
        drop(send_request);
        let _ = server.await;
        let _ = conn_task.await;
        error
    })
}

/// Covers: story:5-127
#[test]
fn a_refused_http2_stream_is_the_unprocessed_refusal() {
    // Only a remote per-stream RST_STREAM(REFUSED_STREAM) qualifies; a local
    // synthetic error or connection-level GOAWAY fails closed to `Other`.
    let remote = remote_h2_error(h2::Reason::REFUSED_STREAM, false);
    assert_eq!(classify(&remote), TransportFailure::RefusedStream);
    assert_eq!(
        classify(&h2::Error::from(h2::Reason::REFUSED_STREAM)),
        TransportFailure::Other
    );
}

/// Covers: story:5-127
#[test]
fn http_1_1_required_wrapped_in_an_io_error_is_its_own_failure() {
    let remote = remote_h2_error(h2::Reason::HTTP_1_1_REQUIRED, false);
    let wrapped = std::io::Error::other(remote);
    assert_eq!(classify(&wrapped), TransportFailure::Http11Required);

    // Connection-level GOAWAY(HTTP_1_1_REQUIRED) with last_stream_id >= stream_id
    // and local synthetic errors must NOT trigger non-idempotent resend.
    let goaway = remote_h2_error(h2::Reason::HTTP_1_1_REQUIRED, true);
    assert_eq!(classify(&goaway), TransportFailure::Other);
    assert_eq!(
        classify(&std::io::Error::other(h2::Error::from(
            h2::Reason::HTTP_1_1_REQUIRED
        ))),
        TransportFailure::Other
    );
}

/// A site's HTTP/2 `ENHANCE_YOUR_CALM`, a reset or a `GOAWAY`, is its own
/// failure, which backs its domain off (ADR 0118).
///
/// Covers: story:5-132
#[test]
fn enhance_your_calm_is_its_own_failure_named_as_chrome_names_it() {
    let failure = classify(&h2::Error::from(h2::Reason::ENHANCE_YOUR_CALM));

    assert_eq!(
        (failure.clone(), failure.network_error()),
        (
            TransportFailure::EnhanceYourCalm,
            "net::ERR_HTTP2_PROTOCOL_ERROR"
        )
    );
}

/// Covers: story:5-127
#[test]
fn another_http2_error_is_the_generic_case() {
    let failure = classify(&h2::Error::from(h2::Reason::INTERNAL_ERROR));

    assert_eq!(failure, TransportFailure::Other);
}

/// The origins kept on HTTP/1.1 are bounded: past [`HTTP1_ORIGINS`], the
/// one that answered `HTTP_1_1_REQUIRED` longest ago is forgotten first.
///
/// Covers: story:5-127
#[test]
fn the_origins_kept_on_http_1_1_forget_the_oldest_past_their_bound() {
    let origins = Http1Origins::default();
    let origin = |index: usize| Url::parse(&format!("https://site{index}.test/")).unwrap();
    for index in 0..=HTTP1_ORIGINS {
        origins.insert(&origin(index));
    }
    origins.insert(&origin(HTTP1_ORIGINS));

    assert_eq!(
        (
            origins.contains(&origin(0)),
            origins.contains(&origin(1)),
            origins.contains(&origin(HTTP1_ORIGINS)),
        ),
        (false, true, true)
    );
}

/// The configuration of a transport of a Session holding `local`.
fn holding(local: Option<LocalSource>) -> TransportConfig {
    TransportConfig {
        trust: Trust::default_roots(),
        exceptions: CertificateExceptions::default(),
        client_certificates: None,
        proxy: None,
        resolve: HostMapping::default(),
        egress: Policy::new(&["*"], &[] as &[&str]).unwrap(),
        clock: Clock::system(),
        resolver: ResolverConfiguration::name_servers([]).into(),
        local,
        delays: goodfetch_engine::happy_eyeballs::Delays::default(),
    }
}

/// ADR 0044: a Session holding a local address resolves through the
/// engine's own resolver, from that address, on every OS: its lookups take
/// the local-address route, which asks the engine's resolver wherever the
/// direct route would ask the system's (macOS and Windows; finding 565-2).
/// A Session holding none takes the direct route.
#[rstest::rstest]
#[case::a_local_address(Some(LocalSource {
    ipv4: Some(Ipv4Addr::new(127, 0, 0, 3)),
    ..LocalSource::default()
}), Route::LocalAddress)]
#[case::none(None, Route::Direct)]
fn a_sessions_lookups_take_the_engines_resolver_when_it_holds_a_local_address(
    #[case] local: Option<LocalSource>,
    #[case] route: Route,
) {
    let resolver = Resolver::new(&holding(local)).unwrap();

    assert_eq!(resolver.route, route);
}

use std::sync::Arc;

#[test]
fn origin_pool_state_proves_idle_reuse_and_fails_closed_when_uncertain() {
    let pool = OriginPoolState::default();
    let origin: Arc<str> = Arc::from("http://site.test");
    let uri: http::Uri = "http://site.test:80/".parse().unwrap();

    // Fresh origin with no completed idle HTTP/1.1 connection fails closed.
    let fresh = pool.checkout(Arc::clone(&origin)).finish_head();
    assert!(!fresh.reused_idle);
    assert!(!fresh.zero_response_bytes);

    // Without an observed read counter, `zero_response_bytes` fails closed
    // even when `reused_idle` is true.
    pool.mark_idle(&origin);
    let unobserved = pool.checkout(Arc::clone(&origin)).finish_head();
    assert!(unobserved.reused_idle);
    assert!(!unobserved.zero_response_bytes);

    // Once observed, zero decrypted response bytes proves `ClosedAtReuse`,
    // while even 1 received byte disqualifies `zero_response_bytes`.
    let counter = pool.read_counter_for_uri(&uri);
    pool.mark_idle(&origin);
    let zero_bytes = pool.checkout(Arc::clone(&origin)).finish_head();
    assert!(zero_bytes.reused_idle);
    assert!(zero_bytes.zero_response_bytes);

    pool.mark_idle(&origin);
    let partial_head = pool.checkout(Arc::clone(&origin));
    counter.fetch_add(1, std::sync::atomic::Ordering::Release);
    let partial_outcome = partial_head.finish_head();
    assert!(partial_outcome.reused_idle);
    assert!(!partial_outcome.zero_response_bytes);

    // A connect observed during checkout fails closed even if idle_http1 > 0.
    pool.mark_idle(&origin);
    let checkout = pool.checkout(Arc::clone(&origin));
    pool.note_connect();
    assert!(!checkout.finish_head().reused_idle);

    // Concurrent checkouts on the same origin taint both sides (fail closed).
    pool.mark_idle(&origin);
    pool.mark_idle(&origin);
    let first = pool.checkout(Arc::clone(&origin));
    let second = pool.checkout(Arc::clone(&origin));
    assert!(!first.finish_head().reused_idle);
    assert!(!second.finish_head().reused_idle);

    // Dropped (cancelled) checkout frees `in_flight` cleanly.
    pool.mark_idle(&origin);
    let cancelled = pool.checkout(Arc::clone(&origin));
    drop(cancelled);
    pool.mark_idle(&origin);
    let recovered = pool.checkout(Arc::clone(&origin)).finish_head();
    assert!(recovered.reused_idle);
    assert!(recovered.zero_response_bytes);
}

#[test]
fn keep_alive_http1_requires_http11_framed_or_bodiless_without_close() {
    let framed: Headers = [("content-length", "5")].into_iter().collect();
    let chunked: Headers = [("transfer-encoding", "chunked")].into_iter().collect();
    let closing: Headers = [("content-length", "5"), ("connection", "close")]
        .into_iter()
        .collect();
    let request_close: Headers = [("connection", "close")].into_iter().collect();
    let empty = Headers::new();

    assert!(is_keep_alive_http1(
        &http::Method::GET,
        &empty,
        200,
        http::Version::HTTP_11,
        &framed
    ));
    assert!(is_keep_alive_http1(
        &http::Method::GET,
        &empty,
        200,
        http::Version::HTTP_11,
        &chunked
    ));
    assert!(is_keep_alive_http1(
        &http::Method::HEAD,
        &empty,
        200,
        http::Version::HTTP_11,
        &empty
    ));
    assert!(is_keep_alive_http1(
        &http::Method::GET,
        &empty,
        204,
        http::Version::HTTP_11,
        &empty
    ));
    assert!(!is_keep_alive_http1(
        &http::Method::GET,
        &empty,
        200,
        http::Version::HTTP_2,
        &framed
    ));
    assert!(!is_keep_alive_http1(
        &http::Method::GET,
        &empty,
        200,
        http::Version::HTTP_11,
        &closing
    ));
    // Request `Connection: close` also prevents returning the connection to the idle pool.
    assert!(!is_keep_alive_http1(
        &http::Method::GET,
        &request_close,
        200,
        http::Version::HTTP_11,
        &framed
    ));
    // Close-delimited HTTP/1.1 response never returns to the pool.
    assert!(!is_keep_alive_http1(
        &http::Method::GET,
        &empty,
        200,
        http::Version::HTTP_11,
        &empty
    ));
}

#[test]
fn direct_hyper_uri_preserves_host_port_path_and_query_without_userinfo_or_fragment() {
    use super::hyper_client::build_uri;

    let root = Url::parse("http://pages.test:8080/").unwrap();
    let root_uri = build_uri(&root).unwrap();
    assert_eq!(root_uri.scheme_str(), Some("http"));
    assert_eq!(
        root_uri.authority().map(http::uri::Authority::as_str),
        Some("pages.test:8080")
    );
    assert_eq!(
        root_uri
            .path_and_query()
            .map(http::uri::PathAndQuery::as_str),
        Some("/")
    );

    let complex = Url::parse("https://alice:s%3Aecret@[::1]:8443/a/b?x=1&y=2#frag").unwrap();
    let complex_uri = build_uri(&complex).unwrap();
    assert_eq!(complex_uri.scheme_str(), Some("https"));
    assert_eq!(
        complex_uri.authority().map(http::uri::Authority::as_str),
        Some("[::1]:8443")
    );
    assert_eq!(
        complex_uri
            .path_and_query()
            .map(http::uri::PathAndQuery::as_str),
        Some("/a/b?x=1&y=2")
    );

    let unsupported = Url::parse("ftp://example.com/file").unwrap();
    assert_eq!(build_uri(&unsupported), Err(TransportFailure::Other));
}

#[test]
fn direct_hyper_request_builds_default_accept_userinfo_auth_priority_and_proxy_auth() {
    use super::hyper_client::{basic_auth_header, build_request};
    use crate::driver::Hop;

    let proxy_auth = basic_auth_header("puser", Some("ppass"));

    // Plain HTTP with embedded URL credentials and no Accept header.
    let mut hop = Hop::get(Url::parse("http://u%3A1:p%202@site.test:8080/p?q=1").unwrap());
    hop.headers.push("x-test", "v1");
    let req = build_request(&hop, None, Some(&proxy_auth)).unwrap();
    assert_eq!(req.version(), http::Version::HTTP_11);
    assert_eq!(req.headers().get(http::header::ACCEPT).unwrap(), "*/*");
    assert_eq!(req.headers().get("x-test").unwrap(), "v1");
    assert_eq!(
        req.headers().get(http::header::AUTHORIZATION).unwrap(),
        &basic_auth_header("u:1", Some("p 2"))
    );
    assert!(
        req.headers()
            .get(http::header::AUTHORIZATION)
            .unwrap()
            .is_sensitive()
    );
    assert_eq!(
        req.headers()
            .get(http::header::PROXY_AUTHORIZATION)
            .unwrap(),
        &proxy_auth
    );

    // HTTPS omits Proxy-Authorization (sent on CONNECT instead), preserves custom Accept,
    // and requests HTTP/2 when priority is provided.
    let mut https_hop = Hop::get(Url::parse("https://site.test/doc").unwrap());
    https_hop.headers.push("accept", "text/html");
    let https_req = build_request(&https_hop, Some("u=0, i"), Some(&proxy_auth)).unwrap();
    assert_eq!(https_req.version(), http::Version::HTTP_2);
    assert_eq!(
        https_req.headers().get(http::header::ACCEPT).unwrap(),
        "text/html"
    );
    assert_eq!(https_req.headers().get("priority").unwrap(), "u=0, i");
    assert!(
        https_req
            .headers()
            .get(http::header::PROXY_AUTHORIZATION)
            .is_none()
    );
}

#[test]
fn proxy_endpoint_parses_credentials_and_rejects_bad_schemes() {
    use super::hyper_client::{ProxyEndpoint, basic_auth_header};
    use goodfetch_page::ProxyRoute;
    use secrecy::SecretString;

    let embedded = ProxyEndpoint::parse(&ProxyRoute {
        url: "http://user:pass@127.0.0.1:8888".to_owned(),
        credentials: None,
    })
    .unwrap();
    assert_eq!(embedded.uri().to_string(), "http://127.0.0.1:8888/");
    assert_eq!(
        embedded.basic_auth(),
        Some(&basic_auth_header("user", Some("pass")))
    );
    assert!(embedded.basic_auth().unwrap().is_sensitive());

    // Explicit credentials override embedded URL credentials.
    let explicit = ProxyEndpoint::parse(&ProxyRoute {
        url: "https://old:old@proxy.test:8443".to_owned(),
        credentials: Some(("new".to_owned(), SecretString::from("secret".to_owned()))),
    })
    .unwrap();
    assert_eq!(explicit.uri().to_string(), "https://proxy.test:8443/");
    assert_eq!(
        explicit.basic_auth(),
        Some(&basic_auth_header("new", Some("secret")))
    );

    // Unsupported proxy scheme fails cleanly.
    assert!(
        ProxyEndpoint::parse(&ProxyRoute {
            url: "socks5://127.0.0.1:1080".to_owned(),
            credentials: None,
        })
        .is_err()
    );
}

#[test]
fn observed_stream_counts_decrypted_bytes_read() {
    use super::hyper_client::ObservedStream;
    use crate::sync::StaticAtomicU64;
    use std::sync::atomic::Ordering;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    goodfetch_test_support::runtime().block_on(async {
        let (mut writer, reader) = tokio::io::duplex(64);
        let counter = Arc::new(StaticAtomicU64::new(0));
        let mut observed = ObservedStream::new(reader, Some(Arc::clone(&counter)));

        writer.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
        drop(writer);

        let mut buf = Vec::new();
        let n = observed.read_to_end(&mut buf).await.unwrap();
        assert_eq!(n, 19);
        assert_eq!(counter.load(Ordering::Acquire), 19);
    });
}

#[test]
fn explicit_authorization_header_takes_precedence_over_url_userinfo_without_duplication() {
    use super::hyper_client::build_request;
    use crate::driver::Hop;

    let mut hop = Hop::get(Url::parse("https://alice:secret@site.test/api").unwrap());
    hop.headers.push("authorization", "Bearer explicit-token");

    let req = build_request(&hop, None, None).unwrap();
    let auth_values: Vec<&str> = req
        .headers()
        .get_all(http::header::AUTHORIZATION)
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect();
    assert_eq!(auth_values, vec!["Bearer explicit-token"]);
}

#[test]
fn url_userinfo_percent_decodes_raw_and_non_utf8_bytes_for_basic_auth() {
    use super::hyper_client::{ProxyEndpoint, build_request};
    use crate::driver::Hop;
    use data_encoding::BASE64;
    use goodfetch_page::ProxyRoute;

    let expected_header = |raw: &[u8]| format!("Basic {}", BASE64.encode(raw));

    // Non-UTF-8 percent-encoded password (Latin-1 `pass\xe9`) must be
    // Base64-encoded verbatim rather than silently collapsing to empty.
    let non_utf8_pass = Hop::get(Url::parse("http://alice:pass%E9@site.test/").unwrap());
    let req = build_request(&non_utf8_pass, None, None).unwrap();
    let auth = req.headers().get(http::header::AUTHORIZATION).unwrap();
    assert_eq!(auth, &expected_header(b"alice:pass\xe9"));
    assert!(auth.is_sensitive());

    // Non-UTF-8 username and password both encode their raw octets.
    let non_utf8_both = Hop::get(Url::parse("http://u%FF:p%FE@site.test/").unwrap());
    let req = build_request(&non_utf8_both, None, None).unwrap();
    assert_eq!(
        req.headers().get(http::header::AUTHORIZATION).unwrap(),
        &expected_header(b"u\xff:p\xfe")
    );

    // Same raw-byte decoding applies to proxy URLs with embedded userinfo.
    let proxy = ProxyEndpoint::parse(&ProxyRoute {
        url: "http://alice:pass%E9@proxy.test:8080".to_owned(),
        credentials: None,
    })
    .unwrap();
    assert_eq!(
        proxy.basic_auth().unwrap(),
        &expected_header(b"alice:pass\xe9")
    );
    assert!(proxy.basic_auth().unwrap().is_sensitive());

    // Edge cases: empty password (`user:@host`), omitted password (`user@host`),
    // empty username (`:pass@host`), and special percent-encoded bytes.
    for (url_str, raw) in [
        ("http://alice:@site.test/", b"alice:".as_slice()),
        ("http://alice@site.test/", b"alice:".as_slice()),
        ("http://:secret@site.test/", b":secret".as_slice()),
        ("http://u%3A1:100%25@site.test/", b"u:1:100%".as_slice()),
    ] {
        let hop = Hop::get(Url::parse(url_str).unwrap());
        let req = build_request(&hop, None, None).unwrap();
        assert_eq!(
            req.headers().get(http::header::AUTHORIZATION).unwrap(),
            &expected_header(raw),
            "url={url_str}"
        );
    }
}

#[test]
fn proxy_endpoint_supports_schemeless_host_port_and_rejects_unsupported_schemes() {
    use super::hyper_client::{ProxyEndpoint, basic_auth_header};
    use goodfetch_page::ProxyRoute;

    // Schemeless hostname:port defaults to http:// (matching reqwest::Proxy::all).
    let localhost = ProxyEndpoint::parse(&ProxyRoute {
        url: "localhost:8080".to_owned(),
        credentials: None,
    })
    .unwrap();
    assert_eq!(localhost.uri().to_string(), "http://localhost:8080/");
    assert!(localhost.basic_auth().is_none());

    // Schemeless IPv6 [::1]:8080 defaults to http://.
    let ipv6 = ProxyEndpoint::parse(&ProxyRoute {
        url: "[::1]:8080".to_owned(),
        credentials: None,
    })
    .unwrap();
    assert_eq!(ipv6.uri().to_string(), "http://[::1]:8080/");

    // Schemeless user:pass@host:port preserves embedded credentials and strips them from uri().
    let with_creds = ProxyEndpoint::parse(&ProxyRoute {
        url: "user:pass@proxy.test:3128".to_owned(),
        credentials: None,
    })
    .unwrap();
    assert_eq!(with_creds.uri().to_string(), "http://proxy.test:3128/");
    assert_eq!(
        with_creds.basic_auth(),
        Some(&basic_auth_header("user", Some("pass")))
    );

    // Explicit unsupported schemes stay rejected.
    for bad in ["socks5://127.0.0.1:1080", "ftp://proxy.test:21"] {
        assert!(
            ProxyEndpoint::parse(&ProxyRoute {
                url: bad.to_owned(),
                credentials: None,
            })
            .is_err(),
            "expected error for {bad}"
        );
    }
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "in-memory http1 duplex peer task in unit test"
)]
fn hyper_body_clears_idle_on_finish_after_body_error() {
    use super::HyperBody;
    use crate::driver::Body as _;
    use bytes::Bytes;
    use http_body_util::Empty;
    use hyper_util::rt::TokioIo;
    use tokio::io::AsyncWriteExt as _;

    goodfetch_test_support::runtime().block_on(async {
        let (client_io, mut server_io) = tokio::io::duplex(4096);
        let server = tokio::spawn(async move {
            let mut req_buf = [0u8; 512];
            let _ = tokio::io::AsyncReadExt::read(&mut server_io, &mut req_buf).await;
            // Advertise 10 bytes, send only 2, then close EOF to force an incomplete-body error.
            let _ = server_io
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nhi")
                .await;
            drop(server_io);
        });

        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(client_io))
            .await
            .unwrap();
        let conn_task = tokio::spawn(async move {
            let _ = conn.await;
        });

        let response = sender
            .send_request(
                http::Request::builder()
                    .uri("http://site.test/")
                    .header("host", "site.test")
                    .body(Empty::<Bytes>::new())
                    .unwrap(),
            )
            .await
            .unwrap();

        let pool = OriginPoolState::default();
        let origin: Arc<str> = Arc::from("http://site.test");
        let mut body = HyperBody {
            body: response.into_body(),
            protocol: "http/1.1",
            idle_on_finish: Some((pool.clone(), Arc::clone(&origin))),
        };

        let mut saw_error = false;
        while !saw_error {
            match body.chunk().await {
                Ok(Some(_)) => {}
                Err(_) => saw_error = true,
                Ok(None) => panic!("expected truncated body error before EOF"),
            }
        }

        // Polling again after the error must not mark the errored connection idle.
        let after_error = body.chunk().await;
        assert!(matches!(after_error, Ok(None) | Err(_)));
        assert!(!pool.checkout(origin).finish_head().reused_idle);

        let _ = server.await;
        let _ = conn_task.await;
    });
}
