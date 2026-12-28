//! Remote Session routing table and operation guard forwarding calls across
//! Browser host links.

mod result;

pub(in crate::browser_host) use result::{InternedLend, PendingAttachGrant};
use result::{ReservedRemoteLend, remote_attach_ended_error, remote_attach_ended_from_signal};

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use goodfetch_engine::EngineContext;
use goodfetch_engine::blocking_off::BLOCKING_OFF_LEARNED_NOTIFICATION;
use goodfetch_engine::client::Client;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::egress;
use goodfetch_engine::lease::{AttachLeaseNotice, AttachLeaseSignal, LeaseCheck};
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::runs::RunParts;
use goodfetch_engine::settings::RunSettings;
use goodfetch_engine::tasks::TaskStarter;
use goodfetch_engine::transport;
use goodfetch_engine::{Answered, CallContext, CallError, Guard, wire};
use goodfetch_protocol::catalog::Operation;
use goodfetch_protocol::daemon::DaemonEndpoint;
use goodfetch_protocol::jsonrpc::{ErrorObject, RequestId};
use goodfetch_protocol::page::browser_host::{
    BROWSER_HOST, BrowserHostAddress, BrowserHostMode, BrowserHostSetting,
};
use goodfetch_protocol::page::dialog::PAGE_ON_DIALOG;
use goodfetch_protocol::page::lend::PAGE_LEND;
use goodfetch_protocol::page::recovery::SESSION_ON_LOGIN;
use goodfetch_protocol::page::route::{PAGE_ROUTE, SESSION_ROUTE};
use goodfetch_protocol::page::session::{SESSION_NEW_PAGE, SESSION_SAVE_IDENTITY};
use goodfetch_protocol::page::{PAGE_GOTO, PageAttempt, PageId, SessionId};
use goodfetch_protocol::run::{HumanPause, RunId, RunWarning};
use goodfetch_protocol::settings::{
    CAPABILITY_UNAVAILABLE, CapabilityUnavailableDetails, SettingsLayer, TIMEOUT_HUMAN_PAUSE,
};
use serde_json::{Map, Value, json};

use crate::page_value::PageOpening;
use crate::sessions::lifecycle::SessionState;
use crate::sync::{Mutex as StdMutex, MutexGuard};

use super::calls::{Outbound, TransportGeneration};
use super::offline::HostKind;
use super::personal::PersonalHostRegistry;
use super::translation::{RouteKey, default_session_closed_error};
use super::{
    BrowserHostLink, MAX_BLOCKING_OFF_DOMAINS_PER_RUN, cancelled_by_client, forwardable_settings,
    resolve_token, unreachable_error,
};

