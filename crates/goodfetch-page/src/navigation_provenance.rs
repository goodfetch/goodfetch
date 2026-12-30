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
//!
//! Size: one concern — the canonical per-navigation C4 Provenance ledger
//! (`NavigationKey`, witness & outcome types, bounded per-Run `Ledger`,
//! Q4 verifier, JSONL parser, and CSS/snippet classifiers), kept together so
//! slot accounting and witness validation share one source of truth.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::ops::Bound;
use std::sync::Arc;

use goodfetch_engine::site_preferences::parse_response_headers;
use goodfetch_protocol::page::PageId;
use goodfetch_protocol::site_preferences::{Purpose, TdmReservation};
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
    /// The frame where this intervention witness occurred.
    pub fn frame_id(&self) -> &str {
        match self {
            Self::DeliveredInput { frame_id }
            | Self::VendorStateChange { frame_id, .. }
            | Self::EffectiveFinalHide { frame_id } => frame_id,
        }
    }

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
    /// Short event kind (`accepted_by_person`, `pause_ended_no_change`,
    /// `pause_ended_unknown`, `guard_lift`, `page_blocking`, etc.).
    pub kind: String,
    /// Optional frame or domain detail.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Optional Site preferences metadata coordinated with `#4063` on the ordinary
/// navigation Provenance entry without duplicating a C4 event.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SitePreferencesNote {
    /// Declared `site_preferences.purpose` (ADR 0016 kebab-case).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<Purpose>,
    /// Valid RFC 9651 lowercase `Content-Usage` dictionary preferences
    /// (`true` for `y`, `false` for `n`), last valid value winning per key.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub content_usage: BTreeMap<String, bool>,
    /// Valid W3C `TDMRep` `tdm-reservation` header value (`1` -> `reserved`,
    /// `0` -> `not_reserved`), last valid value winning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tdm_reservation: Option<TdmReservation>,
}

impl SitePreferencesNote {
    /// Builds a [`SitePreferencesNote`] from the Run's declared `purpose` and
    /// HTTP response headers (`Content-Usage` and `tdm-reservation`), parsed
    /// canonically via [`parse_response_headers`]. Always records `purpose`;
    /// leaves `content_usage` empty and `tdm_reservation` `None` (zero extra
    /// allocations) when neither header declared a valid preference.
    #[must_use]
    pub fn from_response<'a>(
        purpose: Purpose,
        headers: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Self {
        let (content_usage, tdm_reservation) = match parse_response_headers(headers) {
            Some(prefs) => (prefs.content_usage, prefs.tdm_reservation),
            None => (BTreeMap::new(), None),
        };
        Self {
            purpose: Some(purpose),
            content_usage,
            tdm_reservation,
        }
    }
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

/// Witnessed `Action::Failed` consent outcome deferred while waiting to see
/// whether a fallback (`Hidden` / `Refused` / `Accepted` / `Left` / `Wall`)
/// arrives on the same navigation before claiming [`ProvenanceSlot::ConsentExtra`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingFailedConsent {
    /// Frame where the failed outcome occurred.
    pub frame_id: String,
    /// Document URL where the failed outcome occurred.
    pub document_url: String,
    /// Rule name (vendor rule or `heuristic`).
    pub rule: String,
    /// Post-action verification state.
    pub verification: ConsentVerification,
}

/// Emission data returned when flushing a deferred witnessed `Failed` outcome
/// into [`ProvenanceSlot::ConsentExtra`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlushedFailedConsent {
    /// The deferred failed outcome metadata.
    pub failed: PendingFailedConsent,
    /// Snapshot of all ordered outcomes recorded on this navigation.
    pub ordered_outcomes: Vec<ConsentOutcomeRecord>,
}

/// Pending deferred ordinary and witnessed-failed Provenance entries drained
/// atomically when a Page closes or is released to the Spare pool.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PrunedPageProvenance {
    /// Deferred built-in detector ordinary entries whose `Ordinary` slot was
    /// still unclaimed at teardown.
    pub ordinary: Vec<(NavigationKey, DeferredOrdinary, Option<SitePreferencesNote>)>,
    /// Deferred witnessed `Failed` consent entries whose `ConsentExtra` slot
    /// was still unclaimed at teardown.
    pub failed: Vec<(NavigationKey, FlushedFailedConsent)>,
}

impl PrunedPageProvenance {
    /// Whether no pending Provenance entries needed flushing at teardown.
    pub fn is_empty(&self) -> bool {
        self.ordinary.is_empty() && self.failed.is_empty()
    }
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
    /// Deferred witnessed `Failed` outcomes keyed by `frame_id`, waiting for
    /// either a fallback or settlement so they can claim `ConsentExtra` without
    /// starving `Failed -> Hidden` or letting a sibling frame's `Settled` steal
    /// another frame's pending fallback.
    pending_failed_extra: BTreeMap<String, PendingFailedConsent>,
    /// Monotonic highest sheet order applied per frame for `EffectiveFinalHide`
    /// witness updates, preventing an earlier concurrent task returning late
    /// from revoking or overwriting a newer sheet's witness.
    final_hide_order: BTreeMap<String, u64>,
}

