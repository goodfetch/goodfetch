#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use std::collections::BTreeSet;

use goodfetch_protocol::plugin::Grant;
use goodfetch_protocol::plugin::approvals::{Approvals, Origin, Permission};
use proptest::prelude::*;
use rstest::rstest;

use super::{
    CertOverrideKind, PluginSessionPolicy, ProxyRequestDecision, SessionAccessDecision,
    SessionLoginSource, SessionLoginState, canonical_host, check_answer_no_cert_override,
    decide_browser_backend_access, decide_hook_set_cookie, decide_proxy_request,
    decide_session_access, domain_matches_pattern, is_tls_client_hello_prefix,
};

fn third_party_policy(
    grants: &[Grant],
    declared_domains: &[&str],
    approved_domains: &[&str],
) -> PluginSessionPolicy {
    let mut approved = Approvals::default();
    for domain in approved_domains {
        approved.approve(&Permission::SessionCredentials {
            domain: (*domain).to_owned(),
        });
    }
    PluginSessionPolicy {
        plugin: "third-party-ext".to_owned(),
        origin: Origin::ThirdParty,
        grants: grants.iter().copied().collect(),
        declared_domains: declared_domains.iter().map(|d| (*d).to_owned()).collect(),
        approved,
    }
}

fn first_party_policy() -> PluginSessionPolicy {
    PluginSessionPolicy {
        plugin: "first-party-ext".to_owned(),
        origin: Origin::FirstParty,
        grants: BTreeSet::new(),
        declared_domains: Vec::new(),
        approved: Approvals::default(),
    }
}

/// Covers: story:7-46
#[rstest]
#[case::exact("shop.test", "shop.test", true)]
#[case::case_and_trailing_dot("SHOP.TEST.", "shop.test", true)]
#[case::leading_dot_cookie_domain(".shop.test", "shop.test", true)]
#[case::subdomain("api.shop.test", "shop.test", true)]
#[case::nested_subdomain("a.b.shop.test", "shop.test", true)]
#[case::prefix_spoof("evilshop.test", "shop.test", false)]
#[case::suffix_spoof("shop.test.evil.com", "shop.test", false)]
#[case::parent_not_covered_by_subdomain("shop.test", "api.shop.test", false)]
#[case::sibling_not_covered("app.shop.test", "api.shop.test", false)]
#[case::wildcard_subdomain_matches_child("api.shop.test", "*.shop.test", true)]
#[case::wildcard_subdomain_excludes_apex("shop.test", "*.shop.test", false)]
#[case::wildcard_matches_valid_host("shop.test", "*", true)]
#[case::empty_host_fails_closed_even_against_wildcard("", "*", false)]
#[case::whitespace_host_fails_closed("   ", "*", false)]
#[case::empty_pattern_fails_closed("shop.test", "", false)]
#[case::dot_pattern_fails_closed("shop.test", ".", false)]
#[case::ipv4_exact("127.0.0.1", "127.0.0.1", true)]
#[case::ipv4_no_subdomain_match("127.0.0.1", "0.0.1", false)]
#[case::ipv6_bracketed("[::1]", "::1", true)]
fn domain_matching_enforces_strict_boundaries(
    #[case] host: &str,
    #[case] pattern: &str,
    #[case] expected: bool,
) {
    assert_eq!(domain_matches_pattern(host, pattern), expected);
}

