//! Canonical per-navigation C4 Provenance owner (ADR 0047, ADR 0048, ADR 0140
//! Q4; spec #4751, ticket #4794).
//!
//! Every navigation is keyed by [`NavigationKey`] (`page_id`, `loader_id`),
//! pinning frames (main frame, same-process subframes, and out-of-process
//! iframes) to their owning main-frame navigation across Page reuse.
//!
//! Per ADR 0140 Q4, each navigation admits:
//! - at most `1` ordinary C4 Provenance entry (`ordinary_entries <= 1`),
//! - at most `1` additional consent C4 Provenance entry ONLY when the Consent
//!   prompt runner actually acted (`consent_extra_entries <= u64::from(consent_acted)`),
//! - Filter-list retries (`blocking_off`) accounted separately from C4's
//!   ordinary and consent bounds,
//! - non-runner actors (`Person`, `GuardLift`, `OrdinaryFiltering`,
//!   `DecisionProvider`, `AgentEffect`) kept strictly separate from runner
//!   consent evidence and granting no extra C4 allowance,
//! - optional Site preferences metadata (`#4063`) coordinated on the ordinary
//!   entry without emitting a duplicate event.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use goodfetch_protocol::page::PageId;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::sync::Mutex;

/// Unique key for one navigation across frames and Page reuse.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct NavigationKey {
    /// The Page ID serving this navigation.
    pub page_id: PageId,
    /// The browser `loaderId` of the owning main-frame document.
    pub loader_id: String,
}

impl NavigationKey {
    /// Constructs a navigation key from `page_id` and main-frame `loader_id`.
    pub fn new(page_id: PageId, loader_id: impl Into<String>) -> Self {
        Self {
            page_id,
            loader_id: loader_id.into(),
        }
    }
}

impl fmt::Display for NavigationKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.page_id.0, self.loader_id)
    }
}

/// Independent witness proving that the Consent prompt runner actually
/// intervened on a navigation (ADR 0140 Q4).
///
/// Detection alone, temporary opacity pre-hiding, suppressed/unlanded input,
/// an attempted/failed stylesheet write, or an unknown result MUST NOT produce
/// any variant of this enum.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RunnerInterventionWitness {
    /// A trusted runner input click actually landed through the guard.
    DeliveredInput {
        /// The frame where the click landed.
        frame_id: String,
    },
    /// A state-changing main-world vendor consent API call succeeded or a
    /// consent cookie/storage diff (or fixture witness) changed vendor state.
    VendorStateChange {
        /// The frame where vendor state changed.
        frame_id: String,
        /// Snippet name, storage diff summary, or fixture witness detail.
        detail: String,
    },
    /// The runner applied an effective final hiding stylesheet (`sheets.set`
    /// succeeded with non-empty, non-prehide CSS on a current document while
    /// answering). Proves NO visitor choice (`proves_visitor_choice == false`).
    EffectiveFinalHide {
        /// The frame whose sheet received the final hiding rules.
        frame_id: String,
    },
}

impl RunnerInterventionWitness {
    /// Whether this witness proves a visitor's consent choice (as opposed to
    /// merely hiding a readable notice without answering).
    pub const fn can_prove_visitor_choice(&self) -> bool {
        match self {
            Self::DeliveredInput { .. } | Self::VendorStateChange { .. } => true,
            Self::EffectiveFinalHide { .. } => false,
        }
    }
}

/// Actor that produced a consent-related or navigation-adjacent event.
///
/// Only [`Self::Runner`] evidence counts toward the runner's conditional `+1`
/// C4 Provenance allowance; every other actor is kept strictly separate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProvenanceActor {
    /// The built-in Consent prompt runner.
    Runner,
    /// A person answering during a Human pause (`consent.on_wall: ask`).
    Person,
    /// A Guard lift restoring a hidden element so an action can reach it.
    GuardLift,
    /// Ordinary Filter-list network or cosmetic filtering.
    OrdinaryFiltering,
    /// A Decision provider call.
    DecisionProvider,
    /// An Agent's own Effect / page action.
    AgentEffect,
}

