use std::collections::BTreeMap;

use encoding_rs::WINDOWS_1252;
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::convert::{
    ConvertEncodingSource, ConvertFormats, ConvertInvalidReason, ConvertUnsupportedReason,
    DocumentTextStatus,
};
use goodfetch_protocol::page::{
    Asked, FormatsRequest, HtmlFormat, HtmlKind, HtmlOptions, MarkdownFormat,
};

use super::types::SUPPORTED_SOURCE_TYPES;
use super::*;
use crate::bounded_io::ExpansionLimits;

fn parse_source_document(
    input: &SourceInput<'_>,
    limits: ExpansionLimits,
    work: &CountedWork,
) -> Result<ParsedSource, ConvertError> {
    let mut budget = ExpansionBudget::new(limits, input.bytes.len());
    parse_source_document_with_budget(input, &mut budget, work)
}

#[test]
fn declared_source_types_cover_markdown_plain_and_common_languages() {
    assert!(SUPPORTED_SOURCE_TYPES.len() >= 16);
    for ct in [
        "text/markdown",
        "text/x-markdown",
        "text/plain",
        "text/x-rust",
        "text/typescript",
        "text/javascript",
        "text/x-python",
        "text/x-go",
        "application/json",
        "application/toml",
        "application/yaml",
        "application/sql",
        "text/css",
        "application/x-sh",
        "text/x-c",
        "text/x-c++",
        "text/x-java",
    ] {
        assert!(
            is_supported_source_content_type(ct),
            "{ct} must be supported"
        );
    }

    assert!(!is_supported_source_content_type(
        "application/octet-stream"
    ));
    assert!(!is_supported_source_content_type("image/png"));
    assert!(!is_supported_source_content_type("application/pdf"));

    assert_eq!(
        sniff_source_content_type(b"fn main() {}\n", Some("main.rs")),
        Some("text/x-rust")
    );
    assert_eq!(
        sniff_source_content_type(b"# Title\n", Some("README.md")),
        Some("text/markdown")
    );
    // Binary payload is never sniffed as source even with a `.rs` filename.
    assert_eq!(
        sniff_source_content_type(b"\x7FELF\x02\x01\x01\x00", Some("main.rs")),
        None
    );
}

#[test]
fn source_code_preserves_exact_indentation_and_escapes_fence_collisions() {
    let rust_src = concat!(
        "/// Example doc:\r\n",
        "/// ```rust\r\n",
        "/// let x = \"````quad````\";\r\n",
        "/// ```\r\n",
        "pub fn indent_demo() {\r\n",
        "    if true {\r\n",
        "\t\tlet tabbed = 1;\r\n",
        "        let spaced = 2;\r\n",
        "    }\r\n",
        "}\r\n",
    );

    let work = CountedWork::default();
    let parsed = parse_source_document(
        &SourceInput {
            bytes: rust_src.as_bytes(),
            content_type: "text/x-rust",
            filename: Some("lib.rs"),
            forced_encoding: None,
            declared_charset: None,
        },
        ExpansionLimits::default(),
        &work,
    )
    .expect("parse rust source");

    assert_eq!(work.read(Row::PageDocumentParses), 1);
    assert_eq!(work.read(Row::PageParses), 0);
    assert_eq!(parsed.kind, SourceKind::Code);
    assert_eq!(parsed.language, "rust");
    assert_eq!(parsed.encoding_source, ConvertEncodingSource::Utf8);

    // Exact indentation preserved (spaces and tabs intact, CRLF normalized to LF).
    assert!(
        parsed
            .text
            .contains("\n    if true {\n\t\tlet tabbed = 1;\n        let spaced = 2;\n    }\n")
    );
    assert!(!parsed.text.contains('\r'));

    // Payload contains a 4-backtick run, so outer fence MUST use 5 backticks.
    assert!(parsed.markdown.starts_with("`````rust\n"));
    assert!(parsed.markdown.ends_with("\n`````"));
    assert!(parsed.markdown.contains("/// ```rust\n"));
    assert!(parsed.markdown.contains("````quad````"));
}

