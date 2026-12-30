//! Block detection (ADR 0035): reads a response and its document for the
//! evidence that the site refused the page, and names the Block cause.
//!
//! It is rule data, not a translation point (ADR 0127): each rule, written
//! once with its source and license, fires on evidence of a refusal (a
//! challenge or a refusal page, a vendor's header that marks a challenge, a
//! rate-limit status), never on a bot vendor's mere presence, and a response
//! no rule classifies is no block. The outside sources the rules are seeded
//! from are declared in `block_detection/third-party.toml` for the notice
//! inventory. It never produces `decoy`, Foxhound's alone (ADR 0095). It
//! classifies only the site's responses: whether the proxy answered is told
//! where an engine module sees the proxy's answer (ADR 0127), and a proxy's
//! own refusal, such as its 429 or 502, is a proxy error, never a Block
//! cause (ADR 0053). [`Detector`] gives it to the page crate, whose pages
//! ask it for a document's Block cause.

mod payment;
mod rules;

use std::borrow::Cow;
use std::sync::OnceLock;

use goodfetch_page::Party;
use goodfetch_page::blocks::{Block, BlockClassifier};
use goodfetch_protocol::block::BlockCause;
use goodfetch_protocol::page::PageResponse;

use rules::{HeaderMarker, RULES, Rule};

/// A Block cause with the evidence that gave it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Classification {
    pub(crate) cause: BlockCause,
    pub(crate) evidence: Evidence,
}

/// Why a rule fired: the rule, where it comes from, and what it matched.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Evidence {
    /// The rule's name.
    pub(crate) rule: &'static str,
    /// Where the rule comes from.
    pub(crate) source: &'static str,
    /// The license it is used under.
    pub(crate) license: &'static str,
    /// The status it matched.
    pub(crate) status: u16,
    /// The headers it found in the response, one per group of its header
    /// markers.
    pub(crate) headers: Vec<HeaderMarker>,
    /// The markers it found in the document, one per group of its markers.
    pub(crate) markers: Vec<&'static str>,
}

/// Collie's Block classification, as the page crate asks for it.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Detector;

impl BlockClassifier for Detector {
    fn classify(&self, response: &PageResponse, party: Party, markup: &str) -> Option<Block> {
        // Demand for payment (HTTP 402 or paywall redirect such as TollBit)
        // must classify before status-200 Challenge/CAPTCHA rules so a paywall
        // redirect landing on a 200 CAPTCHA/Challenge page never enters the
        // Challenge ladder (ADR 0045; #1071).
        payment::classify(response, party).or_else(|| {
            classify_headers(
                response.status,
                || {
                    response
                        .headers
                        .iter()
                        .map(|(name, value)| (name.as_str(), value.as_str()))
                },
                party,
                markup,
            )
            .map(|classification| Block {
                cause: classification.cause,
                rule: classification.evidence.rule,
            })
        })
    }

    fn markers(&self, status: u16) -> &'static [&'static str] {
        markers(status)
    }

    fn classify_self_reloaded(&self, response: &PageResponse, party: Party) -> Option<Block> {
        if party == Party::Proxy || response.status < 400 {
            return None;
        }
        RULES
            .iter()
            .find(|rule| {
                rule.cause == BlockCause::Challenge
                    && rule.statuses.contains(&response.status)
                    && rule.headers.is_empty()
                    && !rule.markers.is_empty()
            })
            .map(|rule| Block {
                cause: rule.cause.clone(),
                rule: rule.name,
            })
    }

    fn vendor(&self, rule: &str) -> Option<&'static str> {
        match rule {
            "cloudflare_challenge" | "cloudflare_block" => Some("Cloudflare"),
            "datadome_captcha" | "datadome_captcha_page" => Some("DataDome"),
            "aws_waf_challenge" | "aws_waf_captcha" => Some("AWS WAF"),
            "akamai_checkpoint" | "akamai_block" => Some("Akamai Bot Manager"),
            "kasada_challenge" | "kasada_challenge_page" => Some("Kasada"),
            "anubis_challenge" => Some("Anubis"),
            "ddos_guard_challenge" => Some("DDoS-Guard"),
            "fastly_challenge" => Some("Fastly"),
            "press_and_hold" => Some("HUMAN"),
            "incapsula_block" => Some("Imperva"),
            "sucuri_block" => Some("Sucuri"),
            "queue_it_redirect" | "queue_it_waiting_room" => Some("Queue-it"),
            _ => None,
        }
    }
}

