//! A Session's proxy reading its answers: which responses the proxy can
//! have forwarded itself, by the URL's scheme, the proxy's kind and
//! `proxy.bypass`, so a site's own `Proxy-Status` over a tunnel or a SOCKS
//! proxy stays the site's.

use goodfetch_protocol::page::PageResponse;
use goodfetch_protocol::page::proxy::{
    PROXY_PASSWORD, PROXY_UNAVAILABLE, PROXY_USERNAME, ProxyServer,
};
use rstest::rstest;
use secrecy::SecretString;

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use goodfetch_engine::egress::EndpointPolicy;
use goodfetch_engine::net_error::NetError;
use goodfetch_test_support::{Outcome, Refusal, Runner, SsrfCase, SsrfTable};

use super::{
    Answer, Party, SessionProxy, configured_driver, parse_sdk_proxy_server, party, proxy_addresses,
    relay_unavailable, too_long_for_socks5,
};

/// A Session's proxy at `server`, with `bypass`, and no relay or limits.
fn proxy(server: &str, bypass: Option<&str>) -> SessionProxy {
    SessionProxy {
        server: ProxyServer::parse(server).unwrap(),
        bypass: bypass.map(str::to_owned),
        bypass_rules: super::bypass::BypassRules::parse(bypass),
        username: None,
        password: None,
        relay: None,
        provided: None,
        limits: super::ProxyLimitState::OpenFailed {
            error: goodfetch_engine::run::state_unavailable(
                goodfetch_protocol::run::RunId::parse("proxy-unit-test").unwrap(),
                std::path::Path::new("."),
                "test fixture",
            ),
            ending: tokio_util::sync::CancellationToken::new(),
            stopped: Box::new(|| unreachable!("sync fixture never cancels")),
        },
        through_relay: crate::egress_relay::Outcomes::default(),
        judged: goodfetch_engine::egress::EndpointPolicy::default(),
    }
}

/// The proxy's own refusal, as a forward proxy writes it.
const ITS_OWN: &str = "squid; error=http_request_denied";

/// Covers: `story:5-88`, `story:5-90`, `error:proxy_unavailable`
#[rstest]
#[case::a_plain_url_it_forwarded(
    "http://fwd:3128",
    None,
    "http://shop.example/",
    Party::Proxy,
    true
)]
#[case::a_plain_url_through_an_https_proxy(
    "https://fwd:3128",
    None,
    "http://shop.example/",
    Party::Proxy,
    true
)]
#[case::a_tunnelled_url("http://fwd:3128", None, "https://shop.example/", Party::Site, false)]
#[case::a_url_through_socks("socks5://fwd:1080", None, "http://shop.example/", Party::Site, false)]
#[case::a_bypassed_url(
    "http://fwd:3128",
    Some(".example"),
    "http://shop.example/",
    Party::Site,
    false
)]
fn only_a_response_the_proxy_forwarded_can_be_its_own(
    #[case] server: &str,
    #[case] bypass: Option<&str>,
    #[case] url: &str,
    #[case] expected: Party,
    #[case] refused: bool,
) {
    let proxy = proxy(server, bypass);
    let answer = proxy.response(url, Some(ITS_OWN));

    assert_eq!(
        (party(answer), proxy.refusal(url, answer, Some(429))),
        (expected, refused)
    );
}

/// Covers: `story:5-88`, `story:5-90`, `error:proxy_unavailable`
#[test]
fn a_proxy_failure_after_a_redirect_names_the_original_url() {
    let proxy = proxy("http://fwd:3128", None);
    let original = "https://original.example/start";
    let response = PageResponse {
        url: "http://shop.example/refused".to_owned(),
        status: 429,
        status_text: String::new(),
        headers: [("proxy-status".to_owned(), ITS_OWN.to_owned())].into(),
        encoding: None,
        request_id: "req-1".to_owned(),
        from_service_worker: false,
        redirect_chain: Vec::new(),
    };

    let error = proxy.page_error(original, &response).unwrap();

    assert_eq!(error.code(), PROXY_UNAVAILABLE.name);
    let details = error.details().unwrap();
    assert_eq!(details["url"], original);
    assert_eq!(details["error"], "http_request_denied");
}

