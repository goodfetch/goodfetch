//! Document content, format conversion, and field extraction operations
//! (`page.content`, `page.formats`, `page.read`; ADR 0007, ADR 0085).

use goodfetch_counted_work::Row;
use goodfetch_engine::settings::RunSettings;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_extractor::Serialization;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::read::{PAGE_READ, PageRead, PageReadParams};
use goodfetch_protocol::page::{
    FormatsParams, FormatsRequest, PAGE_CONTENT, PAGE_FORMATS, PageContent, PageContentParams,
    PageFormats, PageId,
};
use serde_json::Value;

use super::{Pages, clean_up, passage_invalid_error, plugin_extractor, served_formats};
use crate::cdp::{CdpPage, SerializedDocument};
use crate::extractor;
use crate::fields;
use crate::page_reads;
use crate::sessions::{OpenPage, PageEvent};
use crate::trace;

/// Records a `page.formats` Provenance entry, marking it unguarded while
/// external code (raw CDP session or Lent page) may read the page (ADR 0085).
async fn record_formats_provenance(page: &OpenPage, mut entry: Value) {
    if page.driver.access_info().other_code_may_read
        && let Some(object) = entry.as_object_mut()
    {
        object.insert("unguarded".to_owned(), serde_json::json!(true));
    }
    trace::provenance(&page.run.trace, entry).await;
}

impl Pages {
    /// Reads the page's current HTML document: on a document tier, returns the
    /// already-decoded HTML directly with zero parses or CPU hand-offs; on a
    /// browser tier, serializes the live DOM via [`page_reads::document`].
    #[tracing::instrument(name = "page", level = "debug", skip_all, fields(page_id = %params.page_id.0, operation = PAGE_CONTENT.name, run_id = tracing::field::Empty))]
    pub(super) async fn content(
        &self,
        params: PageContentParams,
        context: Option<&CallContext>,
    ) -> Result<PageContent, CallError> {
        if let Some(served) = self.product.document(&params.page_id) {
            tracing::Span::current().record("run_id", served.run.identity.id().as_str());
            return Ok(PageContent {
                content: served.html.to_string(),
            });
        }
        let deadline = |page: &OpenPage| page.driver.navigation_deadline(None);
        let (page, _) = self.open(&params.page_id, deadline, context).await?;
        tracing::Span::current().record("run_id", page.run.identity.id().as_str());
        let cdp = CdpPage::of(&page.driver);
        let for_model = context.is_some_and(CallContext::acts_for_model);
        let document = page
            .life
            .call(
                PageEvent::read(for_model),
                page_reads::document(&cdp, page.run.identity.settings()),
            )
            .await?;
        Ok(PageContent {
            content: Serialization::Dom.as_content(&document.html),
        })
    }

    /// The formats the request names, read from one serialization of the
    /// page's document, its shadow roots included, on a blocking thread of
    /// its Run's, with the Clean-up rules of its Session (or of its Run on a
    /// fetch-tier served document) applied before the main content (ADR 0047);
    /// Provenance records each call with the rules' version and what they
    /// removed.
    #[tracing::instrument(name = "page", level = "debug", skip_all, fields(page_id = %params.page_id.0, operation = PAGE_FORMATS.name, run_id = tracing::field::Empty))]
    pub(super) async fn formats(
        &self,
        params: FormatsParams,
        context: Option<&CallContext>,
    ) -> Result<PageFormats, CallError> {
        if let Some(served) = self.product.document(&params.page_id) {
            validate_html_page_formats(&params.formats)?;
            return self
                .served_formats(
                    &params.page_id,
                    params.formats,
                    params.resolve.as_ref(),
                    params.selection.as_ref(),
                    &served,
                )
                .await;
        }
        let deadline = |page: &OpenPage| page.driver.navigation_deadline(None);
        let (page, _) = self.open(&params.page_id, deadline, context).await?;
        tracing::Span::current().record("run_id", page.run.identity.id().as_str());
        validate_html_page_formats(&params.formats)?;
        let cdp = CdpPage::of(&page.driver);
        let for_model = context.is_some_and(CallContext::acts_for_model);
        let document = page
            .life
            .call(
                PageEvent::read(for_model),
                page_reads::document(&cdp, page.run.identity.settings()),
            )
            .await?;
        self.read_browser_formats(&page, params, document).await
    }

