//! Single-owner Admission, Frontier refill orchestration, batch admission, and
//! Partition domain fencing owned by [`RunState`] (ADRs 0054, 0087, 0139, 0140,
//! and 0142).
//!
//! Every queue offer in `goodfetch-crawl` flows through [`RunState::offer`] so
//! displaced revisits are recorded automatically on `RevisitTracker` with zero
//! caller-side closure hand-backs.

use std::collections::BTreeSet;
use std::time::SystemTime;

use goodfetch_engine::admission::{
    Admitted, Ended, PermitAnswer, Placement, QueuedGroup, RateHeld, SecondCopies, Waiting, Wakes,
};
use goodfetch_engine::ledger::{ChargeError, Refusal, RunCharging, UnjournaledCharges};
use goodfetch_engine::settings::Resolved;
use goodfetch_fetch_tier::AttemptBytes;
use goodfetch_frontier::queue_position::PendingBound;
use goodfetch_frontier::revisit::{DueEntry, timestamp_ms};
use goodfetch_protocol::foxhound::progress::HELD_DOMAINS;
use goodfetch_protocol::usage::REQUESTS;
use tokio::time::Instant;

use super::teacher::{Move, Moved};
use super::{Drawing, Drawn, RunState, StateError, Unkeyed};
use crate::partition::DomainHandoffSnapshot;
use crate::work_items::Leased;

/// Inputs for one production batch admission-and-refill cycle on [`RunState`].
pub(crate) struct AdmitBatch<'a, F> {
    pub(crate) now: Instant,
    pub(crate) wall: SystemTime,
    pub(crate) ended_at: SystemTime,
    pub(crate) charging: &'a RunCharging,
    pub(crate) reserved_bytes: Vec<AttemptBytes>,
    pub(crate) drawing: &'a Drawing<'a>,
    pub(crate) refill_revisits: bool,
    pub(crate) on_error: F,
}

/// Outcome of one batch admission-and-refill cycle on [`RunState`].
pub(crate) struct AdmittedBatch {
    pub(crate) drawn: Vec<Drawn>,
    /// Number of site-refused items ended unsent during this batch.
    pub(crate) ended_unsent: usize,
    /// Domains newly detected as falling behind their revisit schedule while
    /// held by Politeness.
    pub(crate) behind_domains: Vec<String>,
}

/// Leases admitted and refilled before Session drawing.
pub(super) struct AdmittedLeases {
    pub(super) leased: Vec<Leased>,
    pub(super) ended_unsent: usize,
    pub(super) behind_domains: Vec<String>,
}

impl RunState {
    /// The single private gate-offer seam in `goodfetch-crawl`: offers
    /// `waiting` to the owned `Admission` gate and immediately records any
    /// `Placement::Displaced` revisit on `RevisitTracker`. Returns `true` when
    /// accepted (`Queued` or `Displaced`), `false` when `Declined`.
    pub(super) fn offer(&mut self, waiting: Waiting) -> bool {
        let placement = self.admission.enqueue(waiting);
        let accepted = !matches!(placement, Placement::Declined);
        self.revisits.enqueued(placement);
        accepted
    }

    /// Offers a due revisit entry through [`Self::offer`], marking it queued
    /// if accepted or deferring its tail position if declined.
    pub(super) fn offer_due_revisit(&mut self, entry: DueEntry) {
        if self.revisits.is_active(&entry.work_item) {
            return;
        }
        let id = entry.work_item.clone();
        let key = entry.domain_key.clone();
        let position = entry.position;
        if self.offer(entry.into_waiting()) {
            self.revisits.mark_queued(id, key, position);
        } else {
            self.revisits.defer(key, position);
        }
    }

    /// Fences durably `draining_out` domains and seeds the per-domain queues
    /// from the run file's initial pending work items when opening a crawl.
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(crate) async fn open_queues(&mut self) -> Result<(), StateError> {
        let invariants = self.stored.invariants().clone();
        let has_draining = invariants.has_draining_out();
        if has_draining {
            for domain in invariants.draining_out_domains() {
                self.admission.fence_key(&domain);
            }
        }
        let bound = PendingBound::for_run(self.revisits.enabled, self.admission.bound());
        for waiting in self.stored.waiting(None, bound, false).await? {
            if has_draining && invariants.is_draining_out(&waiting.key) {
                continue;
            }
            self.offer(waiting);
        }
        Ok(())
    }

