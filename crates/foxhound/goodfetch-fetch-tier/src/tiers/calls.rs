//! The calls a page served from a document answers itself (ADR 0093):
//! what its tier serves exactly, and the rest escalated under `auto` or
//! refused with `browser_required` under a forced tier (the `choice`
//! module's [`unserved`](crate::choice::unserved)).
//!
//! Which calls each tier serves exactly is the `served_calls` table's: a
//! call the table does not serve on the page's tier escalates or is
//! refused at once. Of those it serves, a document tier answers, besides
//! `page.formats`, which the page crate reads from the document:
//!
//! - `locator.wait_for` and `locator.wait_for_count` when the document
//!   already meets them, its CSS selector matched against the document's
//!   own markup, `visible` and `hidden` as the markup shows the element
//!   (the `markup` module); `page.wait_for_url` when the page's URL already
//!   matches; `page.wait_for_load_state` at once. A document with a
//!   declarative shadow root, whose matches the markup alone does not
//!   give, and a wait the document does not meet escalate, a static
//!   document never changing;
//! - `page.goto`, `page.reload`, `page.go_back` and `page.go_forward`,
//!   fetched over the same tier through the gate (the `navigation`
//!   module);
//! - `page.request`, its headers judged as Collie's are (ADR 0067), sent
//!   through the Session's HTTP transport, through the navigation gate of
//!   the attempt the page belongs to, each hop judged by the Run's egress
//!   policy first and each redirect it follows taking its own permit and
//!   Fetch's method, body and header rules (the `redirects` module), and
//!   never escalated; a response whose AI-use signals refuse the Run's
//!   Purpose raises `site_preferences_refused`, as a navigation's document
//!   does, and any other's body is kept for `response.body`;
//! - `page.close`, which closes the page;
//! - `page.read`, each field found in the document's tree as a browser
//!   finds it and read as on the browser tier (ADR 0147);
//! - on `discovered_api`, `page.wait_for_request`, `page.wait_for_response`,
//!   `page.wait_for_request_finished` and `crawl_request.kept_response(s)`,
//!   answered from the calls the page replays (the `replayed` module).
//!
//! Any other call is one the tier cannot serve exactly. Once a call
//! escalated, every later call on the page fails as it did. A navigation
//! or a `page.request` checks the lease of the page's attempt before each
//! hop it sends, and once that lease ended is withheld with the lease
//! check's error, `attempt_ended` (ADRs 0003 and 0087).
//!
//! On a page holding no document, whose accepted response is no HTML
//! (ADR 0119), every call the table says reads, waits on or acts on the
//! document fails at once with `response_not_document`, on every tier,
//! never escalating; `response.body` reads its response's body, stored in
//! the Run's folder once asked for.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use goodfetch_counted_work::{CountedWork, ParsedHtml, Row as CountedRow};
use goodfetch_engine::{CallError, ReadParams};
use goodfetch_extractor::fields::Fields;
use goodfetch_page::page_value::ServedDocument;
use goodfetch_page::url_pattern::UrlPattern;
use goodfetch_protocol::connection::CLOSED;
use goodfetch_protocol::foxhound::fetch::{RESPONSE_NOT_DOCUMENT, ResponseNotDocumentDetails};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::events::{
    PAGE_WAIT_FOR_REQUEST_FINISHED, RESPONSE_BODY, ResponseBodyParams, WaitForRequestFinishedParams,
};
use goodfetch_protocol::page::read::{PAGE_READ, PageRead, PageReadParams};
use goodfetch_protocol::page::request::{PAGE_REQUEST, PageRequestParams};
use goodfetch_protocol::page::route::UrlMatcher;
use goodfetch_protocol::page::session_pages::{PAGE_CLOSE, PageCloseParams};
use goodfetch_protocol::page::waits::{
    Count, Counted, ElementState, LOCATOR_WAIT_FOR, LOCATOR_WAIT_FOR_COUNT, LocatorWaitForParams,
    PAGE_WAIT_FOR_LOAD_STATE, PAGE_WAIT_FOR_REQUEST, PAGE_WAIT_FOR_RESPONSE, PAGE_WAIT_FOR_URL,
    Reached, WaitForCountParams, WaitForExchangeParams, WaitForLoadStateParams, WaitForUrlParams,
};
use goodfetch_protocol::page::{
    FormatsParams, GotoParams, PAGE_CONTENT, PAGE_FORMATS, PAGE_GO_BACK, PAGE_GO_FORWARD,
    PAGE_GOTO, PAGE_RELOAD, PageId,
};
use serde::Serialize;
use serde_json::value::RawValue;
use url::Url;

