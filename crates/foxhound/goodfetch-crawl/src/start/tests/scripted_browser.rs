//! Scripted in-memory [`BrowserPages`] stand-in for `goodfetch-crawl` unit
//! tests (Spec #5154): serves browser and browser-backed `light_browser`
//! navigations, `BeforeNavigate` code Hooks, and `revisit.signature` reads
//! without launching a real browser subprocess.

#![expect(
    clippy::disallowed_types,
    reason = "in-memory test adapter records opens under plain locks, on no loom path"
)]

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::tls::ExceptionUsed;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_page::BrowserRun;
use goodfetch_page::blocks::Block;
use goodfetch_page::document_request::{DocumentRequest, Unread};
use goodfetch_page::page_value::{
    BeforeNavigate, BrowserPages, CosmeticSelectors, EngineFetch, EngineFetched, FetchObservation,
    FetchedBody, Opening, OwnFetch, PageValue, PooledSession, ServedFormatsAhead,
};
use goodfetch_protocol::page::{
    FormatsRequest, Navigated, PageFormats, PageId, PageResponse, SessionId,
};
use goodfetch_protocol::run::RunId;
use serde_json::{Value, json};

/// One scripted response returned when [`ScriptedBrowserPages`] opens a URL.
#[derive(Clone, Debug)]
pub(crate) struct ScriptedPageResponse {
    pub(crate) url: String,
    pub(crate) status: u16,
    pub(crate) headers: BTreeMap<String, String>,
    pub(crate) html: String,
}

impl ScriptedPageResponse {
    pub(crate) fn html(url: impl Into<String>, status: u16, html: impl Into<String>) -> Self {
        let mut headers = BTreeMap::new();
        headers.insert(
            "content-type".to_owned(),
            "text/html; charset=utf-8".to_owned(),
        );
        Self {
            url: url.into(),
            status,
            headers,
            html: html.into(),
        }
    }
}

type RespondFn = Box<dyn Fn(&str) -> ScriptedPageResponse + Send + Sync>;

/// In-memory [`BrowserPages`] adapter that invokes `before_navigate` with the
/// opened [`PageId`] before navigation and answers `revisit.signature` reads
/// with each opened page's HTML and base URL.
pub(crate) struct ScriptedBrowserPages {
    respond: RespondFn,
    next_id: AtomicU64,
    pages: Mutex<HashMap<PageId, ScriptedPageResponse>>,
    pub(crate) opened_ids: Mutex<Vec<PageId>>,
    pub(crate) closed_ids: Mutex<Vec<PageId>>,
    pub(crate) navigated_urls: Mutex<Vec<String>>,
}

impl ScriptedBrowserPages {
    pub(crate) fn new(
        respond: impl Fn(&str) -> ScriptedPageResponse + Send + Sync + 'static,
    ) -> Self {
        Self {
            respond: Box::new(respond),
            next_id: AtomicU64::new(1),
            pages: Mutex::new(HashMap::new()),
            opened_ids: Mutex::new(Vec::new()),
            closed_ids: Mutex::new(Vec::new()),
            navigated_urls: Mutex::new(Vec::new()),
        }
    }

    fn alloc_page_id(&self) -> PageId {
        let n = self.next_id.fetch_add(1, Ordering::SeqCst);
        PageId(format!("scripted-page-{n}"))
    }

    fn navigate_page(&self, page_id: &PageId, url: &str) -> Navigated {
        self.navigated_urls.lock().unwrap().push(url.to_owned());
        let resp = (self.respond)(url);
        let page_response = PageResponse {
            url: resp.url.clone(),
            status: resp.status,
            status_text: if resp.status == 200 {
                "OK".to_owned()
            } else {
                resp.status.to_string()
            },
            headers: resp.headers.clone(),
            encoding: Some("UTF-8".to_owned()),
            request_id: format!("req-{}", page_id.0),
            from_service_worker: false,
            redirect_chain: Vec::new(),
        };
        self.pages.lock().unwrap().insert(page_id.clone(), resp);
        Navigated {
            response: Some(page_response),
        }
    }
}

