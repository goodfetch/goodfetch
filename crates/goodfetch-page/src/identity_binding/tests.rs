//! Unit tests for Saved identity binding rules: deterministic regeneration
//! from seed + narrowing, browser-major version-field refresh, Access mode and
//! proxy binding consistency checks, and sticky-session reuse selection.

use goodfetch_engine::saved_identities::SavedIdentityNarrowing;
use goodfetch_identity_profile::{
    BrowserVersion, EngineFamily, IdentitySeed, refresh_version_fields,
};
use goodfetch_protocol::page::proxy::ProxyKind;
use goodfetch_protocol::session_export::SavedProxyBinding;
use rstest::rstest;

use super::{
    check_access_mode, check_proxy_binding, regenerate_from_saved, sticky_session_for_reuse,
};
use crate::access_mode::{AccessMode, HOST_OS};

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

#[test]
fn regenerating_from_seed_and_saved_narrowing_reproduces_identical_profile() {
    let saved = SavedIdentityNarrowing {
        os: vec![HOST_OS.to_owned()],
        device: vec!["desktop".to_owned()],
        brand: vec!["chrome".to_owned()],
    };
    let first = regenerate_from_saved(IdentitySeed(42), EngineFamily::Chromium, &saved).unwrap();
    let second = regenerate_from_saved(IdentitySeed(42), EngineFamily::Chromium, &saved).unwrap();

    assert_eq!(first, second);
    assert_eq!(first.os.as_str(), HOST_OS);
    assert_eq!(first.device.as_str(), "desktop");
    assert_eq!(first.brand.as_str(), "chrome");
}

#[test]
fn refresh_version_fields_updates_only_version_fields_on_new_major() {
    let saved = SavedIdentityNarrowing {
        os: vec![HOST_OS.to_owned()],
        device: vec!["desktop".to_owned()],
        brand: vec!["chrome".to_owned()],
    };
    let original = regenerate_from_saved(IdentitySeed(7), EngineFamily::Chromium, &saved).unwrap();
    let mut refreshed = original.clone();
    let target = BrowserVersion::parse("145.0.7500.12").unwrap();

    refresh_version_fields(&mut refreshed, target.clone());

    assert_eq!(refreshed.version, target);
    assert!(refreshed.user_agent.contains("Chrome/145.0.0.0"));
    assert!(refreshed.navigator.app_version.contains("Chrome/145.0.0.0"));
    if let Some(hints) = &refreshed.client_hints {
        assert_eq!(hints.ua_full_version, "145.0.7500.12");
        assert!(
            hints
                .brands
                .iter()
                .any(|entry| entry.brand == "Chromium" && entry.version == "145")
        );
        assert!(
            hints
                .full_version_list
                .iter()
                .any(|entry| entry.brand == "Chromium" && entry.version == "145.0.7500.12")
        );
    }
    let ua_header = refreshed
        .http
        .headers
        .iter()
        .find(|(name, _)| name == "user-agent")
        .map(|(_, value)| value.as_str());
    assert_eq!(ua_header, Some(refreshed.user_agent.as_str()));
    let sec_ch_ua = refreshed
        .http
        .headers
        .iter()
        .find(|(name, _)| name == "sec-ch-ua")
        .map(|(_, value)| value.as_str());
    if let Some(value) = sec_ch_ua {
        assert!(value.contains("145"), "sec-ch-ua should update: {value}");
    }

    // Non-version fields stay identical to the originally drawn profile.
    assert_eq!(refreshed.family, original.family);
    assert_eq!(refreshed.os, original.os);
    assert_eq!(refreshed.device, original.device);
    assert_eq!(refreshed.brand, original.brand);
    assert_eq!(refreshed.navigator.platform, original.navigator.platform);
    assert_eq!(refreshed.navigator.vendor, original.navigator.vendor);
    assert_eq!(
        refreshed.navigator.hardware_concurrency,
        original.navigator.hardware_concurrency
    );
    assert_eq!(
        refreshed.navigator.device_memory,
        original.navigator.device_memory
    );
    assert_eq!(
        refreshed.navigator.max_touch_points,
        original.navigator.max_touch_points
    );
    assert_eq!(refreshed.navigator.languages, original.navigator.languages);
    assert_eq!(refreshed.screen, original.screen);
    assert_eq!(refreshed.video_card, original.video_card);
    assert_eq!(refreshed.exit, original.exit);
}