use super::provenance::page_response;
use super::selected_doc;
use super::served::{BrowserRead, PageCall, Served as ServedState, ServedPage};
use crate::gate::HandOver;
use crate::served_calls::{Row, Verdict, verdict};
use markup::{Shown, shown};
use navigation::{Step, navigate};
use request::{answered, failed, refused, request, sent, sent_with};

pub(crate) mod markup;
mod navigation;
pub(super) mod replayed;
mod request;
pub(in crate::tiers) mod secrets;

/// The answer to the call `operation`, its params `params`, on the tracked
/// page `page_id` (served document, live `light_browser`, or browser-read
/// page); `None` for an untracked page, a call `goodfetch-page` answers from
/// the document or CDP session, or params that do not read, which the call's
/// handler refuses.
pub(super) fn answer(
    tiers: &Arc<ServedState>,
    page_id: &PageId,
    operation: &'static str,
    params: ReadParams<'_>,
) -> Option<Served> {
    let body_request_id = if operation == RESPONSE_BODY.name {
        read::<ResponseBodyParams>(params).map(|params| params.request_id.as_str())
    } else {
        None
    };
    match tiers.page_call(page_id, body_request_id)? {
        PageCall::Document(page) => answer_document(tiers, page_id, page, operation, params),
        PageCall::Light {
            choice,
            escalated,
            http,
            hand_over,
            stored_body,
            browser,
        } => {
            if let Some(browser) = browser
                && let Some(served) = answer_browser(tiers, page_id, browser, operation, params)
            {
                return Some(served);
            }
            answer_light(
                tiers,
                page_id,
                (choice, escalated, http, hand_over, stored_body),
                operation,
                params,
            )
        }
        PageCall::Browser(browser) => answer_browser(tiers, page_id, browser, operation, params),
    }
}

/// Serves a call on a document-tier page (`http`, `browser_fetch`,
/// `discovered_api`, or in-memory `light_browser`).
fn answer_document(
    tiers: &Arc<ServedState>,
    page_id: &PageId,
    page: Arc<ServedPage>,
    operation: &'static str,
    params: ReadParams<'_>,
) -> Option<Served> {
    if operation == PAGE_FORMATS.name && page.selected_doc().is_some() {
        if let Some(call) = page.escalated() {
            return Some(ready(Err(tiers.unserved(page_id, call, false))));
        }
        if let Some(served) = answer_document_formats(&page, params) {
            return Some(served);
        }
    }
    if let Some(refused) = check_served_gate(tiers, page_id, &page, operation) {
        return Some(refused);
    }
    match operation {
        name if name == PAGE_CONTENT.name => None,
        name if name == PAGE_FORMATS.name => None,
        name if name == PAGE_READ.name => Some(fields_read(page, read(params)?)),
        name if name == PAGE_CLOSE.name => {
            tiers.close(page_id);
            Some(ready(Ok(encoded(&serde_json::Map::new()))))
        }
        name if name == LOCATOR_WAIT_FOR.name => {
            Some(locator_wait_for(tiers, page_id, page, read(params)?))
        }
        name if name == LOCATOR_WAIT_FOR_COUNT.name => {
            Some(locator_wait_for_count(tiers, page_id, page, read(params)?))
        }
        name if name == PAGE_WAIT_FOR_URL.name => {
            let params: &WaitForUrlParams = read(params)?;
            Some(ready(url_waited(tiers, page_id, &page, operation, params)))
        }
        // A static document reached every load state once it was read.
        name if name == PAGE_WAIT_FOR_LOAD_STATE.name => {
            let _: &WaitForLoadStateParams = read(params)?;
            Some(ready(Ok(encoded(&Reached {}))))
        }
        name if [
            PAGE_GOTO.name,
            PAGE_RELOAD.name,
            PAGE_GO_BACK.name,
            PAGE_GO_FORWARD.name,
        ]
        .contains(&name) =>
        {
            navigated(tiers, page_id, page, name, params)
        }
        name if name == PAGE_REQUEST.name => {
            let params: PageRequestParams = read::<PageRequestParams>(params)?.clone();
            let tiers = Arc::clone(tiers);
            let page_id = page_id.clone();
            Some(Box::pin(async move {
                let response = request(&tiers, &page_id, page, params).await?;
                Ok(encoded(&response))
            }))
        }
        name if name == RESPONSE_BODY.name => {
            let params: &ResponseBodyParams = read(params)?;
            Some(body(tiers, page_id, page, operation, &params.request_id))
        }
        name if [
            PAGE_WAIT_FOR_REQUEST.name,
            PAGE_WAIT_FOR_RESPONSE.name,
            PAGE_WAIT_FOR_REQUEST_FINISHED.name,
        ]
        .contains(&name) =>
        {
            arm_replayed(tiers, page_id, &page, name, params)
        }
        _ => {
            drop(page);
            Some(ready(Err(tiers.unserved(page_id, operation, false))))
        }
    }
}

