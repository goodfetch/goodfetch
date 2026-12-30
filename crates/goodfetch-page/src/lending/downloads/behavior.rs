//! Context-scoped `Browser.setDownloadBehavior` ownership and in-flight
//! watcher coordination across concurrent lends (ADR 0089; #806).

use std::collections::BTreeMap;
use std::sync::Arc;

use goodfetch_protocol::page::PageId;
use goodfetch_protocol::page::lend::CdpEndpointId;
use tokio_util::sync::CancellationToken;

use crate::sync::{AtomicBool, AtomicU64, Mutex, Ordering};

/// Follow-up `Browser.setDownloadBehavior` command required when in-flight
/// state on the same browser context changed while a restore was in flight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FollowUpRestore {
    None,
    DisableEvents,
    EnableEvents,
}

#[derive(Default)]
struct ContextBehaviorState {
    /// Monotonic generation advanced only when a watcher actually attempts
    /// `Browser.setDownloadBehavior(allowAndName)`.
    generation: u64,
    /// Generation currently holding `allowAndName` on this context, cleared
    /// once restored to `default`/`deny`.
    active_allow_generation: Option<u64>,
    /// Whether `default` was restored with `eventsEnabled: true` on a
    /// non-headless-shell browser so in-flight downloads keep receiving
    /// `Browser.downloadProgress` until the last in-flight watcher settles.
    events_pending_disable: bool,
    /// Count of live watchers on this context currently tracking at least one
    /// in-flight download.
    in_flight_watchers: usize,
    /// Count of live registrations on this context; prunes the entry at 0.
    live_watchers: usize,
}

#[derive(Default)]
struct RegistryInner {
    /// Active grace watcher per lent Page: lending a sibling Page in the same
    /// Session never cancels this Page's grace watcher, while re-lending the
    /// same Page supersedes its prior grace watcher. Pruned on watcher exit.
    page_watchers: BTreeMap<PageId, (CdpEndpointId, CancellationToken)>,
    /// Per-`(BrowserId, browser_context_id)` download-behavior ownership and
    /// in-flight watcher accounting. Pruned when `live_watchers == 0`.
    context_behaviors: BTreeMap<(u64, String), ContextBehaviorState>,
}

/// Engine-wide coordinator for Lent page download watchers and
/// `Browser.setDownloadBehavior` restoration across concurrent lends.
#[derive(Clone, Default)]
pub(crate) struct DownloadBehaviorRegistry {
    inner: Arc<Mutex<RegistryInner>>,
}

impl DownloadBehaviorRegistry {
    /// Registers a new download watcher for `(page_id, endpoint_id)` on
    /// `context_key`, superseding any prior grace watcher on the same
    /// `page_id` without advancing the context's behavior generation until
    /// [`DownloadBehaviorClaim::mark_behavior_attempted`] runs.
    pub(crate) fn register(
        &self,
        page_id: PageId,
        endpoint_id: CdpEndpointId,
        context_key: (u64, String),
        token: CancellationToken,
    ) -> (DownloadBehaviorLease, DownloadBehaviorClaim) {
        {
            let mut guard = self.inner.lock();
            if let Some((_, previous)) = guard
                .page_watchers
                .insert(page_id.clone(), (endpoint_id.clone(), token))
            {
                previous.cancel();
            }
            let owner = guard
                .context_behaviors
                .entry(context_key.clone())
                .or_default();
            owner.live_watchers += 1;
        }
        let state = Arc::new(WatcherBehaviorState {
            registry: Arc::clone(&self.inner),
            page_id,
            endpoint_id,
            context_key,
            claimed_generation: AtomicU64::new(0),
            in_flight: AtomicBool::new(false),
            dropped: AtomicBool::new(false),
        });
        (
            DownloadBehaviorLease {
                state: Arc::clone(&state),
            },
            DownloadBehaviorClaim { state },
        )
    }
}

struct WatcherBehaviorState {
    registry: Arc<Mutex<RegistryInner>>,
    page_id: PageId,
    endpoint_id: CdpEndpointId,
    context_key: (u64, String),
    claimed_generation: AtomicU64,
    in_flight: AtomicBool,
    dropped: AtomicBool,
}

/// Claim handle used by `page.lend` right before `enable_lent_downloads` so a
/// lend that fails or cancels earlier never advances the context generation.
pub(crate) struct DownloadBehaviorClaim {
    state: Arc<WatcherBehaviorState>,
}

