//! A browser page's formats read with an Extractor Plugin (spec #596): the
//! Clean-up rules apply as for a built-in (ADR 0047), in the same one read
//! of the page, which then serializes the cleaned page instead of finding
//! its main content; the Plugin `content.extractor` names reads that HTML
//! under `timeout.plugin` and answers the main content's Markdown and text,
//! which the call answers as page content (ADR 0014).
//!
//! A Plugin answers no main HTML, so `html` of kind `main` is refused, and
//! no "fit": `markdown` of content `fit` holds its Markdown as it answered.

use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::plugin_kinds::Failure;
use goodfetch_engine::plugin_kinds::extractor::ExtractorDriver;
use goodfetch_engine::plugin_kinds::run_plugins::StartError;
use goodfetch_engine::run::accounts::RunAccounts;
use goodfetch_engine::secrets::secret_error;
use goodfetch_engine::settings::{Resolved, RunSettings, Values};
use goodfetch_engine::{CallError, named};
use goodfetch_extractor::BuiltIn;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::{
    Asked, CONTENT_EXTRACTOR, FormatsRequest, HtmlFormat, HtmlKind, HtmlOptions, MainContent,
    MainContentSource, MarkdownContent, PASSAGE_INVALID, PageFormats, PassageRef, PassageSelection,
    Passages, ResolvedPassage,
};
use goodfetch_protocol::plugin::extractor::ExtractContentResult;
use goodfetch_protocol::settings::TIMEOUT_PLUGIN;
use url::Url;

use crate::browser_run::BrowserRun;
use crate::extractor;

/// Whether `resolve` cites a non-`full` extraction slice (`main` or `fit`)
/// that belongs to the configured Extractor Plugin when one is active.
pub(super) fn resolve_needs_main(resolve: Option<&PassageRef>) -> bool {
    resolve.is_some_and(|citation| {
        goodfetch_extractor::passages::content_from_extraction_id(&citation.extraction)
            .unwrap_or(MarkdownContent::Main)
            != MarkdownContent::Full
    })
}

/// Whether `selection` implies reading passages from main content (`main`/`fit`).
pub(super) fn selection_needs_main(
    asked: FormatsRequest,
    selection: Option<&PassageSelection>,
) -> bool {
    selection.is_some() && asked.passages_content() != MarkdownContent::Full
}

/// How a page whose formats are `asked` is read: the Extractor Plugin that
/// reads its main content, when `asked`, `resolve`, or `selection` names it
/// and the nearest of the Run's settings `run`, the Session's or the crawl
/// request's Label `scopes` and the page's settings `page` names one
/// ([`extractor::plugin`]); the request the page's one read takes; and
/// whether that read also keeps the page's raw HTML, which only a Plugin's
/// answer to a request for it needs.
///
/// # Errors
///
/// [`cleaned_request`]'s.
/// Inputs for choosing an Extractor Plugin on an HTML page without packing
/// scope tuples into positional parameters (`OD-03`).
pub(super) struct HtmlPluginChoice<'a> {
    pub(super) asked: FormatsRequest,
    pub(super) resolve: Option<&'a PassageRef>,
    pub(super) selection: Option<&'a PassageSelection>,
    pub(super) resolved: Option<&'a Resolved>,
    pub(super) session: &'a Values,
    pub(super) label: Option<BuiltIn>,
    pub(super) page: &'a Values,
}

/// Like [`chosen`], but skips an Extractor Plugin that explicitly declares
/// non-HTML `content_types` so HTML pages continue using the built-in reader
/// (#4860).
pub(super) async fn chosen_for_html(
    run: &BrowserRun,
    choice: HtmlPluginChoice<'_>,
) -> Result<(Option<String>, FormatsRequest, bool), CallError> {
    let Some(name) = candidate_plugin(
        choice.asked,
        choice.resolve,
        choice.selection,
        choice.resolved,
        (choice.session, choice.label),
        choice.page,
    ) else {
        return Ok((None, choice.asked, false));
    };
    if !run.plugins.extractor_handles_html(&name).await {
        return Ok((None, choice.asked, false));
    }
    plan_plugin_read(choice.asked, name)
}