/// What the Consent prompt runner reported for one prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsentOutcomeKind {
    /// The prompt was refused.
    Refused,
    /// A notice with no refusal leaving content readable was hidden.
    Hidden,
    /// The prompt was left untouched (e.g. `consent.handling: detect` or framed).
    Left,
    /// Refusal failed (next step or fallback may follow on the same navigation).
    Failed,
    /// A consent wall on an approved domain was accepted.
    Accepted,
    /// A consent wall was left as `consent_required`.
    Wall,
}

/// Post-action verification state reported separately from the outcome and actor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsentVerification {
    /// The runner verified the prompt disappeared afterwards (`verified: true`).
    Verified,
    /// The runner checked and the prompt remained (`verified: false`).
    Unverified,
    /// No verification status was reported (`verified: None`).
    Unknown,
}

impl From<Option<bool>> for ConsentVerification {
    fn from(value: Option<bool>) -> Self {
        match value {
            Some(true) => Self::Verified,
            Some(false) => Self::Unverified,
            None => Self::Unknown,
        }
    }
}

/// One ordered runner consent outcome on a navigation, retaining frame,
/// document URL, actor, outcome kind, verification, and whether it proves a
/// visitor's consent choice.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsentOutcomeRecord {
    /// Frame where this outcome occurred.
    pub frame_id: String,
    /// Document URL where this outcome occurred.
    pub document_url: String,
    /// Actor that produced this outcome (`Runner`).
    pub actor: ProvenanceActor,
    /// Actual outcome reported.
    pub outcome: ConsentOutcomeKind,
    /// Rule name (vendor rule or `heuristic`).
    pub rule: String,
    /// Verification state, separate from outcome and actor.
    pub verification: ConsentVerification,
    /// Whether this outcome proves a visitor's consent choice. Always `false`
    /// for `Hidden`, `Left`, `Wall`, `Failed`, or when only `EffectiveFinalHide`
    /// was witnessed.
    pub proves_visitor_choice: bool,
}

/// A non-runner event recorded on a navigation, kept separate from the Consent
/// prompt runner's evidence and granting no C4 consent allowance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NonRunnerEvent {
    /// Non-runner actor (`Person`, `GuardLift`, `OrdinaryFiltering`,
    /// `DecisionProvider`, or `AgentEffect`).
    pub actor: ProvenanceActor,
    /// Short event kind (`accepted_by_person`, `guard_lift`, `page_blocking`, etc.).
    pub kind: String,
    /// Optional frame or domain detail.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Optional Site preferences metadata coordinated with `#4063` on the ordinary
/// navigation Provenance entry without duplicating a C4 event.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SitePreferencesNote {
    /// Declared `site_preferences.purpose` (ADR 0016 kebab-case).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
    /// Response `Content-Usage` header signal when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_usage: Option<String>,
    /// Response `tdm-reservation` header signal when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tdm_reservation: Option<String>,
}

/// Which C4 Provenance slot an emitted entry claimed on its navigation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProvenanceSlot {
    /// The navigation's at-most-one ordinary C4 Provenance entry.
    Ordinary,
    /// The navigation's conditional `+1` C4 Provenance entry (allowed ONLY
    /// when a qualifying runner intervention witness was observed).
    ConsentExtra,
}

/// Deferred built-in detector judgement held until `consent_verdict` finishes
/// so a passive consent observation (`Left`, `Wall`, `Failed`) can claim the
/// navigation's single ordinary C4 slot without exceeding `1` entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeferredOrdinary {
    /// The Session ID of the judged page.
    pub session_id: String,
    /// The judged document's URL.
    pub url: String,
    /// The built-in detector verdict (`"passed"` or `"login_page"`).
    pub verdict: &'static str,
}

