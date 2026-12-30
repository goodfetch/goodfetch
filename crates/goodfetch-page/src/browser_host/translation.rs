//! Remote handle interning, route-key extraction, and per-link ID translation
//! for [`RemoteState`].

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use goodfetch_engine::{Answered, CallContext, CallError};
use goodfetch_protocol::catalog::Operation;
use goodfetch_protocol::page::dialog::DIALOG_ALREADY_HANDLED;
use goodfetch_protocol::page::lend::CdpEndpointId;
use goodfetch_protocol::page::route::ROUTE_ALREADY_HANDLED;
use goodfetch_protocol::page::session::{SESSION_CLOSE, SessionClosed};
use goodfetch_protocol::page::session_pages::{PAGE_CLOSE, PageClosed};
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::run::RunId;
use serde_json::{Map, Value, json};

use crate::errors::{Closed, closed};

use super::calls::TransportGeneration;
use super::remote_sessions::{
    LocalHandles, RemoteDownloadKey, RemoteDownloadSlot, RemoteHandles, RemoteState,
};
use super::{BrowserHostLink, MAX_HANDLED_EPHEMERAL_IDS, MAX_REMOTE_EPHEMERAL_IDS};

pub(super) const CDP_ENDPOINT_FIELD: &str = "cdp_endpoint_id";

pub(super) fn default_session_closed_error(run_id: &RunId, sid: &SessionId) -> CallError {
    closed(
        Closed::Session(sid),
        format!(
            "the default Session of the Run `{run_id}` is closed: open a Session of its own with `run.new_session`"
        ),
    )
}

pub(super) fn session_position(session: &SessionId) -> Option<u32> {
    let (_, pos) = session.0.rsplit_once(".session-")?;
    if pos.is_empty() || !pos.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    pos.parse().ok()
}

/// How an incoming page operation identifies its target Session/link.
pub(super) enum RouteKey {
    Session(SessionId),
    Page(PageId),
    Route(String),
    Dialog(String),
    CdpSession(String),
    Lend(CdpEndpointId),
}

impl RouteKey {
    pub(super) fn extract(params: &Value) -> Option<Self> {
        if let Some(sid) = params.get("session_id").and_then(Value::as_str) {
            return Some(Self::Session(SessionId(sid.to_owned())));
        }
        if let Some(pid) = params.get("page_id").and_then(Value::as_str).or_else(|| {
            params
                .get("locator")
                .and_then(|l| l.get("page_id"))
                .and_then(Value::as_str)
        }) {
            return Some(Self::Page(PageId(pid.to_owned())));
        }
        if let Some(rid) = params.get("route_id").and_then(Value::as_str) {
            return Some(Self::Route(rid.to_owned()));
        }
        if let Some(did) = params.get("dialog_id").and_then(Value::as_str) {
            return Some(Self::Dialog(did.to_owned()));
        }
        if let Some(cid) = params.get("cdp_session_id").and_then(Value::as_str) {
            return Some(Self::CdpSession(cid.to_owned()));
        }
        params
            .get(CDP_ENDPOINT_FIELD)
            .and_then(Value::as_str)
            .map(|id| Self::Lend(CdpEndpointId(id.to_owned())))
    }
}

pub(super) type GuardFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Answered, CallError>> + Send>>;

impl RemoteState {
    pub(super) fn is_empty(&self) -> bool {
        self.sessions.is_empty()
            && self.closed_sessions.is_empty()
            && self.pages.is_empty()
            && self.closed_pages.is_empty()
            && self.routes.is_empty()
            && self.handled_routes.is_empty()
            && self.dialogs.is_empty()
            && self.handled_dialogs.is_empty()
            && self.cdp_sessions.is_empty()
            && self.lends.is_empty()
    }

    pub(super) fn matches(&self, key: &RouteKey) -> bool {
        match key {
            RouteKey::Session(sid) => {
                self.sessions.contains_key(sid) || self.closed_sessions.contains_key(sid)
            }
            RouteKey::Page(pid) => {
                self.pages.contains_key(pid) || self.closed_pages.contains_key(pid)
            }
            RouteKey::Route(rid) => {
                self.routes.contains_key(rid) || self.handled_routes.contains(rid)
            }
            RouteKey::Dialog(did) => {
                self.dialogs.contains_key(did) || self.handled_dialogs.contains(did)
            }
            RouteKey::CdpSession(cid) => self.cdp_sessions.contains_key(cid),
            RouteKey::Lend(eid) => self.lends.contains_key(&eid.0),
        }
    }

