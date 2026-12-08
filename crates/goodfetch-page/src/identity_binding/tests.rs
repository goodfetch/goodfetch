//! Unit tests for Saved identity stealth bindings (ADRs 0035 and 0089;
//! ticket #1042): exact Identity profile regeneration, version-field-only
//! refresh on a new browser major, sticky-session reuse, and Access mode /
//! proxy contradiction refusals (`saved_identity_mismatch`, `ProgramError`).
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use goodfetch_identity_profile::{Constraints, EngineFamily, ExitFacts, IdentitySeed, generate};
use goodfetch_protocol::page::identity::SAVED_IDENTITY_MISMATCH;
use goodfetch_protocol::page::proxy::ProxyKind;
use goodfetch_protocol::session_export::SavedProxyBinding;
use rstest::rstest;

use super::{
    check_access_mode, check_proxy_binding, describe_proxy, proxy_bindings_consistent,
    refresh_profile_for_browser, sticky_session_for,
};
use crate::access_mode::AccessMode;

fn binding(
    provider: Option<&str>,
    kind: Option<ProxyKind>,
    country: Option<&str>,
    server: Option<&str>,
    sticky: Option<&str>,
) -> SavedProxyBinding {
    SavedProxyBinding {
        server: server.map(str::to_owned),
        provider: provider.map(str::to_owned),
        country: country.map(str::to_owned),
        kind,
        sticky_session: sticky.map(str::to_owned),
    }
}

/// Regenerating an Identity profile from the saved seed yields the exact same
/// profile; refreshing for a new Chromium major updates ONLY the version
/// fields (user agent, `navigator.app_version`, client hints brands and full
/// versions, HTTP `user-agent` and `sec-ch-ua` headers, and `version`) while
/// leaving every other value unchanged.
///
/// Covers: story:8-52, story:8-53
#[test]
fn saved_seed_regenerates_exact_profile_and_new_major_refreshes_only_version_fields() {
    let constraints = Constraints::narrowed(EngineFamily::Chromium, &[], &[], &[])
        .expect("unnarrowed Chromium population is non-empty");
    let seed = IdentitySeed(0x4242_1042_0001);
    let first = generate(seed, &constraints, ExitFacts::default());
    let second = generate(seed, &constraints, ExitFacts::default());
    assert_eq!(
        first, second,
        "same seed must regenerate exact IdentityProfile"
    );

    let mut at_145 = first.clone();
    refresh_profile_for_browser(&mut at_145, Some("Chrome/145.0.7632.10"));
    assert_eq!(at_145.version.major(), 145);
    assert!(at_145.user_agent.contains("Chrome/145.0.0.0"));

    let mut at_156 = at_145.clone();
    refresh_profile_for_browser(&mut at_156, Some("HeadlessChrome/156.0.8078.4"));

    // Version fields updated to 156.
    assert_eq!(at_156.version.major(), 156);
    assert_eq!(at_156.version.full(), "156.0.8078.4");
    assert!(at_156.user_agent.contains("Chrome/156.0.0.0"));
    assert!(!at_156.user_agent.contains("145.0.0.0"));
    assert!(at_156.navigator.app_version.contains("Chrome/156.0.0.0"));

    let hints_145 = at_145
        .client_hints
        .as_ref()
        .expect("Chromium has client hints");
    let hints_156 = at_156
        .client_hints
        .as_ref()
        .expect("Chromium has client hints");
    assert_eq!(hints_156.ua_full_version, "156.0.8078.4");
    assert_ne!(hints_156.brands, hints_145.brands);
    assert_ne!(hints_156.full_version_list, hints_145.full_version_list);
    // Non-version client hints stay identical.
    assert_eq!(hints_156.mobile, hints_145.mobile);
    assert_eq!(hints_156.platform, hints_145.platform);
    assert_eq!(hints_156.platform_version, hints_145.platform_version);
    assert_eq!(hints_156.architecture, hints_145.architecture);
    assert_eq!(hints_156.bitness, hints_145.bitness);
    assert_eq!(hints_156.model, hints_145.model);

    // HTTP headers keep exact order and non-version values; only user-agent and sec-ch-ua change.
    let names_145: Vec<&str> = at_145
        .http
        .headers
        .iter()
        .map(|(k, _)| k.as_str())
        .collect();
    let names_156: Vec<&str> = at_156
        .http
        .headers
        .iter()
        .map(|(k, _)| k.as_str())
        .collect();
    assert_eq!(names_156, names_145);
    for ((k1, v1), (k2, v2)) in at_145.http.headers.iter().zip(&at_156.http.headers) {
        assert_eq!(k1, k2);
        match k1.as_str() {
            "user-agent" => {
                assert_eq!(v2, &at_156.user_agent);
                assert_ne!(v2, v1);
            }
            "sec-ch-ua" => {
                assert!(v2.contains("\"156\""));
                assert_ne!(v2, v1);
            }
            _ => assert_eq!(v2, v1, "non-version header `{k1}` must stay unchanged"),
        }
    }

    // Every non-version identity property stays identical.
    assert_eq!(at_156.family, at_145.family);
    assert_eq!(at_156.os, at_145.os);
    assert_eq!(at_156.device, at_145.device);
    assert_eq!(at_156.brand, at_145.brand);
    assert_eq!(at_156.screen, at_145.screen);
    assert_eq!(at_156.video_card, at_145.video_card);
    assert_eq!(at_156.exit, at_145.exit);
    assert_eq!(at_156.navigator.platform, at_145.navigator.platform);
    assert_eq!(at_156.navigator.vendor, at_145.navigator.vendor);
    assert_eq!(at_156.navigator.product_sub, at_145.navigator.product_sub);
    assert_eq!(at_156.navigator.oscpu, at_145.navigator.oscpu);
    assert_eq!(
        at_156.navigator.hardware_concurrency,
        at_145.navigator.hardware_concurrency
    );
    assert_eq!(
        at_156.navigator.device_memory,
        at_145.navigator.device_memory
    );
    assert_eq!(
        at_156.navigator.max_touch_points,
        at_145.navigator.max_touch_points
    );
    assert_eq!(at_156.navigator.languages, at_145.navigator.languages);
}

