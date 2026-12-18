//! The formats request and the schema of its result (ADR 0103).

use rstest::rstest;
use serde_json::{Value, json};

use super::{
    EXTRACTOR_NAME_SHAPE, ExtractorName, FormatsRequest, HtmlFormat, HtmlKind, MarkdownContent,
    MarkdownFormat, page_formats_schema,
};

#[expect(
    clippy::disallowed_methods,
    reason = "a test's own validator, on no Shared path (ADR 0140)"
)]
fn valid(schema: &Value, instance: &Value) -> bool {
    jsonschema::validator_for(schema)
        .expect("the result's schema is a JSON Schema")
        .is_valid(instance)
}

fn request(value: Value) -> FormatsRequest {
    serde_json::from_value(value).unwrap()
}

/// Covers: story:6-66
#[rstest]
#[case::markdown_given(json!({ "url": "https://a.test/", "base_url": "https://a.test/", "main_content": "found", "markdown": "# A" }), true)]
#[case::markdown_empty_with_no_main_content(json!({ "url": "https://a.test/", "base_url": "https://a.test/", "main_content": "none", "markdown": "" }), true)]
#[case::markdown_missing(json!({ "url": "https://a.test/", "base_url": "https://a.test/", "main_content": "found" }), false)]
#[case::main_content_missing(json!({ "url": "https://a.test/", "base_url": "https://a.test/", "markdown": "# A" }), false)]
#[case::base_url_missing(json!({ "url": "https://a.test/", "main_content": "found", "markdown": "# A" }), false)]
#[case::main_content_unknown(json!({ "url": "https://a.test/", "base_url": "https://a.test/", "main_content": "partial", "markdown": "# A" }), false)]
#[case::a_format_not_asked(json!({ "url": "https://a.test/", "base_url": "https://a.test/", "main_content": "found", "markdown": "# A", "html": "<h1>A</h1>" }), false)]
fn the_schema_of_a_markdown_requests_result_holds_markdown_and_the_envelope(
    #[case] result: Value,
    #[case] holds: bool,
) {
    let schema = page_formats_schema(&request(json!({ "markdown": true })));

    assert_eq!(valid(&schema, &result), holds);
}

/// Covers: story:6-66, story:6-8
#[rstest]
#[case::the_envelope_alone(json!({ "url": "https://a.test/", "base_url": "https://a.test/" }), true)]
#[case::main_content_not_asked(json!({ "url": "https://a.test/", "base_url": "https://a.test/", "main_content": "none" }), false)]
#[case::markdown_not_asked(json!({ "url": "https://a.test/", "base_url": "https://a.test/", "markdown": "# A" }), false)]
fn the_schema_of_an_empty_requests_result_has_no_format(
    #[case] result: Value,
    #[case] holds: bool,
) {
    let schema = page_formats_schema(&request(json!({})));

    assert_eq!(valid(&schema, &result), holds);
}

#[rstest]
#[case::true_(json!({ "markdown": true }))]
#[case::options(json!({ "markdown": { "content": "main" } }))]
fn markdown_is_asked_for_as_true_or_its_options_and_holds_the_main_content(#[case] value: Value) {
    let request = request(value);

    assert_eq!(
        request.markdown.map(MarkdownFormat::content),
        Some(MarkdownContent::Main)
    );
}

/// Covers: story:6-2
#[rstest]
#[case::main(json!({ "content": "main" }), MarkdownContent::Main)]
#[case::full(json!({ "content": "full" }), MarkdownContent::Full)]
#[case::fit(json!({ "content": "fit" }), MarkdownContent::Fit)]
fn markdown_holds_the_content_its_options_name(
    #[case] options: Value,
    #[case] content: MarkdownContent,
) {
    let request = request(json!({ "markdown": options }));

    assert_eq!(request.markdown.map(MarkdownFormat::content), Some(content));
}

/// Covers: story:6-3
#[rstest]
#[case::true_(json!(true), HtmlKind::Main)]
#[case::raw(json!({ "kind": "raw" }), HtmlKind::Raw)]
#[case::cleaned(json!({ "kind": "cleaned" }), HtmlKind::Cleaned)]
#[case::main(json!({ "kind": "main" }), HtmlKind::Main)]
fn html_holds_the_kind_its_options_name_and_the_main_content_by_default(
    #[case] options: Value,
    #[case] kind: HtmlKind,
) {
    let request = request(json!({ "html": options }));

    assert_eq!(request.html.map(HtmlFormat::kind), Some(kind));
}