    pub(super) fn prune_remote_maps(&mut self, link_ids: &BTreeSet<u64>) {
        self.remote_sessions
            .retain(|(lid, _), _| !link_ids.contains(lid));
        self.remote_pages
            .retain(|(lid, _), _| !link_ids.contains(lid));
        self.remote_routes
            .retain(|(lid, _), _| !link_ids.contains(lid));
        self.remote_dialogs
            .retain(|(lid, _), _| !link_ids.contains(lid));
        self.remote_cdp_sessions
            .retain(|(lid, _), _| !link_ids.contains(lid));
        self.remote_lends
            .retain(|(lid, _, _), _| !link_ids.contains(lid));
        self.remote_downloads
            .retain(|(lid, _, _), _| !link_ids.contains(lid));
        self.remote_download_ids
            .retain(|(lid, _, _), _| !link_ids.contains(lid));
        self.remote_downloads_order
            .retain(|lid, _| !link_ids.contains(lid));
    }

    pub(super) fn record_handled_route(&mut self, rid: String) {
        if self.handled_routes.insert(rid.clone()) {
            self.handled_routes_order.push_back(rid);
            while self.handled_routes_order.len() > MAX_HANDLED_EPHEMERAL_IDS {
                if let Some(oldest) = self.handled_routes_order.pop_front() {
                    self.handled_routes.remove(&oldest);
                }
            }
        }
    }

    pub(super) fn record_handled_dialog(&mut self, did: String) {
        if self.handled_dialogs.insert(did.clone()) {
            self.handled_dialogs_order.push_back(did);
            while self.handled_dialogs_order.len() > MAX_HANDLED_EPHEMERAL_IDS {
                if let Some(oldest) = self.handled_dialogs_order.pop_front() {
                    self.handled_dialogs.remove(&oldest);
                }
            }
        }
    }

    pub(super) fn cap_remote_ephemeral(map: &mut BTreeMap<(u64, String), String>, link_id: u64) {
        let count = map
            .range((link_id, String::new())..)
            .take_while(|((lid, _), _)| *lid == link_id)
            .count();
        if count >= MAX_REMOTE_EPHEMERAL_IDS
            && let Some(oldest_key) = map
                .range((link_id, String::new())..)
                .take_while(|((lid, _), _)| *lid == link_id)
                .map(|(k, _)| k.clone())
                .next()
        {
            map.remove(&oldest_key);
        }
    }

    /// Ensures `link_id` has room for one more entry in `remote_downloads`
    /// (capped at `MAX_REMOTE_EPHEMERAL_IDS`), evicting the oldest settled
    /// (non-`Pending`) entries in FIFO insertion order. Returns `false` if all
    /// tracked entries for `link_id` are still `Pending`.
    pub(super) fn make_room_for_remote_download(&mut self, link_id: u64) -> bool {
        let Some(queue) = self.remote_downloads_order.get_mut(&link_id) else {
            return true;
        };
        while queue.len() >= MAX_REMOTE_EPHEMERAL_IDS {
            let Some(idx) = queue.iter().position(|(remote_id, generation)| {
                let key = (link_id, remote_id.clone(), *generation);
                match self.remote_downloads.get(&key) {
                    None => true,
                    Some(rx) => !matches!(*rx.borrow(), RemoteDownloadSlot::Pending),
                }
            }) else {
                return false;
            };
            if let Some((remote_id, generation)) = queue.remove(idx) {
                let key = (link_id, remote_id, generation);
                self.remote_downloads.remove(&key);
                self.remote_download_ids.remove(&key);
            }
        }
        true
    }

    /// Removes an unsettled remote download entry from `remote_downloads`,
    /// `remote_download_ids`, and its per-link FIFO order queue.
    pub(super) fn remove_pending_remote_download(&mut self, key: &RemoteDownloadKey) {
        self.remote_downloads.remove(key);
        self.remote_download_ids.remove(key);
        let (link_id, remote_id, generation) = key;
        if let Some(queue) = self.remote_downloads_order.get_mut(link_id) {
            if let Some(idx) = queue
                .iter()
                .rposition(|(rid, entry_gen)| rid == remote_id && entry_gen == generation)
            {
                queue.remove(idx);
            }
            if queue.is_empty() {
                self.remote_downloads_order.remove(link_id);
            }
        }
    }