/// Covers: story:7-46
#[rstest]
#[case::secret(SessionLoginSource::Secret)]
#[case::import(SessionLoginSource::Import)]
#[case::profile_directory(SessionLoginSource::ProfileDirectory)]
#[case::borrowed_browser(SessionLoginSource::BorrowedBrowser)]
fn all_four_sources_mark_session_logged_in_and_block_unapproved_third_party(
    #[case] source: SessionLoginSource,
) {
    let state = SessionLoginState::new();
    assert!(!state.is_logged_in());

    let unapproved = third_party_policy(&[Grant::SessionCredentials], &["shop.test"], &[]);
    assert_eq!(
        decide_session_access(&unapproved, state.is_logged_in(), "shop.test"),
        SessionAccessDecision::Allowed {
            audit_domains: Vec::new(),
        }
    );

    state.mark_logged_in(source, Some("shop.test"));
    assert!(state.is_logged_in());
    assert!(state.snapshot().sources.contains(&source));

    // Without approval, denied with `session_credentials` for `shop.test`.
    assert_eq!(
        decide_session_access(&unapproved, state.is_logged_in(), "shop.test"),
        SessionAccessDecision::Denied(Permission::SessionCredentials {
            domain: "shop.test".to_owned(),
        })
    );

    // Private Plugins are never first-party.
    let private_policy = PluginSessionPolicy {
        origin: Origin::Private,
        ..unapproved.clone()
    };
    assert_eq!(
        decide_session_access(&private_policy, state.is_logged_in(), "shop.test"),
        SessionAccessDecision::Denied(Permission::SessionCredentials {
            domain: "shop.test".to_owned(),
        })
    );

    // First-party Plugins do not require `session_credentials`.
    assert_eq!(
        decide_session_access(&first_party_policy(), state.is_logged_in(), "shop.test"),
        SessionAccessDecision::Allowed {
            audit_domains: Vec::new(),
        }
    );

    // Approved third-party Plugin is allowed for `shop.test` and audits release,
    // while another domain (`bank.test`) stays denied.
    let approved = third_party_policy(&[Grant::SessionCredentials], &["shop.test"], &["shop.test"]);
    assert_eq!(
        decide_session_access(&approved, state.is_logged_in(), "api.shop.test"),
        SessionAccessDecision::Allowed {
            audit_domains: vec!["api.shop.test".to_owned()],
        }
    );
    assert_eq!(
        decide_session_access(&approved, state.is_logged_in(), "bank.test"),
        SessionAccessDecision::Denied(Permission::SessionCredentials {
            domain: "bank.test".to_owned(),
        })
    );
}

/// Covers: story:7-46
#[test]
fn missing_manifest_grant_or_undeclared_domain_denies_even_when_operator_approved() {
    let missing_grant = third_party_policy(&[], &["shop.test"], &["shop.test"]);
    assert_eq!(
        decide_session_access(&missing_grant, true, "shop.test"),
        SessionAccessDecision::Denied(Permission::SessionCredentials {
            domain: "shop.test".to_owned(),
        })
    );

    let narrower_manifest =
        third_party_policy(&[Grant::SessionCredentials], &["shop.test"], &["*"]);
    assert_eq!(
        decide_session_access(&narrower_manifest, true, "bank.test"),
        SessionAccessDecision::Denied(Permission::SessionCredentials {
            domain: "bank.test".to_owned(),
        })
    );

    // Empty/hostless URL fails closed even with wildcard approval.
    let wildcard = third_party_policy(&[Grant::SessionCredentials], &["*"], &["*"]);
    assert_eq!(
        decide_session_access(&wildcard, true, ""),
        SessionAccessDecision::Denied(Permission::SessionCredentials {
            domain: "*".to_owned(),
        })
    );
}

/// Covers: story:7-47
#[test]
fn browser_backend_requires_session_credentials_for_every_logged_in_domain() {
    let state = SessionLoginState::new();
    state.mark_logged_in_domains(
        SessionLoginSource::Import,
        ["shop.test".to_owned(), "bank.test".to_owned()],
    );
    let partial = third_party_policy(&[Grant::SessionCredentials], &[], &["shop.test"]);
    assert_eq!(
        decide_browser_backend_access(&partial, &state.snapshot()),
        SessionAccessDecision::Denied(Permission::SessionCredentials {
            domain: "bank.test".to_owned(),
        })
    );

    let full = third_party_policy(
        &[Grant::SessionCredentials],
        &[],
        &["shop.test", "bank.test"],
    );
    assert_eq!(
        decide_browser_backend_access(&full, &state.snapshot()),
        SessionAccessDecision::Allowed {
            audit_domains: vec!["bank.test".to_owned(), "shop.test".to_owned()],
        }
    );

    // Profile directory / Borrowed browser counts as logged in to every site.
    let profile_state = SessionLoginState::new();
    profile_state.mark_logged_in(SessionLoginSource::ProfileDirectory, None);
    assert_eq!(
        decide_browser_backend_access(&full, &profile_state.snapshot()),
        SessionAccessDecision::Denied(Permission::SessionCredentials {
            domain: "*".to_owned(),
        })
    );
    let wildcard = third_party_policy(&[Grant::SessionCredentials], &["*"], &["*"]);
    assert_eq!(
        decide_browser_backend_access(&wildcard, &profile_state.snapshot()),
        SessionAccessDecision::Allowed {
            audit_domains: vec!["*".to_owned()],
        }
    );
}

