//! Selected non-HTML crawl document extraction via a confined process
//! Extractor Plugin (ADRs 0033 and 0119; spec #4755, #4860).
//!
//! Only responses whose exact MIME essence (`type/subtype`) is explicitly
//! named in the Label's `crawl.content_types` (`selects_exact`) are eligible;
//! wildcards (`*/*`, `type/*`) never invoke an Extractor Plugin. Each page
//! invokes the Plugin at most once (cached in a `OnceCell`), with zero HTML or
//! PDF parsing (`F1.parses = 0`, `F1.document_parses = 0`) and network call
//! backs forbidden (`forbid_network_callbacks = true`).

use std::sync::Arc;

use bytes::Bytes;
use data_encoding::BASE64;
use goodfetch_engine::CallError;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::plugin_kinds::Failure;
use goodfetch_engine::plugin_kinds::content_type_extractor::{
    PDF_CONTENT_TYPE, extractor_unsupported, settings_has_configured_plugins,
};
use goodfetch_engine::plugin_kinds::extractor::ExtractorDriver;
use goodfetch_engine::plugin_kinds::run_plugins::StartError;
use goodfetch_engine::plugin_store::Installed;
use goodfetch_engine::run::accounts::RunAccounts;
use goodfetch_engine::secrets::secret_error;
use goodfetch_engine::settings::{Resolved, RunSettings};
use goodfetch_extractor::BuiltIn;
use goodfetch_page::BrowserRun;
use goodfetch_protocol::convert::ConvertUnsupportedReason;
use goodfetch_protocol::page::{
    CONTENT_EXTRACTOR, FormatsParams, FormatsRequest, Metadata, PAGE_FORMATS, PageFormats,
};
use goodfetch_protocol::plugin::extractor::{ExtractContentParams, ExtractContentResult};
use goodfetch_protocol::settings::TIMEOUT_PLUGIN;
use tokio::sync::OnceCell;
use url::Url;

use super::calls::{Served, encoded, not_document};
use super::served::SelectedPdf;
use crate::content_types::ContentTypes;

/// Cached extraction state for a crawl request's own non-HTML response whose
/// exact MIME essence was selected in its Label's `crawl.content_types`.
#[derive(Clone)]
pub(in crate::tiers) struct SelectedPluginDoc {
    essence: String,
    url: String,
    body: Bytes,
    run: Arc<BrowserRun>,
    extracted: Arc<OnceCell<Result<ExtractContentResult, CallError>>>,
}

impl SelectedPluginDoc {
    /// Creates a [`SelectedPluginDoc`] only when `content_types` explicitly
    /// selects `essence` (`selects_exact`) and Plugin selection may apply.
    ///
    /// For `application/pdf` with no configured Plugins and a built-in
    /// `content.extractor`, returns `None` so built-in [`SelectedPdf`] runs
    /// with zero Plugin store file opens.
    pub(in crate::tiers) fn maybe_new(
        essence: &str,
        content_types: &ContentTypes,
        url: &str,
        body: &Bytes,
        run: &Arc<BrowserRun>,
    ) -> Option<Self> {
        if !content_types.selects_exact(essence) {
            return None;
        }
        let resolved = run.identity.settings().map(RunSettings::resolved);
        if essence == PDF_CONTENT_TYPE
            && !settings_has_configured_plugins(resolved)
            && configured_plugin_extractor(resolved).is_none()
        {
            return None;
        }
        Some(Self {
            essence: essence.to_owned(),
            url: url.to_owned(),
            body: body.clone(),
            run: Arc::clone(run),
            extracted: Arc::new(OnceCell::new()),
        })
    }

    /// Returns a fresh [`SelectedPluginDoc`] with replaced body bytes (used by
    /// `after_response` body replacement Hooks).
    pub(in crate::tiers) fn with_body(&self, body: Bytes) -> Self {
        Self {
            essence: self.essence.clone(),
            url: self.url.clone(),
            body,
            run: Arc::clone(&self.run),
            extracted: Arc::new(OnceCell::new()),
        }
    }

    /// Reads `params` from this selected non-HTML response via a confined
    /// process Extractor Plugin, caching the single Plugin invocation across
    /// repeated `page.formats` calls on the same page.
    ///
    /// Returns `Ok(None)` when no Extractor Plugin is registered for
    /// `self.essence`, letting the caller fall back to [`SelectedPdf`] or
    /// `response_not_document`.
    async fn try_formats(&self, params: &FormatsParams) -> Result<Option<PageFormats>, CallError> {
        let resolved = self.run.identity.settings().map(RunSettings::resolved);
        let Some(installed) = self.resolve_plugin(resolved).await? else {
            return Ok(None);
        };
        validate_plugin_page_formats(&self.essence, params)?;

        let result = self
            .extracted
            .get_or_init(|| self.invoke_once(installed, resolved))
            .await
            .clone()?;

        Ok(Some(project_page_formats(
            &self.url,
            &params.formats,
            &result,
        )))
    }