#[test]
fn markdown_heading_extraction_ignores_hashes_inside_fenced_and_indented_code() {
    let md = concat!(
        "---\n",
        "title: Spec Guide\n",
        "description: Fence-safe Markdown\n",
        "lang: en\n",
        "---\n",
        "# Real H1\n",
        "\n",
        "```python\n",
        "# Python comment is NOT a heading\n",
        "def run():\n",
        "    return 42\n",
        "```\n",
        "\n",
        "````markdown\n",
        "```sh\n",
        "# Nested fence comment is NOT a heading\n",
        "```\n",
        "````\n",
        "\n",
        "~~~bash\n",
        "```not-closing\n",
        "# Tilde fence comment is NOT a heading\n",
        "~~~\n",
        "\n",
        "    # Indented code comment is NOT a heading\n",
        "\n",
        "## Real H2 ##\n",
        "\n",
        "Setext Heading\n",
        "--------------\n",
    );

    let work = CountedWork::default();
    let parsed = parse_source_document(
        &SourceInput {
            bytes: md.as_bytes(),
            content_type: "text/markdown",
            filename: Some("guide.md"),
            forced_encoding: None,
            declared_charset: None,
        },
        ExpansionLimits::default(),
        &work,
    )
    .expect("parse markdown");

    assert_eq!(parsed.kind, SourceKind::Markdown);
    assert_eq!(parsed.metadata.title.as_deref(), Some("Spec Guide"));
    assert_eq!(
        parsed.metadata.description.as_deref(),
        Some("Fence-safe Markdown")
    );
    assert_eq!(parsed.metadata.lang.as_deref(), Some("en"));

    let heading_pairs: Vec<(u8, &str)> = parsed
        .headings
        .iter()
        .map(|h| (h.level, h.text.as_str()))
        .collect();
    assert_eq!(
        heading_pairs,
        vec![(1, "Real H1"), (2, "Real H2"), (2, "Setext Heading")]
    );

    // Code indentation inside fenced and indented blocks stays intact.
    assert!(parsed.text.contains("    return 42"));
    assert!(
        parsed
            .text
            .contains("    # Indented code comment is NOT a heading")
    );
    assert!(parsed.markdown.contains("    return 42"));
}

#[test]
fn markdown_neutralizes_malicious_links_and_scripts_while_preserving_safe_links_and_code() {
    let md = concat!(
        "# Security\n",
        "\n",
        "Safe: [Goodfetch](https://example.com/docs) and `javascript:void(0)` inline code.\n",
        "Bad1: [Click](javascript:alert(1))\n",
        "Bad2: [Obfuscated](java\tscript:alert(2))\n",
        "Bad3: [Entity](&#106;avascript:alert(3))\n",
        "Bad4: ![Tracker](data:text/html,<script>evil()</script>)\n",
        "Bad5: [Secret](file:///etc/passwd)\n",
        "Bad6: <javascript:alert(4)>\n",
        "Bad7: <script>steal()</script> safe tail\n",
        "\n",
        "[badref]: vbscript:msgbox(1)\n",
        "[goodref]: https://example.com/ref\n",
        "\n",
        "```js\n",
        "// Inside fence stays verbatim:\n",
        "const x = \"javascript:alert(1)\";\n",
        "```\n",
    );

    let work = CountedWork::default();
    let parsed = parse_source_document(
        &SourceInput {
            bytes: md.as_bytes(),
            content_type: "text/x-markdown",
            filename: None,
            forced_encoding: None,
            declared_charset: None,
        },
        ExpansionLimits::default(),
        &work,
    )
    .expect("sanitize markdown");

    assert!(parsed.neutralized_references >= 8);
    assert!(
        parsed
            .markdown
            .contains("[Goodfetch](https://example.com/docs)")
    );
    assert!(parsed.markdown.contains("`javascript:void(0)`"));
    assert!(
        parsed
            .markdown
            .contains("[goodref]: https://example.com/ref")
    );
    assert!(
        parsed
            .markdown
            .contains("const x = \"javascript:alert(1)\";")
    );
    assert!(parsed.markdown.contains("safe tail"));

    // Outside the fenced code block, none of the malicious payloads remain.
    let before_fence = parsed
        .markdown
        .split("```js")
        .next()
        .expect("prose before fence");
    assert!(!before_fence.contains("alert("));
    assert!(!before_fence.contains("file:///"));
    assert!(!before_fence.contains("data:text/html"));
    assert!(!before_fence.contains("vbscript:"));
    assert!(!before_fence.contains("steal()"));
}

