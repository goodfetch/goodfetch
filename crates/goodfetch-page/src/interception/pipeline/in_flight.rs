//! Unified synchronous in-flight state for one [`PageContext`] (ADR 0146,
//! ADR 0148, spec #5114).
//!
//! Replaces the thirteen independent synchronous locks previously held on
//! `PageContext` with a single `StateOwner`-guarded [`Mutex`] holding four
//! cohesive groups:
//!
//! - per-paused-request tracking (`fetching`, `storing`, `carried`, `sent_at`);
//! - per-network-request tracking (`recorded_responses`, `carried_redirects`,
//!   `secret_headers`, `navigation_guards`, `in_flight_requests`);
//! - active main-frame hop state (`document`, `permit`, `proxy_permit`);
//! - bounded authentication challenge history (`authenticated`).
//!
//! Load completion (`on_loaded`), request failure (`loading_failed`), and
//! target close (`clear_on_close`) run as single atomic lock transitions and
//! return every handle whose drop or release touches external state (`Permit`,
//! `ProxyPermit`, `NavigationGuard`, upgraded `Arc<PageState>`, `Fetching`,
//! `Storing`) so callers release or drop them strictly outside the lock.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Weak};

use goodfetch_engine::sync::StateOwner;
use tokio::sync::oneshot;

use super::cached;
use crate::cdp::driver::NavigationGuard;
use crate::cdp::{NetworkId, PausedId, PausedRequest};
use crate::interception::{PageState, lock};
use crate::page_value::Permit;
use crate::proxy::ProxyPermit;
use crate::sync::Mutex;

/// Maximum number of non-`Fetch` in-flight requests tracked per page
/// (STYLE.md: every buffer is bounded).
const IN_FLIGHT_LIMIT: usize = 512;

/// Maximum number of carried Service Worker redirect trackers retained on one
/// worker pipeline (STYLE.md: every buffer is bounded).
const CARRIED_REDIRECT_LIMIT: usize = 64;

/// Maximum number of in-flight main-frame navigation guards retained per page
/// (STYLE.md: every buffer is bounded).
const NAVIGATION_GUARD_LIMIT: usize = 64;

/// Maximum number of gated navigation send timestamps retained in flight
/// (STYLE.md: every buffer is bounded).
const SENT_AT_LIMIT: usize = 64;

/// Maximum number of route-override secret-header domain bindings retained
/// per page (STYLE.md: every buffer is bounded).
const SECRET_HEADERS_LIMIT: usize = 64;

/// Maximum number of recorded-response sequence entries retained per page for
/// late `LoadingFailed` disconnect truncation (STYLE.md: every buffer is
/// bounded).
const RECORDED_RESPONSES_LIMIT: usize = 256;

/// Maximum number of `(request, scope)` authentication entries retained per
/// page (STYLE.md: every buffer is bounded).
const AUTHENTICATED_LIMIT: usize = 1024;

/// `(header_name, bound_domains)` pairs tracked per `NetworkId` for redirect
/// stripping (ADR 0092, ticket #733).
pub(super) type SecretHeaderDomains = Vec<(String, Vec<String>)>;

/// A request a `fetch` sent on: its network ID, and where its paused
/// response goes.
pub(super) struct Fetching {
    pub(super) network_id: Option<NetworkId>,
    pub(super) response: oneshot::Sender<PausedRequest>,
}

/// Request metadata held while a non-`Fetch` clean relayed page's request is
/// in flight so 3xx `Location` redirects to non-HTTP schemes are refused.
#[derive(Clone)]
pub(super) struct InFlightRequest {
    pub(super) url: String,
    pub(super) method: String,
    pub(super) main_document: bool,
}

/// Which side issued an HTTP authentication challenge for a paused request:
/// the Session's proxy/egress relay (`407`) and the origin site (`401`) share
/// the same CDP `requestId` on one navigation, so each is answered once
/// independently (ADRs 0053 and 0092).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum AuthScope {
    Proxy,
    Server,
}

/// Handles released by [`InFlightState::on_loaded`] to drop strictly outside
/// the lock.
#[must_use = "drop outside the in-flight lock"]
pub(super) struct LoadedDrop {
    _permit: Option<Permit>,
    _proxy_permit: Option<ProxyPermit>,
}

/// Handles released by [`InFlightState::clear_on_close`] so carried hops are
/// released and dropped strictly outside the lock.
#[must_use = "release carried hops and drop handles outside the in-flight lock"]
pub(super) struct ClearOnCloseOutcome {
    pub(super) carried: Vec<Arc<PageState>>,
    pub(super) released: ReleasedOnClose,
}

/// Owned handles detached during [`InFlightState::clear_on_close`] for drop
/// outside the lock.
pub(super) struct ReleasedOnClose {
    _permit: Option<Permit>,
    _proxy_permit: Option<ProxyPermit>,
    _navigation_guards: Vec<NavigationGuard>,
    _paused: BTreeMap<PausedId, PausedEntry>,
    _carried_redirects: BTreeMap<String, Weak<PageState>>,
}

/// Result of [`InFlightState::loading_failed`], returning the affected
/// metadata and all detached handles to handle or drop strictly outside the
/// lock.
#[must_use = "handle failure outcomes and drop handles outside the in-flight lock"]
pub(super) struct LoadingFailedOutcome {
    pub(super) recorded_sequence: Option<u64>,
    pub(super) proxy_permit: Option<ProxyPermit>,
    pub(super) document: Arc<str>,
    pub(super) document_reset_gen: u64,
    pub(super) released: ReleasedOnFailure,
}

/// Owned handles detached during [`InFlightState::loading_failed`] for drop
/// outside the lock.
pub(super) struct ReleasedOnFailure {
    _permit: Option<Permit>,
    _navigation_guards: Vec<NavigationGuard>,
    _fetching: Vec<Fetching>,
    _storing: Vec<cached::Storing>,
    _carried_redirect: Option<Weak<PageState>>,
}

/// Per-paused state atomically taken when a non-`fetch` response arrives.
pub(super) struct ResponseTaken {
    pub(super) carried: Option<Arc<PageState>>,
    pub(super) storing: Option<cached::Storing>,
    pub(super) sent_at: Option<tokio::time::Instant>,
}