/// Precomputed marker slice for one HTTP status code.
type StatusMarkers = (u16, Box<[&'static str]>);

/// Precomputed sorted, deduplicated marker slices indexed by HTTP status,
/// built once from [`RULES`] so no navigation allocates or sorts (ADR 0140's
/// C4, case C4-6).
fn markers_by_status() -> &'static [StatusMarkers] {
    static BY_STATUS: OnceLock<Vec<StatusMarkers>> = OnceLock::new();
    BY_STATUS.get_or_init(|| {
        let mut statuses: Vec<u16> = RULES
            .iter()
            .flat_map(|rule| rule.statuses.iter().copied())
            .collect();
        statuses.sort_unstable();
        statuses.dedup();
        statuses
            .into_iter()
            .filter_map(|status| {
                let mut list: Vec<&'static str> = RULES
                    .iter()
                    .filter(|rule| rule.statuses.contains(&status))
                    .flat_map(|rule| {
                        rule.markers
                            .iter()
                            .flat_map(|group| group.iter())
                            .chain(rule.unless)
                    })
                    .copied()
                    .collect();
                list.sort_unstable();
                list.dedup();
                (!list.is_empty()).then(|| (status, list.into_boxed_slice()))
            })
            .collect()
    })
}

/// The markers, lowercase, that the rules reading a response with `status`
/// look for in its document, each once: empty when no rule reads the
/// document of such a response. Borrowed from a static table built once
/// from [`RULES`] (ADR 0140's C4, case C4-6). Since a rule only asks whether
/// the markup holds each, the markers a document holds, each on a line of
/// its own, classify as its whole markup does.
pub(crate) fn markers(status: u16) -> &'static [&'static str] {
    let table = markers_by_status();
    table
        .binary_search_by_key(&status, |(code, _)| *code)
        .map_or(&[], |index| &table[index].1)
}

/// Classifies a response by iterating headers lazily without allocating an
/// intermediate `Vec` or lowercasing headers/markup unless a matching rule
/// inspects them (ADR 0140's C4, case C4-6).
fn classify_headers<'a, I, F>(
    status: u16,
    headers: F,
    party: Party,
    markup: &'a str,
) -> Option<Classification>
where
    I: Iterator<Item = (&'a str, &'a str)>,
    F: Fn() -> I + Copy,
{
    if party == Party::Proxy {
        return None;
    }
    let mut lowered_markup: Option<Cow<'a, str>> = None;
    RULES
        .iter()
        .find_map(|rule| fire(rule, status, headers, markup, &mut lowered_markup))
}

/// Whether `haystack` contains `needle` (which is lowercase ASCII in
/// [`RULES`]) case-insensitively without allocating on ASCII input.
fn contains_case_insensitive(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle.is_ascii() {
        return haystack
            .as_bytes()
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle.as_bytes()));
    }
    haystack.to_lowercase().contains(needle)
}

/// Returns `raw` lowercased, borrowing without allocation when `raw`
/// already has no uppercase characters.
fn lowercase_markup<'a, 'b>(raw: &'a str, cache: &'b mut Option<Cow<'a, str>>) -> &'b str {
    let cow: &'b Cow<'a, str> = cache.get_or_insert_with(|| {
        if raw.chars().any(char::is_uppercase) {
            Cow::Owned(raw.to_lowercase())
        } else {
            Cow::Borrowed(raw)
        }
    });
    cow.as_ref()
}

/// `rule`'s classification of a response with `status`, `headers` and
/// `markup`, if every group of its header markers has one in the headers,
/// every group of its markers has one in the markup, and the markup holds
/// none of what it is `unless`.
fn fire<'a, I, F>(
    rule: &Rule,
    status: u16,
    headers: F,
    raw_markup: &'a str,
    lowered_markup: &mut Option<Cow<'a, str>>,
) -> Option<Classification>
where
    I: Iterator<Item = (&'a str, &'a str)>,
    F: Fn() -> I,
{
    if !rule.statuses.contains(&status) {
        return None;
    }
    let matched_headers = if rule.headers.is_empty() {
        Vec::new()
    } else {
        rule.headers
            .iter()
            .map(|group| {
                group.iter().copied().find(|marker| {
                    headers().any(|(name, value)| {
                        name.eq_ignore_ascii_case(marker.name)
                            && contains_case_insensitive(value, marker.value)
                    })
                })
            })
            .collect::<Option<Vec<_>>>()?
    };
    let matched_markers = if rule.markers.is_empty() && rule.unless.is_empty() {
        Vec::new()
    } else {
        let markup = lowercase_markup(raw_markup, lowered_markup);
        if rule.unless.iter().any(|text| markup.contains(text)) {
            return None;
        }
        rule.markers
            .iter()
            .map(|group| group.iter().copied().find(|marker| markup.contains(marker)))
            .collect::<Option<Vec<_>>>()?
    };
    Some(Classification {
        cause: rule.cause.clone(),
        evidence: Evidence {
            rule: rule.name,
            source: rule.source.name(),
            license: rule.source.license(),
            status,
            headers: matched_headers,
            markers: matched_markers,
        },
    })
}

#[cfg(test)]
mod tests;