fn candidate_plugin(
    asked: FormatsRequest,
    resolve: Option<&PassageRef>,
    selection: Option<&PassageSelection>,
    run: Option<&Resolved>,
    scopes: (&Values, Option<BuiltIn>),
    page: &Values,
) -> Option<String> {
    let needs_main = asked.reads_main_content()
        || resolve_needs_main(resolve)
        || selection_needs_main(asked, selection);
    needs_main
        .then(|| extractor::plugin(run, scopes, page))
        .flatten()
}

fn plan_plugin_read(
    asked: FormatsRequest,
    name: String,
) -> Result<(Option<String>, FormatsRequest, bool), CallError> {
    let raw = asked.html.map(HtmlFormat::kind) == Some(HtmlKind::Raw);
    let read = cleaned_request(asked, &name)?;
    Ok((Some(name), read, raw))
}

/// The request the page's one read takes when the Plugin `name` reads its
/// main content: `asked` without the formats the Plugin answers, the
/// Markdown of the main content or "fit" and `text`, and with the cleaned
/// page's HTML, which the Plugin reads.
///
/// # Errors
///
/// `invalid_params` when `asked` names `html` of kind `main`, which a
/// Plugin does not answer.
pub(super) fn cleaned_request(
    asked: FormatsRequest,
    name: &str,
) -> Result<FormatsRequest, CallError> {
    if asked.html.map(HtmlFormat::kind) == Some(HtmlKind::Main) {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!(
                "The Extractor Plugin `{name}` that {} names answers no main HTML: ask for `html` of kind `cleaned` or `raw`, or name a built-in step.",
                named::setting(CONTENT_EXTRACTOR.name),
            ),
        ));
    }
    Ok(FormatsRequest {
        markdown: asked
            .markdown
            .filter(|format| format.content() == MarkdownContent::Full),
        html: Some(HtmlFormat::Options(HtmlOptions {
            kind: HtmlKind::Cleaned,
        })),
        text: None,
        passages: asked
            .passages
            .filter(|_| asked.passages_content() == MarkdownContent::Full),
        ..asked
    })
}

/// Parameters for finishing a page's formats through an active Extractor Plugin.
pub(super) struct AnsweredInput<'a> {
    pub(super) run: &'a BrowserRun,
    pub(super) plugin: Option<&'a str>,
    pub(super) asked: FormatsRequest,
    pub(super) resolve: Option<PassageRef>,
    pub(super) selection: Option<PassageSelection>,
    pub(super) read: PageFormats,
    pub(super) raw: Option<String>,
    /// Precomputed SHA-256 of raw `document.html` bytes (from `TaskOwner::analysis`),
    /// matching built-in `formats.rs` even on shadow-DOM browser pages.
    pub(super) source_digest: Option<String>,
    /// Active Clean-up rules version applied during the page's one read, if any.
    pub(super) clean_up_version: Option<String>,
}

/// The formats `asked` names: `read`, what the page's one read answered,
/// as it is when no `plugin` reads the main content ([`chosen`]). With
/// the Plugin `plugin` of `run`, `read` answered [`cleaned_request`], its
/// `html` the cleaned page, and the Plugin reads the main content from it;
/// `raw` is the page's raw HTML when `asked` names it. The Plugin starts on
/// the Run's first call that names it, and each call is charged to the
/// Run's Usage and written in its Run trace.
///
/// CPU-heavy post-processing (link numbering, passage segmentation, local
/// ranking, exact `o200k_base` tokenization, citation resolution) runs on
/// `TaskOwner::analysis`, never blocking a Tokio async worker (ADR 0138).
///
/// # Errors
///
/// `extractor_unavailable` when no installed Extractor Plugin has the name
/// or it cannot start, `setting_invalid` naming the field of its settings
/// its schema refuses, `passage_invalid` when citation verification fails,
/// and the call's failure, as the Extractor's driver reads it, when the
/// Plugin fails it or the Run's Usage refuses it.
pub(super) async fn answered(input: AnsweredInput<'_>) -> Result<PageFormats, CallError> {
    let AnsweredInput {
        run,
        plugin,
        asked,
        resolve,
        selection,
        mut read,
        raw,
        source_digest,
        clean_up_version,
    } = input;

    let Some(name) = plugin else {
        return Ok(read);
    };
    let cleaned = read.html.take().unwrap_or_default();
    let html = match asked.html.map(HtmlFormat::kind) {
        Some(HtmlKind::Cleaned) => Some(cleaned.clone()),
        Some(HtmlKind::Raw) => raw,
        Some(HtmlKind::Main) | None => None,
    };
    let ExtractContentResult { text, markdown, .. } =
        invoke_plugin_extractor(run, name, &read.url, cleaned).await?;
    let found = !text.trim().is_empty() || !markdown.trim().is_empty();
    let reports_main_content =
        asked.reads_main_content() || selection_needs_main(asked, selection.as_ref());
    let (markdown_out, passages, resolved) = post_process_plugin_output(
        PluginPostProcessInput {
            run,
            name,
            asked,
            resolve,
            selection,
            found,
            markdown,
            source_digest,
            clean_up_version,
        },
        &mut read,
    )
    .await?;

    let main_content = reports_main_content.then_some(if found {
        MainContent::Found
    } else {
        MainContent::None
    });
    Ok(PageFormats {
        main_content,
        markdown: markdown_out,
        html,
        text: asked.text.map(|Asked| text),
        passages,
        resolved,
        ..read
    })
}

