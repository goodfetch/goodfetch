//! Planned Run IDs, isolated Run specifications, and revisioned review
//! snapshots for [`RunSelection`] (ADR 0081, #4832).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use goodfetch_protocol::run::{CatalogTarget, Recording, RunId, Tags};

use crate::error::Error;
use crate::limits::Limits;
use crate::settings::Settings;
use crate::sync::StaticMutex;

/// Lowercase Crockford Base32 alphabet for ULID encoding (zero `i`, `l`, `o`,
/// `u`; every character is lowercase ASCII alphanumeric, matching
/// `RUN_ID_PATTERN`).
const CROCKFORD: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";

/// Process-wide monotonic ULID generator state so back-to-back calls within the
/// same millisecond always emit distinct, lexicographically ordered IDs.
#[derive(Debug)]
struct UlidState {
    last_ms: u64,
    rand_hi: u16,
    rand_lo: u64,
    seeded: bool,
}

impl UlidState {
    fn next_parts(
        &mut self,
        now_ms: u64,
        draw_suffix: impl FnOnce() -> [u8; 10],
    ) -> (u64, u16, u64) {
        let now_ms = now_ms & ((1_u64 << 48) - 1);
        if !self.seeded || now_ms > self.last_ms {
            let bytes = draw_suffix();
            self.last_ms = now_ms;
            self.rand_hi = u16::from_be_bytes([bytes[0], bytes[1]]);
            self.rand_lo = u64::from_be_bytes([
                bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7], bytes[8], bytes[9],
            ]);
            self.seeded = true;
        } else {
            let (next_lo, overflow) = self.rand_lo.overflowing_add(1);
            self.rand_lo = next_lo;
            if overflow {
                let (next_hi, hi_overflow) = self.rand_hi.overflowing_add(1);
                self.rand_hi = next_hi;
                if hi_overflow {
                    self.last_ms = self.last_ms.saturating_add(1) & ((1_u64 << 48) - 1);
                }
            }
        }
        (self.last_ms, self.rand_hi, self.rand_lo)
    }
}

static ULID_STATE: StaticMutex<UlidState> = StaticMutex::new(UlidState {
    last_ms: 0,
    rand_hi: 0,
    rand_lo: 0,
    seeded: false,
});

fn encode_ulid(ms: u64, hi: u16, lo: u64) -> String {
    let mut out = [0_u8; 26];
    let mut ts = ms;
    for slot in (0..10).rev() {
        out[slot] = CROCKFORD[(ts & 0x1f) as usize];
        ts >>= 5;
    }
    let mut combined: u128 = (u128::from(hi) << 64) | u128::from(lo);
    for slot in (10..26).rev() {
        out[slot] = CROCKFORD[(combined & 0x1f) as usize];
        combined >>= 5;
    }
    String::from_utf8(out.to_vec())
        .expect("invariant: Crockford Base32 alphabet is valid ASCII UTF-8")
}

/// Generates a fresh 26-character lowercase Crockford Base32 ULID string
/// (`[0-9a-hjkmnp-tv-z]{26}`) using OS cryptographic randomness (`getrandom`).
pub(crate) fn new_ulid_string() -> String {
    #[expect(
        clippy::disallowed_methods,
        reason = "ULID timestamp prefix reads wall-clock milliseconds outside any engine Clock handle"
    )]
    let now = SystemTime::now();
    let now_ms = now.duration_since(UNIX_EPOCH).map_or(0, |duration| {
        u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
    });

    let (ms, hi, lo) = ULID_STATE.lock().next_parts(now_ms, || {
        let mut bytes = [0_u8; 10];
        getrandom::fill(&mut bytes).expect("invariant: OS entropy source is available");
        bytes
    });
    encode_ulid(ms, hi, lo)
}

/// Generates a distinct 26-character lowercase Crockford Base32 ULID [`RunId`]
/// for pre-assigning to a planned Run before dispatch (ADR 0081).
#[must_use]
pub fn new_planned_run_id() -> RunId {
    let raw = new_ulid_string();
    RunId::parse(&raw).expect("invariant: 26-char lowercase Crockford Base32 ULID is a valid RunId")
}