/// Covers: story:6-3
#[test]
fn the_schema_of_an_html_and_text_requests_result_holds_both() {
    let schema = page_formats_schema(&request(json!({ "html": true, "text": true })));
    let envelope =
        json!({ "url": "https://a.test/", "base_url": "https://a.test/", "main_content": "found" });
    let mut both = envelope.clone();
    both["html"] = json!("<p>A</p>");
    both["text"] = json!("A");
    let mut html_only = envelope;
    html_only["html"] = json!("<p>A</p>");

    assert_eq!(
        (valid(&schema, &both), valid(&schema, &html_only)),
        (true, false)
    );
}

#[rstest]
#[case::false_(json!({ "markdown": false }))]
#[case::options_without_content(json!({ "markdown": {} }))]
#[case::an_unknown_content(json!({ "markdown": { "content": "everything" } }))]
#[case::an_unknown_format(json!({ "screenshot": true }))]
#[case::an_unknown_kind(json!({ "html": { "kind": "pretty" } }))]
#[case::an_unknown_option(json!({ "html": { "kind": "raw", "pretty": true } }))]
#[case::text_with_options(json!({ "text": { "content": "full" } }))]
fn a_request_naming_no_format_the_protocol_has_is_refused(#[case] value: Value) {
    let parsed = serde_json::from_value::<FormatsRequest>(value);

    assert!(parsed.is_err(), "{parsed:?}");
}

/// The result of a request for the page's references and tables, each
/// field given.
fn references_and_tables() -> Value {
    json!({
        "url": "https://a.test/",
        "base_url": "https://a.test/",
        "links": [
            { "url": "https://a.test/b", "href": "b", "text": "B", "rel": ["next"] },
            { "url": null, "href": "http://[::1", "text": "Broken", "rel": [] },
        ],
        "images": [{ "url": "https://a.test/c.png", "src": "c.png", "alt": null }],
        "media": [{ "url": "https://a.test/d.mp4", "src": "d.mp4", "kind": "video", "type": "video/mp4" }],
        "tables": [{ "caption": "E", "header_rows": [["", "F"]], "body_rows": [["G", "1"]] }],
    })
}

/// Covers: story:6-4, story:6-5
#[rstest]
#[case::every_field_given_a_url_that_does_not_parse_null(references_and_tables(), true)]
#[case::a_link_without_its_url(remove(references_and_tables(), "/links/0", "url"), false)]
#[case::an_image_without_its_alt(remove(references_and_tables(), "/images/0", "alt"), false)]
#[case::media_of_an_unknown_kind(set(references_and_tables(), "/media/0/kind", json!("image")), false)]
#[case::a_table_without_its_caption(remove(references_and_tables(), "/tables/0", "caption"), false)]
#[case::the_tables_missing(remove(references_and_tables(), "", "tables"), false)]
fn the_schema_of_a_references_and_tables_requests_result_holds_each(
    #[case] result: Value,
    #[case] holds: bool,
) {
    let schema = page_formats_schema(&request(
        json!({ "links": true, "images": true, "media": true, "tables": true }),
    ));

    assert_eq!(valid(&schema, &result), holds);
}

/// `value` without the field `field` of the object at `pointer`.
fn remove(mut value: Value, pointer: &str, field: &str) -> Value {
    value
        .pointer_mut(pointer)
        .and_then(Value::as_object_mut)
        .map(|object| object.remove(field));
    value
}

/// `value` with `replacement` at `pointer`.
fn set(mut value: Value, pointer: &str, replacement: Value) -> Value {
    if let Some(slot) = value.pointer_mut(pointer) {
        *slot = replacement;
    }
    value
}

/// Covers: story:6-4, story:6-5
#[rstest]
#[case::links(json!({ "links": { "rel": true } }))]
#[case::images_false(json!({ "images": false }))]
#[case::tables_with_options(json!({ "tables": { "headers": true } }))]
fn references_and_tables_are_asked_for_with_true_alone(#[case] value: Value) {
    let parsed = serde_json::from_value::<FormatsRequest>(value);

    assert!(parsed.is_err(), "{parsed:?}");
}