async fn invoke_plugin_extractor(
    run: &BrowserRun,
    name: &str,
    page_url: &str,
    cleaned: String,
) -> Result<ExtractContentResult, CallError> {
    let url = Url::parse(page_url).map_err(|error| {
        CallError::protocol(
            ProtocolFailure::InternalError,
            format!("the page's URL does not parse: {error}"),
        )
    })?;
    let settings = run.identity.settings().map(RunSettings::resolved);
    let extractor = run
        .plugins
        .extractor_for_run(name, settings, run.keys.secrets())
        .await
        .map_err(|error| match error {
            StartError::Refused(error) => error,
            StartError::Secret(error) => secret_error(&error),
        })?;
    let clock = run.identity.clock();
    let deadline = Deadline::of_resolved(settings, &TIMEOUT_PLUGIN);
    let accounts = RunAccounts {
        identity: &run.identity,
        charging: &run.charging,
        trace: &run.trace,
    };
    let result = ExtractorDriver::new(&extractor, &accounts, &clock, &deadline)
        .with_counted_work(run.identity.metrics().counted_work())
        .content(&url, cleaned)
        .await
        .map_err(Failure::into_error)?;
    record_extract_provenance(&run.trace, name, &extractor, &url).await;
    Ok(result)
}

struct PluginPostProcessInput<'a> {
    run: &'a BrowserRun,
    name: &'a str,
    asked: FormatsRequest,
    resolve: Option<PassageRef>,
    selection: Option<PassageSelection>,
    found: bool,
    markdown: String,
    source_digest: Option<String>,
    clean_up_version: Option<String>,
}

async fn post_process_plugin_output(
    input: PluginPostProcessInput<'_>,
    read: &mut PageFormats,
) -> Result<(Option<String>, Option<Passages>, Option<ResolvedPassage>), CallError> {
    let PluginPostProcessInput {
        run,
        name,
        asked,
        resolve,
        selection,
        found,
        markdown,
        source_digest,
        clean_up_version,
    } = input;
    let wants_plugin_passages = (asked.passages.is_some() || selection.is_some())
        && asked.passages_content() != MarkdownContent::Full;
    let resolve_for_plugin = resolve.filter(|citation| resolve_needs_main(Some(citation)));
    let needs_plugin_passages = wants_plugin_passages || resolve_for_plugin.is_some();
    let needs_numbering = asked
        .markdown
        .is_some_and(|f| f.content() != MarkdownContent::Full && f.numbered_links());

    if !(needs_numbering || needs_plugin_passages) {
        let markdown_out = match asked.markdown {
            Some(format) if format.content() == MarkdownContent::Full => read.markdown.take(),
            Some(_) => Some(markdown),
            None => None,
        };
        return Ok((markdown_out, read.passages.take(), read.resolved.take()));
    }

    let plugin_name = name.to_owned();
    let existing_markdown = read.markdown.take();
    let existing_passages = read.passages.take();
    let existing_resolved = read.resolved.take();
    run.identity
        .owner()
        .analysis(
            run.identity.metrics().counted_work(),
            move || -> Result<_, CallError> {
                let markdown_out = match asked.markdown {
                    Some(format) if format.content() == MarkdownContent::Full => existing_markdown,
                    Some(format) => Some(if format.numbered_links() {
                        goodfetch_extractor::number_markdown_links(&markdown)
                    } else {
                        markdown.clone()
                    }),
                    None => None,
                };
                if needs_plugin_passages {
                    let digest = source_digest.unwrap_or_default();
                    let (passages, resolved) = plugin_passages_and_resolve(PluginPassagesInput {
                        name: &plugin_name,
                        asked,
                        resolve: resolve_for_plugin.as_ref(),
                        selection: selection.as_ref(),
                        found,
                        digest: &digest,
                        clean_up_version: clean_up_version.as_deref(),
                        canonical_plugin_md: markdown,
                        existing_passages,
                        existing_resolved,
                    })?;
                    Ok((markdown_out, passages, resolved))
                } else {
                    Ok((markdown_out, existing_passages, existing_resolved))
                }
            },
        )
        .await
}