/// Which Run opener a selected entry starts.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SelectedRunKind {
    /// A program-driven Run (`run.start`).
    Run {
        /// Optional Plan path relative to the working directory.
        plan: Option<String>,
        /// Plugin changes accepted on resume.
        accept_plugin_change: Vec<String>,
    },
    /// A Recipe Run (`recipe.start`), with optional `detached` eligibility.
    Recipe {
        /// Installed Recipe name or path to its manifest.
        recipe: String,
        /// Lets the Run outlive the program when started on a Daemon.
        detached: bool,
    },
    /// A code-free catalog Run (`catalog_run.start`), with optional `detached`
    /// eligibility.
    Catalog {
        /// Catalog target (`extract`, `agent`, `plan_replay`).
        target: CatalogTarget,
        /// Lets the Run outlive the program when started on a Daemon.
        detached: bool,
    },
}

/// Isolated configuration for one independent Run inside a [`RunSelection`].
///
/// Every entry owns its own `settings`, `tags`, `limits`, `credentials`,
/// `session_name`, and `effect_approvals` so sibling entries never share
/// mutable state even when started with identical inputs (ADR 0081).
#[derive(Clone, Debug, PartialEq)]
pub struct SelectedRunSpec {
    /// Which opener (`run.start`, `recipe.start`, `catalog_run.start`) to call.
    pub kind: SelectedRunKind,
    /// Optional human-readable label displayed during review.
    pub label: Option<String>,
    /// Tags carried by this Run.
    pub tags: Tags,
    /// Limits applied to this Run.
    pub limits: Limits,
    /// Per-Run settings override.
    pub settings: Settings,
    /// Optional Response recording mode and path.
    pub recording: Option<Recording>,
    /// Run lifetime timeout: `None` inherits `timeout.run`, `Some(None)` sets
    /// `no_timeout()`, and `Some(Some(d))` sets `timeout(d)`.
    pub timeout: Option<Option<Duration>>,
    /// Optional Group member pin in a Daemon group.
    pub group_member: Option<String>,
    /// Isolated Session name bound to this entry.
    pub session_name: Option<String>,
    /// Isolated per-entry credential bindings or references.
    pub credentials: BTreeMap<String, String>,
    /// Isolated set of approved Effect names/scopes for this entry, rechecked
    /// right before dispatch.
    pub effect_approvals: BTreeSet<String>,
}

impl SelectedRunSpec {
    /// Builds an interactive Run entry (`run.start`).
    #[must_use]
    pub fn run() -> Self {
        Self::new(SelectedRunKind::Run {
            plan: None,
            accept_plugin_change: Vec::new(),
        })
    }

    /// Builds a Recipe Run entry (`recipe.start`, `detached = false`).
    #[must_use]
    pub fn recipe(recipe: impl Into<String>) -> Self {
        Self::new(SelectedRunKind::Recipe {
            recipe: recipe.into(),
            detached: false,
        })
    }

    /// Builds a code-free catalog Run entry (`catalog_run.start`,
    /// `detached = false`).
    #[must_use]
    pub fn catalog_run(target: CatalogTarget) -> Self {
        Self::new(SelectedRunKind::Catalog {
            target,
            detached: false,
        })
    }

    fn new(kind: SelectedRunKind) -> Self {
        Self {
            kind,
            label: None,
            tags: Tags::default(),
            limits: Limits::new(),
            settings: Settings::new(),
            recording: None,
            timeout: None,
            group_member: None,
            session_name: None,
            credentials: BTreeMap::new(),
            effect_approvals: BTreeSet::new(),
        }
    }