/// Per-navigation Provenance accounting record maintained by
/// [`NavigationProvenance`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NavigationRecord {
    /// Ordinary C4 Provenance entries emitted for this navigation (`<= 1`).
    pub ordinary_entries: u64,
    /// Additional consent C4 Provenance entries emitted for this navigation
    /// (`<= u64::from(self.consent_acted())`).
    pub consent_extra_entries: u64,
    /// Filter-list retry Provenance entries (`blocking_off` retries), accounted
    /// separately from C4 ordinary/consent entries.
    pub filter_list_retry_entries: u64,
    /// Learned-off `blocking_off` Provenance entries on domains where blocking
    /// was previously learned off, accounted separately.
    pub filter_list_learned_entries: u64,
    /// Qualifying runner intervention witnesses observed on this navigation.
    pub witnesses: Vec<RunnerInterventionWitness>,
    /// Ordered runner consent outcomes across frames on this navigation
    /// (preserving sequences such as `Failed` -> `Hidden`).
    pub outcomes: Vec<ConsentOutcomeRecord>,
    /// Non-runner events observed on this navigation, kept strictly separate
    /// from runner consent evidence.
    pub non_runner_events: Vec<NonRunnerEvent>,
    /// Optional Site preferences metadata (`#4063`) attached to the ordinary
    /// entry without duplicating an event.
    pub site_preferences: Option<SitePreferencesNote>,
    /// Deferred built-in detector judgement waiting for `consent_verdict`.
    pending_ordinary: Option<DeferredOrdinary>,
}

impl NavigationRecord {
    /// Whether the Consent prompt runner actually acted on this navigation
    /// (at least one qualifying [`RunnerInterventionWitness`] was witnessed).
    pub fn consent_acted(&self) -> bool {
        !self.witnesses.is_empty()
    }

    /// Total C4 Provenance entries emitted for this navigation (excluding
    /// separately-accounted Filter-list retries).
    pub const fn total_c4_entries(&self) -> u64 {
        self.ordinary_entries + self.consent_extra_entries
    }

    /// Maximum C4 Provenance entries permitted for this navigation under Q4.
    pub fn c4_allowance(&self) -> u64 {
        1 + u64::from(self.consent_acted())
    }

    /// Whether the runner's evidence on this navigation proves a visitor's
    /// consent choice. Always `false` when only `EffectiveFinalHide` occurred
    /// or no `Refused`/`Accepted` outcome was backed by a choice witness.
    pub fn proves_visitor_choice(&self) -> bool {
        self.witnesses
            .iter()
            .any(RunnerInterventionWitness::can_prove_visitor_choice)
            && self.outcomes.iter().any(|o| o.proves_visitor_choice)
    }

    /// Validates this navigation against ADR 0140 Q4 using `independent_acted`
    /// (an independent witness of whether the runner intervened on `key`).
    pub fn check_q4(
        &self,
        key: &NavigationKey,
        independent_acted: bool,
    ) -> Result<(), Q4Violation> {
        let extra_allowance = u64::from(independent_acted);
        let total_allowance = 1 + extra_allowance;
        if self.ordinary_entries > 1 {
            return Err(Q4Violation {
                key: key.clone(),
                ordinary_entries: self.ordinary_entries,
                consent_extra_entries: self.consent_extra_entries,
                consent_acted: independent_acted,
                reason: format!(
                    "ordinary Provenance entries ({}) exceeded per-navigation bound of 1",
                    self.ordinary_entries
                ),
            });
        }
        if self.consent_extra_entries > extra_allowance {
            return Err(Q4Violation {
                key: key.clone(),
                ordinary_entries: self.ordinary_entries,
                consent_extra_entries: self.consent_extra_entries,
                consent_acted: independent_acted,
                reason: format!(
                    "consent extra Provenance entries ({}) exceeded conditional bound of {extra_allowance} (consent_acted={independent_acted})",
                    self.consent_extra_entries
                ),
            });
        }
        if self.total_c4_entries() > total_allowance {
            return Err(Q4Violation {
                key: key.clone(),
                ordinary_entries: self.ordinary_entries,
                consent_extra_entries: self.consent_extra_entries,
                consent_acted: independent_acted,
                reason: format!(
                    "total C4 Provenance entries ({}) exceeded per-navigation allowance of {total_allowance} (consent_acted={independent_acted})",
                    self.total_c4_entries()
                ),
            });
        }
        Ok(())
    }
}