/// Per-paused state atomically taken when `act_fetch` finishes waiting.
pub(super) struct FetchEndTaken {
    pub(super) carried: Option<Arc<PageState>>,
    pub(super) sent_at: Option<tokio::time::Instant>,
    pub(super) fetching: Option<Fetching>,
}

/// Handles detached when `Fetch.continueRequest` fails in `sent_on`.
#[must_use = "drop outside the in-flight lock"]
pub(super) struct AbortSendDrop {
    _navigation_guard: Option<NavigationGuard>,
    _permit: Option<Permit>,
    _proxy_permit: Option<ProxyPermit>,
    _carried: Option<Weak<PageState>>,
}

/// Unified synchronous in-flight state for one [`super::PageContext`].
pub(super) struct InFlightState {
    inner: Mutex<InFlight>,
}

struct InFlight {
    paused: PausedRequests,
    network: NetworkRequests,
    active_hop: ActiveHop,
    authenticated: Authenticated,
}

impl InFlight {
    fn new() -> Self {
        Self {
            paused: PausedRequests::default(),
            network: NetworkRequests::default(),
            active_hop: ActiveHop::new(),
            authenticated: Authenticated::default(),
        }
    }
}

#[derive(Default)]
struct PausedRequests {
    entries: BTreeMap<PausedId, PausedEntry>,
    sent_at_count: usize,
}

#[derive(Default)]
struct PausedEntry {
    fetching: Option<Fetching>,
    storing: Option<cached::Storing>,
    carried: Option<Weak<PageState>>,
    sent_at: Option<SentAt>,
}

struct SentAt {
    network_id: Option<NetworkId>,
    at: tokio::time::Instant,
}

impl PausedEntry {
    fn is_empty(&self) -> bool {
        self.fetching.is_none()
            && self.storing.is_none()
            && self.carried.is_none()
            && self.sent_at.is_none()
    }
}

impl PausedRequests {
    fn prune_if_empty(&mut self, id: &PausedId) {
        if self.entries.get(id).is_some_and(PausedEntry::is_empty) {
            self.entries.remove(id);
        }
    }

    fn insert_fetching(&mut self, id: PausedId, fetching: Fetching) -> Option<Fetching> {
        self.entries
            .entry(id)
            .or_default()
            .fetching
            .replace(fetching)
    }

    fn take_fetching(&mut self, id: &PausedId) -> Option<Fetching> {
        let taken = self
            .entries
            .get_mut(id)
            .and_then(|entry| entry.fetching.take());
        if taken.is_some() {
            self.prune_if_empty(id);
        }
        taken
    }

    fn insert_storing(
        &mut self,
        id: PausedId,
        storing: cached::Storing,
    ) -> Option<cached::Storing> {
        self.entries.entry(id).or_default().storing.replace(storing)
    }

    fn insert_carried(&mut self, id: PausedId, page: Weak<PageState>) {
        self.entries.entry(id).or_default().carried = Some(page);
    }

    fn remove_carried(&mut self, id: &PausedId) -> Option<Weak<PageState>> {
        let taken = self
            .entries
            .get_mut(id)
            .and_then(|entry| entry.carried.take());
        if taken.is_some() {
            self.prune_if_empty(id);
        }
        taken
    }

    fn record_sent_at(
        &mut self,
        id: &PausedId,
        network_id: Option<NetworkId>,
        now: tokio::time::Instant,
    ) {
        if let Some(existing) = self
            .entries
            .get_mut(id)
            .and_then(|entry| entry.sent_at.as_mut())
        {
            existing.network_id = network_id.or_else(|| existing.network_id.take());
            existing.at = now;
            return;
        }
        if self.sent_at_count >= SENT_AT_LIMIT
            && let Some(oldest) = self
                .entries
                .iter()
                .filter_map(|(key, entry)| entry.sent_at.as_ref().map(|sent| (key, sent.at)))
                .min_by_key(|(_, at)| *at)
                .map(|(key, _)| key.clone())
        {
            if let Some(entry) = self.entries.get_mut(&oldest)
                && entry.sent_at.take().is_some()
            {
                self.sent_at_count = self.sent_at_count.saturating_sub(1);
            }
            self.prune_if_empty(&oldest);
        }
        self.entries.entry(id.clone()).or_default().sent_at = Some(SentAt {
            network_id,
            at: now,
        });
        self.sent_at_count += 1;
    }

    fn take_sent_at(&mut self, id: &PausedId) -> Option<tokio::time::Instant> {
        let taken = self
            .entries
            .get_mut(id)
            .and_then(|entry| entry.sent_at.take());
        if let Some(sent) = taken {
            self.sent_at_count = self.sent_at_count.saturating_sub(1);
            self.prune_if_empty(id);
            Some(sent.at)
        } else {
            None
        }
    }

    fn take_on_response(
        &mut self,
        id: &PausedId,
    ) -> (
        Option<Weak<PageState>>,
        Option<cached::Storing>,
        Option<tokio::time::Instant>,
    ) {
        let Some(entry) = self.entries.get_mut(id) else {
            return (None, None, None);
        };
        let carried = entry.carried.take();
        let storing = entry.storing.take();
        let sent_at = entry.sent_at.take().map(|sent| {
            self.sent_at_count = self.sent_at_count.saturating_sub(1);
            sent.at
        });
        if entry.is_empty() {
            self.entries.remove(id);
        }
        (carried, storing, sent_at)
    }

    fn take_on_fetch_end(
        &mut self,
        id: &PausedId,
    ) -> (
        Option<Fetching>,
        Option<Weak<PageState>>,
        Option<tokio::time::Instant>,
    ) {
        let Some(entry) = self.entries.get_mut(id) else {
            return (None, None, None);
        };
        let fetching = entry.fetching.take();
        let carried = entry.carried.take();
        let sent_at = entry.sent_at.take().map(|sent| {
            self.sent_at_count = self.sent_at_count.saturating_sub(1);
            sent.at
        });
        if entry.is_empty() {
            self.entries.remove(id);
        }
        (fetching, carried, sent_at)
    }

