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

use super::VisitAssessment;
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
    if fields.len() != HANDLED_FIELD_NAMES.len() {
        return Some(format!(
            "expected exactly 20 fields, received {}",
            fields.len()
        ));
    }
    for (name, kind, expected) in expected_fields_for_article(answers, answer) {
        let Some(value) = fields.get(name) else {
            return Some(format!(
                "missing field `{name}` (use null for absent values)"
            ));
        };
        let written = (!value.is_null()).then_some(value);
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
) -> Result<ServerVisitSummary, String> {
    let obs = observations.ok_or("handled witness missing Proving ground server observations")?;
    if obs.get("mode").and_then(Value::as_str) == Some(OBSERVATIONS_MODE_BENCHMARK_COUNTERS) {
        let strict = verify_raw_server_observations(graph, Some(obs));
        if let Some(reason) = strict.eligibility.reason() {
            return Err(reason.to_owned());
        }
        return Ok(ServerVisitSummary {
            ok: strict.ok,
            visited_200_identities: None,
            all_expected_served_by_server: strict.ok
                && strict.verified_pages == graph.expected_pages,
            missing_from_server: Vec::new(),
            forbidden_requests: strict.forbidden_requests,
            failure_reason: strict.failure_reason,
        });
    }
    if obs
        .get("unrecorded_requests")
        .is_some_and(|count| count.as_u64() != Some(0))
    {
        return Err("handled witness received an incomplete request log".to_owned());
    }
    let received = ReceivedRequests::read(obs)
        .map_err(|_| "handled witness could not decode Proving ground observations")?;
    if allow_auto_tier_sampling {
        return Ok(inspect_sampled_requests(graph, &received));
    }
    let strict = verify_raw_server_observations(graph, Some(obs));
    let visited: BTreeSet<NormalizedIdentity> = received
        .of_the_case()
        .filter(|r| r.method == "GET" && r.status == Some(200))
        .map(|r| NormalizedIdentity::from_parts(&r.host, &r.target))
        .collect();
    let missing_from_server: Vec<String> = graph
        .expected_200
        .difference(&visited)
        .map(NormalizedIdentity::display_key)
        .collect();
    Ok(ServerVisitSummary {
        ok: strict.ok,
        visited_200_identities: Some(visited),
        all_expected_served_by_server: missing_from_server.is_empty(),
        missing_from_server,
        forbidden_requests: strict.forbidden_requests,
        failure_reason: strict.failure_reason,
    })
}

