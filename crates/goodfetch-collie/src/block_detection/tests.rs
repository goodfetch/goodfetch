use std::collections::{BTreeMap, BTreeSet};

use goodfetch_page::Party;
use goodfetch_page::blocks::BlockClassifier;
use goodfetch_protocol::block::BlockCause;
use goodfetch_protocol::page::PageResponse;
use rstest::rstest;

use super::rules::{HeaderMarker, RULES, Source};
use super::{Classification, Detector, classify_headers, markers};

/// What `classify` reads of a response in unit tests.
struct Response<'a> {
    status: u16,
    headers: &'a [(&'a str, &'a str)],
    party: Party,
}

/// What `classify` reads of the document a response carries in unit tests.
struct Document<'a> {
    markup: &'a str,
}

/// Helper calling `classify_headers` with slice headers for unit tests.
fn classify(response: &Response<'_>, document: &Document<'_>) -> Option<Classification> {
    classify_headers(
        response.status,
        || response.headers.iter().copied(),
        response.party,
        document.markup,
    )
}

/// The headers the corpus's interstitial is served with.
const INTERSTITIAL_HEADERS: &[(&str, &str)] =
    &[("cf-mitigated", "challenge"), ("cache-control", "no-store")];

/// Each captured page of the Proving ground, with the status and headers it
/// was served with, classifies to the Block cause its corpus records by the
/// rule written for it; a page no rule decides, a vendor's script or widget
/// on an ordinary page among them, is no block. Stories 8-58 and 8-59 are
/// declared by the same corpus met by a Session in the engine
/// (`conformance/page/cases.toml`), since a unit test proves no story.
#[rstest]
#[case::challenge_header(403, INTERSTITIAL_HEADERS, include_str!("fixtures/interstitial.html"), Some((BlockCause::Challenge, "cloudflare_challenge")))]
#[case::interstitial_without_its_header(403, &[], include_str!("fixtures/interstitial.html"), Some((BlockCause::Challenge, "interstitial_challenge")))]
#[case::tier_move_challenge(403, &[], include_str!("fixtures/protection-challenge.html"), Some((BlockCause::Challenge, "interstitial_challenge")))]
#[case::press_and_hold(403, &[], include_str!("fixtures/press-and-hold.html"), Some((BlockCause::Captcha, "press_and_hold")))]
#[case::captcha(200, &[], include_str!("fixtures/captcha.html"), Some((BlockCause::Captcha, "captcha_widget")))]
#[case::cloudflare_block(403, &[("cache-control", "no-store")], include_str!("fixtures/cloudflare-block.html"), Some((BlockCause::IpBlock, "cloudflare_block")))]
#[case::incapsula_block(403, &[], include_str!("fixtures/incapsula-block.html"), Some((BlockCause::IpBlock, "incapsula_block")))]
#[case::incapsula_soft_block_200(200, &[], include_str!("fixtures/incapsula-block.html"), Some((BlockCause::IpBlock, "incapsula_block")))]
#[case::payment_required_402(402, &[], "<!doctype html><html><head><title>Payment required</title></head><body><h1>Payment required</h1></body></html>", Some((BlockCause::PaymentRequired, "payment_required")))]
#[case::datadome_captcha_header(403, &[("x-datadome", "protected")], "<!doctype html><html><body>Access restricted</body></html>", Some((BlockCause::Captcha, "datadome_captcha")))]
#[case::datadome_captcha_page(403, &[], "<!doctype html><html><head><title>DataDome</title></head><body><iframe src=\"https://geo.captcha-delivery.com/captcha/?initialCid=0000\"></iframe><script>var dd={\"rt\":\"c\"};</script></body></html>", Some((BlockCause::Captcha, "datadome_captcha_page")))]
#[case::aws_waf_challenge(202, &[("x-amzn-waf-action", "challenge")], "<!doctype html><html><body><script src=\"https://example.edge.sdk.awswaf.com/challenge.js\"></script></body></html>", Some((BlockCause::Challenge, "aws_waf_challenge")))]
#[case::aws_waf_captcha(405, &[("x-amzn-waf-action", "captcha")], "<!doctype html><html><body><div id=\"captcha-container\"></div></body></html>", Some((BlockCause::Captcha, "aws_waf_captcha")))]
#[case::akamai_checkpoint(428, &[], "<!doctype html><html><head><title>Challenge Validation</title></head><body><div id=\"sec-if-cpt-container\"><script src=\"/_sec/cp_challenge/sec-cpt.js\"></script></div></body></html>", Some((BlockCause::Challenge, "akamai_checkpoint")))]
#[case::akamai_block(403, &[], "<!doctype html><html><head><title>Access Denied</title></head><body><h1>Access Denied</h1><p>You don't have permission to access this resource. Reference&#32;&#35;18.00000000.0000000000.0000000</p><p>https://errors.edgesuite.net/18.00000000</p></body></html>", Some((BlockCause::IpBlock, "akamai_block")))]
#[case::kasada_challenge_header(429, &[("x-kpsdk-ct", "0000000000000000")], "<!doctype html><html><body></body></html>", Some((BlockCause::Challenge, "kasada_challenge")))]
#[case::vercel_botid_challenge_header(429, &[("x-vercel-mitigated", "challenge")], "<!doctype html><html><body></body></html>", Some((BlockCause::Challenge, "kasada_challenge")))]
#[case::kasada_challenge_page(429, &[], "<!doctype html><html><head><script src=\"/149e9513-01fa-4fb0-aad4-566afd725d1b/2d206a39-8ed7-437e-a3be-862e0f06eea3/ips.js?x-id=0\"></script></head><body></body></html>", Some((BlockCause::Challenge, "kasada_challenge_page")))]
#[case::anubis_challenge_200(200, &[], "<!doctype html><html><head><title>Making sure you're not a bot!</title><script src=\"/.within.website/x/cmd/anubis/static/js/main.mjs\"></script></head><body><h1>Making sure you're not a bot!</h1><p>Solving proof-of-work challenge...</p></body></html>", Some((BlockCause::Challenge, "anubis_challenge")))]
#[case::anubis_challenge_503(503, &[], "<!doctype html><html><head><title>Making sure you're not a bot!</title><script src=\"/.within.website/x/cmd/anubis/static/js/main.mjs\"></script></head><body><p>Proof-of-work check</p></body></html>", Some((BlockCause::Challenge, "anubis_challenge")))]
#[case::ddos_guard_challenge_503(503, &[], "<!doctype html><html><head><title>DDoS-Guard</title></head><body><h1>Checking your browser before accessing the site</h1><script src=\"https://check.ddos-guard.net/check.js\"></script></body></html>", Some((BlockCause::Challenge, "ddos_guard_challenge")))]
#[case::fastly_challenge_403(403, &[], "<!doctype html><html><head><title>Fastly Client Challenge</title></head><body><main id=\"fastly-client-challenge\"><p>Please wait while we verify your request.</p></main></body></html>", Some((BlockCause::Challenge, "fastly_challenge")))]
#[case::queue_it_redirect_302(302, &[("location", "https://shop.queue-it.net/?c=shop&e=release")], "", Some((BlockCause::RateLimit, "queue_it_redirect")))]
#[case::queue_it_waiting_room_200(200, &[], "<!doctype html><html><head><title>Queue-it Waiting Room</title></head><body><div id=\"queue-it-waiting-room\" data-queueit-waiting-room=\"true\"><p>Your number in line: 420</p></div></body></html>", Some((BlockCause::RateLimit, "queue_it_waiting_room")))]
#[case::sucuri_block(403, &[], include_str!("fixtures/sucuri-block.html"), Some((BlockCause::IpBlock, "sucuri_block")))]
#[case::ip_block(403, &[], include_str!("fixtures/ip-block.html"), Some((BlockCause::IpBlock, "ip_block_notice")))]
#[case::rate_limit(429, &[("retry-after", "120")], include_str!("fixtures/rate-limit.html"), Some((BlockCause::RateLimit, "too_many_requests")))]
#[case::vendor_script_only(200, &[], include_str!("fixtures/vendor-script.html"), None)]
#[case::passive_datadome_200(200, &[("x-datadome", "protected")], "<!doctype html><html><head><script src=\"https://js.datadome.co/tags.js\"></script></head><body><p>Normal storefront page</p></body></html>", None)]
#[case::passive_aws_waf_200(200, &[("x-amzn-waf-action", "challenge")], "<!doctype html><html><head><script src=\"https://example.edge.sdk.awswaf.com/aws-waf-integration.js\"></script></head><body><p>Normal page</p></body></html>", None)]
#[case::passive_akamai_200(200, &[("set-cookie", "_abck=abc; path=/")], "<!doctype html><html><head><script src=\"/akam/13/pixel.js\"></script></head><body><p>Normal article</p></body></html>", None)]
#[case::passive_kasada_200(200, &[("x-kpsdk-ct", "0000"), ("x-vercel-mitigated", "challenge")], "<!doctype html><html><head><script src=\"/149e9513-01fa-4fb0-aad4-566afd725d1b/2d206a39-8ed7-437e-a3be-862e0f06eea3/ips.js\"></script></head><body><p>Normal page</p></body></html>", None)]
#[case::passive_anubis_mention_200(200, &[], "<!doctype html><html><head><title>About Anubis</title></head><body><p>This article explains proof-of-work challenges and /.within.website/ docs.</p></body></html>", None)]
#[case::passive_ddos_guard_200(200, &[], "<!doctype html><html><head><title>Status</title></head><body><p>Protected by DDoS-Guard</p><script src=\"https://check.ddos-guard.net/check.js\"></script></body></html>", None)]
#[case::passive_fastly_cdn_headers_403(403, &[("x-served-by", "cache-cdg20742-CDG"), ("via", "1.1 varnish"), ("x-fastly-request-id", "0000")], "<!doctype html><html><head><title>Forbidden</title></head><body><h1>403 Forbidden</h1><p>You do not have access to this page.</p></body></html>", None)]
#[case::passive_queue_it_script_200(200, &[], "<!doctype html><html><head><script src=\"https://static.queue-it.net/script/queueclient.min.js\"></script></head><body><p>Store homepage with items in line with our catalog.</p></body></html>", None)]
#[case::captcha_widget_on_a_contact_form(200, &[], "<form><div class=\"g-recaptcha\"></div><button>Send</button></form>", None)]
#[case::captcha_widget_on_a_login_form(200, &[], "<h1>Sign in</h1><form action=\"/login\" method=\"post\"><input type=\"email\" name=\"email\"><input type=\"password\" name=\"password\"><p>Verify you are human</p><div class=\"g-recaptcha\"></div><button>Sign in</button></form>", None)]
#[case::ordinary_article(200, &[], include_str!("fixtures/article.html"), None)]
#[case::not_found(404, &[], include_str!("fixtures/not-found.html"), None)]
#[case::interstitial_words_served_as_content(200, &[], include_str!("fixtures/interstitial.html"), None)]
#[case::firewall_words_served_as_content(200, &[], include_str!("fixtures/sucuri-block.html"), None)]
fn a_captured_page_classifies_to_its_block_cause(
    #[case] status: u16,
    #[case] headers: &[(&str, &str)],
    #[case] markup: &str,
    #[case] expected: Option<(BlockCause, &str)>,
) {
    let classification = classify(
        &Response {
            status,
            headers,
            party: Party::Site,
        },
        &Document { markup },
    );

    assert_eq!(
        classification.map(|classification| (classification.cause, classification.evidence.rule)),
        expected
    );
}

