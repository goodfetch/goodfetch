//! Run-state and Audit log recording for raw CDP page lending attaches and cuts
//! (ADR 0003).

use goodfetch_engine::CallContext;
use goodfetch_engine::audit::Origin;
use goodfetch_protocol::audit::{Actor, LENT_PAGE_ATTACHED, LENT_PAGE_ENDED};
use goodfetch_protocol::page::lend::{AttachCutReason, CdpEndpointId};
use goodfetch_protocol::page::{PageId, SessionId};
use serde_json::json;

use crate::approvals::record_login_audit;
use crate::sessions::{LendRestorationOutcome, OpenPage};
use crate::trace;

pub(super) async fn record_open_in_run_state(
    page: &OpenPage,
    cdp_endpoint_id: &CdpEndpointId,
    page_id: &PageId,
    work_item_id: Option<&str>,
) {
    let attach_id = cdp_endpoint_id.0.clone();
    let pid = page_id.0.clone();
    let sid = page.session.0.clone();
    let wid = work_item_id.map(str::to_owned);
    let opened_at = page.clock.wall();
    if let Err(error) = page
        .run
        .state
        .write(move |conn| {
            goodfetch_engine::run_state::raw_cdp_attaches::record_open(
                conn,
                &attach_id,
                &pid,
                &sid,
                wid.as_deref(),
                opened_at,
            )
        })
        .await
    {
        tracing::warn!(
            %error,
            cdp_endpoint_id = %cdp_endpoint_id.0,
            page_id = %page_id.0,
            "failed to record raw CDP attach open in Run state"
        );
    }
}

pub(super) async fn record_cut_in_run_state(
    page: &OpenPage,
    cdp_endpoint_id: &CdpEndpointId,
    reason: AttachCutReason,
) {
    let attach_id = cdp_endpoint_id.0.clone();
    let cut_at = page.clock.wall();
    if let Err(error) = page
        .run
        .state
        .write(move |conn| {
            goodfetch_engine::run_state::raw_cdp_attaches::record_cut(
                conn, &attach_id, reason, cut_at,
            )
        })
        .await
    {
        tracing::warn!(
            %error,
            cdp_endpoint_id = %cdp_endpoint_id.0,
            reason = reason.as_str(),
            "failed to record raw CDP attach cut in Run state"
        );
    }
}

pub(super) async fn record_lend_audit(
    context: &CallContext,
    page: &OpenPage,
    page_id: &PageId,
    cdp_endpoint_id: &CdpEndpointId,
    work_item_id: Option<&str>,
) {
    let mut details = json!({
        "page_id": page_id,
        "session_id": page.session,
        "cdp_endpoint_id": cdp_endpoint_id,
    });
    if let Some(wid) = work_item_id
        && let Some(obj) = details.as_object_mut()
    {
        obj.insert("work_item_id".to_owned(), json!(wid));
    }
    record_login_audit(
        context,
        Some(page.run.identity.id().clone()),
        None,
        &LENT_PAGE_ATTACHED,
        details,
    )
    .await;
}

pub(super) async fn record_lend_end_audit(
    page: &OpenPage,
    page_id: &PageId,
    cdp_endpoint_id: &CdpEndpointId,
    work_item_id: Option<&str>,
    reason: AttachCutReason,
) {
    let mut details = json!({
        "page_id": page_id,
        "session_id": page.session,
        "cdp_endpoint_id": cdp_endpoint_id,
        "reason": reason.as_str(),
    });
    if let Some(wid) = work_item_id
        && let Some(obj) = details.as_object_mut()
    {
        obj.insert("work_item_id".to_owned(), json!(wid));
    }
    let origin = Origin {
        actor: Actor::Engine,
        surface: None,
        layer: None,
        run_id: Some(page.run.identity.id().clone()),
    };
    let _ = page
        .run
        .engine
        .audit()
        .record(&origin, &LENT_PAGE_ENDED, details, page.clock.timestamp())
        .await;
}

pub(super) async fn record_lent_page_ended(
    run_trace: &goodfetch_engine::run_trace::RunTrace,
    page_id: &PageId,
    session_id: &SessionId,
    cdp_endpoint_id: &CdpEndpointId,
    work_item_id: Option<&str>,
    reason: AttachCutReason,
    outcome: &LendRestorationOutcome,
) {
    let entry = match outcome {
        LendRestorationOutcome::Restored => json!({
            "action": "lent_page_ended",
            "page_id": page_id,
            "session_id": session_id,
            "cdp_endpoint_id": cdp_endpoint_id,
            "work_item_id": work_item_id,
            "reason": reason.as_str(),
            "reapplied": true,
            "restoration": "succeeded",
            "quarantined": false,
        }),
        LendRestorationOutcome::Failed { scope, error } => json!({
            "action": "lent_page_ended",
            "page_id": page_id,
            "session_id": session_id,
            "cdp_endpoint_id": cdp_endpoint_id,
            "work_item_id": work_item_id,
            "reason": reason.as_str(),
            "reapplied": false,
            "restoration": "failed",
            "restoration_scope": scope.as_str(),
            "quarantined": outcome.session_quarantined(),
            "page_quarantined": outcome.page_quarantined(),
            "error": error,
        }),
        LendRestorationOutcome::Cancelled { scope } => json!({
            "action": "lent_page_ended",
            "page_id": page_id,
            "session_id": session_id,
            "cdp_endpoint_id": cdp_endpoint_id,
            "work_item_id": work_item_id,
            "reason": reason.as_str(),
            "reapplied": false,
            "restoration": "cancelled",
            "restoration_scope": scope.as_str(),
            "quarantined": outcome.session_quarantined(),
            "page_quarantined": outcome.page_quarantined(),
        }),
    };
    trace::provenance(run_trace, entry).await;
}

pub(super) async fn record_lend_opened(
    context: &CallContext,
    page: &OpenPage,
    page_id: &PageId,
    cdp_endpoint_id: &CdpEndpointId,
    work_item_id: Option<&str>,
    record_open_row: bool,
) {
    if record_open_row {
        record_open_in_run_state(page, cdp_endpoint_id, page_id, work_item_id).await;
    }
    record_lend_audit(context, page, page_id, cdp_endpoint_id, work_item_id).await;
    trace::provenance(
        &page.run.trace,
        json!({
            "action": "lent_page_attached",
            "unguarded": true,
            "page_id": page_id,
            "session_id": page.session,
            "cdp_endpoint_id": cdp_endpoint_id,
            "work_item_id": work_item_id,
        }),
    )
    .await;
}