/// Serves `page.formats` for a selected Extractor Plugin or built-in document.
fn answer_document_formats(page: &ServedPage, params: ReadParams<'_>) -> Option<Served> {
    let doc = page.selected_doc()?;
    let params: &FormatsParams = read(params)?;
    Some(selected_doc::formats_call(doc.clone(), params))
}

/// Arms a `discovered_api` replayed-call wait (`page.wait_for_request`,
/// `page.wait_for_response`, or `page.wait_for_request_finished`).
fn arm_replayed(
    tiers: &Arc<ServedState>,
    page_id: &PageId,
    page: &ServedPage,
    operation: &'static str,
    params: ReadParams<'_>,
) -> Option<Served> {
    let (kind, waited) = if operation == PAGE_WAIT_FOR_REQUEST_FINISHED.name {
        let params: &WaitForRequestFinishedParams = read(params)?;
        (
            replayed::WaitKind::Exchange,
            (params.url.as_ref(), params.timeout),
        )
    } else {
        let params: &WaitForExchangeParams = read(params)?;
        let kind = if operation == PAGE_WAIT_FOR_REQUEST.name {
            replayed::WaitKind::Request
        } else {
            replayed::WaitKind::Exchange
        };
        (kind, (params.url.as_ref(), params.timeout))
    };
    Some(replayed::arm(
        tiers,
        page_id,
        page,
        (operation, kind),
        waited,
    ))
}

/// `page.wait_for_url` with `params` on the served page `page_id`,
/// `page`: reached when its URL already matches, else a call its tier
/// cannot serve, a static document never navigating by itself.
fn url_waited(
    tiers: &ServedState,
    page_id: &PageId,
    page: &ServedPage,
    operation: &'static str,
    params: &WaitForUrlParams,
) -> Result<Box<RawValue>, CallError> {
    let pattern = match &params.url {
        UrlMatcher::Glob { pattern } => UrlPattern::glob(pattern),
        UrlMatcher::Regex { pattern } => UrlPattern::regex(pattern),
    };
    match pattern {
        Err(unsupported) => Err(unsupported.into()),
        Ok(pattern) if pattern.matches(page.document().url.as_str()) => Ok(encoded(&Reached {})),
        Ok(_) => Err(tiers.unserved(page_id, operation, true)),
    }
}

/// The navigation `operation`, with `params`, of the served page
/// `page_id`, `page`: `None` for params that do not read.
fn navigated(
    tiers: &Arc<ServedState>,
    page_id: &PageId,
    page: Arc<ServedPage>,
    operation: &'static str,
    params: ReadParams<'_>,
) -> Option<Served> {
    let step = match operation {
        name if name == PAGE_GOTO.name => Step::To(read::<GotoParams>(params)?.url.clone()),
        name if name == PAGE_RELOAD.name => Step::Reload,
        name if name == PAGE_GO_BACK.name => Step::Back,
        _ => Step::Forward,
    };
    let tiers = Arc::clone(tiers);
    let page_id = page_id.clone();
    Some(Box::pin(async move {
        let navigated = navigate(&tiers, &page_id, page, step, operation).await?;
        // A `discovered_api` page replays its document's calls for the
        // waits armed before it (the `replayed` module).
        if let Some(document) = navigated
            .response
            .as_ref()
            .and_then(|response| Url::parse(&response.url).ok())
        {
            replayed::replay(&tiers, &page_id, &document).await;
        }
        Ok(encoded(&navigated))
    }))
}

