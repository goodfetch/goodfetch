//! Demand-for-payment classification (`payment_required`, ADRs 0045 and 0088;
//! ticket #712): classifies HTTP `402 Payment Required` and paywall redirects
//! (such as `TollBit`'s HTTP 3xx redirect to `tollbit.<domain>` or
//! `*.tollbit.com`) purely from the `PageResponse` metadata before generic
//! status-200 Challenge/CAPTCHA rules, adding zero document reads and zero
//! compilations on Shared path C4 (ADR 0140).

use goodfetch_page::Party;
use goodfetch_page::blocks::Block;
use goodfetch_protocol::block::BlockCause;
use goodfetch_protocol::page::PageResponse;

/// Rule name recorded for a paywall redirect (ADR 0045).
pub(super) const PAYWALL_REDIRECT_RULE: &str = "paywall_redirect";

/// Rule name recorded for an HTTP `402 Payment Required` response when no
/// static rule in `rules` matched first (ADRs 0045 and 0088).
pub(super) const PAYMENT_REQUIRED_RULE: &str = "payment_required";

/// Classifies a site's demand for payment from `response` metadata alone
/// (status, redirect chain, URL and `Location` header): never reads markup and
/// never classifies a proxy's own answer (`Party::Proxy`, ADR 0053).
pub(super) fn classify(response: &PageResponse, party: Party) -> Option<Block> {
    if party == Party::Proxy {
        return None;
    }
    if response.status == 402 {
        return Some(Block {
            cause: BlockCause::PaymentRequired,
            rule: PAYMENT_REQUIRED_RULE,
        });
    }
    if is_paywall_redirect(response) {
        return Some(Block {
            cause: BlockCause::PaymentRequired,
            rule: PAYWALL_REDIRECT_RULE,
        });
    }
    None
}

/// Whether `status` is an HTTP 3xx redirect status.
const fn is_http_redirect(status: u16) -> bool {
    status >= 300 && status < 400
}

/// Extracts the host component of an HTTP(S) or scheme-relative URL without
/// allocating, stripping userinfo, port and a single trailing FQDN dot.
fn url_host(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let after_slashes = if let Some(rest) = trimmed.strip_prefix("//") {
        rest
    } else {
        let (scheme, rest) = trimmed.split_once("://")?;
        if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")) {
            return None;
        }
        rest
    };
    let authority = after_slashes
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(after_slashes);
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    if host_port.is_empty() || host_port.starts_with('[') {
        return None;
    }
    let host = host_port.split_once(':').map_or(host_port, |(h, _)| h);
    let host = host.strip_suffix('.').unwrap_or(host);
    (!host.is_empty()).then_some(host)
}

/// Whether `host` is a paywall-redirect gateway host (`TollBit`'s Fastly
/// integration redirects to `tollbit.<domain>`, or `tollbit.com` /
/// `*.tollbit.com`; ADR 0045).
fn is_paywall_redirect_host(host: &str) -> bool {
    let bytes = host.as_bytes();
    host.eq_ignore_ascii_case("tollbit.com")
        || (bytes.len() > 12 && bytes[bytes.len() - 12..].eq_ignore_ascii_case(b".tollbit.com"))
        || (bytes.len() > 8 && bytes[..8].eq_ignore_ascii_case(b"tollbit."))
}