impl BrowserPages for ScriptedBrowserPages {
    fn open<'a>(
        &'a self,
        _run_id: &'a RunId,
        _pooled: &'a PooledSession,
        own: OwnFetch<'a>,
        _context: &'a CallContext,
    ) -> Opening<'a, Result<(PageId, Navigated), CallError>> {
        let page_id = self.alloc_page_id();
        self.opened_ids.lock().unwrap().push(page_id.clone());
        let navigated = self.navigate_page(&page_id, own.url);
        Box::pin(std::future::ready(Ok((page_id, navigated))))
    }

    fn open_with_before_navigation<'a, 'b: 'a>(
        &'a self,
        _run_id: &'a RunId,
        _pooled: &'a PooledSession,
        own: OwnFetch<'a>,
        before_navigate: Option<BeforeNavigate<'b>>,
        _context: &'a CallContext,
    ) -> Opening<'a, Result<(PageId, Navigated), CallError>> {
        let page_id = self.alloc_page_id();
        self.opened_ids.lock().unwrap().push(page_id.clone());
        let url = own.url.to_owned();
        Box::pin(async move {
            if let Some(before_navigate) = before_navigate {
                before_navigate(page_id.clone()).await?;
            }
            let navigated = self.navigate_page(&page_id, &url);
            Ok((page_id, navigated))
        })
    }

    fn close<'a>(&'a self, page_id: &'a PageId) -> Opening<'a, ()> {
        self.pages.lock().unwrap().remove(page_id);
        self.closed_ids.lock().unwrap().push(page_id.clone());
        Box::pin(std::future::ready(()))
    }

    fn retire<'a>(
        &'a self,
        _run_id: &'a RunId,
        _pooled: &'a SessionId,
        _context: &'a CallContext,
    ) -> Opening<'a, Result<(), CallError>> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn fetch<'a>(
        &'a self,
        _run_id: &'a RunId,
        _pooled: &'a PooledSession,
        _value: PageValue,
        request: &'a EngineFetch,
        _context: &'a CallContext,
    ) -> Opening<'a, Result<EngineFetched, CallError>> {
        let url = request.url.clone();
        Box::pin(std::future::ready(Ok(EngineFetched {
            url,
            status: 200,
            headers: Vec::new(),
            body: FetchedBody::Whole(Vec::new()),
            forwarded: false,
            observation: FetchObservation::Live,
        })))
    }

    fn document_request<'a>(
        &'a self,
        _run: &'a RunIdentity,
    ) -> Opening<'a, Result<Option<DocumentRequest>, Unread>> {
        Box::pin(std::future::ready(Ok(None)))
    }

    fn certificate_exception<'a>(
        &'a self,
        _page_id: &'a PageId,
        _host: &'a str,
    ) -> Opening<'a, Option<ExceptionUsed>> {
        Box::pin(std::future::ready(None))
    }

    fn read<'a>(
        &'a self,
        page_id: &'a PageId,
        _function: &'static str,
        _argument: Value,
        _cosmetic: CosmeticSelectors,
        operation: &'static str,
    ) -> Opening<'a, Result<Option<Value>, CallError>> {
        let answer = if operation == "revisit.signature" {
            self.pages
                .lock()
                .unwrap()
                .get(page_id)
                .map(|page| json!({ "html": page.html, "base": page.url }))
        } else {
            None
        };
        Box::pin(std::future::ready(Ok(answer)))
    }

    fn formats<'a>(
        &'a self,
        _page_id: &'a PageId,
        _request: FormatsRequest,
    ) -> Opening<'a, Result<PageFormats, CallError>> {
        unreachable!("formats not called in scripted browser test")
    }

    fn served_formats<'a>(
        &'a self,
        _run: &'a BrowserRun,
        _request: FormatsRequest,
        _label: Option<goodfetch_fetch_tier::BuiltIn>,
    ) -> Opening<'a, Option<Arc<dyn ServedFormatsAhead>>> {
        Box::pin(std::future::ready(None))
    }

    fn prepare_served_formats(&self, _run: &BrowserRun) {}

    fn classify(&self, _response: &PageResponse, _markup: &str) -> Option<Block> {
        None
    }
}