/// Covers: story:7-47, error:proxy_requires_tls
#[test]
fn third_party_proxy_allows_tls_tunnel_and_refuses_plain_http_or_ws_without_approval() {
    let unapproved = third_party_policy(&[], &[], &[]);

    // Anonymous Session allows plain HTTP through proxy.
    assert_eq!(
        decide_proxy_request(&unapproved, false, "http://shop.test/", "shop.test", false),
        ProxyRequestDecision::Allowed { audit_domain: None }
    );

    // Logged-in Session allows TLS tunnel (`https://` / `wss://`) without approval.
    assert_eq!(
        decide_proxy_request(
            &unapproved,
            true,
            "https://shop.test/account",
            "shop.test",
            true
        ),
        ProxyRequestDecision::Allowed { audit_domain: None }
    );

    // Logged-in Session refuses plain HTTP and plain WS with `proxy_requires_tls`.
    assert_eq!(
        decide_proxy_request(
            &unapproved,
            true,
            "http://shop.test/account",
            "shop.test",
            false
        ),
        ProxyRequestDecision::RequiresTls {
            plugin: "third-party-ext".to_owned(),
            url: "http://shop.test/account".to_owned(),
            domain: "shop.test".to_owned(),
        }
    );
    assert_eq!(
        decide_proxy_request(&unapproved, true, "ws://shop.test/live", "shop.test", false),
        ProxyRequestDecision::RequiresTls {
            plugin: "third-party-ext".to_owned(),
            url: "ws://shop.test/live".to_owned(),
            domain: "shop.test".to_owned(),
        }
    );

    // With approval for `shop.test`, plain HTTP to `shop.test` is allowed & audited,
    // while plain HTTP to `other.test` (e.g. redirect target) is still refused.
    let approved = third_party_policy(&[Grant::SessionCredentials], &["shop.test"], &["shop.test"]);
    assert_eq!(
        decide_proxy_request(
            &approved,
            true,
            "http://shop.test/account",
            "shop.test",
            false
        ),
        ProxyRequestDecision::Allowed {
            audit_domain: Some("shop.test".to_owned()),
        }
    );
    assert_eq!(
        decide_proxy_request(&approved, true, "http://other.test/", "other.test", false),
        ProxyRequestDecision::RequiresTls {
            plugin: "third-party-ext".to_owned(),
            url: "http://other.test/".to_owned(),
            domain: "other.test".to_owned(),
        }
    );
}

/// Covers: story:7-47
#[test]
fn tls_client_hello_prefix_accepts_tls_and_rejects_plaintext_http_and_ws() {
    // TLS 1.0 / 1.2 / 1.3 ClientHello record header
    assert!(is_tls_client_hello_prefix(&[
        0x16, 0x03, 0x01, 0x02, 0x00, 0x01
    ]));
    assert!(is_tls_client_hello_prefix(&[
        0x16, 0x03, 0x03, 0x00, 0x80, 0x01
    ]));
    // Plaintext HTTP and WebSocket upgrade
    assert!(!is_tls_client_hello_prefix(b"GET /ws HTTP/1.1\r\n"));
    assert!(!is_tls_client_hello_prefix(b"POST /login HTTP/1.1\r\n"));
    // Truncated or zero-length or non-ClientHello record
    assert!(!is_tls_client_hello_prefix(&[0x16, 0x03, 0x01]));
    assert!(!is_tls_client_hello_prefix(&[
        0x16, 0x03, 0x01, 0x00, 0x00, 0x01
    ]));
    assert!(!is_tls_client_hello_prefix(&[
        0x16, 0x03, 0x01, 0x00, 0x10, 0x02
    ]));
}

