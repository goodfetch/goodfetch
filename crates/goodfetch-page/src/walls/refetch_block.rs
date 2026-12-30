//! Block classification for reloaded Wall refetch documents (ADR 0052; #1071).
//!
//! Guards against:
//! - S6 non-HTTP replacements (`about:blank`/`blob:`/`data:`) that clear
//!   `PageEvents::document()`, `PageEvents::staged`, and Chromium's
//!   `Network.getResponseBody` buffer;
//! - S7 early settlement (`<head>` `window.stop()` / chunked `location.reload()`)
//!   that settles before `<body>` parses.

use std::time::SystemTime;

use goodfetch_protocol::page::PageResponse;
use serde::Deserialize;

use super::{WallContext, base_request_id};
use crate::block_detection::BlockPlan;
use crate::blocks::Block;
use crate::cdp::CdpPage;
use crate::cdp::driver::ArrivedDocument;
use crate::interception::WallRefetchGuard;
use crate::page_reads::Reads;

const BLOCK_MARKERS_READ: &str = include_str!("markers.js");

#[derive(serde::Serialize)]
struct MarkersArgument {
    markers: &'static [&'static str],
}

#[derive(Deserialize)]
struct MarkersRead {
    markers: Vec<String>,
    url: String,
    incomplete: bool,
}

fn is_http_url(url: &str) -> bool {
    url.split_once(':').is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    })
}

/// Checks whether the main frame has moved past `base_loader` (including to a
/// non-HTTP `about:blank`/`blob:`/`data:` document whose `current_document()`
/// is `None`), marking any differing loader judged.
fn inspect_current_loader(
    ctx: &WallContext<'_>,
    base_loader: &str,
) -> (bool, Option<(String, PageResponse, SystemTime)>) {
    let current_loader = ctx.owner.current_document_loader();
    let current_doc = ctx.owner.current_document();
    if let Some(loader) = current_loader.as_deref()
        && loader != base_loader
    {
        ctx.owner.mark_document_judged(loader);
    }
    let replaced = current_loader
        .as_deref()
        .is_some_and(|loader| loader != base_loader)
        || current_doc
            .as_ref()
            .is_some_and(|(loader, _, _)| loader != base_loader);
    (replaced, current_doc)
}

pub(super) async fn classify_reloaded_block(
    ctx: &WallContext<'_>,
    refetch_guard: &WallRefetchGuard,
    reloaded: &ArrivedDocument,
) -> Option<Block> {
    let response = &reloaded.response;
    let base_loader = base_request_id(&response.request_id);
    let plan = BlockPlan::new(ctx.run, ctx.driver, ctx.blocks, response);
    let (loader_replaced, mut current_doc) = inspect_current_loader(ctx, base_loader);
    let mut replaced = reloaded
        .loader
        .as_deref()
        .is_some_and(|loader| loader != base_loader)
        || loader_replaced;

    let mut dom_markers = None;
    if plan.markers.is_empty() {
        if let Some(block) = plan.classify(response, &[]) {
            return Some(block);
        }
    } else if !replaced {
        let work = ctx.run.identity.metrics().counted_work();
        work.count(goodfetch_counted_work::Row::NavigationDetectionReads);
        let read = Reads::of(CdpPage::of(ctx.driver))
            .in_page_if_readable::<_, MarkersRead>(
                BLOCK_MARKERS_READ,
                &MarkersArgument {
                    markers: plan.markers,
                },
                "wall.refetch_block_check",
            )
            .await
            .ok()
            .flatten();
        let (after_replaced, after_doc) = inspect_current_loader(ctx, base_loader);
        current_doc = after_doc;
        let non_http_replacement =
            is_http_url(&response.url) && read.as_ref().is_some_and(|r| !is_http_url(&r.url));
        replaced = after_replaced || non_http_replacement;
        let incomplete_dom = reloaded.settled_early || read.as_ref().is_some_and(|r| r.incomplete);
        dom_markers = read.map(|r| r.markers);
        if !replaced && let Some(holding) = dom_markers.as_deref() {
            if let Some(block) = plan.classify(response, holding) {
                return Some(block);
            }
            if !incomplete_dom {
                return None;
            }
        }
    }

    // S6 & S7: Non-Fetch replacement (`about:blank`/`data:`/`blob:`), replaced
    // loader, unreadable DOM, or early-settled/head-truncated DOM
    // (`window.stop()` / `<head>` `location.reload()`): never default to `[]`.
    // Classify `reloaded.response` via its Fetch-staged or CDP response body
    // (or `classify_self_reloaded` on same-URL replacement), then also
    // classify any replacement `current_response`.
    if !plan.markers.is_empty() {
        let body = match refetch_guard.response_body_text(&response.request_id) {
            Some(body) => Some(body),
            None => ctx.owner.response_body_text(&response.request_id).await,
        };
        if let Some(body) = body {
            if let Some(block) = ctx.blocks.classify(response, plan.party, &body) {
                return Some(block);
            }
        } else {
            if let Some(block) = plan.classify(response, &[]) {
                return Some(block);
            }
            let same_url_replacement = replaced
                && current_doc
                    .as_ref()
                    .is_none_or(|(_, current, _)| current.url == response.url);
            if same_url_replacement
                && let Some(block) = ctx.blocks.classify_self_reloaded(response, plan.party)
            {
                return Some(block);
            }
        }
    }

    if replaced
        && let Some((current_loader, current_response, _)) = current_doc
        && current_loader != base_loader
    {
        return classify_replacement_document(ctx, &current_response, dom_markers.as_deref()).await;
    }

    None
}

async fn classify_replacement_document(
    ctx: &WallContext<'_>,
    current_response: &PageResponse,
    dom_markers: Option<&[String]>,
) -> Option<Block> {
    ctx.owner.mark_document_judged(&current_response.request_id);
    let current_plan = BlockPlan::new(ctx.run, ctx.driver, ctx.blocks, current_response);
    if current_plan.markers.is_empty() {
        return current_plan.classify(current_response, &[]);
    }
    if let Some(body) = ctx
        .owner
        .response_body_text(&current_response.request_id)
        .await
    {
        return ctx
            .blocks
            .classify(current_response, current_plan.party, &body);
    }
    if let Some(holding) = dom_markers {
        return current_plan.classify(current_response, holding);
    }
    let fallback_markers = Reads::of(CdpPage::of(ctx.driver))
        .in_page_if_readable::<_, MarkersRead>(
            BLOCK_MARKERS_READ,
            &MarkersArgument {
                markers: current_plan.markers,
            },
            "wall.refetch_replacement_block_check",
        )
        .await
        .ok()
        .flatten()
        .map(|read| read.markers)
        .unwrap_or_default();
    current_plan.classify(current_response, &fallback_markers)
}