/// `response.body` of the request `request_id` on the served page
/// `page_id`, `page`: a `page.request`'s or a navigation's body, kept, or
/// its crawl request's own document's, stored once asked for.
pub(super) fn body(
    tiers: &Arc<ServedState>,
    page_id: &PageId,
    page: Arc<ServedPage>,
    operation: &'static str,
    request_id: &str,
) -> Served {
    if let Some(kept_body) = tiers.replayed_kept_body(page_id, request_id, &page.document().run) {
        drop(page);
        return Box::pin(async move {
            let stored = kept_body.await?;
            Ok(encoded(&stored))
        });
    }
    if let Some(body) = page.body(request_id) {
        return ready(Ok(encoded(body)));
    }
    let own = page.own_body_for(request_id);
    // `unserved` and `keep_body` change the page, which this call no longer
    // holds, so that it is changed without a copy.
    drop(page);
    let Some(own) = own else {
        return ready(Err(tiers.unserved(page_id, operation, false)));
    };
    let tiers = Arc::clone(tiers);
    let page_id = page_id.clone();
    Box::pin(async move {
        let stored = own
            .run
            .files
            .store_body(
                own.body,
                goodfetch_engine::run_files::BodyEncodingHint::new(
                    own.document_encoding.as_deref(),
                    own.content_type.as_deref(),
                ),
            )
            .await
            .map_err(|error| failed(&own.url, &error))?;
        tiers.keep_body(&page_id, &own.request_id, stored.clone());
        Ok(encoded(&stored))
    })
}

/// The answer to the call `operation`, its params `params`, on a browser or
/// `light_browser` page carrying `browser` read state (non-document response,
/// replaced main-document body, or kept responses; ADRs 0104, 0110, 0119).
/// Returns `None` for any other call, which falls through to `answer_light`
/// (on `light_browser`) or `goodfetch-page`.
fn answer_browser(
    tiers: &ServedState,
    page_id: &PageId,
    browser: BrowserRead,
    operation: &'static str,
    params: ReadParams<'_>,
) -> Option<Served> {
    let (held_not_document, replaced_body, kept_responses) = browser.into_call_parts();
    if operation == PAGE_CLOSE.name
        && let Some(close) = read::<PageCloseParams>(params)
    {
        // Detach held response / PDF state so follow-up `page.formats` or
        // `response.body` calls cannot serve a closed browser page (#4865).
        // Preserve state when `run_before_unload` is requested on a real
        // document page; a `not_document` page has no DOM or `beforeunload`.
        if held_not_document.is_some() || !close.run_before_unload.unwrap_or(false) {
            tiers.detach_browser_page(page_id);
        }
        return None;
    }
    if let Some(held) = held_not_document {
        if operation == PAGE_FORMATS.name
            && let Some(doc) = held.selected_doc()
        {
            let params: &FormatsParams = read(params)?;
            return Some(selected_doc::formats_call(doc.clone(), params));
        }
        if Row::of(operation).is_some_and(Row::reads_document) {
            return Some(ready(Err(not_document(held.content_type(), operation))));
        }
        if operation == RESPONSE_BODY.name
            && let Some(asked) = read::<ResponseBodyParams>(params)
            && held.matches_request(&asked.request_id)
        {
            let store = held.into_store_parts();
            return Some(Box::pin(async move {
                let stored = store
                    .run
                    .files
                    .store_body(
                        store.body,
                        goodfetch_engine::run_files::BodyEncodingHint::content_type(
                            store.content_type_header.as_deref(),
                        ),
                    )
                    .await
                    .map_err(|error| failed(&store.request_id, &error))?;
                Ok(encoded(&stored))
            }));
        }
    }
    if operation == RESPONSE_BODY.name
        && let Some(replaced) = replaced_body
        && let Some(asked) = read::<ResponseBodyParams>(params)
        && replaced.matches_request(&asked.request_id)
    {
        let store = replaced.into_store_parts();
        return Some(Box::pin(async move {
            let stored = store
                .run
                .files
                .store_body(
                    store.body,
                    goodfetch_engine::run_files::BodyEncodingHint::new(
                        store.document_encoding.as_deref(),
                        store.content_type.as_deref(),
                    ),
                )
                .await
                .map_err(|error| failed(&store.request_id, &error))?;
            Ok(encoded(&stored))
        }));
    }
    if operation == RESPONSE_BODY.name
        && let Some((kept, run)) = kept_responses
        && let Some(asked) = read::<ResponseBodyParams>(params)
        && let Some(body) = kept.body(&asked.request_id, &run)
    {
        return Some(Box::pin(async move {
            let stored = body.await?;
            Ok(encoded(&stored))
        }));
    }
    None
}