/// Lookup returning the active crawl handler's [`LeaseCheck`] for `(run, session, opening)`.
pub(crate) type HandlerLeaseLookup =
    Arc<dyn Fn(&RunId, &SessionId, PageOpening<'_>) -> Option<Arc<dyn LeaseCheck>> + Send + Sync>;

/// Routing table of Sessions currently driven through Browser hosts on this
/// engine.
pub(crate) struct RemoteSessions {
    pub(super) state: StdMutex<RemoteState>,
    pub(super) personal: Arc<PersonalHostRegistry>,
    lease_lookup: HandlerLeaseLookup,
}

impl Default for RemoteSessions {
    fn default() -> Self {
        Self::new(Arc::new(|_, _, _| None))
    }
}

/// State of a Run's default Session (`run.new_page`) on a Browser host.
pub(super) enum DefaultSession {
    Open(Arc<BrowserHostLink>),
    Closed(SessionId),
}

pub(super) type LocalHandles = BTreeMap<String, (Arc<BrowserHostLink>, String)>;
pub(super) type RemoteHandles = BTreeMap<(u64, String), String>;
pub(super) type LocalLends = BTreeMap<String, (Arc<BrowserHostLink>, TransportGeneration, String)>;
pub(super) type RemoteLends = BTreeMap<(u64, String, TransportGeneration), String>;

#[derive(Default)]
pub(super) struct RemoteState {
    /// Default Session per Run (for `run.new_page`).
    pub(super) default_sessions: BTreeMap<RunId, DefaultSession>,
    /// All open remote links per Run, so Run teardown closes every link.
    pub(super) run_links: BTreeMap<RunId, Vec<Arc<BrowserHostLink>>>,
    /// Per-Run monotonic position for engine-side `SessionId` (`{run_id}.session-{n}`).
    pub(super) next_session_position: BTreeMap<RunId, u32>,
    /// Monotonic engine-side counters for links and remote handles.
    pub(super) next_link_id: u64,
    pub(super) next_page_id: u64,
    pub(super) next_route_id: u64,
    pub(super) next_dialog_id: u64,
    pub(super) next_cdp_session_id: u64,
    pub(super) next_lend_id: u64,
    /// Open local Session ID -> `(link, remote Session ID)`.
    pub(super) sessions: BTreeMap<SessionId, (Arc<BrowserHostLink>, SessionId)>,
    /// Closed local Session ID -> owning `RunId` (pruned when that Run closes).
    pub(super) closed_sessions: BTreeMap<SessionId, RunId>,
    /// Open local Page ID -> `(link, remote Page ID)`.
    pub(super) pages: BTreeMap<PageId, (Arc<BrowserHostLink>, PageId)>,
    /// Closed local Page ID -> owning `RunId` (pruned when that Run closes),
    /// so repeated `page.close` is idempotent while later calls raise `closed`.
    pub(super) closed_pages: BTreeMap<PageId, RunId>,
    /// Active local Route ID -> `(link, remote Route ID)`.
    pub(super) routes: LocalHandles,
    /// Recently completed local Route IDs (bounded FIFO) so repeated answers
    /// return `route_already_handled` even after `routes` is pruned.
    pub(super) handled_routes: BTreeSet<String>,
    pub(super) handled_routes_order: VecDeque<String>,
    /// Active local Dialog ID -> `(link, remote Dialog ID)`.
    pub(super) dialogs: LocalHandles,
    /// Recently completed local Dialog IDs (bounded FIFO) so repeated answers
    /// return `dialog_already_handled` even after `dialogs` is pruned.
    pub(super) handled_dialogs: BTreeSet<String>,
    pub(super) handled_dialogs_order: VecDeque<String>,
    /// Active local CDP Session ID -> `(link, remote CDP Session ID)`.
    pub(super) cdp_sessions: LocalHandles,
    /// Active local Lent endpoint ID -> `(link, generation, remote Lent endpoint ID)`.
    pub(super) lends: LocalLends,
    /// Reverse maps `(link_id, remote_id) -> local_id` kept until Run close so
    /// late events, errors, trace lines, warnings, pauses, and cache forgets
    /// translate consistently even after page or Session close.
    pub(super) remote_sessions: BTreeMap<(u64, String), SessionId>,
    pub(super) remote_pages: BTreeMap<(u64, String), PageId>,
    pub(super) remote_routes: RemoteHandles,
    pub(super) remote_dialogs: RemoteHandles,
    pub(super) remote_cdp_sessions: RemoteHandles,
    pub(super) remote_lends: RemoteLends,
    /// Learned blocking-off domains per Run synced across sibling Browser hosts.
    pub(super) blocking_off_domains: BTreeMap<RunId, BTreeSet<String>>,
    /// Work-item lease checks bound to remote handler pages (ADR 0003).
    pub(super) page_leases: BTreeMap<PageId, Arc<dyn LeaseCheck>>,
}

impl RemoteSessions {
    pub(crate) fn new(lease_lookup: HandlerLeaseLookup) -> Self {
        Self {
            state: StdMutex::default(),
            personal: Arc::default(),
            lease_lookup,
        }
    }

    pub(super) fn lock_state(&self) -> MutexGuard<'_, RemoteState> {
        self.state.lock()
    }

    /// Binds a crawl work item's [`LeaseCheck`] to a remote Browser host page
    /// so `page.lend()` reserves its Session and forwards lease time and cuts
    /// over the Browser host link (ADR 0003).
    pub(crate) fn bind_page_lease(&self, page_id: PageId, lease: Arc<dyn LeaseCheck>) {
        self.lock_state().page_leases.insert(page_id, lease);
    }

    /// Resolves any active crawl handler's [`LeaseCheck`] via `lease_lookup`
    /// and binds it to `page_id` on `link` (ADR 0003).
    pub(super) fn bind_lease_if_handler_page(
        &self,
        link: &BrowserHostLink,
        page_id: &PageId,
        opening: PageOpening<'_>,
    ) {
        let session_id = link
            .session_id
            .lock()
            .clone()
            .unwrap_or_else(|| SessionId(String::new()));
        if let Some(lease) = (self.lease_lookup)(&link.run_id, &session_id, opening) {
            self.bind_page_lease(page_id.clone(), lease);
        }
    }

    pub(super) fn drop_page_leases_for_link(&self, link: &Arc<BrowserHostLink>) {
        let mut state = self.lock_state();
        let doomed: Vec<PageId> = state
            .pages
            .iter()
            .filter(|(_, (l, _))| Arc::ptr_eq(l, link))
            .map(|(pid, _)| pid.clone())
            .collect();
        for pid in doomed {
            state.page_leases.remove(&pid);
        }
    }

    pub(super) fn alloc_link_id(&self) -> u64 {
        let mut state = self.lock_state();
        state.next_link_id = state.next_link_id.saturating_add(1);
        state.next_link_id
    }

    /// Domains already learned blocking-off for `run_id` by sibling Browser hosts.
    pub(super) fn blocking_off_domains(&self, run_id: &RunId) -> Vec<String> {
        self.lock_state()
            .blocking_off_domains
            .get(run_id)
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Records a learned blocking-off domain from `source_link_id` and
    /// broadcasts it to all sibling links of `run_id` asynchronously so the
    /// caller's `LinkReader` never blocks on sibling backpressure.
    pub(super) fn record_blocking_off_learned(
        &self,
        run_id: &RunId,
        domain: &str,
        source_link_id: u64,
        tasks: &TaskStarter,
    ) {
        let targets = {
            let mut state = self.lock_state();
            let set = state
                .blocking_off_domains
                .entry(run_id.clone())
                .or_default();
            if set.len() >= MAX_BLOCKING_OFF_DOMAINS_PER_RUN || !set.insert(domain.to_owned()) {
                return;
            }
            state
                .run_links
                .get(run_id)
                .map(|links| {
                    links
                        .iter()
                        .filter(|l| l.link_id != source_link_id)
                        .filter_map(|l| l.current_outgoing())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        };
        if targets.is_empty() {
            return;
        }
        let payload = json!({
            "run_id": run_id.as_str(),
            "domains": [domain],
        });
        let bytes = wire::notification_line(BLOCKING_OFF_LEARNED_NOTIFICATION, &payload);
        tasks.spawn(async move {
            for outgoing in targets {
                let _ = outgoing.send(Outbound::Bytes(bytes.clone())).await;
            }
        });
    }

    /// Marks `pid` closed after a remote `page.close` event arrives (including
    /// after `page.close { run_before_unload: true }` completes).
    pub(super) fn mark_page_closed(&self, pid: &PageId, run_id: &RunId) {
        let mut state = self.lock_state();
        state.page_leases.remove(pid);
        if state.pages.remove(pid).is_some() {
            state.closed_pages.insert(pid.clone(), run_id.clone());
        }
    }

    /// Translates remote IDs in an incoming event's `data`, interning any newly
    /// announced `page_id` or `session_id` (popups, `session.page`) and
    /// propagating any work-item lease to announced/popup pages before the
    /// event is published.
    pub(super) fn translate_event_data(&self, link: &Arc<BrowserHostLink>, data: &mut Value) {
        {
            let mut state = self.lock_state();
            state.translate_event_object(link, data);
        }
        let opener_lease = if let Some(page_id) = data.get("page_id").and_then(Value::as_str) {
            let pid = PageId(page_id.to_owned());
            let existing = self.lock_state().page_leases.get(&pid).cloned();
            if existing.is_none() {
                self.bind_lease_if_handler_page(link, &pid, PageOpening::Program);
                self.lock_state().page_leases.get(&pid).cloned()
            } else {
                existing
            }
        } else {
            None
        };
        if let Some(popup_id) = data
            .get("popup")
            .and_then(|popup| popup.get("page_id"))
            .and_then(Value::as_str)
        {
            let popup_pid = PageId(popup_id.to_owned());
            if let Some(lease) = opener_lease {
                self.bind_page_lease(popup_pid, lease);
            } else {
                self.bind_lease_if_handler_page(link, &popup_pid, PageOpening::Program);
            }
        }
    }

    /// Translates remote IDs in an incoming reverse handler request
    /// (`route.handle`, `dialog.handle`, `session.login`), interning new
    /// `route_id` / `dialog_id` / `page_id` / `session_id` values.
    pub(super) fn translate_handler_params(&self, link: &Arc<BrowserHostLink>, params: &mut Value) {
        let Some(obj) = params.as_object_mut() else {
            return;
        };
        let mut state = self.lock_state();
        if let Some(remote_rid) = obj
            .get("route_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            let local = state.intern_route(link, &remote_rid);
            obj.insert("route_id".to_owned(), Value::String(local));
        }
        if let Some(remote_did) = obj
            .get("dialog_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            let local = state.intern_dialog(link, &remote_did);
            obj.insert("dialog_id".to_owned(), Value::String(local));
        }
        if let Some(remote_pid) = obj
            .get("page_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            let local = state.intern_page(link, &remote_pid);
            obj.insert("page_id".to_owned(), Value::String(local.0));
        }
        if let Some(remote_sid) = obj
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            let (local, _) = state.intern_session(link, &remote_sid);
            obj.insert("session_id".to_owned(), Value::String(local.0));
        }
    }

    /// Translates known remote IDs inside one mirrored `$/run_trace` JSON line.
    pub(super) fn translate_trace_line(&self, link_id: u64, line: &str) -> String {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let Ok(mut value) = serde_json::from_str::<Value>(trimmed) else {
            return line.to_owned();
        };
        let Some(obj) = value.as_object_mut() else {
            return line.to_owned();
        };
        let changed = {
            let state = self.lock_state();
            state.translate_known_object_ids(link_id, obj, true)
        };
        if !changed {
            return line.to_owned();
        }
        match serde_json::to_string(&value) {
            Ok(mut out) => {
                if line.ends_with('\n') {
                    out.push('\n');
                }
                out
            }
            Err(_) => line.to_owned(),
        }
    }

    /// Translates remote Session/Page IDs in a mirrored [`RunWarning`].
    pub(super) fn translate_run_warning(&self, link_id: u64, warning: &mut RunWarning) {
        let state = self.lock_state();
        for sid in &mut warning.sessions {
            if let Some(local) = state.remote_sessions.get(&(link_id, sid.clone())) {
                sid.clone_from(&local.0);
            }
        }
        state.replace_known_ids_in_text(link_id, &mut warning.message);
    }

    /// Translates remote Session/Page IDs in a mirrored [`HumanPause`].
    pub(super) fn translate_human_pause(&self, link_id: u64, pause: &mut HumanPause) {
        let state = self.lock_state();
        if !pause.session.is_empty()
            && let Some(local) = state.remote_sessions.get(&(link_id, pause.session.clone()))
        {
            pause.session.clone_from(&local.0);
        }
        if !pause.page.is_empty()
            && let Some(local) = state.remote_pages.get(&(link_id, pause.page.clone()))
        {
            pause.page.clone_from(&local.0);
        }
    }

    /// Translates remote IDs in a Browser host JSON-RPC [`ErrorObject`].
    pub(super) fn translate_error_object(&self, link_id: u64, error: &mut ErrorObject) {
        let state = self.lock_state();
        state.translate_known_object_ids(link_id, &mut error.data.details, false);
        state.replace_known_ids_in_text(link_id, &mut error.message);
    }

    /// Translates a Session ID carried on a reverse `$/cache_*` request into
    /// the driving engine's local `SessionId`, accepting only a Session owned by
    /// `link_id` (either its remote ID in `remote_sessions` or its own local
    /// `SessionId` when `$/cache_revalidate` round-trips a `Stale` entry).
    pub(super) fn translate_session_for_cache(
        &self,
        link_id: u64,
        own_session: Option<&SessionId>,
        session_id: &str,
    ) -> Option<SessionId> {
        let state = self.lock_state();
        if let Some(local) = state.remote_sessions.get(&(link_id, session_id.to_owned())) {
            return Some(local.clone());
        }
        if let Some(own) = own_session
            && own.0 == session_id
        {
            return Some(own.clone());
        }
        None
    }

    /// The link of `run_id`'s default Session, which its `run.new_page`
    /// calls go over: connected to `config`'s Browser host on first call, or
    /// `closed` once closed.
    pub(super) async fn default_link(
        self: &Arc<Self>,
        run_id: &RunId,
        run: &RunParts,
        config: &BrowserHostSetting,
        context: &CallContext,
    ) -> Result<Arc<BrowserHostLink>, CallError> {
        match self.lock_state().default_sessions.get(run_id) {
            Some(DefaultSession::Open(link)) => return Ok(Arc::clone(link)),
            Some(DefaultSession::Closed(sid)) => {
                return Err(default_session_closed_error(run_id, sid));
            }
            None => {}
        }
        let link = self.connect_for_run(run, config, context).await?;
        let duplicate = {
            let mut state = self.lock_state();
            match state.default_sessions.get(run_id) {
                Some(DefaultSession::Open(existing)) => Some(Ok(Arc::clone(existing))),
                Some(DefaultSession::Closed(sid)) => {
                    Some(Err(default_session_closed_error(run_id, sid)))
                }
                None => {
                    state
                        .default_sessions
                        .insert(run_id.clone(), DefaultSession::Open(Arc::clone(&link)));
                    None
                }
            }
        };
        if let Some(outcome) = duplicate {
            {
                let mut state = self.lock_state();
                if let Some(links) = state.run_links.get_mut(run_id) {
                    links.retain(|l| !Arc::ptr_eq(l, &link));
                }
            }
            link.finish_and_close().await;
            return outcome;
        }
        Ok(link)
    }

    /// Interns and translates the Session and/or Page IDs returned by
    /// `run.new_session` or `run.new_page`, returning the newly minted
    /// Session position (if a new Session was opened) and local `PageId`.
    pub(super) async fn register_and_translate_opened(
        &self,
        result: &mut Value,
        link: &Arc<BrowserHostLink>,
        opening: PageOpening<'_>,
    ) -> (Option<u32>, Option<PageId>) {
        if !self
            .lock_state()
            .next_session_position
            .contains_key(&link.run_id)
        {
            let max_pos = link
                .run_state
                .read(crate::sessions::max_session_position)
                .await
                .unwrap_or(0);
            self.lock_state()
                .next_session_position
                .entry(link.run_id.clone())
                .or_insert(max_pos);
        }
        let (new_position, local_page) = {
            let mut state = self.lock_state();
            let mut new_position = None;
            let mut local_page = None;
            if let Some(obj) = result.as_object_mut() {
                if let Some(remote_sid) = obj
                    .get("session_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                {
                    let (local_sid, minted_pos) = state.intern_session(link, &remote_sid);
                    obj.insert("session_id".to_owned(), Value::String(local_sid.0));
                    new_position = minted_pos;
                }
                if let Some(remote_pid) = obj
                    .get("page_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                {
                    let local_pid = state.intern_page(link, &remote_pid);
                    obj.insert("page_id".to_owned(), Value::String(local_pid.0.clone()));
                    local_page = Some(local_pid);
                }
            }
            (new_position, local_page)
        };
        if let Some(ref page_id) = local_page {
            self.bind_lease_if_handler_page(link, page_id, opening);
        }
        link.tracker.set_lifecycle(SessionState::Open).await;
        (new_position, local_page)
    }

    /// The `RunId` that owns a remote `page_id`, if any (for `RunOfCall`).
    pub(crate) fn page_run(&self, page_id: &PageId) -> Option<RunId> {
        self.lock_state()
            .pages
            .get(page_id)
            .map(|(link, _)| link.run_id.clone())
    }

    /// Refuses a remote `page.goto` whose URL fails shared-host navigation egress
    /// before forwarding it over the Browser host link.
    fn refuse_remote_goto(
        operation_name: &str,
        parsed: &Value,
        context: &CallContext,
        run_identity: &RunIdentity,
    ) -> Option<CallError> {
        if operation_name != PAGE_GOTO.name {
            return None;
        }
        let url = parsed.get("url").and_then(Value::as_str)?;
        let navigator = egress::Navigator {
            accounts: true,
            ..context.navigator(run_identity)
        };
        egress::navigation(url, navigator)
            .err()
            .map(|refused| refused.error())
    }

    fn handler_registration(
        operation: &'static Operation,
        context: &CallContext,
    ) -> Option<(RequestId, Client)> {
        matches!(
            operation.name,
            name if name == PAGE_ROUTE.name
                || name == SESSION_ROUTE.name
                || name == PAGE_ON_DIALOG.name
                || name == SESSION_ON_LOGIN.name
        )
        .then(|| (context.id(), context.client().clone()))
    }

    /// Returns a `Guard` that routes any page/Session operation targeting a
    /// Browser host Session over its `BrowserHostLink` as one JSON-RPC message.
    ///
    /// Outbound calls are enqueued synchronously in strict JSON-RPC arrival
    /// order before returning the future so concurrent calls (`page.route`
    /// followed by `page.goto`, or repeated `route.*` answers) reach the
    /// Browser host in the exact order the program sent them.
    pub(crate) fn guard(self: &Arc<Self>) -> Guard {
        let remote = Arc::clone(self);
        Arc::new(move |operation, params, _read, context| {
            let state = remote.lock_state();
            if state.is_empty() {
                return None;
            }
            let mut parsed: Value = serde_json::from_str(params.json()).ok()?;
            let key = RouteKey::extract(&parsed)?;
            if !state.matches(&key) {
                return None;
            }
            if let Some(reply) = state.closed_or_handled_reply(operation, &key, context) {
                return Some(reply);
            }
            let link = state.lookup(&key)?;
            let run_before_unload = parsed
                .get("run_before_unload")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let page_attempt: Option<PageAttempt> = (operation.name == SESSION_NEW_PAGE.name)
                .then(|| parsed.get("attempt"))
                .flatten()
                .and_then(|v| serde_json::from_value(v.clone()).ok());
            if operation.name == SESSION_SAVE_IDENTITY.name
                && let Some(name) = parsed.get("name").and_then(Value::as_str)
            {
                *link.allowed_saved_identity.lock() = Some(name.to_owned());
            }
            let lend_generation = match &key {
                RouteKey::Lend(eid) => state.lends.get(&eid.0).map(|(_, g, _)| *g),
                _ => None,
            };
            state.translate_outbound(link.link_id, &mut parsed);
            drop(state);

            if let Some(error) =
                Self::refuse_remote_goto(operation.name, &parsed, context, &link.run_identity)
            {
                return Some(Box::pin(std::future::ready(Err(error))));
            }
            if operation.cancellable && context.is_cancelled() {
                return Some(Box::pin(async { Err(cancelled_by_client()) }));
            }

            let is_streaming = context.try_stream().is_some();
            let handler = Self::handler_registration(operation, context);
            let needs_deferred_enqueue = operation.name == SESSION_NEW_PAGE.name
                || operation.name == PAGE_LEND.name
                || (lend_generation.is_none()
                    && link.tracker.kind() == HostKind::Personal
                    && link.current_outgoing().is_none());
            if needs_deferred_enqueue {
                return Some(Box::pin(Arc::clone(&remote).deferred_forward(
                    operation,
                    key,
                    link,
                    parsed,
                    handler,
                    is_streaming,
                    run_before_unload,
                    page_attempt,
                    context.clone(),
                )));
            }

            let enqueued = link.enqueue_call_for_generation(
                operation.name,
                parsed,
                true,
                handler,
                is_streaming,
                lend_generation,
            );
            let remote = Arc::clone(&remote);
            let context = context.clone();
            Some(Box::pin(async move {
                remote
                    .finish_forwarded(
                        operation,
                        key,
                        link,
                        enqueued?,
                        is_streaming,
                        run_before_unload,
                        None,
                        page_attempt,
                        None,
                        None,
                        None,
                        None,
                        context,
                    )
                    .await
            }))
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "forwards a deferred Browser host call after offline wait, page permit, and attach lease reservation"
    )]
    pub(super) async fn deferred_forward(
        self: Arc<Self>,
        operation: &'static Operation,
        key: RouteKey,
        link: Arc<BrowserHostLink>,
        parsed: Value,
        handler: Option<(RequestId, Client)>,
        is_streaming: bool,
        run_before_unload: bool,
        page_attempt: Option<PageAttempt>,
        context: CallContext,
    ) -> Result<Answered, CallError> {
        link.wait_if_offline(&context).await?;
        let permit = if operation.name == SESSION_NEW_PAGE.name {
            link.admit_new_page(&context).await?
        } else {
            None
        };
        if operation.cancellable && context.is_cancelled() {
            return Err(cancelled_by_client());
        }
        let (lent_page_id, reservation, signal_rx, mut pending_grant) = if operation.name
            == PAGE_LEND.name
            && let RouteKey::Page(ref pid) = key
        {
            match self.reserve_remote_lend(&link, pid, &context).await? {
                Some(reserved) => (
                    Some(pid.0.clone()),
                    Some(reserved.reservation),
                    Some(reserved.signal_rx),
                    Some(reserved.pending_grant),
                ),
                None => (Some(pid.0.clone()), None, None, None),
            }
        } else {
            (None, None, None, None)
        };
        if operation.cancellable && context.is_cancelled() {
            if let Some(grant) = pending_grant.take() {
                grant.revoke().await;
            }
            return Err(cancelled_by_client());
        }
        let enqueued = match link.enqueue_call(operation.name, parsed, true, handler, is_streaming)
        {
            Ok(enqueued) => enqueued,
            Err(error) => {
                if let Some(grant) = pending_grant.take() {
                    grant.revoke().await;
                }
                return Err(error);
            }
        };
        self.finish_forwarded(
            operation,
            key,
            link,
            enqueued,
            is_streaming,
            run_before_unload,
            permit,
            page_attempt,
            lent_page_id,
            reservation,
            signal_rx,
            pending_grant,
            context,
        )
        .await
    }

    pub(super) async fn reserve_remote_lend(
        &self,
        link: &Arc<BrowserHostLink>,
        pid: &PageId,
        context: &CallContext,
    ) -> Result<Option<ReservedRemoteLend>, CallError> {
        let (lease, remote_pid) = {
            let state = self.lock_state();
            let Some(lease) = state.page_leases.get(pid).cloned() else {
                return Ok(None);
            };
            let remote_pid = state
                .pages
                .get(pid)
                .map_or_else(|| pid.0.clone(), |(_, r)| r.0.clone());
            (lease, remote_pid)
        };
        if let Err(ended) = lease.check() {
            return Err(remote_attach_ended_error(&lease, ended, None));
        }
        let sid = link
            .session_id
            .lock()
            .as_ref()
            .map_or_else(String::new, |s| s.0.clone());
        let Some(res) = lease.reserve_session_for_attach(&sid).await? else {
            return Ok(None);
        };
        if context.is_cancelled() {
            return Err(cancelled_by_client());
        }
        if let Err(ended) = lease.check() {
            return Err(remote_attach_ended_error(
                &lease,
                ended,
                Some(&res.work_item_id),
            ));
        }
        let mut signal_rx = res.signal.clone();
        let remaining_ms = match *signal_rx.borrow_and_update() {
            AttachLeaseSignal::Active { remaining } => {
                u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX)
            }
            AttachLeaseSignal::Ended(end_reason) => {
                return Err(remote_attach_ended_from_signal(
                    &lease,
                    end_reason,
                    &res.work_item_id,
                ));
            }
        };
        let grant_id = link.next_attach_grant_id();
        let pending_grant = PendingAttachGrant::new(Arc::clone(link), remote_pid.clone(), grant_id);
        link.send_attach_lease(&AttachLeaseNotice::Grant {
            page_id: remote_pid,
            work_item_id: res.work_item_id.clone(),
            remaining_ms,
            grant_id: Some(grant_id),
        })
        .await;
        Ok(Some(ReservedRemoteLend {
            reservation: res,
            signal_rx,
            pending_grant,
        }))
    }

    pub(super) async fn connect_for_run(
        self: &Arc<Self>,
        run: &RunParts,
        config: &BrowserHostSetting,
        context: &CallContext,
    ) -> Result<Arc<BrowserHostLink>, CallError> {
        let parsed_addr = BrowserHostAddress::parse(&config.address).map_err(unreachable_error)?;
        if parsed_addr.tls {
            return Err(CallError::new(
                &CAPABILITY_UNAVAILABLE,
                "TLS client connections to a remote Browser host (`wss://`) are not built yet; use loopback until area 4 brings TLS",
                &CapabilityUnavailableDetails {
                    key: BROWSER_HOST.name.to_owned(),
                    layer: SettingsLayer::Run,
                    kind: "tls".to_owned(),
                    fix: "Run the Browser host on loopback (e.g. `127.0.0.1:0`) or tunnel over loopback.".to_owned(),
                },
            ));
        }
        let socket_addr = parsed_addr
            .loopback_socket_addr()
            .ok_or_else(|| unreachable_error("Browser host address must resolve to loopback"))?;
        let token = resolve_token(run, config).await?;
        let remote_settings = forwardable_settings(run.identity.settings());
        let run_id = run.identity.id().clone();
        let engine = context.engine().clone();
        let link_id = self.alloc_link_id();

        let link = match config.effective_mode() {
            BrowserHostMode::Hosted => {
                let connection = transport::connect_daemon(&DaemonEndpoint::Tcp(socket_addr))
                    .await
                    .map_err(|error| {
                        unreachable_error(format!(
                            "could not connect to Browser host at `{}`: {error}",
                            config.address
                        ))
                    })?;
                BrowserHostLink::open_hosted(
                    link_id,
                    connection,
                    token,
                    context.identity().product_version.clone(),
                    run,
                    remote_settings,
                    context.events().clone(),
                    engine,
                    Arc::clone(self),
                )
                .await?
            }
            BrowserHostMode::Personal => {
                self.accept_personal_for_run(
                    link_id,
                    socket_addr,
                    token,
                    run,
                    remote_settings,
                    engine,
                    context,
                )
                .await?
            }
        };

        let first_for_run = {
            let mut state = self.lock_state();
            let entry = state.run_links.entry(run_id.clone()).or_default();
            let first = entry.is_empty();
            entry.push(Arc::clone(&link));
            first
        };
        if first_for_run {
            let remote = Arc::clone(self);
            let run_owner = run.identity.owner().clone();
            let cleanup_run_id = run_id;
            run.identity.owner().spawn(async move {
                run_owner.cancelled().await;
                remote.close_run(&cleanup_run_id).await;
            });
        }
        Ok(link)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "binds personal Browser host listener and initializes link from Run/engine handles"
    )]
    pub(super) async fn accept_personal_for_run(
        self: &Arc<Self>,
        link_id: u64,
        socket_addr: std::net::SocketAddr,
        token: String,
        run: &RunParts,
        remote_settings: Map<String, Value>,
        engine: EngineContext,
        context: &CallContext,
    ) -> Result<Arc<BrowserHostLink>, CallError> {
        let (mut rx, waiter_guard) = self
            .personal
            .register(
                socket_addr,
                token,
                context.identity().clone(),
                run.identity.owner(),
            )
            .await?;
        let wait_bound = Deadline::of_resolved(
            run.identity.settings().map(RunSettings::resolved),
            &TIMEOUT_HUMAN_PAUSE,
        )
        .duration();
        let first = tokio::select! {
            biased;
            () = context.cancelled() => {
                return Err(unreachable_error(
                    "cancelled while waiting for personal Browser host (`browser-host --connect`) to connect",
                ));
            }
            accepted = tokio::time::timeout(wait_bound, rx.recv()) => match accepted {
                Ok(Some(host)) => host,
                Ok(None) => return Err(unreachable_error("personal Browser host listener stopped")),
                Err(_) => return Err(unreachable_error(
                    "timed out waiting for personal Browser host (`browser-host --connect`) to connect",
                )),
            }
        };
        BrowserHostLink::open_personal(
            link_id,
            first,
            rx,
            waiter_guard,
            run,
            remote_settings,
            context.events().clone(),
            engine,
            Arc::clone(self),
        )
        .await
    }

    pub(super) async fn close_run(&self, run_id: &RunId) {
        let (links, link_ids) = {
            let mut state = self.lock_state();
            state.default_sessions.remove(run_id);
            state.next_session_position.remove(run_id);
            state.blocking_off_domains.remove(run_id);
            let links = state.run_links.remove(run_id).unwrap_or_default();
            let link_ids: BTreeSet<u64> = links.iter().map(|l| l.link_id).collect();
            let state = &mut *state;
            state.sessions.retain(|_, (l, _)| &l.run_id != run_id);
            state.closed_sessions.retain(|_, owner| owner != run_id);
            state.pages.retain(|_, (l, _)| &l.run_id != run_id);
            state
                .page_leases
                .retain(|pid, _| state.pages.contains_key(pid));
            state.closed_pages.retain(|_, owner| owner != run_id);
            state.routes.retain(|_, (l, _)| &l.run_id != run_id);
            state.dialogs.retain(|_, (l, _)| &l.run_id != run_id);
            state.cdp_sessions.retain(|_, (l, _)| &l.run_id != run_id);
            state.lends.retain(|_, (l, _, _)| &l.run_id != run_id);
            (links, link_ids)
        };
        for link in links {
            link.finish_and_close().await;
        }
        if !link_ids.is_empty() {
            self.lock_state().prune_remote_maps(&link_ids);
        }
    }
}