#[rstest]
#[case::standard_matches("standard", AccessMode::Standard, true)]
#[case::stealth_matches("stealth", AccessMode::Stealth, true)]
#[case::identified_matches("identified", AccessMode::Identified, true)]
#[case::standard_vs_stealth("standard", AccessMode::Stealth, false)]
#[case::standard_vs_identified("standard", AccessMode::Identified, false)]
#[case::stealth_vs_standard("stealth", AccessMode::Standard, false)]
#[case::stealth_vs_identified("stealth", AccessMode::Identified, false)]
#[case::identified_vs_standard("identified", AccessMode::Standard, false)]
#[case::identified_vs_stealth("identified", AccessMode::Stealth, false)]
fn access_mode_binding_check_enforces_exact_match(
    #[case] saved_mode: &str,
    #[case] requested: AccessMode,
    #[case] ok: bool,
) {
    let result = check_access_mode("acct", saved_mode, requested);
    if ok {
        assert!(result.is_ok(), "{result:?}");
    } else {
        let error = result.unwrap_err();
        assert_eq!(error.code(), "saved_identity_mismatch");
        assert_eq!(
            error.to_error_object().code,
            goodfetch_protocol::catalog::ErrorGroup::Program.json_rpc_class()
        );
        let details = error.details().unwrap();
        assert_eq!(details["name"], "acct");
        assert_eq!(details["field"], "access_mode");
        assert_eq!(details["expected"], saved_mode);
        assert_eq!(details["actual"], requested.as_str());
    }
}

