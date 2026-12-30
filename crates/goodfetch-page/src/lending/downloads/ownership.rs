//! Frame, target, and CDP session ownership tracking for a Lent page's
//! Run-owned downloads (ADR 0089; #806).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::page::SessionId;
use tokio_util::sync::CancellationToken;

use crate::cdp::driver::PageDriver;
use crate::cdp::{LentTargetInfo, TargetSession};
use crate::sessions::Sessions;
use crate::sync::Mutex;

/// Upper bound for bounded, unleased `Page.getFrameTree` / `Target.getTargets`
/// ownership probes so a stalled renderer never hangs download routing or
/// shutdown.
const FRAME_TREE_LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);

/// Cap on unresolved live `Target.*` parent links retained per lend watcher so
/// a long-lived Run cannot grow memory unboundedly.
const MAX_PENDING_TARGETS: usize = 512;

/// Bounded FIFO ring retaining parent links for recently-destroyed unresolved
/// targets (e.g. auto-closing download popups from an undiscovered iframe)
/// while evicting destroyed entries from `pending_targets` immediately so heavy
/// target churn can never saturate `MAX_PENDING_TARGETS`.
const MAX_DESTROYED_PENDING_TARGETS: usize = 64;

/// Maximum ancestor chain depth walked through `pending_targets`.
const MAX_ANCESTOR_DEPTH: usize = 16;

/// Upper bound on fixed-point frame-tree probe rounds for nested
/// iframe/OOPIF/popup chains.
const MAX_OWNERSHIP_PROBE_ROUNDS: usize = 8;

struct PendingTarget {
    parents: Vec<String>,
    session_id: Option<String>,
}

struct FrameOwnership {
    ctx_id: String,
    owned_frames: BTreeSet<String>,
    owned_sessions: BTreeSet<String>,
    foreign_targets: BTreeSet<String>,
    pending_targets: BTreeMap<String, PendingTarget>,
    destroyed_pending: VecDeque<(String, Vec<String>)>,
}

enum FastFrameLookup {
    Owned,
    Foreign,
    Probe { candidates: BTreeSet<String> },
}

impl FrameOwnership {
    fn new(ctx_id: String, initial_frames: BTreeSet<String>) -> Self {
        Self {
            ctx_id,
            owned_frames: initial_frames,
            owned_sessions: BTreeSet::new(),
            foreign_targets: BTreeSet::new(),
            pending_targets: BTreeMap::new(),
            destroyed_pending: VecDeque::new(),
        }
    }

    fn remove_destroyed_pending(&mut self, target_id: &str) {
        self.destroyed_pending.retain(|(id, _)| id != target_id);
    }

    fn remember_destroyed_pending(&mut self, target_id: String, parents: Vec<String>) {
        self.remove_destroyed_pending(&target_id);
        if self.destroyed_pending.len() >= MAX_DESTROYED_PENDING_TARGETS {
            self.destroyed_pending.pop_front();
        }
        self.destroyed_pending.push_back((target_id, parents));
    }

    fn pending_parents(&self, id: &str) -> Option<&[String]> {
        if let Some(pending) = self.pending_targets.get(id) {
            return Some(&pending.parents);
        }
        self.destroyed_pending
            .iter()
            .find(|(tid, _)| tid == id)
            .map(|(_, parents)| parents.as_slice())
    }

    fn add_frame(&mut self, frame_id: &str) {
        if frame_id.is_empty() {
            return;
        }
        if self.owned_frames.insert(frame_id.to_owned()) {
            self.foreign_targets.remove(frame_id);
            self.remove_destroyed_pending(frame_id);
            if let Some(pending) = self.pending_targets.remove(frame_id)
                && let Some(sid) = pending.session_id
            {
                self.owned_sessions.insert(sid);
            }
            self.promote_pending();
        }
    }

    fn add_frames(&mut self, frame_ids: &[String]) {
        let mut added_any = false;
        for frame_id in frame_ids {
            if frame_id.is_empty() {
                continue;
            }
            if self.owned_frames.insert(frame_id.clone()) {
                added_any = true;
                self.foreign_targets.remove(frame_id);
                self.remove_destroyed_pending(frame_id);
                if let Some(pending) = self.pending_targets.remove(frame_id)
                    && let Some(sid) = pending.session_id
                {
                    self.owned_sessions.insert(sid);
                }
            }
        }
        if added_any {
            self.promote_pending();
        }
    }