/// `response_not_document` for the call `operation` on a page whose
/// response, of the type `content_type`, holds no document (ADR 0119).
pub(super) fn not_document(content_type: &str, operation: &str) -> CallError {
    CallError::new(
        &RESPONSE_NOT_DOCUMENT,
        format!(
            "`{operation}` reads the page's document, but its response is `{content_type}`, which holds none."
        ),
        &ResponseNotDocumentDetails {
            content_type: content_type.to_owned(),
            call: operation.to_owned(),
            fix: "Read the body from the handler's response (`ctx.response`), or select a supported document type explicitly in `crawl.content_types` and read it with `formats`; this page holds no DOM document.".to_owned(),
        },
    )
}

/// `params` as `P`, the call's handler's type, as its handler read them,
/// or `None` when they did not read: the call decodes them once (ADR
/// 0140's E1).
fn read<P: 'static>(params: ReadParams<'_>) -> Option<&P> {
    params.get()
}

/// A served page's answer to a call, its result encoded once or its
/// error, which [`FetchTiers`]'s guard copies into the call's success.
pub(super) type Served = Pin<Box<dyn Future<Output = Result<Box<RawValue>, CallError>> + Send>>;

/// An answer already known.
fn ready(answer: Result<Box<RawValue>, CallError>) -> Served {
    Box::pin(std::future::ready(answer))
}

/// `value` as a call's result, encoded into bytes once: a function of its own,
/// never inlined in the build `xtask counts` reads under Callgrind
/// (`--cfg goodfetch_callgrind_names`), so that the run can name it in
/// `E1.handled_page_wire_share` (ADR 0140).
#[cfg_attr(goodfetch_callgrind_names, inline(never))]
pub(super) fn encoded(value: &impl Serialize) -> Box<RawValue> {
    serde_json::value::to_raw_value(value).expect("invariant: a protocol type encodes as JSON")
}

/// `page.read` on the served page `page`: each field `params` declares
/// found in its document's tree as a browser finds it, on its Run's
/// blocking owner, and read by the extractor's `fields` module, as on the
/// browser tier (ADR 0147). A field the engine could never read is
/// `invalid_params`; `closed` once its Run stops.
fn fields_read(page: Arc<ServedPage>, params: &PageReadParams) -> Served {
    let fields = params.fields.clone();
    let page_id = params.page_id.clone();
    Box::pin(async move {
        let document = Arc::clone(page.document());
        let observed_at = page.observed_at();
        let work = document.run.identity.metrics().counted_work().clone();
        let findings = crate::document::findings(&fields, &work)
            .map_err(|sentence| CallError::protocol(ProtocolFailure::InvalidParams, sentence))?;
        let base_url = document.base_url.clone();
        let read = on_tree(&document, move |tree| {
            let found = crate::document::found_in(tree, &findings);
            Fields::of(&fields, &work).read_at(found, base_url.as_str(), observed_at)
        })
        .await
        .ok_or_else(|| {
            CallError::new(
                &CLOSED,
                format!("the page `{}` is closed, or its Run ended", page_id.0),
                &serde_json::json!({ "page_id": page_id }),
            )
        })?;
        Ok(encoded(&PageRead {
            values: read.values,
            value_transforms: read.transforms,
            unread: read.unread,
        }))
    })
}