/// Access mode mismatch is refused with `saved_identity_mismatch`
/// (`ProgramError`, not retryable) naming both saved and requested modes.
///
/// Covers: story:8-54, error:saved_identity_mismatch
#[rstest]
#[case::stealth_saved_reused_as_standard("stealth", AccessMode::Standard)]
#[case::standard_saved_reused_as_stealth("standard", AccessMode::Stealth)]
#[case::stealth_saved_reused_as_identified("stealth", AccessMode::Identified)]
#[case::identified_saved_reused_as_standard("identified", AccessMode::Standard)]
fn access_mode_mismatch_returns_program_error_with_expected_and_actual(
    #[case] saved_mode: &str,
    #[case] requested: AccessMode,
) {
    assert_eq!(
        SAVED_IDENTITY_MISMATCH.group,
        goodfetch_protocol::catalog::ErrorGroup::Program
    );
    const {
        assert!(!SAVED_IDENTITY_MISMATCH.retryable);
    }

    let err = check_access_mode("portal", saved_mode, requested).unwrap_err();
    let payload = serde_json::to_value(err.to_error_object()).unwrap();
    assert_eq!(
        payload["code"],
        goodfetch_protocol::catalog::ErrorGroup::Program.json_rpc_class()
    );
    assert_eq!(payload["data"]["code"], "saved_identity_mismatch");
    assert_eq!(payload["data"]["retryable"], false);
    assert_eq!(payload["data"]["name"], "portal");
    assert_eq!(payload["data"]["field"], "access_mode");
    assert_eq!(payload["data"]["expected"], saved_mode);
    assert_eq!(payload["data"]["actual"], requested.as_str());
}

