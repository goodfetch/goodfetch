//! The popups a browser's pages open (ADR 0085; pitfall B15): per-context
//! handler registration, own-attach tracking, and attach classification so
//! every new page target is either handed to its Session before its first
//! request leaves, left alone when the engine attached it itself, or let run
//! and detached when no Session owns it (ADR 0056, ADR 0089).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::sync::{Mutex, MutexGuard};

use goodfetch_cdp::SessionId as TargetSession;
use goodfetch_cdp::generated::{browser, target};

use crate::cdp::TargetId;

/// The target type of a page.
pub(super) const PAGE: &str = "page";

/// How a newly attached page target should be handled by the browser driver.
pub(super) enum AttachDisposition<H> {
    /// Attached by the engine itself (not waiting for debugger): keep the
    /// session untouched.
    OwnTarget,
    /// Not owned by any followed Session: let it run and detach.
    LetGo,
    /// A popup opened by a page in a followed browser context.
    Popup {
        opener: TargetId,
        handler: H,
        context: browser::BrowserContextID,
    },
    /// A tab created by an attached library on a Lent page (`Target.createTarget`
    /// without an opener while lent, ADR 0089).
    LentTab {
        opener: TargetId,
        handler: H,
        context: browser::BrowserContextID,
    },
}

/// Each browser context's handler of its popups, and the page targets the
/// engine attaches to itself.
pub(super) struct Popups<H> {
    contexts: Mutex<BTreeMap<browser::BrowserContextID, H>>,
    own: Mutex<Own>,
    /// Active Lent page per browser context: tabs created via
    /// `Target.createTarget` (with `opener_id == None`) while lent are taken
    /// into the Session's interception before running (ADR 0089).
    lent: Arc<Mutex<BTreeMap<browser::BrowserContextID, TargetId>>>,
    /// Per-context count of in-flight engine-initiated `Target.createTarget`
    /// calls so engine `new_page` calls are never misclassified as lent tabs.
    engine_creating: Arc<Mutex<BTreeMap<browser::BrowserContextID, usize>>>,
}

impl<H> Default for Popups<H> {
    fn default() -> Self {
        Self {
            contexts: Mutex::new(BTreeMap::new()),
            own: Mutex::new(Own::default()),
            lent: Arc::new(Mutex::new(BTreeMap::new())),
            engine_creating: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }
}

/// Drops an active Lent context registration when the lend ends.
pub(crate) struct LentTargetsGuard {
    lent: Arc<Mutex<BTreeMap<browser::BrowserContextID, TargetId>>>,
    context: browser::BrowserContextID,
}

impl Drop for LentTargetsGuard {
    fn drop(&mut self) {
        lock(&self.lent).remove(&self.context);
    }
}

/// Guards an engine-initiated `Target.createTarget` so popup attachment knows
/// the engine itself will attach and prepare the new page.
pub(super) struct EngineCreatingGuard {
    engine_creating: Arc<Mutex<BTreeMap<browser::BrowserContextID, usize>>>,
    context: browser::BrowserContextID,
}

impl Drop for EngineCreatingGuard {
    fn drop(&mut self) {
        let mut map = lock(&self.engine_creating);
        if let Some(count) = map.get_mut(&self.context) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                map.remove(&self.context);
            }
        }
    }
}

/// The page targets the engine is attaching to itself, and the sessions it
/// attached so, which the browser also reports as attached: the engine
/// drives such a page through that session, so none is let go of.
#[derive(Default)]
struct Own {
    /// By target, how many attaches are on their way.
    attaching: BTreeMap<target::TargetID, usize>,
    sessions: BTreeSet<String>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock()
}

impl<H> Popups<H> {
    /// Registers `handler` for `context`, once for the context: a later
    /// handler for the same context changes nothing.
    pub(super) fn follow(&self, context: &browser::BrowserContextID, handler: H) {
        lock(&self.contexts)
            .entry(context.clone())
            .or_insert(handler);
    }

