//! Unit tests and fuzz-seed replays for `state_import` (ADR 0056, ADR 0067;
//! ticket #735).

use goodfetch_protocol::settings::session_source::StateFileFormat;
use serde_json::json;

use super::{
    detect_format, filter_domains, parse_cdp_cookies, parse_cookie_header, parse_cookies_txt,
    parse_storage_state,
};

#[test]
fn detects_all_four_state_file_formats() {
    assert_eq!(
        detect_format(b"  {\"cookies\": [], \"origins\": []}"),
        StateFileFormat::StorageState
    );
    assert_eq!(
        detect_format(b"\n[{\"name\":\"s\",\"value\":\"1\",\"domain\":\"a.test\"}]"),
        StateFileFormat::CdpCookies
    );
    assert_eq!(
        detect_format(b"age-encryption.org/v1\n-> scrypt"),
        StateFileFormat::SessionExport
    );
    assert_eq!(
        detect_format(b"# Netscape HTTP Cookie File\n.a.test\tTRUE\t/\tTRUE\t0\ts\t1\n"),
        StateFileFormat::CookiesTxt
    );
}

/// Covers: story:5-64
#[test]
fn parses_playwright_1_64_storage_state_with_indexed_db_and_opfs() {
    let raw = serde_json::to_vec(&json!({
        "cookies": [{
            "name": "sid",
            "value": "tok-1",
            "domain": "shop.test",
            "path": "/",
            "expires": 1_900_000_000.0,
            "httpOnly": true,
            "secure": true,
            "sameSite": "Lax",
        }],
        "origins": [{
            "origin": "https://shop.test",
            "localStorage": [{ "name": "theme", "value": "dark" }],
            "indexedDB": [{ "name": "app", "version": 1, "stores": [] }],
            "opfs": [{ "path": "session.bin", "contentBase64": "AQID" }],
        }],
        "virtualAuthenticators": [{ "protocol": "ctap2" }],
    }))
    .unwrap();
    let imported = parse_storage_state(&raw).unwrap();
    assert_eq!(imported.cookies.len(), 1);
    assert_eq!(imported.cookies[0].name, "sid");
    assert!(imported.cookies[0].http_only);
    assert_eq!(imported.origins.len(), 1);
    assert_eq!(
        imported.origins[0].local_storage,
        vec![("theme".to_owned(), "dark".to_owned())]
    );
    assert!(imported.origins[0].indexed_db.is_some());
    assert!(imported.origins[0].opfs.is_some());
    assert!(
        imported.virtual_authenticators.is_some(),
        "virtualAuthenticators must be preserved (D29)"
    );
    let debug_state = format!("{imported:?}");
    assert!(
        !debug_state.contains("tok-1") && !debug_state.contains("dark"),
        "Debug output must redact plaintext values (D51): {debug_state}"
    );
    let debug_cookie = format!("{:?}", imported.cookies[0]);
    assert!(
        !debug_cookie.contains("tok-1"),
        "ImportedCookie Debug must redact cookie value: {debug_cookie}"
    );
    let carried = crate::cdp::carried::Carried::from_imported(imported);
    let debug_carried = format!("{carried:?}");
    assert!(
        !debug_carried.contains("tok-1") && !debug_carried.contains("dark"),
        "Carried Debug must redact values: {debug_carried}"
    );
    let exported_json = carried.to_storage_state_json().unwrap();
    assert!(
        exported_json.contains("\"virtualAuthenticators\""),
        "to_storage_state_json must round-trip virtualAuthenticators: {exported_json}"
    );
}

/// Covers: story:5-64
#[test]
fn parses_netscape_cookies_txt_and_cdp_cookie_array() {
    let txt = b"# Netscape HTTP Cookie File\n\
#HttpOnly_.auth.test\tTRUE\t/\tTRUE\t1900000000\tsid\tval1\n\
other.test\tFALSE\t/app\tFALSE\t0\tpref\tval2\n";
    let imported = parse_cookies_txt(txt).unwrap();
    assert_eq!(imported.cookies.len(), 2);
    assert!(imported.cookies[0].http_only);
    assert!(imported.cookies[0].secure);
    assert_eq!(imported.cookies[0].domain, ".auth.test");
    assert!(!imported.cookies[1].http_only);
    assert_eq!(imported.cookies[1].expires, None);

    let filtered = filter_domains(imported, &["auth.test".to_owned()]);
    assert_eq!(filtered.cookies.len(), 1);
    assert_eq!(filtered.cookies[0].name, "sid");

    let cdp = br#"[{"name":"c","value":"v","domain":"api.test","path":"/","httpOnly":false,"secure":true}]"#;
    let from_cdp = parse_cdp_cookies(cdp).unwrap();
    assert_eq!(from_cdp.cookies.len(), 1);
    assert_eq!(from_cdp.cookies[0].domain, "api.test");
}

