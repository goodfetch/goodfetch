//! The endpoint rule's tokens and `Host` and `Origin` checks at its
//! interface: a token is 256 bits of the OS generator, only the same token
//! is the same (the constant-time comparison check lives in
//! `tests/it/endpoint_timing.rs`), and a request's `Host` and `Origin` pass
//! only where the listener admits them.

use rstest::rstest;

use std::net::SocketAddr;

use super::{
    Authorities, Hosts, Origins, Refusal, bearer, names_an_address, new_token, refusal,
    same_basic_authorization, same_token,
};

/// A token is 64 lowercase hex digits, 256 bits, and no two are alike.
///
/// Covers: story:4-21
#[test]
fn a_token_is_256_bits_of_hex_and_each_one_is_new() {
    let (first, second) = (new_token().unwrap(), new_token().unwrap());

    assert_eq!(
        (
            first.len(),
            first
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            first == second,
        ),
        (64, true, false)
    );
}

#[rstest]
#[case::valid("Bearer secret-token", Some("secret-token"))]
#[case::lowercase_scheme("bearer secret-token", Some("secret-token"))]
#[case::padded("Bearer   secret-token  ", Some("secret-token"))]
#[case::whitespace_only("Bearer   ", None)]
#[case::empty_after_space("Bearer ", None)]
#[case::no_space("Bearer", None)]
#[case::other_scheme("Basic dXNlcjpwYXNz", None)]
fn bearer_requires_non_empty_token(#[case] header: &str, #[case] expected: Option<&str>) {
    let mut headers = hyper::header::HeaderMap::new();
    headers.insert(
        hyper::header::AUTHORIZATION,
        hyper::header::HeaderValue::from_str(header).unwrap(),
    );
    assert_eq!(bearer(&headers), expected);
}

/// Only the token itself is the same token: not one differing in its first
/// or last letter, nor its prefix, nor itself and more.
///
/// Covers: story:4-21
#[rstest]
#[case::itself("0123456789abcdef", true)]
#[case::its_first_letter_changed("1123456789abcdef", false)]
#[case::its_last_letter_changed("0123456789abcdee", false)]
#[case::its_prefix("0123456789abcde", false)]
#[case::itself_and_more("0123456789abcdef0", false)]
#[case::nothing("", false)]
fn only_the_same_token_is_the_same(#[case] given: &str, #[case] same: bool) {
    assert_eq!(same_token(given, "0123456789abcdef"), same);
}

/// Basic `Proxy-Authorization` matching normalizes scheme case and arbitrary
/// ASCII whitespace around the base64 token while comparing the credentials
/// in constant time (B8).
#[rstest]
#[case::canonical("Basic Z29vZGZldGNoOnRva2Vu", true)]
#[case::lowercase_scheme("basic Z29vZGZldGNoOnRva2Vu", true)]
#[case::mixed_case_and_tabs("  bAsIc\t\t Z29vZGZldGNoOnRva2Vu  ", true)]
#[case::wrong_token("Basic Z29vZGZldGNoOndyb25n", false)]
#[case::wrong_scheme("Bearer Z29vZGZldGNoOnRva2Vu", false)]
#[case::missing_param("Basic   ", false)]
fn same_basic_authorization_normalizes_scheme_case_and_whitespace(
    #[case] header: &str,
    #[case] expected: bool,
) {
    assert_eq!(
        same_basic_authorization(header, "Basic Z29vZGZldGNoOnRva2Vu"),
        expected
    );
}

/// A `Host` naming an IP address or `localhost` passes, with or without a
/// port; a name a DNS-rebinding page points at the listener, or none, does
/// not.
///
/// Covers: story:4-21
#[rstest]
#[case::loopback_with_a_port(Some("127.0.0.1:8080"), true)]
#[case::an_ipv6_address(Some("[::1]:8080"), true)]
#[case::localhost(Some("LocalHost"), true)]
#[case::a_pods_address(Some("10.0.0.7:9464"), true)]
#[case::a_rebinding_name(Some("attacker.example:8080"), false)]
#[case::localhost_as_a_subdomain(Some("localhost.attacker.example"), false)]
#[case::none(None, false)]
fn a_host_naming_an_address_passes(#[case] host: Option<&str>, #[case] passes: bool) {
    assert_eq!(names_an_address(host), passes);
}

