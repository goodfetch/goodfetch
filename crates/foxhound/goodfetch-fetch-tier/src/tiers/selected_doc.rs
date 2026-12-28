//! Unified selected non-HTML crawl document extraction (`SelectedDocument`)
//! covering confined process Extractor Plugins (`SelectedPluginDoc`) and all
//! eight built-in document families (`SelectedBuiltinDoc`) under one cached
//! handle on `ServedPage` and `NotDocument` (ADRs 0033 and 0119; specs #4755,
//! #4853–#4860, #4865, #5152).

use std::sync::{Arc, OnceLock};

use bytes::Bytes;
use encoding_rs::Encoding;
use goodfetch_engine::CallError;
use goodfetch_extractor::{
    ConvertError, DocumentParseOptions, ParsedDocument, is_builtin_document_content_type,
    parse_document, validate_document_page_formats,
};
use goodfetch_page::BrowserRun;
use goodfetch_protocol::page::passages::{PassageRef, PassageSelection};
use goodfetch_protocol::page::{
    FormatsParams, FormatsRequest, MarkdownFormat, PAGE_FORMATS, PageFormats,
};
use url::Url;

use super::calls::{Served, encoded, not_document};
use super::plugin_doc::SelectedPluginDoc;
use crate::content_types::ContentTypes;

/// Cached parse state for any built-in non-HTML document family (PDF, Word,
/// Spreadsheet/Presentation, Feed, Archive, Mail, Ebook, Source) explicitly
/// selected by its Label's `crawl.content_types` (specs #4853–#4859, #4865,
/// #5152).
#[derive(Clone)]
pub(in crate::tiers) struct SelectedBuiltinDoc {
    essence: String,
    url: String,
    declared_charset: Option<String>,
    forced_encoding: Option<&'static Encoding>,
    body: Bytes,
    run: Arc<BrowserRun>,
    parsed: Arc<OnceLock<Result<Arc<ParsedDocument>, ConvertError>>>,
}

impl SelectedBuiltinDoc {
    pub(in crate::tiers) fn new(
        essence: String,
        url: String,
        declared_charset: Option<String>,
        forced_encoding: Option<&'static Encoding>,
        body: Bytes,
        run: Arc<BrowserRun>,
    ) -> Self {
        Self {
            essence,
            url,
            declared_charset,
            forced_encoding,
            body,
            run,
            parsed: Arc::new(OnceLock::new()),
        }
    }

    pub(in crate::tiers) fn with_body(&self, body: Bytes) -> Self {
        Self::new(
            self.essence.clone(),
            self.url.clone(),
            self.declared_charset.clone(),
            self.forced_encoding,
            body,
            Arc::clone(&self.run),
        )
    }

    /// Reads `request` with optional passage citation resolution and local
    /// selection / token budgeting from this cached built-in document:
    ///
    /// - Validates format compatibility (including `resolve` and `selection`)
    ///   before parsing.
    /// - Offloads cold parse + projection in one `owner().analysis` handoff
    ///   (`F1.document_parses = 1`, `F1.analysis_handoffs = 1`).
    /// - Serves warm plain reads synchronously with zero extra handoff and zero
    ///   cloning of raw bytes.
    /// - Offloads CPU-heavy warm reads (`passages`, `selection`, `resolve`, or
    ///   `numbered_links`) onto `owner().handler_analysis`.
    pub(in crate::tiers) async fn formats_with_options(
        self,
        request: FormatsRequest,
        resolve: Option<PassageRef>,
        selection: Option<PassageSelection>,
    ) -> Result<PageFormats, CallError> {
        if let Err(err) = validate_document_page_formats(
            &self.essence,
            &request,
            resolve.as_ref(),
            selection.as_ref(),
        ) {
            return Err(CallError::from_wire(err.into_error_object(Some(&self.url))));
        }

        if let Some(cached) = self.parsed.get() {
            let parsed = match cached {
                Ok(parsed) => Arc::clone(parsed),
                Err(err) => {
                    return Err(CallError::from_wire(
                        err.clone().into_error_object(Some(&self.url)),
                    ));
                }
            };
            let needs_cpu_pool = request.passages.is_some()
                || selection.is_some()
                || resolve.is_some()
                || request.markdown.is_some_and(MarkdownFormat::numbered_links);
            if needs_cpu_pool {
                let body = self.body;
                let url = self.url;
                let work = self.run.identity.metrics().counted_work().clone();
                return self
                    .run
                    .identity
                    .owner()
                    .handler_analysis(&work, move || {
                        parsed
                            .page_formats_with_options(
                                Some(body.as_ref()),
                                &request,
                                resolve.as_ref(),
                                selection.as_ref(),
                                &url,
                            )
                            .map_err(|err| CallError::from_wire(err.into_error_object(Some(&url))))
                    })
                    .await;
            }
            return parsed
                .page_formats_with_options(
                    Some(self.body.as_ref()),
                    &request,
                    resolve.as_ref(),
                    selection.as_ref(),
                    &self.url,
                )
                .map_err(|err| CallError::from_wire(err.into_error_object(Some(&self.url))));
        }

        let body = self.body;
        let essence = self.essence;
        let url = self.url;
        let declared_charset = self.declared_charset;
        let forced_encoding = self.forced_encoding;
        let cache = self.parsed;
        let work = self.run.identity.metrics().counted_work().clone();
        let work_for_task = work.clone();
        self.run
            .identity
            .owner()
            .analysis(&work, move || {
                let parsed = cache
                    .get_or_init(|| {
                        let filename = filename_from_url(&url);
                        let opts = DocumentParseOptions {
                            filename: filename.as_deref(),
                            forced_encoding,
                            declared_charset: declared_charset.as_deref(),
                            ..DocumentParseOptions::default()
                        };
                        parse_document(&body, &essence, &opts, &work_for_task).map(Arc::new)
                    })
                    .as_ref()
                    .map_err(|err| {
                        CallError::from_wire(err.clone().into_error_object(Some(&url)))
                    })?;
                parsed
                    .page_formats_with_options(
                        Some(body.as_ref()),
                        &request,
                        resolve.as_ref(),
                        selection.as_ref(),
                        &url,
                    )
                    .map_err(|err| CallError::from_wire(err.into_error_object(Some(&url))))
            })
            .await
    }
}