#[test]
fn source_decoding_honors_adr_0119_encoding_order_without_guessing() {
    let work = CountedWork::default();
    let latin1 = b"Caf\xe9 = 1\n";

    // Undeclared non-UTF-8 text MUST fail with EncodingUnresolved (never guess)
    // and preserve the real source content type.
    let unresolved = parse_source_document(
        &SourceInput {
            bytes: latin1,
            content_type: "text/markdown",
            filename: None,
            forced_encoding: None,
            declared_charset: None,
        },
        ExpansionLimits::default(),
        &work,
    )
    .expect_err("unresolved non-UTF-8");
    assert!(matches!(
        unresolved,
        ConvertError::EncodingUnresolved { ref content_type } if content_type == "text/markdown"
    ));

    // Header charset decodes cleanly.
    let from_header = parse_source_document(
        &SourceInput {
            bytes: latin1,
            content_type: "text/plain",
            filename: None,
            forced_encoding: None,
            declared_charset: Some("windows-1252"),
        },
        ExpansionLimits::default(),
        &work,
    )
    .expect("header windows-1252");
    assert_eq!(from_header.text, "Café = 1\n");
    assert_eq!(from_header.encoding_source, ConvertEncodingSource::Header);

    // Forced encoding overrides header charset.
    let from_forced = parse_source_document(
        &SourceInput {
            bytes: latin1,
            content_type: "text/plain",
            filename: None,
            forced_encoding: Some(WINDOWS_1252),
            declared_charset: Some("utf-8"),
        },
        ExpansionLimits::default(),
        &work,
    )
    .expect("forced windows-1252");
    assert_eq!(from_forced.text, "Café = 1\n");
    assert_eq!(from_forced.encoding_source, ConvertEncodingSource::Forced);

    // UTF-16LE with BOM (contains 0x00 wire bytes) decodes cleanly and is NOT misclassified as binary.
    let mut utf16 = vec![0xFF, 0xFE];
    for unit in "fn hi() {}\n".encode_utf16() {
        utf16.extend_from_slice(&unit.to_le_bytes());
    }
    let from_bom = parse_source_document(
        &SourceInput {
            bytes: &utf16,
            content_type: "text/x-rust",
            filename: Some("hi.rs"),
            forced_encoding: None,
            declared_charset: None,
        },
        ExpansionLimits::default(),
        &work,
    )
    .expect("UTF-16LE BOM");
    assert_eq!(from_bom.encoding_source, ConvertEncodingSource::Bom);
    assert_eq!(from_bom.text, "fn hi() {}\n");
}