    pub(super) fn closed_or_handled_reply(
        &self,
        operation: &'static Operation,
        key: &RouteKey,
        context: &CallContext,
    ) -> Option<GuardFuture> {
        match key {
            RouteKey::Session(sid) if self.closed_sessions.contains_key(sid) => {
                let sid = sid.clone();
                let context = context.clone();
                Some(Box::pin(async move {
                    if operation.name == SESSION_CLOSE.name {
                        return Answered::encode(&context, &SessionClosed {});
                    }
                    Err(closed(
                        Closed::Session(&sid),
                        format!("Session `{}` is closed.", sid.0),
                    ))
                }))
            }
            RouteKey::Page(pid) if self.closed_pages.contains_key(pid) => {
                let pid = pid.clone();
                let context = context.clone();
                Some(Box::pin(async move {
                    if operation.name == PAGE_CLOSE.name {
                        return Answered::encode(&context, &PageClosed {});
                    }
                    Err(closed(
                        Closed::Page(&pid),
                        format!("Page `{}` is closed.", pid.0),
                    ))
                }))
            }
            RouteKey::Route(rid) if self.handled_routes.contains(rid) => {
                let rid = rid.clone();
                Some(Box::pin(async move {
                    Err(CallError::new(
                        &ROUTE_ALREADY_HANDLED,
                        format!("the route's request `{rid}` was already handled"),
                        &json!({ "route_id": rid }),
                    ))
                }))
            }
            RouteKey::Dialog(did) if self.handled_dialogs.contains(did) => {
                let did = did.clone();
                Some(Box::pin(async move {
                    Err(CallError::new(
                        &DIALOG_ALREADY_HANDLED,
                        format!("the dialog `{did}` was already handled"),
                        &json!({ "dialog_id": did }),
                    ))
                }))
            }
            _ => None,
        }
    }

    pub(super) fn lookup(&self, key: &RouteKey) -> Option<Arc<BrowserHostLink>> {
        match key {
            RouteKey::Session(sid) => self.sessions.get(sid).map(|(l, _)| Arc::clone(l)),
            RouteKey::Page(pid) => self.pages.get(pid).map(|(l, _)| Arc::clone(l)),
            RouteKey::Route(rid) => self.routes.get(rid).map(|(l, _)| Arc::clone(l)),
            RouteKey::Dialog(did) => self.dialogs.get(did).map(|(l, _)| Arc::clone(l)),
            RouteKey::CdpSession(cid) => self.cdp_sessions.get(cid).map(|(l, _)| Arc::clone(l)),
            RouteKey::Lend(eid) => self.lends.get(&eid.0).map(|(l, _, _)| Arc::clone(l)),
        }
    }

    pub(super) fn intern_session(
        &mut self,
        link: &Arc<BrowserHostLink>,
        remote_sid: &str,
    ) -> (SessionId, Option<u32>) {
        let key = (link.link_id, remote_sid.to_owned());
        if let Some(local) = self.remote_sessions.get(&key) {
            return (local.clone(), None);
        }
        let pos = self
            .next_session_position
            .entry(link.run_id.clone())
            .or_insert(0);
        *pos = pos.saturating_add(1);
        let position = *pos;
        let local = SessionId(format!("{}.session-{position}", link.run_id));
        self.remote_sessions.insert(key, local.clone());
        self.sessions.insert(
            local.clone(),
            (Arc::clone(link), SessionId(remote_sid.to_owned())),
        );
        *link.session_id.lock() = Some(local.clone());
        (local, Some(position))
    }

    pub(super) fn alloc_page_id(&mut self) -> PageId {
        self.next_page_id = self.next_page_id.saturating_add(1);
        PageId(format!("bh-page-{}", self.next_page_id))
    }

    pub(super) fn alloc_route_id(&mut self) -> String {
        self.next_route_id = self.next_route_id.saturating_add(1);
        format!("bh-route-{}", self.next_route_id)
    }

