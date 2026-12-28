//! Forwarded Browser host call result recording and ID interning.

use std::sync::Arc;

use goodfetch_engine::governor::Permit;
use goodfetch_protocol::catalog::Operation;
use goodfetch_protocol::page::PageId;
use goodfetch_protocol::page::cdp_session::{CDP_SESSION_CLOSE, PAGE_NEW_CDP_SESSION};
use goodfetch_protocol::page::dialog::{DIALOG_ACCEPT, DIALOG_DISMISS};
use goodfetch_protocol::page::lend::{CDP_ENDPOINT_CLOSE, PAGE_LEND};
use goodfetch_protocol::page::route::{ROUTE_ABORT, ROUTE_CONTINUE, ROUTE_FALLBACK, ROUTE_FULFILL};
use goodfetch_protocol::page::session::SESSION_NEW_PAGE;
use goodfetch_protocol::page::session_pages::{PAGE_CLOSE, SESSION_PAGES};
use serde_json::Value;

use super::{RemoteSessions, RemoteState};
use crate::browser_host::BrowserHostLink;
use crate::browser_host::translation::RouteKey;

impl RemoteSessions {
    pub(in crate::browser_host) fn record_forwarded_result(
        &self,
        operation: &'static Operation,
        key: &RouteKey,
        link: &Arc<BrowserHostLink>,
        run_before_unload: bool,
        page_permit: Option<Permit>,
        result: &mut Value,
    ) -> (Option<PageId>, Option<(String, String)>) {
        let mut newly_opened_page = None;
        let mut lent_ids = None;
        let mut state = self.lock_state();
        if operation.name == SESSION_NEW_PAGE.name {
            if let Some(obj) = result.as_object_mut() {
                if let Some(remote_pid) = obj
                    .get("page_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                {
                    let local_pid = state.intern_page(link, &remote_pid);
                    obj.insert("page_id".to_owned(), Value::String(local_pid.0.clone()));
                    link.store_page_permit(local_pid.clone(), page_permit);
                    newly_opened_page = Some(local_pid);
                }
                if let Some(remote_sid) = obj
                    .get("session_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                {
                    let (local_sid, _) = state.intern_session(link, &remote_sid);
                    obj.insert("session_id".to_owned(), Value::String(local_sid.0));
                }
            }
        } else if operation.name == SESSION_PAGES.name {
            if let Some(pages) = result.get_mut("pages").and_then(Value::as_array_mut) {
                for page in pages {
                    if let Some(remote_pid) = page.as_str().map(str::to_owned) {
                        let local_pid = state.intern_page(link, &remote_pid);
                        *page = Value::String(local_pid.0);
                    } else if let Some(obj) = page.as_object_mut()
                        && let Some(remote_pid) = obj
                            .get("page_id")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    {
                        let local_pid = state.intern_page(link, &remote_pid);
                        obj.insert("page_id".to_owned(), Value::String(local_pid.0));
                    }
                }
            }
        } else if operation.name == PAGE_CLOSE.name
            && let RouteKey::Page(pid) = key
        {
            if !run_before_unload {
                link.release_page_permit(pid);
                state.pages.remove(pid);
                state.page_leases.remove(pid);
                state.closed_pages.insert(pid.clone(), link.run_id.clone());
            }
        } else if (operation.name == ROUTE_CONTINUE.name
            || operation.name == ROUTE_FALLBACK.name
            || operation.name == ROUTE_FULFILL.name
            || operation.name == ROUTE_ABORT.name)
            && let RouteKey::Route(rid) = key
        {
            state.routes.remove(rid);
            state.record_handled_route(rid.clone());
        } else if (operation.name == DIALOG_ACCEPT.name || operation.name == DIALOG_DISMISS.name)
            && let RouteKey::Dialog(did) = key
        {
            state.dialogs.remove(did);
            state.record_handled_dialog(did.clone());
        } else if operation.name == CDP_ENDPOINT_CLOSE.name
            && let RouteKey::Lend(eid) = key
        {
            state.lends.remove(&eid.0);
        } else if operation.name == CDP_SESSION_CLOSE.name
            && let RouteKey::CdpSession(cid) = key
        {
            state.cdp_sessions.remove(cid);
        } else if operation.name == PAGE_NEW_CDP_SESSION.name {
            if let Some(Value::String(id)) = result.get_mut("cdp_session_id") {
                *id = state.intern_cdp_session(link, id);
            }
        } else if operation.name == PAGE_LEND.name {
            lent_ids = intern_lent_result(&mut state, link, result);
        } else if let Some(obj) = result.as_object_mut() {
            state.translate_known_object_ids(link.link_id, obj, false);
        }
        (newly_opened_page, lent_ids)
    }
}

fn intern_lent_result(
    state: &mut RemoteState,
    link: &Arc<BrowserHostLink>,
    result: &mut Value,
) -> Option<(String, String)> {
    let obj = result.as_object_mut()?;
    for field in ["cdp_endpoint_id", "endpoint_id"] {
        if let Some(remote_eid) = obj.get(field).and_then(Value::as_str).map(str::to_owned) {
            let local_eid = state.intern_lend(link, &remote_eid);
            obj.insert(field.to_owned(), Value::String(local_eid.clone()));
            return Some((local_eid, remote_eid));
        }
    }
    None
}