    /// Begins tracking an engine-initiated attach to `target_id`.
    pub(super) fn begin_attaching(&self, target_id: &target::TargetID) -> OwnAttachingGuard<'_> {
        OwnAttachingGuard::begin(&self.own, target_id)
    }

    /// Whether the engine attached `session` to `target` itself, or is
    /// attaching to `target`.
    fn owns(&self, target: &target::TargetID, session: &TargetSession) -> bool {
        let own = lock(&self.own);
        own.attaching.contains_key(target) || own.sessions.contains(&session.0)
    }

    /// Forgets `session`, which the browser detached.
    pub(super) fn forget(&self, session: &TargetSession) {
        lock(&self.own).sessions.remove(&session.0);
    }

    /// As [`Self::forget`], for `Drop` clean-up that must not double-panic
    /// while unwinding.
    pub(super) fn forget_on_drop(&self, session: &TargetSession) {
        if let Some(mut own) = self.own.lock_on_drop() {
            own.sessions.remove(&session.0);
        }
    }

    /// How many in-flight own attaches are tracked across all targets.
    #[cfg(test)]
    pub(super) fn attaching_count(&self) -> usize {
        lock(&self.own).attaching.values().sum()
    }

    pub(super) fn begin_engine_creating(
        &self,
        context: &browser::BrowserContextID,
    ) -> EngineCreatingGuard {
        *lock(&self.engine_creating)
            .entry(context.clone())
            .or_default() += 1;
        EngineCreatingGuard {
            engine_creating: Arc::clone(&self.engine_creating),
            context: context.clone(),
        }
    }

    pub(super) fn begin_lent(
        &self,
        context: &browser::BrowserContextID,
        opener: TargetId,
    ) -> LentTargetsGuard {
        lock(&self.lent).insert(context.clone(), opener);
        LentTargetsGuard {
            lent: Arc::clone(&self.lent),
            context: context.clone(),
        }
    }

    fn lent_opener(&self, context: &browser::BrowserContextID) -> Option<TargetId> {
        let engine_creating = lock(&self.engine_creating)
            .get(context)
            .copied()
            .unwrap_or(0)
            > 0;
        (!engine_creating)
            .then(|| lock(&self.lent).get(context).cloned())
            .flatten()
    }
}

impl<H: Clone> Popups<H> {
    /// The registered popup handler for `context`, if any.
    fn handler_of(&self, context: Option<&browser::BrowserContextID>) -> Option<H> {
        lock(&self.contexts).get(context?).cloned()
    }

    /// Classifies a newly attached page target according to whether the engine
    /// attached it, whether a followed Session owns its opener, or whether it
    /// is a Lent-page-created tab.
    pub(super) fn classify_attach(
        &self,
        info: &target::TargetInfo,
        session: &TargetSession,
        waiting: bool,
    ) -> AttachDisposition<H> {
        if !waiting && self.owns(&info.target_id, session) {
            return AttachDisposition::OwnTarget;
        }
        let handler = self.handler_of(info.browser_context_id.as_ref());
        match (
            info.opener_id.as_ref(),
            handler,
            info.browser_context_id.as_ref(),
        ) {
            (Some(opener), Some(handler), Some(context)) => AttachDisposition::Popup {
                opener: TargetId(opener.clone()),
                handler,
                context: context.clone(),
            },
            (None, Some(handler), Some(context)) => {
                let Some(opener) = self.lent_opener(context) else {
                    return AttachDisposition::LetGo;
                };
                AttachDisposition::LentTab {
                    opener,
                    handler,
                    context: context.clone(),
                }
            }
            _ => AttachDisposition::LetGo,
        }
    }
}

/// Decrements `own.attaching` for `target_id` if an attach is dropped before
/// completing, so cancelled attaches never leak entries.
pub(super) struct OwnAttachingGuard<'a> {
    own: &'a Mutex<Own>,
    target_id: Option<target::TargetID>,
}

impl<'a> OwnAttachingGuard<'a> {
    fn begin(own: &'a Mutex<Own>, target_id: &target::TargetID) -> Self {
        *lock(own).attaching.entry(target_id.clone()).or_default() += 1;
        Self {
            own,
            target_id: Some(target_id.clone()),
        }
    }

    pub(super) fn finish(mut self, session_id: Option<&str>) {
        let Some(target_id) = self.target_id.take() else {
            return;
        };
        let mut own = lock(self.own);
        if let Some(session_id) = session_id {
            own.sessions.insert(session_id.to_owned());
        }
        decrement_attaching(&mut own, &target_id);
    }
}

impl Drop for OwnAttachingGuard<'_> {
    fn drop(&mut self) {
        let Some(target_id) = self.target_id.take() else {
            return;
        };
        if let Some(mut own) = self.own.lock_on_drop() {
            decrement_attaching(&mut own, &target_id);
        }
    }
}

fn decrement_attaching(own: &mut Own, target_id: &target::TargetID) {
    if let Some(count) = own.attaching.get_mut(target_id) {
        *count = count.saturating_sub(1);
        if *count == 0 {
            own.attaching.remove(target_id);
        }
    }
}