    /// Sets a review display label for this entry.
    #[must_use]
    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Sets `detached` on a Recipe or catalog Run entry (no-op for interactive
    /// `run.start`, which does not detach).
    #[must_use]
    pub fn detached(mut self, detached: bool) -> Self {
        match &mut self.kind {
            SelectedRunKind::Recipe { detached: flag, .. }
            | SelectedRunKind::Catalog { detached: flag, .. } => *flag = detached,
            SelectedRunKind::Run { .. } => {}
        }
        self
    }

    /// Sets the Plan path on a `run.start` entry.
    #[must_use]
    pub fn plan(mut self, path: impl Into<String>) -> Self {
        if let SelectedRunKind::Run { plan, .. } = &mut self.kind {
            *plan = Some(path.into());
        }
        self
    }

    /// Accepts a Plugin change on resume for a `run.start` entry.
    #[must_use]
    pub fn accept_plugin_change(mut self, name: impl Into<String>) -> Self {
        if let SelectedRunKind::Run {
            accept_plugin_change,
            ..
        } = &mut self.kind
        {
            accept_plugin_change.push(name.into());
        }
        self
    }

    /// Sets the Run's tags.
    #[must_use]
    pub fn tags(mut self, tags: Tags) -> Self {
        self.tags = tags;
        self
    }

    /// Sets the Run's Limits.
    #[must_use]
    pub fn limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// Sets the Run's isolated settings.
    #[must_use]
    pub fn settings(mut self, settings: Settings) -> Self {
        self.settings = settings;
        self
    }

    /// Sets the Response recording for this Run.
    #[must_use]
    pub fn recording(mut self, recording: Recording) -> Self {
        self.recording = Some(recording);
        self
    }

    /// Bounds how long the Run may last (`timeout.run`).
    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(Some(timeout));
        self
    }

    /// Lets the Run last as long as it takes (`timeout: null`).
    #[must_use]
    pub fn no_timeout(mut self) -> Self {
        self.timeout = Some(None);
        self
    }

    /// Pins the Run to the named Group member in a Daemon group.
    #[must_use]
    pub fn group_member(mut self, member: impl Into<String>) -> Self {
        self.group_member = Some(member.into());
        self
    }

    /// Binds an isolated Session name to this entry.
    #[must_use]
    pub fn session_name(mut self, session_name: impl Into<String>) -> Self {
        self.session_name = Some(session_name.into());
        self
    }

    /// Inserts one isolated credential binding on this entry.
    #[must_use]
    pub fn credential(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.credentials.insert(key.into(), value.into());
        self
    }

    /// Replaces the isolated credentials map on this entry.
    #[must_use]
    pub fn credentials(mut self, credentials: BTreeMap<String, String>) -> Self {
        self.credentials = credentials;
        self
    }

    /// Approves one Effect identifier/scope for this entry.
    #[must_use]
    pub fn approve_effect(mut self, effect: impl Into<String>) -> Self {
        self.effect_approvals.insert(effect.into());
        self
    }

    /// Replaces the isolated set of approved Effects for this entry.
    #[must_use]
    pub fn effect_approvals(
        mut self,
        approvals: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.effect_approvals = approvals.into_iter().map(Into::into).collect();
        self
    }
}

/// One selected Run snapshot inside a [`SelectionReview`], carrying its
/// pre-assigned distinct [`RunId`] and isolated [`SelectedRunSpec`].
#[derive(Clone, Debug, PartialEq)]
pub struct PlannedRun {
    /// Zero-based position in the [`RunSelection`] when reviewed.
    pub position: usize,
    /// Distinct pre-assigned [`RunId`] shown before dispatch.
    pub run_id: RunId,
    /// Isolated Run specification snapshotted at review time.
    pub spec: SelectedRunSpec,
}

/// Immutable review snapshot of the selected entries in a [`RunSelection`].
///
/// Captures `(selection_id, revision)` together with the distinct planned
/// [`RunId`]s of every selected entry. Any subsequent mutation to the
/// [`RunSelection`] increments its revision and causes starting with a stale
/// review to fail unsent with `invalid_params` and zero wire calls.
#[derive(Clone, Debug, PartialEq)]
pub struct SelectionReview {
    pub(super) selection_id: String,
    pub(super) revision: u64,
    pub(super) planned: Vec<PlannedRun>,
}