/// Violation of ADR 0140 Q4's per-navigation Provenance bounds on one
/// navigation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Q4Violation {
    /// The offending navigation key.
    pub key: NavigationKey,
    /// Ordinary C4 entries observed on this navigation.
    pub ordinary_entries: u64,
    /// Consent extra C4 entries observed on this navigation.
    pub consent_extra_entries: u64,
    /// Whether an independent witness confirmed runner consent intervention.
    pub consent_acted: bool,
    /// Human-readable reason.
    pub reason: String,
}

impl fmt::Display for Q4Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Q4 violation on navigation {}: {} (ordinary={}, consent_extra={}, consent_acted={})",
            self.key,
            self.reason,
            self.ordinary_entries,
            self.consent_extra_entries,
            self.consent_acted
        )
    }
}

impl std::error::Error for Q4Violation {}

/// Outcome of requesting a C4 Provenance emission slot from
/// [`NavigationProvenance`] for a runner consent outcome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsentEmissionDecision {
    /// The C4 slot granted, if any (`None` when the navigation already used
    /// its allowed slot(s), e.g., a second intervention or late passive outcome
    /// after the ordinary slot was already claimed).
    pub slot: Option<ProvenanceSlot>,
    /// Whether a qualifying runner intervention witness was observed on this
    /// navigation.
    pub witnessed_intervention: bool,
    /// Whether this outcome proves a visitor's consent choice.
    pub proves_visitor_choice: bool,
    /// Snapshot of all ordered outcomes recorded so far on this navigation
    /// (including this one), preserving e.g. `Failed` -> `Hidden`.
    pub ordered_outcomes: Vec<ConsentOutcomeRecord>,
}

/// Canonical per-Run owner of C4 Provenance accounting across all navigations
/// (`BrowserRun::navigation_provenance`). Clones share the same underlying
/// state.
#[derive(Clone, Default)]
pub struct NavigationProvenance {
    records: Arc<Mutex<BTreeMap<NavigationKey, NavigationRecord>>>,
}

impl fmt::Debug for NavigationProvenance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.records.lock();
        f.debug_struct("NavigationProvenance")
            .field("navigations", &guard.len())
            .finish()
    }
}

impl NavigationProvenance {
    /// Creates an empty per-Run C4 Provenance ledger.
    pub fn new() -> Self {
        Self::default()
    }

    /// Attaches optional Site preferences metadata (`#4063`) onto `key` so the
    /// ordinary navigation entry can carry it without emitting a duplicate C4
    /// event.
    pub fn attach_site_preferences(&self, key: &NavigationKey, note: SitePreferencesNote) {
        let mut records = self.records.lock();
        records.entry(key.clone()).or_default().site_preferences = Some(note);
    }

    /// Records a qualifying runner intervention witness on `key`.
    pub fn record_witness(&self, key: &NavigationKey, witness: RunnerInterventionWitness) {
        let mut records = self.records.lock();
        records
            .entry(key.clone())
            .or_default()
            .witnesses
            .push(witness);
    }

    /// Records a non-runner event (`Person`, `GuardLift`, `OrdinaryFiltering`,
    /// `DecisionProvider`, `AgentEffect`) on `key`. Never grants a runner
    /// consent allowance.
    ///
    /// # Panics
    ///
    /// Debug-asserts that `event.actor != ProvenanceActor::Runner`.
    pub fn record_non_runner(&self, key: &NavigationKey, event: NonRunnerEvent) {
        debug_assert_ne!(
            event.actor,
            ProvenanceActor::Runner,
            "runner events must go through record_witness / record_consent_outcome"
        );
        if event.actor == ProvenanceActor::Runner {
            return;
        }
        let mut records = self.records.lock();
        records
            .entry(key.clone())
            .or_default()
            .non_runner_events
            .push(event);
    }

