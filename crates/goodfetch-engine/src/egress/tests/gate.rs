//! A connection's whole egress check through the [`Gate`] (ADR 0017): its
//! URL before any lookup, then every address its host resolves to before
//! any connection, in that order, for each egress class.
//!
//! Covers: `error:egress_refused`, `setting:egress.private_ranges`, `setting:egress.no_private_endpoints`

use std::cell::Cell;
use std::net::SocketAddr;

use goodfetch_protocol::egress::EgressRule;

use super::{policy, refused, sockets};
use crate::egress::{EndpointPolicy, Gate, Policy, Refused, RequestKind, Stopped};

/// A Session's gate for its own HTTP client's requests.
fn session(policy: &Policy) -> Gate<'_> {
    Gate::Session {
        policy,
        kind: RequestKind::Fetch,
    }
}

/// What passing a URL through a gate came to: the addresses it may try,
/// or where it stopped.
type Outcome = Result<Vec<SocketAddr>, Stopped<()>>;

/// The hosts and ports the resolver was asked for.
type Asked = Vec<(String, u16)>;

/// What passing `url` through `gate` came to, the resolver answering
/// `answers`, and the hosts and ports it was asked for.
fn passed(gate: Gate<'_>, url: &str, answers: &[&str]) -> (Outcome, Asked) {
    let asked = Cell::new(Vec::new());
    let answers = sockets(answers);
    let passed = goodfetch_test_support::runtime().block_on(gate.pass(url, async |host, port| {
        let mut so_far = asked.take();
        so_far.push((host.to_owned(), port));
        asked.set(so_far);
        Ok(answers.clone())
    }));
    (passed.map(|passed| passed.addresses), asked.take())
}

#[test]
fn a_url_the_domain_policy_refuses_is_never_looked_up() {
    let session_policy = policy(&["example.test"], &[]);

    let (passed, asked) = passed(
        session(&session_policy),
        "https://other.test/",
        &["93.184.215.14"],
    );

    assert!(
        matches!(&passed, Err(Stopped::Refused(refused)) if refused.setting == Some("egress.allowed_domains")),
        "{passed:?}"
    );
    assert_eq!(asked, Vec::new());
}

/// A name written with its trailing dot is looked up with it, so no
/// resolver's search list applies to a name written to avoid one.
#[test]
fn an_allowed_url_is_looked_up_by_its_host_and_port_and_answers_its_judged_addresses() {
    let session_policy = policy(&["example.test"], &[]);

    let (passed, asked) = passed(
        session(&session_policy),
        "https://WWW.Example.test.:8443/path",
        &["93.184.215.14"],
    );

    assert_eq!(
        (passed.unwrap(), asked),
        (
            sockets(&["93.184.215.14"]),
            vec![("www.example.test.".to_owned(), 8443)]
        )
    );
}

#[test]
fn an_answer_a_page_may_not_reach_refuses_the_connection() {
    let session_policy = policy(&["*"], &[]);

    let (passed, _) = passed(
        session(&session_policy),
        "https://example.test/",
        &["93.184.215.14", "10.0.0.1"],
    );

    let Err(Stopped::AddressRefused(refused)) = passed else {
        panic!("the private answer refuses the connection: {passed:?}");
    };
    assert_eq!(
        refused,
        Refused {
            address: Some("10.0.0.1".parse().unwrap()),
            ..super::refused(
                "https://example.test/",
                EgressRule::PrivateAddress,
                Some("egress.private_ranges")
            )
        }
    );
}

#[test]
fn a_host_the_private_ranges_name_reaches_its_private_answers_whatever_its_spelling() {
    let session_policy = policy(&["*"], &[])
        .with_private_ranges(&["intranet.test"])
        .unwrap();
    let gate = session(&session_policy);

    let by_url = passed(gate, "http://Intranet.Test./", &["10.0.0.1"]).0;
    let by_host = gate
        .judge_host("INTRANET.test", "http://intranet.test/")
        .and_then(|judged| judged.addresses(&sockets(&["10.0.0.1"])));

    assert_eq!((by_url.is_ok(), by_host), (true, Ok(())));
}

#[test]
fn a_host_a_connector_holds_alone_is_judged_by_the_domain_policy_first() {
    let session_policy = policy(&["*"], &["blocked.test"]);

    let judged =
        session(&session_policy).judge_host("www.blocked.test", "http://www.blocked.test/");

    assert_eq!(
        judged.map(|_| ()),
        Err(refused(
            "http://www.blocked.test/",
            EgressRule::DomainPolicy,
            Some("egress.blocked_domains")
        ))
    );
}

#[test]
fn an_endpoint_reaches_a_private_address_unless_no_private_endpoints_refuses_it() {
    let open = passed(
        Gate::Endpoint(EndpointPolicy::new(false)),
        "http://collector.test:4318/",
        &["127.0.0.1"],
    )
    .0;
    let closed = passed(
        Gate::Endpoint(EndpointPolicy::new(true)),
        "http://collector.test:4318/",
        &["127.0.0.1"],
    )
    .0;

    assert!(open.is_ok(), "{open:?}");
    assert!(
        matches!(&closed, Err(Stopped::AddressRefused(refused)) if refused.setting == Some("egress.no_private_endpoints")),
        "{closed:?}"
    );
}