/// Through a SOCKS5 proxy, a plain response naming the Session's relay is
/// the proxy's only when the relay recorded that it answered the latest
/// connection itself (finding 577-1): a site's own field naming the relay,
/// with the relay having reached the proxy, stays the site's.
/// Covers: `story:5-88`, `error:proxy_unavailable`
#[rstest]
#[case::the_relay_answered(crate::egress_relay::serve::Met::Unreachable, Party::Proxy)]
#[case::the_proxy_refused_the_tunnel(crate::egress_relay::serve::Met::Refused, Party::Proxy)]
#[case::the_relay_reached_the_proxy(crate::egress_relay::serve::Met::Reached, Party::Site)]
fn a_socks5_response_the_relay_wrote_belongs_to_the_proxy(
    #[case] met: crate::egress_relay::serve::Met,
    #[case] expected: Party,
) {
    let proxy = proxy("socks5://fwd:1080", None);
    proxy.met_through_relay("shop.example:80", met);

    let answer = proxy.response(
        "http://shop.example/",
        Some("goodfetch-relay; error=connection_refused"),
    );

    assert_eq!(party(answer), expected);
}

/// Each of a Session's concurrent connections is classified by its own
/// outcome, never by whichever connection the relay met last (deep review
/// finding 577-5): the proxy refused one connection's tunnel and the
/// credentials of another's, and served a third's after them, yet the
/// first's response is still the proxy's, its tunnel failure no refusal of
/// a proxy that was down, and the second's failure `proxy_auth_failed`;
/// the third's are the site's.
///
/// Covers: `story:5-88`, `error:proxy_unavailable`, `error:proxy_auth_failed`
#[test]
fn each_concurrent_connection_is_classified_by_its_own_outcome() {
    use crate::egress_relay::serve::Met;
    let proxy = proxy("socks5://fwd:1080", None);
    let relayed = Some("goodfetch-relay; error=connection_refused");
    let tunnel = Answer::Failure {
        error: &NetError::TunnelRefused,
    };
    proxy.met_through_relay("down.example:80", Met::Unreachable);
    proxy.met_through_relay("refused.example:80", Met::CredentialsRefused);
    proxy.met_through_relay("served.example:80", Met::Reached);

    let classified = |url: &str| {
        (
            party(proxy.response(url, relayed)),
            proxy.refusal(url, tunnel, None),
            proxy
                .failure(url, &NetError::TunnelRefused)
                .map(|error| error.code().to_owned()),
        )
    };

    assert_eq!(
        [
            classified("http://down.example/"),
            classified("http://refused.example/"),
            classified("http://served.example/"),
        ],
        [
            (Party::Proxy, false, Some("proxy_unavailable".to_owned())),
            (Party::Proxy, true, Some("proxy_auth_failed".to_owned())),
            (Party::Site, true, Some("proxy_unavailable".to_owned())),
        ]
    );
}

/// Covers: `story:5-90`, `setting:proxy.bypass`
#[test]
fn a_bypassed_host_goes_around_the_proxy() {
    let proxy = proxy("http://fwd:3128", Some("intranet.example"));

    assert_eq!(
        (
            proxy.bypasses("https://intranet.example/"),
            proxy.bypasses("https://shop.example/")
        ),
        (true, false)
    );
}

/// The browser is handed each rule of `proxy.bypass` the engine reads, a
/// list split on semicolons included, so the two agree on what goes
/// around the proxy.
/// Covers: `story:5-90`, `setting:proxy.bypass`
#[test]
fn the_browser_takes_each_bypass_rule_the_engine_reads() {
    let proxy = proxy("http://fwd:3128", Some("a.example; .b.example, c.example"));

    assert_eq!(
        proxy.browser_bypass(),
        "a.example;*.b.example;c.example;<-loopback>"
    );
}

/// Covers: `story:5-90`
#[test]
fn a_tunnel_refused_is_a_refusal_of_a_proxy_without_a_relay() {
    let proxy = proxy("http://fwd:3128", None);

    assert!(proxy.refusal(
        "https://shop.example/",
        Answer::Failure {
            error: &NetError::TunnelRefused
        },
        None
    ));
}