#[test]
fn source_refuses_unsupported_types_binary_payloads_and_oversized_inputs() {
    let work = CountedWork::default();

    // Unsupported MIME type.
    let unsup = parse_source_document(
        &SourceInput {
            bytes: b"hello",
            content_type: "application/octet-stream",
            filename: None,
            forced_encoding: None,
            declared_charset: None,
        },
        ExpansionLimits::default(),
        &work,
    )
    .expect_err("octet-stream refused");
    assert!(matches!(
        unsup,
        ConvertError::Unsupported {
            reason: ConvertUnsupportedReason::UnsupportedContentType,
            ..
        }
    ));

    // Binary payloads disguised as text/plain or text/x-rust.
    for payload in [
        b"\x7FELF\x02\x01\x01\x00".as_slice(),
        b"\x89PNG\r\n\x1A\n\x00\x00\x00\rIHDR".as_slice(),
        b"normal prefix\x00hidden binary".as_slice(),
    ] {
        let err = parse_source_document(
            &SourceInput {
                bytes: payload,
                content_type: "text/plain",
                filename: None,
                forced_encoding: None,
                declared_charset: None,
            },
            ExpansionLimits::default(),
            &work,
        )
        .expect_err("binary payload refused");
        assert!(matches!(
            err,
            ConvertError::Invalid {
                reason: ConvertInvalidReason::UnreadableDocument,
                ..
            }
        ));
    }

    // Oversized input refused via ExpansionLimits.
    let tiny_limits = ExpansionLimits {
        max_total_bytes: 8,
        ..ExpansionLimits::default()
    };
    let over = parse_source_document(
        &SourceInput {
            bytes: b"this exceeds eight bytes",
            content_type: "text/plain",
            filename: None,
            forced_encoding: None,
            declared_charset: None,
        },
        tiny_limits,
        &work,
    )
    .expect_err("limit exceeded");
    assert!(matches!(
        over,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));
}

#[test]
fn source_projections_and_format_refusals() {
    let work = CountedWork::default();
    let src = b"export const x = 1;\n";
    let parsed = parse_source_document(
        &SourceInput {
            bytes: src,
            content_type: "text/plain",
            filename: Some("app.tsx"),
            forced_encoding: None,
            declared_charset: None,
        },
        ExpansionLimits::default(),
        &work,
    )
    .expect("plain refined by .tsx");

    assert_eq!(parsed.content_type, "text/typescript");
    assert_eq!(parsed.language, "tsx");

    let doc = crate::parse_document(
        src,
        "text/plain",
        &crate::DocumentParseOptions {
            filename: Some("app.tsx"),
            ..crate::DocumentParseOptions::default()
        },
        &CountedWork::default(),
    )
    .expect("parse source via ParsedDocument");

    let conv = crate::document_convert_result(
        &doc,
        ConvertFormats {
            markdown: Some(true),
            text: Some(true),
            metadata: Some(true),
            ..ConvertFormats::default()
        },
        &BTreeMap::new(),
        None,
        u64::try_from(src.len()).expect("len"),
    )
    .expect("ConvertResult");
    assert_eq!(conv.text_status, Some(DocumentTextStatus::Present));
    assert_eq!(conv.encoding.as_deref(), Some("UTF-8"));
    assert!(
        conv.markdown
            .as_deref()
            .is_some_and(|m| m.starts_with("```tsx\n"))
    );

    let pf = crate::document_page_formats(
        &doc,
        &FormatsRequest {
            markdown: Some(MarkdownFormat::Asked(Asked)),
            text: Some(Asked),
            metadata: Some(Asked),
            ..FormatsRequest::default()
        },
        "https://example.test/app.tsx",
    )
    .expect("PageFormats");
    assert_eq!(pf.text.as_deref(), Some("export const x = 1;\n"));

    let bad_fmt = crate::validate_document_convert_formats(
        "text/markdown",
        ConvertFormats {
            html: Some(HtmlKind::Main),
            ..ConvertFormats::default()
        },
        &BTreeMap::new(),
    )
    .expect_err("html refused");
    assert!(matches!(
        bad_fmt,
        ConvertError::Unsupported {
            reason: ConvertUnsupportedReason::IncompatibleFormats,
            ..
        }
    ));

    let bad_pf = crate::validate_document_page_formats(
        "text/markdown",
        &FormatsRequest {
            html: Some(HtmlFormat::Options(HtmlOptions {
                kind: HtmlKind::Raw,
            })),
            ..FormatsRequest::default()
        },
        None,
        None,
    )
    .expect_err("page_formats html refused");
    assert!(matches!(
        bad_pf,
        ConvertError::Unsupported {
            reason: ConvertUnsupportedReason::IncompatibleFormats,
            ..
        }
    ));
}