    /// Reads requested formats from an already-serialized browser `document`,
    /// running the built-in analysis pass and finishing through any configured
    /// Extractor Plugin.
    pub(super) async fn read_browser_formats(
        &self,
        page: &OpenPage,
        params: FormatsParams,
        document: SerializedDocument,
    ) -> Result<PageFormats, CallError> {
        let (request, resolve, selection) = (params.formats, params.resolve, params.selection);
        let (_, session) = self.sessions.own_settings(&page.session)?;
        let resolved = page.run.identity.settings().map(RunSettings::resolved);
        let label = page.driver.value().extractor();
        let (plugin, read_request, raw) = plugin_extractor::chosen_for_html(
            &page.run,
            plugin_extractor::HtmlPluginChoice {
                asked: request,
                resolve: resolve.as_ref(),
                selection: selection.as_ref(),
                resolved,
                session: &session,
                label,
                page: &page.settings,
            },
        )
        .await?;
        let extractor = extractor::chosen(resolved, (&session, label), &page.settings);
        let measure = page
            .run
            .trace
            .logs_provenance()
            .then(|| clean_up::ShareMeasure::of(resolved));
        let cosmetic = page.owner.cosmetic_rules();
        let clean_up_version = cosmetic.as_ref().map(|c| c.version.clone());
        let hidden = page.owner.runner_hidden();
        let work = page.run.identity.metrics().counted_work().clone();
        let resolve_needs_plugin =
            plugin.is_some() && plugin_extractor::resolve_needs_main(resolve.as_ref());
        let resolve_for_built_in = (!resolve_needs_plugin).then(|| resolve.clone()).flatten();
        let selection_for_built_in = (plugin.is_none()
            || request.passages_content() == goodfetch_protocol::page::MarkdownContent::Full)
            .then(|| selection.clone())
            .flatten();
        let needs_plugin_digest = plugin.is_some()
            && (((request.passages.is_some() || selection.is_some())
                && request.passages_content() != goodfetch_protocol::page::MarkdownContent::Full)
                || resolve_needs_plugin);
        let (read_result, raw, source_digest) = page
            .run
            .identity
            .owner()
            .analysis(page.run.identity.metrics().counted_work(), move || {
                let raw = raw.then(|| Serialization::Dom.as_content(&document.html));
                let source_digest = needs_plugin_digest
                    .then(|| goodfetch_extractor::source_sha256(document.html.as_bytes()));
                let read = clean_up::read_with_options(
                    clean_up::ReadRequest {
                        document: &document,
                        kept: None,
                        serialization: Serialization::Dom,
                        request: read_request,
                        extractor: extractor.extractor(),
                        measure,
                        cosmetic: cosmetic.as_ref(),
                        hidden: &hidden,
                        work: &work,
                    },
                    resolve_for_built_in.as_ref(),
                    selection_for_built_in.as_ref(),
                );
                (read, raw, source_digest)
            })
            .await;
        let (formats, read) = read_result.map_err(|details| passage_invalid_error(&details))?;
        if let Some(read) = read {
            page.owner.record_removed_fields(read.removed_fields());
            if let Some(entry) = read.entry(&params.page_id, Some(&page.session)) {
                record_formats_provenance(page, entry).await;
            }
        }
        plugin_extractor::answered(plugin_extractor::AnsweredInput {
            run: &page.run,
            plugin: plugin.as_deref(),
            asked: request,
            resolve,
            selection,
            read: formats,
            raw,
            source_digest,
            clean_up_version,
        })
        .await
    }

    /// Reads `request` from a fetch-tier `served` document, using any
    /// pre-computed formats ahead and recording removed fields and Provenance.
    pub(super) async fn served_formats(
        &self,
        page_id: &PageId,
        request: FormatsRequest,
        resolve: Option<&goodfetch_protocol::page::PassageRef>,
        selection: Option<&goodfetch_protocol::page::PassageSelection>,
        served: &crate::page_value::ServedDocument,
    ) -> Result<PageFormats, CallError> {
        tracing::Span::current().record("run_id", served.run.identity.id().as_str());
        served_formats::read(
            &self.interception,
            page_id,
            request,
            resolve,
            selection,
            served,
        )
        .await
    }

    /// The fields `params` declares, read from the browser page's document
    /// in one engine read (ADR 0147): each locator found by the page itself,
    /// as a served document's tree finds it, and each value read by the
    /// extractor's `fields` module. A field the page's Run refuses, or a
    /// locator the page does not read, is `invalid_params`. A page a fetch
    /// tier served answers `page.read` itself, never reaching here.
    #[tracing::instrument(name = "page", level = "debug", skip_all, fields(page_id = %params.page_id.0, operation = PAGE_READ.name, run_id = tracing::field::Empty))]
    pub(super) async fn read_fields(
        &self,
        params: PageReadParams,
        context: &CallContext,
    ) -> Result<PageRead, CallError> {
        let (page, _) = self
            .open(
                &params.page_id,
                |page| page.driver.navigation_deadline(None),
                Some(context),
            )
            .await?;
        tracing::Span::current().record("run_id", page.run.identity.id().as_str());
        let work = page.run.identity.metrics().counted_work();
        for (name, field) in &params.fields {
            goodfetch_extractor::fields::check(name, field, work).map_err(|sentence| {
                CallError::protocol(ProtocolFailure::InvalidParams, sentence)
            })?;
        }
        let declared = goodfetch_extractor::fields::Fields::of(&params.fields, work);
        let read_event = PageEvent::read(context.acts_for_model());
        let reading = page
            .life
            .call(read_event, page.owner.reads())
            .await?
            .counting(Row::PageFieldReadCommands);
        // A document replaced under the read is read once more in the next
        // one, as `page.evaluate`'s is.
        let mut answer = None;
        for _ in 0..2 {
            answer = page
                .life
                .call(
                    read_event,
                    reading.in_page(
                        fields::READ,
                        fields::argument(&params.fields),
                        PAGE_READ.name,
                    ),
                )
                .await?;
            if answer.is_some() {
                break;
            }
        }
        let answer = answer.ok_or_else(|| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                format!(
                    "The page's document went, or its fields' read threw, twice in a row as `{}` read it.",
                    PAGE_READ.name
                ),
            )
        })?;
        let answered = fields::answered(&answer, &params.fields, PAGE_READ.name)?;
        let read = declared.read_at(answered.found, &answered.base_url, page.observed_at());
        Ok(PageRead {
            values: read.values,
            value_transforms: read.transforms,
            unread: read.unread,
        })
    }
}

pub(super) fn validate_html_page_formats(formats: &FormatsRequest) -> Result<(), CallError> {
    goodfetch_extractor::validate_html_page_formats(formats)
        .map_err(|err| CallError::from_wire(err.into_error_object(None)))
}