impl NavigationRecord {
    /// Whether this navigation holds an active deferred Provenance entry that
    /// eviction should preserve over settled entries.
    fn has_pending(&self) -> bool {
        self.pending_ordinary.is_some() || !self.pending_failed_extra.is_empty()
    }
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
    /// or no `Refused`/`Accepted` outcome was backed by a choice witness in
    /// the same frame.
    pub fn proves_visitor_choice(&self) -> bool {
        self.outcomes.iter().any(|outcome| {
            outcome.proves_visitor_choice
                && self.witnesses.iter().any(|witness| {
                    witness.frame_id() == outcome.frame_id && witness.can_prove_visitor_choice()
                })
        })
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
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "Q4 violation on navigation {key}: {reason} (ordinary={ordinary_entries}, consent_extra={consent_extra_entries}, consent_acted={consent_acted})"
)]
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
    /// Optional Site preferences metadata (`#4063`) carried forward when this
    /// consent outcome claims [`ProvenanceSlot::Ordinary`].
    pub site_preferences: Option<SitePreferencesNote>,
}

/// Maximum per-navigation provenance records retained concurrently for a
/// single open Page before oldest settled navigations are evicted (ADR 0040).
/// Keeps active and recent navigations alive for late prompts while bounding
/// memory on long-lived pages.
const MAX_RECORDS_PER_PAGE: usize = 32;

/// Maximum per-navigation provenance records retained concurrently across an
/// entire Run before oldest settled navigations are evicted (ADR 0040).
const MAX_RECORDS_PER_RUN: usize = 4096;

/// Maximum closed/released `PageId` tombstones retained concurrently per Run
/// so late or in-flight `recorded()` calls after `prune_page` cannot resurrect
/// a zeroed `NavigationRecord` or emit a 2nd `Ordinary` C4 entry while memory
/// stays strictly bounded (ADR 0040, ADR 0140 Q4).
const MAX_CLOSED_PAGES: usize = 4096;

#[derive(Clone, Debug)]
struct LedgerEntry {
    last_touched: u64,
    record: NavigationRecord,
}

#[derive(Default)]
struct Ledger {
    records: BTreeMap<NavigationKey, LedgerEntry>,
    order: VecDeque<(u64, NavigationKey)>,
    next_seq: u64,
    closed_pages: BTreeSet<PageId>,
    closed_pages_order: VecDeque<PageId>,
}

impl Ledger {
    fn touch_or_insert(&mut self, key: &NavigationKey) -> &mut NavigationRecord {
        self.next_seq = self.next_seq.saturating_add(1);
        let seq = self.next_seq;
        if let Some(entry) = self.records.get_mut(key) {
            entry.last_touched = seq;
            self.order.push_back((seq, key.clone()));
            self.compact_order_if_needed();
            return &mut self
                .records
                .get_mut(key)
                .expect("invariant: checked key presence")
                .record;
        }
        self.records.insert(
            key.clone(),
            LedgerEntry {
                last_touched: seq,
                record: NavigationRecord::default(),
            },
        );
        self.order.push_back((seq, key.clone()));
        self.evict_page_excess(&key.page_id, key);
        self.evict_run_excess(key);
        &mut self
            .records
            .get_mut(key)
            .expect("invariant: just inserted key")
            .record
    }

    fn evict_page_excess(&mut self, page_id: &PageId, keep: &NavigationKey) {
        let start = NavigationKey::new(page_id.clone(), String::new());
        let mut count = 0usize;
        let mut oldest_settled: Option<(u64, NavigationKey)> = None;
        let mut oldest_any: Option<(u64, NavigationKey)> = None;
        for (k, entry) in self
            .records
            .range((Bound::Included(start), Bound::Unbounded))
        {
            if &k.page_id != page_id {
                break;
            }
            count += 1;
            if k == keep {
                continue;
            }
            if !entry.record.has_pending()
                && oldest_settled
                    .as_ref()
                    .is_none_or(|(seq, _)| entry.last_touched < *seq)
            {
                oldest_settled = Some((entry.last_touched, k.clone()));
            }
            if oldest_any
                .as_ref()
                .is_none_or(|(seq, _)| entry.last_touched < *seq)
            {
                oldest_any = Some((entry.last_touched, k.clone()));
            }
        }
        if count > MAX_RECORDS_PER_PAGE
            && let Some((_, victim)) = oldest_settled.or(oldest_any)
        {
            self.records.remove(&victim);
        }
    }

    fn evict_run_excess(&mut self, keep: &NavigationKey) {
        let mut skipped: Vec<(u64, NavigationKey)> = Vec::new();
        while self.records.len() > MAX_RECORDS_PER_RUN {
            let Some((seq, candidate)) = self.order.pop_front() else {
                break;
            };
            let Some(entry) = self.records.get(&candidate) else {
                continue;
            };
            if entry.last_touched != seq {
                // Superseded by a newer touch of `candidate` later in `order`.
                continue;
            }
            if &candidate == keep || entry.record.has_pending() {
                skipped.push((seq, candidate));
                continue;
            }
            self.records.remove(&candidate);
        }
        for item in skipped.into_iter().rev() {
            self.order.push_front(item);
        }
        // Hard-cap fallback: if every remaining record has pending work, evict
        // the oldest non-`keep` entry so Run memory stays strictly bounded.
        while self.records.len() > MAX_RECORDS_PER_RUN {
            let Some((seq, candidate)) = self.order.pop_front() else {
                break;
            };
            if &candidate == keep {
                self.order.push_back((seq, candidate));
                break;
            }
            let Some(entry) = self.records.get(&candidate) else {
                continue;
            };
            if entry.last_touched != seq {
                continue;
            }
            self.records.remove(&candidate);
        }
        self.compact_order_if_needed();
    }