#[test]
fn markdown_sanitizes_nested_labels_multiline_refs_html5_entities_attrs_and_indented_continuations()
{
    let md = concat!(
        "Nested1: [![x](javascript:alert(1))](https://example.com)\n",
        "Nested2: [<script>alert(2)</script>](https://example.com)\n",
        "Nested3: [<script>alert(3)</script>](javascript:void(0))\n",
        "FalseRef: [Click](javascript:alert(4)) [ref]: https://safe.example\n",
        "\n",
        "[evil]:\n",
        "    javascript:alert(5)\n",
        "[good]:\n",
        "    https://example.com/multi\n",
        "\n",
        "Ent1: [tabbed](java&Tab;script&colon;alert(6))\n",
        "Ent2: [nl](java&NewLine;script:alert(7))\n",
        "Attr1: <img src=\"https://x.example\" onerror=\"alert(8)\">\n",
        "Attr2: <svg onload=alert(9)>\n",
        "Attr3: <a href = \"javascript:alert(10)\">spaced</a>\n",
        "Attr4: <a data-href=\"safe\" href=\"javascript:alert(11)\">suffix</a>\n",
        "\n",
        "- item\n",
        "    - [nested-list](javascript:alert(12))\n",
        "Paragraph start\n",
        "    [para-cont](javascript:alert(13))\n",
        "\n",
        "    // True indented code after blank line stays verbatim: javascript:literal()\n",
    );

    let work = CountedWork::default();
    let parsed = parse_source_document(
        &SourceInput {
            bytes: md.as_bytes(),
            content_type: "text/markdown",
            filename: None,
            forced_encoding: None,
            declared_charset: None,
        },
        ExpansionLimits::default(),
        &work,
    )
    .expect("sanitize bypass regressions");

    assert!(parsed.neutralized_references >= 14);
    assert!(parsed.markdown.contains("[x](https://example.com)"));
    assert!(
        parsed
            .markdown
            .contains("[good]:\n    https://example.com/multi")
    );
    assert!(
        parsed
            .text
            .contains("FalseRef: Click [ref]: https://safe.example")
    );
    assert!(parsed.text.contains("nested-list"));
    assert!(parsed.text.contains("para-cont"));
    assert!(parsed.markdown.contains(
        "    // True indented code after blank line stays verbatim: javascript:literal()"
    ));

    let before_indented_code = parsed
        .markdown
        .split("    // True indented code")
        .next()
        .expect("prose before indented code");
    assert!(!before_indented_code.contains("alert("));
    assert!(!before_indented_code.contains("javascript:"));
    assert!(!before_indented_code.contains("void(0)"));
    assert!(!before_indented_code.contains("<script>"));
    assert!(!before_indented_code.contains("onerror"));
    assert!(!before_indented_code.contains("onload"));
}

#[test]
fn markdown_thematic_break_is_not_consumed_as_yaml_frontmatter() {
    let md = concat!(
        "---\n",
        "\n",
        "# Section One\n",
        "\n",
        "Opening prose paragraph.\n",
        "\n",
        "---\n",
        "\n",
        "# Section Two\n",
    );
    let work = CountedWork::default();
    let parsed = parse_source_document(
        &SourceInput {
            bytes: md.as_bytes(),
            content_type: "text/markdown",
            filename: None,
            forced_encoding: None,
            declared_charset: None,
        },
        ExpansionLimits::default(),
        &work,
    )
    .expect("thematic break markdown");

    let headings: Vec<&str> = parsed.headings.iter().map(|h| h.text.as_str()).collect();
    assert_eq!(headings, vec!["Section One", "Section Two"]);
    assert!(parsed.text.contains("Opening prose paragraph."));
    assert_eq!(parsed.metadata.title.as_deref(), Some("Section One"));
}