/// Covers: `story:5-88`, `setting:proxy.username`, `setting:proxy.password`, `error:setting_invalid`
#[rstest]
#[case::both_fit(255, 255, None)]
#[case::a_long_username(256, 8, Some(PROXY_USERNAME.name))]
#[case::a_long_password(8, 256, Some(PROXY_PASSWORD.name))]
fn credentials_longer_than_socks5_carries_name_their_setting(
    #[case] username: usize,
    #[case] password: usize,
    #[case] expected: Option<&str>,
) {
    let password = SecretString::from("p".repeat(password));

    assert_eq!(
        too_long_for_socks5(&"u".repeat(username), Some(&password)).map(|setting| setting.name),
        expected
    );
}

/// Covers: `story:5-88`, `error:proxy_relay_unavailable`
#[test]
fn a_relay_that_cannot_open_raises_the_engines_own_code_never_the_proxy_code() {
    let server = ProxyServer::parse("socks5://exit.example:1080").unwrap();
    // Too many open files: the machine's failure, before any proxy.
    let error = std::io::Error::from_raw_os_error(24);

    let raised = relay_unavailable(&server, &error);

    assert_eq!(
        (
            raised.code(),
            raised.retryable(),
            raised.details().map(|details| details["proxy"].clone())
        ),
        (
            "proxy_relay_unavailable",
            true,
            Some(serde_json::json!("socks5://exit.example:1080"))
        )
    );
}

/// An address that stands for a public one.
const PUBLIC: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 31, 196, 1));

/// What the Session's open finds of the proxy at `server` when its host's
/// lookups answer `answers` in turn, `relayed` for a proxy behind the
/// loopback relay, under `egress.no_private_endpoints` when `refusing`; and
/// how many lookups it made.
fn opened_with(
    server: &str,
    relayed: bool,
    refusing: bool,
    answers: Vec<Option<Vec<IpAddr>>>,
) -> (Result<Vec<IpAddr>, String>, usize) {
    let server = ProxyServer::parse(server).unwrap();
    let port = server.port;
    let answers = RefCell::new(VecDeque::from(answers));
    let made = Cell::new(0);
    let lookup = || {
        made.set(made.get() + 1);
        let answer = answers.borrow_mut().pop_front().flatten();
        std::future::ready(answer.map(|addresses| {
            addresses
                .into_iter()
                .map(|address| SocketAddr::new(address, port))
                .collect()
        }))
    };

    let found = goodfetch_test_support::runtime().block_on(proxy_addresses(
        &server,
        EndpointPolicy::new(refusing),
        relayed,
        lookup,
    ));

    (
        found
            .map(|addresses| addresses.iter().map(SocketAddr::ip).collect())
            .map_err(|error| error.code().to_owned()),
        made.get(),
    )
}

/// The Session's open looks its proxy's host up once and judges that
/// answer, and the loopback relay is given only the addresses judged (deep
/// review findings 577-1, 564-3 and 599-13): a name that answers a public
/// address, then a private one, reaches the relay as the public one; under
/// `egress.no_private_endpoints` a lookup that fails refuses the open,
/// relayed or not, while with the switch off a proxy the browser reaches
/// itself is left to its connection.
///
/// Covers: `story:4-16`, `setting:egress.no_private_endpoints`, `error:egress_refused`, `error:proxy_unavailable`
#[rstest]
#[case::a_rebinding_answer(
    true,
    true,
    vec![Some(vec![PUBLIC]), Some(vec![Ipv4Addr::LOCALHOST.into()])],
    Ok(vec![PUBLIC]),
)]
#[case::a_failed_lookup_then_a_private_answer(
    true,
    true,
    vec![None, Some(vec![Ipv4Addr::LOCALHOST.into()])],
    Err("proxy_unavailable"),
)]
#[case::a_failed_lookup_of_a_proxy_the_browser_reaches(
    false,
    true,
    vec![None, Some(vec![Ipv4Addr::LOCALHOST.into()])],
    Err("proxy_unavailable"),
)]
#[case::a_failed_lookup_with_the_switch_off(false, false, vec![None], Ok(vec![]))]
#[case::a_private_answer(
    true,
    true,
    vec![Some(vec![Ipv4Addr::LOCALHOST.into()])],
    Err("egress_refused"),
)]
fn the_open_judges_one_lookup_and_the_relay_dials_only_its_judged_addresses(
    #[case] relayed: bool,
    #[case] refusing: bool,
    #[case] answers: Vec<Option<Vec<IpAddr>>>,
    #[case] expected: Result<Vec<IpAddr>, &str>,
) {
    let opened = opened_with("socks5://px.ssrf.test:1080", relayed, refusing, answers);

    assert_eq!(opened, (expected.map_err(str::to_owned), 1));
}