#[rstest]
#[case::direct_matches_direct(None, None, true)]
#[case::direct_refuses_proxy(
    None,
    Some(binding(Some("http://127.0.0.1:8080"), None, None, None, None)),
    false
)]
#[case::proxy_refuses_direct(
    Some(binding(Some("http://127.0.0.1:8080"), None, None, None, None)),
    None,
    false
)]
#[case::hosted_sticky_matches_exact_with_case_insensitive_country(
    Some(binding(
        Some("http://brd:33335"),
        Some("bright_data"),
        Some("US"),
        Some(ProxyKind::Residential),
        Some("tok1")
    )),
    Some(binding(
        Some("http://brd:33335"),
        Some("bright_data"),
        Some("us"),
        Some(ProxyKind::Residential),
        Some("tok1")
    )),
    true
)]
#[case::hosted_sticky_refuses_different_token(
    Some(binding(
        Some("http://brd:33335"),
        Some("bright_data"),
        Some("US"),
        Some(ProxyKind::Residential),
        Some("tok1")
    )),
    Some(binding(
        Some("http://brd:33335"),
        Some("bright_data"),
        Some("US"),
        Some(ProxyKind::Residential),
        Some("tok2")
    )),
    false
)]
#[case::hosted_sticky_refuses_missing_token(
    Some(binding(
        Some("http://brd:33335"),
        Some("bright_data"),
        Some("US"),
        Some(ProxyKind::Residential),
        Some("tok1")
    )),
    Some(binding(
        Some("http://brd:33335"),
        Some("bright_data"),
        Some("US"),
        Some(ProxyKind::Residential),
        None
    )),
    false
)]
#[case::hosted_sticky_refuses_different_kind(
    Some(binding(
        Some("http://brd:33335"),
        Some("bright_data"),
        Some("US"),
        Some(ProxyKind::Residential),
        Some("tok1")
    )),
    Some(binding(
        Some("http://brd:33335"),
        Some("bright_data"),
        Some("US"),
        Some(ProxyKind::Datacenter),
        Some("tok1")
    )),
    false
)]
#[case::hosted_sticky_refuses_different_country(
    Some(binding(
        Some("http://brd:33335"),
        Some("bright_data"),
        Some("US"),
        Some(ProxyKind::Residential),
        Some("tok1")
    )),
    Some(binding(
        Some("http://brd:33335"),
        Some("bright_data"),
        Some("DE"),
        Some(ProxyKind::Residential),
        Some("tok1")
    )),
    false
)]
#[case::hosted_sticky_refuses_different_provider(
    Some(binding(
        Some("http://brd:33335"),
        Some("bright_data"),
        Some("US"),
        Some(ProxyKind::Residential),
        Some("tok1")
    )),
    Some(binding(
        Some("http://oxy:7777"),
        Some("oxylabs"),
        Some("US"),
        Some(ProxyKind::Residential),
        Some("tok1")
    )),
    false
)]
#[case::hosted_refuses_raw_proxy_server(
    Some(binding(
        Some("http://127.0.0.1:8080"),
        Some("bright_data"),
        Some("US"),
        Some(ProxyKind::Residential),
        Some("tok1")
    )),
    Some(binding(Some("http://127.0.0.1:8080"), None, None, None, None)),
    false
)]
#[case::raw_proxy_server_refuses_provider(
    Some(binding(Some("http://127.0.0.1:8080"), None, None, None, None)),
    Some(binding(
        Some("http://127.0.0.1:8080"),
        Some("list"),
        Some("US"),
        Some(ProxyKind::Datacenter),
        None
    )),
    false
)]
#[case::list_matches_same_kind_and_country_across_servers(
    Some(binding(
        Some("http://127.0.0.1:3001"),
        Some("list"),
        Some("US"),
        Some(ProxyKind::Datacenter),
        None
    )),
    Some(binding(
        Some("http://127.0.0.1:3002"),
        Some("list"),
        Some("us"),
        Some(ProxyKind::Datacenter),
        None
    )),
    true
)]
#[case::list_refuses_different_kind(
    Some(binding(
        Some("http://127.0.0.1:3001"),
        Some("list"),
        Some("US"),
        Some(ProxyKind::Datacenter),
        None
    )),
    Some(binding(
        Some("http://127.0.0.1:3002"),
        Some("list"),
        Some("US"),
        Some(ProxyKind::Residential),
        None
    )),
    false
)]
#[case::list_refuses_different_country(
    Some(binding(
        Some("http://127.0.0.1:3001"),
        Some("list"),
        Some("US"),
        Some(ProxyKind::Datacenter),
        None
    )),
    Some(binding(
        Some("http://127.0.0.1:3002"),
        Some("list"),
        Some("DE"),
        Some(ProxyKind::Datacenter),
        None
    )),
    false
)]
#[case::list_refuses_missing_country(
    Some(binding(
        Some("http://127.0.0.1:3001"),
        Some("list"),
        Some("US"),
        Some(ProxyKind::Datacenter),
        None
    )),
    Some(binding(
        Some("http://127.0.0.1:3002"),
        Some("list"),
        None,
        Some(ProxyKind::Datacenter),
        None
    )),
    false
)]
#[case::direct_server_matches_exact_server(
    Some(binding(Some("http://127.0.0.1:8080"), None, None, None, None)),
    Some(binding(Some("http://127.0.0.1:8080"), None, None, None, None)),
    true
)]
#[case::direct_server_refuses_different_server(
    Some(binding(Some("http://127.0.0.1:8080"), None, None, None, None)),
    Some(binding(Some("http://127.0.0.1:9090"), None, None, None, None)),
    false
)]
#[case::import_country_and_kind_only_matches_hosted_provider(
    Some(binding(None, None, Some("US"), Some(ProxyKind::Residential), None)),
    Some(binding(
        Some("http://brd:33335"),
        Some("bright_data"),
        Some("us"),
        Some(ProxyKind::Residential),
        Some("tok1")
    )),
    true
)]
#[case::import_country_only_matches_list_provider(
    Some(binding(None, None, Some("DE"), None, None)),
    Some(binding(
        Some("http://127.0.0.1:3001"),
        Some("list"),
        Some("de"),
        Some(ProxyKind::Datacenter),
        None
    )),
    true
)]
#[case::import_kind_only_matches_provider(
    Some(binding(None, None, None, Some(ProxyKind::Residential), None)),
    Some(binding(
        Some("http://oxy:7777"),
        Some("oxylabs"),
        Some("US"),
        Some(ProxyKind::Residential),
        Some("tok1")
    )),
    true
)]
#[case::import_country_and_kind_only_refuses_wrong_kind(
    Some(binding(None, None, Some("US"), Some(ProxyKind::Residential), None)),
    Some(binding(
        Some("http://brd:33335"),
        Some("bright_data"),
        Some("US"),
        Some(ProxyKind::Datacenter),
        Some("tok1")
    )),
    false
)]
#[case::import_country_and_kind_only_refuses_wrong_country(
    Some(binding(None, None, Some("US"), Some(ProxyKind::Residential), None)),
    Some(binding(
        Some("http://brd:33335"),
        Some("bright_data"),
        Some("DE"),
        Some(ProxyKind::Residential),
        Some("tok1")
    )),
    false
)]
#[case::import_country_and_kind_only_refuses_missing_country(
    Some(binding(None, None, Some("US"), Some(ProxyKind::Residential), None)),
    Some(binding(
        Some("http://brd:33335"),
        Some("bright_data"),
        None,
        Some(ProxyKind::Residential),
        Some("tok1")
    )),
    false
)]
#[case::import_country_and_kind_only_refuses_raw_proxy_server(
    Some(binding(None, None, Some("US"), Some(ProxyKind::Residential), None)),
    Some(binding(Some("http://127.0.0.1:8080"), None, None, None, None)),
    false
)]
#[case::import_country_and_kind_only_refuses_direct(
    Some(binding(None, None, Some("US"), Some(ProxyKind::Residential), None)),
    None,
    false
)]
#[case::import_empty_binding_refuses_provider(
    Some(binding(None, None, None, None, None)),
    Some(binding(
        Some("http://brd:33335"),
        Some("bright_data"),
        Some("US"),
        Some(ProxyKind::Residential),
        Some("tok1")
    )),
    false
)]
#[case::hosted_refuses_invalid_expected_sticky_token(
    Some(binding(
        Some("http://brd:33335"),
        Some("bright_data"),
        Some("US"),
        Some(ProxyKind::Residential),
        Some("bad-token")
    )),
    Some(binding(
        Some("http://brd:33335"),
        Some("bright_data"),
        Some("US"),
        Some(ProxyKind::Residential),
        Some("bad-token")
    )),
    false
)]
fn proxy_binding_check_enforces_consistency_matrix(
    #[case] saved: Option<SavedProxyBinding>,
    #[case] actual: Option<SavedProxyBinding>,
    #[case] ok: bool,
) {
    let result = check_proxy_binding("acct", saved.as_ref(), actual.as_ref());
    if ok {
        assert!(result.is_ok(), "{result:?}");
    } else {
        let error = result.unwrap_err();
        assert_eq!(error.code(), "saved_identity_mismatch");
        assert_eq!(
            error.to_error_object().code,
            goodfetch_protocol::catalog::ErrorGroup::Program.json_rpc_class()
        );
        let details = error.details().unwrap();
        assert_eq!(details["name"], "acct");
        assert_eq!(details["field"], "proxy");
        assert!(details["expected"].is_string());
        assert!(details["actual"].is_string());
    }
}

