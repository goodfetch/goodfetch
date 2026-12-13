//! Independent handled-scenario witness evaluator (`#4777`).
//!
//! Verifies that a handled crawl invokes its real client handler once per
//! expected page on the Proving ground `article.localhost` graph, follows the
//! expected links, delivers one Record carrying all twenty independently
//! checked field values per page (rejecting count-only adapters and rejecting
//! any altered field value even at a correct count), and reconciles the
//! delivered Records against `#4776`'s normalized server visit log to
//! distinguish omitted callbacks from missed visits across both sides of the
//! aggregation boundary (including `#4775`'s fixed snapshot at `1,002` pages).

use std::collections::{BTreeMap, BTreeSet};

use goodfetch_test_support::{ArticleAnswer, ArticleAnswers, ReceivedRequests};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::adapter::{AdapterItem, AdapterTrialSpec};
use crate::competitor::GuaranteeAxis;
use crate::types::WitnessEligibility;
use crate::witness::raw_visit::{
    ExpectedRawGraph, NormalizedIdentity, normalize_host, normalize_target,
    verify_raw_server_observations,
};

/// Canonical reader mode for `#2857` (one `page.read` of 20 fields per page).
pub const HANDLED_MODE_READ: &str = "read";

/// Reserved reader mode for `#2859` (separate field-by-field getter reading).
pub const HANDLED_MODE_GETTERS: &str = "getters";

/// Maximum pages sampled per Label/domain under Foxhound's `fetch.tier = "auto"`
/// (`fetch.sample.count` default = 3), each of which may perform one HTTP fetch
/// and one browser fetch before committing a single Record.
const AUTO_TIER_SAMPLE_PAGES: u64 = 3;

/// Wire mode tag emitted by `goodfetch-proving-ground --benchmark-observations`.
const OBSERVATIONS_MODE_BENCHMARK_COUNTERS: &str = "benchmark_counters";

/// Exact twenty field names required on every handled article Record (`#2317`, `#4777`).
pub const HANDLED_FIELD_NAMES: [&str; 20] = [
    "title",
    "name",
    "id",
    "home",
    "home_label",
    "header",
    "nav",
    "footer",
    "first_child",
    "first_child_name",
    "second_child",
    "second_child_name",
    "paragraph_1",
    "paragraph_2",
    "paragraph_3",
    "paragraph_4",
    "paragraph_5",
    "paragraph_6",
    "paragraph_7",
    "paragraph_8",
];

/// Comparison kind for one field of a handled article Record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandledFieldKind {
    /// Text field compared after collapsing Unicode whitespace to single spaces.
    Text,
    /// Link attribute (`href`) compared by normalized path.
    Href,
}

/// Independent verification verdict for a `handled` trial (`#4777`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandledTrialVerdict {
    /// Whether the trial passed all two-sided handled checks.
    pub ok: bool,
    /// Whether this trial's graph/fixture supports independent verification.
    pub eligibility: WitnessEligibility,
    /// Distinct expected pages delivered with exact multiplicity 1 and all 20
    /// fields matching Proving ground's independent `/article-answers`.
    pub verified_pages: u64,
    /// Count of adapter-reported pages that were not verified.
    pub false_success_count: u64,
    /// Expected pages missing from the Proving ground's normalized visit log
    /// (crawler never fetched the page).
    pub missed_visits: Vec<String>,
    /// Expected pages served `200` by the Proving ground yet omitted from
    /// delivered client Records (handler callback omitted or Record lost).
    pub omitted_callbacks: Vec<String>,
    /// Extra duplicate Records delivered for expected identities.
    pub duplicate_records: u64,
    /// Delivered Records whose identity does not belong to the expected graph.
    pub unexpected_records: u64,
    /// Delivered Records that omitted structured `fields` (count-only adapters).
    pub missing_fields_records: u64,
    /// Delivered Records with at least one altered, missing, or spurious field value.
    pub field_mismatches: u64,
    /// First field mismatch in site order for diagnostics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_field_mismatch: Option<String>,
    /// Forbidden requests observed on the server (e.g. unexpected `/robots.txt`
    /// or `4xx`/`5xx` on case pages).
    pub forbidden_requests: u64,
    /// Human-readable reason for failure or ineligibility.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
}

/// Collapses all Unicode whitespace runs to single ASCII spaces and trims ends.
#[must_use]
pub fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

/// Extracts and normalizes the request path of an `href` value (stripping
/// scheme/authority if absolute, and stripping `#fragment`).
#[must_use]
pub fn normalize_href_path(href: &str) -> String {
    let trimmed = href.trim();
    let without_origin = trimmed.split_once("://").map_or(trimmed, |(_, rest)| {
        rest.find('/').map_or("/", |idx| &rest[idx..])
    });
    normalize_target(without_origin)
}