/// What a locator wait on a static document waits for.
#[derive(Clone, Copy)]
enum Wait {
    /// One element: `attached`.
    One,
    /// None: `detached`.
    None,
    /// A count of matches: `locator.wait_for_count`.
    Count(Count),
    /// The one element visible, or hidden or absent, as the markup shows
    /// it: `visible` or `hidden`.
    Shown(Shown),
}

/// Serves `locator.wait_for` on a document-tier page, escalating/refusing
/// composed, `by`-based, or frame-scoped locators to the browser.
pub(super) fn locator_wait_for(
    tiers: &Arc<ServedState>,
    page_id: &PageId,
    page: Arc<ServedPage>,
    params: &LocatorWaitForParams,
) -> Served {
    let wait = match params.state.unwrap_or_default() {
        ElementState::Attached => Wait::One,
        ElementState::Detached => Wait::None,
        ElementState::Visible => Wait::Shown(Shown::Visible),
        ElementState::Hidden => Wait::Shown(Shown::Hidden),
    };
    waited_locator(
        tiers,
        page_id,
        page,
        LOCATOR_WAIT_FOR.name,
        &params.locator,
        wait,
    )
}

/// Serves `locator.wait_for_count` on a document-tier page, escalating/refusing
/// composed, `by`-based, or frame-scoped locators to the browser.
pub(super) fn locator_wait_for_count(
    tiers: &Arc<ServedState>,
    page_id: &PageId,
    page: Arc<ServedPage>,
    params: &WaitForCountParams,
) -> Served {
    waited_locator(
        tiers,
        page_id,
        page,
        LOCATOR_WAIT_FOR_COUNT.name,
        &params.locator,
        Wait::Count(params.count),
    )
}

/// Serves a plain locator wait on the document tier, or validates and
/// escalates/refuses a composed, `by`-based, or frame-scoped locator that
/// needs the browser.
fn waited_locator(
    tiers: &Arc<ServedState>,
    page_id: &PageId,
    page: Arc<ServedPage>,
    operation: &'static str,
    locator: &goodfetch_protocol::page::Locator,
    wait: Wait,
) -> Served {
    if !locator.steps.is_empty() || locator.by.is_some() || !locator.frames.is_empty() {
        if let Err(error) =
            goodfetch_page::locator::validate(goodfetch_page::locator::LocatorRef::of(locator))
        {
            return ready(Err(error));
        }
        drop(page);
        return ready(Err(tiers.unserved(page_id, operation, true)));
    }
    waited(
        tiers,
        page_id,
        page,
        operation,
        locator.selector.clone(),
        wait,
    )
}

/// The wait `wait` on the served page `page_id`, answered at once when the
/// document already meets it; any other, which a static document never
/// meets later, is a call its tier cannot serve.
fn waited(
    tiers: &Arc<ServedState>,
    page_id: &PageId,
    page: Arc<ServedPage>,
    operation: &'static str,
    selector: String,
    wait: Wait,
) -> Served {
    let tiers = Arc::clone(tiers);
    let page_id = page_id.clone();
    Box::pin(async move {
        let document = Arc::clone(page.document());
        let work = document.run.identity.metrics().counted_work().clone();
        let met = on_tree(page.document(), move |tree| match wait {
            Wait::Shown(state) => {
                let shown = shown((tree, &document.html), &selector, &work)?;
                let met = shown == state || (state == Shown::Hidden && shown == Shown::Absent);
                met.then(|| encoded(&Reached {}))
            }
            Wait::One | Wait::None | Wait::Count(_) => {
                let count = matches((tree, &document.html), &selector, &work)?;
                match wait {
                    Wait::One => (count == 1).then(|| encoded(&Reached {})),
                    Wait::None => (count == 0).then(|| encoded(&Reached {})),
                    Wait::Count(bounds) => (bounds.min.is_none_or(|min| count >= min)
                        && bounds.max.is_none_or(|max| count <= max))
                    .then(|| encoded(&Counted { count })),
                    Wait::Shown(_) => None,
                }
            }
        })
        .await
        .flatten();
        met.ok_or_else(|| tiers.unserved(&page_id, operation, true))
    })
}