/// Unified selected non-HTML document handle for an explicitly selected
/// `crawl.content_types` response, trying any matching confined process
/// Extractor Plugin first and falling back to the built-in reader or
/// `response_not_document`.
#[derive(Clone)]
pub(in crate::tiers) struct SelectedDocument {
    essence: String,
    plugin: Option<SelectedPluginDoc>,
    builtin: Option<SelectedBuiltinDoc>,
}

impl SelectedDocument {
    /// Creates a [`SelectedDocument`] only when `content_types` explicitly
    /// selects `essence` (`selects_exact`) and either an Extractor Plugin or a
    /// built-in non-HTML document family may read it.
    pub(in crate::tiers) fn maybe_new(
        essence: &str,
        content_types: &ContentTypes,
        url: &str,
        body: &Bytes,
        declared_charset: Option<String>,
        forced_encoding: Option<&'static Encoding>,
        run: &Arc<BrowserRun>,
    ) -> Option<Self> {
        if !content_types.selects_exact(essence) {
            return None;
        }
        let plugin = SelectedPluginDoc::maybe_new(essence, content_types, url, body, run);
        let builtin = is_builtin_document_content_type(essence).then(|| {
            SelectedBuiltinDoc::new(
                essence.to_owned(),
                url.to_owned(),
                declared_charset,
                forced_encoding,
                body.clone(),
                Arc::clone(run),
            )
        });
        if plugin.is_none() && builtin.is_none() {
            return None;
        }
        Some(Self {
            essence: essence.to_owned(),
            plugin,
            builtin,
        })
    }

    /// Returns a fresh [`SelectedDocument`] with replaced body bytes (used by
    /// `after_response` body replacement Hooks).
    pub(in crate::tiers) fn with_body(&self, body: Bytes) -> Self {
        Self {
            essence: self.essence.clone(),
            plugin: self
                .plugin
                .as_ref()
                .map(|plugin| plugin.with_body(body.clone())),
            builtin: self.builtin.as_ref().map(|builtin| builtin.with_body(body)),
        }
    }

    /// Reads `request` without passage resolution/selection (used by
    /// `FetchTiers::formats` for code-free crawls).
    pub(in crate::tiers) async fn formats(
        self,
        request: FormatsRequest,
    ) -> Result<PageFormats, CallError> {
        self.formats_with_options(request, None, None).await
    }

    /// Reads `request` with optional passage resolution and selection, trying
    /// any matching Extractor Plugin first and falling back to the built-in
    /// document reader or `response_not_document`.
    pub(in crate::tiers) async fn formats_with_options(
        self,
        request: FormatsRequest,
        resolve: Option<PassageRef>,
        selection: Option<PassageSelection>,
    ) -> Result<PageFormats, CallError> {
        if let Some(plugin) = self.plugin
            && let Some(formats) = plugin
                .try_formats(&request, resolve.as_ref(), selection.as_ref())
                .await?
        {
            return Ok(formats);
        }
        if let Some(builtin) = self.builtin {
            return builtin
                .formats_with_options(request, resolve, selection)
                .await;
        }
        Err(not_document(&self.essence, PAGE_FORMATS.name))
    }
}

/// Dispatches `page.formats` on a selected non-HTML crawl page.
pub(in crate::tiers) fn formats_call(doc: SelectedDocument, params: &FormatsParams) -> Served {
    let request = params.formats;
    let resolve = params.resolve.clone();
    let selection = params.selection.clone();
    Box::pin(async move {
        let formats = doc
            .formats_with_options(request, resolve, selection)
            .await?;
        Ok(encoded(&formats))
    })
}

/// Extracts the trailing non-empty path segment of `url` as a filename hint.
pub(in crate::tiers) fn filename_from_url(url: &str) -> Option<String> {
    Url::parse(url).ok().and_then(|parsed| {
        parsed
            .path_segments()
            .and_then(|mut segments| segments.next_back())
            .filter(|segment| !segment.is_empty())
            .map(str::to_owned)
    })
}