/// Derives the exact 20 expected `(field_name, kind, expected_value)` entries
/// for one page of Proving ground's `article.localhost` site.
#[must_use]
pub fn expected_fields_for_article(
    answers: &ArticleAnswers,
    answer: &ArticleAnswer,
) -> [(&'static str, HandledFieldKind, Option<String>); 20] {
    let marker = |index: usize| answers.boilerplate.get(index).cloned();
    let child = |index: usize| answer.children.get(index);
    [
        ("title", HandledFieldKind::Text, Some(answer.title.clone())),
        ("name", HandledFieldKind::Text, Some(answer.name.clone())),
        ("id", HandledFieldKind::Text, Some(answer.id.clone())),
        (
            "home",
            HandledFieldKind::Href,
            Some(answers.home.path.clone()),
        ),
        (
            "home_label",
            HandledFieldKind::Text,
            Some(answers.home.name.clone()),
        ),
        ("header", HandledFieldKind::Text, marker(0)),
        ("nav", HandledFieldKind::Text, marker(1)),
        ("footer", HandledFieldKind::Text, marker(3)),
        (
            "first_child",
            HandledFieldKind::Href,
            child(0).map(|link| link.path.clone()),
        ),
        (
            "first_child_name",
            HandledFieldKind::Text,
            child(0).map(|link| link.name.clone()),
        ),
        (
            "second_child",
            HandledFieldKind::Href,
            child(1).map(|link| link.path.clone()),
        ),
        (
            "second_child_name",
            HandledFieldKind::Text,
            child(1).map(|link| link.name.clone()),
        ),
        (
            "paragraph_1",
            HandledFieldKind::Text,
            answer.paragraphs.first().cloned(),
        ),
        (
            "paragraph_2",
            HandledFieldKind::Text,
            answer.paragraphs.get(1).cloned(),
        ),
        (
            "paragraph_3",
            HandledFieldKind::Text,
            answer.paragraphs.get(2).cloned(),
        ),
        (
            "paragraph_4",
            HandledFieldKind::Text,
            answer.paragraphs.get(3).cloned(),
        ),
        (
            "paragraph_5",
            HandledFieldKind::Text,
            answer.paragraphs.get(4).cloned(),
        ),
        (
            "paragraph_6",
            HandledFieldKind::Text,
            answer.paragraphs.get(5).cloned(),
        ),
        (
            "paragraph_7",
            HandledFieldKind::Text,
            answer.paragraphs.get(6).cloned(),
        ),
        (
            "paragraph_8",
            HandledFieldKind::Text,
            answer.paragraphs.get(7).cloned(),
        ),
    ]
}

/// Checks one delivered Record's `fields` map against the 20 independent ground
/// truth field values for `answer`, returning the first discrepancy if any.
#[must_use]
pub fn first_field_discrepancy(
    answers: &ArticleAnswers,
    answer: &ArticleAnswer,
    fields: &BTreeMap<String, Value>,
) -> Option<String> {
    if fields.is_empty() {
        return Some("empty fields object (count-only adapter rejected)".to_owned());
    }
    for (name, kind, expected) in expected_fields_for_article(answers, answer) {
        let written = fields.get(name).filter(|value| !value.is_null());
        let normalized = written.map(|value| match (value.as_str(), kind) {
            (Some(text), HandledFieldKind::Text) => Some(collapse_whitespace(text)),
            (Some(href), HandledFieldKind::Href) => Some(normalize_href_path(href)),
            (None, _) => None,
        });
        let matches = match (&normalized, &expected) {
            (None, None) => true,
            (Some(Some(actual)), Some(want)) => actual == want,
            _ => false,
        };
        if !matches {
            let got = written.map_or_else(|| "null/missing".to_owned(), ToString::to_string);
            let want = expected.map_or_else(|| "null".to_owned(), |text| format!("{text:?}"));
            return Some(format!("{name} got {got}, expected {want}"));
        }
    }
    None
}

struct ServerVisitSummary {
    ok: bool,
    /// Present when full `ReceivedRequests` log was observed (`< 1,000` pages).
    visited_200_identities: Option<BTreeSet<NormalizedIdentity>>,
    /// Present when aggregated `benchmark_counters` were observed (`>= 1,000` pages).
    all_expected_served_by_server: bool,
    missing_from_server: Vec<String>,
    forbidden_requests: u64,
    failure_reason: Option<String>,
}

fn inspect_server_visits(
    graph: &ExpectedRawGraph,
    observations: Option<&Value>,
    allow_auto_tier_sampling: bool,
) -> ServerVisitSummary {
    let Some(obs) = observations else {
        return ServerVisitSummary {
            ok: false,
            visited_200_identities: None,
            all_expected_served_by_server: false,
            missing_from_server: Vec::new(),
            forbidden_requests: 0,
            failure_reason: Some(
                "handled witness missing Proving ground server observations".to_owned(),
            ),
        };
    };

    if obs.get("mode").and_then(Value::as_str) == Some(OBSERVATIONS_MODE_BENCHMARK_COUNTERS) {
        return inspect_server_benchmark_counters(graph, obs, allow_auto_tier_sampling);
    }

    if let Ok(received) = ReceivedRequests::read(obs) {
        return inspect_server_received_requests(graph, obs, &received, allow_auto_tier_sampling);
    }

    ServerVisitSummary {
        ok: false,
        visited_200_identities: None,
        all_expected_served_by_server: false,
        missing_from_server: Vec::new(),
        forbidden_requests: 0,
        failure_reason: Some(
            "handled witness could not decode Proving ground observations".to_owned(),
        ),
    }
}

fn inspect_server_received_requests(
    graph: &ExpectedRawGraph,
    raw_obs: &Value,
    received: &ReceivedRequests,
    allow_auto_tier_sampling: bool,
) -> ServerVisitSummary {
    if !allow_auto_tier_sampling {
        let strict = verify_raw_server_observations(graph, Some(raw_obs));
        let visited: BTreeSet<NormalizedIdentity> = received
            .of_the_case()
            .filter(|r| r.status == Some(200))
            .map(|r| NormalizedIdentity::from_parts(&r.host, &r.target))
            .collect();
        let missing_from_server: Vec<String> = graph
            .expected_200
            .difference(&visited)
            .map(NormalizedIdentity::display_key)
            .collect();
        return ServerVisitSummary {
            ok: strict.ok,
            visited_200_identities: Some(visited),
            all_expected_served_by_server: missing_from_server.is_empty(),
            missing_from_server,
            forbidden_requests: strict.forbidden_requests,
            failure_reason: strict.failure_reason,
        };
    }

    // Default axis (`fetch.tier = "auto"`): each expected page must receive at
    // least one HTTP 200; up to `AUTO_TIER_SAMPLE_PAGES` pages may be fetched
    // twice (HTTP + browser sample comparison). Error responses and unexpected
    // identities are still rejected.
    let mut visited_counts: BTreeMap<NormalizedIdentity, u64> = BTreeMap::new();
    let mut unexpected: Vec<String> = Vec::new();
    let mut error_responses = 0_u64;
    let mut forbidden_requests = 0_u64;

    for req in received.every() {
        if graph.is_forbidden_target(&req.target) {
            forbidden_requests = forbidden_requests.saturating_add(1);
        }
    }
    for req in received.of_the_case() {
        let id = NormalizedIdentity::from_parts(&req.host, &req.target);
        match req.status {
            Some(200) => {
                if graph.expected_200.contains(&id) {
                    *visited_counts.entry(id).or_default() += 1;
                } else {
                    unexpected.push(id.display_key());
                }
            }
            Some(code) if code >= 400 => {
                error_responses = error_responses.saturating_add(1);
            }
            _ => {}
        }
    }

    let visited: BTreeSet<NormalizedIdentity> = visited_counts.keys().cloned().collect();
    let missing_from_server: Vec<String> = graph
        .expected_200
        .difference(&visited)
        .map(NormalizedIdentity::display_key)
        .collect();
    let extra_revisits: u64 = visited_counts
        .values()
        .map(|&count| count.saturating_sub(1))
        .sum();
    let excess_revisits = extra_revisits.saturating_sub(AUTO_TIER_SAMPLE_PAGES);

    let mut reasons = Vec::new();
    if !missing_from_server.is_empty() {
        reasons.push(format!(
            "missed visits: Proving ground never served {} expected page(s) (first: {})",
            missing_from_server.len(),
            missing_from_server[0]
        ));
    }
    if !unexpected.is_empty() {
        reasons.push(format!(
            "Proving ground served {} unexpected page(s) (first: {})",
            unexpected.len(),
            unexpected[0]
        ));
    }
    if error_responses > 0 {
        reasons.push(format!(
            "Proving ground observed {error_responses} 4xx/5xx error response(s) on case pages"
        ));
    }
    if forbidden_requests > 0 {
        reasons.push(format!(
            "Proving ground observed {forbidden_requests} forbidden request(s)"
        ));
    }
    if excess_revisits > 0 {
        reasons.push(format!(
            "Proving ground observed {extra_revisits} duplicate 200 visit(s) exceeding auto-tier sampling allowance ({AUTO_TIER_SAMPLE_PAGES})"
        ));
    }

    ServerVisitSummary {
        ok: reasons.is_empty(),
        visited_200_identities: Some(visited),
        all_expected_served_by_server: missing_from_server.is_empty(),
        missing_from_server,
        forbidden_requests,
        failure_reason: (!reasons.is_empty()).then(|| reasons.join("; ")),
    }
}

#[derive(Default)]
struct HandledCounterTotals {
    case_200: u64,
    error_responses: u64,
    forbidden_requests: u64,
    unexpected_host_requests: u64,
}

fn tally_host_benchmark_snapshot(
    graph: &ExpectedRawGraph,
    raw_host: &str,
    snap: &Value,
    totals: &mut HandledCounterTotals,
) {
    let host = normalize_host(raw_host);
    let case_requests = snap
        .get("case_requests")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if !graph.expected_host_200_counts.contains_key(&host) {
        totals.unexpected_host_requests = totals
            .unexpected_host_requests
            .saturating_add(case_requests);
        return;
    }
    let host_case_200 = snap
        .get("case_200_requests")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| {
            snap.get("statuses")
                .and_then(Value::as_object)
                .and_then(|s| s.get("200"))
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .min(case_requests)
        });
    totals.case_200 = totals.case_200.saturating_add(host_case_200);
    let host_case_errors = snap
        .get("case_error_requests")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| {
            snap.get("statuses")
                .and_then(Value::as_object)
                .map_or(0, |statuses| {
                    statuses
                        .iter()
                        .filter_map(|(code_str, count_val)| {
                            let code = code_str.parse::<u16>().ok()?;
                            (code >= 400).then(|| count_val.as_u64().unwrap_or(0))
                        })
                        .sum()
                })
        });
    totals.error_responses = totals.error_responses.saturating_add(host_case_errors);
    let private_reqs = snap
        .get("private_requests")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    totals.forbidden_requests = totals.forbidden_requests.saturating_add(private_reqs);
    if !graph.respect_robots {
        let robots_reqs = snap
            .get("robots_requests")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        totals.forbidden_requests = totals.forbidden_requests.saturating_add(robots_reqs);
    }
}