/// Covers: story:5-65
#[test]
fn parses_cookie_header_for_one_domain_only() {
    let imported = parse_cookie_header("Cookie: sid=abc; theme=light", "shop.test").unwrap();
    assert_eq!(imported.cookies.len(), 2);
    assert!(imported.cookies.iter().all(|c| c.domain == "shop.test"));
    assert!(
        imported.cookies.iter().all(|c| !c.secure),
        "cookie_header must set secure: false so plain HTTP origins receive cookies (D7)"
    );
    assert_eq!(imported.cookies[0].name, "sid");
    assert_eq!(imported.cookies[0].value, "abc");
    assert!(parse_cookie_header("", "shop.test").is_err());
    assert!(parse_cookie_header("sid=abc", "").is_err());
}

#[test]
fn cookie_header_and_filter_domains_normalize_idn_and_reject_confusable_wildcards() {
    let idn = parse_cookie_header("sid=1", "Bücher.Test").unwrap();
    assert_eq!(idn.cookies[0].domain, "xn--bcher-kva.test");
    let idn_dot = parse_cookie_header("sid=1", ".Bücher.Test").unwrap();
    assert_eq!(idn_dot.cookies[0].domain, "xn--bcher-kva.test");

    let assert_rejected = |bad: &str| {
        assert!(
            parse_cookie_header("sid=1", bad).is_err(),
            "parse_cookie_header must reject `{bad}`"
        );
    };
    assert_rejected("＊");
    assert_rejected("evil.test;foo=bar");
    assert_rejected(" evil.test ");
    assert_rejected("..evil.test");
    assert_rejected("*");

    let raw = serde_json::to_vec(&json!({
        "cookies": [
            { "name": "u", "value": "1", "domain": ".Bücher.Test", "path": "/" },
            { "name": "p", "value": "2", "domain": "sub.xn--bcher-kva.test.", "path": "/" },
            { "name": "o", "value": "3", "domain": "other.test", "path": "/" }
        ],
        "origins": [
            { "origin": "https://sub.Bücher.Test.", "localStorage": [{ "name": "k", "value": "v" }] },
            { "origin": "https://other.test", "localStorage": [] }
        ]
    }))
    .unwrap();
    let imported = parse_storage_state(&raw).unwrap();

    // Unicode domain matches punycode + trailing-dot subdomain cookies and origins.
    let by_unicode = filter_domains(imported.clone(), &["Bücher.Test.".to_owned()]);
    let cookie_names: Vec<&str> = by_unicode.cookies.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(cookie_names, vec!["u", "p"]);
    assert_eq!(by_unicode.origins.len(), 1);

    // Punycode domain matches Unicode cookies and origins.
    let by_punycode = filter_domains(imported.clone(), &["xn--bcher-kva.test".to_owned()]);
    let puny_names: Vec<&str> = by_punycode
        .cookies
        .iter()
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(puny_names, vec!["u", "p"]);
    assert_eq!(by_punycode.origins.len(), 1);

    // Fullwidth star (`＊`) never acts as a wildcard; literal `*` does.
    let by_confusable = filter_domains(imported.clone(), &["＊".to_owned()]);
    assert_eq!(by_confusable.cookies, []);
    assert_eq!(by_confusable.origins, []);

    let by_star = filter_domains(imported, &["*".to_owned()]);
    assert_eq!(by_star.cookies.len(), 3);
    assert_eq!(by_star.origins.len(), 2);
}