    fn remove_network(&mut self, network_id: &str) -> (Vec<Fetching>, Vec<cached::Storing>) {
        let mut fetching = Vec::new();
        let mut storing = Vec::new();
        let target = Some(network_id);
        for entry in self.entries.values_mut() {
            if entry
                .fetching
                .as_ref()
                .is_some_and(|item| item.network_id.as_ref().map(NetworkId::as_str) == target)
                && let Some(removed) = entry.fetching.take()
            {
                fetching.push(removed);
            }
            if entry
                .storing
                .as_ref()
                .is_some_and(|item| item.sent_as(network_id))
                && let Some(removed) = entry.storing.take()
            {
                storing.push(removed);
            }
            if entry
                .sent_at
                .as_ref()
                .is_some_and(|item| item.network_id.as_ref().map(NetworkId::as_str) == target)
                && entry.sent_at.take().is_some()
            {
                self.sent_at_count = self.sent_at_count.saturating_sub(1);
            }
        }
        self.entries.retain(|_, entry| !entry.is_empty());
        (fetching, storing)
    }

    fn take_all(&mut self) -> (Vec<Arc<PageState>>, BTreeMap<PausedId, PausedEntry>) {
        let entries = std::mem::take(&mut self.entries);
        self.sent_at_count = 0;
        let carried = entries
            .values()
            .filter_map(|entry| entry.carried.as_ref().and_then(Weak::upgrade))
            .collect();
        (carried, entries)
    }
}

#[derive(Default)]
struct NetworkRequests {
    recorded_responses: BTreeMap<String, u64>,
    carried_redirects: BTreeMap<String, Weak<PageState>>,
    secret_headers: BTreeMap<String, SecretHeaderDomains>,
    navigation_guards: NavigationGuards,
    in_flight_requests: BTreeMap<String, InFlightRequest>,
}

struct ActiveHop {
    document_reset_gen: u64,
    document: Arc<str>,
    permit: Option<(Option<NetworkId>, Permit)>,
    proxy_permit: Option<(Option<NetworkId>, ProxyPermit)>,
}

impl ActiveHop {
    fn new() -> Self {
        Self {
            document_reset_gen: 0,
            document: Arc::from(""),
            permit: None,
            proxy_permit: None,
        }
    }

    fn take_permit_matching(&mut self, network_id: Option<&str>) -> Option<Permit> {
        let matches = self.permit.as_ref().is_some_and(|(id, _)| {
            network_id.is_none_or(|net| id.as_ref().map(NetworkId::as_str) == Some(net))
        });
        if matches {
            self.permit.take().map(|(_, permit)| permit)
        } else {
            None
        }
    }

    fn take_proxy_permit_matching(&mut self, network_id: Option<&str>) -> Option<ProxyPermit> {
        let matches = self.proxy_permit.as_ref().is_some_and(|(id, _)| {
            network_id.is_none_or(|net| id.as_ref().map(NetworkId::as_str) == Some(net))
        });
        if matches {
            self.proxy_permit.take().map(|(_, permit)| permit)
        } else {
            None
        }
    }
}

/// Key for per-navigation [`NavigationGuard`] entries captured at Request
/// stage: prefers [`NetworkId`] so redirect hops preserve the originating
/// navigation's guard, falling back to [`PausedId`] when absent (#4914).
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum NavigationGuardKey {
    Network(NetworkId),
    Paused(PausedId),
}

/// Bounded map of Request-stage [`NavigationGuard`] snapshots for in-flight
/// main-frame document requests (#4914).
#[derive(Default)]
struct NavigationGuards {
    seq: u64,
    entries: BTreeMap<NavigationGuardKey, (u64, NavigationGuard)>,
}

impl NavigationGuards {
    fn key_of(paused: &PausedRequest) -> NavigationGuardKey {
        match paused.network_id() {
            Some(net_id) => NavigationGuardKey::Network(net_id.clone()),
            None => NavigationGuardKey::Paused(paused.id().clone()),
        }
    }

    fn record(
        &mut self,
        paused: &PausedRequest,
        make: impl FnOnce() -> NavigationGuard,
    ) -> Option<NavigationGuard> {
        let key = Self::key_of(paused);
        if self.entries.contains_key(&key) {
            return None;
        }
        if paused.network_id().is_none()
            && let Some(prev) = paused.redirected_from()
            && let Some(carried) = self
                .entries
                .remove(&NavigationGuardKey::Paused(PausedId::new(prev.to_owned())))
        {
            self.entries.insert(key, carried);
            return None;
        }
        let evicted = self.evict_if_full();
        self.seq = self.seq.wrapping_add(1);
        self.entries.insert(key, (self.seq, make()));
        evicted
    }

    fn restore(
        &mut self,
        paused: &PausedRequest,
        nav: NavigationGuard,
    ) -> (Option<NavigationGuard>, Option<NavigationGuard>) {
        let key = Self::key_of(paused);
        let evicted = if self.entries.contains_key(&key) {
            None
        } else {
            self.evict_if_full()
        };
        self.seq = self.seq.wrapping_add(1);
        let replaced = self.entries.insert(key, (self.seq, nav)).map(|(_, g)| g);
        (evicted, replaced)
    }

    fn take(&mut self, paused: &PausedRequest) -> Option<NavigationGuard> {
        let primary = Self::key_of(paused);
        self.entries
            .remove(&primary)
            .or_else(|| {
                paused.network_id().and_then(|_| {
                    self.entries
                        .remove(&NavigationGuardKey::Paused(paused.id().clone()))
                })
            })
            .map(|(_, nav)| nav)
    }

    fn remove_network(&mut self, network_id: &str) -> Vec<NavigationGuard> {
        let matching: Vec<NavigationGuardKey> = self
            .entries
            .keys()
            .filter(
                |key| matches!(key, NavigationGuardKey::Network(id) if id.as_str() == network_id),
            )
            .cloned()
            .collect();
        matching
            .into_iter()
            .filter_map(|key| self.entries.remove(&key).map(|(_, nav)| nav))
            .collect()
    }

    fn drain(&mut self) -> Vec<NavigationGuard> {
        std::mem::take(&mut self.entries)
            .into_values()
            .map(|(_, nav)| nav)
            .collect()
    }

    fn evict_if_full(&mut self) -> Option<NavigationGuard> {
        if self.entries.len() >= NAVIGATION_GUARD_LIMIT
            && let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, (seq, _))| *seq)
                .map(|(key, _)| key.clone())
        {
            return self.entries.remove(&oldest).map(|(_, nav)| nav);
        }
        None
    }
}