/// A Plugin's request checked as a page's (ADR 0033) keeps the run's
/// domain policy but none of what opens private addresses to its pages.
#[test]
fn a_plugins_page_class_ignores_the_runs_private_ranges_and_a_switched_off_address_check() {
    let run = policy(&["*"], &["blocked.test"])
        .with_private_ranges(&["10.0.0.0/8", "intranet.test"])
        .unwrap();
    let mut unchecked = policy(&["*"], &[]);
    unchecked.resolved_ip_check = false;

    let ranged = passed(
        session(&run.for_plugin()),
        "http://intranet.test/",
        &["10.0.0.1"],
    )
    .0;
    let switched_off = passed(
        session(&unchecked.for_plugin()),
        "http://example.test/",
        &["127.0.0.1"],
    )
    .0;
    let blocked = passed(
        session(&run.for_plugin()),
        "http://blocked.test/",
        &["93.184.215.14"],
    )
    .0;

    assert!(
        matches!(&ranged, Err(Stopped::AddressRefused(refused)) if refused.address == Some("10.0.0.1".parse().unwrap())),
        "{ranged:?}"
    );
    assert!(
        matches!(&switched_off, Err(Stopped::AddressRefused(_))),
        "{switched_off:?}"
    );
    assert!(
        matches!(&blocked, Err(Stopped::Refused(refused)) if refused.setting == Some("egress.blocked_domains")),
        "{blocked:?}"
    );
}

/// A Plugin's Operator-configured endpoint reaches private addresses as
/// any endpoint does, but never a link-local or metadata one, whatever
/// `egress.no_private_endpoints` says (ADR 0033).
#[rstest::rstest]
#[case::cloud_metadata("169.254.169.254")]
#[case::alibaba_metadata("100.100.100.200")]
#[case::ipv6_metadata("fd00:ec2::254")]
#[case::ipv4_link_local("169.254.1.1")]
#[case::ipv4_link_local_mapped("::ffff:169.254.1.1")]
#[case::ipv4_link_local_behind_nat64("64:ff9b::a9fe:101")]
#[case::ipv4_link_local_in_a_later_local_use_nat64_reading("64:ff9b:1:0:a9:fe01:a00:1")]
#[case::ipv6_link_local("fe80::1")]
fn a_plugin_endpoint_never_reaches_a_link_local_or_metadata_address(#[case] address: &str) {
    let (passed, _) = passed(
        Gate::PluginEndpoint(EndpointPolicy::new(false)),
        "http://model.test:11434/",
        &["127.0.0.1", address],
    );

    let Err(Stopped::AddressRefused(refused)) = passed else {
        panic!("a link-scoped answer is refused: {passed:?}");
    };
    assert_eq!(
        (refused.rule, refused.address, refused.setting),
        (
            EgressRule::PrivateAddress,
            Some(address.parse().unwrap()),
            None
        )
    );
}

#[test]
fn a_plugin_endpoint_never_reaches_an_address_with_a_zone_id() {
    let scoped = SocketAddr::V6(std::net::SocketAddrV6::new(
        "fe80::1".parse().unwrap(),
        80,
        0,
        2,
    ));

    let judged = Gate::PluginEndpoint(EndpointPolicy::new(false))
        .judge("http://model.test/")
        .unwrap()
        .addresses(&[scoped]);

    assert_eq!(
        judged.map_err(|refused| (refused.rule, refused.setting)),
        Err((EgressRule::PrivateAddress, None))
    );
}

#[test]
fn a_plugin_endpoint_reaches_loopback_unless_no_private_endpoints_refuses_it() {
    let open = passed(
        Gate::PluginEndpoint(EndpointPolicy::new(false)),
        "http://model.test:11434/",
        &["127.0.0.1", "10.0.0.1"],
    )
    .0;
    let closed = passed(
        Gate::PluginEndpoint(EndpointPolicy::new(true)),
        "http://model.test:11434/",
        &["127.0.0.1"],
    )
    .0;

    assert_eq!(open.unwrap(), sockets(&["127.0.0.1", "10.0.0.1"]));
    assert!(
        matches!(&closed, Err(Stopped::AddressRefused(refused)) if refused.setting == Some("egress.no_private_endpoints")),
        "{closed:?}"
    );
}

#[test]
fn a_resolver_that_finds_nothing_stops_the_connection_with_its_failure() {
    let session_policy = policy(&["*"], &[]);

    let stopped = goodfetch_test_support::runtime().block_on(
        session(&session_policy).pass("https://example.test/", async |_, _| {
            Err::<Vec<SocketAddr>, _>("no address")
        }),
    );

    assert!(
        matches!(stopped, Err(Stopped::Unresolved("no address"))),
        "{stopped:?}"
    );
}

