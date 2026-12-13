//! Fingerprint consistency from HTTP to the browser (ADR 0035), judged from
//! the server's own observations: every request of one Session presents the
//! same protocol, JA4, HTTP/2 settings, header order, user agent, client
//! hints, and `DataDome`-style normalized non-stateful header values as its
//! first, and no request's client hints claim another Chrome major than its
//! user agent.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::Value;

use super::versions;
use crate::observation::{Fingerprint, Seen, is_excluded_fingerprint_header};
use crate::oracle::Finding;

/// Non-stateful request headers compared by normalized value across every
/// request of one Session (`DataDome`-style full-header consistency), in
/// addition to all `sec-ch-ua*` client-hint headers.
const COMPARED_HEADERS: [&str; 11] = [
    "accept",
    "accept-language",
    "accept-encoding",
    "sec-fetch-site",
    "sec-fetch-mode",
    "sec-fetch-dest",
    "sec-fetch-user",
    "upgrade-insecure-requests",
    "priority",
    "dnt",
    "sec-gpc",
];

/// The findings of `requests`, the requests of one Session's pages in
/// arrival order: each property of a request's fingerprint that differs
/// from the first request's, and each request whose client hints claim
/// another Chrome major than its user agent.
pub(crate) fn findings(requests: &[&Seen]) -> Vec<Finding> {
    let Some(first) = requests.first() else {
        return Vec::new();
    };
    let mut findings = Vec::new();
    for (place, request) in requests.iter().enumerate() {
        if place > 0 {
            for (check, expected, observed) in differences(&first.fingerprint, &request.fingerprint)
            {
                findings.push(Finding {
                    check,
                    at: request.target.clone(),
                    expected: Some(expected),
                    observed,
                });
            }
        }
        let claimed = request
            .fingerprint
            .user_agent
            .as_deref()
            .and_then(versions::claimed_chrome_major);
        let hinted = request
            .fingerprint
            .client_hints
            .iter()
            .find(|(name, _)| name == "sec-ch-ua")
            .and_then(|(_, brands)| versions::hinted_major(brands));
        if let (Some(claimed), Some(hinted)) = (claimed, hinted)
            && claimed != hinted
        {
            findings.push(Finding {
                check: "client_hints_version".to_owned(),
                at: request.target.clone(),
                expected: Some(claimed.into()),
                observed: hinted.into(),
            });
        }
    }
    findings
}

/// Each property in which `other` differs from `first`, with the first's
/// value and the other's, in a fixed order.
fn differences(first: &Fingerprint, other: &Fingerprint) -> Vec<(String, Value, Value)> {
    let header_order = |fingerprint: &Fingerprint| -> Vec<String> {
        fingerprint
            .header_order
            .iter()
            .filter(|name| !is_excluded_fingerprint_header(name))
            .cloned()
            .collect()
    };
    let mut differences = Vec::new();
    let mut compare = |check: String, first: Value, other: Value| {
        if first != other {
            differences.push((check, first, other));
        }
    };
    compare(
        "protocol".to_owned(),
        json(&first.protocol),
        json(&other.protocol),
    );
    compare("ja4".to_owned(), json(&first.ja4), json(&other.ja4));
    compare("http2".to_owned(), json(&first.http2), json(&other.http2));
    compare(
        "header_order".to_owned(),
        json(&header_order(first)),
        json(&header_order(other)),
    );
    compare(
        "user_agent".to_owned(),
        json(&first.user_agent),
        json(&other.user_agent),
    );
    compare(
        "client_hints".to_owned(),
        json(&first.client_hints),
        json(&other.client_hints),
    );

    let first_headers = normalized_header_map(first);
    let other_headers = normalized_header_map(other);
    for name in COMPARED_HEADERS {
        let first_value = first_headers.get(name);
        let other_value = other_headers.get(name);
        if first_value != other_value {
            compare(header_check(name), json(&first_value), json(&other_value));
        }
    }
    let client_hint_names: BTreeSet<&str> = first_headers
        .keys()
        .chain(other_headers.keys())
        .copied()
        .filter(|name| name.starts_with("sec-ch-ua"))
        .collect();
    for name in client_hint_names {
        let first_value = first_headers.get(name);
        let other_value = other_headers.get(name);
        if first_value != other_value {
            compare(header_check(name), json(&first_value), json(&other_value));
        }
    }
    differences
}

/// Folds `fingerprint.headers` into a map of lowercase header name to combined
/// normalized value (joining repeated occurrences per RFC 9110 §5.3).
fn normalized_header_map(fingerprint: &Fingerprint) -> BTreeMap<&str, String> {
    let mut map: BTreeMap<&str, String> = BTreeMap::new();
    for (name, value) in &fingerprint.headers {
        map.entry(name.as_str())
            .and_modify(|existing| {
                existing.push_str(", ");
                existing.push_str(value);
            })
            .or_insert_with(|| value.clone());
    }
    map
}

/// The finding check name for a diverged normalized request header.
fn header_check(name: &str) -> String {
    format!("header_{}", name.replace('-', "_"))
}

fn json(value: &impl Serialize) -> Value {
    serde_json::to_value(value).expect("invariant: a fingerprint serializes")
}