/// The latest requests credentials were given for, keyed by `(request, scope)`,
/// so a second 407 or second 401 for the same request is a refusal while a
/// relay 407 never suppresses a site's 401 (STYLE.md: every buffer is bounded).
#[derive(Default)]
struct Authenticated {
    requests: BTreeSet<(PausedId, AuthScope)>,
    order: VecDeque<(PausedId, AuthScope)>,
}

impl Authenticated {
    /// Records `(request, scope)`; whether it was recorded already.
    fn seen(&mut self, request: &PausedId, scope: AuthScope) -> bool {
        let key = (request.clone(), scope);
        if self.requests.contains(&key) {
            return true;
        }
        if self.order.len() == AUTHENTICATED_LIMIT
            && let Some(oldest) = self.order.pop_front()
        {
            self.requests.remove(&oldest);
        }
        self.requests.insert(key.clone());
        self.order.push_back(key);
        false
    }
}

impl InFlightState {
    /// An empty in-flight state guarded by `owner` per ADR 0148.
    pub(super) fn owned(owner: StateOwner) -> Self {
        Self {
            inner: Mutex::owned(InFlight::new(), owner),
        }
    }

    fn lock(&self) -> crate::sync::MutexGuard<'_, InFlight> {
        lock(&self.inner)
    }

    // ── Per-paused-request operations ───────────────────────────────────────

    pub(super) fn insert_fetching(&self, id: PausedId, fetching: Fetching) -> Option<Fetching> {
        self.lock().paused.insert_fetching(id, fetching)
    }

    pub(super) fn take_fetching(&self, id: &PausedId) -> Option<Fetching> {
        self.lock().paused.take_fetching(id)
    }

    pub(super) fn insert_storing(
        &self,
        id: PausedId,
        storing: cached::Storing,
    ) -> Option<cached::Storing> {
        self.lock().paused.insert_storing(id, storing)
    }

    pub(super) fn insert_carried(&self, id: PausedId, page: Weak<PageState>) {
        self.lock().paused.insert_carried(id, page);
    }

    pub(super) fn remove_carried(&self, id: &PausedId) -> Option<Weak<PageState>> {
        self.lock().paused.remove_carried(id)
    }

    pub(super) fn has_carried(&self, id: &PausedId) -> bool {
        self.lock()
            .paused
            .entries
            .get(id)
            .is_some_and(|entry| entry.carried.is_some())
    }

    pub(super) fn carried_page(&self, id: &PausedId) -> Option<Arc<PageState>> {
        let weak = self
            .lock()
            .paused
            .entries
            .get(id)
            .and_then(|entry| entry.carried.as_ref())
            .cloned();
        weak.and_then(|page| page.upgrade())
    }

    pub(super) fn record_sent_at(
        &self,
        id: &PausedId,
        network_id: Option<NetworkId>,
        now: tokio::time::Instant,
    ) {
        self.lock().paused.record_sent_at(id, network_id, now);
    }

    pub(super) fn take_on_response(&self, id: &PausedId) -> ResponseTaken {
        let (carried, storing, sent_at) = self.lock().paused.take_on_response(id);
        ResponseTaken {
            carried: carried.and_then(|page| page.upgrade()),
            storing,
            sent_at,
        }
    }

    pub(super) fn take_on_fetch_end(&self, id: &PausedId) -> FetchEndTaken {
        let (fetching, carried, sent_at) = self.lock().paused.take_on_fetch_end(id);
        FetchEndTaken {
            carried: carried.and_then(|page| page.upgrade()),
            sent_at,
            fetching,
        }
    }

    // ── Per-network-request operations ──────────────────────────────────────

    pub(super) fn note_recorded_response(&self, network_id: &NetworkId, sequence: u64) {
        let mut guard = self.lock();
        let recorded = &mut guard.network.recorded_responses;
        if !recorded.contains_key(network_id.as_str()) && recorded.len() >= RECORDED_RESPONSES_LIMIT
        {
            recorded.pop_first();
        }
        recorded.insert(network_id.as_str().to_owned(), sequence);
    }

    pub(super) fn arm_carried_redirect(
        &self,
        network_id: Option<&NetworkId>,
        paused_id: &PausedId,
        carried: Weak<PageState>,
    ) {
        let mut guard = self.lock();
        let redirects = &mut guard.network.carried_redirects;
        redirects.retain(|_, page| page.strong_count() > 0);
        while redirects.len() + 2 > CARRIED_REDIRECT_LIMIT {
            if redirects.pop_first().is_none() {
                break;
            }
        }
        if let Some(network_id) = network_id {
            redirects.insert(network_id.as_str().to_owned(), Weak::clone(&carried));
        }
        redirects.insert(paused_id.as_str().to_owned(), carried);
    }

    pub(super) fn take_carried_redirect(
        &self,
        network_id: Option<&NetworkId>,
        redirected_from: Option<&str>,
    ) -> Option<Arc<PageState>> {
        let (by_network, by_redirect) = {
            let mut guard = self.lock();
            let redirects = &mut guard.network.carried_redirects;
            let by_network = network_id.and_then(|id| redirects.remove(id.as_str()));
            let by_redirect = redirected_from.and_then(|id| redirects.remove(id));
            (by_network, by_redirect)
        };
        by_network.or(by_redirect).and_then(|page| page.upgrade())
    }

    pub(super) fn secret_headers(&self, network_id: &str) -> Option<SecretHeaderDomains> {
        self.lock().network.secret_headers.get(network_id).cloned()
    }

    pub(super) fn record_secret_headers(&self, network_id: &str, domains: SecretHeaderDomains) {
        let mut guard = self.lock();
        let map = &mut guard.network.secret_headers;
        if !map.contains_key(network_id) && map.len() >= SECRET_HEADERS_LIMIT {
            map.pop_first();
        }
        map.insert(network_id.to_owned(), domains);
    }

    pub(super) fn record_navigation_guard(
        &self,
        paused: &PausedRequest,
        make: impl FnOnce() -> NavigationGuard,
    ) {
        let evicted = self.lock().network.navigation_guards.record(paused, make);
        drop(evicted);
    }

    pub(super) fn restore_navigation_guard(&self, paused: &PausedRequest, nav: NavigationGuard) {
        let dropped = self.lock().network.navigation_guards.restore(paused, nav);
        drop(dropped);
    }

    pub(super) fn take_navigation_guard(&self, paused: &PausedRequest) -> Option<NavigationGuard> {
        self.lock().network.navigation_guards.take(paused)
    }

    pub(super) fn record_in_flight_request(&self, network_id: String, request: InFlightRequest) {
        let mut guard = self.lock();
        let in_flight = &mut guard.network.in_flight_requests;
        if !in_flight.contains_key(&network_id) && in_flight.len() >= IN_FLIGHT_LIMIT {
            in_flight.pop_first();
        }
        in_flight.insert(network_id, request);
    }

    pub(super) fn in_flight_request(&self, network_id: &str) -> Option<InFlightRequest> {
        self.lock()
            .network
            .in_flight_requests
            .get(network_id)
            .cloned()
    }

    // ── Active hop & authentication operations ──────────────────────────────

    pub(super) fn document(&self) -> Arc<str> {
        Arc::clone(&self.lock().active_hop.document)
    }

    pub(super) fn document_for_generation(&self, current_gen: u64) -> Arc<str> {
        let guard = self.lock();
        if guard.active_hop.document_reset_gen == current_gen {
            Arc::clone(&guard.active_hop.document)
        } else {
            Arc::from("")
        }
    }

    pub(super) fn set_document(&self, url: &str) {
        self.set_document_for_generation(url, 0);
    }

    pub(super) fn set_document_for_generation(&self, url: &str, reset_gen: u64) {
        let previous = {
            let mut guard = self.lock();
            if reset_gen < guard.active_hop.document_reset_gen {
                return;
            }
            guard.active_hop.document_reset_gen = reset_gen;
            std::mem::replace(&mut guard.active_hop.document, Arc::from(url))
        };
        drop(previous);
    }

    pub(super) fn seen_auth(&self, request: &PausedId, scope: AuthScope) -> bool {
        self.lock().authenticated.seen(request, scope)
    }

    pub(super) fn take_permit_for_admit(
        &self,
        network_id: Option<&NetworkId>,
        paused_redirected: bool,
    ) -> (Option<Permit>, bool) {
        let before = self.lock().active_hop.permit.take();
        let redirect = paused_redirected
            || before
                .as_ref()
                .is_some_and(|(id, _)| id.is_some() && id.as_ref() == network_id);
        (before.map(|(_, permit)| permit), redirect)
    }

    pub(super) fn set_permit(
        &self,
        network_id: Option<NetworkId>,
        permit: Permit,
    ) -> Option<Permit> {
        self.lock()
            .active_hop
            .permit
            .replace((network_id, permit))
            .map(|(_, previous)| previous)
    }

    pub(super) fn take_proxy_permit(&self) -> Option<ProxyPermit> {
        self.lock()
            .active_hop
            .proxy_permit
            .take()
            .map(|(_, permit)| permit)
    }

    pub(super) fn set_proxy_permit(
        &self,
        network_id: Option<NetworkId>,
        permit: ProxyPermit,
    ) -> Option<ProxyPermit> {
        self.lock()
            .active_hop
            .proxy_permit
            .replace((network_id, permit))
            .map(|(_, previous)| previous)
    }

    pub(super) fn take_proxy_permit_matching(
        &self,
        network_id: Option<&str>,
    ) -> Option<ProxyPermit> {
        self.lock()
            .active_hop
            .take_proxy_permit_matching(network_id)
    }

    pub(super) fn release_navigation_permits(
        &self,
        network_id: Option<&str>,
    ) -> (Option<Permit>, Option<ProxyPermit>) {
        let mut guard = self.lock();
        let permit = guard.active_hop.take_permit_matching(network_id);
        let proxy_permit = guard.active_hop.take_proxy_permit_matching(network_id);
        (permit, proxy_permit)
    }

    // ── Atomic lifecycle transitions ────────────────────────────────────────

    /// Atomically clears per-load tracking on `Page.loadEventFired` and returns
    /// active hop permits to drop strictly outside the lock.
    pub(super) fn on_loaded(&self) -> LoadedDrop {
        let mut guard = self.lock();
        let permit = guard.active_hop.permit.take().map(|(_, p)| p);
        let proxy_permit = guard.active_hop.proxy_permit.take().map(|(_, p)| p);
        guard.network.recorded_responses.clear();
        guard.network.in_flight_requests.clear();
        LoadedDrop {
            _permit: permit,
            _proxy_permit: proxy_permit,
        }
    }

    /// Atomically clears every in-flight record when the target closes and
    /// returns carried pages and owned handles to release/drop strictly outside
    /// the lock.
    pub(super) fn clear_on_close(&self) -> ClearOnCloseOutcome {
        let mut guard = self.lock();
        let permit = guard.active_hop.permit.take().map(|(_, p)| p);
        let proxy_permit = guard.active_hop.proxy_permit.take().map(|(_, p)| p);
        let (carried, paused) = guard.paused.take_all();
        let carried_redirects = std::mem::take(&mut guard.network.carried_redirects);
        let navigation_guards = guard.network.navigation_guards.drain();
        guard.network.in_flight_requests.clear();
        guard.network.recorded_responses.clear();
        guard.network.secret_headers.clear();
        ClearOnCloseOutcome {
            carried,
            released: ReleasedOnClose {
                _permit: permit,
                _proxy_permit: proxy_permit,
                _navigation_guards: navigation_guards,
                _paused: paused,
                _carried_redirects: carried_redirects,
            },
        }
    }

    /// Atomically removes all state tied to `network_id` on
    /// `Network.loadingFailed`, returning detached handles and the current
    /// document URL so follow-up work and drops run strictly outside the lock.
    pub(super) fn loading_failed(&self, network_id: &str) -> LoadingFailedOutcome {
        let mut guard = self.lock();
        let (fetching, storing) = guard.paused.remove_network(network_id);
        let navigation_guards = guard.network.navigation_guards.remove_network(network_id);
        let recorded_sequence = guard.network.recorded_responses.remove(network_id);
        let carried_redirect = guard.network.carried_redirects.remove(network_id);
        guard.network.in_flight_requests.remove(network_id);
        guard.network.secret_headers.remove(network_id);
        let permit = guard.active_hop.take_permit_matching(Some(network_id));
        let proxy_permit = guard
            .active_hop
            .take_proxy_permit_matching(Some(network_id));
        let document = Arc::clone(&guard.active_hop.document);
        let document_reset_gen = guard.active_hop.document_reset_gen;
        LoadingFailedOutcome {
            recorded_sequence,
            proxy_permit,
            document,
            document_reset_gen,
            released: ReleasedOnFailure {
                _permit: permit,
                _navigation_guards: navigation_guards,
                _fetching: fetching,
                _storing: storing,
                _carried_redirect: carried_redirect,
            },
        }
    }

    /// Atomically rolls back per-send state when `Fetch.continueRequest` fails,
    /// returning every owned handle to drop strictly outside the lock.
    pub(super) fn abort_sent_on(
        &self,
        paused: &PausedRequest,
        navigation: bool,
        track_latency: bool,
        carried: bool,
    ) -> AbortSendDrop {
        let mut guard = self.lock();
        let navigation_guard = if navigation {
            guard.network.navigation_guards.take(paused)
        } else {
            None
        };
        if track_latency {
            let _ = guard.paused.take_sent_at(paused.id());
        }
        let (permit, proxy_permit) = if navigation {
            let net = paused.network_id().map(NetworkId::as_str);
            (
                guard.active_hop.take_permit_matching(net),
                guard.active_hop.take_proxy_permit_matching(net),
            )
        } else {
            (None, None)
        };
        let removed_carried = if carried {
            guard.paused.remove_carried(paused.id())
        } else {
            None
        };
        AbortSendDrop {
            _navigation_guard: navigation_guard,
            _permit: permit,
            _proxy_permit: proxy_permit,
            _carried: removed_carried,
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::collections::BTreeMap;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::Arc;
    use std::time::Duration;

    pub(in super::super) fn storing_is_empty(state: &super::InFlightState) -> bool {
        state
            .lock()
            .paused
            .entries
            .values()
            .all(|entry| entry.storing.is_none())
    }

    pub(in super::super) fn has_storing(
        state: &super::InFlightState,
        id: &super::PausedId,
    ) -> bool {
        state
            .lock()
            .paused
            .entries
            .get(id)
            .is_some_and(|entry| entry.storing.is_some())
    }

    use bytes::Bytes;
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::response_cache::{CacheRequest, EntryScope};
    use goodfetch_engine::sync::StateOwner;
    use serde_json::json;
    use tokio::sync::oneshot;

    use super::{
        AUTHENTICATED_LIMIT, AuthScope, CARRIED_REDIRECT_LIMIT, Fetching, IN_FLIGHT_LIMIT,
        InFlightRequest, InFlightState, RECORDED_RESPONSES_LIMIT, SECRET_HEADERS_LIMIT,
        SENT_AT_LIMIT,
    };
    use crate::cdp::{NetworkId, PausedId, PausedRequest};
    use crate::interception::pipeline::cached::Storing;
    use crate::page_value::Permit;
    use crate::sync::{AtomicBool, AtomicUsize, Ordering};

    fn test_paused_request(request_id: &str, network_id: &str) -> PausedRequest {
        PausedRequest::of(
            serde_json::from_value(json!({
                "requestId": request_id,
                "frameId": "frame-1",
                "resourceType": "Document",
                "networkId": network_id,
                "request": {
                    "url": "https://example.test/",
                    "method": "GET",
                    "headers": {},
                    "initialPriority": "High",
                    "referrerPolicy": "no-referrer"
                }
            }))
            .unwrap(),
        )
    }

    fn test_network_id(id: &str) -> NetworkId {
        test_paused_request("req-helper", id)
            .network_id()
            .unwrap()
            .clone()
    }

    fn test_owner() -> (StateOwner, Arc<AtomicBool>) {
        let interrupted = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&interrupted);
        let owner = StateOwner::new(move || {
            flag.store(true, Ordering::SeqCst);
        });
        (owner, interrupted)
    }

    fn dummy_storing(network_id: &str) -> Storing {
        let url = url::Url::parse("https://example.test/item").unwrap();
        Storing {
            network_id: Some(test_network_id(network_id)),
            request: CacheRequest::new("GET", &url, &[], Bytes::new()),
            kept_out: None,
            stale: None,
            navigation: false,
            scope: EntryScope::default(),
            no_cache_store: false,
        }
    }

    #[test]
    fn on_loaded_clears_recorded_responses_and_in_flight_atomically_while_keeping_paused_waiters() {
        let (owner, _) = test_owner();
        let state = InFlightState::owned(owner);
        let net = test_network_id("net-1");
        state.note_recorded_response(&net, 7);
        state.record_in_flight_request(
            "net-1".to_owned(),
            InFlightRequest {
                url: "https://example.test/a".to_owned(),
                method: "GET".to_owned(),
                main_document: true,
            },
        );
        let (tx, _rx) = oneshot::channel();
        drop(state.insert_fetching(
            PausedId::new("paused-1".to_owned()),
            Fetching {
                network_id: Some(net),
                response: tx,
            },
        ));

        let loaded = state.on_loaded();
        // Lock is already released before `loaded` drops.
        assert!(state.in_flight_request("net-1").is_none());
        assert!(state.lock().network.recorded_responses.is_empty());
        assert!(
            state
                .take_fetching(&PausedId::new("paused-1".to_owned()))
                .is_some()
        );
        drop(loaded);
    }

    #[test]
    fn loading_failed_removes_only_matching_network_entries_and_returns_handles_outside_lock() {
        let (owner, _) = test_owner();
        let state = InFlightState::owned(owner);
        state.set_document("https://example.test/doc");

        let net_fail = test_network_id("net-fail");
        let net_keep = test_network_id("net-keep");
        let paused_fail = PausedId::new("p-fail".to_owned());
        let paused_keep = PausedId::new("p-keep".to_owned());

        let (tx_fail, mut rx_fail) = oneshot::channel();
        let (tx_keep, mut rx_keep) = oneshot::channel();
        drop(state.insert_fetching(
            paused_fail.clone(),
            Fetching {
                network_id: Some(net_fail.clone()),
                response: tx_fail,
            },
        ));
        drop(state.insert_fetching(
            paused_keep.clone(),
            Fetching {
                network_id: Some(net_keep.clone()),
                response: tx_keep,
            },
        ));
        drop(state.insert_storing(paused_fail.clone(), dummy_storing("net-fail")));
        drop(state.insert_storing(paused_keep.clone(), dummy_storing("net-keep")));

        let now = Clock::system().now();
        state.record_sent_at(&paused_fail, Some(net_fail.clone()), now);
        state.record_sent_at(&paused_keep, Some(net_keep.clone()), now);
        state.note_recorded_response(&net_fail, 42);
        state.note_recorded_response(&net_keep, 99);
        state.record_secret_headers(
            "net-fail",
            vec![("x-key".to_owned(), vec!["example.test".to_owned()])],
        );
        state.record_secret_headers(
            "net-keep",
            vec![("x-key".to_owned(), vec!["example.test".to_owned()])],
        );
        state.record_in_flight_request(
            "net-fail".to_owned(),
            InFlightRequest {
                url: "https://example.test/fail".to_owned(),
                method: "GET".to_owned(),
                main_document: true,
            },
        );
        state.record_in_flight_request(
            "net-keep".to_owned(),
            InFlightRequest {
                url: "https://example.test/keep".to_owned(),
                method: "GET".to_owned(),
                main_document: false,
            },
        );

        let outcome = state.loading_failed("net-fail");
        assert_eq!(outcome.recorded_sequence, Some(42));
        assert_eq!(&*outcome.document, "https://example.test/doc");
        // Detached waiter is not yet dropped while `outcome.released` lives (proving
        // it was moved out of the lock rather than dropped inside the critical section).
        assert!(matches!(
            rx_fail.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        // Lock is usable immediately while `outcome.released` is still live.
        assert_eq!(state.lock().paused.sent_at_count, 1);
        assert!(state.in_flight_request("net-fail").is_none());
        assert!(state.in_flight_request("net-keep").is_some());
        assert!(state.secret_headers("net-fail").is_none());
        assert!(state.secret_headers("net-keep").is_some());
        assert_eq!(
            state.lock().network.recorded_responses.get("net-keep"),
            Some(&99)
        );

        drop(outcome.released);
        assert!(matches!(
            rx_fail.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        assert!(matches!(
            rx_keep.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn clear_on_close_clears_all_collections_atomically_and_defers_drops_outside_lock() {
        let (owner, _) = test_owner();
        let state = InFlightState::owned(owner);
        let paused = PausedId::new("p-1".to_owned());
        let net = test_network_id("net-1");
        let (tx, mut rx) = oneshot::channel();
        drop(state.insert_fetching(
            paused.clone(),
            Fetching {
                network_id: Some(net.clone()),
                response: tx,
            },
        ));
        drop(state.insert_storing(paused.clone(), dummy_storing("net-1")));
        state.record_sent_at(&paused, Some(net.clone()), Clock::system().now());
        state.note_recorded_response(&net, 1);
        state.record_secret_headers(
            "net-1",
            vec![("authorization".to_owned(), vec!["example.test".to_owned()])],
        );
        state.record_in_flight_request(
            "net-1".to_owned(),
            InFlightRequest {
                url: "https://example.test/".to_owned(),
                method: "GET".to_owned(),
                main_document: true,
            },
        );
        state.arm_carried_redirect(Some(&net), &paused, std::sync::Weak::new());
        let live_permits = Arc::new(AtomicUsize::new(1));
        let permit_counter = Arc::clone(&live_permits);
        drop(state.set_permit(
            Some(net),
            Permit::new(move || {
                permit_counter.fetch_sub(1, Ordering::SeqCst);
            }),
        ));
        assert!(!state.lock().network.carried_redirects.is_empty());

        let outcome = state.clear_on_close();
        assert_eq!(state.lock().paused.sent_at_count, 0);
        assert!(state.in_flight_request("net-1").is_none());
        assert!(state.lock().network.carried_redirects.is_empty());
        assert!(state.lock().paused.entries.is_empty());
        assert!(state.lock().network.recorded_responses.is_empty());
        assert!(state.lock().network.secret_headers.is_empty());
        assert_eq!(live_permits.load(Ordering::SeqCst), 1);
        assert!(matches!(
            rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));

        drop(outcome.released);
        assert_eq!(live_permits.load(Ordering::SeqCst), 0);
        assert!(matches!(
            rx.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
    }

    #[test]
    fn take_on_fetch_end_and_abort_sent_on_clear_sent_at_and_release_permit_outside_lock() {
        let (owner, _) = test_owner();
        let state = InFlightState::owned(owner);
        let now = Clock::system().now();

        // 1. `take_on_fetch_end` clears `sent_at`, zeroes `sent_at_count`, and
        //    prunes the empty `PausedEntry`.
        let fetch_id = PausedId::new("p-fetch".to_owned());
        let fetch_net = test_network_id("net-fetch");
        let (tx, _rx) = oneshot::channel();
        drop(state.insert_fetching(
            fetch_id.clone(),
            Fetching {
                network_id: Some(fetch_net.clone()),
                response: tx,
            },
        ));
        state.record_sent_at(&fetch_id, Some(fetch_net), now);
        assert_eq!(state.lock().paused.sent_at_count, 1);

        let taken = state.take_on_fetch_end(&fetch_id);
        assert_eq!(taken.sent_at, Some(now));
        assert!(taken.fetching.is_some());
        assert_eq!(state.lock().paused.sent_at_count, 0);
        assert!(state.lock().paused.entries.is_empty());

        // 2. `abort_sent_on` removes `sent_at` and detaches only the matching
        //    hop permit so it drops strictly outside the lock.
        let paused = test_paused_request("p-abort", "net-abort");
        let other_paused = test_paused_request("p-other", "net-other");
        let live_permits = Arc::new(AtomicUsize::new(1));
        let counter = Arc::clone(&live_permits);
        drop(state.set_permit(
            paused.network_id().cloned(),
            Permit::new(move || {
                counter.fetch_sub(1, Ordering::SeqCst);
            }),
        ));
        state.record_sent_at(paused.id(), paused.network_id().cloned(), now);
        assert_eq!(state.lock().paused.sent_at_count, 1);

        let unrelated = state.abort_sent_on(&other_paused, true, true, false);
        drop(unrelated);
        assert_eq!(live_permits.load(Ordering::SeqCst), 1);
        assert_eq!(state.lock().paused.sent_at_count, 1);

        let aborted = state.abort_sent_on(&paused, true, true, false);
        assert_eq!(state.lock().paused.sent_at_count, 0);
        assert!(state.lock().paused.entries.is_empty());
        assert!(state.lock().active_hop.permit.is_none());
        assert_eq!(live_permits.load(Ordering::SeqCst), 1);

        drop(aborted);
        assert_eq!(live_permits.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn bounded_collections_enforce_existing_capacity_limits() {
        let (owner, _) = test_owner();
        let state = InFlightState::owned(owner);

        // 1. `sent_at` cap (64): evicts oldest instant without dropping sibling `fetching` waiter,
        //    and preserves existing `network_id` on update with `None`.
        let base = Clock::system().now();
        let oldest_id = PausedId::new("sent-0".to_owned());
        let (tx_oldest, mut rx_oldest) = oneshot::channel();
        drop(state.insert_fetching(
            oldest_id.clone(),
            Fetching {
                network_id: Some(test_network_id("net-0")),
                response: tx_oldest,
            },
        ));
        for i in 0..=SENT_AT_LIMIT {
            let id = PausedId::new(format!("sent-{i}"));
            state.record_sent_at(
                &id,
                Some(test_network_id(&format!("net-{i}"))),
                base + Duration::from_millis(i as u64),
            );
        }
        assert_eq!(state.lock().paused.sent_at_count, SENT_AT_LIMIT);
        // Oldest `sent_at` was evicted, but its sibling `fetching` waiter survived.
        assert!(matches!(
            rx_oldest.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert!(state.take_fetching(&oldest_id).is_some());
        // Updating an existing `sent_at` with `network_id: None` keeps its original `network_id`.
        let kept_id = PausedId::new("sent-1".to_owned());
        state.record_sent_at(&kept_id, None, base + Duration::from_secs(10));
        assert_eq!(state.lock().paused.sent_at_count, SENT_AT_LIMIT);
        assert_eq!(
            state
                .lock()
                .paused
                .entries
                .get(&kept_id)
                .and_then(|e| e.sent_at.as_ref())
                .and_then(|s| s.network_id.as_ref())
                .map(NetworkId::as_str),
            Some("net-1")
        );

        // 2. `recorded_responses` cap (256).
        for i in 0..=RECORDED_RESPONSES_LIMIT {
            state.note_recorded_response(&test_network_id(&format!("rec-{i:04}")), i as u64);
        }
        assert_eq!(
            state.lock().network.recorded_responses.len(),
            RECORDED_RESPONSES_LIMIT
        );

        // 3. `secret_headers` cap (64).
        for i in 0..=SECRET_HEADERS_LIMIT {
            state.record_secret_headers(
                &format!("sec-{i:04}"),
                vec![("x-tok".to_owned(), vec!["example.test".to_owned()])],
            );
        }
        assert_eq!(
            state.lock().network.secret_headers.len(),
            SECRET_HEADERS_LIMIT
        );

        // 4. `in_flight_requests` cap (512).
        for i in 0..=IN_FLIGHT_LIMIT {
            state.record_in_flight_request(
                format!("inflight-{i:04}"),
                InFlightRequest {
                    url: "https://example.test/".to_owned(),
                    method: "GET".to_owned(),
                    main_document: false,
                },
            );
        }
        assert_eq!(
            state.lock().network.in_flight_requests.len(),
            IN_FLIGHT_LIMIT
        );

        // 5. `authenticated` cap (1024), keeping Proxy and Server scopes independent.
        let shared_id = PausedId::new("auth-shared".to_owned());
        assert!(!state.seen_auth(&shared_id, AuthScope::Proxy));
        assert!(state.seen_auth(&shared_id, AuthScope::Proxy));
        assert!(!state.seen_auth(&shared_id, AuthScope::Server));
        assert!(state.seen_auth(&shared_id, AuthScope::Server));
        for i in 0..AUTHENTICATED_LIMIT {
            assert!(!state.seen_auth(&PausedId::new(format!("auth-{i}")), AuthScope::Proxy));
        }
        assert_eq!(
            state.lock().authenticated.requests.len(),
            AUTHENTICATED_LIMIT
        );
        assert_eq!(state.lock().authenticated.order.len(), AUTHENTICATED_LIMIT);
        // Earlier `(shared_id, Proxy)` was evicted FIFO after 1024 newer entries.
        assert!(!state.seen_auth(&shared_id, AuthScope::Proxy));

        // 6. `carried_redirects` cap (`CARRIED_REDIRECT_LIMIT = 64`).
        let mut redirects = BTreeMap::new();
        for i in 0..CARRIED_REDIRECT_LIMIT {
            redirects.insert(format!("k-{i:04}"), std::sync::Weak::new());
        }
        state.lock().network.carried_redirects = redirects;
        // Dead weak entries are pruned automatically on next arm.
        state.arm_carried_redirect(
            Some(&test_network_id("net-live")),
            &PausedId::new("paused-live".to_owned()),
            std::sync::Weak::new(),
        );
        assert!(state.lock().network.carried_redirects.len() <= CARRIED_REDIRECT_LIMIT);
        assert!(
            state
                .lock()
                .network
                .carried_redirects
                .contains_key("net-live")
        );
        assert!(
            state
                .lock()
                .network
                .carried_redirects
                .contains_key("paused-live")
        );
    }

    #[test]
    fn interrupted_lock_panic_notifies_state_owner_and_blocks_later_reads() {
        let (owner, interrupted) = test_owner();
        let state = InFlightState::owned(owner);
        state.set_document("https://example.test/before");

        let panicked = catch_unwind(AssertUnwindSafe(|| {
            let mut guard = state.lock();
            guard.active_hop.document = Arc::from("https://example.test/partial");
            panic!("simulated panic while mutating in-flight state");
        }));
        assert!(panicked.is_err());
        assert!(
            interrupted.load(Ordering::SeqCst),
            "panic under InFlightState lock must notify its StateOwner (ADR 0148)"
        );

        let later_read = catch_unwind(AssertUnwindSafe(|| state.document()));
        assert!(
            later_read.is_err(),
            "later reads must never read past an interrupted InFlightState lock (ADR 0148)"
        );
    }

    #[test]
    fn set_document_for_generation_ignores_stale_generation_after_reuse() {
        let (owner, _) = test_owner();
        let state = InFlightState::owned(owner);

        state.set_document_for_generation("https://req2.test/live", 1);
        state.set_document_for_generation("https://req1.test/stale", 0);

        assert_eq!(&*state.document_for_generation(1), "https://req2.test/live");
        assert_eq!(&*state.document_for_generation(2), "");
    }
}
