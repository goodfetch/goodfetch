//! Selected non-HTML crawl document extraction via a confined process
//! Extractor Plugin (ADRs 0033 and 0119; spec #4755, #4860, #5152).
//!
//! Only responses whose exact MIME essence (`type/subtype`) is explicitly
//! named in the Label's `crawl.content_types` (`selects_exact`) are eligible;
//! wildcards (`*/*`, `type/*`) never invoke an Extractor Plugin. Each page
//! invokes the Plugin at most once (cached in a `OnceCell`), with zero HTML or
//! PDF parsing (`F1.parses = 0`, `F1.document_parses = 0`) and network call
//! backs forbidden (`forbid_network_callbacks = true`).

use std::sync::Arc;

use bytes::Bytes;
use goodfetch_engine::CallError;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::plugin_kinds::Failure;
use goodfetch_engine::plugin_kinds::content_type_extractor::{
    is_html_content_type, settings_has_configured_plugins,
};
use goodfetch_engine::plugin_kinds::extractor::ExtractorDriver;
use goodfetch_engine::plugin_kinds::run_plugins::StartError;
use goodfetch_engine::plugin_store::Installed;
use goodfetch_engine::run::accounts::RunAccounts;
use goodfetch_engine::secrets::secret_error;
use goodfetch_engine::settings::{Resolved, RunSettings};
use goodfetch_extractor::{
    BuiltIn, is_builtin_document_content_type, plugin_page_formats, validate_plugin_page_formats,
};
use goodfetch_page::BrowserRun;
use goodfetch_protocol::page::passages::{PassageRef, PassageSelection};
use goodfetch_protocol::page::{CONTENT_EXTRACTOR, FormatsRequest, PageFormats};
use goodfetch_protocol::plugin::extractor::ExtractContentResult;
use goodfetch_protocol::settings::TIMEOUT_PLUGIN;
use tokio::sync::OnceCell;

use super::selected_doc::filename_from_url;
use crate::content_types::ContentTypes;

/// Cached extraction state for a crawl request's own non-HTML response whose
/// exact MIME essence was selected in its Label's `crawl.content_types`.
#[derive(Clone)]
pub(in crate::tiers) struct SelectedPluginDoc {
    essence: String,
    url: String,
    body: Bytes,
    run: Arc<BrowserRun>,
    resolved: Arc<OnceCell<Result<Option<Installed>, CallError>>>,
    extracted: Arc<OnceCell<Result<ExtractContentResult, CallError>>>,
}