    fn compact_order_if_needed(&mut self) {
        if self.order.len() > self.records.len().saturating_mul(2).max(64) {
            self.order.retain(|(seq, k)| {
                self.records
                    .get(k)
                    .is_some_and(|entry| entry.last_touched == *seq)
            });
        }
    }

    fn is_closed(&self, page_id: &PageId) -> bool {
        self.closed_pages.contains(page_id)
    }

    fn tombstone_page(&mut self, page_id: &PageId) {
        if self.closed_pages.insert(page_id.clone()) {
            self.closed_pages_order.push_back(page_id.clone());
            while self.closed_pages_order.len() > MAX_CLOSED_PAGES {
                if let Some(evicted) = self.closed_pages_order.pop_front() {
                    self.closed_pages.remove(&evicted);
                }
            }
        }
    }

    fn drain_and_prune_page(&mut self, page_id: &PageId) -> PrunedPageProvenance {
        let start = NavigationKey::new(page_id.clone(), String::new());
        let mut pruned = PrunedPageProvenance::default();
        let mut victims = Vec::new();
        for (key, entry) in self
            .records
            .range_mut((Bound::Included(start), Bound::Unbounded))
        {
            if &key.page_id != page_id {
                break;
            }
            if let Some(deferred) = entry.record.pending_ordinary.take()
                && entry.record.ordinary_entries == 0
            {
                entry.record.ordinary_entries = 1;
                pruned.ordinary.push((
                    key.clone(),
                    deferred,
                    entry.record.site_preferences.clone(),
                ));
            }
            if let Some((_, failed)) = entry.record.pending_failed_extra.pop_last() {
                entry.record.pending_failed_extra.clear();
                if entry.record.consent_acted() && entry.record.consent_extra_entries == 0 {
                    entry.record.consent_extra_entries = 1;
                    pruned.failed.push((
                        key.clone(),
                        FlushedFailedConsent {
                            failed,
                            ordered_outcomes: entry.record.outcomes.clone(),
                        },
                    ));
                }
            }
            victims.push(key.clone());
        }
        for victim in victims {
            self.records.remove(&victim);
        }
        self.tombstone_page(page_id);
        self.compact_order_if_needed();
        pruned
    }

    fn prune_page(&mut self, page_id: &PageId) {
        let _ = self.drain_and_prune_page(page_id);
    }
}

/// Canonical per-Run owner of C4 Provenance accounting across all navigations
/// (`BrowserRun::navigation_provenance`). Clones share the same underlying
/// state.
#[derive(Clone, Default)]
pub struct NavigationProvenance {
    ledger: Arc<Mutex<Ledger>>,
}

impl fmt::Debug for NavigationProvenance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.ledger.lock();
        f.debug_struct("NavigationProvenance")
            .field("navigations", &guard.records.len())
            .finish()
    }
}

impl NavigationProvenance {
    /// Creates an empty per-Run C4 Provenance ledger.
    pub fn new() -> Self {
        Self::default()
    }

    /// Atomically drains any unflushed deferred ordinary and witnessed-failed
    /// Provenance entries for `page_id`, removes `page_id`'s records, and
    /// tombstones `page_id` so late or in-flight calls cannot resurrect a
    /// zeroed `NavigationRecord` or emit a 2nd `Ordinary` C4 entry.
    pub fn drain_and_prune_page(&self, page_id: &PageId) -> PrunedPageProvenance {
        self.ledger.lock().drain_and_prune_page(page_id)
    }

    /// Prunes and tombstones all navigation provenance records belonging to
    /// `page_id` once the Page closes or is released back to the spare pool.
    pub fn prune_page(&self, page_id: &PageId) {
        self.ledger.lock().prune_page(page_id);
    }

    /// Attaches optional Site preferences metadata (`#4063`) onto `key` so the
    /// ordinary navigation entry can carry it without emitting a duplicate C4
    /// event.
    pub fn attach_site_preferences(&self, key: &NavigationKey, note: SitePreferencesNote) {
        let mut ledger = self.ledger.lock();
        if ledger.is_closed(&key.page_id) {
            return;
        }
        ledger.touch_or_insert(key).site_preferences = Some(note);
    }

    /// Attaches optional Site preferences metadata (`#4063`) onto `key` only
    /// when none is already attached: zero-cost (never invokes `build` and
    /// does not touch LRU order) when `ResponseReceived` already populated it.
    pub fn attach_site_preferences_if_absent(
        &self,
        key: &NavigationKey,
        build: impl FnOnce() -> SitePreferencesNote,
    ) {
        let mut ledger = self.ledger.lock();
        if ledger.is_closed(&key.page_id) {
            return;
        }
        if ledger
            .records
            .get(key)
            .is_some_and(|entry| entry.record.site_preferences.is_some())
        {
            return;
        }
        ledger.touch_or_insert(key).site_preferences = Some(build());
    }

