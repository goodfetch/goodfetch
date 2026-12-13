//! The crawl's requests by state as its Run state counts them, in memory
//! (ADR 0142; #2167): how many work items are left to deliver, how the
//! ended requests ended, and each sitemap seed's report. The delivery
//! loop, which owns the Run state, reads them once from the run file as
//! the crawl opens, then counts what each job of the run-state writer
//! answers that it changed ([`Changed`]): the jobs it queued itself and
//! the lesson a handler's attempt teaches the Frontier in a job of its
//! own. A live crawl's progress is built from them and reads no count
//! from the run file.
//!
//! The counts are signed. A handler attempt's lesson runs beside the
//! loop's jobs, and what it merged is counted when its attempt settles,
//! so a request a later job gave back may leave a count before it joined
//! it. What a value of the progress shows never goes below zero.

use std::collections::BTreeMap;
use std::sync::Arc;

use goodfetch_frontier::{sitemap, syndication};
use goodfetch_protocol::foxhound::outcomes::OutcomeKind;
use goodfetch_protocol::foxhound::progress::RequestProgress;
use goodfetch_protocol::foxhound::report::{CountOf, SitemapReport, SourceReport};
use rusqlite::Connection;

use crate::work_items::{self, Changed, CountedAs};

/// The crawl's requests by state, as its Run state counts them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Tally {
    /// The work items left to deliver: pending, or leased to an attempt.
    left: i64,
    /// The ended requests, by kind, then by what each counts under: its
    /// skip reason, Error code or Block cause, none for `succeeded`. None
    /// counts zero.
    ended: BTreeMap<OutcomeKind, BTreeMap<Arc<str>, i64>>,
    /// Each sitemap seed's report, in the order the seeds were given.
    sitemaps: Arc<[SitemapReport]>,
    /// Each syndication source's report, in the order the sources were added.
    sources: Arc<[SourceReport]>,
}

impl Tally {
    /// The counts the run file `connection` reads holds: what a crawl's
    /// Run state starts from as it opens.
    ///
    /// # Errors
    ///
    /// The run file's.
    pub(crate) fn read(connection: &Connection) -> rusqlite::Result<Self> {
        let mut tally = Self {
            left: i64::try_from(work_items::left(connection)?).unwrap_or(i64::MAX),
            ended: BTreeMap::new(),
            sitemaps: sitemap::reports(connection)?.into(),
            sources: syndication::reports(connection)?.into(),
        };
        let (ended, _) = work_items::ended_counts(connection)?;
        for (kind, name, count) in ended {
            let Some(kind) = OutcomeKind::ALL
                .into_iter()
                .find(|known| known.as_str() == kind)
            else {
                continue;
            };
            let count = i64::try_from(count).unwrap_or(i64::MAX);
            tally.count(&(kind, name), count);
        }
        Ok(tally)
    }

    /// Counts what a job `changed`: each work item it added is left to
    /// deliver, each request it ended left that count for its ending's,
    /// each sitemap's fetch it ended left it for none, each ended request
    /// or failed fetch it made pending again came back, and the sitemap
    /// seeds' reports are those it read, when it changed them.
    pub(crate) fn change(&mut self, changed: Changed) {
        let (left_delta, sitemaps, sources) =
            changed.apply_outcomes(|counted, by| self.count(counted, by));
        self.left += left_delta;
        if let Some(sitemaps) = sitemaps {
            self.sitemaps = sitemaps.into();
        }
        if let Some(sources) = sources {
            self.sources = sources.into();
        }
    }

    /// Subtracts pending work items and outcome counts removed post-ack for a
    /// drained Partition domain (#4475).
    pub(crate) fn apply_drained_domain(
        &mut self,
        deleted_pending: i64,
        outcome_decrements: &[(String, String, i64)],
    ) {
        self.left = self.left.saturating_sub(deleted_pending);
        for (kind_str, name, count) in outcome_decrements {
            let Some(kind) = OutcomeKind::ALL
                .into_iter()
                .find(|known| known.as_str() == kind_str)
            else {
                continue;
            };
            self.count(&(kind, name.clone()), -*count);
        }
    }

    /// Counts `by` more requests ended as `ended`, less when negative.
    fn count(&mut self, (kind, name): &CountedAs, by: i64) {
        let of_kind = self.ended.entry(kind.clone()).or_default();
        let counted = if let Some(count) = of_kind.get_mut(name.as_str()) {
            *count += by;
            *count
        } else {
            of_kind.insert(Arc::from(name.as_str()), by);
            by
        };
        if counted == 0 {
            of_kind.remove(name.as_str());
            if of_kind.is_empty() {
                self.ended.remove(kind);
            }
        }
    }

    /// How many work items are left to deliver: pending, or leased to an
    /// attempt.
    pub(crate) fn left(&self) -> u64 {
        u64::try_from(self.left).unwrap_or(0)
    }

    /// How many work items wait to be leased: those left to deliver less
    /// the `leased` ones leased to an attempt.
    pub(crate) fn pending(&self, leased: usize) -> u64 {
        self.left()
            .saturating_sub(u64::try_from(leased).unwrap_or(u64::MAX))
    }

    /// The ended requests of `kind`, by what each counts under, in the
    /// order of those names, with how many there are of each: those that
    /// count at least one.
    pub(super) fn ended(&self, kind: &OutcomeKind) -> impl Iterator<Item = (&str, u64)> {
        self.ended
            .get(kind)
            .into_iter()
            .flatten()
            .filter_map(|(name, count)| {
                let count = u64::try_from(*count).ok().filter(|count| *count > 0)?;
                Some((&**name, count))
            })
    }

    /// The requests of `kind` this tally counts ended: how many, and how
    /// many under each skip reason, Error code or Block cause.
    fn ended_as(&self, kind: &OutcomeKind) -> (u64, Vec<CountOf>) {
        let by: Vec<CountOf> = self
            .ended(kind)
            .map(|(name, count)| CountOf {
                name: name.to_owned(),
                count,
            })
            .collect();
        (by.iter().map(|of| of.count).sum(), by)
    }

    /// Projects this tally into the live crawl progress counts and its
    /// sitemap and syndication reports for `in_flight` leased requests,
    /// leaving `fetching`, `handling` and `in_human_pause` at zero for the
    /// caller to fill from its live in-flight list.
    pub(crate) fn progress_snapshot(
        &self,
        in_flight: usize,
    ) -> (RequestProgress, &[SitemapReport], &[SourceReport]) {
        let (succeeded, _) = self.ended_as(&OutcomeKind::Succeeded);
        let (failed, by_error_code) = self.ended_as(&OutcomeKind::Failed);
        let (skipped, by_skip_reason) = self.ended_as(&OutcomeKind::Skipped);
        let (blocked, by_block_cause) = self.ended_as(&OutcomeKind::Blocked);
        let (unchanged, _) = self.ended_as(&OutcomeKind::Unchanged);
        let (gone, _) = self.ended_as(&OutcomeKind::Gone);
        let requests = RequestProgress {
            pending: self.pending(in_flight),
            fetching: 0,
            handling: 0,
            in_human_pause: 0,
            succeeded,
            failed,
            skipped,
            blocked,
            unchanged,
            gone,
            by_skip_reason,
            by_error_code,
            by_block_cause,
        };
        (requests, &self.sitemaps, &self.sources)
    }
}

#[cfg(test)]
mod tests;