/// The `Proxy-Status` field the Proving ground's forward proxy answers its
/// own 429 with, naming its error (RFC 9209).
const PROXY_REFUSAL: &[(&str, &str)] =
    &[("proxy-status", "proving-ground; error=http_request_error")];

/// The field of its 502 for a name its zone does not resolve.
const PROXY_DNS_ERROR: &[(&str, &str)] = &[("proxy-status", "proving-ground; error=dns_error")];

/// A proxy's own 429 or 502 is never a Block cause, even on a document a
/// rule would read, while the same status from the site, on the same page,
/// is the site's: its 429 is a rate limit, its 502 no block (ADRs 0053 and
/// 0127; ticket #871). Story 8-64 is declared where a Session meets the
/// proxy's answer, since a unit test proves no story.
#[rstest]
#[case::proxy_429(429, PROXY_REFUSAL, Party::Proxy, None)]
#[case::proxy_502(502, PROXY_DNS_ERROR, Party::Proxy, None)]
#[case::site_429(429, &[], Party::Site, Some((BlockCause::RateLimit, "too_many_requests")))]
#[case::site_502(502, &[], Party::Site, None)]
fn the_proxy_refusing_on_its_own_is_never_a_block_cause(
    #[case] status: u16,
    #[case] headers: &[(&str, &str)],
    #[case] party: Party,
    #[case] expected: Option<(BlockCause, &str)>,
) {
    let markup = include_str!("fixtures/rate-limit.html");

    let classification = classify(
        &Response {
            status,
            headers,
            party,
        },
        &Document { markup },
    );

    assert_eq!(
        classification.map(|classification| (classification.cause, classification.evidence.rule)),
        expected
    );
}