    /// Configures `Admission` to take Permits after before-request Hooks
    /// (#2905).
    pub(crate) fn permit_after_hooks(&mut self) {
        self.admission.permit_after_hooks();
    }

    /// Whether `Admission` takes each Permit after its request's Hooks.
    pub(crate) fn permits_after_hooks(&self) -> bool {
        self.admission.permits_after_hooks()
    }

    /// Takes the shared Politeness wake stream once, if active.
    pub(crate) fn take_wakes(&mut self) -> Option<Wakes> {
        self.admission.wakes()
    }

    /// Ends the hold on `key` (or every held key when `None`) after a wake.
    pub(crate) fn wake(&mut self, key: Option<&str>) {
        self.admission.wake(key);
    }

    /// Applies tightened Operator policy caps downward-only to `Admission`
    /// without reading any file (ADRs 0031 and 0140).
    pub(crate) async fn apply_tightened_caps(&mut self, settings: &Resolved) {
        self.admission.apply_tightened_caps(settings).await;
    }

    /// Runs pending jobs on the Run's own Politeness, if held by `Admission`.
    pub(crate) async fn serve_politeness(&mut self) {
        self.admission.serve_politeness().await;
    }

    /// Gives back every held Permit and withdraws waiters as the Run stops.
    pub(crate) async fn close_admission(&mut self) {
        self.admission.close().await;
    }

    /// Takes the post-hook Permit for `id` on `key` at `now`.
    pub(crate) async fn permit(&mut self, id: &str, key: &str, now: Instant) -> PermitAnswer {
        self.admission.permit(id, key, now).await
    }

    /// Releases the lead Permit held for `id` on `key` before a hop-1 redirect.
    pub(crate) async fn release_lead_permit(&mut self, id: &str, key: &str) {
        self.admission.release_lead_permit(id, key).await;
    }

    /// Room for second copies (hedges) under current Politeness and rate cap.
    pub(crate) fn second_copies(&self) -> SecondCopies {
        self.admission.second_copies()
    }

    /// Moment reserved by an in-memory Politeness grant for `id`, if any.
    pub(crate) fn reserved_send(&self, id: &str) -> Option<SystemTime> {
        self.admission.reserved_send(id)
    }

    /// When `Admission` next admits a request at or after `now`.
    pub(crate) fn ready_at(&self, now: Instant) -> Option<Instant> {
        self.admission.ready_at(now)
    }

    /// Whether the Run's rate cap holds ready requests at `now`.
    pub(crate) fn rate_held(&self, now: Instant) -> Option<RateHeld> {
        self.admission.rate_held(now)
    }

    /// Grouped view of waiting domains at `now` for progress reporting.
    pub(crate) fn queued(&mut self, now: Instant, sample: usize) -> Vec<QueuedGroup> {
        self.admission.queued(now, sample)
    }

    /// Writes any per-domain queue journal changes to the run file.
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(crate) async fn journal(
        &mut self,
        wall: SystemTime,
        now: Instant,
    ) -> Result<(), StateError> {
        if let Some(journal) = self.admission.journal(wall, now) {
            self.stored.journal(journal).await?;
        }
        Ok(())
    }

    /// Offers pending `items` to `Admission` through the single gate-offer seam.
    pub(crate) fn enqueue_pending(&mut self, items: impl IntoIterator<Item = Waiting>) {
        for item in items {
            self.offer(item);
        }
    }

    /// Keys any unkeyed pending work items in sealed rounds, offering each to
    /// `Admission` through the single gate-offer seam.
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(crate) async fn key_unkeyed(&mut self, found: Unkeyed) -> Result<bool, StateError> {
        let mut keyed = false;
        loop {
            let (items, more) = self.stored.key_unkeyed_round(found).await?;
            if !items.is_empty() {
                for waiting in items {
                    self.offer(waiting);
                }
                keyed = true;
            }
            if !more {
                return Ok(keyed);
            }
        }
    }

