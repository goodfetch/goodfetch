//! Public-seam tests for `goodfetch-endpoint-guard`: token generation,
//! constant-time equality, bearer and query-string refusal precedence,
//! `Authorities` construction and forwarding, `Host`/`Origin` refusal rules,
//! trusted proxy matching, and TLS `ClientHello` detection.

use std::net::SocketAddr;

use goodfetch_protocol::audit::RefusalReason;
use goodfetch_protocol::daemon::TrustedProxy;
use http::{HeaderMap, HeaderValue, header};
use rstest::rstest;

use super::{
    Authorities, BearerRefusal, Hosts, OriginScheme, Origins, REFUSAL_TARGET, Refusal,
    TLS_HANDSHAKE_RECORD_TYPE, bearer_token, check_bearer_token, is_tls_client_hello, new_token,
    query_carries_token, refusal, same_token, trusts_proxy,
};

#[test]
fn refusal_target_matches_shared_tracing_target() {
    assert_eq!(REFUSAL_TARGET, "goodfetch::rpc::refusal");
}

#[rstest]
#[case::tls_handshake(TLS_HANDSHAKE_RECORD_TYPE, true)]
#[case::http_get_first_byte(b'G', false)]
#[case::json_rpc_open_brace(b'{', false)]
#[case::zero_byte(0x00, false)]
fn tls_client_hello_detection_matches_rfc_8446_handshake_record(
    #[case] first_byte: u8,
    #[case] expected: bool,
) {
    assert_eq!(is_tls_client_hello(first_byte), expected);
}

#[test]
fn new_token_is_256_bits_of_lowercase_hex_and_unique() {
    let first = new_token().unwrap();
    let second = new_token().unwrap();

    assert_eq!(first.len(), 64);
    assert!(
        first
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    );
    assert_ne!(first, second);
}

#[rstest]
#[case::itself("0123456789abcdef", true)]
#[case::first_byte_changed("1123456789abcdef", false)]
#[case::last_byte_changed("0123456789abcdee", false)]
#[case::prefix("0123456789abcde", false)]
#[case::longer("0123456789abcdef0", false)]
#[case::empty("", false)]
fn same_token_matches_only_identical_bytes(#[case] given: &str, #[case] expected: bool) {
    assert_eq!(same_token(given, "0123456789abcdef"), expected);
}

#[rstest]
#[case::valid("Bearer secret-token", Some("secret-token"))]
#[case::lowercase_scheme("bearer secret-token", Some("secret-token"))]
#[case::padded("Bearer   secret-token  ", Some("secret-token"))]
#[case::whitespace_only("Bearer   ", None)]
#[case::empty_after_space("Bearer ", None)]
#[case::no_space("Bearer", None)]
#[case::other_scheme("Basic dXNlcjpwYXNz", None)]
fn bearer_token_requires_non_empty_token(
    #[case] header_value: &str,
    #[case] expected: Option<&str>,
) {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(header_value).unwrap(),
    );
    assert_eq!(bearer_token(&headers), expected);
}

#[rstest]
#[case::none(None, false)]
#[case::unrelated(Some("foo=bar&page=2"), false)]
#[case::token_param(Some("token=abc"), true)]
#[case::access_token_param(Some("foo=1&access_token=abc"), true)]
#[case::uppercase_param(Some("ACCESS_TOKEN=abc"), true)]
#[case::percent_encoded_key(Some("%74oken=abc"), true)]
fn query_carries_token_detects_forbidden_parameters(
    #[case] query: Option<&str>,
    #[case] expected: bool,
) {
    assert_eq!(query_carries_token(query), expected);
}

#[rstest]
#[case::valid_header(None, Some("Bearer secret"), Ok(()))]
#[case::missing_header(None, None, Err((BearerRefusal::Missing, RefusalReason::TokenMissing)))]
#[case::query_string_only_reports_missing_before_query(
    Some("token=secret"),
    None,
    Err((BearerRefusal::Missing, RefusalReason::TokenMissing))
)]
#[case::query_string_with_valid_header_is_refused(
    Some("access_token=secret"),
    Some("Bearer secret"),
    Err((BearerRefusal::QueryString, RefusalReason::TokenWrong))
)]
#[case::wrong_header_token(
    None,
    Some("Bearer wrong!"),
    Err((BearerRefusal::Wrong, RefusalReason::TokenWrong))
)]
fn check_bearer_token_enforces_precedence_and_reasons(
    #[case] query: Option<&str>,
    #[case] auth_header: Option<&str>,
    #[case] expected: Result<(), (BearerRefusal, RefusalReason)>,
) {
    let mut headers = HeaderMap::new();
    if let Some(value) = auth_header {
        headers.insert(header::AUTHORIZATION, HeaderValue::from_str(value).unwrap());
    }
    let result = check_bearer_token(query, &headers, "secret");
    match expected {
        Ok(()) => assert_eq!(result, Ok(())),
        Err((refusal_kind, reason)) => {
            let err = result.unwrap_err();
            assert_eq!(err, refusal_kind);
            assert_eq!(err.reason(), reason);
            assert_ne!(err.message(), "");
            assert!(!err.message().contains("secret"));
        }
    }
}