    fn add_session(&mut self, session_id: &str) {
        if !session_id.is_empty() {
            self.owned_sessions.insert(session_id.to_owned());
        }
    }

    fn remove_session(&mut self, session_id: &str) {
        self.owned_sessions.remove(session_id);
        for pending in self.pending_targets.values_mut() {
            if pending.session_id.as_deref() == Some(session_id) {
                pending.session_id = None;
            }
        }
    }

    fn record_target_event(&mut self, info: &LentTargetInfo, session_id: Option<&str>) {
        if !self.ctx_id.is_empty()
            && info
                .browser_context_id
                .as_deref()
                .is_some_and(|ctx| ctx != self.ctx_id)
        {
            self.foreign_targets.insert(info.target_id.clone());
            self.pending_targets.remove(&info.target_id);
            self.remove_destroyed_pending(&info.target_id);
            return;
        }
        let parents = collect_parent_links(info);
        if self.owned_frames.contains(&info.target_id)
            || parents
                .iter()
                .any(|parent| self.owned_frames.contains(parent))
        {
            self.owned_frames.insert(info.target_id.clone());
            self.foreign_targets.remove(&info.target_id);
            self.remove_destroyed_pending(&info.target_id);
            if let Some(sid) = session_id
                && !sid.is_empty()
            {
                self.owned_sessions.insert(sid.to_owned());
            }
            if let Some(prev) = self.pending_targets.remove(&info.target_id)
                && let Some(sid) = prev.session_id
            {
                self.owned_sessions.insert(sid);
            }
            self.promote_pending();
            return;
        }
        if parents.is_empty() || self.foreign_targets.contains(&info.target_id) {
            return;
        }
        self.remove_destroyed_pending(&info.target_id);
        if let Some(existing) = self.pending_targets.get_mut(&info.target_id) {
            for parent in parents {
                if !existing.parents.contains(&parent) {
                    existing.parents.push(parent);
                }
            }
            if let Some(sid) = session_id
                && !sid.is_empty()
            {
                existing.session_id = Some(sid.to_owned());
            }
        } else if self.pending_targets.len() < MAX_PENDING_TARGETS {
            self.pending_targets.insert(
                info.target_id.clone(),
                PendingTarget {
                    parents,
                    session_id: session_id.filter(|sid| !sid.is_empty()).map(str::to_owned),
                },
            );
        }
    }

    fn record_target_destroyed(&mut self, target_id: &str) {
        self.foreign_targets.remove(target_id);
        // Evict destroyed entries from `pending_targets` so heavy target churn
        // cannot saturate `MAX_PENDING_TARGETS`, while retaining a bounded FIFO
        // ring of recently destroyed parent links for auto-closing download
        // popups (`window.open('/export.csv')`).
        if let Some(pending) = self.pending_targets.remove(target_id) {
            self.remember_destroyed_pending(target_id.to_owned(), pending.parents);
        }
    }

    fn promote_pending(&mut self) {
        loop {
            let ready_live: Vec<String> = self
                .pending_targets
                .iter()
                .filter(|(_, pending)| {
                    pending
                        .parents
                        .iter()
                        .any(|parent| self.owned_frames.contains(parent))
                })
                .map(|(tid, _)| tid.clone())
                .collect();
            let ready_destroyed: Vec<String> = self
                .destroyed_pending
                .iter()
                .filter(|(_, parents)| {
                    parents
                        .iter()
                        .any(|parent| self.owned_frames.contains(parent))
                })
                .map(|(tid, _)| tid.clone())
                .collect();
            if ready_live.is_empty() && ready_destroyed.is_empty() {
                break;
            }
            for tid in ready_live {
                self.owned_frames.insert(tid.clone());
                self.foreign_targets.remove(&tid);
                if let Some(pending) = self.pending_targets.remove(&tid)
                    && let Some(sid) = pending.session_id
                {
                    self.owned_sessions.insert(sid);
                }
            }
            for tid in ready_destroyed {
                self.owned_frames.insert(tid.clone());
                self.foreign_targets.remove(&tid);
                self.remove_destroyed_pending(&tid);
            }
        }
    }