/// Whether `response` reached a paywall-redirect gateway via an HTTP 3xx
/// redirect from a non-paywall host (followed in `redirect_chain`, or
/// unfollowed in `Location`).
fn is_paywall_redirect(response: &PageResponse) -> bool {
    let final_host = url_host(&response.url);
    if final_host.is_some_and(is_paywall_redirect_host) {
        return response.redirect_chain.iter().any(|hop| {
            !hop.refresh
                && is_http_redirect(hop.status)
                && url_host(&hop.url).is_some_and(|host| !is_paywall_redirect_host(host))
        });
    }
    if is_http_redirect(response.status)
        && final_host.is_some_and(|host| !is_paywall_redirect_host(host))
    {
        return response
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("location"))
            .and_then(|(_, location)| url_host(location))
            .is_some_and(is_paywall_redirect_host);
    }
    false
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use goodfetch_page::Party;
    use goodfetch_page::blocks::BlockClassifier;
    use goodfetch_protocol::block::BlockCause;
    use goodfetch_protocol::page::{PageResponse, ResponseRedirect};
    use rstest::rstest;

    use super::{PAYMENT_REQUIRED_RULE, PAYWALL_REDIRECT_RULE};
    use crate::block_detection::{Detector, markers};

    fn response(
        url: &str,
        status: u16,
        headers: &[(&str, &str)],
        redirect_chain: Vec<ResponseRedirect>,
    ) -> PageResponse {
        PageResponse {
            url: url.to_owned(),
            status,
            status_text: String::new(),
            headers: headers
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect::<BTreeMap<_, _>>(),
            encoding: None,
            request_id: "req-1".to_owned(),
            from_service_worker: false,
            redirect_chain,
        }
    }

    fn http_hop(url: &str, status: u16) -> ResponseRedirect {
        ResponseRedirect {
            url: url.to_owned(),
            status,
            refresh: false,
        }
    }

    fn refresh_hop(url: &str) -> ResponseRedirect {
        ResponseRedirect {
            url: url.to_owned(),
            status: 200,
            refresh: true,
        }
    }

    #[rstest]
    #[case::site_402(Party::Site, Some((BlockCause::PaymentRequired, PAYMENT_REQUIRED_RULE)))]
    #[case::proxy_402(Party::Proxy, None)]
    fn http_402_classifies_only_for_the_site(
        #[case] party: Party,
        #[case] expected: Option<(BlockCause, &str)>,
    ) {
        let resp = response("https://paid.test/page", 402, &[], Vec::new());
        let got = Detector
            .classify(&resp, party, "")
            .map(|block| (block.cause, block.rule));
        assert_eq!(got, expected);
        assert!(markers(402).is_empty(), "402 must read no document markers");
    }

    #[rstest]
    #[case::tollbit_subdomain_302(
        "https://tollbit.publisher.test/articles/1",
        200,
        &[],
        vec![http_hop("https://publisher.test/articles/1", 302)],
        Party::Site,
        Some((BlockCause::PaymentRequired, PAYWALL_REDIRECT_RULE)),
    )]
    #[case::tollbit_subdomain_with_port_and_uppercase(
        "https://TOLLBIT.Publisher.Test:8443/articles/1?ref=bot#top",
        200,
        &[],
        vec![http_hop("https://publisher.test:8443/articles/1", 307)],
        Party::Site,
        Some((BlockCause::PaymentRequired, PAYWALL_REDIRECT_RULE)),
    )]
    #[case::tollbit_hosted_subdomain(
        "https://pay.tollbit.com/publisher/articles/1",
        200,
        &[],
        vec![http_hop("https://publisher.test/articles/1", 302)],
        Party::Site,
        Some((BlockCause::PaymentRequired, PAYWALL_REDIRECT_RULE)),
    )]
    #[case::tollbit_apex_domain(
        "https://tollbit.com/publisher/articles/1",
        200,
        &[],
        vec![http_hop("https://publisher.test/articles/1", 302)],
        Party::Site,
        Some((BlockCause::PaymentRequired, PAYWALL_REDIRECT_RULE)),
    )]
    #[case::multi_hop_redirect_into_tollbit(
        "https://tollbit.publisher.test/articles/1?missing=token",
        200,
        &[],
        vec![
            http_hop("https://publisher.test/articles/1", 301),
            http_hop("https://www.publisher.test/articles/1", 302),
            http_hop("https://tollbit.publisher.test/articles/1", 302),
        ],
        Party::Site,
        Some((BlockCause::PaymentRequired, PAYWALL_REDIRECT_RULE)),
    )]
    #[case::unfollowed_302_location_to_tollbit_subdomain(
        "https://publisher.test/articles/1",
        302,
        &[("location", "https://tollbit.publisher.test/articles/1")],
        Vec::new(),
        Party::Site,
        Some((BlockCause::PaymentRequired, PAYWALL_REDIRECT_RULE)),
    )]
    #[case::unfollowed_302_scheme_relative_location(
        "https://publisher.test/articles/1",
        302,
        &[("Location", "//tollbit.publisher.test/articles/1")],
        Vec::new(),
        Party::Site,
        Some((BlockCause::PaymentRequired, PAYWALL_REDIRECT_RULE)),
    )]
    #[case::direct_visit_to_tollbit_is_not_a_redirect(
        "https://tollbit.com/pricing",
        200,
        &[],
        Vec::new(),
        Party::Site,
        None,
    )]
    #[case::direct_visit_to_tollbit_subdomain_is_not_a_redirect(
        "https://tollbit.publisher.test/articles/1",
        200,
        &[],
        Vec::new(),
        Party::Site,
        None,
    )]
    #[case::internal_redirect_within_tollbit_is_not_a_paywall_redirect(
        "https://www.tollbit.com/pricing",
        200,
        &[],
        vec![http_hop("https://tollbit.com/pricing", 301)],
        Party::Site,
        None,
    )]
    #[case::paywall_overlay_page_is_not_payment_required(
        "https://clean-up.test/paywall-overlay",
        200,
        &[],
        Vec::new(),
        Party::Site,
        None,
    )]
    #[case::ordinary_redirect_to_path_containing_tollbit_is_not_payment_required(
        "https://publisher.test/tollbit/faq",
        200,
        &[],
        vec![http_hop("https://publisher.test/faq", 302)],
        Party::Site,
        None,
    )]
    #[case::userinfo_spoof_is_not_payment_required(
        "https://tollbit.com@evil.test/articles/1",
        200,
        &[],
        vec![http_hop("https://publisher.test/articles/1", 302)],
        Party::Site,
        None,
    )]
    #[case::unrelated_host_suffix_is_not_payment_required(
        "https://not-tollbit.com/articles/1",
        200,
        &[],
        vec![http_hop("https://publisher.test/articles/1", 302)],
        Party::Site,
        None,
    )]
    #[case::meta_refresh_is_not_http_3xx_paywall_redirect(
        "https://tollbit.publisher.test/articles/1",
        200,
        &[],
        vec![refresh_hop("https://publisher.test/articles/1")],
        Party::Site,
        None,
    )]
    #[case::proxy_redirect_is_never_a_block_cause(
        "https://tollbit.publisher.test/articles/1",
        200,
        &[],
        vec![http_hop("https://publisher.test/articles/1", 302)],
        Party::Proxy,
        None,
    )]
    fn paywall_redirect_classification(
        #[case] url: &str,
        #[case] status: u16,
        #[case] headers: &[(&str, &str)],
        #[case] redirect_chain: Vec<ResponseRedirect>,
        #[case] party: Party,
        #[case] expected: Option<(BlockCause, &str)>,
    ) {
        let resp = response(url, status, headers, redirect_chain);
        let got = Detector
            .classify(&resp, party, "")
            .map(|block| (block.cause, block.rule));
        assert_eq!(got, expected);
        assert!(markers(302).is_empty(), "302 must read no document markers");
    }

    #[rstest]
    #[case::captcha_widget_on_tollbit_landing(
        "<!DOCTYPE html><html><head><title>Verify</title></head><body><h1>Verify you are human</h1><div class=\"cf-turnstile\" data-sitekey=\"test\"></div></body></html>"
    )]
    #[case::anubis_challenge_on_tollbit_landing(
        "<!DOCTYPE html><html><head><title>Making sure you're not a bot!</title><script src=\"/.within.website/x/cmd/anubis/static/js/main.mjs\"></script></head><body><h1>Making sure you're not a bot!</h1><p>Solving proof-of-work challenge...</p></body></html>"
    )]
    fn paywall_redirect_beats_status_200_challenge_and_captcha_markers(#[case] markup: &str) {
        let resp = response(
            "https://tollbit.publisher.test/articles/1",
            200,
            &[],
            vec![http_hop("https://publisher.test/articles/1", 302)],
        );
        let got = Detector
            .classify(&resp, Party::Site, markup)
            .map(|block| (block.cause, block.rule));
        assert_eq!(
            got,
            Some((BlockCause::PaymentRequired, PAYWALL_REDIRECT_RULE)),
            "302 -> tollbit.<domain> landing on a 200 Challenge/CAPTCHA page must classify as payment_required (ADR 0045)"
        );
    }
}