    /// Records a Filter-list retry Provenance entry on `key`, strictly separate
    /// from C4's ordinary and consent bounds.
    pub fn record_filter_list_retry(&self, key: &NavigationKey) {
        let mut records = self.records.lock();
        records
            .entry(key.clone())
            .or_default()
            .filter_list_retry_entries += 1;
    }

    /// Records a learned-off `blocking_off` Provenance entry on `key`, strictly
    /// separate from C4's ordinary and consent bounds.
    pub fn record_filter_list_learned(&self, key: &NavigationKey) {
        let mut records = self.records.lock();
        records
            .entry(key.clone())
            .or_default()
            .filter_list_learned_entries += 1;
    }

    /// Defers the built-in detector's ordinary C4 entry on `key` until
    /// `consent_verdict` finishes so a passive consent observation (`Left`,
    /// `Wall`, `Failed`) can claim the single ordinary slot.
    pub fn defer_ordinary(&self, key: &NavigationKey, deferred: DeferredOrdinary) {
        let mut records = self.records.lock();
        let record = records.entry(key.clone()).or_default();
        if record.ordinary_entries == 0 {
            record.pending_ordinary = Some(deferred);
        }
    }

    /// Claims the ordinary C4 Provenance slot on `key` immediately if not
    /// already claimed. Returns `Some(site_preferences)` when granted, or
    /// `None` when `ordinary_entries` is already `1`.
    pub fn claim_ordinary(&self, key: &NavigationKey) -> Option<Option<SitePreferencesNote>> {
        let mut records = self.records.lock();
        let record = records.entry(key.clone()).or_default();
        record.pending_ordinary = None;
        if record.ordinary_entries == 0 {
            record.ordinary_entries = 1;
            Some(record.site_preferences.clone())
        } else {
            None
        }
    }

    /// Flushes any deferred built-in detector ordinary entry on `key`,
    /// returning `(DeferredOrdinary, Option<SitePreferencesNote>)` ONLY when
    /// the ordinary slot is still unclaimed (`ordinary_entries == 0`), in which
    /// case it marks `ordinary_entries = 1`.
    pub fn flush_deferred_ordinary(
        &self,
        key: &NavigationKey,
    ) -> Option<(DeferredOrdinary, Option<SitePreferencesNote>)> {
        let mut records = self.records.lock();
        let record = records.get_mut(key)?;
        let deferred = record.pending_ordinary.take()?;
        if record.ordinary_entries == 0 {
            record.ordinary_entries = 1;
            Some((deferred, record.site_preferences.clone()))
        } else {
            None
        }
    }

    /// Flushes all deferred built-in detector ordinary entries belonging to
    /// `page_id` (used when `consent_verdict` finishes without an explicit
    /// loader ID).
    pub fn flush_deferred_for_page(
        &self,
        page_id: &PageId,
    ) -> Vec<(NavigationKey, DeferredOrdinary, Option<SitePreferencesNote>)> {
        let mut records = self.records.lock();
        let mut flushed = Vec::new();
        for (key, record) in records.iter_mut() {
            if &key.page_id != page_id {
                continue;
            }
            if let Some(deferred) = record.pending_ordinary.take()
                && record.ordinary_entries == 0
            {
                record.ordinary_entries = 1;
                flushed.push((key.clone(), deferred, record.site_preferences.clone()));
            }
        }
        flushed
    }

