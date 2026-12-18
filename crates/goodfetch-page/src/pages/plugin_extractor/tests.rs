//! The request a page's one read takes under an Extractor Plugin: the
//! cleaned page in place of what the Plugin answers.

use goodfetch_protocol::page::FormatsRequest;
use rstest::rstest;
use serde_json::{Value, json};

use super::cleaned_request;

/// `asked` read as a `page.formats` request.
fn request(asked: Value) -> FormatsRequest {
    serde_json::from_value(asked).unwrap()
}

/// The read keeps every format the Plugin does not answer, the whole
/// body's Markdown among them, and reads the cleaned page for it.
///
/// Covers: `setting:content.extractor`
#[rstest]
#[case::main_markdown_and_text(
    json!({ "markdown": true, "text": true, "links": true }),
    json!({ "html": { "kind": "cleaned" }, "links": true })
)]
#[case::fit(
    json!({ "markdown": { "content": "fit" }, "metadata": true }),
    json!({ "html": { "kind": "cleaned" }, "metadata": true })
)]
#[case::full_markdown(
    json!({ "markdown": { "content": "full" }, "text": true }),
    json!({ "markdown": { "content": "full" }, "html": { "kind": "cleaned" } })
)]
#[case::raw_html(
    json!({ "html": { "kind": "raw" }, "text": true }),
    json!({ "html": { "kind": "cleaned" } })
)]
#[case::passages_main(
    json!({ "passages": true, "links": true }),
    json!({ "html": { "kind": "cleaned" }, "links": true })
)]
#[case::passages_full(
    json!({ "markdown": { "content": "full" }, "passages": true }),
    json!({ "markdown": { "content": "full" }, "html": { "kind": "cleaned" }, "passages": true })
)]
fn the_read_takes_the_cleaned_page_for_the_plugin(#[case] asked: Value, #[case] read: Value) {
    assert_eq!(
        cleaned_request(request(asked), "kettle").unwrap(),
        request(read)
    );
}

/// A Plugin answers no main HTML.
///
/// Covers: `setting:content.extractor`
#[rstest]
fn the_main_html_is_refused(#[values(json!(true), json!({ "kind": "main" }))] html: Value) {
    let refused =
        cleaned_request(request(json!({ "html": html, "text": true })), "kettle").unwrap_err();

    assert_eq!(
        (refused.code(), refused.message().contains("`kettle`")),
        ("invalid_params", true)
    );
}

/// Regression (#4864/#4866): `chosen` activates a configured Extractor Plugin
/// on empty `formats: {}` when `selection` or a non-`full` `resolve` citation is
/// supplied, and skips the plugin when `resolve` cites a `content: "full"` extraction.
#[test]
fn chosen_activates_plugin_for_empty_formats_with_selection_or_non_full_resolve() {
    use goodfetch_engine::settings::Values;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::page::{PassageRef, PassageSelection, RangeUnit};
    use goodfetch_protocol::settings::SettingsLayer;

    use super::{candidate_plugin, plan_plugin_read};

    fn chosen(
        asked: FormatsRequest,
        resolve: Option<&PassageRef>,
        selection: Option<&PassageSelection>,
        run: Option<&goodfetch_engine::settings::Resolved>,
        scopes: (&Values, Option<goodfetch_extractor::BuiltIn>),
        page: &Values,
    ) -> Result<(Option<String>, FormatsRequest, bool), goodfetch_engine::CallError> {
        let Some(name) = candidate_plugin(asked, resolve, selection, run, scopes, page) else {
            return Ok((None, asked, false));
        };
        plan_plugin_read(asked, name)
    }

    let Value::Object(map) = json!({ "content": { "extractor": "kettle" } }) else {
        unreachable!("JSON object");
    };
    let page = Values::read(SettingsLayer::Run, &map, Product::Collie).unwrap();
    let session = Values::default();

    let selection = PassageSelection {
        query: Some("kites".to_owned()),
        ..PassageSelection::default()
    };
    let (plugin, read, _) = chosen(
        FormatsRequest::default(),
        None,
        Some(&selection),
        None,
        (&session, None),
        &page,
    )
    .expect("chosen succeeds");
    assert_eq!(plugin.as_deref(), Some("kettle"));
    assert_eq!(read, request(json!({ "html": { "kind": "cleaned" } })));

    let main_cite = PassageRef {
        source_sha256: "a".repeat(64),
        extraction: "kettle@plugin|main|none|rules:1|clean:none".to_owned(),
        start: 0,
        end: 5,
        unit: RangeUnit::Utf8Bytes,
        page: None,
        excerpt: None,
    };
    let (plugin, _, _) = chosen(
        FormatsRequest::default(),
        Some(&main_cite),
        None,
        None,
        (&session, None),
        &page,
    )
    .expect("chosen succeeds for main citation");
    assert_eq!(plugin.as_deref(), Some("kettle"));

    let full_cite = PassageRef {
        extraction: "dom_smoothie@0.18|full|none|rules:1|clean:none".to_owned(),
        ..main_cite
    };
    let (plugin, _, _) = chosen(
        FormatsRequest::default(),
        Some(&full_cite),
        None,
        None,
        (&session, None),
        &page,
    )
    .expect("chosen succeeds for full citation");
    assert_eq!(plugin, None);
}

/// Regression (#4864): `plugin_passages_and_resolve` forwards the active Clean-up
/// rules version and resolves citations using the citation's own slice (`fit` vs
/// `main`), independent of `asked.passages_content()`.
#[test]
fn plugin_passages_and_resolve_forwards_clean_up_version_and_resolve_slice() {
    use goodfetch_protocol::page::MarkdownContent;

    use super::{PluginPassagesInput, plugin_passages_and_resolve};

    let md = "# Notes\n\nPlugin extracted paragraph.\n".to_owned();
    let digest = goodfetch_extractor::source_sha256(b"<html><body><template shadowrootmode=\"open\">shadow</template><p>Plugin extracted paragraph.</p></body></html>");

    let (passages, _) = plugin_passages_and_resolve(PluginPassagesInput {
        name: "kettle",
        asked: request(json!({ "markdown": { "content": "fit" }, "passages": true })),
        resolve: None,
        selection: None,
        found: true,
        digest: &digest,
        clean_up_version: Some("clean-v42"),
        canonical_plugin_md: md.clone(),
        existing_passages: None,
        existing_resolved: None,
    })
    .expect("plugin passages succeed");
    let passages = passages.expect("passages present");
    assert_eq!(
        passages.extraction.clean_up_version.as_deref(),
        Some("clean-v42")
    );
    assert_eq!(passages.extraction.content, MarkdownContent::Fit);
    let fit_cite = &passages.passages[0].citation;

    // Resolving the `fit` citation when `asked` is empty (so `asked.passages_content()` is `Main`)
    // must use `fit` from `citation.extraction` and match `clean_up_version`.
    let (_, resolved) = plugin_passages_and_resolve(PluginPassagesInput {
        name: "kettle",
        asked: FormatsRequest::default(),
        resolve: Some(fit_cite),
        selection: None,
        found: true,
        digest: &digest,
        clean_up_version: Some("clean-v42"),
        canonical_plugin_md: md,
        existing_passages: None,
        existing_resolved: None,
    })
    .expect("fit plugin citation resolves");
    let resolved = resolved.expect("resolved present");
    assert_eq!(resolved.extraction.content, MarkdownContent::Fit);
    assert_eq!(
        resolved.extraction.clean_up_version.as_deref(),
        Some("clean-v42")
    );
    assert_eq!(resolved.excerpt, "Plugin extracted paragraph.");
}