    /// Records a qualifying runner intervention witness on `key`.
    pub fn record_witness(&self, key: &NavigationKey, witness: RunnerInterventionWitness) {
        let mut ledger = self.ledger.lock();
        if ledger.is_closed(&key.page_id) {
            return;
        }
        ledger.touch_or_insert(key).witnesses.push(witness);
    }

    /// Applies an ordered `EffectiveFinalHide` witness update for `frame_id` on
    /// `key` at monotonic `order`. If a higher `order` was already applied for
    /// `(key, frame_id)`, this stale update is ignored so an earlier concurrent
    /// task returning late can never revoke or overwrite a newer sheet's witness.
    pub fn apply_final_hide_witness(
        &self,
        key: &NavigationKey,
        frame_id: &str,
        order: Option<u64>,
        is_final_hide: bool,
    ) {
        let mut ledger = self.ledger.lock();
        if ledger.is_closed(&key.page_id) {
            return;
        }
        if !is_final_hide && order.is_none() && !ledger.records.contains_key(key) {
            return;
        }
        let record = ledger.touch_or_insert(key);
        if let Some(order) = order {
            if record
                .final_hide_order
                .get(frame_id)
                .is_some_and(|&last| order < last)
            {
                return;
            }
            record.final_hide_order.insert(frame_id.to_owned(), order);
        }
        if is_final_hide {
            let already_recorded = record.witnesses.iter().any(|witness| {
                matches!(
                    witness,
                    RunnerInterventionWitness::EffectiveFinalHide { frame_id: f } if f == frame_id
                )
            });
            if !already_recorded {
                record
                    .witnesses
                    .push(RunnerInterventionWitness::EffectiveFinalHide {
                        frame_id: frame_id.to_owned(),
                    });
            }
        } else {
            record.witnesses.retain(|witness| {
                !matches!(
                    witness,
                    RunnerInterventionWitness::EffectiveFinalHide { frame_id: f } if f == frame_id
                )
            });
        }
    }

    /// Revokes any `EffectiveFinalHide` witness previously recorded for
    /// `frame_id` on `key` (for example when a subsequent `Message::Sheet`
    /// clears the frame's hiding stylesheet back to empty `""` or non-hiding
    /// CSS).
    pub fn revoke_final_hide(&self, key: &NavigationKey, frame_id: &str) {
        self.apply_final_hide_witness(key, frame_id, None, false);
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
        let mut ledger = self.ledger.lock();
        if ledger.is_closed(&key.page_id) {
            return;
        }
        ledger.touch_or_insert(key).non_runner_events.push(event);
    }

    /// Records a Filter-list retry Provenance entry on `key`, strictly separate
    /// from C4's ordinary and consent bounds.
    pub fn record_filter_list_retry(&self, key: &NavigationKey) {
        let mut ledger = self.ledger.lock();
        if ledger.is_closed(&key.page_id) {
            return;
        }
        ledger.touch_or_insert(key).filter_list_retry_entries += 1;
    }

    /// Records a learned-off `blocking_off` Provenance entry on `key`, strictly
    /// separate from C4's ordinary and consent bounds.
    pub fn record_filter_list_learned(&self, key: &NavigationKey) {
        let mut ledger = self.ledger.lock();
        if ledger.is_closed(&key.page_id) {
            return;
        }
        ledger.touch_or_insert(key).filter_list_learned_entries += 1;
    }

    /// Defers the built-in detector's ordinary C4 entry on `key` until
    /// `consent_verdict` finishes so a passive consent observation (`Left`,
    /// `Wall`, `Failed`) can claim the single ordinary slot.
    pub fn defer_ordinary(&self, key: &NavigationKey, deferred: DeferredOrdinary) {
        let mut ledger = self.ledger.lock();
        if ledger.is_closed(&key.page_id) {
            return;
        }
        let record = ledger.touch_or_insert(key);
        if record.ordinary_entries == 0 {
            record.pending_ordinary = Some(deferred);
        }
    }