impl SelectionReview {
    /// Identifier of the [`RunSelection`] this review came from.
    #[must_use]
    pub fn selection_id(&self) -> &str {
        &self.selection_id
    }

    /// Revision of the [`RunSelection`] when this review was created.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Selected entries in position order, each with its distinct planned
    /// [`RunId`] and isolated [`SelectedRunSpec`].
    #[must_use]
    pub fn planned(&self) -> &[PlannedRun] {
        &self.planned
    }

    /// Number of selected entries in this review.
    #[must_use]
    pub fn len(&self) -> usize {
        self.planned.len()
    }

    /// Whether zero entries are selected in this review.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.planned.is_empty()
    }
}

#[derive(Clone, Debug)]
struct SelectionEntry<S> {
    run_id: RunId,
    selected: bool,
    spec: S,
}

/// Shared editable selection core storing distinct planned ULID [`RunId`]s,
/// selection flags, and monotonic mutation revision; reused by Foxhound's
/// `CrawlSelection`.
#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct SelectionCore<S> {
    selection_id: String,
    revision: u64,
    entries: Vec<SelectionEntry<S>>,
}

impl<S> Default for SelectionCore<S> {
    fn default() -> Self {
        Self::new()
    }
}

impl<S> SelectionCore<S> {
    /// Creates an empty core with a fresh selection identifier.
    #[must_use]
    pub fn new() -> Self {
        Self {
            selection_id: new_ulid_string(),
            revision: 0,
            entries: Vec::new(),
        }
    }

    /// Unique identifier of this selection.
    #[must_use]
    pub fn selection_id(&self) -> &str {
        &self.selection_id
    }

    /// Monotonic mutation revision; incremented on every edit.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Total number of entries (both selected and deselected).
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether this selection contains no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Appends a selected entry with a freshly pre-assigned distinct ULID
    /// [`RunId`], bumps revision, and returns its position.
    pub fn add(&mut self, spec: S) -> usize {
        let mut run_id = new_planned_run_id();
        while self.entries.iter().any(|entry| entry.run_id == run_id) {
            run_id = new_planned_run_id();
        }
        let position = self.entries.len();
        self.entries.push(SelectionEntry {
            run_id,
            selected: true,
            spec,
        });
        self.revision += 1;
        position
    }

    /// Appends a selected entry using caller-supplied `run_id`, rejecting
    /// duplicates before mutating.
    ///
    /// # Errors
    ///
    /// `invalid_params` if `run_id` is already assigned in this selection.
    pub fn add_with_run_id(&mut self, run_id: RunId, spec: S) -> Result<usize, Error> {
        if self.entries.iter().any(|entry| entry.run_id == run_id) {
            return Err(Error::refused(
                "selection.add",
                &format!("planned Run ID `{run_id}` is already assigned in this selection"),
                "Assign a distinct Run ID to each position in the selection.",
            ));
        }
        let position = self.entries.len();
        self.entries.push(SelectionEntry {
            run_id,
            selected: true,
            spec,
        });
        self.revision += 1;
        Ok(position)
    }

    /// Removes the entry at `position` and bumps revision.
    ///
    /// # Errors
    ///
    /// `invalid_params` if `position` is out of range.
    pub fn remove(&mut self, position: usize) -> Result<(), Error> {
        if position >= self.entries.len() {
            return Err(position_out_of_range(
                "selection.remove",
                position,
                self.entries.len(),
            ));
        }
        self.entries.remove(position);
        self.revision += 1;
        Ok(())
    }

    /// Sets the selected flag at `position` and bumps revision.
    ///
    /// # Errors
    ///
    /// `invalid_params` if `position` is out of range.
    pub fn set_selected(
        &mut self,
        operation: &str,
        position: usize,
        selected: bool,
    ) -> Result<(), Error> {
        let len = self.entries.len();
        let entry = self
            .entries
            .get_mut(position)
            .ok_or_else(|| position_out_of_range(operation, position, len))?;
        entry.selected = selected;
        self.revision += 1;
        Ok(())
    }