/// B1-2: `state_import` parsers and `filter_domains` (including empty `domains`
/// and explicit `"*"`) must drop wildcard and invalid/non-LDH cookie and origin
/// hosts unconditionally so they never enter `Carried` or `SavedIdentityInfo`.
#[test]
fn state_import_drops_wildcard_and_invalid_hosts_unconditionally() {
    use goodfetch_protocol::formats::SESSION_EXPORT;
    use goodfetch_protocol::session_export::{
        ExportedCookie, ExportedOrigin, SessionExport, SessionValue,
    };

    let raw_storage = serde_json::to_vec(&json!({
        "cookies": [
            { "name": "ok", "value": "1", "domain": "orig.test", "path": "/" },
            { "name": "star", "value": "2", "domain": "*", "path": "/" },
            { "name": "bad_ldh", "value": "3", "domain": "my_sub.evil.test", "path": "/" },
            { "name": "fw_star", "value": "4", "domain": "＊", "path": "/" }
        ],
        "origins": [
            { "origin": "https://orig.test", "localStorage": [{ "name": "k", "value": "v" }] },
            { "origin": "https://*", "localStorage": [{ "name": "k", "value": "v" }] },
            { "origin": "https://my_sub.evil.test", "localStorage": [{ "name": "k", "value": "v" }] },
            { "origin": "https://evil.test..", "localStorage": [{ "name": "k", "value": "v" }] }
        ]
    }))
    .unwrap();
    let parsed = parse_storage_state(&raw_storage).unwrap();
    assert_eq!(
        parsed
            .cookies
            .iter()
            .map(|c| c.domain.as_str())
            .collect::<Vec<_>>(),
        vec!["orig.test"]
    );
    assert_eq!(
        parsed
            .origins
            .iter()
            .map(|o| o.origin.as_str())
            .collect::<Vec<_>>(),
        vec!["https://orig.test"]
    );

    // Direct `filter_domains` with empty slice or `"*"` still drops dirty
    // cookies and origins (e.g., from Chromium DB imports).
    let dirty = super::ImportedState {
        cookies: ["orig.test", "*", "my_sub.evil.test", "＊"]
            .into_iter()
            .map(|domain| super::ImportedCookie {
                name: "sid".to_owned(),
                value: "v".to_owned(),
                domain: domain.to_owned(),
                path: "/".to_owned(),
                expires: None,
                http_only: false,
                secure: false,
                same_site: None,
            })
            .collect(),
        origins: [
            "https://orig.test",
            "https://*",
            "https://my_sub.evil.test",
            "https://evil.test..",
        ]
        .into_iter()
        .map(|origin| super::ImportedOrigin {
            origin: origin.to_owned(),
            local_storage: vec![("k".to_owned(), "v".to_owned())],
            indexed_db: None,
            opfs: None,
        })
        .collect(),
        virtual_authenticators: None,
    };
    let assert_dirty_filtered = |filter: &[String]| {
        let kept = filter_domains(dirty.clone(), filter);
        assert_eq!(
            kept.cookies
                .iter()
                .map(|c| c.domain.as_str())
                .collect::<Vec<_>>(),
            vec!["orig.test"],
            "filter {filter:?} must drop wildcard/invalid cookies"
        );
        assert_eq!(
            kept.origins
                .iter()
                .map(|o| o.origin.as_str())
                .collect::<Vec<_>>(),
            vec!["https://orig.test"],
            "filter {filter:?} must drop wildcard/invalid origins"
        );
    };
    assert_dirty_filtered(&[]);
    assert_dirty_filtered(&["*".to_owned()]);

    let cdp_raw = serde_json::to_vec(&json!([
        { "name": "ok", "value": "1", "domain": "orig.test", "path": "/" },
        { "name": "star", "value": "2", "domain": "*", "path": "/" },
        { "name": "bad", "value": "3", "domain": "my_sub.evil.test", "path": "/" },
        { "name": "fw", "value": "4", "domain": "＊", "path": "/" }
    ]))
    .unwrap();
    let cdp_parsed = parse_cdp_cookies(&cdp_raw).unwrap();
    assert_eq!(
        cdp_parsed
            .cookies
            .iter()
            .map(|c| c.domain.as_str())
            .collect::<Vec<_>>(),
        vec!["orig.test"]
    );

    let txt = b"orig.test\tFALSE\t/\tFALSE\t0\tok\t1\n\
*\tFALSE\t/\tFALSE\t0\tstar\t2\n\
my_sub.evil.test\tFALSE\t/\tFALSE\t0\tbad\t3\n\
\xef\xbc\x8a\tFALSE\t/\tFALSE\t0\tfw\t4\n";
    let txt_parsed = parse_cookies_txt(txt).unwrap();
    assert_eq!(
        txt_parsed
            .cookies
            .iter()
            .map(|c| c.domain.as_str())
            .collect::<Vec<_>>(),
        vec!["orig.test"]
    );

    let export = SessionExport {
        format_version: SESSION_EXPORT.version,
        cookies: ["orig.test", "*", "my_sub.evil.test", "＊"]
            .into_iter()
            .map(|domain| ExportedCookie {
                name: "sid".to_owned(),
                value: SessionValue::new("v".to_owned()),
                domain: domain.to_owned(),
                path: "/".to_owned(),
                expires: None,
                http_only: false,
                secure: false,
                same_site: None,
            })
            .collect(),
        origins: vec![
            ExportedOrigin {
                origin: "https://orig.test".to_owned(),
                local_storage: Vec::new(),
                session_storage: Vec::new(),
            },
            ExportedOrigin {
                origin: "https://my_sub.evil.test".to_owned(),
                local_storage: Vec::new(),
                session_storage: Vec::new(),
            },
        ],
        identity: None,
    };
    let from_export = super::from_session_export(export);
    assert_eq!(
        from_export
            .cookies
            .iter()
            .map(|c| c.domain.as_str())
            .collect::<Vec<_>>(),
        vec!["orig.test"]
    );
    assert_eq!(
        from_export
            .origins
            .iter()
            .map(|o| o.origin.as_str())
            .collect::<Vec<_>>(),
        vec!["https://orig.test"]
    );
}