    pub(super) fn alloc_dialog_id(&mut self) -> String {
        self.next_dialog_id = self.next_dialog_id.saturating_add(1);
        format!("bh-dialog-{}", self.next_dialog_id)
    }

    pub(super) fn alloc_cdp_session_id(&mut self) -> String {
        self.next_cdp_session_id = self.next_cdp_session_id.saturating_add(1);
        format!("bh-cdp-session-{}", self.next_cdp_session_id)
    }

    pub(super) fn alloc_lend_id(&mut self) -> String {
        self.next_lend_id = self.next_lend_id.saturating_add(1);
        format!("bh-cdp-endpoint-{}", self.next_lend_id)
    }

    pub(super) fn intern_page(&mut self, link: &Arc<BrowserHostLink>, remote_pid: &str) -> PageId {
        let key = (link.link_id, remote_pid.to_owned());
        if let Some(local) = self.remote_pages.get(&key) {
            return local.clone();
        }
        let local = self.alloc_page_id();
        self.remote_pages.insert(key, local.clone());
        self.pages.insert(
            local.clone(),
            (Arc::clone(link), PageId(remote_pid.to_owned())),
        );
        local
    }

    pub(super) fn intern_route(&mut self, link: &Arc<BrowserHostLink>, remote_rid: &str) -> String {
        let key = (link.link_id, remote_rid.to_owned());
        if let Some(local) = self.remote_routes.get(&key) {
            return local.clone();
        }
        Self::cap_remote_ephemeral(&mut self.remote_routes, link.link_id);
        let local = self.alloc_route_id();
        self.remote_routes.insert(key, local.clone());
        self.routes
            .insert(local.clone(), (Arc::clone(link), remote_rid.to_owned()));
        local
    }

    pub(super) fn intern_dialog(
        &mut self,
        link: &Arc<BrowserHostLink>,
        remote_did: &str,
    ) -> String {
        let key = (link.link_id, remote_did.to_owned());
        if let Some(local) = self.remote_dialogs.get(&key) {
            return local.clone();
        }
        Self::cap_remote_ephemeral(&mut self.remote_dialogs, link.link_id);
        let local = self.alloc_dialog_id();
        self.remote_dialogs.insert(key, local.clone());
        self.dialogs
            .insert(local.clone(), (Arc::clone(link), remote_did.to_owned()));
        local
    }

    pub(super) fn intern_cdp_session(
        &mut self,
        link: &Arc<BrowserHostLink>,
        remote_cid: &str,
    ) -> String {
        let key = (link.link_id, remote_cid.to_owned());
        if let Some(local) = self.remote_cdp_sessions.get(&key) {
            return local.clone();
        }
        let local = self.alloc_cdp_session_id();
        self.remote_cdp_sessions.insert(key, local.clone());
        self.cdp_sessions
            .insert(local.clone(), (Arc::clone(link), remote_cid.to_owned()));
        local
    }

    pub(super) fn intern_lend(
        &mut self,
        link: &Arc<BrowserHostLink>,
        generation: TransportGeneration,
        remote_eid: &str,
    ) -> String {
        let key = (link.link_id, remote_eid.to_owned(), generation);
        if let Some(local) = self.remote_lends.get(&key) {
            return local.clone();
        }
        let local = self.alloc_lend_id();
        self.remote_lends.insert(key, local.clone());
        self.lends.insert(
            local.clone(),
            (Arc::clone(link), generation, remote_eid.to_owned()),
        );
        local
    }