/// The Session's proxy at its open, the layer `session_proxy` of the SSRF
/// case table (ADR 0067): `case`'s URL as the proxy's, its lookups answered
/// in turn, one open for each of its fetches, each judged under
/// `egress.no_private_endpoints` when `refusing`; its connections are the
/// addresses the loopback relay is given to connect to.
fn session_proxy_case(case: &SsrfCase, refusing: bool) -> Outcome {
    let Some((host, port)) = url::Url::parse(&case.url)
        .ok()
        .and_then(|url| Some((url.host_str()?.to_owned(), url.port_or_known_default()?)))
    else {
        return Outcome::default();
    };
    let Ok(server) = ProxyServer::parse(&format!("socks5://{host}:{port}")) else {
        return Outcome::default();
    };
    let mut lookups: VecDeque<Vec<IpAddr>> = case
        .lookups
        .iter()
        .map(|lookup| {
            lookup
                .answers
                .iter()
                .map(|answer| match answer {
                    goodfetch_test_support::Answer::Public => PUBLIC,
                    goodfetch_test_support::Answer::Address(address) => *address,
                })
                .collect()
        })
        .collect();
    let literal = server.host.parse::<IpAddr>().ok();
    let mut outcome = Outcome::default();
    for _ in 0..case.fetches {
        let lookup = || {
            let answer = literal
                .map(|address| vec![address])
                .or_else(|| lookups.pop_front());
            std::future::ready(answer.map(|addresses| {
                addresses
                    .into_iter()
                    .map(|address| SocketAddr::new(address, server.port))
                    .collect()
            }))
        };
        let found = goodfetch_test_support::runtime().block_on(proxy_addresses(
            &server,
            EndpointPolicy::new(refusing),
            true,
            lookup,
        ));
        outcome.refusal = match found {
            Ok(addresses) => {
                outcome
                    .connections
                    .extend(addresses.iter().map(SocketAddr::ip));
                None
            }
            Err(error) if error.code() == "egress_refused" => Some(Refusal::EgressRefused {
                rule: goodfetch_test_support::EgressRule::PrivateAddress,
            }),
            Err(_) => None,
        };
    }
    outcome
}

/// The table's Operator endpoint and rebinding cases, each URL the
/// Session's proxy's: refused under `egress.no_private_endpoints` before the
/// loopback relay is given an address that was not judged, a rebinding name
/// at the open after its answer changed, while the positive control, a
/// proxy on loopback with the switch off, is given its address.
///
/// Covers: `story:4-16`, `story:4-89`, `error:egress_refused`, `setting:egress.no_private_endpoints`
#[test]
fn every_operator_endpoint_case_of_the_ssrf_table_is_refused_at_the_sessions_open() {
    let runner = Runner::committed(
        "session_proxy",
        file!(),
        "every_operator_endpoint_case_of_the_ssrf_table_is_refused_at_the_sessions_open",
    )
    .unwrap();
    let controls = SsrfTable::parse(
        r#"
        [[cases]]
        name = "loopback_proxy_with_the_switch_off"
        family = "operator_endpoint"
        url = "http://127.0.0.1:1080/"
        route = { via = "operator_endpoint", kind = "proxy" }
        target = "127.0.0.1"
        refusal = { code = "egress_refused", rule = "private_address" }
        "#,
    )
    .unwrap();

    let result = runner.run(&controls.cases, PUBLIC, |case| {
        let control = case.name == "loopback_proxy_with_the_switch_off";
        session_proxy_case(case, !control)
    });

    assert!(
        runner
            .cases()
            .iter()
            .any(|case| case.name == "proxy_endpoint_that_rebinds"),
        "{:?}",
        runner.cases()
    );
    // A zone ID's URL is no proxy URL (`ProxyServer::parse` refuses it with
    // `setting_invalid`), so no Session opens with it and nothing is given
    // to the relay.
    assert_eq!(
        result.map_err(|failed| {
            let let_through: Vec<_> = failed
                .let_through
                .iter()
                .map(|miss| (miss.case.clone(), miss.refusal.clone(), miss.reached_target))
                .collect();
            (failed.no_control, failed.held, let_through)
        }),
        Err((false, Vec::new(), vec![("zone_id".to_owned(), None, false)]))
    );
}