    /// Records a runner consent outcome on `key`, retaining ordered outcomes
    /// across frames and deciding whether to emit a C4 Provenance entry (and in
    /// which slot).
    ///
    /// - When a qualifying witness exists (`consent_acted() == true`):
    ///   - Grants [`ProvenanceSlot::ConsentExtra`] if `consent_extra_entries == 0`
    ///     (leaving the ordinary slot free for `by_built_in`).
    ///   - Grants `None` on subsequent interventions on the same navigation
    ///     ("Multiple interventions still admit at most one extra entry"), while
    ///     still retaining the outcome in `record.outcomes`.
    /// - When NO qualifying witness exists (`consent_acted() == false`):
    ///   - Grants [`ProvenanceSlot::Ordinary`] if `ordinary_entries == 0`
    ///     (clearing any deferred `by_built_in` so total C4 entries stay `1`
    ///     while preserving `Left`/`Wall`/`Failed` in Provenance!).
    ///   - Grants `None` if `ordinary_entries >= 1` (e.g. a second frame's
    ///     passive outcome or a late passive outcome), while still retaining
    ///     the outcome in `record.outcomes`.
    pub fn record_consent_outcome(
        &self,
        key: &NavigationKey,
        frame_id: String,
        document_url: String,
        outcome: ConsentOutcomeKind,
        rule: String,
        verification: ConsentVerification,
    ) -> ConsentEmissionDecision {
        let mut records = self.records.lock();
        let record = records.entry(key.clone()).or_default();
        let witnessed_intervention = record.consent_acted();
        let has_choice_witness = record
            .witnesses
            .iter()
            .any(RunnerInterventionWitness::can_prove_visitor_choice);
        let proves_visitor_choice = matches!(
            outcome,
            ConsentOutcomeKind::Refused | ConsentOutcomeKind::Accepted
        ) && has_choice_witness;
        record.outcomes.push(ConsentOutcomeRecord {
            frame_id,
            document_url,
            actor: ProvenanceActor::Runner,
            outcome,
            rule,
            verification,
            proves_visitor_choice,
        });
        let slot = if witnessed_intervention {
            if record.consent_extra_entries == 0 {
                record.consent_extra_entries = 1;
                Some(ProvenanceSlot::ConsentExtra)
            } else {
                None
            }
        } else if record.ordinary_entries == 0 {
            record.ordinary_entries = 1;
            record.pending_ordinary = None;
            Some(ProvenanceSlot::Ordinary)
        } else {
            None
        };
        ConsentEmissionDecision {
            slot,
            witnessed_intervention,
            proves_visitor_choice,
            ordered_outcomes: record.outcomes.clone(),
        }
    }

    /// Returns a cloned snapshot of all per-navigation records recorded in this
    /// Run.
    pub fn snapshot(&self) -> BTreeMap<NavigationKey, NavigationRecord> {
        self.records.lock().clone()
    }

    /// Verifies ADR 0140 Q4 per-navigation bounds across every recorded
    /// navigation, using each navigation's own recorded witnesses.
    pub fn verify_q4(&self) -> Result<(), Vec<Q4Violation>> {
        let snapshot = self.snapshot();
        verify_records_q4(&snapshot, |_, record| record.consent_acted())
    }
}

/// Verifies ADR 0140 Q4 per-navigation bounds across `records`, using the
/// caller-supplied `independent_acted` predicate (for example, an independent
/// fixture/browser witness that does NOT trust the trace's own claims).
pub fn verify_records_q4(
    records: &BTreeMap<NavigationKey, NavigationRecord>,
    mut independent_acted: impl FnMut(&NavigationKey, &NavigationRecord) -> bool,
) -> Result<(), Vec<Q4Violation>> {
    let mut violations = Vec::new();
    for (key, record) in records {
        let acted = independent_acted(key, record);
        if let Err(violation) = record.check_q4(key, acted) {
            violations.push(violation);
        }
    }
    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

/// Summary parsed from JSONL Run trace Provenance entries for independent Q4
/// verification (used by B2 `examples/counts.rs` and counted-work tests).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedProvenanceSummary {
    /// Per-navigation C4 and Filter-list retry accounting reconstructed from
    /// Provenance JSONL lines.
    pub by_navigation: BTreeMap<NavigationKey, NavigationRecord>,
    /// Total C4 Provenance entries (`ordinary + consent_extra`) across all
    /// navigations.
    pub total_c4_entries: u64,
    /// Total Filter-list retry entries (`blocking_off` retries) observed
    /// separately from C4.
    pub total_filter_list_retries: u64,
    /// Total non-runner entries (`accepted_by_person`, `page_blocking`, etc.)
    /// observed separately from C4.
    pub total_non_runner_entries: u64,
}

