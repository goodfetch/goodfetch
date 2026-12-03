//! Unit tests for `identity_binding`: deterministic profile regeneration from
//! Saved identity seed, major-version refresh via `refresh_version_fields`,
//! Access mode & proxy mismatch refusals (`saved_identity_mismatch`), and
//! Lent-page Provenance marking (stories 8-52, 8-53, 8-54, 8-57).
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use goodfetch_identity_profile::{
    BrowserVersion, Constraints, EngineFamily, ExitFacts, IdentitySeed, generate,
};
use goodfetch_protocol::catalog::ErrorGroup;
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::page::identity::SAVED_IDENTITY_MISMATCH;
use goodfetch_protocol::page::proxy::ProxyKind;
use goodfetch_protocol::session_export::SavedProxyBinding;
use rstest::rstest;

use super::{
    SAVED_IDENTITY_REUSED_ACTION, check_access_mode, check_proxy_binding, provenance_reused,
    refresh_for_product,
};
use crate::access_mode::AccessMode;

fn chromium_constraints() -> Constraints {
    Constraints::narrowed(EngineFamily::Chromium, &[], &[], &[])
        .expect("unnarrowed Chromium population is non-empty")
}

/// Covers: story:8-52
#[test]
fn same_seed_regenerates_identical_identity_profile() {
    let constraints = chromium_constraints();
    let exit = ExitFacts {
        country: Some("FR".to_owned()),
        time_zone: Some("Europe/Paris".to_owned()),
        language: Some("fr-FR".to_owned()),
        ..ExitFacts::default()
    };
    let seed = IdentitySeed(0x0123_4567_89ab_cdef);

    let first = generate(seed, &constraints, exit.clone());
    let second = generate(seed, &constraints, exit);
    assert_eq!(first, second);
}