fn inspect_server_benchmark_counters(
    graph: &ExpectedRawGraph,
    obs: &Value,
    allow_auto_tier_sampling: bool,
) -> ServerVisitSummary {
    if !allow_auto_tier_sampling {
        let strict = verify_raw_server_observations(graph, Some(obs));
        let all_served = strict.ok && strict.verified_pages == graph.expected_pages;
        return ServerVisitSummary {
            ok: strict.ok,
            visited_200_identities: None,
            all_expected_served_by_server: all_served,
            missing_from_server: Vec::new(),
            forbidden_requests: strict.forbidden_requests,
            failure_reason: strict.failure_reason,
        };
    }

    let Some(hosts_obj) = obs.get("hosts").and_then(Value::as_object) else {
        return ServerVisitSummary {
            ok: false,
            visited_200_identities: None,
            all_expected_served_by_server: false,
            missing_from_server: Vec::new(),
            forbidden_requests: 0,
            failure_reason: Some("benchmark_counters payload missing `hosts` map".to_owned()),
        };
    };

    let mut totals = HandledCounterTotals::default();
    for (raw_host, snap) in hosts_obj {
        tally_host_benchmark_snapshot(graph, raw_host, snap, &mut totals);
    }

    let max_allowed = graph.expected_pages.saturating_add(AUTO_TIER_SAMPLE_PAGES);
    let mut reasons = Vec::new();
    if totals.case_200 < graph.expected_pages {
        reasons.push(format!(
            "missed visits: Proving ground served only {}/{} case 200 pages",
            totals.case_200, graph.expected_pages
        ));
    } else if totals.case_200 > max_allowed {
        reasons.push(format!(
            "Proving ground served {} case 200 pages exceeding auto-tier allowance ({max_allowed})",
            totals.case_200
        ));
    }
    if totals.unexpected_host_requests > 0 {
        reasons.push(format!(
            "Proving ground observed {} unexpected-host case request(s)",
            totals.unexpected_host_requests
        ));
    }
    if totals.error_responses > 0 {
        reasons.push(format!(
            "Proving ground observed {} 4xx/5xx error response(s)",
            totals.error_responses
        ));
    }
    if totals.forbidden_requests > 0 {
        reasons.push(format!(
            "Proving ground observed {} forbidden request(s)",
            totals.forbidden_requests
        ));
    }

    ServerVisitSummary {
        ok: reasons.is_empty(),
        visited_200_identities: None,
        all_expected_served_by_server: totals.case_200 >= graph.expected_pages,
        missing_from_server: Vec::new(),
        forbidden_requests: totals.forbidden_requests,
        failure_reason: (!reasons.is_empty()).then(|| reasons.join("; ")),
    }
}

