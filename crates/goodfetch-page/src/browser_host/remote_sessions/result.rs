//! Forwarded Browser host call result recording and ID interning.

use std::sync::Arc;

use goodfetch_engine::CallError;
use goodfetch_engine::governor::Permit;
use goodfetch_engine::lease::{
    AttachLeaseNotice, AttachLeaseSignal, AttachReservation, LeaseCheck, LeaseEnded,
};
use goodfetch_protocol::catalog::Operation;
use goodfetch_protocol::page::PageId;
use goodfetch_protocol::page::cdp_session::{CDP_SESSION_CLOSE, PAGE_NEW_CDP_SESSION};
use goodfetch_protocol::page::dialog::{DIALOG_ACCEPT, DIALOG_DISMISS};
use goodfetch_protocol::page::lend::{
    ATTACH_ENDED, AttachEndReason, AttachEndedDetails, CDP_ENDPOINT_CLOSE, PAGE_LEND,
};
use goodfetch_protocol::page::route::{ROUTE_ABORT, ROUTE_CONTINUE, ROUTE_FALLBACK, ROUTE_FULFILL};
use goodfetch_protocol::page::session::SESSION_NEW_PAGE;
use goodfetch_protocol::page::session_pages::{PAGE_CLOSE, SESSION_PAGES};
use serde_json::Value;
use tokio::sync::watch;

use super::{RemoteSessions, RemoteState};
use crate::browser_host::BrowserHostLink;
use crate::browser_host::calls::TransportGeneration;
use crate::browser_host::translation::{CDP_ENDPOINT_FIELD, RouteKey};

/// Result of translating a remote `page.lend` reply's `cdp_endpoint_id`.
pub(in crate::browser_host) struct InternedLend {
    pub(in crate::browser_host) local_eid: String,
    pub(in crate::browser_host) remote_eid: String,
    /// `true` when `local_eid` was inserted into `RemoteState::{lends, remote_lends}`
    /// while `generation` remained active; `false` when `generation` was already
    /// inactive, lost, or shutting down and only a fresh unmapped ID was minted
    /// for audit reconciliation.
    pub(in crate::browser_host) mapped: bool,
}

impl RemoteSessions {
    pub(in crate::browser_host) fn try_translate_remote_lend(
        &self,
        link_id: u64,
        generation: TransportGeneration,
        remote_eid: &str,
    ) -> Option<String> {
        self.lock_state()
            .remote_lends
            .get(&(link_id, remote_eid.to_owned(), generation))
            .cloned()
    }

    /// Removes active and reverse-mapped lends on `link` belonging to any
    /// transport generation `<= max_generation`, leaving newer generations'
    /// live lends untouched.
    pub(in crate::browser_host) fn drop_lends_for_link_through(
        &self,
        link: &Arc<BrowserHostLink>,
        max_generation: TransportGeneration,
    ) {
        let mut state = self.lock_state();
        state
            .lends
            .retain(|_, (l, g, _)| !(Arc::ptr_eq(l, link) && *g <= max_generation));
        state
            .remote_lends
            .retain(|(lid, _, g), _| !(*lid == link.link_id && *g <= max_generation));
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "records a forwarded Browser host reply against its route key, link generation, permit, and JSON result"
    )]
    pub(in crate::browser_host) fn record_forwarded_result(
        &self,
        operation: &'static Operation,
        key: &RouteKey,
        link: &Arc<BrowserHostLink>,
        generation: TransportGeneration,
        run_before_unload: bool,
        page_permit: Option<Permit>,
        result: &mut Value,
    ) -> (Option<PageId>, Option<InternedLend>) {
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
            if let std::collections::btree_map::Entry::Occupied(entry) =
                state.lends.entry(eid.0.clone())
                && entry.get().1 == generation
            {
                entry.remove();
            }
        } else if operation.name == CDP_SESSION_CLOSE.name
            && let RouteKey::CdpSession(cid) = key
        {
            state.cdp_sessions.remove(cid);
        } else if operation.name == PAGE_NEW_CDP_SESSION.name {
            if let Some(Value::String(id)) = result.get_mut("cdp_session_id") {
                *id = state.intern_cdp_session(link, id);
            }
        } else if operation.name == PAGE_LEND.name {
            lent_ids = intern_lent_result(&mut state, link, generation, result);
        } else if let Some(obj) = result.as_object_mut() {
            state.translate_known_object_ids(link.link_id, obj, false);
        }
        (newly_opened_page, lent_ids)
    }
}

