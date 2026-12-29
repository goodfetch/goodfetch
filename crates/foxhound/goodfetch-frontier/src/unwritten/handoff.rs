//! Partition handoff and initial-seeding helpers for [`UnwrittenVisits`]
//! (ADR 0054, ADR 0093): notes transferred scope seeds and visited identities
//! in memory alongside the run file and evicts deleted pending visits on
//! post-handoff cleanup.

use super::{Space, UnwrittenVisits};

impl UnwrittenVisits {
    /// Notes transferred scope-seed `measures` (from a Partition handoff or
    /// initial Partition seeding, ADR 0054) in memory (`Space::Seed` and
    /// `widened`) alongside the run file's `scope_seeds` table so batched
    /// [`crate::Scope::reached`] sees handed-off seeds immediately.
    pub fn note_transferred_seeds(&self, measures: &[String]) {
        if measures.is_empty() {
            return;
        }
        let mut holding = self.lock();
        let tag = holding.committed;
        holding.held.widened = Some(tag);
        for measure in measures {
            holding
                .held
                .write(Space::Seed, (measure.as_str(), 0), "", tag);
        }
        holding.held.report();
    }

    /// Notes transferred `identities` (from a Partition handoff or `runs adopt`,
    /// ADR 0054) in memory alongside the run file's `visited` table so in-memory
    /// duplicate checks never miss a handed-off seen fingerprint.
    pub fn note_transferred_visits(&self, identities: &[String]) {
        if identities.is_empty() {
            return;
        }
        let mut holding = self.lock();
        let tag = holding.committed;
        for identity in identities {
            holding
                .held
                .write(Space::Visited, (identity.as_str(), 0), "handoff", tag);
        }
        holding.held.report();
    }

    /// Evicts `identities` (pending visits removed when their domain was handed
    /// off to another Partition, ADR 0054) from memory so returning domains are
    /// not falsely deduplicated against deleted pending rows.
    pub fn forget_visited(&self, identities: &[String]) {
        if identities.is_empty() {
            return;
        }
        let mut holding = self.lock();
        for identity in identities {
            if let Some(id) = holding.held.entries.find(Space::Visited, identity.as_str()) {
                holding.held.entries.remove(id);
            }
        }
        holding.held.report();
    }
}