fn ineligible_handled_verdict(reason: String) -> HandledTrialVerdict {
    HandledTrialVerdict {
        ok: false,
        eligibility: WitnessEligibility::Ineligible {
            reason: reason.clone(),
        },
        verified_pages: 0,
        false_success_count: 0,
        missed_visits: Vec::new(),
        omitted_callbacks: Vec::new(),
        duplicate_records: 0,
        unexpected_records: 0,
        missing_fields_records: 0,
        field_mismatches: 0,
        first_field_mismatch: None,
        forbidden_requests: 0,
        failure_reason: Some(reason),
    }
}

struct ReconciledHandledRecords {
    verified_pages: u64,
    duplicate_records: u64,
    unexpected_records: u64,
    first_unexpected: Option<String>,
    missing_fields_records: u64,
    field_mismatches: u64,
    first_field_mismatch: Option<String>,
    missed_visits: Vec<String>,
    omitted_callbacks: Vec<String>,
}

fn reconcile_handled_records(
    answers: &ArticleAnswers,
    adapter_items: &[AdapterItem],
    server: &ServerVisitSummary,
) -> ReconciledHandledRecords {
    let expected_by_id: BTreeMap<NormalizedIdentity, &ArticleAnswer> = answers
        .pages
        .iter()
        .map(|ans| {
            (
                NormalizedIdentity::from_parts("article.localhost", &ans.path),
                ans,
            )
        })
        .collect();

    let mut delivered_by_id: BTreeMap<NormalizedIdentity, Vec<&AdapterItem>> = BTreeMap::new();
    let mut unexpected_records = 0_u64;
    let mut first_unexpected: Option<String> = None;

    for item in adapter_items {
        let Ok(id) = NormalizedIdentity::parse_url(&item.url) else {
            unexpected_records = unexpected_records.saturating_add(1);
            first_unexpected.get_or_insert_with(|| item.url.clone());
            continue;
        };
        if expected_by_id.contains_key(&id) {
            delivered_by_id.entry(id).or_default().push(item);
        } else {
            unexpected_records = unexpected_records.saturating_add(1);
            first_unexpected.get_or_insert_with(|| id.display_key());
        }
    }

    let mut rec_out = ReconciledHandledRecords {
        verified_pages: 0,
        duplicate_records: 0,
        unexpected_records,
        first_unexpected,
        missing_fields_records: 0,
        field_mismatches: 0,
        first_field_mismatch: None,
        missed_visits: Vec::new(),
        omitted_callbacks: Vec::new(),
    };

    for (id, ans) in &expected_by_id {
        match delivered_by_id.get(id) {
            None => {
                let was_visited_200 = server
                    .visited_200_identities
                    .as_ref()
                    .map_or(server.all_expected_served_by_server, |visited| {
                        visited.contains(id)
                    });
                if was_visited_200 {
                    rec_out.omitted_callbacks.push(id.display_key());
                } else {
                    rec_out.missed_visits.push(id.display_key());
                }
            }
            Some(records) => {
                if records.len() > 1 {
                    rec_out.duplicate_records = rec_out
                        .duplicate_records
                        .saturating_add((records.len() - 1) as u64);
                }
                let mut page_valid = records.len() == 1;
                for rec in records {
                    let Some(fields) = rec.fields.as_ref() else {
                        rec_out.missing_fields_records =
                            rec_out.missing_fields_records.saturating_add(1);
                        page_valid = false;
                        rec_out.first_field_mismatch.get_or_insert_with(|| {
                            format!(
                                "{}: missing 20-field Record payload (count-only adapter rejected)",
                                ans.path
                            )
                        });
                        continue;
                    };
                    if let Some(diff) = first_field_discrepancy(answers, ans, fields) {
                        rec_out.field_mismatches = rec_out.field_mismatches.saturating_add(1);
                        page_valid = false;
                        rec_out
                            .first_field_mismatch
                            .get_or_insert_with(|| format!("{}: {diff}", ans.path));
                    }
                }
                if page_valid {
                    rec_out.verified_pages = rec_out.verified_pages.saturating_add(1);
                }
            }
        }
    }

    for missed in &server.missing_from_server {
        if !rec_out.missed_visits.contains(missed) {
            rec_out.missed_visits.push(missed.clone());
        }
    }
    rec_out
}