    /// Refills pending work items for `key` (or all domains when `None`) and,
    /// when `key` is `Some` and `refill_revisits` is true, refills deferred
    /// revisits for that domain through the single gate-offer seam.
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(crate) async fn fill(
        &mut self,
        key: Option<&str>,
        now_ms: u64,
        refill_revisits: bool,
    ) -> Result<(), StateError> {
        self.fill_pending(key).await?;
        if let Some(key) = key
            && refill_revisits
            && self.has_deferred_revisits(key)
        {
            self.refill_revisits(key, now_ms).await?;
        }
        Ok(())
    }

    async fn fill_pending(&mut self, key: Option<&str>) -> Result<(), StateError> {
        let bound = self.admission.bound();
        let pending = self.waiting(key, bound).await?;
        for item in pending {
            self.offer(item);
        }
        Ok(())
    }

    /// Withdraws all queued (unleased) revisits from `Admission`, clears
    /// deferred revisit tails, and refills pending work items for every domain
    /// whose source lane held a queued revisit.
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(crate) async fn drop_unleased_revisits(&mut self) -> Result<(), StateError> {
        let (withdrawn, source_keys) = self.revisits.drain_unleased();
        for (key, id) in withdrawn {
            self.admission.withdraw(&key, &id);
        }
        for key in source_keys {
            self.fill_pending(Some(&key)).await?;
        }
        Ok(())
    }

    /// Applies work-item moves taught by the Frontier at the end of a batch:
    /// withdraws merged requests, tracks newly pending requests, updates tally,
    /// and refills every affected domain.
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(crate) async fn apply_taught_moves(
        &mut self,
        (moved, changed): Moved,
        now_ms: u64,
        refill_revisits: bool,
    ) -> Result<(), StateError> {
        let mut keys = BTreeSet::new();
        for (moving, commits) in moved {
            match moving {
                Move::Merged(id, key) => {
                    self.admission.withdraw(&key, &id);
                    self.gone([(id, commits)]);
                    keys.insert(key);
                }
                Move::Given(leased) => {
                    for waiting in self.added(vec![*leased], commits) {
                        if !waiting.key.is_empty() {
                            keys.insert(waiting.key);
                        }
                    }
                }
            }
        }
        self.changed(changed);
        for key in keys {
            self.fill(Some(&key), now_ms, refill_revisits).await?;
        }
        Ok(())
    }

    /// Marks `key` refused until `until` (site asked for `asked`, past the
    /// Run's wait bound, ADR 0118).
    pub(crate) fn refuse_domain(&mut self, key: &str, until: Instant, asked: SystemTime) {
        self.admission.refuse(key, until, asked);
    }