/// What `read` reads of the untouched tree of `document`, a served page's
/// document: its kept tree, which its owner lends the read while a handler
/// reads the page (ADR 0138), else a parse of its HTML for this read
/// alone, on the CPU pool; none once the kept tree's owner is gone, as its
/// Run stops.
#[expect(
    clippy::disallowed_methods,
    reason = "ADR 0138: a served page with no kept tree, a code-free crawl's, parsed for this read alone"
)]
pub(in crate::tiers) async fn on_tree<T, F>(document: &Arc<ServedDocument>, read: F) -> Option<T>
where
    F: FnOnce(&ParsedHtml) -> T + Send + 'static,
    T: Send + 'static,
{
    if let Some(tree) = &document.tree {
        return tree.read(read).await;
    }
    let served = Arc::clone(document);
    let run = &document.run.identity;
    let work = run.metrics().counted_work().clone();
    Some(
        run.owner()
            .handler_analysis(run.metrics().counted_work(), move || {
                read(&work.parse_html(CountedRow::PageParses, &served.html))
            })
            .await,
    )
}

/// How many elements of `tree`, the tree of the markup `html`, the CSS
/// selector `selector` matches; `None` when the markup alone cannot tell,
/// the selector being one the matcher does not parse or the document
/// holding a declarative shadow root.
pub(crate) fn matches(
    (tree, html): (&ParsedHtml, &str),
    selector: &str,
    work: &CountedWork,
) -> Option<u64> {
    if html.to_ascii_lowercase().contains("shadowrootmode") {
        return None;
    }
    let matcher = work.selector(CountedRow::PageSelectorCompilations, selector)?;
    u64::try_from(tree.select_matcher(&matcher).length()).ok()
}

/// Checks whether `operation` on the document-served `page` must be refused or
/// escalated before dispatching it.
fn check_served_gate(
    tiers: &ServedState,
    page_id: &PageId,
    page: &ServedPage,
    operation: &'static str,
) -> Option<Served> {
    if let Some(content_type) = page.not_document()
        && Row::of(operation).is_some_and(Row::reads_document)
    {
        return Some(ready(Err(not_document(content_type, operation))));
    }
    if let Some(call) = page.escalated() {
        return Some(ready(Err(tiers.unserved(page_id, call, false))));
    }
    let forced = page.choice().forced.is_some();
    match verdict(operation, &page.choice().tier, forced) {
        Some(Verdict::Serve(_)) => None,
        Some(Verdict::Escalate | Verdict::BrowserRequired) | None => {
            Some(ready(Err(tiers.unserved(page_id, operation, false))))
        }
    }
}

/// Handles calls on a live `light_browser` CDP page (`lightpanda serve`,
/// issue 1653): returns `None` to let `goodfetch-page` serve the call directly
/// on Lightpanda's CDP session, or `Some(Served)` when the call is
/// refused/escalated (`Layout`, `Gesture`) or served via the Session's HTTP
/// transport (`page.request` and its `response.body`, avoiding opening a
/// second target in Lightpanda).
fn answer_light(
    tiers: &Arc<ServedState>,
    page_id: &PageId,
    (choice, escalated, http, hand_over, stored_body): (
        crate::choice::TierChoice,
        Option<&'static str>,
        super::http_tier::HttpTier,
        Arc<HandOver>,
        Option<goodfetch_protocol::page::BodyHandle>,
    ),
    operation: &'static str,
    params: ReadParams<'_>,
) -> Option<Served> {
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

/// Whether the lease of `hand_over`, the attempt a served page belongs
/// to, still holds, so the page may send its call `operation` (ADRs 0003
/// and 0087).
///
/// # Errors
///
/// The error the lease check withholds the call with once it ended:
/// `attempt_ended`.
pub(super) fn leased(hand_over: &HandOver, operation: &str) -> Result<(), CallError> {
    hand_over
        .lease
        .check()
        .map_err(|ended| hand_over.lease.withheld(ended, operation))
}

#[cfg(test)]
mod tests;