fn collect_handled_failure_reasons(
    server_reason: Option<String>,
    rec: &ReconciledHandledRecords,
    expected_pages: u64,
    handler_calls: Option<u64>,
) -> Vec<String> {
    let mut reasons = Vec::new();
    if let Some(reason) = server_reason {
        reasons.push(reason);
    }
    if !rec.omitted_callbacks.is_empty() {
        reasons.push(format!(
            "omitted callbacks: Proving ground served {} expected page(s) that were missing from handled Records (first: {})",
            rec.omitted_callbacks.len(),
            rec.omitted_callbacks[0]
        ));
    }
    if !rec.missed_visits.is_empty()
        && !reasons
            .iter()
            .any(|reason| reason.starts_with("missed visits:"))
    {
        reasons.push(format!(
            "missed visits: {} expected page(s) missing from both server log and handled Records (first: {})",
            rec.missed_visits.len(),
            rec.missed_visits[0]
        ));
    }
    if rec.missing_fields_records > 0 {
        reasons.push(format!(
            "count-only adapter rejected: {} record(s) omitted the 20 handled fields",
            rec.missing_fields_records
        ));
    }
    if rec.field_mismatches > 0 {
        let detail = rec
            .first_field_mismatch
            .as_deref()
            .unwrap_or("field value differed from independent answers");
        reasons.push(format!(
            "{} handled record(s) failed independent 20-field check ({detail})",
            rec.field_mismatches
        ));
    }
    if rec.duplicate_records > 0 {
        reasons.push(format!(
            "duplicate handled records: {} extra record(s) beyond multiplicity 1",
            rec.duplicate_records
        ));
    }
    if rec.unexpected_records > 0 {
        let first = rec.first_unexpected.as_deref().unwrap_or("<unknown>");
        reasons.push(format!(
            "unexpected handled records: {} record(s) outside expected graph (first: {first})",
            rec.unexpected_records
        ));
    }
    if let Some(calls) = handler_calls
        && calls < expected_pages
    {
        reasons.push(format!(
            "omitted callbacks: client handler ran {calls}/{expected_pages} times"
        ));
    }
    reasons
}