/// A classification's evidence names the rule, where it comes from, the
/// license it is used under and what it matched.
///
/// Covers: story:8-60
#[rstest]
#[case::goodfetchs_own(
    403,
    &[],
    include_str!("fixtures/interstitial.html"),
    ("interstitial_challenge", "Goodfetch, from the Proving ground's block-detection corpus", "MIT OR Apache-2.0", 403, vec![], vec!["just a moment", "javascript and cookies"])
)]
#[case::seeded_from_a_header(
    403,
    INTERSTITIAL_HEADERS,
    include_str!("fixtures/interstitial.html"),
    ("cloudflare_challenge", "Spider", "MIT", 403, vec![HeaderMarker { name: "cf-mitigated", value: "challenge" }], vec![])
)]
#[case::seeded_from_a_page(
    403,
    &[],
    include_str!("fixtures/incapsula-block.html"),
    ("incapsula_block", "wafw00f", "BSD-3-Clause", 403, vec![], vec!["request unsuccessful", "incapsula incident id"])
)]
fn a_classification_names_the_rule_its_source_and_license_and_what_it_matched(
    #[case] status: u16,
    #[case] headers: &[(&str, &str)],
    #[case] markup: &str,
    #[case] expected: (&str, &str, &str, u16, Vec<HeaderMarker>, Vec<&str>),
) {
    let classification = classify(
        &Response {
            status,
            headers,
            party: Party::Site,
        },
        &Document { markup },
    )
    .expect("the page is a block");

    let evidence = classification.evidence;
    assert_eq!(
        (
            evidence.rule,
            evidence.source,
            evidence.license,
            evidence.status,
            evidence.headers,
            evidence.markers
        ),
        expected
    );
}