    async fn resolve_plugin(
        &self,
        resolved: Option<&Resolved>,
    ) -> Result<Option<Installed>, CallError> {
        let configured = configured_plugin_extractor(resolved);
        let resolved_plugin = self
            .run
            .plugins
            .resolve_content_type_extractor(&self.essence, configured, resolved)
            .await;
        match resolved_plugin {
            Ok(installed) => Ok(installed),
            // On a mixed crawl where `content.extractor` names a Plugin for
            // another non-HTML type (such as `.docx`), let built-in PDF still
            // read `application/pdf` unless the Plugin conflicts or is an
            // unconfined SDK handler.
            Err(err)
                if self.essence == PDF_CONTENT_TYPE
                    && configured.is_some()
                    && err
                        .details()
                        .and_then(|d| d.get("reason"))
                        .and_then(|v| v.as_str())
                        == Some("extractor_type_incompatible") =>
            {
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }

    async fn invoke_once(
        &self,
        installed: Installed,
        resolved: Option<&Resolved>,
    ) -> Result<ExtractContentResult, CallError> {
        let plugin_name = installed.manifest.name.clone();
        let extractor = self
            .run
            .plugins
            .process_extractor_for_content_type(
                installed,
                &self.essence,
                resolved,
                self.run.keys.secrets(),
            )
            .await
            .map_err(|error| match error {
                StartError::Refused(error) => error,
                StartError::Secret(error) => secret_error(&error),
            })?;

        let clock = self.run.identity.clock();
        let deadline = Deadline::of_resolved(resolved, &TIMEOUT_PLUGIN);
        let accounts = RunAccounts {
            identity: &self.run.identity,
            charging: &self.run.charging,
            trace: &self.run.trace,
        };
        let filename = Url::parse(&self.url).ok().and_then(|parsed| {
            parsed
                .path_segments()
                .and_then(|mut segments| segments.next_back())
                .filter(|segment| !segment.is_empty())
                .map(str::to_owned)
        });
        let params = ExtractContentParams {
            url: self.url.clone(),
            html: String::new(),
            handler: None,
            content_type: Some(self.essence.clone()),
            bytes: Some(BASE64.encode(&self.body)),
            filename,
        };

        let result = ExtractorDriver::new(&extractor, &accounts, &clock, &deadline)
            .with_counted_work(self.run.identity.metrics().counted_work())
            .with_forbid_network_callbacks(true)
            .content_for_params(params)
            .await
            .map_err(Failure::into_error)?;

        if self.run.trace.logs_provenance() {
            let entry = serde_json::json!({
                "action": "extract_content",
                "extractor": plugin_name,
                "content_type": self.essence,
                "form": "process",
                "confined": true,
                "confinement": extractor.confinement().as_str(),
                "url": self.url,
            });
            let _ = self.run.trace.provenance(entry).await;
        }
        Ok(result)
    }
}

/// Dispatches `page.formats` on a selected non-HTML crawl page, trying
/// `plugin_doc` first and falling back to `fallback_pdf` or
/// `response_not_document` when no Extractor Plugin matches.
pub(in crate::tiers) fn formats_call(
    plugin_doc: SelectedPluginDoc,
    fallback_pdf: Option<SelectedPdf>,
    params: &FormatsParams,
) -> Served {
    let params_owned = params.clone();
    Box::pin(async move {
        if let Some(formats) = plugin_doc.try_formats(&params_owned).await? {
            return Ok(encoded(&formats));
        }
        if let Some(pdf) = fallback_pdf {
            if params_owned.resolve.is_some() || params_owned.selection.is_some() {
                let err = goodfetch_extractor::ConvertError::Unsupported {
                    content_type: Some(PDF_CONTENT_TYPE.to_owned()),
                    reason: ConvertUnsupportedReason::IncompatibleFormats,
                    fix: "Passage `resolve` and `selection` apply only to HTML documents; omit them when reading a PDF with `page.formats`.".to_owned(),
                };
                return Err(goodfetch_page::map_convert_error(err, Some(pdf.url())));
            }
            let formats = pdf.formats(params_owned.formats).await?;
            return Ok(encoded(&formats));
        }
        Err(not_document(&plugin_doc.essence, PAGE_FORMATS.name))
    })
}

fn configured_plugin_extractor(resolved: Option<&Resolved>) -> Option<&str> {
    let name = resolved?.get::<&str>(&CONTENT_EXTRACTOR);
    BuiltIn::named(name).is_none().then_some(name)
}

fn validate_plugin_page_formats(essence: &str, params: &FormatsParams) -> Result<(), CallError> {
    if params.resolve.is_some() || params.selection.is_some() {
        return Err(extractor_unsupported(
            Some(essence),
            ConvertUnsupportedReason::IncompatibleFormats,
            "Passage `resolve` and `selection` apply only to HTML documents; omit them when reading a non-HTML document with an Extractor Plugin.".to_owned(),
        ));
    }
    let req = params.formats;
    if req.ocr.is_some() {
        return Err(extractor_unsupported(
            Some(essence),
            ConvertUnsupportedReason::OcrAssetsUnavailable,
            "Local OCR is not available for Extractor Plugin conversion; omit `ocr`.".to_owned(),
        ));
    }
    if req.html.is_some()
        || req.links.is_some()
        || req.images.is_some()
        || req.media.is_some()
        || req.tables.is_some()
        || req.contacts.is_some()
        || req.passages.is_some()
        || req.per_page_markdown.is_some()
        || req.layout.is_some()
    {
        return Err(extractor_unsupported(
            Some(essence),
            ConvertUnsupportedReason::IncompatibleFormats,
            format!(
                "Extractor Plugin extraction for `{essence}` supports `markdown`, `text`, and `metadata`; omit HTML-only or paginated formats."
            ),
        ));
    }
    Ok(())
}

fn project_page_formats(
    url: &str,
    request: &FormatsRequest,
    result: &ExtractContentResult,
) -> PageFormats {
    let markdown = request.markdown.map(|format| {
        if format.numbered_links() {
            goodfetch_extractor::number_markdown_links(&result.markdown)
        } else {
            result.markdown.clone()
        }
    });
    let metadata = request.metadata.map(|_| Metadata {
        title: result.title.clone(),
        description: None,
        canonical: None,
        lang: None,
        open_graph: Vec::new(),
        twitter: Vec::new(),
        json_ld: Vec::new(),
        microdata: Vec::new(),
        meta: result.metadata.clone(),
    });
    PageFormats {
        url: url.to_owned(),
        base_url: url.to_owned(),
        main_content: None,
        markdown,
        html: None,
        text: request.text.map(|_| result.text.clone()),
        links: None,
        images: None,
        media: None,
        tables: None,
        metadata,
        contacts: None,
        passages: None,
        resolved: None,
        text_status: None,
        pages: None,
        omissions: None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use goodfetch_protocol::page::{Asked, HtmlFormat, MarkdownFormat, PageId};

    use super::*;

    fn formats_params(formats: FormatsRequest) -> FormatsParams {
        FormatsParams {
            page_id: PageId("p1".to_owned()),
            formats,
            resolve: None,
            selection: None,
        }
    }

    #[test]
    fn validate_plugin_page_formats_accepts_markdown_text_metadata_and_refuses_others() {
        let ok = formats_params(FormatsRequest {
            markdown: Some(MarkdownFormat::Asked(Asked)),
            text: Some(Asked),
            metadata: Some(Asked),
            ..FormatsRequest::default()
        });
        assert!(validate_plugin_page_formats("application/x-custom", &ok).is_ok());

        for bad in [
            FormatsRequest {
                html: Some(HtmlFormat::Asked(Asked)),
                ..FormatsRequest::default()
            },
            FormatsRequest {
                links: Some(Asked),
                ..FormatsRequest::default()
            },
            FormatsRequest {
                passages: Some(Asked),
                ..FormatsRequest::default()
            },
            FormatsRequest {
                per_page_markdown: Some(Asked),
                ..FormatsRequest::default()
            },
            FormatsRequest {
                layout: Some(Asked),
                ..FormatsRequest::default()
            },
        ] {
            let err = validate_plugin_page_formats("application/x-custom", &formats_params(bad))
                .expect_err("incompatible format must be refused");
            assert_eq!(err.code(), "convert_format_unsupported");
            assert_eq!(
                err.details()
                    .and_then(|d| d.get("reason"))
                    .and_then(|v| v.as_str()),
                Some("incompatible_formats")
            );
        }

        let ocr = formats_params(FormatsRequest {
            ocr: Some(Asked),
            ..FormatsRequest::default()
        });
        let ocr_err = validate_plugin_page_formats("application/x-custom", &ocr)
            .expect_err("ocr must fail with ocr_assets_unavailable");
        assert_eq!(
            ocr_err
                .details()
                .and_then(|d| d.get("reason"))
                .and_then(|v| v.as_str()),
            Some("ocr_assets_unavailable")
        );
    }

    #[test]
    fn project_page_formats_maps_supported_fields_with_main_content_none() {
        let extracted = ExtractContentResult {
            title: Some("Custom Doc".to_owned()),
            text: "Hello custom".to_owned(),
            markdown: "# Custom Doc\n\nHello custom".to_owned(),
            metadata: BTreeMap::from([("author".to_owned(), "Ada".to_owned())]),
        };
        let req = FormatsRequest {
            markdown: Some(MarkdownFormat::Asked(Asked)),
            text: Some(Asked),
            metadata: Some(Asked),
            ..FormatsRequest::default()
        };
        let out = project_page_formats("https://example.test/doc.custom", &req, &extracted);
        assert_eq!(out.url, "https://example.test/doc.custom");
        assert_eq!(out.main_content, None);
        assert_eq!(
            out.markdown.as_deref(),
            Some("# Custom Doc\n\nHello custom")
        );
        assert_eq!(out.text.as_deref(), Some("Hello custom"));
        let meta = out.metadata.expect("metadata requested");
        assert_eq!(meta.title.as_deref(), Some("Custom Doc"));
        assert_eq!(meta.meta.get("author").map(String::as_str), Some("Ada"));
    }
}