#[rstest::rstest]
#[case::allowed_https("https://scope.test/page")]
#[case::non_canonical_case_and_default_port("https://WWW.Scope.TEST:443/path?a=1#frag")]
#[case::trailing_dot("https://www.scope.test./path")]
#[case::double_trailing_dot("https://shop.scope.test../")]
#[case::blocked_subdomain("https://shop.scope.test/cart")]
#[case::unlisted_host("https://elsewhere.test/offsite")]
#[case::ipv4_decimal("http://2130706433/")]
#[case::ipv4_hex("http://0x7f000001/")]
#[case::ipv4_octal("http://0177.0.0.01/")]
#[case::ipv4_short("http://127.1/")]
#[case::ipv6_mapped("http://[::ffff:127.0.0.1]/")]
#[case::punycode_idna("https://bücher.scope.test/page")]
#[case::percent_encoded_userinfo_and_path(
    "https://user%40evil.test:p%3Ass@scope.test/a%20b/%2e%2e/c"
)]
#[case::websocket_allowed("wss://scope.test/socket")]
#[case::unsupported_ftp("ftp://scope.test/file")]
#[case::javascript_scheme("javascript:alert(1)")]
#[case::data_scheme("data:text/html,hi")]
#[case::file_scheme("file:///tmp/page.html")]
#[case::file_localhost("file://localhost/tmp/page.html")]
#[case::about_blank("about:blank")]
#[case::blob_scheme("blob:https://scope.test/id")]
fn judge_url_matches_judge_across_all_gate_variants(#[case] raw: &str) {
    let session_policy = policy(&["scope.test"], &["shop.scope.test"]);
    let parsed = url::Url::parse(raw).unwrap();
    let probe_addresses = [
        sockets(&["93.184.215.14"]),
        sockets(&["127.0.0.1"]),
        sockets(&["10.0.0.1"]),
        sockets(&["169.254.169.254"]),
        vec![SocketAddr::V6(std::net::SocketAddrV6::new(
            "fe80::1".parse().unwrap(),
            80,
            0,
            2,
        ))],
    ];

    let gates = [
        Gate::Session {
            policy: &session_policy,
            kind: RequestKind::Fetch,
        },
        Gate::Session {
            policy: &session_policy,
            kind: RequestKind::Navigation(crate::egress::Navigator::default()),
        },
        Gate::Session {
            policy: &session_policy,
            kind: RequestKind::Unseen,
        },
        Gate::Endpoint(EndpointPolicy::new(false)),
        Gate::Endpoint(EndpointPolicy::new(true)),
        Gate::PluginEndpoint(EndpointPolicy::new(false)),
        Gate::PluginEndpoint(EndpointPolicy::new(true)),
    ];

    for gate in gates {
        let by_str = gate.judge(parsed.as_str());
        let by_url = gate.judge_url(&parsed);
        match (by_str, by_url) {
            (Ok(expected), Ok(actual)) => {
                assert_eq!(actual.host(), expected.host(), "{raw} under {gate:?}");
                assert_eq!(
                    actual.lookup_name(),
                    expected.lookup_name(),
                    "{raw} under {gate:?}"
                );
                assert_eq!(actual.port(), expected.port(), "{raw} under {gate:?}");
                assert_eq!(actual.url(), expected.url(), "{raw} under {gate:?}");
                for addrs in &probe_addresses {
                    assert_eq!(
                        actual.addresses(addrs),
                        expected.addresses(addrs),
                        "{raw} addrs={addrs:?} under {gate:?}"
                    );
                }
            }
            (Err(expected), Err(actual)) => {
                assert_eq!(actual, expected, "{raw} under {gate:?}");
            }
            (expected, actual) => {
                panic!(
                    "Gate::judge_url diverged from Gate::judge for {raw} under {gate:?}: expected {:?}, got {:?}",
                    expected.map(|_| ()),
                    actual.map(|_| ())
                );
            }
        }
    }
}

#[rstest::rstest]
#[case::http_zone_id("http://[fe80::1%25eth0]/")]
#[case::https_zone_id_port("https://[fe80::1%251]:8443/path")]
#[case::ws_zone_id("ws://[fe80::1%25lo0]/sock")]
#[case::wss_zone_id("wss://[fe80::1%25eth0]/sock")]
#[case::non_special_zone_id("foo://[fe80::1%25eth0]/")]
fn ipv6_zone_id_urls_cannot_construct_url_and_remain_refused_by_gate_judge(#[case] raw: &str) {
    assert!(
        url::Url::parse(raw).is_err(),
        "WHATWG Url::parse must reject IPv6 zone-ID {raw}"
    );
    let session_policy = policy(&["*"], &[]);
    let err = session(&session_policy).judge(raw).unwrap_err();
    assert_eq!(err.rule, EgressRule::PrivateAddress);
    assert_eq!(err.setting, None);
    assert_eq!(err.address, Some("fe80::1".parse().unwrap()));
}