/// Parses JSONL Provenance entries into per-navigation [`NavigationRecord`]s so
/// any trace reader or benchmark harness can verify Q4 bounds per navigation
/// against independent site/browser witnesses.
pub fn parse_provenance_entries(entries: &[Value]) -> ParsedProvenanceSummary {
    let mut summary = ParsedProvenanceSummary::default();
    for entry in entries {
        let Some(action) = entry.get("action").and_then(Value::as_str) else {
            continue;
        };
        let page_id = entry
            .get("page_id")
            .and_then(Value::as_str)
            .map(|id| PageId(id.to_owned()));
        let loader_id = entry
            .get("loader_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        match action {
            "page_weakly_checked" => {
                if let (Some(page_id), Some(loader_id)) = (page_id, loader_id) {
                    let key = NavigationKey::new(page_id, loader_id);
                    summary
                        .by_navigation
                        .entry(key)
                        .or_default()
                        .ordinary_entries += 1;
                    summary.total_c4_entries += 1;
                }
            }
            "consent" => {
                let actor = entry
                    .get("actor")
                    .and_then(Value::as_str)
                    .unwrap_or_else(|| {
                        if entry.get("answer").and_then(Value::as_str) == Some("accepted_by_person")
                        {
                            "person"
                        } else {
                            "runner"
                        }
                    });
                if actor != "runner" {
                    summary.total_non_runner_entries += 1;
                    if let (Some(page_id), Some(loader_id)) = (page_id, loader_id) {
                        let key = NavigationKey::new(page_id, loader_id);
                        summary
                            .by_navigation
                            .entry(key)
                            .or_default()
                            .non_runner_events
                            .push(NonRunnerEvent {
                                actor: ProvenanceActor::Person,
                                kind: entry
                                    .get("answer")
                                    .and_then(Value::as_str)
                                    .unwrap_or("consent")
                                    .to_owned(),
                                detail: entry
                                    .get("domain")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned),
                            });
                    }
                    continue;
                }
                if let (Some(page_id), Some(loader_id)) = (page_id, loader_id) {
                    let key = NavigationKey::new(page_id, loader_id);
                    let record = summary.by_navigation.entry(key).or_default();
                    let slot = entry.get("slot").and_then(Value::as_str);
                    match slot {
                        Some("ordinary") => record.ordinary_entries += 1,
                        _ => record.consent_extra_entries += 1,
                    }
                    summary.total_c4_entries += 1;
                }
            }
            "blocking_off" => {
                let is_learned = entry.get("reason").and_then(Value::as_str) == Some("learned");
                if let (Some(page_id), Some(loader_id)) = (page_id, loader_id) {
                    let key = NavigationKey::new(page_id, loader_id);
                    let record = summary.by_navigation.entry(key).or_default();
                    if is_learned {
                        record.filter_list_learned_entries += 1;
                    } else {
                        record.filter_list_retry_entries += 1;
                    }
                }
                if !is_learned {
                    summary.total_filter_list_retries += 1;
                }
            }
            _ => {
                summary.total_non_runner_entries += 1;
            }
        }
    }
    summary
}

/// Builds the JSON Provenance payload for a built-in detector verdict,
/// optionally attaching `#4063` Site preferences metadata without emitting a
/// duplicate event.
pub fn build_weakly_checked_entry(
    key: &NavigationKey,
    deferred: &DeferredOrdinary,
    site_preferences: Option<&SitePreferencesNote>,
) -> Value {
    let mut object = Map::new();
    object.insert("action".to_owned(), json!("page_weakly_checked"));
    object.insert("page_id".to_owned(), json!(&key.page_id));
    object.insert("loader_id".to_owned(), json!(&key.loader_id));
    object.insert("session_id".to_owned(), json!(&deferred.session_id));
    object.insert("url".to_owned(), json!(&deferred.url));
    object.insert("verdict".to_owned(), json!(deferred.verdict));
    object.insert("slot".to_owned(), json!(ProvenanceSlot::Ordinary));
    if let Some(prefs) = site_preferences {
        object.insert("site_preferences".to_owned(), json!(prefs));
    }
    Value::Object(object)
}