/// The outside sources the rules name, with their licenses, are exactly the
/// inputs `third-party.toml` declares for the notice inventory: no rule's
/// source is missing from it, and it lists no source no rule uses.
///
/// Covers: story:8-60
#[test]
fn the_notice_inventory_declares_exactly_the_rules_outside_sources() {
    let declared: toml::Table =
        toml::from_str(include_str!("third-party.toml")).expect("third-party.toml is TOML");

    let named: BTreeSet<(&str, &str)> = RULES
        .iter()
        .filter_map(|rule| match rule.source {
            Source::Seeded(outside) => Some((outside.name, outside.license)),
            Source::Goodfetch => None,
        })
        .collect();

    let inputs: BTreeSet<(&str, &str)> = declared["input"]
        .as_array()
        .expect("inputs are an array")
        .iter()
        .map(|input| {
            (
                input["name"].as_str().expect("an input's name"),
                input["license"].as_str().expect("an input's license"),
            )
        })
        .collect();
    assert_eq!(named, inputs);
}

/// Every vendor `vendors.toml` counts as covered, which the watchlist job
/// opens no issue for, names at least one rule, and every rule it names
/// exists, so no vendor is counted covered without a rule.
///
/// Covers: story:8-61
#[test]
fn each_covered_vendor_names_rules_that_exist() {
    let file: toml::Table =
        toml::from_str(include_str!("vendors.toml")).expect("vendors.toml is TOML");
    let rules: BTreeSet<&str> = RULES.iter().map(|rule| rule.name).collect();

    for vendor in file["vendor"].as_array().expect("vendors are an array") {
        let name = vendor["name"].as_str().expect("a vendor's name");
        let named: Vec<&str> = vendor["rules"]
            .as_array()
            .expect("a vendor's rules")
            .iter()
            .map(|rule| rule.as_str().expect("a rule's name"))
            .collect();
        assert!(!named.is_empty(), "{name} names no rule");
        for rule in named {
            assert!(
                rules.contains(rule),
                "{name} names {rule}, which is no rule"
            );
        }
    }
}

/// `markers(status)` borrows a precomputed, sorted, deduplicated static slice
/// built once from `RULES`, returning the identical pointer across calls and
/// an empty slice for statuses with no document markers (ADR 0140's C4, case
/// C4-6, #3240).
#[test]
fn markers_returns_cached_sorted_static_slice_per_status() {
    let empty: &[&str] = &[];
    let first_200 = markers(200);
    let second_200 = Detector.markers(200);
    assert_ne!(first_200, empty);
    assert!(std::ptr::eq(first_200, second_200));
    assert!(first_200.windows(2).all(|pair| pair[0] < pair[1]));

    let first_403 = markers(403);
    let second_403 = Detector.markers(403);
    assert!(first_403.len() > first_200.len());
    assert!(std::ptr::eq(first_403, second_403));
    assert!(first_403.windows(2).all(|pair| pair[0] < pair[1]));

    assert_ne!(markers(429), empty);
    assert_eq!(markers(404), empty);
    assert_eq!(markers(502), empty);
}