/// Proxy binding consistency accepts identical hosted provider/country/kind,
/// `list` country/kind across servers, and identical direct servers, and
/// refuses every contradiction with `saved_identity_mismatch` (`ProgramError`)
/// without leaking sticky tokens in details.
///
/// Covers: story:8-52, story:8-54, error:saved_identity_mismatch
#[rstest]
#[case::direct_matches_direct(None, None, true)]
#[case::direct_refuses_proxy(
    None,
    Some(binding(None, None, None, Some("http://127.0.0.1:8080"), None)),
    false
)]
#[case::proxy_refuses_direct(
    Some(binding(
        Some("oxylabs"),
        Some(ProxyKind::Residential),
        Some("US"),
        Some("http://pr.oxylabs.io:7777"),
        Some("deadbeef00112233")
    )),
    None,
    false
)]
#[case::hosted_same_provider_country_kind_matches(
    Some(binding(
        Some("oxylabs"),
        Some(ProxyKind::Residential),
        Some("US"),
        Some("http://pr.oxylabs.io:7777"),
        Some("deadbeef00112233")
    )),
    Some(binding(
        Some("oxylabs"),
        Some(ProxyKind::Residential),
        Some("US"),
        Some("http://pr.oxylabs.io:7777"),
        Some("deadbeef00112233")
    )),
    true
)]
#[case::hosted_different_country_refused(
    Some(binding(
        Some("oxylabs"),
        Some(ProxyKind::Residential),
        Some("US"),
        Some("http://pr.oxylabs.io:7777"),
        Some("deadbeef00112233")
    )),
    Some(binding(
        Some("oxylabs"),
        Some(ProxyKind::Residential),
        Some("DE"),
        Some("http://pr.oxylabs.io:7777"),
        Some("deadbeef00112233")
    )),
    false
)]
#[case::hosted_missing_country_refused(
    Some(binding(
        Some("oxylabs"),
        Some(ProxyKind::Residential),
        Some("US"),
        Some("http://pr.oxylabs.io:7777"),
        Some("deadbeef00112233")
    )),
    Some(binding(
        Some("oxylabs"),
        Some(ProxyKind::Residential),
        None,
        Some("http://pr.oxylabs.io:7777"),
        Some("deadbeef00112233")
    )),
    false
)]
#[case::hosted_added_country_refused(
    Some(binding(
        Some("oxylabs"),
        Some(ProxyKind::Residential),
        None,
        Some("http://pr.oxylabs.io:7777"),
        Some("deadbeef00112233")
    )),
    Some(binding(
        Some("oxylabs"),
        Some(ProxyKind::Residential),
        Some("FR"),
        Some("http://pr.oxylabs.io:7777"),
        Some("deadbeef00112233")
    )),
    false
)]
#[case::hosted_different_kind_refused(
    Some(binding(
        Some("bright_data"),
        Some(ProxyKind::Residential),
        Some("US"),
        Some("http://brd.superproxy.io:33335"),
        Some("deadbeef00112233")
    )),
    Some(binding(
        Some("bright_data"),
        Some(ProxyKind::Datacenter),
        Some("US"),
        Some("http://brd.superproxy.io:33335"),
        Some("deadbeef00112233")
    )),
    false
)]
#[case::hosted_different_provider_refused(
    Some(binding(
        Some("bright_data"),
        Some(ProxyKind::Residential),
        Some("US"),
        Some("http://brd.superproxy.io:33335"),
        Some("deadbeef00112233")
    )),
    Some(binding(
        Some("oxylabs"),
        Some(ProxyKind::Residential),
        Some("US"),
        Some("http://pr.oxylabs.io:7777"),
        Some("aabbccdd00112233")
    )),
    false
)]
#[case::hosted_vs_direct_server_refused(
    Some(binding(
        Some("oxylabs"),
        Some(ProxyKind::Residential),
        Some("US"),
        Some("http://pr.oxylabs.io:7777"),
        Some("deadbeef00112233")
    )),
    Some(binding(None, None, None, Some("http://127.0.0.1:8080"), None)),
    false
)]
#[case::list_same_country_and_kind_different_server_matches(
    Some(binding(
        Some("list"),
        Some(ProxyKind::Residential),
        Some("US"),
        Some("http://127.0.0.1:18081"),
        None
    )),
    Some(binding(
        Some("list"),
        Some(ProxyKind::Residential),
        Some("US"),
        Some("http://127.0.0.1:18082"),
        None
    )),
    true
)]
#[case::list_different_country_refused(
    Some(binding(
        Some("list"),
        Some(ProxyKind::Residential),
        Some("US"),
        Some("http://127.0.0.1:18081"),
        None
    )),
    Some(binding(
        Some("list"),
        Some(ProxyKind::Residential),
        Some("DE"),
        Some("http://127.0.0.1:18082"),
        None
    )),
    false
)]
#[case::direct_server_same_matches(
    Some(binding(None, None, None, Some("http://127.0.0.1:18080"), None)),
    Some(binding(None, None, None, Some("http://127.0.0.1:18080"), None)),
    true
)]
#[case::direct_server_different_refused(
    Some(binding(None, None, None, Some("http://127.0.0.1:18080"), None)),
    Some(binding(None, None, None, Some("http://127.0.0.1:18081"), None)),
    false
)]
fn proxy_binding_consistency_and_mismatch_details(
    #[case] expected: Option<SavedProxyBinding>,
    #[case] actual: Option<SavedProxyBinding>,
    #[case] should_pass: bool,
) {
    if let (Some(e), Some(a)) = (&expected, &actual) {
        assert_eq!(proxy_bindings_consistent(e, a), should_pass);
    }
    let result = check_proxy_binding("portal", expected.as_ref(), actual.as_ref());
    if should_pass {
        assert!(result.is_ok(), "expected pass, got {result:?}");
    } else {
        let err = result.unwrap_err();
        let payload = serde_json::to_value(err.to_error_object()).unwrap();
        assert_eq!(
            payload["code"],
            goodfetch_protocol::catalog::ErrorGroup::Program.json_rpc_class()
        );
        assert_eq!(payload["data"]["code"], "saved_identity_mismatch");
        assert_eq!(payload["data"]["retryable"], false);
        assert_eq!(payload["data"]["field"], "proxy");
        assert!(
            payload["data"]["expected"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "expected field missing in {payload}"
        );
        assert!(
            payload["data"]["actual"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "actual field missing in {payload}"
        );
        assert!(
            !payload.to_string().contains("deadbeef00112233"),
            "sticky token must never appear in error details: {payload}"
        );
    }
}

/// Sticky-session token is reused only when the configured provider matches
/// the Saved identity's provider, and `describe_proxy` omits sticky tokens.
///
/// Covers: story:8-52
#[test]
fn sticky_session_reused_only_for_matching_provider() {
    let saved = binding(
        Some("oxylabs"),
        Some(ProxyKind::Residential),
        Some("US"),
        Some("http://pr.oxylabs.io:7777"),
        Some("deadbeef00112233"),
    );
    assert_eq!(
        sticky_session_for(Some(&saved), Some("oxylabs")),
        Some("deadbeef00112233")
    );
    assert_eq!(sticky_session_for(Some(&saved), Some("bright_data")), None);
    assert_eq!(sticky_session_for(Some(&saved), None), None);
    assert_eq!(sticky_session_for(None, Some("oxylabs")), None);

    let summary = describe_proxy(&saved);
    assert!(summary.contains("provider=oxylabs"));
    assert!(summary.contains("kind=residential"));
    assert!(summary.contains("country=US"));
    assert!(!summary.contains("deadbeef00112233"));
}