impl DownloadBehaviorClaim {
    /// Advances the context behavior generation and claims active
    /// `allowAndName` ownership immediately before `Browser.setDownloadBehavior`
    /// is sent. Returns `false` if the watcher already exited before this ran.
    pub(crate) fn mark_behavior_attempted(&self) -> bool {
        let mut guard = self.state.registry.lock();
        if self.state.dropped.load(Ordering::Acquire) {
            return false;
        }
        if self.state.claimed_generation.load(Ordering::Acquire) != 0 {
            return true;
        }
        let Some(owner) = guard.context_behaviors.get_mut(&self.state.context_key) else {
            return false;
        };
        owner.generation += 1;
        let generation = owner.generation;
        owner.active_allow_generation = Some(generation);
        owner.events_pending_disable = false;
        self.state
            .claimed_generation
            .store(generation, Ordering::Release);
        true
    }
}

/// Ownership lease held solely by one `DownloadWatcher` task; dropping it
/// prunes the watcher's entries from [`DownloadBehaviorRegistry`].
pub(crate) struct DownloadBehaviorLease {
    state: Arc<WatcherBehaviorState>,
}

impl DownloadBehaviorLease {
    /// Updates whether this watcher currently holds at least one in-flight
    /// download on its `(BrowserId, browser_context_id)` scope.
    pub(super) fn set_in_flight(&self, active: bool) {
        let Some(mut guard) = self.state.registry.lock_if_live() else {
            return;
        };
        if self.state.dropped.load(Ordering::Acquire) {
            return;
        }
        let previous = self.state.in_flight.swap(active, Ordering::AcqRel);
        if previous == active {
            return;
        }
        if let Some(owner) = guard.context_behaviors.get_mut(&self.state.context_key) {
            if active {
                owner.in_flight_watchers += 1;
            } else {
                owner.in_flight_watchers = owner.in_flight_watchers.saturating_sub(1);
            }
        }
    }

    /// Plans restoring `allowAndName` -> `default`/`deny` if this watcher still
    /// holds `active_allow_generation`. Keeps `active_allow_generation`
    /// reserved until [`Self::finish_allow_restore`] runs so a sibling settling
    /// mid-restore cannot send `(default, false)` ahead of `(default, true)`.
    pub(super) fn begin_allow_restore(&self, is_headless_shell: bool) -> Option<(u64, bool)> {
        let my_gen = self.state.claimed_generation.load(Ordering::Acquire);
        if my_gen == 0 {
            return None;
        }
        let guard = self.state.registry.lock_if_live()?;
        let owner = guard.context_behaviors.get(&self.state.context_key)?;
        if owner.active_allow_generation != Some(my_gen) {
            return None;
        }
        let keep_events = !is_headless_shell && owner.in_flight_watchers > 0;
        Some((my_gen, keep_events))
    }

    /// Commits completion of the `allowAndName` restore started by
    /// [`Self::begin_allow_restore`] and reports whether a follow-up restore is
    /// needed because in-flight state changed while the CDP command was running.
    pub(super) fn finish_allow_restore(
        &self,
        restored_generation: u64,
        kept_events_enabled: bool,
        is_headless_shell: bool,
    ) -> FollowUpRestore {
        let Some(mut guard) = self.state.registry.lock_if_live() else {
            return FollowUpRestore::None;
        };
        let Some(owner) = guard.context_behaviors.get_mut(&self.state.context_key) else {
            return FollowUpRestore::None;
        };
        if owner.active_allow_generation != Some(restored_generation) {
            return FollowUpRestore::None;
        }
        owner.active_allow_generation = None;
        if is_headless_shell {
            owner.events_pending_disable = false;
            return FollowUpRestore::None;
        }
        match (kept_events_enabled, owner.in_flight_watchers > 0) {
            (true, true) => {
                owner.events_pending_disable = true;
                FollowUpRestore::None
            }
            (true, false) => {
                owner.events_pending_disable = false;
                FollowUpRestore::DisableEvents
            }
            (false, true) => {
                owner.events_pending_disable = true;
                FollowUpRestore::EnableEvents
            }
            (false, false) => {
                owner.events_pending_disable = false;
                FollowUpRestore::None
            }
        }
    }

    /// Claims responsibility for sending the final `(default, eventsEnabled: false)`
    /// once all in-flight downloads on this context have settled and no newer
    /// lend holds `allowAndName`.
    pub(super) fn take_disable_events_after_in_flight(&self, is_headless_shell: bool) -> bool {
        if is_headless_shell {
            return false;
        }
        let Some(mut guard) = self.state.registry.lock_if_live() else {
            return false;
        };
        let Some(owner) = guard.context_behaviors.get_mut(&self.state.context_key) else {
            return false;
        };
        if owner.active_allow_generation.is_none()
            && owner.events_pending_disable
            && owner.in_flight_watchers == 0
        {
            owner.events_pending_disable = false;
            true
        } else {
            false
        }
    }