/// Whether CSS `text` sent in `Message::Sheet` represents an effective final
/// hiding rule rather than an empty clear (unprehide) or temporary opacity
/// pre-hide.
///
/// In `runner.js`:
/// - Pre-hiding sets `{ opacity: 0 !important; z-index: -1 !important; pointer-events: none !important; }`.
/// - Unprehiding sends an empty string `""`.
/// - Final hiding sets `display: none` (or `visibility: hidden` or other
///   non-prehide hiding declarations).
pub fn is_final_hide_sheet(css: &str) -> bool {
    let trimmed = css.trim();
    if trimmed.is_empty() {
        return false;
    }
    let mut saw_block = false;
    for segment in trimmed.split('}') {
        let Some((_, body)) = segment.split_once('{') else {
            continue;
        };
        let body = body.trim();
        if body.is_empty() {
            continue;
        }
        saw_block = true;
        if !is_temporary_prehide_declarations(body) {
            return true;
        }
    }
    // Any non-empty CSS without braces cannot be a valid hiding rule.
    let _ = saw_block;
    false
}

/// Whether every CSS declaration in `body` belongs exclusively to temporary
/// opacity pre-hiding (`opacity: 0`, `z-index: -1`, `pointer-events: none`).
fn is_temporary_prehide_declarations(body: &str) -> bool {
    let mut has_opacity_zero = false;
    for decl in body.split(';') {
        let decl = decl.trim();
        if decl.is_empty() {
            continue;
        }
        let Some((prop, val)) = decl.split_once(':') else {
            return false;
        };
        let prop = prop.trim().to_ascii_lowercase();
        let val = val
            .trim()
            .trim_end_matches("!important")
            .trim()
            .to_ascii_lowercase();
        match (prop.as_str(), val.as_str()) {
            ("opacity", "0" | "0.0") => has_opacity_zero = true,
            ("z-index", "-1") | ("pointer-events", "none") => {}
            _ => return false,
        }
    }
    has_opacity_zero
}

/// Whether an autoconsent main-world `eval` `snippet` actually mutates vendor
/// consent state (as opposed to read-only detection, readiness, or status
/// check snippets).
pub fn is_vendor_state_changing_snippet(snippet: &str) -> bool {
    matches!(
        snippet,
        "EVAL_DIDOMI_OPT_OUT"
            | "EVAL_CONSENTMANAGER_3"
            | "EVAL_CONSENTMANAGER_4"
            | "EVAL_CONSENTMANAGER_NCMP_REJECT"
            | "EVAL_CONSENTMANAGER_NCMP_ACCEPT"
            | "EVAL_COOKIEBOT_3"
            | "EVAL_KLARO_TRY_API_OPT_OUT"
            | "EVAL_COOKIE_LAW_INFO_0"
            | "EVAL_COOKIEINFORMATION_0"
            | "EVAL_COOKIEINFORMATION_1"
            | "EVAL_EZOIC_0"
            | "EVAL_TARTEAUCITRON_0"
            | "EVAL_TARTEAUCITRON_1"
            | "EVAL_TEALIUM_1"
            | "EVAL_TEALIUM_DONOTSELL"
            | "EVAL_TEALIUM_2"
            | "EVAL_THEFREEDICTIONARY_0"
            | "EVAL_THEFREEDICTIONARY_1"
            | "EVAL_USERCENTRICS_API_2"
            | "EVAL_USERCENTRICS_API_3"
    )
}

#[cfg(test)]
mod tests;