#[test]
fn cookie_header_missing_equals_redacts_raw_cookie_material() {
    let canary = "goodfetch-secret-cookie-token-never-echo";
    let error = parse_cookie_header(canary, "shop.test").unwrap_err();
    assert!(
        !error.to_string().contains(canary),
        "parse_cookie_header error must never echo raw cookie material: {error}"
    );
}

#[test]
fn parse_storage_state_error_redacts_raw_json_values() {
    let canary = "CANARY-STORAGE-STATE-LEAK-4939";
    let data_err =
        parse_storage_state(format!(r#"{{"cookies": "sid={canary}"}}"#).as_bytes()).unwrap_err();
    let data_msg = data_err.to_string();
    assert!(
        !data_msg.contains(canary) && !data_msg.contains("sid="),
        "parse_storage_state data error must never echo raw JSON strings: {data_msg}"
    );
    assert!(
        data_msg.starts_with("invalid Playwright storageState JSON: ")
            && data_msg.contains("line 1 column "),
        "parse_storage_state error should keep safe category and location: {data_msg}"
    );

    let syntax_err =
        parse_storage_state(format!(r#"{{"cookies": "sid={canary}""#).as_bytes()).unwrap_err();
    let syntax_msg = syntax_err.to_string();
    assert!(
        !syntax_msg.contains(canary) && !syntax_msg.contains("sid="),
        "parse_storage_state syntax/eof error must never echo raw JSON strings: {syntax_msg}"
    );
}

#[test]
fn parse_cdp_cookies_error_redacts_raw_json_values() {
    let canary = "CANARY-CDP-COOKIES-LEAK-4939";
    let data_err = parse_cdp_cookies(format!(r#"["sid={canary}"]"#).as_bytes()).unwrap_err();
    let data_msg = data_err.to_string();
    assert!(
        !data_msg.contains(canary) && !data_msg.contains("sid="),
        "parse_cdp_cookies data error must never echo raw JSON strings: {data_msg}"
    );
    assert!(
        data_msg.starts_with("invalid CDP Network.Cookie array: ")
            && data_msg.contains("line 1 column "),
        "parse_cdp_cookies error should keep safe category and location: {data_msg}"
    );

    let syntax_err = parse_cdp_cookies(format!(r#"["sid={canary}""#).as_bytes()).unwrap_err();
    let syntax_msg = syntax_err.to_string();
    assert!(
        !syntax_msg.contains(canary) && !syntax_msg.contains("sid="),
        "parse_cdp_cookies syntax/eof error must never echo raw JSON strings: {syntax_msg}"
    );
}

#[test]
fn session_export_preserves_post_2106_cookie_expiry() {
    use goodfetch_protocol::formats::SESSION_EXPORT;
    use goodfetch_protocol::session_export::{ExportedCookie, SessionExport, SessionValue};

    let far_future: i64 = 5_000_000_000; // year 2128 (> u32::MAX)
    let export = SessionExport {
        format_version: SESSION_EXPORT.version,
        cookies: vec![ExportedCookie {
            name: "long".to_owned(),
            value: SessionValue::new("secret-val".to_owned()),
            domain: "shop.test".to_owned(),
            path: "/".to_owned(),
            expires: Some(far_future),
            http_only: false,
            secure: true,
            same_site: None,
        }],
        origins: Vec::new(),
        identity: None,
    };
    let imported = super::from_session_export(export);
    assert_eq!(imported.cookies[0].expires, Some(5_000_000_000.0));
}

mod storage_state_fuzz {
    goodfetch_test_support::fuzz_replay!(super::super::fuzz_storage_state, "fuzz/storage_state");
}

mod cookies_txt_fuzz {
    goodfetch_test_support::fuzz_replay!(super::super::fuzz_cookies_txt, "fuzz/cookies_txt");
}