/// The result of a request for the page's metadata and contacts, each
/// field given.
fn metadata_and_contacts() -> Value {
    json!({
        "url": "https://a.test/",
        "base_url": "https://a.test/",
        "metadata": {
            "title": "A",
            "description": null,
            "canonical": "https://a.test/a",
            "lang": "fr-FR",
            "open_graph": [{ "property": "og:title", "content": "A" }],
            "twitter": [{ "property": "twitter:card", "content": "summary" }],
            "json_ld": [{ "@context": "https://schema.org", "@type": "Thing" }],
            "microdata": [{
                "type": ["https://schema.org/Product"],
                "id": null,
                "properties": { "name": ["A"], "offers": [{ "type": [], "id": null, "properties": { "price": ["1"] } }] },
            }],
            "meta": { "author": "B" },
        },
        "contacts": {
            "emails": [{ "value": "a@a.test", "text": "Write to us" }],
            "phones": [
                { "value": "01 23 45 67 89", "text": "01 23 45 67 89", "e164": "+33123456789" },
                { "value": "0123", "text": "Call", "e164": null },
            ],
            "social": [{ "value": "https://github.com/a", "text": "A on GitHub", "network": "github" }],
        },
    })
}

/// Covers: story:6-6, story:6-7
#[rstest]
#[case::every_field_given(metadata_and_contacts(), true)]
#[case::a_title_missing(remove(metadata_and_contacts(), "/metadata", "title"), false)]
#[case::json_ld_missing(remove(metadata_and_contacts(), "/metadata", "json_ld"), false)]
#[case::a_microdata_item_without_its_id(
    remove(metadata_and_contacts(), "/metadata/microdata/0", "id"),
    false
)]
#[case::a_microdata_value_neither_text_nor_item(set(metadata_and_contacts(), "/metadata/microdata/0/properties/name/0", json!(1)), false)]
#[case::a_phone_without_e164(remove(metadata_and_contacts(), "/contacts/phones/1", "e164"), false)]
#[case::a_profile_of_an_unknown_network(set(metadata_and_contacts(), "/contacts/social/0/network", json!("myspace")), false)]
#[case::the_contacts_missing(remove(metadata_and_contacts(), "", "contacts"), false)]
fn the_schema_of_a_metadata_and_contacts_requests_result_holds_each(
    #[case] result: Value,
    #[case] holds: bool,
) {
    let schema = page_formats_schema(&request(json!({ "metadata": true, "contacts": true })));

    assert_eq!(valid(&schema, &result), holds);
}

#[rstest]
#[case::a_plugins("kettle")]
#[case::a_dotted_one(".kettle")]
#[case::a_built_in("dom_smoothie")]
fn an_extractors_name_is_text_with_no_path_in_it(#[case] name: &str) {
    let parsed = serde_json::from_value::<ExtractorName>(json!(name));

    assert_eq!(
        (
            parsed.map(|name| name.as_str().to_owned()).ok(),
            (EXTRACTOR_NAME_SHAPE.check)(&json!(name)),
            valid(&(EXTRACTOR_NAME_SHAPE.schema)(), &json!(name)),
        ),
        (Some(name.to_owned()), Ok(()), true)
    );
}

#[rstest]
#[case::empty("")]
#[case::the_folder(".")]
#[case::its_parent("..")]
#[case::a_path("a/b")]
#[case::a_windows_path("a\\b")]
#[case::a_control_character("a\u{7}b")]
fn a_name_holding_a_path_names_no_extractor(#[case] name: &str) {
    let parsed = serde_json::from_value::<ExtractorName>(json!(name));

    assert_eq!(
        (
            parsed.is_err(),
            (EXTRACTOR_NAME_SHAPE.check)(&json!(name)).is_err(),
            valid(&(EXTRACTOR_NAME_SHAPE.schema)(), &json!(name)),
        ),
        (true, true, false)
    );
}

#[test]
fn the_built_in_extractors_names_are_the_content_extractors() {
    let built_in = [ExtractorName::DOM_SMOOTHIE, ExtractorName::TRAFILATURA];

    assert_eq!(built_in.map(String::from), super::CONTENT_EXTRACTORS);
}

