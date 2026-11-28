//! Each live Run's host cache (spec #2164): the rule lists its pages'
//! hosts built, kept up to its `filter_lists.host_cache`, so a page on a
//! host already seen builds none. Every page of the Run takes the one
//! cache, whichever Session or fetch tier reads it; it is emptied at each
//! sample that finds the Resource governor's memory critical, and what it
//! holds as the Run ends is counted into the Run's counted work.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::sync::Mutex;

use goodfetch_clean_up_rules::removal::HostCache;
use goodfetch_counted_work::Row;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::settings::{RunSettings, Values, value_as};
use goodfetch_protocol::governor::GovernorLevel;
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::settings::FILTER_LISTS_HOST_CACHE;
use tokio_util::sync::CancellationToken;

use super::clean_up::effective;
use super::{RunPowers, lock};

/// The host cache of each live Run, held until the Run ends.
#[derive(Default)]
pub(super) struct HostCaches(Mutex<BTreeMap<RunId, Held>>);

/// One live Run's host cache.
struct Held {
    /// Cancelled once the Run ends.
    live: CancellationToken,
    cache: Arc<HostCache>,
}

impl HostCaches {
    /// `run`'s host cache, made on its first page, bounded by its
    /// `filter_lists.host_cache`.
    pub(super) fn of(&self, run: &RunPowers) -> Arc<HostCache> {
        let identity = run.identity();
        let mut held = lock(&self.0);
        held.retain(|_, held| !held.live.is_cancelled());
        if let Some(held) = held.get(identity.id()) {
            return Arc::clone(&held.cache);
        }
        let cache = Arc::new(HostCache::new(bound(identity)));
        let live = identity.owner().child_token();
        // A Run already ended keeps nothing for a later page of its own.
        if live.is_cancelled() {
            return cache;
        }
        watch(run, &cache);
        held.insert(
            identity.id().clone(),
            Held {
                live,
                cache: Arc::clone(&cache),
            },
        );
        cache
    }

    /// Drops every entry in `run_id`'s host cache, used at a Clean-up rules
    /// version switch so no page mixes versions (spec #2164 story 11, #1873).
    pub(super) fn clear_run(&self, run_id: &RunId) {
        let held = lock(&self.0);
        if let Some(held) = held.get(run_id) {
            held.cache.clear();
        }
    }
}

/// `run`'s `filter_lists.host_cache`; its catalog default without settings.
fn bound(run: &RunIdentity) -> u64 {
    let resolved = run.settings().map(RunSettings::resolved);
    value_as(
        &FILTER_LISTS_HOST_CACHE,
        effective(resolved, &Values::default(), &FILTER_LISTS_HOST_CACHE),
    )
}

/// Empties `cache` at each governor sample of `run` that finds memory
/// critical, and counts what it holds into `run`'s counted work as the Run
/// ends: its end waits for its tasks, so the count lands before its report.
fn watch(run: &RunPowers, cache: &Arc<HostCache>) {
    let identity = run.identity();
    let mut samples = run.governor.share().samples();
    let ending = identity.owner().child_token();
    let work = identity.metrics().counted_work().clone();
    let cache = Arc::clone(cache);
    identity.spawn(async move {
        loop {
            tokio::select! {
                () = ending.cancelled() => break,
                changed = samples.changed() => if changed.is_err() {
                    ending.cancelled().await;
                    break;
                },
            }
            if *samples.borrow_and_update() == GovernorLevel::Critical {
                cache.clear();
            }
        }
        work.count_many(Row::PageHostCacheEntries, cache.entries());
        work.count_many(Row::PageHostCacheBytes, cache.bytes());
    });
}