async fn record_extract_provenance(
    trace: &goodfetch_engine::run_trace::RunTrace,
    name: &str,
    extractor: &goodfetch_engine::plugin_kinds::extractor::RunExtractor,
    url: &Url,
) {
    let (form, confined) = if extractor.is_sdk_handler() {
        ("sdk_handler", false)
    } else {
        ("process", true)
    };
    crate::trace::provenance(
        trace,
        serde_json::json!({
            "action": "extract_content",
            "extractor": name,
            "form": form,
            "confined": confined,
            "confinement": extractor.confinement().as_str(),
            "url": url.as_str(),
        }),
    )
    .await;
}

struct PluginPassagesInput<'a> {
    name: &'a str,
    asked: FormatsRequest,
    resolve: Option<&'a PassageRef>,
    selection: Option<&'a PassageSelection>,
    found: bool,
    digest: &'a str,
    clean_up_version: Option<&'a str>,
    canonical_plugin_md: String,
    existing_passages: Option<Passages>,
    existing_resolved: Option<ResolvedPassage>,
}

fn plugin_passages_and_resolve(
    input: PluginPassagesInput<'_>,
) -> Result<(Option<Passages>, Option<ResolvedPassage>), CallError> {
    let PluginPassagesInput {
        name,
        asked,
        resolve,
        selection,
        found,
        digest,
        clean_up_version,
        canonical_plugin_md,
        existing_passages,
        existing_resolved,
    } = input;

    let src = if found {
        MainContentSource::Extractor
    } else {
        MainContentSource::None
    };
    let identity_for = |slice: MarkdownContent| {
        goodfetch_extractor::passages::extraction_identity(
            goodfetch_extractor::ExtractorIdentity {
                name: std::borrow::Cow::Owned(name.to_owned()),
                version: std::borrow::Cow::Borrowed("plugin"),
                readability: std::borrow::Cow::Borrowed("none"),
            },
            slice,
            clean_up_version,
            src,
        )
    };
    let canonical = goodfetch_extractor::CanonicalExtraction {
        markdown: canonical_plugin_md,
        page_spans: Vec::new(),
        unavailable_ranges: Vec::new(),
    };
    let passages_slice = asked.passages_content();
    let passages = if (asked.passages.is_some() || selection.is_some())
        && passages_slice != MarkdownContent::Full
    {
        Some(goodfetch_extractor::extract_passages_with_selection(
            &canonical,
            digest.to_owned(),
            identity_for(passages_slice),
            selection,
        ))
    } else {
        existing_passages
    };
    let resolved = if let Some(citation) = resolve {
        let resolve_slice =
            goodfetch_extractor::passages::content_from_extraction_id(&citation.extraction)
                .unwrap_or(MarkdownContent::Main);
        let resolved = goodfetch_extractor::resolve_in_canonical(
            citation,
            &canonical,
            digest,
            identity_for(resolve_slice),
        )
        .map_err(|details| CallError::new(&PASSAGE_INVALID, details.message.clone(), &details))?;
        Some(resolved)
    } else {
        existing_resolved
    };
    Ok((passages, resolved))
}

#[cfg(test)]
mod tests;