fn intern_lent_result(
    state: &mut RemoteState,
    link: &Arc<BrowserHostLink>,
    generation: TransportGeneration,
    result: &mut Value,
) -> Option<InternedLend> {
    let Value::String(id) = result.get_mut(CDP_ENDPOINT_FIELD)? else {
        return None;
    };
    let remote_eid = id.clone();
    // Strict lock order: `remote.state -> link.calls -> link.lends`.
    let active = {
        let calls = link.calls.lock();
        let lends = link.lends.lock();
        !link.shutdown.is_cancelled()
            && calls.is_generation_active(generation)
            && !lends.is_generation_lost(generation)
    };
    let (local_eid, mapped) = if active {
        (state.intern_lend(link, generation, &remote_eid), true)
    } else {
        (state.alloc_lend_id(), false)
    };
    id.clone_from(&local_eid);
    Some(InternedLend {
        local_eid,
        remote_eid,
        mapped,
    })
}

/// Reserved remote raw CDP attach state handed from `reserve_remote_lend` to
/// `finish_forwarded` (ADR 0003).
pub(in crate::browser_host) struct ReservedRemoteLend {
    pub(in crate::browser_host) reservation: AttachReservation,
    pub(in crate::browser_host) signal_rx: watch::Receiver<AttachLeaseSignal>,
    pub(in crate::browser_host) pending_grant: PendingAttachGrant,
}

/// Ensures an unconsumed `$/attach_lease` `Grant` sent before a remote
/// `page.lend` is revoked on cancellation, drop, or RPC failure before
/// `take_grant` runs on the Browser host.
pub(in crate::browser_host) struct PendingAttachGrant {
    link: Arc<BrowserHostLink>,
    remote_pid: String,
    grant_id: u64,
    active: bool,
}

impl PendingAttachGrant {
    pub(in crate::browser_host) fn new(
        link: Arc<BrowserHostLink>,
        remote_pid: String,
        grant_id: u64,
    ) -> Self {
        Self {
            link,
            remote_pid,
            grant_id,
            active: true,
        }
    }

    pub(in crate::browser_host) fn disarm(&mut self) {
        self.active = false;
    }

    pub(in crate::browser_host) async fn revoke(mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        self.link
            .send_attach_lease(&AttachLeaseNotice::RevokeGrant {
                page_id: self.remote_pid.clone(),
                grant_id: Some(self.grant_id),
            })
            .await;
    }
}

impl Drop for PendingAttachGrant {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            self.link
                .try_send_attach_lease(&AttachLeaseNotice::RevokeGrant {
                    page_id: self.remote_pid.clone(),
                    grant_id: Some(self.grant_id),
                });
        }
    }
}

pub(super) fn remote_attach_ended_error(
    lease: &Arc<dyn LeaseCheck>,
    ended: LeaseEnded,
    work_item_id: Option<&str>,
) -> CallError {
    if let Some(error) = lease.attach_ended(ended) {
        return error;
    }
    let reason = ended.as_attach_reason();
    CallError::new(
        &ATTACH_ENDED,
        format!(
            "the raw CDP attach cannot start because its lease ended ({})",
            reason.as_str()
        ),
        &AttachEndedDetails {
            reason,
            work_item_id: work_item_id.filter(|id| !id.is_empty()).map(str::to_owned),
        },
    )
}

pub(super) fn remote_attach_ended_from_signal(
    lease: &Arc<dyn LeaseCheck>,
    end_reason: AttachEndReason,
    work_item_id: &str,
) -> CallError {
    let ended = match end_reason {
        AttachEndReason::LeaseLost => LeaseEnded::Lost,
        AttachEndReason::LeaseReleased | AttachEndReason::Unconfirmed => LeaseEnded::Released,
    };
    if end_reason != AttachEndReason::Unconfirmed
        && let Some(error) = lease.attach_ended(ended)
    {
        return error;
    }
    CallError::new(
        &ATTACH_ENDED,
        format!(
            "the raw CDP attach cannot start because its lease ended ({})",
            end_reason.as_str()
        ),
        &AttachEndedDetails {
            reason: end_reason,
            work_item_id: (!work_item_id.is_empty()).then(|| work_item_id.to_owned()),
        },
    )
}