/// Covers: story:6-6, story:6-7
#[rstest]
#[case::metadata_with_options(json!({ "metadata": { "json_ld": true } }))]
#[case::contacts_false(json!({ "contacts": false }))]
fn metadata_and_contacts_are_asked_for_with_true_alone(#[case] value: Value) {
    let parsed = serde_json::from_value::<FormatsRequest>(value);

    assert!(parsed.is_err(), "{parsed:?}");
}

#[rstest]
#[case::pdf_markdown_without_main_content(
    json!({ "markdown": true }),
    json!({
        "url": "https://a.test/report.pdf",
        "base_url": "https://a.test/report.pdf",
        "markdown": "# Report",
        "text_status": "present",
        "pages": [{ "page": 1, "status": "text", "text": "Report" }],
    }),
    true
)]
#[case::pdf_markdown_with_omissions(
    json!({ "markdown": true, "per_page_markdown": true, "layout": true }),
    json!({
        "url": "https://a.test/report.pdf",
        "base_url": "https://a.test/report.pdf",
        "markdown": "# Report",
        "text_status": "present",
        "pages": [
            { "page": 1, "status": "text", "text": "Report", "markdown": "# Report", "layout": [] },
            { "page": 2, "status": "scanned", "omission_reason": "scanned_no_selectable_text" },
        ],
        "omissions": [{ "page": 2, "reason": "scanned_no_selectable_text" }],
    }),
    true
)]
#[case::pdf_markdown_rejects_fabricated_main_content(
    json!({ "markdown": true }),
    json!({
        "url": "https://a.test/report.pdf",
        "base_url": "https://a.test/report.pdf",
        "main_content": "found",
        "markdown": "# Report",
        "text_status": "present",
        "pages": [{ "page": 1, "status": "text", "text": "Report" }],
    }),
    false
)]
#[case::pdf_metadata_only(
    json!({ "metadata": true }),
    json!({
        "url": "https://a.test/report.pdf",
        "base_url": "https://a.test/report.pdf",
        "metadata": {
            "title": "Annual Report",
            "description": null,
            "canonical": null,
            "lang": null,
            "open_graph": [],
            "twitter": [],
            "json_ld": [],
            "microdata": [],
            "meta": { "author": "Finance" },
        },
        "text_status": "present",
        "pages": [{ "page": 1, "status": "text", "text": "Report" }],
    }),
    true
)]
#[case::pdf_passages_only(
    json!({ "passages": true }),
    json!({
        "url": "https://a.test/report.pdf",
        "base_url": "https://a.test/report.pdf",
        "passages": {
            "source_sha256": "0000000000000000000000000000000000000000000000000000000000000000",
            "extraction": {
                "id": "pdf_reader@1|full|full|rules:1|clean:none",
                "extractor": "pdf_reader",
                "extractor_version": "1",
                "content": "full",
                "readability": "none",
                "rules_version": "1",
                "main_content_source": "full",
            },
            "passages": [],
            "unavailable_ranges": [],
            "chunks": [],
        },
        "text_status": "present",
        "pages": [{ "page": 1, "status": "text", "text": "Report" }],
    }),
    true
)]
#[case::pdf_markdown_and_passages_with_omissions(
    json!({ "markdown": true, "passages": true }),
    json!({
        "url": "https://a.test/report.pdf",
        "base_url": "https://a.test/report.pdf",
        "markdown": "# Report",
        "passages": {
            "source_sha256": "0000000000000000000000000000000000000000000000000000000000000000",
            "extraction": {
                "id": "pdf_reader@1|full|full|rules:1|clean:none",
                "extractor": "pdf_reader",
                "extractor_version": "1",
                "content": "full",
                "readability": "none",
                "rules_version": "1",
                "main_content_source": "full",
            },
            "passages": [],
            "unavailable_ranges": [
                { "start": 8, "end": 8, "unit": "utf8_bytes", "page": 2, "reason": "scanned_no_selectable_text" }
            ],
            "chunks": [],
        },
        "text_status": "present",
        "pages": [
            { "page": 1, "status": "text", "text": "Report" },
            { "page": 2, "status": "scanned", "omission_reason": "scanned_no_selectable_text" },
        ],
        "omissions": [{ "page": 2, "reason": "scanned_no_selectable_text" }],
    }),
    true
)]
#[case::pdf_passages_rejects_fabricated_main_content(
    json!({ "passages": true }),
    json!({
        "url": "https://a.test/report.pdf",
        "base_url": "https://a.test/report.pdf",
        "main_content": "found",
        "passages": {
            "source_sha256": "0000000000000000000000000000000000000000000000000000000000000000",
            "extraction": {
                "id": "pdf_reader@1|full|full|rules:1|clean:none",
                "extractor": "pdf_reader",
                "extractor_version": "1",
                "content": "full",
                "readability": "none",
                "rules_version": "1",
                "main_content_source": "full",
            },
            "passages": [],
            "unavailable_ranges": [],
            "chunks": [],
        },
        "text_status": "present",
        "pages": [{ "page": 1, "status": "text", "text": "Report" }],
    }),
    false
)]
#[case::html_passages_with_main_content(
    json!({ "passages": true }),
    json!({
        "url": "https://a.test/article",
        "base_url": "https://a.test/article",
        "main_content": "found",
        "passages": {
            "source_sha256": "0000000000000000000000000000000000000000000000000000000000000000",
            "extraction": {
                "id": "dom_smoothie@1|main|main|rules:1|clean:none",
                "extractor": "dom_smoothie",
                "extractor_version": "1",
                "content": "main",
                "readability": "retry",
                "rules_version": "1",
                "main_content_source": "extractor",
            },
            "passages": [],
            "unavailable_ranges": [],
            "chunks": [],
        },
    }),
    true
)]
#[case::non_paginated_document_markdown_and_tables_without_pages(
    json!({ "markdown": true, "tables": true }),
    json!({
        "url": "https://a.test/feed.csv",
        "base_url": "https://a.test/feed.csv",
        "markdown": "| id | name |\n| --- | --- |\n| 1 | A |",
        "tables": [{ "caption": null, "header_rows": [["id", "name"]], "body_rows": [["1", "A"]] }],
        "text_status": "present",
    }),
    true
)]
#[case::non_paginated_document_tables_only_without_pages(
    json!({ "tables": true }),
    json!({
        "url": "https://a.test/feed.csv",
        "base_url": "https://a.test/feed.csv",
        "tables": [{ "caption": null, "header_rows": [["id"]], "body_rows": [["1"]] }],
        "text_status": "present",
    }),
    true
)]
#[case::non_paginated_document_rejects_fabricated_main_content(
    json!({ "markdown": true, "tables": true }),
    json!({
        "url": "https://a.test/feed.csv",
        "base_url": "https://a.test/feed.csv",
        "main_content": "found",
        "markdown": "| id |\n| --- |\n| 1 |",
        "tables": [{ "caption": null, "header_rows": [["id"]], "body_rows": [["1"]] }],
        "text_status": "present",
    }),
    false
)]
#[case::non_paginated_tables_only_rejects_fabricated_main_content(
    json!({ "tables": true }),
    json!({
        "url": "https://a.test/feed.csv",
        "base_url": "https://a.test/feed.csv",
        "main_content": "found",
        "tables": [{ "caption": null, "header_rows": [["id"]], "body_rows": [["1"]] }],
        "text_status": "present",
    }),
    false
)]
#[case::per_page_markdown_still_requires_pages(
    json!({ "markdown": true, "per_page_markdown": true }),
    json!({
        "url": "https://a.test/report.pdf",
        "base_url": "https://a.test/report.pdf",
        "markdown": "# Report",
        "text_status": "present",
    }),
    false
)]
fn the_schema_of_pdf_compatible_requests_accepts_pdf_records_without_fabricating_main_content(
    #[case] req: Value,
    #[case] result: Value,
    #[case] holds: bool,
) {
    let schema = page_formats_schema(&request(req));

    assert_eq!(valid(&schema, &result), holds);
}

#[test]
fn page_navigation_params_carry_the_three_timeout_states() {
    let absent: super::PageParams = serde_json::from_value(json!({ "page_id": "page_1" })).unwrap();
    let none: super::PageParams =
        serde_json::from_value(json!({ "page_id": "page_1", "timeout": null })).unwrap();
    let millis: super::PageParams =
        serde_json::from_value(json!({ "page_id": "page_1", "timeout": 500 })).unwrap();

    assert_eq!(
        (absent.timeout, none.timeout, millis.timeout),
        (None, Some(None), Some(Some(500)))
    );
}
