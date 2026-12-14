//! A Session's proxy settings as the catalog reads them: `proxy.country`'s
//! codes, and a Proxy provider's entry.

use rstest::rstest;
use serde_json::json;

use super::{
    PROXY_COUNTRY, PROXY_PROVIDER_SHAPE, ProxyProviderConfiguration, ProxyScheme, ProxyServer,
};

/// `proxy.country` takes only a code ISO 3166-1 assigns, in either case,
/// so a code that names no country is refused when the setting is read,
/// whatever the provider offers (deep review finding 599-3): `ZZ` and
/// `QQ` were never assigned, `EU` and `UK` are reserved without being
/// assigned.
///
/// Covers: `setting:proxy.country`
#[rstest]
#[case::us("US", true)]
#[case::lower_case_gb("gb", true)]
#[case::aland("AX", true)]
#[case::never_assigned("ZZ", false)]
#[case::user_assigned("QQ", false)]
#[case::reserved_eu("EU", false)]
#[case::reserved_uk("UK", false)]
#[case::three_letters("USA", false)]
fn proxy_country_takes_only_a_code_iso_3166_1_assigns(#[case] code: &str, #[case] taken: bool) {
    let checked = PROXY_COUNTRY.kind.check(&json!(code));

    assert_eq!(checked.is_ok(), taken, "{checked:?}");
}

/// A `zones` table names a Bright Data zone by proxy kind, as its customer
/// named it (O1 of the deep review, accepted by the owner on 2026-10-28;
/// finding 599-5): a zone name is letters, digits and `_`, since `-` parts
/// Bright Data's username, and a key names a proxy kind.
///
/// Covers: `setting:proxy.providers`
#[rstest]
#[case::by_kind(json!({ "residential": "residential_proxy1", "isp": "Isp2" }), None)]
#[case::an_unknown_kind(json!({ "cable": "cable1" }), Some("`cable`"))]
#[case::a_dash_in_its_name(json!({ "residential": "my-zone" }), Some("`my-zone`"))]
#[case::an_empty_name(json!({ "residential": "" }), Some("``"))]
#[case::not_a_table(json!("residential_proxy1"), Some("`zones`"))]
fn a_providers_zones_name_a_zone_by_proxy_kind(
    #[case] zones: serde_json::Value,
    #[case] refused: Option<&str>,
) {
    let entry = json!({ "username": "me", "password": "env:PROXY_PASSWORD", "zones": zones });

    let read = ProxyProviderConfiguration::read(&entry);

    assert_eq!(
        read.err()
            .map(|reason| refused.is_some_and(|named| reason.contains(named))),
        refused.map(|_| true)
    );
}

/// `proxy.providers.<name>.endpoint` and `list` `servers` accept `https://`
/// alongside `http://`, `socks5://` and `socks5h://` so Proxy provider
/// credentials traverse the network inside TLS, while `socks4://` stays
/// refused (spec #4615, ticket #4625).
///
/// Covers: `setting:proxy.providers`
#[rstest]
#[case::https_endpoint("https://pr.oxylabs.io:7777", Some(ProxyScheme::Https))]
#[case::http_endpoint("http://pr.oxylabs.io:7777", Some(ProxyScheme::Http))]
#[case::socks5_endpoint("socks5://pr.oxylabs.io:7777", Some(ProxyScheme::Socks5))]
#[case::socks5h_endpoint("socks5h://pr.oxylabs.io:7777", Some(ProxyScheme::Socks5h))]
#[case::socks4_endpoint("socks4://pr.oxylabs.io:7777", None)]
fn proxy_provider_endpoint_and_list_servers_accept_https_scheme(
    #[case] url: &str,
    #[case] expected: Option<ProxyScheme>,
) {
    let endpoint_entry = json!({
        "username": "me",
        "password": "env:PROXY_PASSWORD",
        "endpoint": url,
    });
    let list_entry = json!({
        "servers": [{ "server": url, "kind": "residential", "country": "US" }],
    });

    let read_endpoint = ProxyProviderConfiguration::read(&endpoint_entry);
    let read_list = ProxyProviderConfiguration::read(&list_entry);

    assert_eq!(
        read_endpoint
            .ok()
            .and_then(|config| config.endpoint.map(|server| server.scheme)),
        expected
    );
    assert_eq!(
        read_list.ok().and_then(|config| config
            .servers
            .into_iter()
            .next()
            .map(|s| s.server.scheme)),
        expected
    );
    if expected.is_some() {
        assert!((PROXY_PROVIDER_SHAPE.check)(&endpoint_entry).is_ok());
        assert!((PROXY_PROVIDER_SHAPE.check)(&list_entry).is_ok());
    }
    let schema = (PROXY_PROVIDER_SHAPE.schema)();
    let server_pattern =
        schema["properties"]["servers"]["items"]["properties"]["server"]["pattern"]
            .as_str()
            .expect("list server schema must carry a scheme pattern");
    assert!(
        server_pattern.contains("https?"),
        "expected list server schema pattern to accept https://, got `{server_pattern}`"
    );
}