#[rstest]
#[case::matching_hosted_provider(
    Some(binding(
        Some("http://brd:33335"),
        Some("bright_data"),
        Some("US"),
        Some(ProxyKind::Residential),
        Some("tok1")
    )),
    Some("bright_data"),
    Some("tok1")
)]
#[case::mismatched_provider(
    Some(binding(
        Some("http://brd:33335"),
        Some("bright_data"),
        Some("US"),
        Some(ProxyKind::Residential),
        Some("tok1")
    )),
    Some("oxylabs"),
    None
)]
#[case::direct_requested(
    Some(binding(
        Some("http://brd:33335"),
        Some("bright_data"),
        Some("US"),
        Some(ProxyKind::Residential),
        Some("tok1")
    )),
    None,
    None
)]
#[case::non_sticky_list(
    Some(binding(
        Some("http://127.0.0.1:3001"),
        Some("list"),
        Some("US"),
        Some(ProxyKind::Datacenter),
        None
    )),
    Some("list"),
    None
)]
#[case::no_saved_binding(None, Some("bright_data"), None)]
#[case::rejects_hyphen_injection(
    Some(binding(
        Some("http://brd:33335"),
        Some("bright_data"),
        Some("US"),
        Some(ProxyKind::Residential),
        Some("abc-zone-mobile")
    )),
    Some("bright_data"),
    None
)]
#[case::rejects_comma_injection(
    Some(binding(
        Some("http://proxy.apify.com:8000"),
        Some("apify"),
        Some("US"),
        Some(ProxyKind::Datacenter),
        Some("abc,groups-RESIDENTIAL")
    )),
    Some("apify"),
    None
)]
#[case::rejects_colon_basic_auth(
    Some(binding(
        Some("http://pr.oxylabs.io:7777"),
        Some("oxylabs"),
        Some("US"),
        Some(ProxyKind::Residential),
        Some("abc:pass")
    )),
    Some("oxylabs"),
    None
)]
#[case::rejects_crlf(
    Some(binding(
        Some("http://brd:33335"),
        Some("bright_data"),
        Some("US"),
        Some(ProxyKind::Residential),
        Some("abc\r\n")
    )),
    Some("bright_data"),
    None
)]
#[case::rejects_empty_token(
    Some(binding(
        Some("http://brd:33335"),
        Some("bright_data"),
        Some("US"),
        Some(ProxyKind::Residential),
        Some("")
    )),
    Some("bright_data"),
    None
)]
#[case::rejects_over_50_bytes(
    Some(binding(
        Some("http://brd:33335"),
        Some("bright_data"),
        Some("US"),
        Some(ProxyKind::Residential),
        Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
    )),
    Some("bright_data"),
    None
)]
fn sticky_session_for_reuse_selects_only_for_matching_provider(
    #[case] saved: Option<SavedProxyBinding>,
    #[case] requested_provider: Option<&str>,
    #[case] expected: Option<&str>,
) {
    assert_eq!(
        sticky_session_for_reuse(saved.as_ref(), requested_provider),
        expected
    );
}
