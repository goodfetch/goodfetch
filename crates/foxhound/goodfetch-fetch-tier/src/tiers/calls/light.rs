//! Dispatch for live `light_browser` (`lightpanda serve`) CDP pages, serving
//! `page.request` and stored `response.body` via the Session HTTP transport
//! while escalating or refusing unsupported rows and forwarding the rest to
//! `goodfetch-page`.

use std::sync::Arc;

use goodfetch_engine::ReadParams;
use goodfetch_protocol::page::PageId;
use goodfetch_protocol::page::request::{PAGE_REQUEST, PageRequestParams};

use super::request::{failed, sent_with};
use super::{Served, encoded, read, ready};
use crate::served_calls::{Verdict, verdict};
use crate::tiers::provenance::page_response;
use crate::tiers::served::{LightCall, Served as ServedState};

/// Handles calls on a live `light_browser` CDP page (`lightpanda serve`,
/// issue 1653): returns `None` to let `goodfetch-page` serve the call directly
/// on Lightpanda's CDP session, or `Some(Served)` when the call is
/// refused/escalated (`Layout`, `Gesture`) or served via the Session's HTTP
/// transport (`page.request` and its `response.body`, avoiding opening a
/// second target in Lightpanda).
pub(super) fn answer_light(
    tiers: &Arc<ServedState>,
    page_id: &PageId,
    call: LightCall,
    operation: &'static str,
    params: ReadParams<'_>,
) -> Option<Served> {
    let LightCall {
        choice,
        escalated,
        http,
        hand_over,
        stored_body,
    } = call;
    if let Some(call) = escalated {
        return Some(ready(Err(tiers.unserved_light(page_id, call))));
    }
    let forced = choice.forced.is_some();
    match verdict(operation, &choice.tier, forced) {
        Some(Verdict::Serve(_)) => {}
        Some(Verdict::Escalate | Verdict::BrowserRequired) | None => {
            return Some(ready(Err(tiers.unserved_light(page_id, operation))));
        }
    }
    if operation == PAGE_REQUEST.name {
        let params = read::<PageRequestParams>(params)?.clone();
        let tiers = Arc::clone(tiers);
        let page_id = page_id.clone();
        return Some(Box::pin(async move {
            let run = Arc::clone(hand_over.run());
            let fetched = sent_with(&run, &hand_over, &http, &params).await?;
            let request_id = tiers.next_light_request(&page_id)?;
            let stored = run
                .files
                .store_body(
                    fetched.body,
                    goodfetch_engine::run_files::BodyEncodingHint::content_type(
                        fetched.headers.get("content-type"),
                    ),
                )
                .await
                .map_err(|error| failed(fetched.url.as_str(), &error))?;
            tiers.keep_light_body(&page_id, request_id.clone(), stored);
            let response = page_response(&fetched.url, fetched.status, fetched.headers, request_id);
            Ok(encoded(&response))
        }));
    }
    if let Some(body) = stored_body {
        return Some(ready(Ok(encoded(&body))));
    }
    // Serve every other allowed row (`Read`, `Question`, `StateWait`,
    // `NetworkWait`, `Script`, `Navigation`, `Lifecycle`, and network
    // `response.body`) live on Lightpanda through `goodfetch-page`.
    None
}