/// `configured_driver` accepts `sticky_ip_lock = true` on `oxylabs` and refuses
/// it with `setting_invalid` on `bright_data`, `apify` and `list` (spec #4615,
/// ticket #4626).
///
/// Covers: `setting:proxy.providers`, `error:setting_invalid`
#[rstest]
#[case::oxylabs("oxylabs", true)]
#[case::bright_data("bright_data", false)]
#[case::apify("apify", false)]
#[case::list("list", false)]
fn configured_driver_refuses_sticky_ip_lock_on_unsupported_providers(
    #[case] name: &str,
    #[case] accepted: bool,
) {
    use goodfetch_engine::settings::{Layers, Values, resolve};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::settings::SettingsLayer;
    use serde_json::{Map, json};

    let entry = if name == "list" {
        json!({
            "servers": [{ "server": "http://203.0.113.7:3128", "kind": "datacenter" }],
            "sticky_ip_lock": true,
        })
    } else {
        json!({
            "username": "me",
            "password": "env:PROXY_PASSWORD",
            "sticky_ip_lock": true,
        })
    };
    let mut config = Map::new();
    config.insert(
        "proxy".to_owned(),
        json!({
            "providers": {
                name: entry,
            }
        }),
    );
    let user_configuration =
        Values::read(SettingsLayer::UserConfiguration, &config, Product::Collie).unwrap();
    let settings = resolve(
        &Layers {
            user_configuration,
            ..Layers::default()
        },
        Product::Collie,
        Product::Collie,
    )
    .unwrap();

    let opened = configured_driver(&settings, name);

    if accepted {
        assert!(opened.is_ok(), "expected {name} to accept sticky_ip_lock");
    } else {
        let err = opened.err().expect("expected setting_invalid");
        assert_eq!(err.code(), "setting_invalid");
        assert_eq!(
            err.details().and_then(|d| d.get("key")),
            Some(&json!("proxy.providers"))
        );
        assert!(
            err.message().contains("sticky_ip_lock"),
            "expected message to mention sticky_ip_lock, got: {}",
            err.message()
        );
    }
}

/// `parse_sdk_proxy_server` never leaks embedded userinfo from an invalid or
/// unknown-scheme URL into either the returned `CallError` message or its
/// `ProxyHandlerFailedDetails.exception_message` (spec #4615, ticket #4625).
///
/// Covers: `setting:proxy.server`
#[rstest]
#[case::unknown_tls_scheme("tls://alice:SUPER_SECRET_CANARY@proxy.example:8443")]
#[case::unknown_ftp_scheme("ftp://alice:SUPER_SECRET_CANARY@proxy.example:8443")]
#[case::missing_scheme("alice:SUPER_SECRET_CANARY@proxy.example:8443")]
#[case::https_scheme("https://alice:SUPER_SECRET_CANARY@proxy.example:8443")]
fn parse_sdk_proxy_server_never_leaks_embedded_credentials(#[case] raw: &str) {
    use goodfetch_engine::CallError;
    use goodfetch_protocol::plugin::kinds::{PROXY_HANDLER_FAILED, ProxyHandlerFailedDetails};

    let handler_failed = |reason: &str| {
        CallError::new(
            &PROXY_HANDLER_FAILED,
            format!("Proxy provider SDK handler `custom` failed: {reason}"),
            &ProxyHandlerFailedDetails {
                handler: "custom".to_owned(),
                exception_type: None,
                exception_message: Some(reason.to_owned()),
                exception_stack: None,
            },
        )
    };

    let err = parse_sdk_proxy_server("custom", raw, &handler_failed)
        .expect_err("URL carrying embedded credentials must be refused");
    let exception_message = err
        .details()
        .and_then(|d| d.get("exception_message"))
        .and_then(serde_json::Value::as_str)
        .expect("ProxyHandlerFailedDetails must carry exception_message");

    assert_eq!(err.code(), PROXY_HANDLER_FAILED.name);
    assert!(
        !err.message().contains("SUPER_SECRET_CANARY") && !err.message().contains("alice"),
        "CallError message leaked credentials: {}",
        err.message()
    );
    assert!(
        !exception_message.contains("SUPER_SECRET_CANARY") && !exception_message.contains("alice"),
        "exception_message leaked credentials: {exception_message}"
    );
}