/// An Exposed Daemon's names.
fn exposed() -> Authorities {
    Authorities::loopback(SocketAddr::from(([127, 0, 0, 1], 4000)))
}

/// An Exposed Daemon's names once it terminated TLS on a Connection to
/// `192.0.2.1:port` that named `daemon.example`.
fn exposed_over_tls(port: u16) -> Authorities {
    Authorities::loopback(SocketAddr::from(([0, 0, 0, 0], port))).over_tls(
        Some("daemon.example"),
        Some(SocketAddr::from(([192, 0, 2, 1], port))),
    )
}

/// A listener whose `Host` and `Origin` rule a table's row names.
#[derive(Clone, Copy)]
enum Listener {
    Ops,
    Handshake,
    /// A handshake over TLS terminated at this port.
    TlsHandshake(u16),
    /// A handshake a trusted proxy forwarded with these `X-Forwarded-Host`
    /// and `X-Forwarded-Proto`, TLS terminated in front of the Daemon.
    Forwarded(Option<&'static str>, Option<&'static str>),
}

/// Each listener's `Host` and `Origin` rule: the ops listener takes any
/// address and no `Origin`; a WebSocket handshake needs one of its own
/// origins. The `Host` is judged first.
///
/// Covers: story:4-21
#[rstest]
#[case::ops_from_a_pods_address(Listener::Ops, Some("10.0.0.7:9464"), None, None)]
#[case::ops_from_a_rebinding_name(
    Listener::Ops,
    Some("attacker.example"),
    None,
    Some(Refusal::HostForeign)
)]
#[case::ops_from_a_page(
    Listener::Ops,
    Some("127.0.0.1:9464"),
    Some("http://127.0.0.1:9464"),
    Some(Refusal::OriginForeign)
)]
#[case::handshake_from_its_own_page(
    Listener::Handshake,
    Some("localhost:4000"),
    Some("http://127.0.0.1:4000"),
    None
)]
#[case::handshake_with_no_origin(
    Listener::Handshake,
    Some("127.0.0.1:4000"),
    None,
    Some(Refusal::OriginMissing)
)]
#[case::handshake_from_another_page(
    Listener::Handshake,
    Some("127.0.0.1:4000"),
    Some("http://attacker.example"),
    Some(Refusal::OriginForeign)
)]
#[case::handshake_naming_an_address_it_is_not_reached_at(
    Listener::Handshake,
    Some("127.0.0.2:4000"),
    Some("http://127.0.0.2:4000"),
    Some(Refusal::HostForeign)
)]
#[case::handshake_over_https(
    Listener::Handshake,
    Some("127.0.0.1:4000"),
    Some("https://127.0.0.1:4000"),
    Some(Refusal::OriginForeign)
)]
#[case::tls_handshake_naming_its_server_name(
    Listener::TlsHandshake(4000),
    Some("daemon.example:4000"),
    Some("https://daemon.example:4000"),
    None
)]
#[case::tls_handshake_naming_the_address_it_reached(
    Listener::TlsHandshake(4000),
    Some("192.0.2.1:4000"),
    Some("https://192.0.2.1:4000"),
    None
)]
#[case::tls_handshake_at_the_default_port(
    Listener::TlsHandshake(443),
    Some("daemon.example"),
    Some("https://daemon.example"),
    None
)]
#[case::tls_handshake_from_a_page_over_http(
    Listener::TlsHandshake(4000),
    Some("daemon.example:4000"),
    Some("http://daemon.example:4000"),
    Some(Refusal::OriginForeign)
)]
#[case::tls_handshake_naming_another_name(
    Listener::TlsHandshake(4000),
    Some("attacker.example:4000"),
    Some("https://attacker.example:4000"),
    Some(Refusal::HostForeign)
)]
#[case::forwarded_over_https_naming_its_public_name(
    Listener::Forwarded(Some("daemon.example"), Some("https")),
    Some("daemon.example"),
    Some("https://daemon.example"),
    None
)]
#[case::forwarded_with_the_proxy_host_of_its_own(
    Listener::Forwarded(Some("daemon.example"), Some("https")),
    Some("127.0.0.1:4000"),
    Some("https://daemon.example"),
    None
)]
#[case::forwarded_reading_each_headers_first_value(
    Listener::Forwarded(Some("daemon.example, inner.example"), Some("HTTPS, http")),
    Some("daemon.example"),
    Some("https://daemon.example"),
    None
)]
#[case::forwarded_naming_a_later_value(
    Listener::Forwarded(Some("daemon.example, inner.example"), Some("https, http")),
    Some("inner.example"),
    Some("https://inner.example"),
    Some(Refusal::HostForeign)
)]
#[case::forwarded_over_http(
    Listener::Forwarded(Some("daemon.example"), Some("http")),
    Some("daemon.example"),
    Some("http://daemon.example"),
    Some(Refusal::HostForeign)
)]
#[case::forwarded_with_no_proto(
    Listener::Forwarded(Some("daemon.example"), None),
    Some("daemon.example"),
    Some("http://daemon.example"),
    Some(Refusal::HostForeign)
)]
#[case::forwarded_from_another_page(
    Listener::Forwarded(Some("daemon.example"), Some("https")),
    Some("daemon.example"),
    Some("https://attacker.example"),
    Some(Refusal::OriginForeign)
)]
#[case::forwarded_from_a_page_over_http(
    Listener::Forwarded(Some("daemon.example"), Some("https")),
    Some("daemon.example"),
    Some("http://daemon.example"),
    Some(Refusal::OriginForeign)
)]
fn a_request_passes_only_with_a_host_and_origin_its_listener_admits(
    #[case] listener: Listener,
    #[case] host: Option<&str>,
    #[case] origin: Option<&str>,
    #[case] refused: Option<Refusal>,
) {
    let exposed = match listener {
        Listener::TlsHandshake(port) => exposed_over_tls(port),
        Listener::Forwarded(forwarded_host, proto) => exposed().forwarded(forwarded_host, proto),
        Listener::Ops | Listener::Handshake => exposed(),
    };
    let (hosts, origins) = match listener {
        Listener::Ops => (Hosts::Address, Origins::Forbidden),
        Listener::Handshake | Listener::TlsHandshake(_) | Listener::Forwarded(..) => {
            (Hosts::Named(&exposed), Origins::Required(&[&exposed]))
        }
    };

    assert_eq!(refusal(host, origin, hosts, origins), refused);
}

/// `Authorities::advertised` avoids wildcard bind addresses (`0.0.0.0`, `[::]`)
/// and prefers an explicit public authority over loopback when available.
#[test]
fn advertised_authority_prefers_public_and_avoids_wildcard_bind() {
    let loopback = SocketAddr::from(([127, 0, 0, 1], 7801));
    assert_eq!(
        Authorities::loopback(loopback).advertised(loopback),
        "127.0.0.1:7801"
    );

    let wildcard_v4 = SocketAddr::from(([0, 0, 0, 0], 7801));
    assert_eq!(
        Authorities::loopback(wildcard_v4).advertised(wildcard_v4),
        "localhost:7801"
    );

    let wildcard_v6 = SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 0], 7801));
    assert_eq!(
        Authorities::loopback(wildcard_v6).advertised(wildcard_v6),
        "localhost:7801"
    );

    let tls = exposed_over_tls(443);
    assert_eq!(tls.advertised(wildcard_v4), "daemon.example");
}
