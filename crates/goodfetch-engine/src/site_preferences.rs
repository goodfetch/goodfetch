//! Canonical HTTP response-header Site preference parsing (`Content-Usage`
//! and `tdm-reservation`; ADRs 0016, 0086, and 0087), shared across Collie
//! (`goodfetch-page`) and Foxhound (`goodfetch-fetch-tier`,
//! `goodfetch-crawl`).

use std::collections::BTreeMap;

use goodfetch_protocol::site_preferences::{ResponseSitePreferences, TdmReservation};

use crate::robots_txt::parse_content_usage_dictionary;

/// Parses HTTP response-header Site preferences (`Content-Usage` and
/// `tdm-reservation`) from `(name, value)` header pairs.
///
/// Splits header values on `'\n'` (stripping any trailing `'\r'`) so CDP's
/// newline-joined headers and HTTP transports' repeated header pairs yield
/// identical results, with the last valid preference winning per key. Returns
/// `None` without heap allocation when neither header declares a valid
/// preference.
#[must_use]
pub fn parse_response_headers<'a>(
    headers: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Option<ResponseSitePreferences> {
    let mut content_usage = BTreeMap::new();
    let mut tdm_reservation = None;

    for (name, value) in headers {
        if name.eq_ignore_ascii_case("content-usage") {
            for line in value.split('\n') {
                let line = line.trim_end_matches('\r');
                if line.trim_matches([' ', '\t']).is_empty() {
                    continue;
                }
                for (category, allowed) in parse_content_usage_dictionary(line) {
                    content_usage.insert(category, allowed);
                }
            }
        } else if name.eq_ignore_ascii_case("tdm-reservation") {
            for line in value.split('\n') {
                match line.trim_end_matches('\r').trim() {
                    "1" => tdm_reservation = Some(TdmReservation::Reserved),
                    "0" => tdm_reservation = Some(TdmReservation::NotReserved),
                    _ => {}
                }
            }
        }
    }

    if content_usage.is_empty() && tdm_reservation.is_none() {
        return None;
    }

    Some(ResponseSitePreferences {
        content_usage,
        tdm_reservation,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use goodfetch_protocol::site_preferences::{ResponseSitePreferences, TdmReservation};

    use super::parse_response_headers;

    #[test]
    fn returns_none_when_no_valid_site_preference_headers_present() {
        assert_eq!(
            parse_response_headers([("content-type", "text/html"), ("cache-control", "no-store")]),
            None
        );
        assert_eq!(
            parse_response_headers([
                ("content-usage", "Train-AI=n, ai-use=maybe, bare"),
                ("tdm-reservation", "2"),
                ("tdm-reservation", "yes"),
                ("tdm-reservation", ""),
            ]),
            None
        );
    }

    #[test]
    fn parses_single_and_mixed_case_content_usage_and_tdm_reservation() {
        let parsed = parse_response_headers([
            ("Content-Usage", "ai-use=n, train-ai=y, search=n"),
            ("TDM-Reservation", "  1 \t"),
        ]);
        assert_eq!(
            parsed,
            Some(ResponseSitePreferences {
                content_usage: BTreeMap::from([
                    ("ai-use".to_owned(), false),
                    ("search".to_owned(), false),
                    ("train-ai".to_owned(), true),
                ]),
                tdm_reservation: Some(TdmReservation::Reserved),
            })
        );
    }

    #[test]
    fn handles_repeated_and_newline_joined_headers_with_last_valid_winning() {
        // CDP joins repeated response headers with `\n` (and CRLF `\r\n` may appear).
        let cdp_joined = parse_response_headers([
            (
                "content-usage",
                "ai-use=n, train-ai=n\n train-ai=y\r\nTrain-AI=n, search=y",
            ),
            ("tdm-reservation", "1\n0\ninvalid"),
        ]);
        assert_eq!(
            cdp_joined,
            Some(ResponseSitePreferences {
                content_usage: BTreeMap::from([
                    ("ai-use".to_owned(), false),
                    ("search".to_owned(), true),
                    ("train-ai".to_owned(), true),
                ]),
                tdm_reservation: Some(TdmReservation::NotReserved),
            })
        );

        // Separate repeated header pairs (HTTP transport) must produce identical results.
        let http_pairs = parse_response_headers([
            ("Content-Usage", "ai-use=n, train-ai=n"),
            ("content-usage", "train-ai=y"),
            ("CONTENT-USAGE", "Train-AI=n, search=y"),
            ("tdm-reservation", "1"),
            ("TDM-Reservation", "0"),
            ("tdm-reservation", "invalid"),
        ]);
        assert_eq!(http_pairs, cdp_joined);
    }

    #[test]
    fn ignores_rfc9651_parameters_and_quoted_embedded_delimiters() {
        let parsed = parse_response_headers([(
            "content-usage",
            r#"note="ai-use=y, train-ai=y", ai-use=n;foo=bar, train-ai=y"#,
        )]);
        assert_eq!(
            parsed,
            Some(ResponseSitePreferences {
                content_usage: BTreeMap::from([
                    ("ai-use".to_owned(), false),
                    ("train-ai".to_owned(), true),
                ]),
                tdm_reservation: None,
            })
        );
    }
}