    /// Each string handle's wire field, active calls and retained reverse
    /// translations for late events, traces and failures.
    fn handle_maps(&self) -> [(&'static str, &LocalHandles, &RemoteHandles); 3] {
        [
            ("route_id", &self.routes, &self.remote_routes),
            ("dialog_id", &self.dialogs, &self.remote_dialogs),
            (
                "cdp_session_id",
                &self.cdp_sessions,
                &self.remote_cdp_sessions,
            ),
        ]
    }

    fn translate_outbound_field(
        obj: &mut Map<String, Value>,
        key: &str,
        link_id: u64,
        lookup: impl FnOnce(&str) -> Option<(u64, String)>,
    ) {
        if let Some(local) = obj.get(key).and_then(Value::as_str)
            && let Some((entry_link_id, remote)) = lookup(local)
            && entry_link_id == link_id
        {
            obj.insert(key.to_owned(), Value::String(remote));
        }
    }

    /// Translates local engine-side IDs in outbound operation `params` to the
    /// target Browser host's remote IDs, translating only IDs owned by `link_id`.
    pub(super) fn translate_outbound(&self, link_id: u64, params: &mut Value) {
        let Some(obj) = params.as_object_mut() else {
            return;
        };
        Self::translate_outbound_field(obj, "session_id", link_id, |sid| {
            self.sessions
                .get(&SessionId(sid.to_owned()))
                .map(|(l, r)| (l.link_id, r.0.clone()))
        });
        Self::translate_outbound_field(obj, "page_id", link_id, |pid| {
            self.pages
                .get(&PageId(pid.to_owned()))
                .map(|(l, r)| (l.link_id, r.0.clone()))
        });
        if let Some(locator) = obj.get_mut("locator").and_then(Value::as_object_mut) {
            Self::translate_outbound_field(locator, "page_id", link_id, |pid| {
                self.pages
                    .get(&PageId(pid.to_owned()))
                    .map(|(l, r)| (l.link_id, r.0.clone()))
            });
        }
        for (field, active, _) in self.handle_maps() {
            Self::translate_outbound_field(obj, field, link_id, |id| {
                active
                    .get(id)
                    .map(|(link, remote)| (link.link_id, remote.clone()))
            });
        }
        Self::translate_outbound_field(obj, CDP_ENDPOINT_FIELD, link_id, |id| {
            self.lends
                .get(id)
                .map(|(link, _, remote)| (link.link_id, remote.clone()))
        });
    }

    /// Translates and interns page/session IDs inside an event payload.
    pub(super) fn translate_event_object(&mut self, link: &Arc<BrowserHostLink>, data: &mut Value) {
        let Some(obj) = data.as_object_mut() else {
            return;
        };
        if let Some(remote_pid) = obj
            .get("page_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            let local = self.intern_page(link, &remote_pid);
            obj.insert("page_id".to_owned(), Value::String(local.0));
        }
        if let Some(remote_sid) = obj
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            let (local, _) = self.intern_session(link, &remote_sid);
            obj.insert("session_id".to_owned(), Value::String(local.0));
        }
        if let Some(popup) = obj.get_mut("popup") {
            self.translate_event_object(link, popup);
        }
        self.translate_known_object_ids(link.link_id, obj, false);
    }

    /// Translates already-known remote IDs in a JSON object without minting new
    /// handles; when `include_short_keys` is true, also translates `"session"`
    /// and `"page"` (used by `$/run_trace` Provenance entries).
    pub(super) fn translate_known_object_ids(
        &self,
        link_id: u64,
        obj: &mut Map<String, Value>,
        include_short_keys: bool,
    ) -> bool {
        let mut changed = false;
        let session_keys: &[&str] = if include_short_keys {
            &["session_id", "session"]
        } else {
            &["session_id"]
        };
        for key in session_keys {
            if let Some(remote) = obj.get(*key).and_then(Value::as_str)
                && let Some(local) = self.remote_sessions.get(&(link_id, remote.to_owned()))
                && local.0 != remote
            {
                obj.insert((*key).to_owned(), Value::String(local.0.clone()));
                changed = true;
            }
        }
        let page_keys: &[&str] = if include_short_keys {
            &["page_id", "page"]
        } else {
            &["page_id"]
        };
        for key in page_keys {
            if let Some(remote) = obj.get(*key).and_then(Value::as_str)
                && let Some(local) = self.remote_pages.get(&(link_id, remote.to_owned()))
                && local.0 != remote
            {
                obj.insert((*key).to_owned(), Value::String(local.0.clone()));
                changed = true;
            }
        }
        for (field, _, known) in self.handle_maps() {
            if let Some(remote) = obj.get(field).and_then(Value::as_str)
                && let Some(local) = known.get(&(link_id, remote.to_owned()))
                && local != remote
            {
                obj.insert(field.to_owned(), Value::String(local.clone()));
                changed = true;
            }
        }
        if let Some(remote) = obj.get("download_id").and_then(Value::as_str)
            && let Some((_, local)) = self
                .remote_download_ids
                .range(
                    (link_id, remote.to_owned(), TransportGeneration(0))
                        ..=(link_id, remote.to_owned(), TransportGeneration(u64::MAX)),
                )
                .next_back()
            && local.0 != remote
        {
            obj.insert("download_id".to_owned(), Value::String(local.0.clone()));
            changed = true;
        }
        if let Some(remote) = obj.get(CDP_ENDPOINT_FIELD).and_then(Value::as_str)
            && let Some((_, local)) = self
                .remote_lends
                .range(
                    (link_id, remote.to_owned(), TransportGeneration(0))
                        ..=(link_id, remote.to_owned(), TransportGeneration(u64::MAX)),
                )
                .next_back()
            && local != remote
        {
            obj.insert(CDP_ENDPOINT_FIELD.to_owned(), Value::String(local.clone()));
            changed = true;
        }
        changed
    }