/// Evaluates one `handled` trial independently across both client-delivered
/// 20-field Records and Proving ground's normalized visit log (`#4777`).
#[must_use]
pub fn verify_handled_trial(
    spec: &AdapterTrialSpec,
    adapter_ok: bool,
    adapter_reported: u64,
    adapter_items: &[AdapterItem],
    observations: Option<&Value>,
    answers: Option<&ArticleAnswers>,
    handler_calls: Option<u64>,
) -> HandledTrialVerdict {
    let graph = match ExpectedRawGraph::from_spec(
        &spec.scenario,
        &spec.seed_url,
        spec.expected_pages,
        spec.respect_robots,
    ) {
        Ok(g) => g,
        Err(err) => return ineligible_handled_verdict(err.to_string()),
    };

    let Some(answers) = answers else {
        return ineligible_handled_verdict(
            "handled witness missing Proving ground `/article-answers` fixture".to_owned(),
        );
    };

    if answers.pages.len() as u64 != spec.expected_pages {
        return ineligible_handled_verdict(format!(
            "handled witness `/article-answers` size {} does not match expected_pages {}",
            answers.pages.len(),
            spec.expected_pages
        ));
    }

    let allow_auto_tier_sampling = spec.guarantee_axis == GuaranteeAxis::Default;
    let server = inspect_server_visits(&graph, observations, allow_auto_tier_sampling);
    let rec = reconcile_handled_records(answers, adapter_items, &server);
    let reasons = collect_handled_failure_reasons(
        server.failure_reason,
        &rec,
        spec.expected_pages,
        handler_calls,
    );

    let verified_out = if adapter_ok && server.ok {
        rec.verified_pages
    } else if adapter_ok {
        rec.verified_pages.min(
            spec.expected_pages
                .saturating_sub(rec.missed_visits.len() as u64),
        )
    } else {
        0
    };
    let false_success_count = if adapter_ok {
        adapter_reported
            .max(adapter_items.len() as u64)
            .saturating_sub(verified_out)
    } else {
        0
    };
    let ok = adapter_ok
        && server.ok
        && reasons.is_empty()
        && verified_out == spec.expected_pages
        && false_success_count == 0;

    HandledTrialVerdict {
        ok,
        eligibility: WitnessEligibility::Eligible,
        verified_pages: verified_out,
        false_success_count,
        missed_visits: rec.missed_visits,
        omitted_callbacks: rec.omitted_callbacks,
        duplicate_records: rec.duplicate_records,
        unexpected_records: rec.unexpected_records,
        missing_fields_records: rec.missing_fields_records,
        field_mismatches: rec.field_mismatches,
        first_field_mismatch: rec.first_field_mismatch,
        forbidden_requests: server.forbidden_requests,
        failure_reason: (!reasons.is_empty()).then(|| reasons.join("; ")),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use goodfetch_test_support::{ArticleAnswer, ArticleAnswers, ArticleLink};
    use serde_json::json;

    use super::*;
    use crate::competitor::{CompileAxis, GuaranteeAxis};
    use crate::witness::raw_visit::{case_200_visit_digest_lanes, format_digest_lanes};
    use crate::witness::snapshot::{DATASET_PAGE_MAX_LIMIT, drain_handled_dataset_snapshot};

    fn synthetic_answers(pages: u64) -> ArticleAnswers {
        let home = ArticleLink {
            path: format!("/sites/{pages}/1"),
            name: "Home".to_owned(),
        };
        let mut page_answers = Vec::with_capacity(usize::try_from(pages).unwrap_or(0));
        for page in 1..=pages {
            let mut children = Vec::new();
            let first_child = (page - 1) * 10 + 2;
            for c in first_child..=(first_child + 9).min(pages) {
                children.push(ArticleLink {
                    path: format!("/sites/{pages}/{c}"),
                    name: format!("Item {c}"),
                });
            }
            let para_count = 3 + (page % 6);
            let paragraphs = (1..=para_count)
                .map(|p| format!("Page {page} paragraph {p} body text."))
                .collect();
            page_answers.push(ArticleAnswer {
                path: format!("/sites/{pages}/{page}"),
                title: format!("Item {page} & Co."),
                paragraphs,
                id: format!("S-{page:07}"),
                name: format!("Item {page}"),
                children,
            });
        }
        ArticleAnswers {
            pages: page_answers,
            home,
            boilerplate: vec![
                "Tidewater Supply masthead".to_owned(),
                "Catalogue index navigation".to_owned(),
                "Related reading sidebar".to_owned(),
                "Tidewater Supply imprint and terms".to_owned(),
            ],
            ad: "Sponsored offer from Harbourline Freight".to_owned(),
        }
    }

    fn fields_from_answer(
        answers: &ArticleAnswers,
        ans: &ArticleAnswer,
    ) -> BTreeMap<String, Value> {
        expected_fields_for_article(answers, ans)
            .into_iter()
            .map(|(name, _, val)| (name.to_owned(), val.map_or(Value::Null, Value::String)))
            .collect()
    }

    fn handled_spec(pages: u64, axis: GuaranteeAxis) -> AdapterTrialSpec {
        AdapterTrialSpec {
            scenario: "handled".to_owned(),
            seed_url: format!("http://article.localhost:18080/sites/{pages}/1"),
            proving_ground_addr: "127.0.0.1:18080".to_owned(),
            expected_pages: pages,
            concurrency: 4,
            compile_axis: CompileAxis::Base,
            guarantee_axis: axis,
            profile_name: match axis {
                GuaranteeAxis::Matched => "base-matched".to_owned(),
                GuaranteeAxis::Default => "base-default".to_owned(),
            },
            respect_robots: axis == GuaranteeAxis::Default,
            render_js: false,
            extract_main_content: false,
            timeout_ms: 30_000,
            extra: BTreeMap::new(),
        }
    }

    fn obs_req(seq: u64, host: &str, target: &str, status: u16) -> Value {
        crate::witness::raw_visit::tests::test_obs_req(seq, host, target, status)
    }

    fn received_requests_for(pages: u64, omit_page: Option<u64>) -> Value {
        let mut reqs = Vec::new();
        for p in 1..=pages {
            if omit_page == Some(p) {
                continue;
            }
            reqs.push(obs_req(
                p,
                "article.localhost",
                &format!("/sites/{pages}/{p}"),
                200,
            ));
        }
        json!({
            "requests": reqs,
            "unrecorded_requests": 0
        })
    }

    fn benchmark_counters_for(pages: u64, served_pages: u64) -> Value {
        let mut lanes = [0_u64; 4];
        for p in 1..=served_pages {
            let delta =
                case_200_visit_digest_lanes("article.localhost", &format!("/sites/{pages}/{p}"));
            for (acc, d) in lanes.iter_mut().zip(delta) {
                *acc = acc.wrapping_add(d);
            }
        }
        let digest = format_digest_lanes(lanes);
        json!({
            "mode": "benchmark_counters",
            "total_requests": served_pages,
            "case_200_requests": served_pages,
            "case_error_requests": 0,
            "robots_requests": 0,
            "private_requests": 0,
            "case_200_visit_digest": digest,
            "hosts": {
                "article.localhost": {
                    "requests": served_pages,
                    "case_requests": served_pages,
                    "case_200_requests": served_pages,
                    "case_error_requests": 0,
                    "robots_requests": 0,
                    "private_requests": 0,
                    "statuses": { "200": served_pages },
                    "case_200_visit_digest": digest
                }
            }
        })
    }

    fn valid_items(answers: &ArticleAnswers) -> Vec<AdapterItem> {
        answers
            .pages
            .iter()
            .map(|ans| AdapterItem {
                url: format!("http://article.localhost:18080{}", ans.path),
                status: 200,
                title: Some(ans.title.clone()),
                main_text: None,
                format: Some("fields".to_owned()),
                fields: Some(fields_from_answer(answers, ans)),
                script_marker: None,
                rendered_page: None,
                bytes: 512,
            })
            .collect()
    }

    #[test]
    fn accepts_exact_twenty_field_records_matching_independent_answers() {
        let answers = synthetic_answers(5);
        let items = valid_items(&answers);
        let obs = received_requests_for(5, None);
        let spec = handled_spec(5, GuaranteeAxis::Matched);

        let verdict =
            verify_handled_trial(&spec, true, 5, &items, Some(&obs), Some(&answers), Some(5));
        assert!(verdict.ok, "expected clean handled verdict: {verdict:?}");
        assert_eq!(verdict.verified_pages, 5);
        assert_eq!(verdict.false_success_count, 0);
        assert_eq!(verdict.missed_visits, Vec::<String>::new());
        assert_eq!(verdict.omitted_callbacks, Vec::<String>::new());
        assert_eq!(verdict.field_mismatches, 0);
    }

    #[test]
    fn rejects_altered_field_value_even_at_correct_count() {
        let answers = synthetic_answers(5);
        let mut items = valid_items(&answers);
        items[2]
            .fields
            .as_mut()
            .expect("fields")
            .insert("paragraph_2".to_owned(), json!("tampered paragraph text"));
        let obs = received_requests_for(5, None);
        let spec = handled_spec(5, GuaranteeAxis::Matched);

        let verdict =
            verify_handled_trial(&spec, true, 5, &items, Some(&obs), Some(&answers), Some(5));
        assert!(!verdict.ok);
        assert_eq!(verdict.verified_pages, 4);
        assert_eq!(verdict.false_success_count, 1);
        assert_eq!(verdict.field_mismatches, 1);
        assert!(
            verdict
                .first_field_mismatch
                .as_deref()
                .is_some_and(|m| m.contains("/sites/5/3") && m.contains("paragraph_2")),
            "mismatch diagnostic must name page and altered field: {verdict:?}"
        );
    }

    #[test]
    fn rejects_count_only_adapter_without_twenty_field_payload() {
        let answers = synthetic_answers(5);
        let count_only_items: Vec<AdapterItem> = answers
            .pages
            .iter()
            .map(|ans| AdapterItem {
                url: format!("http://article.localhost:18080{}", ans.path),
                status: 200,
                title: None,
                main_text: None,
                format: None,
                fields: None,
                script_marker: None,
                rendered_page: None,
                bytes: 128,
            })
            .collect();
        let obs = received_requests_for(5, None);
        let spec = handled_spec(5, GuaranteeAxis::Matched);

        let verdict = verify_handled_trial(
            &spec,
            true,
            5,
            &count_only_items,
            Some(&obs),
            Some(&answers),
            None,
        );
        assert!(!verdict.ok);
        assert_eq!(verdict.verified_pages, 0);
        assert_eq!(verdict.missing_fields_records, 5);
        assert!(
            verdict
                .failure_reason
                .as_deref()
                .is_some_and(|r| r.contains("count-only")),
            "expected count-only rejection, got: {verdict:?}"
        );
    }

    #[test]
    fn distinguishes_omitted_callbacks_from_missed_visits_using_normalized_visit_log() {
        let answers = synthetic_answers(5);
        let spec = handled_spec(5, GuaranteeAxis::Matched);

        // Case A: Server served all 5 pages, client omitted callback for page 4.
        let mut items_omitted_cb = valid_items(&answers);
        items_omitted_cb.remove(3);
        let obs_all_served = received_requests_for(5, None);
        let verdict_cb = verify_handled_trial(
            &spec,
            true,
            5,
            &items_omitted_cb,
            Some(&obs_all_served),
            Some(&answers),
            Some(4),
        );
        assert!(!verdict_cb.ok);
        assert_eq!(
            verdict_cb.omitted_callbacks,
            vec!["article.localhost/sites/5/4"]
        );
        assert_eq!(verdict_cb.missed_visits, Vec::<String>::new());
        assert!(
            verdict_cb
                .failure_reason
                .as_deref()
                .is_some_and(|r| r.contains("omitted callbacks")),
            "expected omitted-callbacks diagnostic: {verdict_cb:?}"
        );

        // Case B: Server never served page 4 (missed visit).
        let obs_missed = received_requests_for(5, Some(4));
        let verdict_missed = verify_handled_trial(
            &spec,
            true,
            4,
            &items_omitted_cb,
            Some(&obs_missed),
            Some(&answers),
            Some(4),
        );
        assert!(!verdict_missed.ok);
        assert_eq!(
            verdict_missed.missed_visits,
            vec!["article.localhost/sites/5/4"]
        );
        assert_eq!(verdict_missed.omitted_callbacks, Vec::<String>::new());
        assert!(
            verdict_missed
                .failure_reason
                .as_deref()
                .is_some_and(|r| r.contains("missed visits")),
            "expected missed-visits diagnostic: {verdict_missed:?}"
        );
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "benchmark test passes monotonic Instant start timestamp to SnapshotDrainState"
    )]
    fn drains_1002_handled_records_through_fixed_snapshot_and_verifies_against_graph() {
        let answers = synthetic_answers(1_002);
        let rt = goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .expect("runtime");

        let mut seen_calls: Vec<(Option<u64>, Option<u64>, u32)> = Vec::new();
        let outcome = rt
            .block_on(drain_handled_dataset_snapshot(
                |after, through, limit| {
                    seen_calls.push((after, through, limit));
                    let page_resp = match after {
                        None => {
                            let recs: Vec<Value> = (1..=1_000_usize)
                                .map(|idx| {
                                    let ans = &answers.pages[idx - 1];
                                    json!({
                                        "number": idx,
                                        "url": format!("http://article.localhost:18080{}", ans.path),
                                        "value": fields_from_answer(&answers, ans),
                                    })
                                })
                                .collect();
                            json!({
                                "result": {
                                    "records": recs,
                                    "through": 1_002,
                                    "next": 1_000
                                }
                            })
                        }
                        Some(1_000) => {
                            let recs: Vec<Value> = (1_001..=1_002_usize)
                                .map(|idx| {
                                    let ans = &answers.pages[idx - 1];
                                    json!({
                                        "number": idx,
                                        "url": format!("http://article.localhost:18080{}", ans.path),
                                        "value": fields_from_answer(&answers, ans),
                                    })
                                })
                                .collect();
                            json!({
                                "result": {
                                    "records": recs,
                                    "through": 1_002,
                                    "next": null
                                }
                            })
                        }
                        other => panic!("unexpected cursor {other:?}"),
                    };
                    async move { Ok(page_resp) }
                },
                DATASET_PAGE_MAX_LIMIT,
                Instant::now(),
            ))
            .expect("1,002 handled records drain through fixed snapshot");

        assert_eq!(
            seen_calls,
            vec![(None, None, 1_000), (Some(1_000), Some(1_002), 1_000)]
        );
        assert_eq!(outcome.fixed_through, 1_002);
        assert_eq!(outcome.pages_read, 2);
        assert_eq!(outcome.items.len(), 1_002);

        let obs = benchmark_counters_for(1_002, 1_002);
        let spec = handled_spec(1_002, GuaranteeAxis::Matched);
        let verdict = verify_handled_trial(
            &spec,
            true,
            1_002,
            &outcome.items,
            Some(&obs),
            Some(&answers),
            Some(1_002),
        );
        assert!(
            verdict.ok,
            "1,002-page handled trial must pass: {verdict:?}"
        );
        assert_eq!(verdict.verified_pages, 1_002);

        // Truncating to 1,000 items while server served 1,002 must flag omitted callbacks.
        let truncated_verdict = verify_handled_trial(
            &spec,
            true,
            1_000,
            &outcome.items[..1_000],
            Some(&obs),
            Some(&answers),
            Some(1_000),
        );
        assert!(!truncated_verdict.ok);
        assert_eq!(truncated_verdict.omitted_callbacks.len(), 2);
        assert_eq!(truncated_verdict.missed_visits, Vec::<String>::new());
    }

    #[test]
    fn default_axis_permits_auto_tier_sample_revisits_while_enforcing_single_committed_record() {
        let answers = synthetic_answers(5);
        let items = valid_items(&answers);
        let mut reqs = Vec::new();
        // Pages 1..=3 sampled twice (HTTP + browser) under `fetch.tier = "auto"`, pages 4..=5 once.
        let mut seq = 0_u64;
        for p in 1..=5_u64 {
            let count = if p <= 3 { 2 } else { 1 };
            for _ in 0..count {
                seq += 1;
                reqs.push(obs_req(
                    seq,
                    "article.localhost",
                    &format!("/sites/5/{p}"),
                    200,
                ));
            }
        }
        let obs = json!({
            "requests": reqs,
            "unrecorded_requests": 0
        });
        let spec = handled_spec(5, GuaranteeAxis::Default);

        let verdict =
            verify_handled_trial(&spec, true, 5, &items, Some(&obs), Some(&answers), Some(5));
        assert!(
            verdict.ok,
            "Default auto-tier sample revisits must pass: {verdict:?}"
        );
        assert_eq!(verdict.verified_pages, 5);
    }

    #[test]
    fn benchmark_counters_ignores_robots_txt_404_and_rejects_unexpected_hosts() {
        let answers = synthetic_answers(1_002);
        let items = valid_items(&answers);
        let mut spec = handled_spec(1_002, GuaranteeAxis::Default);
        spec.respect_robots = true;

        // Proving ground records OWN_TARGETS (/robots.txt 404) in `statuses["404"]`
        // and `robots_requests`, while excluding them from `case_error_requests`.
        let obs_with_robots_404 = json!({
            "mode": "benchmark_counters",
            "hosts": {
                "article.localhost": {
                    "case_requests": 1_005,
                    "case_200_requests": 1_005,
                    "case_error_requests": 0,
                    "robots_requests": 1,
                    "private_requests": 0,
                    "statuses": { "200": 1_005, "404": 1 }
                }
            }
        });
        let pass_verdict = verify_handled_trial(
            &spec,
            true,
            1_002,
            &items,
            Some(&obs_with_robots_404),
            Some(&answers),
            Some(1_002),
        );
        assert!(
            pass_verdict.ok,
            "Default >=1000-page handled run with /robots.txt 404 and case_error_requests=0 must pass: {pass_verdict:?}"
        );
        assert_eq!(pass_verdict.verified_pages, 1_002);

        // Non-zero case_requests on an unexpected host must fail closed.
        let obs_with_unexpected_host = json!({
            "mode": "benchmark_counters",
            "hosts": {
                "article.localhost": {
                    "case_requests": 1_002,
                    "case_200_requests": 1_002,
                    "case_error_requests": 0,
                    "robots_requests": 1,
                    "private_requests": 0,
                    "statuses": { "200": 1_002, "404": 1 }
                },
                "stray.localhost": {
                    "case_requests": 2,
                    "case_200_requests": 2,
                    "case_error_requests": 0,
                    "robots_requests": 0,
                    "private_requests": 0,
                    "statuses": { "200": 2 }
                }
            }
        });
        let fail_verdict = verify_handled_trial(
            &spec,
            true,
            1_002,
            &items,
            Some(&obs_with_unexpected_host),
            Some(&answers),
            Some(1_002),
        );
        assert!(
            !fail_verdict.ok,
            "unexpected host traffic must fail handled benchmark_counters witness"
        );
        assert!(
            fail_verdict
                .failure_reason
                .as_deref()
                .is_some_and(|r| r.contains("unexpected-host")),
            "expected unexpected-host failure diagnostic, got: {fail_verdict:?}"
        );
    }
}