/// `Detector::classify` matches mixed-case headers and markup lazily without
/// losing case-insensitive matching or `unless` guards (C4-6).
#[test]
fn detector_classify_handles_mixed_case_headers_and_markup() {
    let response = PageResponse {
        url: "https://site.test/blocked".to_owned(),
        status: 403,
        status_text: "Forbidden".to_owned(),
        headers: BTreeMap::from([("CF-Mitigated".to_owned(), "CHALLENGE".to_owned())]),
        encoding: None,
        request_id: "req-1".to_owned(),
        from_service_worker: false,
        redirect_chain: Vec::new(),
    };
    let block = Detector
        .classify(&response, Party::Site, "")
        .expect("mixed-case cf-mitigated header classifies as challenge");
    assert_eq!(block.cause, BlockCause::Challenge);
    assert_eq!(block.rule, "cloudflare_challenge");
    assert!(Detector.classify(&response, Party::Proxy, "").is_none());
}

/// Self-reloaded `200 OK` documents are never classified as an interstitial
/// challenge even when a Challenge rule matches `200` on explicit markers.
#[test]
fn self_reloaded_200_ok_is_never_classified_as_a_challenge() {
    let ok = PageResponse {
        url: "https://site.test/app".to_owned(),
        status: 200,
        status_text: "OK".to_owned(),
        headers: BTreeMap::new(),
        encoding: None,
        request_id: "req-200".to_owned(),
        from_service_worker: false,
        redirect_chain: Vec::new(),
    };
    assert!(Detector.classify_self_reloaded(&ok, Party::Site).is_none());
}

/// Every vendor added in spec #4614 is covered in `vendors.toml`, while
/// Yandex `SmartCaptcha` remains uncovered.
#[test]
fn vendor_catalog_covers_expanded_vendors_and_keeps_yandex_uncovered() {
    let file: toml::Table =
        toml::from_str(include_str!("vendors.toml")).expect("vendors.toml is TOML");
    let covered: BTreeSet<&str> = file["vendor"]
        .as_array()
        .expect("vendors are an array")
        .iter()
        .map(|entry| entry["name"].as_str().expect("vendor name"))
        .collect();
    let uncovered: BTreeSet<&str> = file["uncovered"]
        .as_array()
        .expect("uncovered is an array")
        .iter()
        .map(|entry| entry["name"].as_str().expect("uncovered vendor name"))
        .collect();

    for expected in [
        "DataDome",
        "AWS WAF Captcha",
        "Akamai Bot Manager",
        "Kasada",
        "Anubis",
        "DDoS-Guard",
        "Fastly",
        "Queue-it",
    ] {
        assert!(covered.contains(expected), "{expected} should be covered");
        assert!(
            !uncovered.contains(expected),
            "{expected} should not remain uncovered"
        );
    }
    assert!(uncovered.contains("Yandex SmartCaptcha"));
}

/// Vendor-specific Challenge and Captcha rules resolve to their canonical
/// vendor names for `filter_vendor_flagged` reporting (ADR 0047, #1065),
/// while vendor-neutral rules return `None`.
#[test]
fn detector_vendor_maps_vendor_rules_and_leaves_neutral_rules_none() {
    assert_eq!(Detector.vendor("cloudflare_challenge"), Some("Cloudflare"));
    assert_eq!(Detector.vendor("datadome_captcha"), Some("DataDome"));
    assert_eq!(Detector.vendor("datadome_captcha_page"), Some("DataDome"));
    assert_eq!(Detector.vendor("aws_waf_challenge"), Some("AWS WAF"));
    assert_eq!(Detector.vendor("aws_waf_captcha"), Some("AWS WAF"));
    assert_eq!(
        Detector.vendor("akamai_checkpoint"),
        Some("Akamai Bot Manager")
    );
    assert_eq!(Detector.vendor("kasada_challenge"), Some("Kasada"));
    assert_eq!(Detector.vendor("kasada_challenge_page"), Some("Kasada"));
    assert_eq!(Detector.vendor("anubis_challenge"), Some("Anubis"));
    assert_eq!(Detector.vendor("ddos_guard_challenge"), Some("DDoS-Guard"));
    assert_eq!(Detector.vendor("fastly_challenge"), Some("Fastly"));
    assert_eq!(Detector.vendor("press_and_hold"), Some("HUMAN"));
    assert_eq!(Detector.vendor("interstitial_challenge"), None);
    assert_eq!(Detector.vendor("captcha_widget"), None);
    assert_eq!(Detector.vendor("unknown_rule"), None);
}