    /// Whether the entry at `position` is currently selected.
    #[must_use]
    pub fn is_selected(&self, position: usize) -> Option<bool> {
        self.entries.get(position).map(|entry| entry.selected)
    }

    /// Returns the planned [`RunId`] assigned to `position`, if present.
    #[must_use]
    pub fn planned_run_id(&self, position: usize) -> Option<&RunId> {
        self.entries.get(position).map(|entry| &entry.run_id)
    }

    /// Mutates the spec at `position` through `update` and bumps revision.
    ///
    /// # Errors
    ///
    /// `invalid_params` if `position` is out of range.
    pub fn update_spec(
        &mut self,
        operation: &str,
        position: usize,
        update: impl FnOnce(&mut S),
    ) -> Result<(), Error> {
        let len = self.entries.len();
        let entry = self
            .entries
            .get_mut(position)
            .ok_or_else(|| position_out_of_range(operation, position, len))?;
        update(&mut entry.spec);
        self.revision += 1;
        Ok(())
    }

    /// Iterates over currently selected entries in position order.
    pub fn selected_entries(&self) -> impl Iterator<Item = (usize, &RunId, &S)> {
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.selected)
            .map(|(position, entry)| (position, &entry.run_id, &entry.spec))
    }
}

/// Delegates core editable selection methods to `self.core` for both Collie's
/// [`RunSelection`] and Foxhound's `CrawlSelection`.
#[doc(hidden)]
#[macro_export]
macro_rules! __impl_selection_core {
    ($sel:ident, $spec:ty) => {
        impl $sel {
            /// Creates an empty selection with a fresh selection identifier.
            #[must_use]
            pub fn new() -> Self {
                Self::default()
            }

            /// Unique identifier of this selection.
            #[must_use]
            pub fn selection_id(&self) -> &str {
                self.core.selection_id()
            }

            /// Monotonic mutation revision; incremented on every edit.
            #[must_use]
            pub fn revision(&self) -> u64 {
                self.core.revision()
            }

            /// Total number of entries (both selected and deselected).
            #[must_use]
            pub fn len(&self) -> usize {
                self.core.len()
            }

            /// Whether this selection contains no entries.
            #[must_use]
            pub fn is_empty(&self) -> bool {
                self.core.is_empty()
            }

            /// Appends a selected entry with a distinct pre-assigned ULID
            /// [`RunId`], bumps [`Self::revision`], and returns its position.
            pub fn add(&mut self, spec: $spec) -> usize {
                self.core.add(spec)
            }

            /// Appends a selected entry using caller-supplied `run_id`,
            /// rejecting duplicate Run IDs before mutating.
            ///
            /// # Errors
            ///
            /// `invalid_params` if `run_id` is already assigned in this
            /// selection.
            pub fn add_with_run_id(&mut self, run_id: RunId, spec: $spec) -> Result<usize, Error> {
                self.core.add_with_run_id(run_id, spec)
            }

            /// Removes the entry at `position` and bumps [`Self::revision`].
            ///
            /// # Errors
            ///
            /// `invalid_params` if `position` is out of range.
            pub fn remove(&mut self, position: usize) -> Result<(), Error> {
                self.core.remove(position)
            }

            /// Marks the entry at `position` as selected and bumps
            /// [`Self::revision`].
            ///
            /// # Errors
            ///
            /// `invalid_params` if `position` is out of range.
            pub fn select(&mut self, position: usize) -> Result<(), Error> {
                self.core.set_selected("selection.select", position, true)
            }

            /// Marks the entry at `position` as deselected and bumps
            /// [`Self::revision`].
            ///
            /// # Errors
            ///
            /// `invalid_params` if `position` is out of range.
            pub fn deselect(&mut self, position: usize) -> Result<(), Error> {
                self.core
                    .set_selected("selection.deselect", position, false)
            }

            /// Whether the entry at `position` is currently selected.
            #[must_use]
            pub fn is_selected(&self, position: usize) -> Option<bool> {
                self.core.is_selected(position)
            }

            /// Returns the planned [`RunId`] assigned to `position`, if
            /// present.
            #[must_use]
            pub fn planned_run_id(&self, position: usize) -> Option<&RunId> {
                self.core.planned_run_id(position)
            }

            /// Replaces the isolated Effect approvals for `position` and bumps
            /// [`Self::revision`].
            ///
            /// # Errors
            ///
            /// `invalid_params` if `position` is out of range.
            pub fn set_effect_approvals(
                &mut self,
                position: usize,
                approvals: impl IntoIterator<Item = impl Into<String>>,
            ) -> Result<(), Error> {
                let updated: std::collections::BTreeSet<String> =
                    approvals.into_iter().map(Into::into).collect();
                self.core
                    .update_spec("selection.set_effect_approvals", position, |spec| {
                        spec.effect_approvals = updated;
                    })
            }

            /// Replaces the isolated credentials map for `position` and bumps
            /// [`Self::revision`].
            ///
            /// # Errors
            ///
            /// `invalid_params` if `position` is out of range.
            pub fn set_credentials(
                &mut self,
                position: usize,
                credentials: std::collections::BTreeMap<String, String>,
            ) -> Result<(), Error> {
                self.core
                    .update_spec("selection.set_credentials", position, |spec| {
                        spec.credentials = credentials;
                    })
            }

            /// Replaces the isolated Session name for `position` and bumps
            /// [`Self::revision`].
            ///
            /// # Errors
            ///
            /// `invalid_params` if `position` is out of range.
            pub fn set_session_name(
                &mut self,
                position: usize,
                session_name: Option<String>,
            ) -> Result<(), Error> {
                self.core
                    .update_spec("selection.set_session_name", position, |spec| {
                        spec.session_name = session_name;
                    })
            }
        }
    };
}