    /// Marks `events_pending_disable = true` and returns `true` when a late
    /// download begins after `default` was already restored with
    /// `eventsEnabled: false` and no newer lend holds `allowAndName`.
    pub(super) fn begin_late_in_flight_events(&self, is_headless_shell: bool) -> bool {
        if is_headless_shell || self.state.claimed_generation.load(Ordering::Acquire) == 0 {
            return false;
        }
        let Some(mut guard) = self.state.registry.lock_if_live() else {
            return false;
        };
        let Some(owner) = guard.context_behaviors.get_mut(&self.state.context_key) else {
            return false;
        };
        if owner.active_allow_generation.is_none()
            && !owner.events_pending_disable
            && owner.in_flight_watchers > 0
        {
            owner.events_pending_disable = true;
            true
        } else {
            false
        }
    }
}

impl Drop for DownloadBehaviorLease {
    fn drop(&mut self) {
        let Some(mut guard) = self.state.registry.lock_on_drop() else {
            return;
        };
        self.state.dropped.store(true, Ordering::Release);
        if guard
            .page_watchers
            .get(&self.state.page_id)
            .is_some_and(|(endpoint_id, _)| *endpoint_id == self.state.endpoint_id)
        {
            guard.page_watchers.remove(&self.state.page_id);
        }
        let my_gen = self.state.claimed_generation.load(Ordering::Acquire);
        let was_in_flight = self.state.in_flight.swap(false, Ordering::AcqRel);
        let remove_context =
            if let Some(owner) = guard.context_behaviors.get_mut(&self.state.context_key) {
                if was_in_flight {
                    owner.in_flight_watchers = owner.in_flight_watchers.saturating_sub(1);
                }
                if my_gen != 0 && owner.active_allow_generation == Some(my_gen) {
                    owner.active_allow_generation = None;
                }
                owner.live_watchers = owner.live_watchers.saturating_sub(1);
                owner.live_watchers == 0
            } else {
                false
            };
        if remove_context {
            guard.context_behaviors.remove(&self.state.context_key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_active_allow_owner(lease: &DownloadBehaviorLease) -> bool {
        let my_gen = lease.state.claimed_generation.load(Ordering::Acquire);
        if my_gen == 0 {
            return false;
        }
        lease.state.registry.lock_if_live().is_some_and(|guard| {
            guard
                .context_behaviors
                .get(&lease.state.context_key)
                .is_some_and(|owner| owner.active_allow_generation == Some(my_gen))
        })
    }

    fn registry_counts(registry: &DownloadBehaviorRegistry) -> (usize, usize) {
        let guard = registry.inner.lock();
        (guard.page_watchers.len(), guard.context_behaviors.len())
    }

    #[test]
    fn download_watcher_registry_isolates_siblings_supersedes_same_page_and_prunes_on_drop() {
        let registry = DownloadBehaviorRegistry::default();
        let page1 = PageId("page-1".to_owned());
        let page2 = PageId("page-2".to_owned());
        let ep1 = CdpEndpointId("page-1.lend-1".to_owned());
        let ep2 = CdpEndpointId("page-2.lend-2".to_owned());
        let ep3 = CdpEndpointId("page-1.lend-3".to_owned());
        let ctx_key = (7_u64, "ctx-shared".to_owned());

        let tok1 = CancellationToken::new();
        let (reg1, claim1) = registry.register(page1.clone(), ep1, ctx_key.clone(), tok1.clone());
        assert!(claim1.mark_behavior_attempted());
        assert!(is_active_allow_owner(&reg1));
        assert!(!tok1.is_cancelled());

        // Sibling page lend in the same context must NOT cancel page1's watcher,
        // and only advances context ownership once `mark_behavior_attempted` runs.
        let tok2 = CancellationToken::new();
        let (reg2, claim2) =
            registry.register(page2.clone(), ep2.clone(), ctx_key.clone(), tok2.clone());
        assert!(
            !tok1.is_cancelled(),
            "lending sibling page2 must not cancel page1's grace watcher"
        );
        assert!(
            is_active_allow_owner(&reg1),
            "registering ep2 before mark_behavior_attempted must keep ep1 as owner"
        );
        assert!(claim2.mark_behavior_attempted());
        assert!(!is_active_allow_owner(&reg1));
        assert!(is_active_allow_owner(&reg2));

        // Re-lending the SAME page1 supersedes page1's prior grace watcher without
        // touching sibling page2.
        let tok3 = CancellationToken::new();
        let (reg3, claim3) = registry.register(page1.clone(), ep3.clone(), ctx_key, tok3.clone());
        assert!(
            tok1.is_cancelled(),
            "re-lending the same page1 must supersede its prior watcher"
        );
        assert!(!tok2.is_cancelled());
        assert!(!tok3.is_cancelled());
        assert!(claim3.mark_behavior_attempted());
        assert!(!is_active_allow_owner(&reg2));
        assert!(is_active_allow_owner(&reg3));

        // Dropping reg1 must not remove ep3 (newer lend of page1) or ep2 (sibling page2).
        drop(reg1);
        {
            let guard = registry.inner.lock();
            assert_eq!(
                guard.page_watchers.get(&page1).map(|(id, _)| id),
                Some(&ep3)
            );
            assert_eq!(
                guard.page_watchers.get(&page2).map(|(id, _)| id),
                Some(&ep2)
            );
            assert_eq!(guard.context_behaviors.len(), 1);
        }

        // Dropping the remaining registrations prunes both maps completely (zero leak).
        drop(reg2);
        drop(reg3);
        assert_eq!(registry_counts(&registry), (0, 0));
    }

    #[test]
    fn failed_lend_before_mark_behavior_attempted_preserves_prior_owner() {
        let registry = DownloadBehaviorRegistry::default();
        let ctx_key = (42_u64, "ctx-shared".to_owned());
        let p1 = PageId("page-1".to_owned());
        let p2 = PageId("page-2".to_owned());

        let (lease1, claim1) = registry.register(
            p1,
            CdpEndpointId("page-1.lend-1".to_owned()),
            ctx_key.clone(),
            CancellationToken::new(),
        );
        assert!(claim1.mark_behavior_attempted());
        assert!(is_active_allow_owner(&lease1));

        // ep2 registers then drops without calling mark_behavior_attempted().
        let (lease2, claim2) = registry.register(
            p2,
            CdpEndpointId("page-2.lend-2".to_owned()),
            ctx_key,
            CancellationToken::new(),
        );
        assert!(!is_active_allow_owner(&lease2));
        assert!(is_active_allow_owner(&lease1));
        drop(lease2);
        // Late claim after lease drop must fail closed without resurrecting entry.
        assert!(!claim2.mark_behavior_attempted());

        // ep1 still owns generation 1 and restores cleanly.
        assert_eq!(lease1.begin_allow_restore(false), Some((1, false)));
        assert_eq!(
            lease1.finish_allow_restore(1, false, false),
            FollowUpRestore::None
        );
        drop(lease1);
        assert_eq!(registry_counts(&registry), (0, 0));
    }

    #[test]
    fn sibling_close_keeps_events_enabled_until_last_in_flight_watcher_settles() {
        let registry = DownloadBehaviorRegistry::default();
        let ctx_key = (7_u64, "ctx-shared".to_owned());
        let p1 = PageId("page-1".to_owned());
        let p2 = PageId("page-2".to_owned());

        // ep1 starts, enters in-flight D1, and closes keeping eventsEnabled=true.
        let (lease1, claim1) = registry.register(
            p1,
            CdpEndpointId("page-1.lend-1".to_owned()),
            ctx_key.clone(),
            CancellationToken::new(),
        );
        assert!(claim1.mark_behavior_attempted());
        lease1.set_in_flight(true);
        assert_eq!(lease1.begin_allow_restore(false), Some((1, true)));
        assert_eq!(
            lease1.finish_allow_restore(1, true, false),
            FollowUpRestore::None
        );

        // ep2 lends, then closes quickly with zero downloads while D1 is still in flight.
        let (lease2, claim2) = registry.register(
            p2.clone(),
            CdpEndpointId("page-2.lend-2".to_owned()),
            ctx_key.clone(),
            CancellationToken::new(),
        );
        assert!(claim2.mark_behavior_attempted());
        assert_eq!(lease2.begin_allow_restore(false), Some((2, true)));
        assert_eq!(
            lease2.finish_allow_restore(2, true, false),
            FollowUpRestore::None
        );
        drop(lease2);

        // Once D1 settles on ep1 (even after ep2 exited with gen 2), ep1 claims
        // the final (default, eventsEnabled: false) restore.
        lease1.set_in_flight(false);
        assert!(lease1.take_disable_events_after_in_flight(false));
        assert!(!lease1.take_disable_events_after_in_flight(false));

        // Concurrent race: if ep1 settles while ep3's restore(true) is in flight,
        // ep1 does not send early and ep3 gets FollowUpRestore::DisableEvents.
        lease1.set_in_flight(true);
        let (lease3, claim3) = registry.register(
            p2,
            CdpEndpointId("page-2.lend-3".to_owned()),
            ctx_key,
            CancellationToken::new(),
        );
        assert!(claim3.mark_behavior_attempted());
        assert_eq!(lease3.begin_allow_restore(false), Some((3, true)));
        lease1.set_in_flight(false);
        assert!(
            !lease1.take_disable_events_after_in_flight(false),
            "ep1 must not race ahead while ep3's allow restore is in flight"
        );
        assert_eq!(
            lease3.finish_allow_restore(3, true, false),
            FollowUpRestore::DisableEvents
        );

        drop(lease3);
        drop(lease1);
        assert_eq!(registry_counts(&registry), (0, 0));
    }
}