impl SelectedPluginDoc {
    /// Creates a [`SelectedPluginDoc`] only when `content_types` explicitly
    /// selects `essence` (`selects_exact`) and Plugin selection may apply.
    ///
    /// For any built-in document content type with no configured Plugins and a
    /// built-in `content.extractor`, returns `None` so the built-in reader runs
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
        if is_builtin_document_content_type(essence)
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
            resolved: Arc::new(OnceCell::new()),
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
            resolved: Arc::new(OnceCell::new()),
            extracted: Arc::new(OnceCell::new()),
        }
    }

    /// Reads `request` from this selected non-HTML response via a confined
    /// process Extractor Plugin, caching both Plugin resolution and the single
    /// Plugin invocation across repeated `page.formats` calls on the same page.
    ///
    /// Returns `Ok(None)` when no Extractor Plugin is registered for
    /// `self.essence`, letting the caller fall back to the built-in document
    /// reader or `response_not_document`.
    pub(in crate::tiers) async fn try_formats(
        &self,
        request: &FormatsRequest,
        resolve: Option<&PassageRef>,
        selection: Option<&PassageSelection>,
    ) -> Result<Option<PageFormats>, CallError> {
        if let Some(cached) = self.extracted.get() {
            validate_plugin_page_formats(&self.essence, request, resolve, selection)
                .map_err(|err| CallError::from_wire(err.into_error_object(Some(&self.url))))?;
            let result = cached.clone()?;
            let projected = plugin_page_formats(
                &self.essence,
                request,
                resolve,
                selection,
                &self.url,
                &result,
            )
            .map_err(|err| CallError::from_wire(err.into_error_object(Some(&self.url))))?;
            return Ok(Some(projected));
        }

        let resolved = self.run.identity.settings().map(RunSettings::resolved);
        let Some(installed) = self
            .resolved
            .get_or_init(|| self.resolve_plugin(resolved))
            .await
            .clone()?
        else {
            return Ok(None);
        };
        validate_plugin_page_formats(&self.essence, request, resolve, selection)
            .map_err(|err| CallError::from_wire(err.into_error_object(Some(&self.url))))?;

        let result = self
            .extracted
            .get_or_init(|| self.invoke_once(installed, resolved))
            .await
            .clone()?;

        let projected = plugin_page_formats(
            &self.essence,
            request,
            resolve,
            selection,
            &self.url,
            &result,
        )
        .map_err(|err| CallError::from_wire(err.into_error_object(Some(&self.url))))?;
        Ok(Some(projected))
    }

    async fn resolve_plugin(
        &self,
        resolved: Option<&Resolved>,
    ) -> Result<Option<Installed>, CallError> {
        let configured = configured_plugin_extractor(resolved);
        let is_builtin =
            is_html_content_type(&self.essence) || is_builtin_document_content_type(&self.essence);
        let resolved_plugin = self
            .run
            .plugins
            .resolve_content_type_extractor(&self.essence, configured, resolved, is_builtin)
            .await;
        match resolved_plugin {
            Ok(installed) => Ok(installed),
            // On a mixed crawl where `content.extractor` names a Plugin for
            // another non-HTML type (such as `.docx`), let built-in document
            // readers still read other built-in document families unless the
            // Plugin conflicts or is an unconfined SDK handler.
            Err(err)
                if is_builtin_document_content_type(&self.essence)
                    && configured.is_some()
                    && matches!(
                        err.details()
                            .and_then(|d| d.get("reason"))
                            .and_then(|v| v.as_str()),
                        Some("extractor_type_incompatible" | "extractor_type_absent")
                    ) =>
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
        let filename = filename_from_url(&self.url);

        let result = ExtractorDriver::new(&extractor, &accounts, &clock, &deadline)
            .with_counted_work(self.run.identity.metrics().counted_work())
            .content_for_document(&self.url, &self.essence, &self.body, filename.as_deref())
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

fn configured_plugin_extractor(resolved: Option<&Resolved>) -> Option<&str> {
    let name = resolved?.get::<&str>(&CONTENT_EXTRACTOR);
    BuiltIn::named(name).is_none().then_some(name)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use goodfetch_protocol::convert::DocumentTextStatus;
    use goodfetch_protocol::page::{
        Asked, HtmlFormat, MarkdownContent, MarkdownFormat, MarkdownOptions,
    };

    use super::*;

    #[test]
    fn validate_plugin_page_formats_accepts_markdown_text_metadata_and_refuses_others() {
        let ok = FormatsRequest {
            markdown: Some(MarkdownFormat::Asked(Asked)),
            text: Some(Asked),
            metadata: Some(Asked),
            ..FormatsRequest::default()
        };
        assert!(validate_plugin_page_formats("application/x-custom", &ok, None, None).is_ok());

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
            let err = validate_plugin_page_formats("application/x-custom", &bad, None, None)
                .map_err(|err| {
                    CallError::from_wire(
                        err.into_error_object(Some("https://example.test/doc.custom")),
                    )
                })
                .expect_err("incompatible format must be refused");
            assert_eq!(err.code(), "convert_format_unsupported");
            assert_eq!(
                err.details()
                    .and_then(|d| d.get("reason"))
                    .and_then(|v| v.as_str()),
                Some("incompatible_formats")
            );
        }

        let ocr = FormatsRequest {
            ocr: Some(Asked),
            ..FormatsRequest::default()
        };
        let ocr_err = validate_plugin_page_formats("application/x-custom", &ocr, None, None)
            .map_err(|err| {
                CallError::from_wire(err.into_error_object(Some("https://example.test/doc.custom")))
            })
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
            markdown: "# Custom Doc\n\nSee [docs](https://example.test/ref).".to_owned(),
            metadata: BTreeMap::from([("author".to_owned(), "Ada".to_owned())]),
        };
        let req = FormatsRequest {
            markdown: Some(MarkdownFormat::Options(MarkdownOptions {
                content: MarkdownContent::Full,
                numbered_links: true,
            })),
            text: Some(Asked),
            metadata: Some(Asked),
            ..FormatsRequest::default()
        };
        let out = plugin_page_formats(
            "application/x-custom",
            &req,
            None,
            None,
            "https://example.test/doc.custom",
            &extracted,
        )
        .expect("projection succeeds");
        assert_eq!(out.url, "https://example.test/doc.custom");
        assert_eq!(out.main_content, None);
        assert_eq!(out.text_status, Some(DocumentTextStatus::Present));
        assert!(
            out.markdown
                .as_deref()
                .unwrap_or_default()
                .contains("[1]: https://example.test/ref"),
            "numbered_links must rewrite inline links: {:?}",
            out.markdown
        );
        assert_eq!(out.text.as_deref(), Some("Hello custom"));
        let meta = out.metadata.expect("metadata requested");
        assert_eq!(meta.title.as_deref(), Some("Custom Doc"));
        assert_eq!(meta.meta.get("author").map(String::as_str), Some("Ada"));

        let empty = ExtractContentResult {
            title: None,
            text: "   ".to_owned(),
            markdown: String::new(),
            metadata: BTreeMap::new(),
        };
        let empty_out = plugin_page_formats(
            "application/x-custom",
            &req,
            None,
            None,
            "https://example.test/empty.custom",
            &empty,
        )
        .expect("empty projection succeeds");
        assert_eq!(
            empty_out.text_status,
            Some(DocumentTextStatus::InsufficientText)
        );
    }
}