/// Editable selection of independent Runs reviewed before dispatch (ADR 0081).
///
/// Every entry receives its own distinct planned [`RunId`] and isolated
/// [`SelectedRunSpec`]. Every mutation bumps [`Self::revision`], invalidating
/// any earlier [`SelectionReview`] until reviewed again.
#[derive(Clone, Debug, Default)]
pub struct RunSelection {
    core: SelectionCore<SelectedRunSpec>,
}

crate::__impl_selection_core!(RunSelection, SelectedRunSpec);

impl RunSelection {
    /// Snapshots all currently selected entries with `(selection_id, revision)`
    /// and their distinct pre-assigned [`RunId`]s for review before dispatch.
    #[must_use]
    pub fn review(&self) -> SelectionReview {
        let planned = self
            .core
            .selected_entries()
            .map(|(position, run_id, spec)| PlannedRun {
                position,
                run_id: run_id.clone(),
                spec: spec.clone(),
            })
            .collect();
        SelectionReview {
            selection_id: self.core.selection_id().to_owned(),
            revision: self.core.revision(),
            planned,
        }
    }

    /// Checks that `review` matches this selection's `(selection_id, revision)`
    /// and carries distinct planned Run IDs.
    ///
    /// # Errors
    ///
    /// `invalid_params` when `review` belongs to another selection, when this
    /// selection was modified after `review` was created, or when two planned
    /// entries share a Run ID.
    pub fn verify_review(&self, review: &SelectionReview) -> Result<(), Error> {
        verify_review_header(
            self.core.selection_id(),
            self.core.revision(),
            &review.selection_id,
            review.revision,
            review.planned.iter().map(|entry| &entry.run_id),
        )
    }
}

/// Validates a review's `(selection_id, revision)` and Run ID uniqueness before
/// any wire call is dispatched; shared with Foxhound's `CrawlSelection`.
#[doc(hidden)]
pub fn verify_review_header<'a>(
    current_id: &str,
    current_revision: u64,
    review_id: &str,
    review_revision: u64,
    run_ids: impl IntoIterator<Item = &'a RunId>,
) -> Result<(), Error> {
    if review_id != current_id {
        return Err(Error::refused(
            "selection.start",
            "the review belongs to a different Run selection",
            "Call `review()` on this selection before starting it.",
        ));
    }
    if review_revision != current_revision {
        return Err(Error::refused(
            "selection.start",
            &format!(
                "the selection changed after review (reviewed revision {review_revision}, current revision {current_revision})"
            ),
            "Review the modified selection again before starting it.",
        ));
    }
    let mut seen = HashSet::new();
    for run_id in run_ids {
        if !seen.insert(run_id) {
            return Err(Error::refused(
                "selection.start",
                &format!("duplicate planned Run ID `{run_id}` in selection review"),
                "Assign a distinct planned Run ID to every selected entry.",
            ));
        }
    }
    Ok(())
}