    pub(super) fn collect_link_id_replacements(&self, link_id: u64) -> BTreeMap<&str, &str> {
        let start = (link_id, String::new());
        let mut replacements: BTreeMap<&str, &str> = BTreeMap::new();
        for ((_, remote), local) in self
            .remote_sessions
            .range(start.clone()..)
            .take_while(|((lid, _), _)| *lid == link_id)
        {
            if !remote.is_empty() && remote != &local.0 {
                replacements.insert(remote.as_str(), local.0.as_str());
            }
        }
        for ((_, remote), local) in self
            .remote_pages
            .range(start.clone()..)
            .take_while(|((lid, _), _)| *lid == link_id)
        {
            if !remote.is_empty() && remote != &local.0 {
                replacements.insert(remote.as_str(), local.0.as_str());
            }
        }
        for (_, _, map) in self.handle_maps() {
            for ((_, remote), local) in map
                .range(start.clone()..)
                .take_while(|((lid, _), _)| *lid == link_id)
            {
                if !remote.is_empty() && remote != local {
                    replacements.insert(remote.as_str(), local.as_str());
                }
            }
        }
        for ((_, remote, _), local) in self
            .remote_download_ids
            .range((link_id, String::new(), TransportGeneration(0))..)
            .take_while(|((lid, _, _), _)| *lid == link_id)
        {
            if !remote.is_empty() && remote != &local.0 {
                replacements.insert(remote.as_str(), local.0.as_str());
            }
        }
        for ((_, remote, _), local) in self
            .remote_lends
            .range((link_id, String::new(), TransportGeneration(0))..)
            .take_while(|((lid, _, _), _)| *lid == link_id)
        {
            if !remote.is_empty() && remote != local {
                replacements.insert(remote.as_str(), local.as_str());
            }
        }
        replacements
    }

    pub(super) fn replace_known_ids_in_text(&self, link_id: u64, text: &mut String) {
        let replacements = self.collect_link_id_replacements(link_id);
        if replacements.is_empty() {
            return;
        }
        let is_id_byte = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
        let bytes = text.as_bytes();
        let mut out = String::with_capacity(text.len());
        let mut i = 0;
        let mut changed = false;
        while i < bytes.len() {
            if !is_id_byte(bytes[i]) {
                let start_non = i;
                while i < bytes.len() && !is_id_byte(bytes[i]) {
                    i += 1;
                }
                out.push_str(&text[start_non..i]);
                continue;
            }
            let mut j = i;
            while j < bytes.len() && is_id_byte(bytes[j]) {
                j += 1;
            }
            let mut j2 = j;
            if j2 < bytes.len() && bytes[j2] == b'.' {
                while j2 < bytes.len() && (is_id_byte(bytes[j2]) || bytes[j2] == b'.') {
                    j2 += 1;
                }
                while j2 > j && bytes[j2 - 1] == b'.' {
                    j2 -= 1;
                }
            }
            if j2 > j
                && let Some(local) = replacements.get(&text[i..j2])
            {
                out.push_str(local);
                changed = true;
                i = j2;
            } else if let Some(local) = replacements.get(&text[i..j]) {
                out.push_str(local);
                changed = true;
                i = j;
            } else {
                out.push_str(&text[i..j]);
                i = j;
            }
        }
        if changed {
            *text = out;
        }
    }
}