    /// Returns one settled attempt's domain turn to `Admission`, refusing the
    /// domain first when `held_until` is past the Run's longest wait, and
    /// re-offering `waiting` to its queue when `requeue` is true.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors Admission::ended plus refusal and requeue flags without a shallow arg bag"
    )]
    pub(crate) async fn return_turn(
        &mut self,
        waiting: Waiting,
        effective_key: Option<&str>,
        now: Instant,
        wall: SystemTime,
        ended: Ended,
        held_until: Option<SystemTime>,
        requeue: bool,
    ) {
        let target_key = effective_key.unwrap_or(&waiting.key);
        if let Some(asked) = held_until
            && let Ok(wait) = asked.duration_since(wall)
        {
            self.refuse_domain(
                target_key,
                goodfetch_engine::retry_after::saturating_add_instant(now, wait),
                asked,
            );
        }
        self.admission
            .ended(&waiting.id, &waiting.key, effective_key, now, ended)
            .await;
        if requeue {
            self.offer(waiting);
        }
    }

    /// Fences every domain in `domains` in `Admission` (ADR 0054).
    pub(crate) fn fence_domains(&mut self, domains: &[String]) {
        for domain in domains {
            self.admission.fence_key(domain);
        }
    }

    /// Marks initial held-incoming domains in both `Admission` and `Invariants`
    /// when the delivery actor opens (#5204).
    pub(crate) fn hold_initial_incoming(&mut self, domains: &[String]) {
        self.fence_domains(domains);
        self.fences.mark_held_incoming(domains);
    }

    /// Fences `domains` in `Admission` and `Invariants` and persists durable
    /// `__goodfetch_held_incoming` sentinels in one actor turn (ADR 0054,
    /// #5204). Keeps in-memory fences in place on write failure so the
    /// publisher must retry until restart recovery is durable.
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(crate) async fn hold_incoming_domains(
        &mut self,
        domains: Vec<String>,
    ) -> Result<(), StateError> {
        if domains.is_empty() {
            return Ok(());
        }
        self.fence_domains(&domains);
        self.fences.mark_held_incoming(&domains);
        self.stored.mark_held_incoming_domains(domains).await
    }

    /// Whether `domain_key` has no in-flight attempts in `Admission` and no
    /// undrawn leased work items waiting for a Session draw.
    pub(crate) fn domain_idle(&self, domain_key: &str) -> bool {
        self.admission.in_flight(domain_key) == 0 && !self.has_undrawn_for(domain_key)
    }

    /// Seals the open batch, exports moving `domains` from the run file, marks
    /// them draining out on `Invariants`, and replaces the in-memory `Tally`
    /// (ADR 0054, ADR 0142). On error, unfences `domains` so the source
    /// Partition resumes serving them.
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(crate) async fn drain_fenced_domains(
        &mut self,
        domains: Vec<String>,
    ) -> Result<Vec<DomainHandoffSnapshot>, StateError> {
        if let Err(error) = self.seal().await {
            for domain in &domains {
                self.admission.unfence_key(domain);
            }
            return Err(error);
        }
        match self.stored.export_and_remove_domains(domains.clone()).await {
            Ok((snapshots, tally)) => {
                self.fences.mark_draining_out(&domains);
                self.tally = std::sync::Arc::new(tally);
                Ok(snapshots)
            }
            Err(error) => {
                for domain in &domains {
                    self.admission.unfence_key(domain);
                }
                Err(error)
            }
        }
    }

    /// Installs an incoming Partition handoff snapshot while fencing its
    /// domain, marking `held_incoming` on `Invariants`, withdrawing purged
    /// work items, updating tally, and offering newly installed pending work
    /// items through the single gate-offer seam.
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(crate) async fn install_handoff(
        &mut self,
        snapshot: DomainHandoffSnapshot,
    ) -> Result<usize, StateError> {
        let domain_key = snapshot.domain_key.clone();
        self.admission.fence_key(&domain_key);
        let installed = self.stored.install_domain_handoff(snapshot).await?;
        self.fences
            .mark_held_incoming(std::slice::from_ref(&domain_key));
        let committed = self.commits();
        if !installed.purged_ids.is_empty() {
            for id in &installed.purged_ids {
                self.admission.withdraw(&domain_key, id);
            }
            let purged_count = i64::try_from(installed.purged_ids.len()).unwrap_or(i64::MAX);
            self.gone(installed.purged_ids.into_iter().map(|id| (id, committed)));
            self.apply_purged_pending(purged_count);
        }
        let count = installed.added.len();
        self.changed(installed.changed);
        let added = self.added(installed.added, committed);
        self.enqueue_pending(added);
        Ok(count)
    }

    async fn refill_and_unfence_admission(
        &mut self,
        domains: &[String],
        now_ms: u64,
        refill_revisits: bool,
    ) -> Result<(), StateError> {
        for key in domains {
            self.fill(Some(key), now_ms, refill_revisits).await?;
        }
        for key in domains {
            self.admission.unfence_key(key);
        }
        Ok(())
    }

    /// Clears durable `__goodfetch_held_incoming` sentinels, clears in-memory
    /// `held_incoming`, restores queued prefixes while still fenced, then
    /// lifts each domain's fence in `Admission` (ADR 0054, #5204).
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(crate) async fn unfence_domains(
        &mut self,
        domains: &[String],
        now_ms: u64,
        refill_revisits: bool,
    ) -> Result<(), StateError> {
        if !domains.is_empty() {
            self.stored
                .clear_held_incoming_domains(domains.to_vec())
                .await?;
            self.fences.clear_held_incoming(domains);
        }
        self.refill_and_unfence_admission(domains, now_ms, refill_revisits)
            .await
    }

    /// Atomically clears both durable `__goodfetch_held_incoming` and stale
    /// `__goodfetch_draining_out` sentinels, clears both in-memory fences,
    /// restores queued prefixes, and unfences `domain_key` in `Admission`
    /// (#4512, #5204).
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(crate) async fn activate_domain(
        &mut self,
        domain_key: &str,
        now_ms: u64,
        refill_revisits: bool,
    ) -> Result<(), StateError> {
        let domain_owned = domain_key.to_owned();
        self.stored
            .activate_domain_sentinels(domain_owned.clone())
            .await?;
        let slice = std::slice::from_ref(&domain_owned);
        self.fences.clear_held_incoming(slice);
        self.fences.clear_draining_out(slice);
        self.refill_and_unfence_admission(slice, now_ms, refill_revisits)
            .await
    }

    /// Clears a stale `draining_out` fence for `domain_key` across SQLite and
    /// `Invariants` without deleting live domain rows, optionally unfencing
    /// `Admission` when `preserve_held_incoming` is `false` (#4512, #5204).
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(crate) async fn clear_draining_out_domain(
        &mut self,
        domain_key: &str,
        preserve_held_incoming: bool,
        now_ms: u64,
        refill_revisits: bool,
    ) -> Result<(), StateError> {
        let domain_owned = domain_key.to_owned();
        let slice = std::slice::from_ref(&domain_owned);
        self.stored
            .clear_draining_out_domains(slice.to_vec())
            .await?;
        self.fences.clear_draining_out(slice);
        if !preserve_held_incoming {
            self.refill_and_unfence_admission(slice, now_ms, refill_revisits)
                .await?;
        }
        Ok(())
    }

    /// Persists the durable `__goodfetch_draining_out` sentinel and marks
    /// `domain_key` draining out in `Admission` and `Invariants` (#4475,
    /// #4502, #5204).
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(crate) async fn mark_draining_out_durable(
        &mut self,
        domain_key: &str,
    ) -> Result<(), StateError> {
        let domain_owned = domain_key.to_owned();
        self.stored
            .mark_draining_out_domain(domain_owned.clone())
            .await?;
        let slice = std::slice::from_ref(&domain_owned);
        self.fence_domains(slice);
        self.fences.mark_draining_out(slice);
        Ok(())
    }

    /// Rolls back `draining_out` on a surviving source Partition: attempts to
    /// clear durable `__goodfetch_draining_out` sentinels, always clears
    /// in-memory `draining_out`, and unfences `unfence_admission` domains even
    /// if the SQLite clear failed so the surviving Partition keeps making
    /// progress (#4475, #5204). Returns `(result, woke_delivery)`.
    pub(crate) async fn rollback_drained_domains(
        &mut self,
        domains: &[String],
        unfence_admission: &[String],
        now_ms: u64,
        refill_revisits: bool,
    ) -> (Result<(), StateError>, bool) {
        let sqlite_error = self
            .stored
            .clear_draining_out_domains(domains.to_vec())
            .await
            .err();
        self.fences.clear_draining_out(domains);
        let mut fill_error = None;
        for key in unfence_admission {
            if let Err(error) = self.fill(Some(key), now_ms, refill_revisits).await
                && fill_error.is_none()
            {
                fill_error = Some(error);
            }
        }
        for key in unfence_admission {
            self.admission.unfence_key(key);
        }
        let woke = !unfence_admission.is_empty();
        let result = match (sqlite_error, fill_error) {
            (Some(error), _) | (None, Some(error)) => Err(error),
            (None, None) => Ok(()),
        };
        (result, woke)
    }

    /// Commits post-ack cleanup of a drained domain in one actor turn: deletes
    /// source rows in SQLite (preserving `__goodfetch_held_incoming` when
    /// `preserve_held_incoming` is true), evicts deleted pending visits from
    /// `UnwrittenVisits`, updates `Invariants`, clears gate/revisit/pending
    /// caches, preserves a fence when `keep_fenced` is true, and applies
    /// drained tally deltas (#4475, #4512, #5204).
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(crate) async fn commit_drained_domain(
        &mut self,
        domain_key: &str,
        preserve_held_incoming: bool,
        keep_fenced: bool,
    ) -> Result<(), StateError> {
        let drained = self
            .stored
            .remove_drained_domain(domain_key.to_owned(), preserve_held_incoming)
            .await?;
        self.stored
            .invariants()
            .frontier()
            .forget_visited(&drained.deleted_pending_visits);
        self.fences
            .commit_draining_out(domain_key, drained.tally_delta);
        if !preserve_held_incoming {
            let domain_owned = domain_key.to_owned();
            self.fences
                .clear_held_incoming(std::slice::from_ref(&domain_owned));
        }
        self.admission.remove_key(domain_key);
        self.revisits.remove_domain(domain_key);
        self.kept.remove_domain(domain_key);
        if keep_fenced {
            self.admission.fence_key(domain_key);
        } else {
            self.admission.unfence_key(domain_key);
        }
        self.apply_drained_tally_deltas();
        Ok(())
    }

    /// Seals the open batch and returns the union of persisted, queued/active,
    /// and undrawn domain keys (ADR 0054).
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(crate) async fn seal_and_list_domains(&mut self) -> Result<Vec<String>, StateError> {
        self.seal().await?;
        let persisted = self.stored.distinct_domains().await?;
        let mut all: BTreeSet<String> = persisted.into_iter().collect();
        all.extend(self.admission.known_keys());
        all.extend(self.undrawn_domains());
        Ok(all.into_iter().collect())
    }

    /// Serves up to `reserved_bytes.len()` work items for delivery: while any
    /// leased work item waits for a browser Session draw (`undrawn`), redraws
    /// those first; otherwise runs the authoritative batch admission, charging,
    /// site-refusal settlement, claiming, stale-turn return, refill, and
    /// Session drawing cycle.
    ///
    /// # Errors
    ///
    /// The run file's or a non-refusal charging error.
    pub(crate) async fn serve_batch<F>(
        &mut self,
        args: AdmitBatch<'_, F>,
    ) -> Result<AdmittedBatch, StateError>
    where
        F: Fn(&str) -> Option<u64> + Send + 'static,
    {
        let AdmitBatch {
            now,
            wall,
            ended_at,
            charging,
            mut reserved_bytes,
            drawing,
            refill_revisits,
            on_error,
        } = args;
        if !self.undrawn.is_empty() {
            return Ok(AdmittedBatch {
                drawn: self.redraw(drawing, reserved_bytes),
                ended_unsent: 0,
                behind_domains: Vec::new(),
            });
        }
        let room = reserved_bytes.len();
        let AdmittedLeases {
            leased,
            ended_unsent,
            behind_domains,
        } = self
            .admit_ready(
                now,
                wall,
                ended_at,
                room,
                Some(charging),
                refill_revisits,
                on_error,
            )
            .await?;
        if leased.is_empty() {
            return Ok(AdmittedBatch {
                drawn: Vec::new(),
                ended_unsent,
                behind_domains,
            });
        }
        let mut drawn = Vec::with_capacity(leased.len());
        for leased in leased {
            let planned = self.plan(drawing, leased);
            let attempt_bytes = reserved_bytes.pop().expect(
                "invariant: caller pre-reserved one AttemptBytes per asked work item before claiming",
            );
            match self.draw(drawing, planned, attempt_bytes) {
                Ok(one) => drawn.push(one),
                Err(waits) => self.undrawn.push_back(*waits),
            }
        }
        Ok(AdmittedBatch {
            drawn,
            ended_unsent,
            behind_domains,
        })
    }

    /// Authoritative admission-plus-refill cycle shared by [`Self::serve_batch`]
    /// and unit tests: admits ready items up to `room`, breaks early on
    /// `Refill::LaneDrained`, charges `REQUESTS` on E3 when `charging` is
    /// present, settles site-refused items via `end_unsent`, reads leasable
    /// rows, queues their claim, returns stale turns, and refills both pending
    /// work items and deferred revisits for every drained domain.
    #[expect(
        clippy::too_many_arguments,
        reason = "internal core shared by serve_batch and unit tests without duplicating admission orchestration"
    )]
    pub(super) async fn admit_ready<F>(
        &mut self,
        now: Instant,
        wall: SystemTime,
        ended_at: SystemTime,
        room: usize,
        charging: Option<&RunCharging>,
        refill_revisits: bool,
        on_error: F,
    ) -> Result<AdmittedLeases, StateError>
    where
        F: Fn(&str) -> Option<u64> + Send + 'static,
    {
        let mut asked = Vec::new();
        let mut drained = Vec::new();
        let mut refused = Vec::new();
        let mut charges = UnjournaledCharges::default();
        while asked.len() < room {
            let Some(admitted) = self.admission.admit(now).await else {
                break;
            };
            // Claim the group before a truncated lane refills. Otherwise a
            // second turn can miss its head or offer the same request twice.
            let refill_first = admitted.refill.before_next_turn();
            if let Some(until) = admitted.refused_until {
                if admitted.refill.needed() {
                    drained.push(admitted.key.clone());
                }
                refused.push((admitted, until));
                if refill_first {
                    break;
                }
                continue;
            }
            if let Some(charging) = charging {
                match charging.charge_unjournaled(&mut charges, REQUESTS, 1).await {
                    Ok(()) => {}
                    Err(ChargeError::Refused(Refusal::Reached(_) | Refusal::NotUnderstood(_))) => {
                        break;
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            if admitted.refill.needed() {
                drained.push(admitted.key.clone());
            }
            asked.push((admitted.id, admitted.key));
            if refill_first {
                break;
            }
        }
        let behind_domains =
            if self.revisits.enabled && asked.len() < room && self.has_queued_revisits() {
                self.collect_newly_behind_revisit_domains(now, HELD_DOMAINS)
            } else {
                Vec::new()
            };
        let ended_unsent = if refused.is_empty() {
            0
        } else {
            self.end_unsent_admitted(refused, ended_at, now, on_error)
                .await?
        };
        let leased = if asked.is_empty() {
            Vec::new()
        } else {
            let leased = self.leasable(asked.clone()).await?;
            if charging.is_some() || !leased.is_empty() {
                let job = self.claim(&leased);
                let claim = self
                    .stored
                    .queue_claim(charging.map(|c| (c, charges)), leased.len(), job)
                    .await?;
                self.claiming(claim, &leased);
            }
            // A work item a rule learned later merged after the gate took it is
            // no longer pending: it gives its domain's turn back unsent.
            for (id, key) in &asked {
                if !leased.iter().any(|item| item.crawl_request.id == *id) {
                    self.admission.ended(id, key, None, now, Ended::Done).await;
                }
            }
            leased
        };
        let now_ms = timestamp_ms(wall);
        for key in drained {
            self.fill(Some(&key), now_ms, refill_revisits).await?;
        }
        Ok(AdmittedLeases {
            leased,
            ended_unsent,
            behind_domains,
        })
    }

    async fn end_unsent_admitted<F>(
        &mut self,
        refused: Vec<(Admitted, SystemTime)>,
        ended_at: SystemTime,
        now: Instant,
        on_error: F,
    ) -> Result<usize, StateError>
    where
        F: Fn(&str) -> Option<u64> + Send + 'static,
    {
        let items = refused.iter().map(|(admitted, until)| {
            (
                admitted.id.clone(),
                crate::work_items::Failure::unsent_refusal(*until),
                *until,
            )
        });
        let ended = self.end_unsent(items, ended_at, on_error).await;
        for (admitted, _) in refused {
            self.admission
                .ended(&admitted.id, &admitted.key, None, now, Ended::Done)
                .await;
        }
        ended
    }

    fn collect_newly_behind_revisit_domains(&mut self, now: Instant, sample: usize) -> Vec<String> {
        let mut newly_behind = Vec::new();
        let queued = self.admission.queued(now, sample);
        for group in queued {
            if group.held.is_none() {
                continue;
            }
            for (domain, _) in group.sample {
                if self.has_queued_revisit_for(&domain) && self.mark_revisit_domain_behind(&domain)
                {
                    newly_behind.push(domain);
                }
            }
        }
        newly_behind
    }
}