fn position_out_of_range(operation: &str, position: usize, len: usize) -> Error {
    Error::refused(
        operation,
        &format!("selection position {position} is out of range (length {len})"),
        "Pass a valid zero-based entry position from this selection.",
    )
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::{CROCKFORD, SelectionCore, UlidState, encode_ulid, new_planned_run_id};

    #[test]
    fn ulid_state_uses_10_random_bytes_and_carries_monotonically_within_ms() {
        let mut state = UlidState {
            last_ms: 0,
            rand_hi: 0,
            rand_lo: 0,
            seeded: false,
        };

        let (ms0, hi0, lo0) = state.next_parts(1, || [0xff; 10]);
        assert_eq!((ms0, hi0, lo0), (1, u16::MAX, u64::MAX));
        let u0 = encode_ulid(ms0, hi0, lo0);
        assert_eq!(u0, "0000000001zzzzzzzzzzzzzzzz");

        // Same millisecond overflows the 80-bit random suffix and carries into the timestamp.
        let (ms1, hi1, lo1) = state.next_parts(1, || unreachable!("same ms must not redraw"));
        assert_eq!((ms1, hi1, lo1), (2, 0, 0));
        let u1 = encode_ulid(ms1, hi1, lo1);
        assert_eq!(u1, "00000000020000000000000000");
        assert!(u0 < u1);

        // Next call at the carried timestamp increments rand_lo without redrawing.
        let (ms2, hi2, lo2) = state.next_parts(2, || unreachable!("carried ms must not redraw"));
        assert_eq!((ms2, hi2, lo2), (2, 0, 1));
        let u2 = encode_ulid(ms2, hi2, lo2);
        assert_eq!(u2, "00000000020000000000000001");
        assert!(u1 < u2);

        // Advancing past last_ms draws fresh random bytes in big-endian order.
        let (ms3, hi3, lo3) = state.next_parts(3, || {
            [0x00, 0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]
        });
        assert_eq!((ms3, hi3, lo3), (3, 1, u64::MAX));
        let u3 = encode_ulid(ms3, hi3, lo3);
        assert!(u2 < u3);

        // Overflowing rand_lo alone carries into rand_hi while keeping last_ms.
        let (ms4, hi4, lo4) = state.next_parts(3, || unreachable!("same ms must not redraw"));
        assert_eq!((ms4, hi4, lo4), (3, 2, 0));
        let u4 = encode_ulid(ms4, hi4, lo4);
        assert!(u3 < u4);
    }

    #[test]
    fn planned_run_ids_are_distinct_and_strictly_monotonic_back_to_back() {
        let mut seen = HashSet::new();
        let mut prev: Option<String> = None;
        for _ in 0..256 {
            let id = new_planned_run_id();
            let raw = id.as_str();
            assert_eq!(raw.len(), 26);
            assert!(
                raw.bytes().all(|byte| CROCKFORD.contains(&byte)),
                "unexpected character in ULID `{raw}`"
            );
            assert!(seen.insert(id.clone()));
            if let Some(previous) = &prev {
                assert!(
                    previous.as_str() < raw,
                    "expected monotonic ULID ordering: `{previous}` < `{raw}`"
                );
            }
            prev = Some(raw.to_owned());
        }

        let mut core = SelectionCore::new();
        let sibling_ids: HashSet<_> = (0..32)
            .map(|i| {
                let pos = core.add(i);
                core.planned_run_id(pos).unwrap().clone()
            })
            .collect();
        assert_eq!(sibling_ids.len(), 32);
    }
}