    fn classify_and_snapshot(&mut self, frame_id: &str) -> FastFrameLookup {
        if self.owned_frames.contains(frame_id) {
            return FastFrameLookup::Owned;
        }
        if self.foreign_targets.contains(frame_id) {
            return FastFrameLookup::Foreign;
        }

        let mut candidates = BTreeSet::new();
        candidates.insert(frame_id.to_owned());
        let mut frontier = vec![frame_id.to_owned()];
        let mut hit_owned = false;
        'walk: for _ in 0..MAX_ANCESTOR_DEPTH {
            if frontier.is_empty() {
                break;
            }
            let mut next_frontier = Vec::new();
            for id in frontier {
                let Some(parents) = self.pending_parents(&id) else {
                    continue;
                };
                for parent in parents {
                    if self.foreign_targets.contains(parent) {
                        return FastFrameLookup::Foreign;
                    }
                    if self.owned_frames.contains(parent) {
                        hit_owned = true;
                        break 'walk;
                    }
                    if candidates.insert(parent.clone()) {
                        next_frontier.push(parent.clone());
                    }
                }
            }
            frontier = next_frontier;
        }
        if hit_owned {
            self.promote_pending();
            if self.owned_frames.contains(frame_id) {
                return FastFrameLookup::Owned;
            }
        }