/// Covers: story:7-48
#[test]
fn hook_set_cookie_refused_on_logged_in_session() {
    assert!(decide_hook_set_cookie(false).is_ok());
    assert!(decide_hook_set_cookie(true).is_err());
}

/// Covers: story:7-52
#[rstest]
#[case::disable_cert_field(
    r#"{"text":"ok","accept_invalid_certs":true}"#,
    Some(CertOverrideKind::DisableCertificateChecks)
)]
#[case::unicode_escaped_key(
    r#"{"text":"ok","\u0061ccept_invalid_certs":true}"#,
    Some(CertOverrideKind::DisableCertificateChecks)
)]
#[case::nested_ignore_https_errors(
    r#"{"options":{"ignore-https-errors":true}}"#,
    Some(CertOverrideKind::DisableCertificateChecks)
)]
#[case::trusted_cas_field(
    r#"{"server":"http://127.0.0.1:8080","trusted_cas":["-----BEGIN CERTIFICATE-----"]}"#,
    Some(CertOverrideKind::AddTrustedCa)
)]
#[case::nested_ca_cert_field(
    r#"{"proxy":{"tls":{"ca_cert":"pem"}}}"#,
    Some(CertOverrideKind::AddTrustedCa)
)]
#[case::launch_args_ignore_cert_errors(
    r#"{"cdp_url":"ws://127.0.0.1:9222","args":["--ignore-certificate-errors"]}"#,
    Some(CertOverrideKind::DisableCertificateChecks)
)]
#[case::launch_args_spki_list(
    r#"{"cdp_url":"ws://127.0.0.1:9222","launch_args":["--ignore-certificate-errors-spki-list=abc"]}"#,
    Some(CertOverrideKind::AddTrustedCa)
)]
#[case::clean_extractor_prose_mentioning_flag(
    r#"{"text":"Do not pass --ignore-certificate-errors in Chrome","markdown":"ok"}"#,
    None
)]
#[case::clean_proxy_answer(
    r#"{"server":"http://127.0.0.1:8080","username":"u","password":"p"}"#,
    None
)]
fn cert_override_scanner_catches_overrides_and_allows_clean_answers(
    #[case] payload: &str,
    #[case] expected: Option<CertOverrideKind>,
) {
    let actual = check_answer_no_cert_override(payload).err().map(|v| v.kind);
    assert_eq!(actual, expected, "payload: {payload}");
}

proptest! {
    /// Covers: story:7-46
    #[test]
    fn third_party_without_approval_never_accesses_logged_in_session(
        label in "[a-z0-9]{1,12}",
        tld in "(test|example|org|net)",
        source_idx in 0usize..4usize,
    ) {
        let host = format!("{label}.{tld}");
        let source = SessionLoginSource::ALL[source_idx];
        let state = SessionLoginState::new();
        state.mark_logged_in(source, Some(&host));

        let unapproved = third_party_policy(&[Grant::SessionCredentials], &[&host], &[]);
        prop_assert_eq!(
            decide_session_access(&unapproved, state.is_logged_in(), &host),
            SessionAccessDecision::Denied(Permission::SessionCredentials {
                domain: canonical_host(&host).unwrap(),
            })
        );
    }

    /// Covers: story:7-46
    #[test]
    fn suffix_spoof_never_matches_approved_domain(
        prefix in "[a-z0-9]{1,8}",
        domain in "[a-z0-9]{1,8}\\.(test|example)",
    ) {
        let spoofed = format!("{prefix}{domain}");
        prop_assert!(!domain_matches_pattern(&spoofed, &domain));
    }
}