/// `proxy.providers.<name>.sticky_ip_lock` is an optional boolean defaulting
/// to `false`, parsed by `ProxyProviderConfiguration::read` and exposed in
/// `PROXY_PROVIDER_SHAPE` (spec #4615, ticket #4626).
///
/// Covers: `setting:proxy.providers`
#[rstest]
#[case::omitted(json!({ "username": "me", "password": "env:PROXY_PASSWORD" }), Ok(false))]
#[case::null(json!({ "username": "me", "password": "env:PROXY_PASSWORD", "sticky_ip_lock": null }), Ok(false))]
#[case::explicit_false(json!({ "username": "me", "password": "env:PROXY_PASSWORD", "sticky_ip_lock": false }), Ok(false))]
#[case::explicit_true(json!({ "username": "me", "password": "env:PROXY_PASSWORD", "sticky_ip_lock": true }), Ok(true))]
#[case::string_refused(json!({ "username": "me", "password": "env:PROXY_PASSWORD", "sticky_ip_lock": "true" }), Err("`sticky_ip_lock`"))]
#[case::number_refused(json!({ "username": "me", "password": "env:PROXY_PASSWORD", "sticky_ip_lock": 1 }), Err("`sticky_ip_lock`"))]
fn a_providers_sticky_ip_lock_is_an_optional_boolean_defaulting_to_false(
    #[case] entry: serde_json::Value,
    #[case] expected: Result<bool, &str>,
) {
    let read = ProxyProviderConfiguration::read(&entry);

    match expected {
        Ok(expected_lock) => {
            let config = read.expect("valid sticky_ip_lock entry must parse");
            assert_eq!(config.sticky_ip_lock, expected_lock);
            assert!((PROXY_PROVIDER_SHAPE.check)(&entry).is_ok());
        }
        Err(expected_fragment) => {
            let err = read.expect_err("non-boolean sticky_ip_lock must be refused");
            assert!(
                err.contains(expected_fragment),
                "expected `{expected_fragment}` in error `{err}`"
            );
            assert!((PROXY_PROVIDER_SHAPE.check)(&entry).is_err());
        }
    }
    let schema = (PROXY_PROVIDER_SHAPE.schema)();
    let prop = &schema["properties"]["sticky_ip_lock"];
    assert_eq!(prop["type"], json!("boolean"));
    assert_eq!(prop["default"], json!(false));
}

/// Embedded userinfo in a proxy URL never leaks into `ProxyServer::parse`
/// errors, regardless of whether the scheme is valid, unknown, `socks4`, or
/// omitted (spec #4615, ticket #4625).
///
/// Covers: `setting:proxy.server`
#[rstest]
#[case::unknown_tls_scheme("tls://alice:SUPER_SECRET_CANARY@proxy.example:8443")]
#[case::unknown_ftp_scheme("ftp://alice:SUPER_SECRET_CANARY@proxy.example:8443")]
#[case::unknown_compound_scheme("https+tls://alice:SUPER_SECRET_CANARY@proxy.example:8443")]
#[case::missing_scheme("alice:SUPER_SECRET_CANARY@proxy.example:8443")]
#[case::socks4_scheme("socks4://alice:SUPER_SECRET_CANARY@proxy.example:1080")]
#[case::https_scheme("https://alice:SUPER_SECRET_CANARY@proxy.example:8443")]
#[case::http_scheme("http://alice:SUPER_SECRET_CANARY@proxy.example:3128")]
fn proxy_server_parse_never_leaks_embedded_credentials_in_error(#[case] raw: &str) {
    let err = ProxyServer::parse(raw).expect_err("URL carrying embedded credentials must fail");

    assert!(
        !err.contains("SUPER_SECRET_CANARY") && !err.contains("alice"),
        "error leaked embedded credentials for `{raw}`: `{err}`"
    );
    assert!(
        err.contains("proxy.username") && err.contains("proxy.password"),
        "expected credential guidance in error for `{raw}`, got `{err}`"
    );
}
