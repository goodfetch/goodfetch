//! Cross-host learned blocking-off domain synchronization (ADR 0047; issue 753).
//!
//! When a Run opens multiple Sessions on separate Browser host processes, a
//! domain learned off by one Session must apply to all other Sessions of that
//! Run. On a local engine (no Browser host mirror and no seeded domains), every
//! check short-circuits on a single atomic load with zero lock or allocation.
#![expect(
    clippy::disallowed_types,
    reason = "AtomicBool fast-path avoids locking on every non-Browser-host navigation (ADR 0060)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use goodfetch_protocol::run::RunId;
use tokio::sync::mpsc;

use crate::sync::Mutex;
use crate::wire;

/// JSON-RPC notification method syncing learned blocking-off domains between
/// the driving engine and its Browser hosts (ADR 0047; issue 753).
pub const BLOCKING_OFF_LEARNED_NOTIFICATION: &str = "$/blocking_off_learned";

/// Per-Run learned blocking-off domain table with optional Browser-host mirror.
#[derive(Clone, Debug, Default)]
pub struct BlockingOffSync {
    inner: Arc<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    has_domains: AtomicBool,
    domains: Mutex<BTreeMap<RunId, BTreeSet<String>>>,
    mirror: Mutex<Option<mpsc::Sender<wire::Line>>>,
}

impl BlockingOffSync {
    /// Attaches a Browser host outgoing connection so newly learned domains are
    /// reported back to the driving engine.
    pub(crate) fn attach_mirror(&self, outgoing: mpsc::Sender<wire::Line>) {
        *self.inner.mirror.lock() = Some(outgoing);
    }

    /// Detaches the Browser host outgoing mirror when its connection ends.
    pub(crate) fn detach_mirror(&self) {
        *self.inner.mirror.lock() = None;
    }

    /// Seeds domains learned by sibling Sessions of `run_id` without echoing a
    /// notification back.
    pub(crate) fn seed(&self, run_id: &RunId, domains: impl IntoIterator<Item = String>) {
        let mut map = self.inner.domains.lock();
        let set = map.entry(run_id.clone()).or_default();
        let before = set.len();
        set.extend(domains);
        if set.len() > before || !set.is_empty() {
            self.inner.has_domains.store(true, Ordering::Release);
        }
    }

    /// Records `domain` as learned off for `run_id` and mirrors it to the
    /// driving engine when running inside a Browser host.
    pub fn record_learned(&self, run_id: &RunId, domain: &str) {
        let inserted = {
            let mut map = self.inner.domains.lock();
            let inserted = map
                .entry(run_id.clone())
                .or_default()
                .insert(domain.to_owned());
            if inserted {
                self.inner.has_domains.store(true, Ordering::Release);
            }
            inserted
        };
        if inserted && let Some(sender) = self.inner.mirror.lock().as_ref() {
            let payload = serde_json::json!({
                "run_id": run_id.as_str(),
                "domain": domain,
            });
            let bytes = wire::notification_line(BLOCKING_OFF_LEARNED_NOTIFICATION, &payload);
            let _ = sender.try_send(wire::Line::from(bytes));
        }
    }

    /// Whether any domain has been seeded or learned off for `run_id` via
    /// cross-host sync.
    #[must_use]
    pub fn any_learned(&self, run_id: &RunId) -> bool {
        if !self.inner.has_domains.load(Ordering::Acquire) {
            return false;
        }
        self.inner
            .domains
            .lock()
            .get(run_id)
            .is_some_and(|set| !set.is_empty())
    }

    /// Whether `domain` is learned off for `run_id` via cross-host sync.
    #[must_use]
    pub fn is_learned(&self, run_id: &RunId, domain: &str) -> bool {
        if !self.inner.has_domains.load(Ordering::Acquire) {
            return false;
        }
        self.inner
            .domains
            .lock()
            .get(run_id)
            .is_some_and(|set| set.contains(domain))
    }

    /// Drops seeded/learned domains for `run_id` once the Run finishes.
    pub(crate) fn clear_run(&self, run_id: &RunId) {
        if !self.inner.has_domains.load(Ordering::Acquire) {
            return;
        }
        let mut map = self.inner.domains.lock();
        map.remove(run_id);
        if map.is_empty() {
            self.inner.has_domains.store(false, Ordering::Release);
        }
    }
}