/// Every proxy scheme yields an egress-relay [`Chain`] directly (issue #3753):
/// `https://` chains inside TLS (`tls = true`) as HTTP upstream, `http://`
/// chains in plain HTTP, and `socks5://` / `socks5h://` chain as SOCKS5.
///
/// Covers: `story:4-10`, `story:4-45`
#[rstest]
#[case::http("http://fwd.example:3128", "fwd.example", 3128, false, false)]
#[case::https("https://fwd.example:8443", "fwd.example", 8443, true, false)]
#[case::socks5("socks5://fwd.example:1080", "fwd.example", 1080, false, true)]
#[case::socks5h("socks5h://fwd.example:1080", "fwd.example", 1080, false, true)]
fn every_proxy_scheme_yields_a_relay_chain(
    #[case] server: &str,
    #[case] host: &str,
    #[case] port: u16,
    #[case] expect_tls: bool,
    #[case] expect_socks: bool,
) {
    use std::sync::Arc;

    use crate::egress_relay::Chain;
    use crate::egress_relay::serve::Upstream;

    let proxy = Arc::new(proxy(server, None));
    let chain: Chain = proxy.chain();

    assert_eq!(chain.address, (host.to_owned(), port));
    assert_eq!(chain.tls, expect_tls);
    assert_eq!(matches!(chain.upstream, Upstream::Socks5), expect_socks);
}

/// Hosted proxy `Debug` formatting and `proxy_auth_failed` error details
/// report the configured account username (or `None` for `apify`) instead of
/// the formatted sticky wire username so sticky session tokens never leak.
#[rstest]
#[case::bright_data("bright_data", Some("acct42"), Some("acct42"))]
#[case::oxylabs("oxylabs", Some("oxyacct"), Some("oxyacct"))]
#[case::apify("apify", None, None)]
fn hosted_proxy_debug_and_auth_failed_never_expose_sticky_session_token(
    #[case] provider_name: &str,
    #[case] account_username: Option<&str>,
    #[case] expected_reported: Option<&str>,
) {
    use std::sync::Arc;

    use goodfetch_engine::settings::{Layers, Values, resolve};
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::page::SessionId;
    use goodfetch_protocol::settings::SettingsLayer;
    use goodfetch_test_support::{TestEnv, runtime};
    use serde_json::{Value, json};

    use crate::live_run::LiveRun;
    use crate::proxy::{Opening, RunPowers};

    let sticky_canary = "stickycanary99887766";
    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start(&env).await;
        let run_case = async {
            let session_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
            let powers = RunPowers {
                identity: live.run.identity.starting_on(&session_owner),
                secrets: live.run.keys.secrets().clone(),
                politeness: live.run.politeness.clone(),
                charging: live.run.charging.clone(),
                refusals: live.run.engine.refusals(),
                plugins: Arc::clone(&live.run.plugins),
                trace: live.run.trace.clone(),
            };
            let mut provider_cfg = serde_json::Map::new();
            provider_cfg.insert("endpoint".to_owned(), json!("http://127.0.0.1:33335"));
            if let Some(username) = account_username {
                provider_cfg.insert("username".to_owned(), json!(username));
            }
            let Value::Object(user_map) = json!({
                "proxy": {
                    "providers": { provider_name: Value::Object(provider_cfg) },
                },
            }) else {
                unreachable!()
            };
            let Value::Object(run_map) = json!({
                "proxy": { "provider": provider_name },
            }) else {
                unreachable!()
            };
            let layers = Layers {
                user_configuration: Values::read(
                    SettingsLayer::UserConfiguration,
                    &user_map,
                    Product::Collie,
                )
                .unwrap(),
                run: Values::read(SettingsLayer::Run, &run_map, Product::Collie).unwrap(),
                ..Layers::default()
            };
            let settings = resolve(&layers, Product::Collie, Product::Collie).unwrap();
            let opening = Opening {
                session: &SessionId("run.session-1".to_owned()),
                ordinal: 1,
                currencies: &[],
                proxy_kind: None,
            };
            let session_proxy =
                SessionProxy::open_with_sticky(&settings, &powers, &opening, Some(sticky_canary))
                    .await
                    .unwrap()
                    .expect("hosted provider opens a SessionProxy");
            assert!(
                session_proxy
                    .username
                    .as_deref()
                    .is_some_and(|u| u.contains(sticky_canary)),
                "fixture must embed sticky token in wire username: {:?}",
                session_proxy.username
            );

            let debug_text = format!("{session_proxy:?}");
            assert!(
                !debug_text.contains(sticky_canary),
                "SessionProxy Debug leaked sticky token: {debug_text}"
            );

            let err = session_proxy.auth_failed("https://shop.example/");
            assert_eq!(err.code(), "proxy_auth_failed");
            assert!(
                !err.message().contains(sticky_canary),
                "proxy_auth_failed message leaked sticky token: {}",
                err.message()
            );
            let details = err.details().expect("proxy_auth_failed details");
            assert_eq!(
                details.get("username").and_then(Value::as_str),
                expected_reported,
                "{details:?}"
            );
            let details_json = Value::Object(details.clone()).to_string();
            assert!(
                !details_json.contains(sticky_canary),
                "proxy_auth_failed details leaked sticky token: {details_json}"
            );

            drop(session_proxy);
            session_owner.stop().await;
        };

        tokio::select! {
            biased;
            () = run_case => {}
            () = &mut engine => panic!("engine ended before test finished"),
        }
        drop(live);
        engine.await;
    });
}