/// Covers: story:8-53
#[test]
fn new_browser_major_refreshes_only_version_fields_and_keeps_rest_fixed() {
    let constraints = chromium_constraints();
    let seed = IdentitySeed(0xdead_beef_cafe_1042);
    let saved = refresh_for_product(
        &generate(seed, &constraints, ExitFacts::default()),
        Some("HeadlessChrome/131.0.6778.85"),
    );
    let updated = refresh_for_product(&saved, Some("HeadlessChrome/136.0.7103.48"));

    // Version fields move to the current browser major.
    assert_eq!(
        updated.version,
        BrowserVersion::parse("136.0.7103.48").unwrap()
    );
    assert!(
        updated.user_agent.contains("136.0.0.0"),
        "{}",
        updated.user_agent
    );
    assert_ne!(updated.user_agent, saved.user_agent);
    assert!(
        updated.navigator.app_version.contains("136.0.0.0"),
        "{}",
        updated.navigator.app_version
    );

    let saved_hints = saved
        .client_hints
        .as_ref()
        .expect("Chromium has client hints");
    let updated_hints = updated
        .client_hints
        .as_ref()
        .expect("Chromium has client hints");
    assert_eq!(updated_hints.ua_full_version, "136.0.7103.48");
    assert_ne!(updated_hints.brands, saved_hints.brands);
    assert_ne!(
        updated_hints.full_version_list,
        saved_hints.full_version_list
    );
    // Non-version client hint fields stay identical.
    assert_eq!(updated_hints.mobile, saved_hints.mobile);
    assert_eq!(updated_hints.platform, saved_hints.platform);
    assert_eq!(updated_hints.platform_version, saved_hints.platform_version);
    assert_eq!(updated_hints.architecture, saved_hints.architecture);
    assert_eq!(updated_hints.bitness, saved_hints.bitness);
    assert_eq!(updated_hints.model, saved_hints.model);

    // HTTP profile updates user-agent and sec-ch-ua, leaving every other header intact.
    assert_eq!(
        header(&updated.http.headers, "user-agent"),
        Some(updated.user_agent.as_str())
    );
    assert_ne!(
        header(&updated.http.headers, "sec-ch-ua"),
        header(&saved.http.headers, "sec-ch-ua")
    );
    for (name, saved_val) in &saved.http.headers {
        if !matches!(name.as_str(), "user-agent" | "sec-ch-ua") {
            assert_eq!(
                header(&updated.http.headers, name),
                Some(saved_val.as_str()),
                "non-version HTTP header `{name}` changed on major update"
            );
        }
    }

    // Every non-version identity property stays fixed.
    assert_eq!(updated.family, saved.family);
    assert_eq!(updated.os, saved.os);
    assert_eq!(updated.device, saved.device);
    assert_eq!(updated.brand, saved.brand);
    assert_eq!(updated.screen, saved.screen);
    assert_eq!(updated.video_card, saved.video_card);
    assert_eq!(updated.exit, saved.exit);
    assert_eq!(updated.navigator.platform, saved.navigator.platform);
    assert_eq!(updated.navigator.vendor, saved.navigator.vendor);
    assert_eq!(updated.navigator.product_sub, saved.navigator.product_sub);
    assert_eq!(updated.navigator.oscpu, saved.navigator.oscpu);
    assert_eq!(
        updated.navigator.hardware_concurrency,
        saved.navigator.hardware_concurrency
    );
    assert_eq!(
        updated.navigator.device_memory,
        saved.navigator.device_memory
    );
    assert_eq!(
        updated.navigator.max_touch_points,
        saved.navigator.max_touch_points
    );
    assert_eq!(updated.navigator.languages, saved.navigator.languages);
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

fn binding(
    server: Option<&str>,
    provider: Option<&str>,
    country: Option<&str>,
    kind: Option<ProxyKind>,
    sticky_session: Option<&str>,
) -> SavedProxyBinding {
    SavedProxyBinding {
        server: server.map(str::to_owned),
        provider: provider.map(str::to_owned),
        country: country.map(str::to_owned),
        kind,
        sticky_session: sticky_session.map(str::to_owned),
    }
}

/// Covers: story:8-54, error:saved_identity_mismatch
#[test]
fn saved_identity_mismatch_is_non_retryable_program_error_with_expected_and_actual() {
    assert_eq!(SAVED_IDENTITY_MISMATCH.group, ErrorGroup::Program);
    const {
        assert!(!SAVED_IDENTITY_MISMATCH.retryable);
    }

    let err = check_access_mode("portal", "stealth", AccessMode::Standard).unwrap_err();
    assert_eq!(err.code(), "saved_identity_mismatch");
    let details = err.details().expect("mismatch carries details");
    assert_eq!(details["name"], "portal");
    assert_eq!(details["field"], "access_mode");
    assert_eq!(details["expected"], "stealth");
    assert_eq!(details["actual"], "standard");
}

/// Covers: story:8-54, error:saved_identity_mismatch
#[rstest]
#[case::direct_vs_proxy(
    None,
    Some(binding(Some("http://127.0.0.1:8080"), None, None, None, None)),
    false,
    "direct",
    "server=http://127.0.0.1:8080"
)]
#[case::proxy_vs_direct(
    Some(binding(Some("http://127.0.0.1:8080"), None, None, None, None)),
    None,
    false,
    "server=http://127.0.0.1:8080",
    "direct"
)]
#[case::different_provider(
    Some(binding(
        Some("http://p1:8000"),
        Some("bright_data"),
        Some("FR"),
        Some(ProxyKind::Residential),
        Some("s1")
    )),
    Some(binding(
        Some("http://p2:8000"),
        Some("oxylabs"),
        Some("FR"),
        Some(ProxyKind::Residential),
        Some("s2")
    )),
    false,
    "provider=bright_data, kind=residential, country=FR, server=http://p1:8000",
    "provider=oxylabs, kind=residential, country=FR, server=http://p2:8000"
)]
#[case::provider_vs_raw_server(
    Some(binding(
        Some("http://p1:8000"),
        Some("bright_data"),
        Some("FR"),
        Some(ProxyKind::Residential),
        Some("s1")
    )),
    Some(binding(Some("http://p1:8000"), None, None, None, None)),
    false,
    "provider=bright_data, kind=residential, country=FR, server=http://p1:8000",
    "server=http://p1:8000"
)]
#[case::different_country(
    Some(binding(
        Some("http://p1:8000"),
        Some("bright_data"),
        Some("FR"),
        Some(ProxyKind::Residential),
        Some("s1")
    )),
    Some(binding(
        Some("http://p1:8000"),
        Some("bright_data"),
        Some("DE"),
        Some(ProxyKind::Residential),
        Some("s1")
    )),
    false,
    "provider=bright_data, kind=residential, country=FR, server=http://p1:8000",
    "provider=bright_data, kind=residential, country=DE, server=http://p1:8000"
)]
#[case::different_kind(
    Some(binding(
        Some("http://p1:8000"),
        Some("bright_data"),
        Some("FR"),
        Some(ProxyKind::Residential),
        Some("s1")
    )),
    Some(binding(
        Some("http://p1:8000"),
        Some("bright_data"),
        Some("FR"),
        Some(ProxyKind::Datacenter),
        Some("s1")
    )),
    false,
    "provider=bright_data, kind=residential, country=FR, server=http://p1:8000",
    "provider=bright_data, kind=datacenter, country=FR, server=http://p1:8000"
)]
#[case::matching_provider_and_sticky(
    Some(binding(
        Some("http://p1:8000"),
        Some("bright_data"),
        Some("FR"),
        Some(ProxyKind::Residential),
        Some("s1")
    )),
    Some(binding(
        Some("http://p1:8000"),
        Some("bright_data"),
        Some("fr"),
        Some(ProxyKind::Residential),
        Some("s1")
    )),
    true,
    "",
    ""
)]
#[case::imported_country_and_kind_matched_by_provider(
    Some(binding(None, None, Some("FR"), Some(ProxyKind::Residential), None)),
    Some(binding(
        Some("http://p1:8000"),
        Some("bright_data"),
        Some("FR"),
        Some(ProxyKind::Residential),
        Some("s1")
    )),
    true,
    "",
    ""
)]
fn proxy_binding_consistency_enforces_exact_rules(
    #[case] saved: Option<SavedProxyBinding>,
    #[case] actual: Option<SavedProxyBinding>,
    #[case] allowed: bool,
    #[case] expected_desc: &str,
    #[case] actual_desc: &str,
) {
    let result = check_proxy_binding("portal", saved.as_ref(), actual.as_ref());
    if allowed {
        assert!(result.is_ok(), "expected consistent proxy, got {result:?}");
    } else {
        let err = result.unwrap_err();
        assert_eq!(err.code(), "saved_identity_mismatch");
        let details = err.details().expect("mismatch carries details");
        assert_eq!(details["field"], "proxy");
        assert_eq!(details["expected"], expected_desc);
        assert_eq!(details["actual"], actual_desc);
        // Sticky tokens never leak into error details.
        let serialized = serde_json::to_string(details).unwrap();
        assert!(!serialized.contains("s1"));
    }
}

/// Covers: story:8-57
#[test]
fn reused_provenance_records_was_lent_without_seed() {
    let mark = provenance_reused(&SessionId("s-2".to_owned()), "portal", "stealth", true);
    assert_eq!(mark["action"], SAVED_IDENTITY_REUSED_ACTION);
    assert_eq!(mark["session_id"], "s-2");
    assert_eq!(mark["name"], "portal");
    assert_eq!(mark["access_mode"], "stealth");
    assert_eq!(mark["was_lent"], true);
    assert_eq!(mark["runtime_previously_enabled"], true);
    assert!(mark.get("identity_seed").is_none());
}