    /// Claims the ordinary C4 Provenance slot on `key` immediately if not
    /// already claimed. Returns `Some(site_preferences)` when granted, or
    /// `None` when `ordinary_entries` is already `1`.
    pub fn claim_ordinary(&self, key: &NavigationKey) -> Option<Option<SitePreferencesNote>> {
        let mut ledger = self.ledger.lock();
        if ledger.is_closed(&key.page_id) {
            return None;
        }
        let record = ledger.touch_or_insert(key);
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
        let mut ledger = self.ledger.lock();
        let record = &mut ledger.records.get_mut(key)?.record;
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
    /// loader ID), scanning only `page_id`'s key range in `BTreeMap`.
    pub fn flush_deferred_for_page(
        &self,
        page_id: &PageId,
    ) -> Vec<(NavigationKey, DeferredOrdinary, Option<SitePreferencesNote>)> {
        let mut ledger = self.ledger.lock();
        let start = NavigationKey::new(page_id.clone(), String::new());
        let mut flushed = Vec::new();
        for (key, entry) in ledger
            .records
            .range_mut((Bound::Included(start), Bound::Unbounded))
        {
            if &key.page_id != page_id {
                break;
            }
            if let Some(deferred) = entry.record.pending_ordinary.take()
                && entry.record.ordinary_entries == 0
            {
                entry.record.ordinary_entries = 1;
                flushed.push((key.clone(), deferred, entry.record.site_preferences.clone()));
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
        let mut ledger = self.ledger.lock();
        if ledger.is_closed(&key.page_id) {
            return ConsentEmissionDecision {
                slot: None,
                witnessed_intervention: false,
                proves_visitor_choice: false,
                ordered_outcomes: Vec::new(),
                site_preferences: None,
            };
        }
        let record = ledger.touch_or_insert(key);
        let witnessed_intervention = record.consent_acted();
        let has_choice_witness = record
            .witnesses
            .iter()
            .any(|witness| witness.frame_id() == frame_id && witness.can_prove_visitor_choice());
        let proves_visitor_choice = matches!(
            outcome,
            ConsentOutcomeKind::Refused | ConsentOutcomeKind::Accepted
        ) && has_choice_witness;
        record.outcomes.push(ConsentOutcomeRecord {
            frame_id: frame_id.clone(),
            document_url: document_url.clone(),
            actor: ProvenanceActor::Runner,
            outcome,
            rule: rule.clone(),
            verification,
            proves_visitor_choice,
        });
        // Intermediate `Failed` outcomes claim the `Ordinary` slot when free
        // (clearing any deferred built-in verdict) and never consume the
        // single `ConsentExtra` slot immediately so a subsequent fallback
        // (`Hidden` / `Refused` / `Accepted`) can emit cleanly with
        // `[Failed, Hidden]`. When `Ordinary` is already claimed and a
        // qualifying witness exists, stash the `Failed` outcome so settlement
        // flushes it into `ConsentExtra` if no fallback follows.
        let slot = if outcome == ConsentOutcomeKind::Failed {
            if record.ordinary_entries == 0 {
                record.ordinary_entries = 1;
                record.pending_ordinary = None;
                record.pending_failed_extra.clear();
                Some(ProvenanceSlot::Ordinary)
            } else {
                if witnessed_intervention && record.consent_extra_entries == 0 {
                    record.pending_failed_extra.insert(
                        frame_id.clone(),
                        PendingFailedConsent {
                            frame_id,
                            document_url,
                            rule,
                            verification,
                        },
                    );
                }
                None
            }
        } else if witnessed_intervention {
            if record.consent_extra_entries == 0 {
                record.consent_extra_entries = 1;
                record.pending_failed_extra.clear();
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
        let site_preferences = (slot == Some(ProvenanceSlot::Ordinary))
            .then(|| record.site_preferences.clone())
            .flatten();
        ConsentEmissionDecision {
            slot,
            witnessed_intervention,
            proves_visitor_choice,
            ordered_outcomes: record.outcomes.clone(),
            site_preferences,
        }
    }

    /// Flushes a deferred witnessed `Action::Failed` consent outcome belonging
    /// specifically to `frame_id` on `key` when that frame settles or detaches.
    /// A sibling frame with no pending `Failed` returns `None` without touching
    /// another frame's entry; if another frame on `key` is still mid-fallback
    /// after its own witnessed `Failed`, returns `None` so that frame's
    /// fallback or settlement decides `ConsentExtra` while `ordered_outcomes`
    /// retains every failure.
    pub fn flush_pending_failed_for_frame(
        &self,
        key: &NavigationKey,
        frame_id: &str,
    ) -> Option<FlushedFailedConsent> {
        let mut ledger = self.ledger.lock();
        let record = &mut ledger.records.get_mut(key)?.record;
        let failed = record.pending_failed_extra.remove(frame_id)?;
        if !record.pending_failed_extra.is_empty() {
            return None;
        }
        if record.consent_acted() && record.consent_extra_entries == 0 {
            record.consent_extra_entries = 1;
            Some(FlushedFailedConsent {
                failed,
                ordered_outcomes: record.outcomes.clone(),
            })
        } else {
            None
        }
    }

    /// Flushes any deferred witnessed `Action::Failed` consent outcome across
    /// all frames on `key` (used at navigation end / timeout) into
    /// [`ProvenanceSlot::ConsentExtra`] when no fallback claimed that slot and
    /// a qualifying witness is still present (`consent_acted() == true`).
    pub fn flush_pending_failed(&self, key: &NavigationKey) -> Option<FlushedFailedConsent> {
        let mut ledger = self.ledger.lock();
        let record = &mut ledger.records.get_mut(key)?.record;
        let (_, failed) = record.pending_failed_extra.pop_last()?;
        record.pending_failed_extra.clear();
        if record.consent_acted() && record.consent_extra_entries == 0 {
            record.consent_extra_entries = 1;
            Some(FlushedFailedConsent {
                failed,
                ordered_outcomes: record.outcomes.clone(),
            })
        } else {
            None
        }
    }

    /// Flushes all deferred witnessed `Action::Failed` outcomes belonging to
    /// `page_id` into [`ProvenanceSlot::ConsentExtra`] when no fallback claimed
    /// the slot and a qualifying witness is still present.
    pub fn flush_pending_failed_for_page(
        &self,
        page_id: &PageId,
    ) -> Vec<(NavigationKey, FlushedFailedConsent)> {
        let mut ledger = self.ledger.lock();
        let start = NavigationKey::new(page_id.clone(), String::new());
        let mut flushed = Vec::new();
        for (key, entry) in ledger
            .records
            .range_mut((Bound::Included(start), Bound::Unbounded))
        {
            if &key.page_id != page_id {
                break;
            }
            if let Some((_, failed)) = entry.record.pending_failed_extra.pop_last() {
                entry.record.pending_failed_extra.clear();
                if entry.record.consent_acted() && entry.record.consent_extra_entries == 0 {
                    entry.record.consent_extra_entries = 1;
                    flushed.push((
                        key.clone(),
                        FlushedFailedConsent {
                            failed,
                            ordered_outcomes: entry.record.outcomes.clone(),
                        },
                    ));
                }
            }
        }
        flushed
    }

    /// Returns a cloned snapshot of all per-navigation records recorded in this
    /// Run.
    pub fn snapshot(&self) -> BTreeMap<NavigationKey, NavigationRecord> {
        self.ledger
            .lock()
            .records
            .iter()
            .map(|(k, entry)| (k.clone(), entry.record.clone()))
            .collect()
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
                        if matches!(
                            entry.get("answer").and_then(Value::as_str),
                            Some(
                                "accepted_by_person"
                                    | "pause_ended_no_change"
                                    | "pause_ended_unknown"
                            )
                        ) {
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
                                actor: parse_non_runner_actor(actor),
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

fn parse_non_runner_actor(actor: &str) -> ProvenanceActor {
    match actor {
        "guard_lift" => ProvenanceActor::GuardLift,
        "ordinary_filtering" => ProvenanceActor::OrdinaryFiltering,
        "decision_provider" => ProvenanceActor::DecisionProvider,
        "agent_effect" => ProvenanceActor::AgentEffect,
        _ => ProvenanceActor::Person,
    }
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

/// Builds the JSON Provenance payload for a flushed witnessed `Action::Failed`
/// consent outcome that received no subsequent fallback.
pub fn build_flushed_failed_consent_entry(
    key: &NavigationKey,
    flushed: &FlushedFailedConsent,
) -> Value {
    let mut entry = json!({
        "action": "consent",
        "page_id": &key.page_id,
        "loader_id": &key.loader_id,
        "frame_id": &flushed.failed.frame_id,
        "url": &flushed.failed.document_url,
        "answer": ConsentOutcomeKind::Failed,
        "rule": &flushed.failed.rule,
        "actor": ProvenanceActor::Runner,
        "verification": flushed.failed.verification,
        "witnessed_intervention": true,
        "proves_visitor_choice": false,
        "slot": ProvenanceSlot::ConsentExtra,
    });
    if flushed.ordered_outcomes.len() > 1 {
        entry["outcomes"] = json!(&flushed.ordered_outcomes);
    }
    entry
}

/// Maximum nesting depth of CSS conditional/grouping at-rules (`@media`,
/// `@supports`, `@layer`, `@container`, `@scope`, `@document`) walked by
/// [`is_final_hide_sheet`] so adversarial nested input cannot overflow the
/// call stack.
const MAX_CSS_RULE_DEPTH: usize = 32;

/// Whether CSS `text` sent in `Message::Sheet` contains an effective final
/// hiding declaration (`display: none` or `visibility: hidden` winning within
/// its rule block) inside a screen-applicable rule block with a non-empty
/// selector.
///
/// Uses a strict positive allowlist with a proper CSS tokenizer/block parser
/// that respects single/double-quoted strings with escapes, `/* ... */`
/// comments outside strings, nested `@media` blocks (skipping `print`/`speech`
/// while entering `screen`/`all`), strict `!important` validation (rejecting
/// invalid priorities such as `!bogus`), and intra-block cascade override
/// semantics (so `display: none; display: block;` and
/// `visibility: hidden; visibility: visible !important;` return `false`).
pub fn is_final_hide_sheet(css: &str) -> bool {
    let tokens = tokenize_css(css);
    let mut pos = 0;
    has_final_hide_in_rules(&tokens, &mut pos, 0)
}

#[derive(Debug, PartialEq, Eq)]
enum CssToken {
    Space,
    String,
    AtKeyword(String),
    Atom(String),
    LBrace,
    RBrace,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Semicolon,
    Colon,
    Bang,
    Comma,
}

fn push_space(tokens: &mut Vec<CssToken>) {
    if !matches!(tokens.last(), Some(CssToken::Space)) {
        tokens.push(CssToken::Space);
    }
}

fn is_ident_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '_' || ch == '-' || !ch.is_ascii()
}

fn is_ident_continue(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || !ch.is_ascii()
}

fn is_css_delimiter(ch: char) -> bool {
    ch.is_ascii_whitespace()
        || matches!(
            ch,
            '"' | '\'' | '{' | '}' | '(' | ')' | '[' | ']' | ';' | ':' | '!' | ','
        )
}

fn tokenize_css(css: &str) -> Vec<CssToken> {
    let mut tokens = Vec::new();
    let mut chars = css.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch.is_ascii_whitespace() {
            push_space(&mut tokens);
            continue;
        }
        if ch == '/' && chars.peek() == Some(&'*') {
            chars.next();
            let mut closed = false;
            while let Some(c) = chars.next() {
                if c == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    closed = true;
                    break;
                }
            }
            if !closed {
                break;
            }
            push_space(&mut tokens);
            continue;
        }
        if ch == '"' || ch == '\'' {
            let quote = ch;
            while let Some(c) = chars.next() {
                if c == '\\' {
                    if let Some('\r') = chars.next()
                        && chars.peek() == Some(&'\n')
                    {
                        chars.next();
                    }
                    continue;
                }
                if c == quote || c == '\n' || c == '\r' || c == '\x0C' {
                    break;
                }
            }
            tokens.push(CssToken::String);
            continue;
        }
        match ch {
            '{' => tokens.push(CssToken::LBrace),
            '}' => tokens.push(CssToken::RBrace),
            '(' => tokens.push(CssToken::LParen),
            ')' => tokens.push(CssToken::RParen),
            '[' => tokens.push(CssToken::LBracket),
            ']' => tokens.push(CssToken::RBracket),
            ';' => tokens.push(CssToken::Semicolon),
            ':' => tokens.push(CssToken::Colon),
            '!' => tokens.push(CssToken::Bang),
            ',' => tokens.push(CssToken::Comma),
            '@' if chars.peek().copied().is_some_and(is_ident_start) => {
                let mut kw = String::new();
                while let Some(&next) = chars.peek() {
                    if is_ident_continue(next) {
                        kw.push(next.to_ascii_lowercase());
                        chars.next();
                    } else {
                        break;
                    }
                }
                tokens.push(CssToken::AtKeyword(kw));
            }
            _ => {
                let mut atom = String::new();
                if ch == '\\' {
                    atom.push(ch);
                    if let Some(escaped) = chars.next() {
                        atom.push(escaped);
                    }
                } else {
                    atom.push(ch);
                }
                while let Some(&next) = chars.peek() {
                    if next == '/' {
                        let mut lookahead = chars.clone();
                        lookahead.next();
                        if lookahead.peek() == Some(&'*') {
                            break;
                        }
                    }
                    if is_css_delimiter(next) {
                        break;
                    }
                    chars.next();
                    if next == '\\' {
                        atom.push(next);
                        if let Some(escaped) = chars.next() {
                            atom.push(escaped);
                        }
                    } else {
                        atom.push(next);
                    }
                }
                tokens.push(CssToken::Atom(atom));
            }
        }
    }
    tokens
}

fn trim_spaces(slice: &[CssToken]) -> &[CssToken] {
    let start = slice
        .iter()
        .position(|t| !matches!(t, CssToken::Space))
        .unwrap_or(slice.len());
    let end = slice
        .iter()
        .rposition(|t| !matches!(t, CssToken::Space))
        .map_or(start, |idx| idx + 1);
    &slice[start..end]
}

fn skip_balanced_block(tokens: &[CssToken], pos: &mut usize) {
    let mut depth = 1usize;
    while *pos < tokens.len() && depth > 0 {
        match tokens[*pos] {
            CssToken::LBrace => depth += 1,
            CssToken::RBrace => depth -= 1,
            _ => {}
        }
        *pos += 1;
    }
}

fn media_query_matches_screen(query: &[CssToken]) -> bool {
    let mut words = Vec::new();
    for token in query {
        match token {
            CssToken::Space => {}
            CssToken::Atom(word) => words.push(word.to_ascii_lowercase()),
            _ => break,
        }
    }
    let (negated, rest) = match words.first().map(String::as_str) {
        Some("not") => (true, &words[1..]),
        Some("only") => (false, &words[1..]),
        _ => (false, words.as_slice()),
    };
    match rest.first().map(String::as_str) {
        None | Some("and") => true,
        Some(ty) => {
            let base_matches = matches!(ty, "all" | "screen");
            if negated { !base_matches } else { base_matches }
        }
    }
}

fn media_matches_screen(prelude: &[CssToken]) -> bool {
    let trimmed = trim_spaces(prelude);
    if trimmed.is_empty() {
        return true;
    }
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, token) in trimmed.iter().enumerate() {
        match token {
            CssToken::LParen | CssToken::LBracket => depth += 1,
            CssToken::RParen | CssToken::RBracket => depth = depth.saturating_sub(1),
            CssToken::Comma if depth == 0 => {
                if media_query_matches_screen(&trimmed[start..idx]) {
                    return true;
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    media_query_matches_screen(&trimmed[start..])
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeclState {
    Unset,
    Normal(bool),
    Important(bool),
}

impl DeclState {
    fn apply(&mut self, important: bool, hides: bool) {
        if important {
            *self = Self::Important(hides);
        } else if !matches!(self, Self::Important(_)) {
            *self = Self::Normal(hides);
        }
    }

    const fn hides(self) -> bool {
        matches!(self, Self::Normal(true) | Self::Important(true))
    }
}

fn apply_declaration(
    decl: &[CssToken],
    display_state: &mut DeclState,
    visibility_state: &mut DeclState,
) {
    let mut depth = 0usize;
    let mut colon_idx = None;
    for (idx, token) in decl.iter().enumerate() {
        match token {
            CssToken::LParen | CssToken::LBracket => depth += 1,
            CssToken::RParen | CssToken::RBracket => depth = depth.saturating_sub(1),
            CssToken::Colon if depth == 0 => {
                colon_idx = Some(idx);
                break;
            }
            _ => {}
        }
    }
    let Some(colon_idx) = colon_idx else { return };
    let prop_tokens: Vec<&CssToken> = decl[..colon_idx]
        .iter()
        .filter(|t| !matches!(t, CssToken::Space))
        .collect();
    let [CssToken::Atom(prop)] = prop_tokens.as_slice() else {
        return;
    };
    let target = if prop.eq_ignore_ascii_case("display") {
        (display_state, "none")
    } else if prop.eq_ignore_ascii_case("visibility") {
        (visibility_state, "hidden")
    } else {
        return;
    };

    let val = &decl[colon_idx + 1..];
    let mut val_depth = 0usize;
    let mut bang_idx = None;
    for (idx, token) in val.iter().enumerate() {
        match token {
            CssToken::LParen | CssToken::LBracket => val_depth += 1,
            CssToken::RParen | CssToken::RBracket => val_depth = val_depth.saturating_sub(1),
            CssToken::Bang if val_depth == 0 => {
                bang_idx = Some(idx);
                break;
            }
            _ => {}
        }
    }
    let (value_slice, important) = if let Some(bang) = bang_idx {
        let after_bang: Vec<&CssToken> = val[bang + 1..]
            .iter()
            .filter(|t| !matches!(t, CssToken::Space))
            .collect();
        let valid_important = matches!(
            after_bang.as_slice(),
            [CssToken::Atom(word)] if word.eq_ignore_ascii_case("important")
        );
        if !valid_important {
            return;
        }
        (&val[..bang], true)
    } else {
        (val, false)
    };
    let value_tokens: Vec<&CssToken> = value_slice
        .iter()
        .filter(|t| !matches!(t, CssToken::Space))
        .collect();
    if value_tokens.is_empty() {
        return;
    }
    let hides = matches!(
        value_tokens.as_slice(),
        [CssToken::Atom(word)] if word.eq_ignore_ascii_case(target.1)
    );
    target.0.apply(important, hides);
}

fn declaration_block_hides(tokens: &[CssToken], pos: &mut usize) -> bool {
    let mut display_state = DeclState::Unset;
    let mut visibility_state = DeclState::Unset;
    let mut decl_start = *pos;
    let mut depth = 0usize;
    while *pos < tokens.len() {
        match tokens[*pos] {
            CssToken::LBrace => {
                *pos += 1;
                skip_balanced_block(tokens, pos);
                decl_start = *pos;
            }
            CssToken::RBrace if depth == 0 => {
                apply_declaration(
                    &tokens[decl_start..*pos],
                    &mut display_state,
                    &mut visibility_state,
                );
                *pos += 1;
                return display_state.hides() || visibility_state.hides();
            }
            CssToken::LParen | CssToken::LBracket => {
                depth += 1;
                *pos += 1;
            }
            CssToken::RParen | CssToken::RBracket => {
                depth = depth.saturating_sub(1);
                *pos += 1;
            }
            CssToken::Semicolon if depth == 0 => {
                apply_declaration(
                    &tokens[decl_start..*pos],
                    &mut display_state,
                    &mut visibility_state,
                );
                *pos += 1;
                decl_start = *pos;
            }
            _ => {
                *pos += 1;
            }
        }
    }
    apply_declaration(
        &tokens[decl_start..*pos],
        &mut display_state,
        &mut visibility_state,
    );
    display_state.hides() || visibility_state.hides()
}

fn has_final_hide_in_rules(tokens: &[CssToken], pos: &mut usize, rule_depth: usize) -> bool {
    while *pos < tokens.len() {
        if tokens[*pos] == CssToken::RBrace {
            *pos += 1;
            return false;
        }
        let prelude_start = *pos;
        let mut depth = 0usize;
        while *pos < tokens.len() {
            match tokens[*pos] {
                CssToken::LParen | CssToken::LBracket => {
                    depth += 1;
                    *pos += 1;
                }
                CssToken::RParen | CssToken::RBracket => {
                    depth = depth.saturating_sub(1);
                    *pos += 1;
                }
                CssToken::LBrace | CssToken::RBrace | CssToken::Semicolon if depth == 0 => break,
                _ => *pos += 1,
            }
        }
        if *pos >= tokens.len() {
            return false;
        }
        match tokens[*pos] {
            CssToken::Semicolon => {
                *pos += 1;
            }
            CssToken::RBrace => {
                *pos += 1;
                return false;
            }
            CssToken::LBrace => {
                let prelude = trim_spaces(&tokens[prelude_start..*pos]);
                *pos += 1;
                if prelude.is_empty() {
                    skip_balanced_block(tokens, pos);
                    continue;
                }
                match &prelude[0] {
                    CssToken::AtKeyword(kw) => match kw.as_str() {
                        "media" => {
                            if rule_depth < MAX_CSS_RULE_DEPTH
                                && media_matches_screen(&prelude[1..])
                            {
                                if has_final_hide_in_rules(tokens, pos, rule_depth + 1) {
                                    return true;
                                }
                            } else {
                                skip_balanced_block(tokens, pos);
                            }
                        }
                        "supports" | "layer" | "container" | "scope" | "document" => {
                            if rule_depth < MAX_CSS_RULE_DEPTH {
                                if has_final_hide_in_rules(tokens, pos, rule_depth + 1) {
                                    return true;
                                }
                            } else {
                                skip_balanced_block(tokens, pos);
                            }
                        }
                        _ => skip_balanced_block(tokens, pos),
                    },
                    _ => {
                        if declaration_block_hides(tokens, pos) {
                            return true;
                        }
                    }
                }
            }
            _ => *pos += 1,
        }
    }
    false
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