        FastFrameLookup::Probe { candidates }
    }

    fn apply_target_infos(
        &mut self,
        infos: &[LentTargetInfo],
        candidates: &BTreeSet<String>,
    ) -> (bool, BTreeSet<String>) {
        let same_ctx: Vec<&LentTargetInfo> = infos
            .iter()
            .filter(|info| {
                self.ctx_id.is_empty()
                    || info
                        .browser_context_id
                        .as_deref()
                        .is_none_or(|ctx| ctx == self.ctx_id)
            })
            .collect();
        let mut newly_owned = BTreeSet::new();
        loop {
            let mut changed = false;
            for info in &same_ctx {
                if self.owned_frames.contains(&info.target_id) {
                    continue;
                }
                let linked = [
                    info.opener_id.as_deref(),
                    info.opener_frame_id.as_deref(),
                    info.parent_frame_id.as_deref(),
                    info.parent_id.as_deref(),
                ]
                .into_iter()
                .flatten()
                .any(|parent| !parent.is_empty() && self.owned_frames.contains(parent));
                if linked {
                    self.owned_frames.insert(info.target_id.clone());
                    self.foreign_targets.remove(&info.target_id);
                    self.remove_destroyed_pending(&info.target_id);
                    if let Some(pending) = self.pending_targets.remove(&info.target_id)
                        && let Some(sid) = pending.session_id
                    {
                        self.owned_sessions.insert(sid);
                    }
                    newly_owned.insert(info.target_id.clone());
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        if !newly_owned.is_empty() {
            self.promote_pending();
        }
        let matched = candidates
            .iter()
            .any(|candidate| self.owned_frames.contains(candidate));
        (matched, newly_owned)
    }
}

fn collect_parent_links(info: &LentTargetInfo) -> Vec<String> {
    let mut parents = Vec::new();
    for link in [
        info.opener_id.as_deref(),
        info.opener_frame_id.as_deref(),
        info.parent_frame_id.as_deref(),
        info.parent_id.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if !link.is_empty() && !parents.iter().any(|existing| existing == link) {
            parents.push(link.to_owned());
        }
    }
    parents
}

/// Shared frame/target ownership resolver used identically by both
/// `DownloadWatcher` and `lending.rs::forward_browser_download_event`.
#[derive(Clone)]
pub(super) struct FrameResolver {
    ownership: Arc<Mutex<FrameOwnership>>,
    sessions: Sessions,
    session_id: SessionId,
}

impl FrameResolver {
    pub(super) fn new(
        ctx_id: String,
        initial_frames: BTreeSet<String>,
        sessions: Sessions,
        session_id: SessionId,
    ) -> Self {
        Self {
            ownership: Arc::new(Mutex::new(FrameOwnership::new(ctx_id, initial_frames))),
            sessions,
            session_id,
        }
    }

    pub(super) fn add_frame(&self, frame_id: &str) {
        self.ownership.lock().add_frame(frame_id);
    }

    pub(super) fn add_session(&self, session_id: &str) {
        self.ownership.lock().add_session(session_id);
    }

    pub(super) fn remove_session(&self, session_id: &str) {
        self.ownership.lock().remove_session(session_id);
    }

    pub(super) fn owns_frame(&self, frame_id: &str) -> bool {
        self.ownership.lock().owned_frames.contains(frame_id)
    }

    pub(super) fn record_target_event(&self, info: &LentTargetInfo, session_id: Option<&str>) {
        self.ownership.lock().record_target_event(info, session_id);
    }

    pub(super) fn record_target_destroyed(&self, target_id: &str) {
        self.ownership.lock().record_target_destroyed(target_id);
    }

    pub(super) async fn resolve_owned_frame(
        &self,
        driver: &PageDriver,
        frame_id: &str,
        cancel: &CancellationToken,
    ) -> bool {
        if frame_id.is_empty() {
            return false;
        }
        let candidates = match self.ownership.lock().classify_and_snapshot(frame_id) {
            FastFrameLookup::Owned => return true,
            FastFrameLookup::Foreign => return false,
            FastFrameLookup::Probe { candidates } => candidates,
        };

        let total_limit = FRAME_TREE_LOOKUP_TIMEOUT.min(driver.action_deadline().duration());
        let deadline = driver.run_clock().now() + total_limit;
        tokio::select! {
            biased;
            () = cancel.cancelled() => false,
            found = self.probe_frame_ownership(driver, &candidates, deadline) => found,
        }
    }

    fn collect_unprobed_sessions(
        &self,
        driver: &PageDriver,
        include_driver_roots: bool,
        probed_sessions: &mut BTreeSet<String>,
    ) -> Vec<TargetSession> {
        let mut to_probe = Vec::new();
        let mut push_unprobed = |sid: String| {
            if !sid.is_empty() && probed_sessions.insert(sid.clone()) {
                to_probe.push(TargetSession(sid));
            }
        };
        if include_driver_roots {
            push_unprobed(driver.main_document_key().0.0);
            for oopif in driver.worlds().oopifs() {
                push_unprobed(oopif.session);
            }
        }
        let (owned_targets, owned_sessions) = {
            let guard = self.ownership.lock();
            (guard.owned_frames.clone(), guard.owned_sessions.clone())
        };
        for sid in owned_sessions {
            push_unprobed(sid);
        }
        for session in self
            .sessions
            .owned_page_sessions_and_oopifs(&self.session_id, &owned_targets)
        {
            push_unprobed(session.0);
        }
        to_probe
    }

    fn has_unprobed_sessions(&self, probed_sessions: &BTreeSet<String>) -> bool {
        let (owned_targets, has_owned_session) = {
            let guard = self.ownership.lock();
            let has_owned = guard
                .owned_sessions
                .iter()
                .any(|sid| !sid.is_empty() && !probed_sessions.contains(sid));
            (guard.owned_frames.clone(), has_owned)
        };
        if has_owned_session {
            return true;
        }
        self.sessions
            .owned_page_sessions_and_oopifs(&self.session_id, &owned_targets)
            .into_iter()
            .any(|session| !session.0.is_empty() && !probed_sessions.contains(&session.0))
    }

    async fn probe_frame_ownership(
        &self,
        driver: &PageDriver,
        candidates: &BTreeSet<String>,
        deadline: tokio::time::Instant,
    ) -> bool {
        let clock = driver.run_clock();
        let mut probed_sessions: BTreeSet<String> = BTreeSet::new();
        let mut targets_queried = false;
        let mut cached_target_infos: Option<Vec<LentTargetInfo>> = None;

        for round in 0..MAX_OWNERSHIP_PROBE_ROUNDS {
            let remaining = deadline.saturating_duration_since(clock.now());
            if remaining.is_zero() {
                return false;
            }
            let to_probe = self.collect_unprobed_sessions(driver, round == 0, &mut probed_sessions);
            if !to_probe.is_empty() {
                let (hit, discovered) = driver
                    .probe_frame_trees(&to_probe, candidates, remaining)
                    .await;
                let matched = {
                    let mut guard = self.ownership.lock();
                    guard.add_frames(&discovered);
                    let info_hit = cached_target_infos
                        .as_deref()
                        .is_some_and(|infos| guard.apply_target_infos(infos, candidates).0);
                    hit || info_hit || candidates.iter().any(|c| guard.owned_frames.contains(c))
                };
                if matched {
                    return true;
                }
                if self.has_unprobed_sessions(&probed_sessions) {
                    continue;
                }
            }

            if targets_queried {
                return false;
            }
            targets_queried = true;

            let remaining = deadline.saturating_duration_since(clock.now());
            if remaining.is_zero() {
                return false;
            }
            let Some(infos) = driver.target_infos_within(remaining).await else {
                return false;
            };
            let (matched, newly_owned) =
                self.ownership.lock().apply_target_infos(&infos, candidates);
            if matched {
                return true;
            }
            cached_target_infos = Some(infos);
            if newly_owned.is_empty() && !self.has_unprobed_sessions(&probed_sessions) {
                return false;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target_info(
        target_id: &str,
        parent_frame_id: Option<&str>,
        opener_frame_id: Option<&str>,
    ) -> LentTargetInfo {
        LentTargetInfo {
            target_id: target_id.to_owned(),
            browser_context_id: Some("ctx-1".to_owned()),
            opener_id: None,
            opener_frame_id: opener_frame_id.map(str::to_owned),
            parent_frame_id: parent_frame_id.map(str::to_owned),
            parent_id: None,
        }
    }

    #[test]
    fn record_target_destroyed_evicts_pending_targets_without_saturating_and_retains_recent_auto_closed_popup()
     {
        let mut ownership =
            FrameOwnership::new("ctx-1".to_owned(), BTreeSet::from(["MAIN".to_owned()]));

        // Churn past MAX_PENDING_TARGETS (512) unrelated create+destroy pairs.
        for idx in 0..(MAX_PENDING_TARGETS + 100) {
            let tid = format!("churn-target-{idx}");
            ownership.record_target_event(
                &target_info(&tid, Some("UNKNOWN-FRAME"), None),
                Some(&format!("churn-sid-{idx}")),
            );
            ownership.record_target_destroyed(&tid);
        }
        assert!(
            ownership.pending_targets.is_empty(),
            "destroyed targets must be evicted from pending_targets"
        );
        assert!(
            ownership.destroyed_pending.len() <= MAX_DESTROYED_PENDING_TARGETS,
            "destroyed_pending ring must stay bounded"
        );

        // After heavy churn, a new live pending OOPIF and an auto-closed popup
        // from an undiscovered same-origin iframe must both be tracked and promoted.
        ownership.record_target_event(
            &target_info("LIVE-OOPIF", Some("SAME-ORIGIN-F1"), None),
            Some("LIVE-OOPIF-SID"),
        );
        ownership.record_target_event(
            &target_info("AUTO-CLOSED-POPUP", None, Some("SAME-ORIGIN-F1")),
            None,
        );
        ownership.record_target_destroyed("AUTO-CLOSED-POPUP");
        assert_eq!(ownership.pending_targets.len(), 1);

        // Walking AUTO-CLOSED-POPUP before F1 is discovered yields F1 as a probe candidate.
        match ownership.classify_and_snapshot("AUTO-CLOSED-POPUP") {
            FastFrameLookup::Probe { candidates } => {
                assert!(candidates.contains("SAME-ORIGIN-F1"));
            }
            other => panic!(
                "expected Probe with SAME-ORIGIN-F1 candidate, got {}",
                match other {
                    FastFrameLookup::Owned => "Owned",
                    FastFrameLookup::Foreign => "Foreign",
                    FastFrameLookup::Probe { .. } => "Probe",
                }
            ),
        }

        // Discovering SAME-ORIGIN-F1 promotes both LIVE-OOPIF (with session)
        // and AUTO-CLOSED-POPUP.
        ownership.add_frame("SAME-ORIGIN-F1");
        assert!(ownership.owned_frames.contains("LIVE-OOPIF"));
        assert!(ownership.owned_sessions.contains("LIVE-OOPIF-SID"));
        assert!(ownership.owned_frames.contains("AUTO-CLOSED-POPUP"));
        assert!(ownership.pending_targets.is_empty());
    }
}