fn inspect_sampled_requests(
    graph: &ExpectedRawGraph,
    received: &ReceivedRequests,
) -> ServerVisitSummary {
    // Default axis (`fetch.tier = "auto"`): each expected page must receive at
    // least one HTTP 200; up to `AUTO_TIER_SAMPLE_PAGES` pages may be fetched
    // twice (HTTP + browser sample comparison). Error responses and unexpected
    // identities are still rejected.
    let mut visited_counts: BTreeMap<NormalizedIdentity, u64> = BTreeMap::new();
    let mut unexpected: Vec<String> = Vec::new();
    let mut error_responses = 0_u64;
    let mut forbidden_requests = 0_u64;

    for req in received.every() {
        if graph.is_forbidden_target(&req.target)
            || (req.target == "/robots.txt"
                && !graph
                    .expected_host_200_counts
                    .contains_key(&normalize_host(&req.host)))
        {
            forbidden_requests = forbidden_requests.saturating_add(1);
        }
    }
    for req in received.of_the_case() {
        let id = NormalizedIdentity::from_parts(&req.host, &req.target);
        if req.method != "GET" {
            unexpected.push(id.display_key());
            continue;
        }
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
            _ => unexpected.push(id.display_key()),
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
    if visited_counts.values().any(|&count| count > 2) {
        reasons.push("auto-tier sampling revisited the same page more than once".to_owned());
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

/// Reconcile the small, independently reported set of repeated fetches with
/// the aggregate visit digest. Extra fetches cannot replace missing pages.
fn compact_article_samples(
    spec: &AdapterTrialSpec,
    observations: Option<&Value>,
) -> Result<Vec<u64>, String> {
    let Some(obs) = observations else {
        return Ok(Vec::new());
    };
    if spec.guarantee_axis != GuaranteeAxis::Default
        || obs.get("mode").and_then(Value::as_str) != Some(OBSERVATIONS_MODE_BENCHMARK_COUNTERS)
    {
        return Ok(Vec::new());
    }
    let Some(host) = obs["hosts"].get("article.localhost") else {
        // The site omits untouched hosts. Grant no revisits and let the
        // aggregate verifier distinguish zero visits from missing evidence.
        return Ok(Vec::new());
    };
    let Some(visited) = host["case_200_requests"].as_u64() else {
        return Err("handled witness missing article visit count".to_owned());
    };
    let extras = visited.saturating_sub(spec.expected_pages);
    if extras == 0 || extras > AUTO_TIER_SAMPLE_PAGES {
        // With no allowance, the ordinary witness rejects excessive traffic.
        return Ok(Vec::new());
    }
    let pages = host["article_revisits"].as_array().ok_or(
        "handled witness cannot verify distinct pages without bounded article revisit identities",
    )?;
    if pages.len() as u64 > AUTO_TIER_SAMPLE_PAGES {
        return Err("article revisit evidence exceeds the sampling bound".to_owned());
    }
    let mut samples = Vec::with_capacity(pages.len());
    for page in pages {
        let page = page.as_u64().ok_or("invalid article revisit identity")?;
        if samples.contains(&page) {
            // Sampling permits at most one extra visit to each page.
            return Ok(Vec::new());
        }
        samples.push(page);
    }
    Ok(samples)
}

fn ineligible_handled_verdict(reason: String) -> VisitAssessment<HandledTrialVerdict> {
    VisitAssessment::unavailable(HandledTrialVerdict {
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
    })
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
    graph: &ExpectedRawGraph,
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
        let Ok(id) = graph.client_identity(&item.url) else {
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
                    let discrepancy = if rec.format.as_deref() != Some("fields") {
                        Some("expected fields format".to_owned())
                    } else if rec.status != 200 && !(rec.status == 0 && server.ok) {
                        Some(format!("unverified HTTP status {}", rec.status))
                    } else {
                        first_field_discrepancy(answers, ans, fields)
                    };
                    if let Some(diff) = discrepancy {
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
    match handler_calls {
        Some(calls) if calls < expected_pages => reasons.push(format!(
            "omitted callbacks: client handler ran {calls}/{expected_pages} times"
        )),
        Some(calls) if calls > expected_pages => reasons.push(format!(
            "duplicate callbacks: client handler ran {calls}/{expected_pages} times"
        )),
        None => reasons.push("missing client handler callback count".into()),
        Some(_) => {}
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
    assess_handled_trial(
        spec,
        adapter_ok,
        adapter_reported,
        adapter_items,
        observations,
        answers,
        handler_calls,
    )
    .verdict
}

pub(crate) fn assess_handled_trial(
    spec: &AdapterTrialSpec,
    adapter_ok: bool,
    adapter_reported: u64,
    adapter_items: &[AdapterItem],
    observations: Option<&Value>,
    answers: Option<&ArticleAnswers>,
    handler_calls: Option<u64>,
) -> VisitAssessment<HandledTrialVerdict> {
    let samples = match compact_article_samples(spec, observations) {
        Ok(samples) => samples,
        Err(reason) => return ineligible_handled_verdict(reason),
    };
    let graph = match ExpectedRawGraph::with_article_samples(
        &spec.scenario,
        &spec.seed_url,
        spec.expected_pages,
        spec.respect_robots,
        &samples,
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
    let server = match inspect_server_visits(&graph, observations, allow_auto_tier_sampling) {
        Ok(server) => server,
        Err(reason) => return ineligible_handled_verdict(reason),
    };
    let rec = reconcile_handled_records(&graph, answers, adapter_items, &server);
    let mut reasons = collect_handled_failure_reasons(
        server.failure_reason.clone(),
        &rec,
        spec.expected_pages,
        handler_calls,
    );

    if adapter_reported != spec.expected_pages {
        reasons.push(format!(
            "reported {adapter_reported} pages, expected {}",
            spec.expected_pages
        ));
    }
    // Server work must be attested before crediting individual Records.
    // Permit partial delivery only for an observed callback per returned item.
    let verified_out =
        if adapter_ok && server.ok && handler_calls == Some(adapter_items.len() as u64) {
            rec.verified_pages.min(adapter_reported)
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

    let verdict = HandledTrialVerdict {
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
    };
    VisitAssessment {
        verdict,
        site_failure: server.failure_reason,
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

    fn benchmark_counters_for(pages: u64, revisits: &[u64]) -> Value {
        let mut lanes = [0_u64; 4];
        for p in (1..=pages).chain(revisits.iter().copied()) {
            let delta =
                case_200_visit_digest_lanes("article.localhost", &format!("/sites/{pages}/{p}"));
            for (acc, d) in lanes.iter_mut().zip(delta) {
                *acc = acc.wrapping_add(d);
            }
        }
        let served_pages = pages + revisits.len() as u64;
        let digest = format_digest_lanes(lanes);
        json!({
            "mode": "benchmark_counters",
            "total_requests": served_pages,
            "case_requests": served_pages,
            "case_200_requests": served_pages,
            "case_error_requests": 0,
            "robots_requests": 0,
            "private_requests": 0,
            "case_200_visit_digest": digest,
            "hosts": {
                "article.localhost": {
                    "requests": served_pages,
                    "case_requests": served_pages,
                    "article_revisits": revisits,
                    "case_301_requests": 0,
                    "case_301_visit_digest": format_digest_lanes([0;4]),
                    "case_non_get_requests": 0,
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

    #[rstest::rstest]
    #[case::extra_key("extra_key")]
    #[case::missing_null("missing_null")]
    #[case::wrong_format("format")]
    #[case::refuted_status("status")]
    #[case::wrong_scheme("scheme")]
    #[case::wrong_port("port")]
    #[case::missing_calls("missing_calls")]
    #[case::extra_calls("extra_calls")]
    #[case::underreported("count")]
    fn incomplete_or_inconsistent_handled_evidence_is_rejected(#[case] fault: &str) {
        let answers = synthetic_answers(1);
        let mut items = valid_items(&answers);
        let mut count = 1;
        let mut calls = Some(1);
        match fault {
            "extra_key" => {
                items[0]
                    .fields
                    .as_mut()
                    .expect("map")
                    .insert("extra".into(), Value::Null);
            }
            "missing_null" => {
                let fields = items[0].fields.as_mut().expect("map");
                let key = fields
                    .iter()
                    .find(|(_, value)| value.is_null())
                    .expect("absent child")
                    .0
                    .clone();
                fields.remove(&key);
            }
            "format" => items[0].format = Some("text".into()),
            "status" => items[0].status = 500,
            "scheme" => items[0].url = items[0].url.replace("http://", "https://"),
            "port" => items[0].url = items[0].url.replace("18080", "18081"),
            "missing_calls" => calls = None,
            "extra_calls" => calls = Some(2),
            "count" => count = 0,
            _ => unreachable!(),
        }
        let verdict = verify_handled_trial(
            &handled_spec(1, GuaranteeAxis::Matched),
            true,
            count,
            &items,
            Some(&received_requests_for(1, None)),
            Some(&answers),
            calls,
        );
        assert!(!verdict.ok, "{verdict:?}");
        assert!(verdict.failure_reason.is_some());
        assert_eq!(verdict.verified_pages, 0, "{fault}: {verdict:?}");
        assert_eq!(verdict.false_success_count, 1, "{fault}: {verdict:?}");
    }

    fn log_with_head_request() -> Value {
        let mut log = received_requests_for(5, None);
        log["requests"][0]["method"] = json!("HEAD");
        log
    }

    fn counters_with_head_request(revisits: &[u64]) -> Value {
        let mut counters = benchmark_counters_for(5, revisits);
        counters["hosts"]["article.localhost"]["case_non_get_requests"] = json!(1);
        counters
    }

    #[rstest::rstest]
    #[case::matched_full_failure(GuaranteeAxis::Matched, false, received_requests_for(5, None), 0)]
    #[case::default_full_failure(GuaranteeAxis::Default, false, received_requests_for(5, None), 0)]
    #[case::matched_compact_failure(GuaranteeAxis::Matched, false, benchmark_counters_for(5, &[]), 0)]
    #[case::default_compact_failure(GuaranteeAxis::Default, false, benchmark_counters_for(5, &[]), 0)]
    #[case::matched_full_head(GuaranteeAxis::Matched, true, log_with_head_request(), 5)]
    #[case::default_full_head(GuaranteeAxis::Default, true, log_with_head_request(), 5)]
    #[case::matched_compact_head(GuaranteeAxis::Matched, true, counters_with_head_request(&[]), 5)]
    #[case::default_compact_head(GuaranteeAxis::Default, true, counters_with_head_request(&[]), 5)]
    fn failed_adapter_or_refuted_server_cannot_claim_all_records(
        #[case] axis: GuaranteeAxis,
        #[case] adapter_ok: bool,
        #[case] observations: Value,
        #[case] false_successes: u64,
    ) {
        let answers = synthetic_answers(5);
        let items = valid_items(&answers);
        let spec = handled_spec(5, axis);

        let verdict = verify_handled_trial(
            &spec,
            adapter_ok,
            5,
            &items,
            Some(&observations),
            Some(&answers),
            Some(5),
        );

        assert!(!verdict.ok);
        assert!(verdict.eligibility.is_eligible(), "{verdict:?}");
        assert_eq!(verdict.verified_pages, 0);
        assert_eq!(verdict.false_success_count, false_successes);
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
        assert_eq!(verdict.missing_fields_records, 0);
        assert!(verdict.first_field_mismatch.is_some());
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
        assert_eq!(verdict.false_success_count, 5);
        assert_eq!(verdict.field_mismatches, 0);
        assert!(verdict.failure_reason.is_some());
    }

    #[rstest::rstest]
    #[case::omitted_callback(None, 5, 4, 1, &["article.localhost/sites/5/4"], &[])]
    #[case::missed_visit(Some(4), 4, 0, 4, &[], &["article.localhost/sites/5/4"])]
    fn distinguishes_omitted_callbacks_from_missed_visits_using_normalized_visit_log(
        #[case] unserved_page: Option<u64>,
        #[case] reported: u64,
        #[case] verified: u64,
        #[case] false_successes: u64,
        #[case] omitted_callbacks: &[&str],
        #[case] missed_visits: &[&str],
    ) {
        let answers = synthetic_answers(5);
        let spec = handled_spec(5, GuaranteeAxis::Matched);
        let mut items = valid_items(&answers);
        items.remove(3);
        let observations = received_requests_for(5, unserved_page);

        let verdict = verify_handled_trial(
            &spec,
            true,
            reported,
            &items,
            Some(&observations),
            Some(&answers),
            Some(4),
        );

        assert!(!verdict.ok);
        assert_eq!(verdict.verified_pages, verified);
        assert_eq!(verdict.false_success_count, false_successes);
        assert_eq!(verdict.omitted_callbacks, omitted_callbacks);
        assert_eq!(verdict.missed_visits, missed_visits);
        assert!(verdict.failure_reason.is_some());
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

        let obs = benchmark_counters_for(1_002, &[]);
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

    #[rstest::rstest]
    #[case::complete_with_revisits([1, 2, 2, 3, 4, 4, 5], true)]
    #[case::revisit_instead_of_page_five([1, 2, 2, 3, 4, 4, 1], false)]
    fn live_compact_article_revisits_cannot_replace_a_missing_page(
        #[case] pages: [u64; 7],
        #[case] ok: bool,
    ) {
        use crate::proving_ground::{ProvingGroundHandle, ProvingGroundLaunchOptions};
        let pg = ProvingGroundHandle::start_with_options(
            4777,
            None,
            &ProvingGroundLaunchOptions {
                benchmark_observations: true,
                ..ProvingGroundLaunchOptions::default()
            },
        )
        .expect("start local fixture");
        let host = "article.localhost";
        let answers = synthetic_answers(5);
        let mut items = valid_items(&answers);
        for (item, answer) in items.iter_mut().zip(&answers.pages) {
            item.url = pg.url(host, &answer.path);
        }
        let mut spec = handled_spec(5, GuaranteeAxis::Default);
        spec.seed_url = pg.url(host, "/sites/5/1");
        spec.proving_ground_addr = pg.address().to_string();
        for page in pages {
            assert_eq!(
                pg.http_get(Some(host), &format!("/sites/5/{page}"))
                    .expect("article")
                    .0,
                200
            );
        }
        let obs = pg.observations().expect("server observations");
        let verdict =
            verify_handled_trial(&spec, true, 5, &items, Some(&obs), Some(&answers), Some(5));
        assert_eq!(verdict.ok, ok, "{pages:?}: {verdict:?}");
    }

    #[rstest::rstest]
    #[case::missing_hosts("", "hosts")]
    #[case::missing_visit_count("/hosts/article.localhost", "case_200_requests")]
    #[case::missing_digest("", "case_200_visit_digest")]
    fn incomplete_compact_evidence_cannot_diagnose_a_refused_delivery(
        #[case] location: &str,
        #[case] key: &str,
    ) {
        let answers = synthetic_answers(5);
        let spec = handled_spec(5, GuaranteeAxis::Default);
        let mut counters = benchmark_counters_for(5, &[]);
        let map = counters
            .pointer_mut(location)
            .unwrap()
            .as_object_mut()
            .unwrap();
        assert!(map.remove(key).is_some());

        let verdict =
            verify_handled_trial(&spec, false, 0, &[], Some(&counters), Some(&answers), None);

        assert!(!verdict.ok);
        assert!(!verdict.eligibility.is_eligible(), "{verdict:?}");
        assert_eq!(verdict.verified_pages, 0);
        assert_eq!(verdict.false_success_count, 0);
    }

    fn all_articles() -> Value {
        benchmark_counters_for(1_000, &[])
    }

    fn no_article_visits() -> Value {
        let mut counters = benchmark_counters_for(0, &[]);
        counters["hosts"] = json!({});
        counters
    }

    fn with_unrelated_host(mut counters: Value) -> Value {
        // A host can contribute bytes without recording any case or policy traffic.
        let mut other = benchmark_counters_for(0, &[])["hosts"]["article.localhost"].take();
        other["bytes"] = json!({"received": 1, "sent": 0});
        counters["hosts"]["other.localhost"] = other;
        counters
    }

    fn replace_digest(mut counters: Value, pointer: &str, digest: Value) -> Value {
        *counters.pointer_mut(pointer).expect("existing digest") = digest;
        counters
    }

    const TOTAL: &str = "/case_200_visit_digest";
    const ARTICLE: &str = "/hosts/article.localhost/case_200_visit_digest";
    const REDIRECT: &str = "/hosts/article.localhost/case_301_visit_digest";
    const OTHER: &str = "/hosts/other.localhost/case_200_visit_digest";
    const OTHER_REDIRECT: &str = "/hosts/other.localhost/case_301_visit_digest";

    #[derive(Debug)]
    struct CompactEvidence {
        eligible: bool,
        site_failure: bool,
        // (success, verified pages, false successes) for a refusal and a claim.
        outcomes: [(bool, u64, u64); 2],
    }

    const UNUSABLE: CompactEvidence = CompactEvidence {
        eligible: false,
        site_failure: false,
        outcomes: [(false, 0, 0); 2],
    };
    const CONTRADICTION: CompactEvidence = CompactEvidence {
        eligible: true,
        site_failure: true,
        outcomes: [(false, 0, 0), (false, 0, 1_000)],
    };
    const MATCH: CompactEvidence = CompactEvidence {
        eligible: true,
        site_failure: false,
        outcomes: [(false, 0, 0), (true, 1_000, 0)],
    };

    #[rstest::rstest]
    #[case::untouched(GuaranteeAxis::Default, no_article_visits(), CONTRADICTION)]
    #[case::only_bytes(
        GuaranteeAxis::Default,
        with_unrelated_host(no_article_visits()),
        CONTRADICTION
    )]
    #[case::empty(GuaranteeAxis::Default, replace_digest(no_article_visits(), TOTAL, json!("")), UNUSABLE)]
    #[case::short(GuaranteeAxis::Default, replace_digest(no_article_visits(), TOTAL, json!("0".repeat(63))), UNUSABLE)]
    #[case::long(GuaranteeAxis::Default, replace_digest(no_article_visits(), TOTAL, json!("0".repeat(65))), UNUSABLE)]
    #[case::uppercase(GuaranteeAxis::Default, replace_digest(no_article_visits(), TOTAL, json!("A".repeat(64))), UNUSABLE)]
    #[case::nonhex(GuaranteeAxis::Default, replace_digest(no_article_visits(), TOTAL, json!("z".repeat(64))), UNUSABLE)]
    #[case::null(
        GuaranteeAxis::Default,
        replace_digest(no_article_visits(), TOTAL, Value::Null),
        UNUSABLE
    )]
    #[case::number(GuaranteeAxis::Default, replace_digest(no_article_visits(), TOTAL, json!(0)), UNUSABLE)]
    #[case::only_other(
        GuaranteeAxis::Default,
        replace_digest(with_unrelated_host(no_article_visits()), OTHER, json!("")),
        UNUSABLE
    )]
    #[case::only_other_redirect(
        GuaranteeAxis::Default,
        replace_digest(with_unrelated_host(no_article_visits()), OTHER_REDIRECT, json!("")),
        UNUSABLE
    )]
    #[case::bad_total(GuaranteeAxis::Default, replace_digest(all_articles(), TOTAL, json!("")), UNUSABLE)]
    #[case::bad_article(GuaranteeAxis::Default, replace_digest(all_articles(), ARTICLE, json!("")), UNUSABLE)]
    #[case::bad_redirect(GuaranteeAxis::Default, replace_digest(all_articles(), REDIRECT, json!("")), UNUSABLE)]
    #[case::bad_other(
        GuaranteeAxis::Default,
        replace_digest(with_unrelated_host(all_articles()), OTHER, json!("")),
        UNUSABLE
    )]
    #[case::bad_other_redirect(
        GuaranteeAxis::Default,
        replace_digest(with_unrelated_host(all_articles()), OTHER_REDIRECT, json!("")),
        UNUSABLE
    )]
    #[case::wrong_total(
        GuaranteeAxis::Default,
        replace_digest(all_articles(), TOTAL, json!("f".repeat(64))),
        CONTRADICTION
    )]
    #[case::wrong_article(
        GuaranteeAxis::Default,
        replace_digest(all_articles(), ARTICLE, json!("f".repeat(64))),
        CONTRADICTION
    )]
    #[case::wrong_redirect(
        GuaranteeAxis::Default,
        replace_digest(all_articles(), REDIRECT, json!("f".repeat(64))),
        CONTRADICTION
    )]
    #[case::complete(GuaranteeAxis::Default, all_articles(), MATCH)]
    #[case::complete_and_bytes(GuaranteeAxis::Default, with_unrelated_host(all_articles()), MATCH)]
    #[case::wrong_other_default(
        GuaranteeAxis::Default,
        replace_digest(with_unrelated_host(all_articles()), OTHER, json!(format!("{:064x}", 1))),
        CONTRADICTION
    )]
    #[case::wrong_other_redirect_default(
        GuaranteeAxis::Default,
        replace_digest(with_unrelated_host(all_articles()), OTHER_REDIRECT, json!(format!("{:064x}", 1))),
        CONTRADICTION
    )]
    #[case::wrong_other_matched(
        GuaranteeAxis::Matched,
        replace_digest(with_unrelated_host(all_articles()), OTHER, json!(format!("{:064x}", 1))),
        CONTRADICTION
    )]
    #[case::wrong_other_redirect_matched(
        GuaranteeAxis::Matched,
        replace_digest(with_unrelated_host(all_articles()), OTHER_REDIRECT, json!(format!("{:064x}", 1))),
        CONTRADICTION
    )]
    fn compact_visit_evidence_distinguishes_unusable_data_from_contradictions(
        #[case] axis: GuaranteeAxis,
        #[case] counters: Value,
        #[case] evidence: CompactEvidence,
        #[values(false, true)] claimed: bool,
    ) {
        let answers = synthetic_answers(1_000);
        let spec = handled_spec(1_000, axis);
        let (reported, items, calls) = if claimed {
            (1_000, valid_items(&answers), Some(1_000))
        } else {
            (0, Vec::new(), None)
        };
        let (ok, credit, false_successes) = evidence.outcomes[usize::from(claimed)];

        let VisitAssessment {
            verdict,
            site_failure,
        } = assess_handled_trial(
            &spec,
            claimed,
            reported,
            &items,
            Some(&counters),
            Some(&answers),
            calls,
        );

        assert_eq!(site_failure.is_some(), evidence.site_failure);
        assert_eq!(
            verdict.eligibility.is_eligible(),
            evidence.eligible,
            "{:?}",
            verdict.failure_reason
        );
        assert_eq!(verdict.ok, ok);
        assert_eq!(verdict.verified_pages, credit);
        assert_eq!(verdict.false_success_count, false_successes);
    }

    fn counters_claiming_revisits(claims: Value) -> Value {
        let mut samples = benchmark_counters_for(5, &[2, 4]);
        samples["hosts"]["article.localhost"]["article_revisits"] = claims;
        samples
    }

    fn log_with_unexpected_robots_request() -> Value {
        let mut log = received_requests_for(5, None);
        log["requests"].as_array_mut().expect("log").push(obs_req(
            6,
            "stray.localhost",
            "/robots.txt",
            404,
        ));
        log
    }

    #[rstest::rstest]
    #[case::exact_revisits(benchmark_counters_for(5, &[2, 4]), true, true)]
    #[case::missing_identities(counters_claiming_revisits(Value::Null), false, false)]
    #[case::substituted_identity(counters_claiming_revisits(json!([1, 4])), false, true)]
    #[case::repeated_identity(benchmark_counters_for(5, &[2, 2]), false, true)]
    #[case::compact_head(counters_with_head_request(&[2, 4]), false, true)]
    #[case::full_head(log_with_head_request(), false, true)]
    #[case::unexpected_robots_request(log_with_unexpected_robots_request(), false, true)]
    fn default_samples_require_exact_revisit_identities_and_get_requests(
        #[case] observations: Value,
        #[case] ok: bool,
        #[case] eligible: bool,
    ) {
        let answers = synthetic_answers(5);
        let items = valid_items(&answers);
        let mut spec = handled_spec(5, GuaranteeAxis::Default);
        spec.respect_robots = true;

        let verdict = verify_handled_trial(
            &spec,
            true,
            5,
            &items,
            Some(&observations),
            Some(&answers),
            Some(5),
        );

        assert_eq!(verdict.ok, ok, "{verdict:?}");
        assert_eq!(verdict.eligibility.is_eligible(), eligible, "{verdict:?}");
    }

    #[rstest::rstest]
    #[case::robots_only(false, true, 1_002, 0)]
    #[case::stray_host(true, false, 0, 1_002)]
    fn benchmark_counters_ignores_robots_txt_404_and_rejects_unexpected_hosts(
        #[case] stray_host: bool,
        #[case] ok: bool,
        #[case] verified: u64,
        #[case] false_successes: u64,
    ) {
        let answers = synthetic_answers(1_002);
        let items = valid_items(&answers);
        let mut spec = handled_spec(1_002, GuaranteeAxis::Default);
        spec.respect_robots = true;

        // Robots responses count in statuses but never in case_error_requests.
        let mut obs = benchmark_counters_for(1_002, &[1, 2, 3]);
        obs["robots_requests"] = json!(1);
        obs["hosts"]["article.localhost"]["robots_requests"] = json!(1);
        obs["hosts"]["article.localhost"]["statuses"]["404"] = json!(1);
        obs["total_requests"] = json!(1_006);
        obs["hosts"]["article.localhost"]["requests"] = json!(1_006);
        if stray_host {
            obs["hosts"]["stray.localhost"] = json!({
                "case_requests": 2, "case_200_requests": 2, "case_error_requests": 0,
                "case_301_requests": 0, "case_non_get_requests": 0, "robots_requests": 0,
                "case_301_visit_digest": format_digest_lanes([0; 4]),
                "case_200_visit_digest": format_digest_lanes([0; 4]),
            });
        }

        let verdict = verify_handled_trial(
            &spec,
            true,
            1_002,
            &items,
            Some(&obs),
            Some(&answers),
            Some(1_002),
        );

        assert_eq!(verdict.ok, ok, "{verdict:?}");
        assert_eq!(verdict.verified_pages, verified);
        assert_eq!(verdict.false_success_count, false_successes);
        assert!(verdict.eligibility.is_eligible(), "{verdict:?}");
    }
}