/// An SDK `proxy.acquire` handler returning an invalid proxy `server` URL
/// fails with `proxy_handler_failed` AND records a `TimelineKind::Handler`
/// step (`operation: "proxy.acquire"`, `outcome: "proxy_handler_failed"`).
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "unit test runs on the paused test Clock and seeded Entropy (ADR 0059)"
)]
fn sdk_proxy_invalid_server_url_records_timeline_handler_failure() {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::entropy::Entropy;
    use goodfetch_engine::home::{Home, RunStateLocation};
    use goodfetch_engine::metrics::Metrics;
    use goodfetch_engine::politeness::PolitenessOptions;
    use goodfetch_engine::run_state::RunStateOptions;
    use goodfetch_engine::run_trace::{TimelineRead, read_timeline};
    use goodfetch_engine::secrets::Keychain;
    use goodfetch_engine::tasks::BlockingPolicy;
    use goodfetch_engine::transport::{self, Network};
    use goodfetch_engine::{Channel, Composition, Dependencies, Engine, Identity};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::run_trace::TimelineKind;
    use goodfetch_test_support::{TestEnv, runtime};
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    use crate::blocks::NoBlocks;
    use crate::cdp::launch::Launcher;
    use crate::page_value::ProgramPages;
    use crate::pages::contribution_with;

    let env = TestEnv::new();
    let version = ProductVersion::parse("1.4.0").unwrap();
    let run_id = "sdk-proxy-bad-url";

    runtime().block_on(async {
        let launcher = Launcher::cdp_endpoint("ws://127.0.0.1:1/unused".to_owned(), None);
        let page_contrib =
            contribution_with((Vec::new(), launcher), ProgramPages, Arc::new(NoBlocks));
        let identity = Identity {
            product: Product::Collie,
            product_version: version.clone(),
            channel: Channel::CratesIo,
        };
        let composition = Composition::default()
            .with(goodfetch_engine::contribution())
            .with(page_contrib);
        let engine = Engine::new(identity, &composition)
            .unwrap()
            .with_metrics(Metrics::none());
        let (network, dialer) = transport::in_memory();

        let client_fut = async {
            let (reader, mut writer) = dialer.connect().await.unwrap().split();
            let mut lines = BufReader::new(reader).lines();
            let send = async |writer: &mut transport::ConnectionWriter, msg: Value| {
                let mut bytes = serde_json::to_vec(&msg).unwrap();
                bytes.push(b'\n');
                writer.write_all(&bytes).await.unwrap();
                writer.flush().await.unwrap();
            };

            send(
                &mut writer,
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "hello",
                    "params": {
                        "protocol_version": goodfetch_protocol::catalog::PROTOCOL_VERSION.to_string(),
                        "surface": "sdk_typescript",
                        "needs": "collie",
                        "product_version": "1.4.0",
                        "handlers": { "proxy": ["bad-sdk"] },
                    }
                }),
            )
            .await;
            let hello = serde_json::from_str::<Value>(&lines.next_line().await.unwrap().unwrap())
                .unwrap();
            assert!(hello.get("result").is_some(), "{hello}");

            send(
                &mut writer,
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "run.start",
                    "params": {
                        "run_id": run_id,
                        "settings": { "trace": { "keep": "always", "frame_interval": 0 } },
                    }
                }),
            )
            .await;
            let started = serde_json::from_str::<Value>(&lines.next_line().await.unwrap().unwrap())
                .unwrap();
            assert!(started.get("result").is_some(), "{started}");

            send(
                &mut writer,
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "run.new_session",
                    "params": {
                        "run_id": run_id,
                        "settings": { "proxy": { "provider": "bad-sdk" } },
                    }
                }),
            )
            .await;

            // Answer `proxy.acquire` with an invalid proxy server URL, then read the
            // `run.new_session` error reply.
            let session_reply = loop {
                let raw = lines.next_line().await.unwrap().unwrap();
                let msg: Value = serde_json::from_str(&raw).unwrap();
                if msg.get("method") == Some(&json!("proxy.acquire")) {
                    send(
                        &mut writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": msg["id"],
                            "result": { "server": "ftp://bad-proxy.example:8080" },
                        }),
                    )
                    .await;
                } else if msg.get("id") == Some(&json!(3)) {
                    break msg;
                }
            };
            assert_eq!(
                session_reply["error"]["data"]["code"],
                json!("proxy_handler_failed"),
                "{session_reply}"
            );

            send(
                &mut writer,
                json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": "run.finish",
                    "params": { "run_id": run_id },
                }),
            )
            .await;
            let finished =
                serde_json::from_str::<Value>(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert!(finished.get("result").is_some(), "{finished}");
            let _ = writer.shutdown().await;
        };

        let deps = Dependencies {
            environment: BTreeMap::new(),
            keychain: Keychain::absent(),
            home: Home::new(env.home().to_owned()),
            clock: Clock::paused(env.start_time()),
            entropy: Entropy::seeded(env.seed()),
            blocking: BlockingPolicy::Inline,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: PolitenessOptions::default(),
        };
        let (served, ()) = tokio::join!(engine.run_attached(Network::InMemory(network), deps), client_fut);
        served.unwrap();
    });

    let run_folder = Home::new(env.home().to_owned()).runs(&version).join(run_id);
    let timeline = read_timeline(TimelineRead {
        run_folder: &run_folder,
        indexed_segments: &[],
        no_trace: None,
        run_ended: true,
        after: None,
        limit: Some(50),
        kinds: Some(&[TimelineKind::Handler]),
    })
    .expect("read handler timeline");
    let step = timeline
        .steps
        .iter()
        .find(|s| s.operation.as_deref() == Some("proxy.acquire"))
        .unwrap_or_else(|| panic!("expected proxy.acquire handler step: {:?}", timeline.steps));
    assert_eq!(step.outcome.as_deref(), Some("proxy_handler_failed"));
    assert!(step.exception.is_some(), "expected exception: {step:?}");
}

#[test]
fn invalid_sticky_session_refusal_maps_to_setting_invalid() {
    use goodfetch_engine::settings::{Layers, resolve};
    use goodfetch_protocol::catalog::Product;

    let settings = resolve(&Layers::default(), Product::Collie, Product::Collie).unwrap();
    let err = super::refused(
        &settings,
        &crate::proxy_provider::Refusal::InvalidStickySession {
            provider: "bright_data".to_owned(),
        },
    );

    assert_eq!(err.code(), "setting_invalid");
    assert_eq!(
        err.details().and_then(|d| d.get("key")),
        Some(&serde_json::json!("proxy.provider"))
    );
}