#[test]
fn for_listener_handles_wildcard_ipv4_ipv6_public_authority_and_scheme() {
    let v4_wild = SocketAddr::from(([0, 0, 0, 0], 8443));
    let auth_v4 = Authorities::for_listener(v4_wild, OriginScheme::Https, Some("mcp.example:8443"));
    assert!(auth_v4.admits_host("127.0.0.1:8443"));
    assert!(auth_v4.admits_host("localhost:8443"));
    assert!(auth_v4.admits_host("mcp.example:8443"));
    assert!(auth_v4.admits_origin("https://mcp.example:8443"));
    assert!(!auth_v4.admits_origin("http://mcp.example:8443"));

    let v6_wild = SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 0], 9000));
    let auth_v6 = Authorities::for_listener(v6_wild, OriginScheme::Http, Some(""));
    assert!(auth_v6.admits_host("127.0.0.1:9000"));
    assert!(auth_v6.admits_host("[::1]:9000"));
    assert!(auth_v6.admits_origin("http://[::1]:9000"));
    assert!(!auth_v6.admits_host(""));
}

#[test]
fn over_tls_and_forwarded_extend_authorities_over_https() {
    let base = Authorities::loopback(SocketAddr::from(([127, 0, 0, 1], 4000)));
    let tls_default = base.over_tls(
        Some("daemon.example"),
        Some(SocketAddr::from(([192, 0, 2, 1], 443))),
    );
    assert!(tls_default.admits_host("daemon.example"));
    assert!(tls_default.admits_host("192.0.2.1:443"));
    assert!(tls_default.admits_origin("https://daemon.example"));
    assert!(!tls_default.admits_origin("http://daemon.example"));

    let tls_custom = base.over_tls(
        Some("daemon.example"),
        Some(SocketAddr::from(([192, 0, 2, 1], 8443))),
    );
    assert!(tls_custom.admits_host("daemon.example:8443"));
    assert!(tls_custom.admits_origin("https://daemon.example:8443"));

    let forwarded_https = base.forwarded(Some("pub.example, inner.example"), Some("HTTPS, http"));
    assert!(forwarded_https.admits_host("pub.example"));
    assert!(!forwarded_https.admits_host("inner.example"));
    assert!(forwarded_https.admits_origin("https://pub.example"));

    let forwarded_http = base.forwarded(Some("pub.example"), Some("http"));
    assert!(!forwarded_http.admits_host("pub.example"));
    assert_eq!(forwarded_http, base);
}

#[rstest]
#[case::loopback_with_port(Some("127.0.0.1:8080"), true)]
#[case::ipv6_with_port(Some("[::1]:8080"), true)]
#[case::localhost(Some("LocalHost"), true)]
#[case::pod_ip(Some("10.0.0.7:9464"), true)]
#[case::rebinding_name(Some("attacker.example:8080"), false)]
#[case::localhost_subdomain(Some("localhost.attacker.example"), false)]
#[case::missing(None, false)]
fn refusal_address_mode_admits_only_ip_or_localhost(
    #[case] host: Option<&str>,
    #[case] admitted: bool,
) {
    let outcome = refusal(host, None, Hosts::Address, Origins::Forbidden);
    assert_eq!(outcome, (!admitted).then_some(Refusal::HostForeign));
}

#[test]
fn refusal_checks_host_before_origin_and_handles_optional_vs_required_origins() {
    let authorities = Authorities::loopback(SocketAddr::from(([127, 0, 0, 1], 4000)));

    assert_eq!(
        refusal(
            Some("127.0.0.1:4000"),
            None,
            Hosts::Named(&authorities),
            Origins::Optional(&[&authorities]),
        ),
        None
    );
    assert_eq!(
        refusal(
            Some("127.0.0.1:4000"),
            None,
            Hosts::Named(&authorities),
            Origins::Required(&[&authorities]),
        ),
        Some(Refusal::OriginMissing)
    );
    assert_eq!(
        refusal(
            Some("attacker.example"),
            None,
            Hosts::Named(&authorities),
            Origins::Required(&[&authorities]),
        ),
        Some(Refusal::HostForeign)
    );
    assert_eq!(
        refusal(
            Some("127.0.0.1:4000"),
            Some("http://attacker.example"),
            Hosts::Named(&authorities),
            Origins::Optional(&[&authorities]),
        ),
        Some(Refusal::OriginForeign)
    );
    assert_eq!(Refusal::HostForeign.reason(), RefusalReason::HostForeign);
    assert_eq!(
        Refusal::OriginMissing.reason(),
        RefusalReason::OriginMissing
    );
    assert_eq!(
        Refusal::OriginForeign.reason(),
        RefusalReason::OriginForeign
    );
}

#[test]
fn advertised_prefers_public_hostname_and_avoids_wildcard_bind() {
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

    let tls = Authorities::loopback(SocketAddr::from(([0, 0, 0, 0], 443))).over_tls(
        Some("daemon.example"),
        Some(SocketAddr::from(([192, 0, 2, 1], 443))),
    );
    assert_eq!(tls.advertised(wildcard_v4), "daemon.example");
}

#[test]
fn trusts_proxy_matches_configured_peer_ranges_only() {
    let proxies = vec![TrustedProxy::parse("127.0.0.1").unwrap()];
    assert!(trusts_proxy(
        &proxies,
        Some(SocketAddr::from(([127, 0, 0, 1], 54321)))
    ));
    assert!(!trusts_proxy(
        &proxies,
        Some(SocketAddr::from(([10, 0, 0, 2], 54321)))
    ));
    assert!(!trusts_proxy(&proxies, None));
    assert!(!trusts_proxy(
        &[],
        Some(SocketAddr::from(([127, 0, 0, 1], 54321)))
    ));
}
