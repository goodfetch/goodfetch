//! Passage citations, stable numbered Markdown links, and resolution against
//! named extractions (spec #4757, ticket #4864).

use goodfetch_counted_work::{CountedWork, ParsedHtml, Row};
use goodfetch_protocol::page::{
    FormatsRequest, MainContent, MainContentSource, MarkdownContent, PassageRejectionReason,
    RangeUnit,
};
use serde_json::json;

use super::{URL, read};
use crate::{
    Attempts, BuiltIn, CanonicalExtraction, Chosen, CleanUp, Context, Document, DocumentPage,
    Extractor, ExtractorIdentity, Found, Serialization, canonical_from_pages, extract_passages,
    extraction_identity, formats, measured_formats, measured_formats_with_options,
    number_markdown_links, resolve_in_canonical, resolve_passage, source_sha256,
};

/// Extended #783/#785 multibyte fixture with repeated headings, identical
/// accented excerpts (`é`) on pages 2 and 7 around an unavailable page 3,
/// inline links, code blocks, and a table.
const MULTIPAGE_FIXTURE: &str = r#"<!doctype html><html lang="en"><head><title>Journal</title></head><body>
<article>
<section data-goodfetch-page="2">
  <h2>Field Notes</h2>
  <h3>Findings</h3>
  <p>Café resonance stayed steady across the north ridge in winter trials, confirming <a href="https://kites.test/alpha">Alpha</a> and <a href="https://kites.test/beta" title="Beta Spec">Beta</a> and <a href="https://kites.test/alpha">Alpha again</a>.</p>
  <pre><code>let link = "[not a link](https://kites.test/code)";</code></pre>
</section>
<section data-goodfetch-page="3" data-goodfetch-unavailable="Page 3 scan unreadable"></section>
<section data-goodfetch-page="7">
  <h3>Findings</h3>
  <p>Café resonance stayed steady across the north ridge in winter trials, confirming <a href="https://kites.test/alpha">Alpha</a> and <a href="https://kites.test/beta" title="Beta Spec">Beta</a> and <a href="https://kites.test/alpha">Alpha again</a>.</p>
  <p>Secondary trailing observation with accented résumé verification text.</p>
</section>
</article></body></html>"#;

fn doc(html: &str) -> Document<'_> {
    Document {
        html,
        url: URL,
        base_url: URL,
        serialization: Serialization::Served,
    }
}

/// Custom wrapper changing ONLY the Extractor version while delegating
/// extraction to `dom_smoothie`.
struct VersionedDomSmoothie(&'static str);

impl Extractor for VersionedDomSmoothie {
    fn identity(&self) -> ExtractorIdentity {
        ExtractorIdentity::borrowed("dom_smoothie", self.0, "retry")
    }

    fn main_content(&self, document: ParsedHtml, url: &str) -> Option<Found> {
        Chosen::default().extractor().main_content(document, url)
    }

    fn main_content_or_document(
        &self,
        document: ParsedHtml,
        url: &str,
        work: &CountedWork,
    ) -> Result<Found, ParsedHtml> {
        Chosen::default()
            .extractor()
            .main_content_or_document(document, url, work)
    }
}

/// A Clean-up stub reporting a specific rules version digest without removing elements.
struct VersionedCleanUp(&'static str);

impl CleanUp for VersionedCleanUp {
    fn remove(&self, _document: &ParsedHtml, _url: &str) -> bool {
        false
    }

    fn version(&self) -> Option<&str> {
        Some(self.0)
    }
}

/// Spec #4757 / ticket #4864
#[test]
fn resolves_identical_multibyte_excerpts_on_pages_2_and_7_separately_and_rejects_unavailable_page_3()
 {
    let request: FormatsRequest =
        serde_json::from_value(json!({ "markdown": true, "passages": true })).unwrap();
    let result = formats(&doc(MULTIPAGE_FIXTURE), &request, &Context::default());
    let passages = result.passages.expect("passages requested");

    assert_eq!(result.main_content, Some(MainContent::Found));
    assert_eq!(passages.extraction.extractor, "dom_smoothie");
    assert_eq!(
        passages.extraction.main_content_source,
        MainContentSource::Extractor
    );
    assert_eq!(passages.unavailable_ranges.len(), 1);
    assert_eq!(passages.unavailable_ranges[0].page, Some(3));
    assert_eq!(
        passages.unavailable_ranges[0].reason,
        "Page 3 scan unreadable"
    );

    let cafe_passages: Vec<_> = passages
        .passages
        .iter()
        .filter(|p| p.excerpt.starts_with("Café resonance"))
        .collect();
    assert_eq!(cafe_passages.len(), 2, "{cafe_passages:#?}");
    assert_eq!(cafe_passages[0].page, Some(2));
    assert_eq!(cafe_passages[1].page, Some(7));
    assert_eq!(
        cafe_passages[0].heading_path,
        vec!["Field Notes", "Findings"]
    );
    assert_eq!(
        cafe_passages[1].heading_path,
        vec!["Field Notes", "Findings"]
    );
    assert_ne!(
        cafe_passages[0].citation.start,
        cafe_passages[1].citation.start
    );
    assert_eq!(cafe_passages[0].citation.unit, RangeUnit::Utf8Bytes);

    // Resolve each occurrence separately against the caller's original document.
    let resolved_p2 = resolve_passage(
        &doc(MULTIPAGE_FIXTURE),
        &cafe_passages[0].citation,
        &Context::default(),
    )
    .expect("page 2 citation resolves");
    let resolved_p7 = resolve_passage(
        &doc(MULTIPAGE_FIXTURE),
        &cafe_passages[1].citation,
        &Context::default(),
    )
    .expect("page 7 citation resolves");
    assert_eq!(resolved_p2.page, Some(2));
    assert_eq!(resolved_p7.page, Some(7));
    assert_eq!(resolved_p2.heading_path, vec!["Field Notes", "Findings"]);
    assert_eq!(resolved_p7.heading_path, vec!["Field Notes", "Findings"]);
    assert_eq!(resolved_p2.excerpt, cafe_passages[0].excerpt);
    assert_eq!(resolved_p7.excerpt, cafe_passages[1].excerpt);

    // A range crossing unavailable page 3 (spanning from page 2 into page 7) is rejected.
    let mut crossing = cafe_passages[0].citation.clone();
    crossing.end = cafe_passages[1].citation.end;
    crossing.page = None;
    crossing.excerpt = None;
    let err = resolve_passage(&doc(MULTIPAGE_FIXTURE), &crossing, &Context::default())
        .expect_err("range crossing unavailable page 3 must fail");
    assert_eq!(err.reason, PassageRejectionReason::UnavailableContent);
}

/// Spec #4757 / ticket #4864
#[test]
fn rejects_range_bisecting_utf8_accented_character_source_change_and_extractor_or_version_change() {
    let request: FormatsRequest =
        serde_json::from_value(json!({ "markdown": true, "passages": true })).unwrap();
    let result = formats(&doc(MULTIPAGE_FIXTURE), &request, &Context::default());
    let passages = result.passages.unwrap();
    let cite = passages
        .passages
        .iter()
        .find(|p| p.excerpt.starts_with("Café"))
        .unwrap()
        .citation
        .clone();

    // "Café": 'C'(0), 'a'(1), 'f'(2), 'é'(3..5 -> 2 UTF-8 bytes 0xC3 0xA9).
    // Cutting at start + 4 bisects the two UTF-8 bytes of 'é'.
    let mut bisecting = cite.clone();
    bisecting.start += 4;
    bisecting.excerpt = None;
    let err = resolve_passage(&doc(MULTIPAGE_FIXTURE), &bisecting, &Context::default())
        .expect_err("range bisecting UTF-8 bytes of é must fail");
    assert_eq!(err.reason, PassageRejectionReason::InvalidRange);

    // Changing the source HTML even while the cited sentence survives invalidates resolution.
    let modified_html = MULTIPAGE_FIXTURE.replace("Field Notes", "Field Notes Revised");
    assert!(modified_html.contains("Café resonance stayed steady"));
    let err = resolve_passage(&doc(&modified_html), &cite, &Context::default())
        .expect_err("changed source must invalidate citation even when text survives");
    assert_eq!(err.reason, PassageRejectionReason::SourceChanged);

    // Changing the Extractor (`dom_smoothie` -> `trafilatura`) invalidates resolution.
    let trafilatura_ctx = Context {
        extractor: Chosen {
            built_in: BuiltIn::Trafilatura,
            attempts: Attempts::Retry,
        }
        .extractor(),
        ..Context::default()
    };
    let err = resolve_passage(&doc(MULTIPAGE_FIXTURE), &cite, &trafilatura_ctx)
        .expect_err("changing Extractor must invalidate citation");
    assert_eq!(err.reason, PassageRejectionReason::ExtractionMismatch);

    // Changing ONLY the Extractor version invalidates resolution independently of source.
    let v2 = VersionedDomSmoothie("2");
    let v2_ctx = Context {
        extractor: &v2,
        ..Context::default()
    };
    let err = resolve_passage(&doc(MULTIPAGE_FIXTURE), &cite, &v2_ctx)
        .expect_err("changing only Extractor version must invalidate citation");
    assert_eq!(err.reason, PassageRejectionReason::ExtractionMismatch);

    // Changing Clean-up rules version invalidates resolution independently of source.
    let clean = VersionedCleanUp("rules-v2");
    let clean_ctx = Context {
        clean_up: Some(&clean),
        ..Context::default()
    };
    let err = resolve_passage(&doc(MULTIPAGE_FIXTURE), &cite, &clean_ctx)
        .expect_err("changing Clean-up rules version must invalidate citation");
    assert_eq!(err.reason, PassageRejectionReason::ExtractionMismatch);
}

/// Spec #4757 / ticket #4864
#[test]
fn link_numbering_is_independent_of_passage_identity_and_preserves_default_markdown_bytes() {
    let default_md = read(MULTIPAGE_FIXTURE, json!({ "markdown": true }))
        .markdown
        .unwrap();
    let explicit_off = read(
        MULTIPAGE_FIXTURE,
        json!({ "markdown": { "content": "main", "numbered_links": false }, "passages": true }),
    );
    let explicit_on = read(
        MULTIPAGE_FIXTURE,
        json!({ "markdown": { "content": "main", "numbered_links": true }, "passages": true }),
    );

    // Ordinary Markdown is byte-identical by default.
    assert_eq!(explicit_off.markdown.as_deref(), Some(default_md.as_str()));

    let numbered = explicit_on.markdown.as_deref().unwrap();
    assert!(numbered.contains("[Alpha][1]"), "{numbered}");
    assert!(numbered.contains("[Beta][2]"), "{numbered}");
    assert!(numbered.contains("[Alpha again][1]"), "{numbered}");
    assert!(
        numbered.contains(
            "[1]: https://kites.test/alpha\n[2]: https://kites.test/beta \"Beta Spec\"\n"
        ),
        "{numbered}"
    );
    // Links inside code blocks are never numbered.
    assert!(
        numbered.contains("let link = \"[not a link](https://kites.test/code)\";"),
        "{numbered}"
    );

    // Passage citations are identical whether link numbering is on or off.
    assert_eq!(explicit_off.passages, explicit_on.passages);

    // Resolving the citation against the document works identically.
    let cite = &explicit_on.passages.as_ref().unwrap().passages[0].citation;
    let resolved =
        resolve_passage(&doc(MULTIPAGE_FIXTURE), cite, &Context::default()).expect("resolves");
    assert_eq!(
        resolved.excerpt,
        explicit_off.passages.unwrap().passages[0].excerpt
    );
}

/// Spec #4757 / ticket #4864
#[test]
fn preserves_distinction_between_absent_main_content_and_supported_fallback() {
    let no_main = include_str!("../fixtures/no-main-content.html");
    let no_main_res = read(no_main, json!({ "markdown": true, "passages": true }));
    assert_eq!(no_main_res.main_content, Some(MainContent::None));
    assert_eq!(no_main_res.markdown.as_deref(), Some(""));
    let no_main_passages = no_main_res.passages.unwrap();
    assert_eq!(
        no_main_passages.extraction.main_content_source,
        MainContentSource::None
    );
    assert_eq!(no_main_passages.passages, Vec::new());

    // A short button-only document where built-in Extractor misses and landmarks fallback applies.
    let button_html = "<!doctype html><html lang=\"en\"><head><title>Kites</title></head>\
        <body><button>Fly the kite</button></body></html>";
    let fallback_res = read(button_html, json!({ "markdown": true, "passages": true }));
    assert_eq!(fallback_res.main_content, Some(MainContent::Found));
    let fallback_passages = fallback_res.passages.unwrap();
    assert_eq!(
        fallback_passages.extraction.main_content_source,
        MainContentSource::Fallback
    );
    assert_eq!(fallback_passages.passages.len(), 1);
    assert_eq!(fallback_passages.passages[0].excerpt, "Fly the kite");
}

/// Spec #4757 / ticket #4864 (Foxhound file-reader structured pages seam)
#[test]
fn structured_paged_documents_resolve_occurrences_and_reject_unavailable_ranges() {
    let pages = [
        DocumentPage::Available {
            page: 2,
            markdown: "## Notes\n\nSame sentence with café.",
        },
        DocumentPage::Unavailable {
            page: 3,
            reason: "encrypted page",
        },
        DocumentPage::Available {
            page: 7,
            markdown: "## Notes\n\nSame sentence with café.",
        },
    ];
    let canonical = canonical_from_pages(&pages);
    let digest = source_sha256(b"raw-file-v1");
    let id = extraction_identity(
        ExtractorIdentity::borrowed("file_reader", "1", "none"),
        MarkdownContent::Full,
        None,
        MainContentSource::Full,
    );
    let passages = extract_passages(&canonical, digest.clone(), id.clone());
    assert_eq!(passages.passages.len(), 2);
    assert_eq!(passages.passages[0].page, Some(2));
    assert_eq!(passages.passages[1].page, Some(7));

    let r2 = resolve_in_canonical(
        &passages.passages[0].citation,
        &canonical,
        &digest,
        id.clone(),
    )
    .expect("page 2 resolves");
    let r7 = resolve_in_canonical(
        &passages.passages[1].citation,
        &canonical,
        &digest,
        id.clone(),
    )
    .expect("page 7 resolves");
    assert_eq!(r2.page, Some(2));
    assert_eq!(r7.page, Some(7));

    // Spanning across unavailable page 3 is rejected.
    let mut bad = passages.passages[0].citation.clone();
    bad.end = passages.passages[1].citation.end;
    bad.page = None;
    bad.excerpt = None;
    let err = resolve_in_canonical(&bad, &canonical, &digest, id).unwrap_err();
    assert_eq!(err.reason, PassageRejectionReason::UnavailableContent);
}

/// Spec #4757 / ticket #4864 (F1 counted work on 3+ units enabled & disabled)
#[test]
fn f1_counted_work_adds_zero_parses_copies_selectors_or_readability_runs_on_enabled_and_disabled() {
    let fixtures = [
        include_str!("../fixtures/article.html"),
        include_str!("../fixtures/pre-without-code.html"),
        include_str!("../fixtures/row-headers.html"),
        MULTIPAGE_FIXTURE,
    ];
    let plain_req: FormatsRequest = serde_json::from_value(json!({ "markdown": true })).unwrap();
    let passages_req: FormatsRequest = serde_json::from_value(
        json!({ "markdown": { "content": "main", "numbered_links": true }, "passages": true }),
    )
    .unwrap();

    for html in fixtures {
        let plain_work = CountedWork::default();
        let plain_ctx = Context {
            work: plain_work.clone(),
            ..Context::default()
        };
        let plain = measured_formats(&doc(html), &plain_req, &plain_ctx);
        assert!(plain.formats.passages.is_none());

        let enabled_work = CountedWork::default();
        let enabled_ctx = Context {
            work: enabled_work.clone(),
            ..Context::default()
        };
        let enabled = measured_formats(&doc(html), &passages_req, &enabled_ctx);
        let first_cite = &enabled.formats.passages.as_ref().unwrap().passages[0].citation;

        // Enabled passage extraction adds zero parses, copies, selectors, or readability runs.
        assert_eq!(
            enabled_work.read(Row::PageParses),
            plain_work.read(Row::PageParses)
        );
        assert_eq!(
            enabled_work.read(Row::PageTreeCopies),
            plain_work.read(Row::PageTreeCopies)
        );
        assert_eq!(
            enabled_work.read(Row::PageSelectorCompilations),
            plain_work.read(Row::PageSelectorCompilations)
        );
        assert_eq!(
            enabled_work.read(Row::PageReadabilityRuns),
            plain_work.read(Row::PageReadabilityRuns)
        );

        // Single-pass formats + resolve also adds zero extra F1 work.
        let resolve_work = CountedWork::default();
        let resolve_ctx = Context {
            work: resolve_work.clone(),
            ..Context::default()
        };
        let resolved = measured_formats_with_options(
            &doc(html),
            &plain_req,
            Some(first_cite),
            None,
            &resolve_ctx,
        )
        .expect("resolves");
        assert!(resolved.formats.resolved.is_some());
        assert_eq!(
            resolve_work.read(Row::PageParses),
            plain_work.read(Row::PageParses)
        );
        assert_eq!(
            resolve_work.read(Row::PageTreeCopies),
            plain_work.read(Row::PageTreeCopies)
        );
        assert_eq!(
            resolve_work.read(Row::PageReadabilityRuns),
            plain_work.read(Row::PageReadabilityRuns)
        );
    }
}

/// Spec #4757 / ticket #4864 (images and code spans stay intact in numbered links)
#[test]
fn numbered_links_preserve_images_inline_code_and_fenced_code() {
    let md = "![Logo](https://a.test/logo.png) `[code](https://a.test/c)` [Site](https://a.test/s)\n\n```md\n[fenced](https://a.test/f)\n```\n";
    let out = number_markdown_links(md);
    assert!(out.contains("![Logo](https://a.test/logo.png)"), "{out}");
    assert!(out.contains("`[code](https://a.test/c)`"), "{out}");
    assert!(out.contains("[Site][1]"), "{out}");
    assert!(out.contains("[fenced](https://a.test/f)"), "{out}");
    assert!(out.ends_with("\n\n[1]: https://a.test/s\n"), "{out}");
}

#[test]
fn numbered_links_preserve_fenced_examples_at_sixteen_container_layers() {
    let quote = "> ".repeat(16);
    let example = format!("{quote}~~~\n{quote}[inside](example)\n{quote}~~~");
    let markdown = format!("{example}\n[outside](target)");
    assert_eq!(
        number_markdown_links(&markdown),
        format!("{example}\n[outside][1]\n\n[1]: target\n")
    );
}

#[test]
fn numbered_links_keep_only_the_first_sixteen_layers_when_cleaning_titles() {
    let quote = "> ".repeat(17);
    let markdown =
        format!("{quote}~~~\n{quote}[inside](target \"first\n{quote}next\")\n{quote}~~~");
    assert_eq!(
        number_markdown_links(&markdown),
        format!("{quote}~~~\n{quote}[inside][1]\n{quote}~~~\n\n[1]: target \"first\n> next\"\n")
    );
}

/// Spec #4757 / ticket #4866 — exact final-unit boundary fit vs 1 token
/// too large including repeated headings, numbered link references, and
/// distinct `truncated` vs `oversized_units` reporting.
#[test]
fn selection_exact_boundary_includes_repeated_headings_and_numbered_links() {
    use crate::{
        EXACT_TOKEN_COUNTER, count_tokens, extract_passages_with_selection, extraction_identity,
    };
    use goodfetch_protocol::page::{
        MainContentSource, MarkdownContent, PassageSelection, TokenCountMode,
    };

    let canonical = CanonicalExtraction {
        markdown: "# Policy Section\n\nRead the [terms](https://example.test/terms) carefully.\n\nSecond short paragraph for truncation testing.\n".to_owned(),
        page_spans: Vec::new(),
        unavailable_ranges: Vec::new(),
    };
    let identity = extraction_identity(
        crate::ExtractorIdentity::borrowed("dom_smoothie", "0.18", "retry"),
        MarkdownContent::Main,
        None,
        MainContentSource::Extractor,
    );

    // Exact serialized text for the first unit with repeated heading + numbered link ref.
    let expected_first = number_markdown_links(
        "# Policy Section\n\nRead the [terms](https://example.test/terms) carefully.",
    );
    let exact_first = count_tokens(&expected_first, TokenCountMode::Exact);
    assert_eq!(exact_first.mode, TokenCountMode::Exact);
    assert_eq!(exact_first.counter, EXACT_TOKEN_COUNTER);
    let exact_limit = u32::try_from(exact_first.tokens).expect("small token count");

    // 1) Exact fit for unit 1: unit 1 fits cleanly; unit 2 is eligible but truncated.
    let fit_res = extract_passages_with_selection(
        &canonical,
        "a".repeat(64),
        identity.clone(),
        Some(&PassageSelection {
            max_tokens: Some(exact_limit),
            token_count: Some(TokenCountMode::Exact),
            numbered_links: true,
            ..PassageSelection::default()
        }),
    );
    assert_eq!(fit_res.chunks.len(), 1);
    assert_eq!(fit_res.chunks[0].text, expected_first);
    assert_eq!(fit_res.chunks[0].token_count.tokens, exact_first.tokens);
    let fit_budget = fit_res.budget.expect("budget present");
    assert_eq!(fit_budget.used.tokens, exact_first.tokens);
    assert_eq!(fit_budget.used.mode, TokenCountMode::Exact);
    assert_eq!(fit_budget.used.counter, EXACT_TOKEN_COUNTER);
    assert!(fit_budget.truncated);
    assert_eq!(fit_budget.omitted_passages, 1);
    assert_eq!(fit_budget.oversized_units, Vec::new());

    // 2) One token smaller: unit 1 (with its repeated heading + numbered reference)
    // cannot fit even alone -> reported as OversizedUnit, NOT silently truncated.
    let tight_res = extract_passages_with_selection(
        &canonical,
        "a".repeat(64),
        identity,
        Some(&PassageSelection {
            max_tokens: Some(exact_limit - 1),
            token_count: Some(TokenCountMode::Exact),
            numbered_links: true,
            ..PassageSelection::default()
        }),
    );
    let tight_budget = tight_res.budget.expect("budget present");
    assert!(tight_budget.used.tokens <= u64::from(exact_limit - 1));
    assert_eq!(tight_budget.oversized_units.len(), 1);
    assert_eq!(
        tight_budget.oversized_units[0].required.tokens,
        exact_first.tokens
    );
    assert_eq!(tight_budget.oversized_units[0].max_tokens, exact_limit - 1);
}

/// Spec #4757 / ticket #4866 — repeated table headers and repeated code
/// fences are included in the serialized chunk and its exact token count.
#[test]
fn selection_repeats_table_headers_and_code_fences_within_budget() {
    use crate::{count_tokens, extract_passages_with_selection, extraction_identity};
    use goodfetch_protocol::page::{
        MainContentSource, MarkdownContent, PassageSelection, TokenCountMode,
    };

    let identity = extraction_identity(
        crate::ExtractorIdentity::borrowed("dom_smoothie", "0.18", "retry"),
        MarkdownContent::Main,
        None,
        MainContentSource::Extractor,
    );

    let table_md = "# Pricing\n\n| Plan | Price |\n| --- | --- |\n| Starter | $10 |\n| Pro | $25 |\n| Enterprise | $99 |\n";
    let table_canonical = CanonicalExtraction {
        markdown: table_md.to_owned(),
        page_spans: Vec::new(),
        unavailable_ranges: Vec::new(),
    };
    let two_rows = "# Pricing\n\n| Plan | Price |\n| --- | --- |\n| Starter | $10 |\n| Pro | $25 |";
    let two_rows_tokens =
        u32::try_from(count_tokens(two_rows, TokenCountMode::Exact).tokens).expect("small count");
    let one_row = "# Pricing\n\n| Plan | Price |\n| --- | --- |\n| Starter | $10 |";
    let one_row_tokens =
        u32::try_from(count_tokens(one_row, TokenCountMode::Exact).tokens).expect("small count");

    let table_fit = extract_passages_with_selection(
        &table_canonical,
        "b".repeat(64),
        identity.clone(),
        Some(&PassageSelection {
            max_tokens: Some(two_rows_tokens),
            token_count: Some(TokenCountMode::Exact),
            ..PassageSelection::default()
        }),
    );
    assert_eq!(table_fit.chunks.len(), 1);
    assert_eq!(table_fit.chunks[0].text, two_rows);
    let table_budget = table_fit.budget.expect("table budget");
    assert!(table_budget.truncated);
    assert_eq!(table_budget.oversized_units, Vec::new());

    let table_too_small = extract_passages_with_selection(
        &table_canonical,
        "b".repeat(64),
        identity.clone(),
        Some(&PassageSelection {
            max_tokens: Some(one_row_tokens - 1),
            token_count: Some(TokenCountMode::Exact),
            ..PassageSelection::default()
        }),
    );
    let small_budget = table_too_small.budget.expect("small table budget");
    assert_eq!(table_too_small.chunks, Vec::new());
    assert_eq!(small_budget.oversized_units.len(), 1);
    assert!(!small_budget.truncated);

    // Code block split preserves opening and closing fences inside budget.
    let code_md = "# Example\n\n```rust\nlet alpha = 1;\nlet beta = 2;\nlet gamma = 3;\n```\n";
    let code_canonical = CanonicalExtraction {
        markdown: code_md.to_owned(),
        page_spans: Vec::new(),
        unavailable_ranges: Vec::new(),
    };
    let two_lines = "# Example\n\n```rust\nlet alpha = 1;\nlet beta = 2;\n```";
    let two_lines_tokens =
        u32::try_from(count_tokens(two_lines, TokenCountMode::Exact).tokens).expect("small count");
    let code_fit = extract_passages_with_selection(
        &code_canonical,
        "c".repeat(64),
        identity,
        Some(&PassageSelection {
            max_tokens: Some(two_lines_tokens),
            token_count: Some(TokenCountMode::Exact),
            ..PassageSelection::default()
        }),
    );
    assert_eq!(code_fit.chunks.len(), 1);
    assert_eq!(code_fit.chunks[0].text, two_lines);
    assert!(code_fit.budget.expect("code budget").truncated);
}

/// Spec #4757 / ticket #4866 — keyword vs local similarity ranking with
/// deterministic ties by canonical `range.start`, independent of chunking, and
/// zero tokenization in estimate or unbudgeted ranking modes.
#[test]
fn selection_ranks_keyword_and_similarity_deterministically_without_network() {
    use crate::{ESTIMATE_TOKEN_COUNTER, extract_passages_with_selection, extraction_identity};
    use goodfetch_protocol::page::{
        MainContentSource, MarkdownContent, PassageRankMode, PassageSelection, TokenCountMode,
    };

    let canonical = CanonicalExtraction {
        markdown: "# Overview\n\nAlpha beta kite line.\n\nAlpha beta kite line.\n\nCancel tokens cleanly before streaming.\n".to_owned(),
        page_spans: Vec::new(),
        unavailable_ranges: Vec::new(),
    };
    let identity = extraction_identity(
        crate::ExtractorIdentity::borrowed("dom_smoothie", "0.18", "retry"),
        MarkdownContent::Main,
        None,
        MainContentSource::Extractor,
    );

    // Keyword ranking without budgeting: deterministic ties by citation.start, no chunks/budget.
    let kw = extract_passages_with_selection(
        &canonical,
        "d".repeat(64),
        identity.clone(),
        Some(&PassageSelection {
            query: Some("alpha kite".to_owned()),
            rank: Some(PassageRankMode::Keyword),
            ..PassageSelection::default()
        }),
    );
    assert_eq!(kw.chunks, Vec::new());
    assert!(kw.budget.is_none());
    assert_eq!(kw.passages.len(), 3);
    assert_eq!(kw.passages[0].score, kw.passages[1].score);
    assert!(kw.passages[0].score.unwrap_or(0) > kw.passages[2].score.unwrap_or(0));
    assert!(kw.passages[0].citation.start < kw.passages[1].citation.start);

    // Local similarity ranking handles morphological variants ("cancelling tokenization")
    // and Estimate mode labels every token count as Estimate / utf8_chars_div_4.
    let sim = extract_passages_with_selection(
        &canonical,
        "d".repeat(64),
        identity.clone(),
        Some(&PassageSelection {
            query: Some("cancelling tokenization".to_owned()),
            rank: Some(PassageRankMode::Similarity),
            max_tokens: Some(40),
            token_count: Some(TokenCountMode::Estimate),
            ..PassageSelection::default()
        }),
    );
    assert!(sim.passages[0].excerpt.contains("Cancel tokens"));
    let budget = sim.budget.expect("estimate budget");
    assert_eq!(budget.used.mode, TokenCountMode::Estimate);
    assert_eq!(budget.used.counter, ESTIMATE_TOKEN_COUNTER);
    assert!(
        sim.chunks
            .iter()
            .all(|c| c.token_count.mode == TokenCountMode::Estimate
                && c.token_count.counter == ESTIMATE_TOKEN_COUNTER)
    );

    // Missing evidence returns zero scores locally with no error or network request.
    let missing = extract_passages_with_selection(
        &canonical,
        "d".repeat(64),
        identity,
        Some(&PassageSelection {
            query: Some("nonexistent quantum sprocket".to_owned()),
            rank: Some(PassageRankMode::Keyword),
            ..PassageSelection::default()
        }),
    );
    assert!(missing.passages.iter().all(|p| p.score == Some(0)));
}

/// Spec #4757 / ticket #4866 — ordinary Markdown and plain passages
/// execute zero ranking, zero tokenization, and zero extra F1 counted work.
#[test]
fn disabled_selection_performs_zero_ranking_tokenization_or_extra_f1_work() {
    use goodfetch_protocol::page::{PassageRankMode, PassageSelection, TokenCountMode};

    let html = "<!doctype html><html><head><title>Budget</title></head><body><article>\
        <h1>Budgeting</h1>\
        <p>Braided polyester handles gusty winds with predictable stretch.</p>\
        <p>Dyneema line offers low stretch for precision kite control.</p>\
        </article></body></html>";

    let plain_req: FormatsRequest = serde_json::from_value(json!({ "markdown": true })).unwrap();
    let plain_work = CountedWork::default();
    let plain = measured_formats(
        &doc(html),
        &plain_req,
        &Context {
            work: plain_work.clone(),
            ..Context::default()
        },
    );
    assert!(plain.formats.passages.is_none());
    assert!(plain.formats.resolved.is_none());

    // Plain passages without selection carry no scores, chunks, or budget report.
    let plain_passages_req: FormatsRequest =
        serde_json::from_value(json!({ "passages": true })).unwrap();
    let unranked = measured_formats(&doc(html), &plain_passages_req, &Context::default())
        .formats
        .passages
        .expect("passages present");
    assert!(unranked.passages.iter().all(|p| p.score.is_none()));
    assert_eq!(unranked.chunks, Vec::new());
    assert!(unranked.budget.is_none());

    // Selection enabled runs in the exact same single parse / readability pass
    // and reports `main_content: Some(MainContent::Found)` even with empty `formats`.
    let sel_work = CountedWork::default();
    let selected = measured_formats_with_options(
        &doc(html),
        &FormatsRequest::default(),
        None,
        Some(&PassageSelection {
            query: Some("dyneema precision".to_owned()),
            rank: Some(PassageRankMode::Keyword),
            max_tokens: Some(64),
            token_count: Some(TokenCountMode::Exact),
            numbered_links: false,
        }),
        &Context {
            work: sel_work.clone(),
            ..Context::default()
        },
    )
    .expect("selection succeeds");
    assert_eq!(selected.formats.main_content, Some(MainContent::Found));
    assert_eq!(
        sel_work.read(Row::PageParses),
        plain_work.read(Row::PageParses)
    );
    assert_eq!(
        sel_work.read(Row::PageTreeCopies),
        plain_work.read(Row::PageTreeCopies)
    );
    assert_eq!(
        sel_work.read(Row::PageReadabilityRuns),
        plain_work.read(Row::PageReadabilityRuns)
    );
    let passages = selected
        .formats
        .passages
        .expect("selection populates passages");
    assert!(passages.passages[0].excerpt.contains("Dyneema"));
    assert_ne!(passages.chunks.len(), 0);
    assert!(passages.budget.is_some());
}

/// Regression: resolving a `main` or `fit` citation alongside `markdown: { content: "full" }`
/// must still run `Reader::MainContent` (and `Fit` lists) rather than failing with `InvalidRange`.
#[test]
fn resolves_main_and_fit_citation_alongside_full_markdown_request() {
    let main_req: FormatsRequest =
        serde_json::from_value(json!({ "markdown": true, "passages": true })).unwrap();
    let main_passages = formats(&doc(MULTIPAGE_FIXTURE), &main_req, &Context::default())
        .passages
        .expect("main passages");
    let main_cite = &main_passages.passages[0].citation;

    let full_req: FormatsRequest =
        serde_json::from_value(json!({ "markdown": { "content": "full" } })).unwrap();
    let resolved_main = measured_formats_with_options(
        &doc(MULTIPAGE_FIXTURE),
        &full_req,
        Some(main_cite),
        None,
        &Context::default(),
    )
    .expect("main citation resolves alongside full markdown");
    assert!(resolved_main.formats.markdown.is_some());
    let resolved = resolved_main.formats.resolved.expect("resolved passage");
    assert_eq!(resolved.excerpt, main_passages.passages[0].excerpt);

    let fit_req: FormatsRequest =
        serde_json::from_value(json!({ "markdown": { "content": "fit" }, "passages": true }))
            .unwrap();
    let fit_passages = formats(&doc(MULTIPAGE_FIXTURE), &fit_req, &Context::default())
        .passages
        .expect("fit passages");
    let fit_cite = &fit_passages.passages[0].citation;
    let resolved_fit = measured_formats_with_options(
        &doc(MULTIPAGE_FIXTURE),
        &full_req,
        Some(fit_cite),
        None,
        &Context::default(),
    )
    .expect("fit citation resolves alongside full markdown");
    assert_eq!(
        resolved_fit.formats.resolved.expect("resolved fit").excerpt,
        fit_passages.passages[0].excerpt
    );
}

/// Regression: `PassageKind::Heading` citations preserve identical `heading_path`
/// across `extract_passages` and `resolve_in_canonical`, including ATX titles like `C#`,
/// while 4-space indented `#` lines are treated as code, not headings.
#[test]
fn heading_passage_round_trip_and_commonmark_atx_rules() {
    use goodfetch_protocol::page::PassageKind;

    let canonical = CanonicalExtraction {
        markdown: "# Section A\n\n## C#\n\n## Empty Sub ##\n\n    ## Not A Heading\n\nBody text.\n"
            .to_owned(),
        page_spans: Vec::new(),
        unavailable_ranges: Vec::new(),
    };
    let digest = "e".repeat(64);
    let id = extraction_identity(
        ExtractorIdentity::borrowed("dom_smoothie", "0.18", "retry"),
        MarkdownContent::Main,
        None,
        MainContentSource::Extractor,
    );
    let passages = extract_passages(&canonical, digest.clone(), id.clone());
    let headings: Vec<_> = passages
        .passages
        .iter()
        .filter(|p| p.kind == PassageKind::Heading)
        .collect();
    assert_eq!(headings.len(), 2);
    assert_eq!(headings[0].heading_path, vec!["Section A"]);
    assert_eq!(headings[1].heading_path, vec!["Section A", "C#"]);

    for heading in &headings {
        let resolved = resolve_in_canonical(&heading.citation, &canonical, &digest, id.clone())
            .expect("heading citation resolves");
        assert_eq!(resolved.heading_path, heading.heading_path);
    }

    let body = passages
        .passages
        .iter()
        .find(|p| p.excerpt.contains("Body text."))
        .expect("body passage");
    assert_eq!(body.heading_path, vec!["Section A", "Empty Sub"]);
    let resolved_body =
        resolve_in_canonical(&body.citation, &canonical, &digest, id).expect("body resolves");
    assert_eq!(resolved_body.heading_path, vec!["Section A", "Empty Sub"]);
}

/// Regression: unavailable page elements containing inner HTML/text are
/// redacted at the DOM level so redacted text is absent from `markdown` and
/// `passages`, emit a zero-width boundary, and reject spans crossing it with
/// `UnavailableContent`.
#[test]
fn unavailable_page_inner_html_is_excluded_from_passages_and_rejected_on_resolve() {
    let html = r#"<!doctype html><html><head><title>Redacted</title></head><body><article>
<section data-goodfetch-page="1"><p>Public opening paragraph with enough length for readability extraction.</p></section>
<section data-goodfetch-page="2" data-goodfetch-unavailable="Redacted"><p>REDACTED CONTENT THAT MUST NOT RESOLVE</p></section>
<section data-goodfetch-page="3"><p>Public closing paragraph with enough length for readability extraction.</p></section>
</article></body></html>"#;
    let req: FormatsRequest =
        serde_json::from_value(json!({ "markdown": { "content": "full" }, "passages": true }))
            .unwrap();
    let res = formats(&doc(html), &req, &Context::default());
    let md = res.markdown.as_deref().expect("markdown");
    assert!(!md.contains("REDACTED CONTENT"), "markdown leaked: {md}");
    let md_only_req: FormatsRequest =
        serde_json::from_value(json!({ "markdown": { "content": "full" } })).unwrap();
    let md_only = formats(&doc(html), &md_only_req, &Context::default());
    assert_eq!(
        md_only.markdown.as_deref(),
        Some(md),
        "markdown-only must stay byte-identical to markdown+passages"
    );

    let passages = res.passages.expect("passages");
    assert!(
        passages
            .passages
            .iter()
            .all(|p| !p.excerpt.contains("REDACTED CONTENT")),
        "unavailable content must not leak into passages: {:#?}",
        passages.passages
    );
    let unavail = passages
        .unavailable_ranges
        .iter()
        .find(|u| u.page == Some(2))
        .expect("unavailable range for page 2");
    assert_eq!(
        unavail.start, unavail.end,
        "DOM-redacted unavailable page emits zero-width boundary"
    );
    let p1 = passages
        .passages
        .iter()
        .find(|p| p.page == Some(1))
        .expect("page 1 passage");
    let p3 = passages
        .passages
        .iter()
        .find(|p| p.page == Some(3))
        .expect("page 3 passage");
    let crossing = goodfetch_protocol::page::PassageRef {
        source_sha256: passages.source_sha256.clone(),
        extraction: passages.extraction.id.clone(),
        start: p1.citation.start,
        end: p3.citation.end,
        unit: RangeUnit::Utf8Bytes,
        page: None,
        excerpt: None,
    };
    let err = resolve_passage(&doc(html), &crossing, &Context::default())
        .expect_err("range crossing redacted boundary must not resolve");
    assert_eq!(err.reason, PassageRejectionReason::UnavailableContent);
}

/// Regression: numbered links avoid collisions with pre-existing `[1]:` references,
/// handle CRLF fences, single-quoted titles containing `)`, and spaced `<...>` URLs.
#[test]
fn numbered_links_avoids_existing_refs_handles_crlf_and_quoted_titles() {
    let existing = "See [Old][1] and [New](https://new.test).\n\n[1]: https://old.test\n";
    let numbered = number_markdown_links(existing);
    assert!(numbered.contains("[Old][1]"), "{numbered}");
    assert!(numbered.contains("[New][2]"), "{numbered}");
    assert!(numbered.contains("[1]: https://old.test"), "{numbered}");
    assert!(numbered.contains("[2]: https://new.test\n"), "{numbered}");
    assert_eq!(numbered.matches("[1]: ").count(), 1, "{numbered}");

    let crlf = "```rust\r\nlet x = 1;\r\n```\r\n\r\nVisit [After](https://after.test).\r\n";
    let crlf_out = number_markdown_links(crlf);
    assert!(crlf_out.contains("[After][1]"), "{crlf_out}");
    assert!(
        crlf_out.ends_with("\n\n[1]: https://after.test\n"),
        "{crlf_out}"
    );

    let titles = "See [Doc](https://a.test 'note ) end') and [Angle](  <https://b.test/(1)> ) and [Wiki](https://en.test/Newton's_law).";
    let titles_out = number_markdown_links(titles);
    assert!(titles_out.contains("[Doc][1]"), "{titles_out}");
    assert!(titles_out.contains("[Angle][2]"), "{titles_out}");
    assert!(titles_out.contains("[Wiki][3]"), "{titles_out}");
    assert!(
        titles_out.contains("[1]: https://a.test 'note ) end'\n"),
        "{titles_out}"
    );
    assert!(
        titles_out.contains("[2]: <https://b.test/(1)>\n"),
        "{titles_out}"
    );
    assert!(
        titles_out.contains("[3]: https://en.test/Newton's_law\n"),
        "{titles_out}"
    );
}

/// Regression: `count_tokens` encodes special-token literals ordinarily, CRLF tables
/// split without corrupting GFM separators, unclosed code blocks synthesize a closing
/// fence, partial splits do not increment `omitted_passages`, and links are numbered
/// consistently across chunks.
#[test]
fn selection_special_tokens_crlf_table_unclosed_code_and_cross_chunk_links() {
    use crate::{count_tokens, extract_passages_with_selection};
    use goodfetch_protocol::page::{PassageSelection, TokenCountMode};

    // 1) Special-token literals in untrusted documents use ordinary BPE encoding.
    let hostile = "<|endoftext|><|endoftext|><|endoftext|>";
    let tc = count_tokens(hostile, TokenCountMode::Exact);
    assert!(
        tc.tokens > 10,
        "special-token literal must not bypass token count (got {})",
        tc.tokens
    );

    let identity = extraction_identity(
        ExtractorIdentity::borrowed("dom_smoothie", "0.18", "retry"),
        MarkdownContent::Main,
        None,
        MainContentSource::Extractor,
    );

    // 2) CRLF table splitting preserves valid separator row and does not increment omitted_passages.
    let crlf_table = CanonicalExtraction {
        markdown:
            "# Pricing\r\n\r\n| Plan | Price |\r\n| --- | --- |\r\n| A | $1 |\r\n| B | $2 |\r\n"
                .to_owned(),
        page_spans: Vec::new(),
        unavailable_ranges: Vec::new(),
    };
    let one_row = "# Pricing\n\n| Plan | Price |\n| --- | --- |\n| A | $1 |";
    let limit = u32::try_from(count_tokens(one_row, TokenCountMode::Exact).tokens).unwrap();
    let table_res = extract_passages_with_selection(
        &crlf_table,
        "f".repeat(64),
        identity.clone(),
        Some(&PassageSelection {
            max_tokens: Some(limit),
            token_count: Some(TokenCountMode::Exact),
            ..PassageSelection::default()
        }),
    );
    assert_eq!(table_res.chunks.len(), 1);
    assert_eq!(table_res.chunks[0].text, one_row);
    let table_budget = table_res.budget.expect("budget");
    assert!(table_budget.truncated);
    assert_eq!(table_budget.omitted_passages, 0);

    // 3) Unclosed code block synthesizes matching closing fence instead of using last code line.
    let unclosed = CanonicalExtraction {
        markdown: "# Code\n\n```rust\nlet a = 1;\nlet b = 2;\nlet c = 3;\nlet d = 4;".to_owned(),
        page_spans: Vec::new(),
        unavailable_ranges: Vec::new(),
    };
    let one_code_line = "# Code\n\n```rust\nlet a = 1;\n```";
    let code_limit =
        u32::try_from(count_tokens(one_code_line, TokenCountMode::Exact).tokens).unwrap();
    let code_res = extract_passages_with_selection(
        &unclosed,
        "f".repeat(64),
        identity.clone(),
        Some(&PassageSelection {
            max_tokens: Some(code_limit),
            token_count: Some(TokenCountMode::Exact),
            ..PassageSelection::default()
        }),
    );
    assert_eq!(code_res.chunks.len(), 1);
    assert_eq!(code_res.chunks[0].text, one_code_line);

    // 4) Consistent link numbering across multiple chunks (no `[1]` reset between chunks).
    let multi_chunks = CanonicalExtraction {
        markdown: "# Section One\n\nVisit [Alpha](https://a.test) and [Beta](https://b.test).\n\n# Section Two\n\nRevisit [Beta](https://b.test) and [Gamma](https://c.test).\n".to_owned(),
        page_spans: Vec::new(),
        unavailable_ranges: Vec::new(),
    };
    let chunked = extract_passages_with_selection(
        &multi_chunks,
        "f".repeat(64),
        identity,
        Some(&PassageSelection {
            max_tokens: Some(256),
            token_count: Some(TokenCountMode::Exact),
            numbered_links: true,
            ..PassageSelection::default()
        }),
    );
    assert_eq!(chunked.chunks.len(), 2);
    assert!(chunked.chunks[0].text.contains("[Alpha][1]"));
    assert!(chunked.chunks[0].text.contains("[Beta][2]"));
    assert!(chunked.chunks[1].text.contains("[Beta][2]"));
    assert!(chunked.chunks[1].text.contains("[Gamma][3]"));
    assert!(chunked.chunks[1].text.contains("[2]: https://b.test\n"));
    assert!(chunked.chunks[1].text.contains("[3]: https://c.test\n"));
    assert!(!chunked.chunks[1].text.contains("[1]:"));
}

/// Regression (B1): `{ passages: true } + resolve(full)` and `{} + selection +
/// resolve(full)` keep `Main` extraction active for passages while resolving
/// the `Full` citation in the same single parse.
#[test]
fn passages_or_selection_with_full_resolve_keeps_main_passages() {
    use goodfetch_protocol::page::{PassageRankMode, PassageSelection, TokenCountMode};

    let full_req: FormatsRequest =
        serde_json::from_value(json!({ "markdown": { "content": "full" }, "passages": true }))
            .unwrap();
    let full_passages = formats(&doc(MULTIPAGE_FIXTURE), &full_req, &Context::default())
        .passages
        .expect("full passages");
    let full_cite = full_passages.passages[0].citation.clone();

    let passages_only: FormatsRequest =
        serde_json::from_value(json!({ "passages": true })).unwrap();
    let res1 = measured_formats_with_options(
        &doc(MULTIPAGE_FIXTURE),
        &passages_only,
        Some(&full_cite),
        None,
        &Context::default(),
    )
    .expect("passages + full resolve succeeds");
    assert_eq!(res1.formats.main_content, Some(MainContent::Found));
    let p1 = res1.formats.passages.expect("main passages present");
    assert_ne!(p1.passages, Vec::new());
    assert_eq!(
        p1.extraction.main_content_source,
        MainContentSource::Extractor
    );
    let r1 = res1.formats.resolved.expect("full citation resolved");
    assert_eq!(r1.extraction.id, full_cite.extraction);

    let sel = PassageSelection {
        query: Some("resonance".to_owned()),
        rank: Some(PassageRankMode::Keyword),
        max_tokens: Some(128),
        token_count: Some(TokenCountMode::Exact),
        numbered_links: false,
    };
    let res2 = measured_formats_with_options(
        &doc(MULTIPAGE_FIXTURE),
        &FormatsRequest::default(),
        Some(&full_cite),
        Some(&sel),
        &Context::default(),
    )
    .expect("selection + full resolve succeeds");
    assert_eq!(res2.formats.main_content, Some(MainContent::Found));
    let p2 = res2.formats.passages.expect("selected main passages");
    assert_ne!(p2.passages, Vec::new());
    assert_ne!(p2.chunks, Vec::new());
    assert_eq!(
        p2.extraction.main_content_source,
        MainContentSource::Extractor
    );
    let r2 = res2.formats.resolved.expect("full citation resolved");
    assert_eq!(r2.extraction.id, full_cite.extraction);
}

/// Regression (B2): DOM-redacted headings, block-level unavailable elements,
/// readability-dropped unavailable `<aside>`, and direct `CanonicalExtraction`
/// non-empty `UnavailableRange` never leak headings, prefixes, or wipe later pages.
#[test]
fn unavailable_dom_redaction_and_direct_canonical_heading_guard() {
    use goodfetch_protocol::page::{PassageSelection, TokenCountMode};

    // (a) Redacted section with <h2>SECRET HEADING</h2> never leaks into markdown,
    // heading_path, resolve_passage, or selection chunks.
    let redacted_heading_html = r#"<!doctype html><html><head><title>Report</title></head><body><article>
<h1>Report</h1>
<section data-goodfetch-page="1"><p>Opening public summary paragraph with enough words to keep readability happy.</p></section>
<section data-goodfetch-page="2" data-goodfetch-unavailable="Redacted"><h2>SECRET HEADING</h2><p>REDACTED SECRET BODY THAT MUST NOT LEAK.</p></section>
<section data-goodfetch-page="3"><p>Closing public summary paragraph with enough words to keep readability happy.</p></section>
</article></body></html>"#;
    let req: FormatsRequest =
        serde_json::from_value(json!({ "markdown": true, "passages": true })).unwrap();
    let sel = PassageSelection {
        max_tokens: Some(256),
        token_count: Some(TokenCountMode::Exact),
        ..PassageSelection::default()
    };
    let measured = measured_formats_with_options(
        &doc(redacted_heading_html),
        &req,
        None,
        Some(&sel),
        &Context::default(),
    )
    .expect("extraction succeeds");
    let md = measured.formats.markdown.as_deref().expect("markdown");
    assert!(!md.contains("SECRET HEADING"), "{md}");
    let passages = measured.formats.passages.expect("passages");
    let p3 = passages
        .passages
        .iter()
        .find(|p| p.excerpt.contains("Closing public"))
        .expect("page 3 passage");
    assert!(!p3.heading_path.iter().any(|h| h.contains("SECRET")));
    assert!(
        passages
            .chunks
            .iter()
            .all(|c| !c.text.contains("SECRET HEADING"))
    );
    let resolved = resolve_passage(
        &doc(redacted_heading_html),
        &p3.citation,
        &Context::default(),
    )
    .expect("page 3 resolves");
    assert!(!resolved.heading_path.iter().any(|h| h.contains("SECRET")));

    // (b) Block-level unavailable elements leave zero `## ` / `> ` / fence prefix leaks.
    let block_unavail_html = r#"<!doctype html><html><head><title>Blocks</title></head><body><article>
<h1>Public Title</h1>
<p>Public opening paragraph with enough length for readability extraction.</p>
<h2 data-goodfetch-page="2" data-goodfetch-unavailable="Redacted">Secret Heading</h2>
<blockquote data-goodfetch-unavailable="Redacted"><p>Secret Quote</p></blockquote>
<pre data-goodfetch-unavailable="Redacted"><code>secret_code()</code></pre>
<p>Public closing paragraph with enough length for readability extraction.</p>
</article></body></html>"#;
    let block_res = formats(&doc(block_unavail_html), &req, &Context::default());
    let block_md = block_res.markdown.as_deref().expect("markdown");
    assert_eq!(
        block_md
            .lines()
            .filter(|l| l.starts_with('#'))
            .collect::<Vec<_>>(),
        vec!["## Public Title"],
        "unexpected heading prefix leaked: {block_md}"
    );
    assert!(
        !block_md.contains("Secret") && !block_md.contains("secret_code"),
        "secret text leaked: {block_md}"
    );
    assert!(!block_md.contains("> "), "quote prefix leaked: {block_md}");
    assert!(!block_md.contains("```"), "fence prefix leaked: {block_md}");

    // (c) Readability-dropped unavailable <aside> with shared word "Notice"
    // does not false-match or wipe out public page 3.
    let dropped_aside_html = r#"<!doctype html><html><head><title>Dropped</title></head><body><article>
<section data-goodfetch-page="1"><p>First public page discusses long-form architecture and design invariants in detail.</p></section>
<aside data-goodfetch-page="2" data-goodfetch-unavailable="Redacted" class="sidebar"><p>Notice</p></aside>
<section data-goodfetch-page="3"><p>Notice that the third public page remains completely readable and citable.</p></section>
</article></body></html>"#;
    let aside_res = formats(&doc(dropped_aside_html), &req, &Context::default());
    let aside_passages = aside_res.passages.expect("passages");
    let notice_p3 = aside_passages
        .passages
        .iter()
        .find(|p| p.excerpt.contains("Notice that the third public page"))
        .expect("page 3 must survive dropped unavailable aside");
    assert_eq!(notice_p3.page, Some(3));
    resolve_passage(
        &doc(dropped_aside_html),
        &notice_p3.citation,
        &Context::default(),
    )
    .expect("page 3 resolves cleanly");
}

/// Regression (B2 defense-in-depth): direct `CanonicalExtraction` with a
/// non-empty `UnavailableRange` over headings or code fences skips those lines
/// in both `extract_passages` and `resolve_in_canonical`.
#[test]
fn direct_canonical_unavailable_range_skips_headings_and_fences() {
    use goodfetch_protocol::page::UnavailableRange;

    let raw_md = "# Report\n\n## SECRET\n\n```rust\nSecret body.\n\nPublic tail.\n".to_owned();
    let secret_start = raw_md.find("## SECRET").unwrap() as u64;
    let secret_end = raw_md.find("Public tail.").unwrap() as u64;
    let canonical = CanonicalExtraction {
        markdown: raw_md,
        page_spans: Vec::new(),
        unavailable_ranges: vec![UnavailableRange {
            start: secret_start,
            end: secret_end,
            unit: RangeUnit::Utf8Bytes,
            page: Some(2),
            reason: "Redacted".to_owned(),
        }],
    };
    let id = extraction_identity(
        ExtractorIdentity::borrowed("custom", "1", "none"),
        MarkdownContent::Main,
        None,
        MainContentSource::Extractor,
    );
    let digest = "a".repeat(64);
    let extracted = extract_passages(&canonical, digest.clone(), id.clone());
    let tail = extracted
        .passages
        .iter()
        .find(|p| p.excerpt == "Public tail.")
        .expect("public tail passage");
    assert_eq!(tail.heading_path, vec!["Report"]);
    let resolved_tail =
        resolve_in_canonical(&tail.citation, &canonical, &digest, id).expect("tail resolves");
    assert_eq!(resolved_tail.heading_path, vec!["Report"]);
}

/// Regression (N1): `CommonMark` numeric bracket labels (`[1]`, `[2][]`,
/// `[ 1 ]:`, `> [1]:`, `[x][ 1 ]`, `![1]`) are reserved while inline `[1](url)`
/// stays unreserved and multibyte backslash escapes (`\é`) remain UTF-8-safe.
#[test]
fn numbered_links_reserves_commonmark_numeric_brackets_safely() {
    let prose = "Footnote [1] and [2][] appear in prose. Visit [New](https://new.test).";
    let prose_out = number_markdown_links(prose);
    assert!(prose_out.contains("[New][3]"), "{prose_out}");
    assert!(prose_out.contains("[3]: https://new.test\n"), "{prose_out}");

    let spaced = "See [Old][1] and [New](https://new.test).\n\n[ 1 ]: https://old.test\n";
    let spaced_out = number_markdown_links(spaced);
    assert!(spaced_out.contains("[New][2]"), "{spaced_out}");
    assert!(
        spaced_out.contains("[2]: https://new.test\n"),
        "{spaced_out}"
    );

    let quote_and_img =
        "> [1]: https://old.test\n\nSee [x][ 2 ], ![3], and [New](https://new.test).";
    let quote_out = number_markdown_links(quote_and_img);
    assert!(quote_out.contains("[New][4]"), "{quote_out}");

    let inline_num = "Click [1](https://a.test).";
    let inline_out = number_markdown_links(inline_num);
    assert!(inline_out.contains("[1][1]"), "{inline_out}");
    assert!(inline_out.contains("[1]: https://a.test\n"), "{inline_out}");

    let utf8_escape = "\\é [1] and [New](https://new.test).";
    let utf8_out = number_markdown_links(utf8_escape);
    assert!(utf8_out.contains("[New][2]"), "{utf8_out}");

    // Regression (R3 N2 / adv_r3_04): `[1](unclosed` or empty `[1]()` does not
    // parse as an inline link, so `1` must stay reserved to avoid hijacking
    // `[1]` as a CommonMark §6.5 shortcut reference link.
    let unclosed = "See [1](unclosed and [New](https://new.test).";
    let unclosed_out = number_markdown_links(unclosed);
    assert!(unclosed_out.contains("[New][2]"), "{unclosed_out}");
    assert!(
        unclosed_out.contains("[2]: https://new.test\n"),
        "{unclosed_out}"
    );
    assert!(!unclosed_out.contains("[1]: "), "{unclosed_out}");

    let empty_dest = "See [1]() and [New](https://new.test).";
    let empty_dest_out = number_markdown_links(empty_dest);
    assert!(empty_dest_out.contains("[New][2]"), "{empty_dest_out}");
}

/// Regression (R3 B2 / `adv_r3_02`): `dom_smoothie` demotes `<h1>` to `<h2>` in
/// `content: "main"` output; `align_markdown_span` must still match `<h1>`
/// lines so heading-only cover pages retain `page` attribution, `<h2>` chapter
/// headings stay inside their `PageByteSpan`, and subsequent unavailable
/// boundaries do not collapse to `0..0`.
#[test]
fn demoted_h1_headings_keep_page_spans_and_unavailable_boundaries_in_main_content() {
    let html = r#"<!doctype html><html><head><title>Book</title></head><body><article>
<section data-goodfetch-page="1"><h1>Cover Title Page One</h1></section>
<section data-goodfetch-page="2" data-goodfetch-unavailable="Redacted"><p>Secret page two body.</p></section>
<section data-goodfetch-page="3"><h1>Chapter Three Heading</h1><p>Long body paragraph with enough words for readability extraction to keep the entire article intact and readable.</p></section>
</article></body></html>"#;
    let req: FormatsRequest =
        serde_json::from_value(json!({ "markdown": true, "passages": true })).unwrap();
    let res = formats(&doc(html), &req, &Context::default());
    let md = res.markdown.as_deref().expect("markdown");
    let passages = res.passages.expect("passages");

    let cover = passages
        .passages
        .iter()
        .find(|p| p.excerpt == "## Cover Title Page One")
        .expect("cover heading passage");
    assert_eq!(
        cover.page,
        Some(1),
        "cover page attribution lost: {cover:#?}"
    );

    let p3_body = passages
        .passages
        .iter()
        .find(|p| p.excerpt.starts_with("Long body paragraph"))
        .expect("page 3 body passage");
    assert_eq!(p3_body.page, Some(3));
    assert_eq!(p3_body.heading_path, vec!["Chapter Three Heading"]);

    let unavail = passages
        .unavailable_ranges
        .iter()
        .find(|u| u.page == Some(2))
        .expect("unavailable page 2");
    assert_eq!(unavail.start, cover.citation.end);
    assert_eq!(unavail.end, cover.citation.end);

    // Chapter Three heading must also lie inside page 3's byte span.
    let ch3_start = md.find("## Chapter Three Heading").expect("ch3 heading");
    let ch3_end = ch3_start + "## Chapter Three Heading".len();
    let ch3_ref = goodfetch_protocol::page::PassageRef {
        source_sha256: passages.source_sha256.clone(),
        extraction: passages.extraction.id.clone(),
        start: ch3_start as u64,
        end: ch3_end as u64,
        unit: RangeUnit::Utf8Bytes,
        page: Some(3),
        excerpt: Some("## Chapter Three Heading".to_owned()),
    };
    let resolved_ch3 =
        resolve_passage(&doc(html), &ch3_ref, &Context::default()).expect("ch3 heading on page 3");
    assert_eq!(resolved_ch3.page, Some(3));

    // Spanning from cover page 1 into page 3 must fail UnavailableContent.
    let crossing = goodfetch_protocol::page::PassageRef {
        source_sha256: passages.source_sha256,
        extraction: passages.extraction.id,
        start: cover.citation.start,
        end: p3_body.citation.end,
        unit: RangeUnit::Utf8Bytes,
        page: None,
        excerpt: None,
    };
    let err = resolve_passage(&doc(html), &crossing, &Context::default())
        .expect_err("range crossing redacted page 2 must fail");
    assert_eq!(err.reason, PassageRejectionReason::UnavailableContent);
}

/// Regression (R3 B1 / `adv_r3_01` case a): zero-width `UnavailableRange`
/// boundaries land at the exact document-order byte offset in unpaginated HTML
/// with mid-document unavailable blocks, preserving `{ markdown: true }`
/// byte-identity.
#[test]
fn unavailable_boundaries_align_in_unpaginated_html_with_mid_document_redactions() {
    let md_only: FormatsRequest = serde_json::from_value(json!({ "markdown": true })).unwrap();
    let req: FormatsRequest =
        serde_json::from_value(json!({ "markdown": true, "passages": true })).unwrap();

    let unpaginated = r#"<!doctype html><html><head><title>Blocks</title></head><body><article>
<h1>Public Title</h1>
<p>Public opening paragraph with enough length for readability extraction.</p>
<h2 data-goodfetch-page="2" data-goodfetch-unavailable="Redacted">Secret Heading</h2>
<blockquote data-goodfetch-unavailable="Redacted"><p>Secret Quote</p></blockquote>
<pre data-goodfetch-unavailable="Redacted"><code>secret_code()</code></pre>
<p>Public closing paragraph with enough length for readability extraction.</p>
</article></body></html>"#;
    let res_a = formats(&doc(unpaginated), &req, &Context::default());
    assert_eq!(
        res_a.markdown,
        formats(&doc(unpaginated), &md_only, &Context::default()).markdown,
        "byte-identity for case (a)"
    );
    let pass_a = res_a.passages.expect("passages a");
    let open_a = pass_a
        .passages
        .iter()
        .find(|p| p.excerpt.starts_with("Public opening"))
        .expect("opening passage");
    let close_a = pass_a
        .passages
        .iter()
        .find(|p| p.excerpt.starts_with("Public closing"))
        .expect("closing passage");
    assert_eq!(pass_a.unavailable_ranges.len(), 3);
    for u in &pass_a.unavailable_ranges {
        assert_eq!(u.start, open_a.citation.end);
        assert_eq!(u.end, open_a.citation.end);
    }
    resolve_passage(&doc(unpaginated), &open_a.citation, &Context::default())
        .expect("opening resolves");
    resolve_passage(&doc(unpaginated), &close_a.citation, &Context::default())
        .expect("closing resolves");
    let cross_a = goodfetch_protocol::page::PassageRef {
        source_sha256: pass_a.source_sha256,
        extraction: pass_a.extraction.id,
        start: open_a.citation.start,
        end: close_a.citation.end,
        unit: RangeUnit::Utf8Bytes,
        page: None,
        excerpt: None,
    };
    let err_a = resolve_passage(&doc(unpaginated), &cross_a, &Context::default())
        .expect_err("crossing redacted blocks in unpaginated HTML must fail");
    assert_eq!(err_a.reason, PassageRejectionReason::UnavailableContent);
}

/// Regression (R3 B1 / `adv_r3_01` case b): unavailable elements nested inside
/// an available `data-goodfetch-page` section split the page span around the
/// redacted boundary while keeping contiguous unredacted siblings merged.
#[test]
fn unavailable_boundaries_split_nested_redactions_inside_available_page_section() {
    let md_only: FormatsRequest = serde_json::from_value(json!({ "markdown": true })).unwrap();
    let req: FormatsRequest =
        serde_json::from_value(json!({ "markdown": true, "passages": true })).unwrap();

    let nested = r#"<!doctype html><html><head><title>Nested</title></head><body><article>
<section data-goodfetch-page="1">
  <div class="lead"><p>First public paragraph inside page one with plenty of words for readability.</p></div>
  <div class="inner">
    <p>Second public paragraph before redaction with plenty of words for readability.</p>
    <div data-goodfetch-unavailable="Redacted"><p>SECRET INNER CONTENT</p></div>
    <p>Third public paragraph after redaction with plenty of words for readability.</p>
  </div>
</section>
</article></body></html>"#;
    let res_b = formats(&doc(nested), &req, &Context::default());
    assert_eq!(
        res_b.markdown,
        formats(&doc(nested), &md_only, &Context::default()).markdown,
        "byte-identity for case (b)"
    );
    let pass_b = res_b.passages.expect("passages b");
    let first_b = pass_b
        .passages
        .iter()
        .find(|p| p.excerpt.starts_with("First public"))
        .expect("first passage");
    let second_b = pass_b
        .passages
        .iter()
        .find(|p| p.excerpt.starts_with("Second public"))
        .expect("second passage");
    let third_b = pass_b
        .passages
        .iter()
        .find(|p| p.excerpt.starts_with("Third public"))
        .expect("third passage");
    assert_eq!(first_b.page, Some(1));
    assert_eq!(second_b.page, Some(1));
    assert_eq!(third_b.page, Some(1));
    assert_eq!(pass_b.unavailable_ranges.len(), 1);
    assert_eq!(pass_b.unavailable_ranges[0].start, second_b.citation.end);
    assert_eq!(pass_b.unavailable_ranges[0].end, second_b.citation.end);

    let before_redaction = goodfetch_protocol::page::PassageRef {
        source_sha256: pass_b.source_sha256.clone(),
        extraction: pass_b.extraction.id.clone(),
        start: first_b.citation.start,
        end: second_b.citation.end,
        unit: RangeUnit::Utf8Bytes,
        page: Some(1),
        excerpt: None,
    };
    let resolved_before = resolve_passage(&doc(nested), &before_redaction, &Context::default())
        .expect("contiguous page 1 paragraphs before redaction resolve");
    assert_eq!(resolved_before.page, Some(1));

    let cross_b = goodfetch_protocol::page::PassageRef {
        source_sha256: pass_b.source_sha256,
        extraction: pass_b.extraction.id,
        start: first_b.citation.start,
        end: third_b.citation.end,
        unit: RangeUnit::Utf8Bytes,
        page: None,
        excerpt: None,
    };
    let err_b = resolve_passage(&doc(nested), &cross_b, &Context::default())
        .expect_err("crossing nested redacted div must fail");
    assert_eq!(err_b.reason, PassageRejectionReason::UnavailableContent);
}

/// Regression (R3 B1 / `adv_r3_01` case c): unannotated public content between
/// an available page and a subsequent unavailable section stays before the
/// unavailable boundary.
#[test]
fn unavailable_boundaries_advance_past_unannotated_siblings_before_redacted_page() {
    let md_only: FormatsRequest = serde_json::from_value(json!({ "markdown": true })).unwrap();
    let req: FormatsRequest =
        serde_json::from_value(json!({ "markdown": true, "passages": true })).unwrap();

    let mixed = r#"<!doctype html><html><head><title>Mixed</title></head><body><article>
<section data-goodfetch-page="1"><p>Page one public paragraph with enough length for readability extraction.</p></section>
<p>Unannotated middle public paragraph with enough length for readability extraction.</p>
<section data-goodfetch-page="2" data-goodfetch-unavailable="Redacted"><p>Secret page two.</p></section>
<section data-goodfetch-page="3"><p>Page three public paragraph with enough length for readability extraction.</p></section>
</article></body></html>"#;
    let res_c = formats(&doc(mixed), &req, &Context::default());
    assert_eq!(
        res_c.markdown,
        formats(&doc(mixed), &md_only, &Context::default()).markdown,
        "byte-identity for case (c)"
    );
    let pass_c = res_c.passages.expect("passages c");
    let p1_c = pass_c
        .passages
        .iter()
        .find(|p| p.excerpt.starts_with("Page one"))
        .expect("p1");
    let mid_c = pass_c
        .passages
        .iter()
        .find(|p| p.excerpt.starts_with("Unannotated middle"))
        .expect("mid");
    let p3_c = pass_c
        .passages
        .iter()
        .find(|p| p.excerpt.starts_with("Page three"))
        .expect("p3");
    assert_eq!(p1_c.page, Some(1));
    assert_eq!(mid_c.page, None);
    assert_eq!(p3_c.page, Some(3));
    assert_eq!(pass_c.unavailable_ranges.len(), 1);
    assert_eq!(pass_c.unavailable_ranges[0].page, Some(2));
    assert_eq!(pass_c.unavailable_ranges[0].start, mid_c.citation.end);
    assert_eq!(pass_c.unavailable_ranges[0].end, mid_c.citation.end);

    let public_span = goodfetch_protocol::page::PassageRef {
        source_sha256: pass_c.source_sha256.clone(),
        extraction: pass_c.extraction.id.clone(),
        start: p1_c.citation.start,
        end: mid_c.citation.end,
        unit: RangeUnit::Utf8Bytes,
        page: None,
        excerpt: None,
    };
    resolve_passage(&doc(mixed), &public_span, &Context::default())
        .expect("public span before redacted page 2 must resolve");

    let cross_c = goodfetch_protocol::page::PassageRef {
        source_sha256: pass_c.source_sha256,
        extraction: pass_c.extraction.id,
        start: mid_c.citation.start,
        end: p3_c.citation.end,
        unit: RangeUnit::Utf8Bytes,
        page: None,
        excerpt: None,
    };
    let err_c = resolve_passage(&doc(mixed), &cross_c, &Context::default())
        .expect_err("span crossing redacted page 2 after unannotated sibling must fail");
    assert_eq!(err_c.reason, PassageRejectionReason::UnavailableContent);
}

/// Regression (R3 N1 / `adv_r3_05` list): a redacted `<li>` between two public
/// `<li>` elements emits a zero-width boundary that splits the list block so
/// both adjacent public items remain extractable and resolvable.
#[test]
fn mid_block_unavailable_list_item_preserves_adjacent_public_items() {
    let list_html = r#"<!doctype html><html><head><title>List</title></head><body><article>
<ul>
<li data-goodfetch-page="1">Item one public text with enough words for readability.</li>
<li data-goodfetch-page="2" data-goodfetch-unavailable="Redacted">Item two secret text that must never appear.</li>
<li data-goodfetch-page="3">Item three public text with enough words for readability.</li>
</ul>
</article></body></html>"#;
    let req: FormatsRequest =
        serde_json::from_value(json!({ "markdown": { "content": "full" }, "passages": true }))
            .unwrap();
    let list_res = formats(&doc(list_html), &req, &Context::default());
    let list_passages = list_res.passages.expect("list passages");
    let item1 = list_passages
        .passages
        .iter()
        .find(|p| p.excerpt.contains("Item one public text"))
        .expect("item 1 must not be dropped");
    let item3 = list_passages
        .passages
        .iter()
        .find(|p| p.excerpt.contains("Item three public text"))
        .expect("item 3 must not be dropped");
    assert_eq!(item1.page, Some(1));
    assert_eq!(item3.page, Some(3));
    assert!(
        list_passages
            .passages
            .iter()
            .all(|p| !p.excerpt.contains("secret"))
    );
    resolve_passage(&doc(list_html), &item1.citation, &Context::default())
        .expect("item 1 resolves");
    resolve_passage(&doc(list_html), &item3.citation, &Context::default())
        .expect("item 3 resolves");
    let cross_list = goodfetch_protocol::page::PassageRef {
        source_sha256: list_passages.source_sha256,
        extraction: list_passages.extraction.id,
        start: item1.citation.start,
        end: item3.citation.end,
        unit: RangeUnit::Utf8Bytes,
        page: None,
        excerpt: None,
    };
    let err_list = resolve_passage(&doc(list_html), &cross_list, &Context::default())
        .expect_err("spanning across redacted list item must fail");
    assert_eq!(err_list.reason, PassageRejectionReason::UnavailableContent);
}

/// Regression (R3 N1 / `adv_r3_05` direct canonical): non-empty unavailable
/// continuation lines in paragraphs and GFM tables break the block before the
/// unavailable line instead of dropping preceding public lines.
#[test]
fn direct_canonical_mid_block_unavailable_splits_paragraphs_and_tables() {
    use goodfetch_protocol::page::UnavailableRange;

    let raw_md =
        "# Report\n\nPublic line one.\nSecret line two.\n\nPublic line three.\n".to_owned();
    let secret_start = raw_md.find("Secret line two.").unwrap() as u64;
    let secret_end = secret_start + "Secret line two.\n".len() as u64;
    let canonical = CanonicalExtraction {
        markdown: raw_md,
        page_spans: Vec::new(),
        unavailable_ranges: vec![UnavailableRange {
            start: secret_start,
            end: secret_end,
            unit: RangeUnit::Utf8Bytes,
            page: None,
            reason: "Redacted".to_owned(),
        }],
    };
    let id = extraction_identity(
        ExtractorIdentity::borrowed("custom", "1", "none"),
        MarkdownContent::Main,
        None,
        MainContentSource::Extractor,
    );
    let digest = "b".repeat(64);
    let extracted = extract_passages(&canonical, digest.clone(), id.clone());
    let excerpts: Vec<&str> = extracted
        .passages
        .iter()
        .map(|p| p.excerpt.as_str())
        .collect();
    assert_eq!(excerpts, vec!["Public line one.", "Public line three."]);
    for p in &extracted.passages {
        resolve_in_canonical(&p.citation, &canonical, &digest, id.clone())
            .expect("public line resolves");
    }

    let table_md =
        "| Col | Val |\n| --- | --- |\n| Public1 | 1 |\n| Secret | 2 |\n| Public2 | 3 |\n"
            .to_owned();
    let row_start = table_md.find("| Secret | 2 |").unwrap() as u64;
    let row_end = row_start + "| Secret | 2 |\n".len() as u64;
    let table_canonical = CanonicalExtraction {
        markdown: table_md,
        page_spans: Vec::new(),
        unavailable_ranges: vec![UnavailableRange {
            start: row_start,
            end: row_end,
            unit: RangeUnit::Utf8Bytes,
            page: None,
            reason: "Redacted".to_owned(),
        }],
    };
    let table_extracted = extract_passages(&table_canonical, digest, id);
    assert!(
        table_extracted
            .passages
            .iter()
            .any(|p| p.excerpt.contains("| Public1 | 1 |")),
        "public table prefix dropped: {:#?}",
        table_extracted.passages
    );
    assert!(
        table_extracted
            .passages
            .iter()
            .any(|p| p.excerpt.contains("| Public2 | 3 |")),
        "public table tail dropped: {:#?}",
        table_extracted.passages
    );
    assert!(
        table_extracted
            .passages
            .iter()
            .all(|p| !p.excerpt.contains("Secret")),
        "secret row leaked: {:#?}",
        table_extracted.passages
    );
}

/// Regression (R3 `adv_r3_03`): multi-slice combinations (`full`/`fit`/`main`
/// across markdown, passages, selection, and resolve), uppercase
/// `DATA-GOODFETCH-UNAVAILABLE`, and shadow-DOM unavailable nodes stay
/// redacted and byte-identical between `{ markdown: true }` and
/// `{ markdown: true, passages: true }`.
#[test]
fn multi_slice_matrix_uppercase_and_shadow_dom_unavailable_redaction() {
    use goodfetch_protocol::page::{PassageSelection, TokenCountMode};

    // (1) Multi-slice matrix: markdown=full + passages=true + resolve(main),
    // markdown=fit + passages=true + resolve(full), markdown=full + selection + resolve(main).
    let main_req: FormatsRequest = serde_json::from_value(json!({ "passages": true })).unwrap();
    let full_req: FormatsRequest =
        serde_json::from_value(json!({ "markdown": { "content": "full" }, "passages": true }))
            .unwrap();
    let main_cite = formats(&doc(MULTIPAGE_FIXTURE), &main_req, &Context::default())
        .passages
        .unwrap()
        .passages[0]
        .citation
        .clone();
    let full_cite = formats(&doc(MULTIPAGE_FIXTURE), &full_req, &Context::default())
        .passages
        .unwrap()
        .passages[0]
        .citation
        .clone();

    let res_full_main = measured_formats_with_options(
        &doc(MULTIPAGE_FIXTURE),
        &full_req,
        Some(&main_cite),
        None,
        &Context::default(),
    )
    .expect("markdown=full + passages + resolve(main)");
    assert_eq!(
        res_full_main.formats.resolved.unwrap().extraction.id,
        main_cite.extraction
    );
    assert_eq!(
        res_full_main.formats.passages.unwrap().extraction.content,
        MarkdownContent::Full
    );

    let fit_req: FormatsRequest =
        serde_json::from_value(json!({ "markdown": { "content": "fit" }, "passages": true }))
            .unwrap();
    let res_fit_full = measured_formats_with_options(
        &doc(MULTIPAGE_FIXTURE),
        &fit_req,
        Some(&full_cite),
        None,
        &Context::default(),
    )
    .expect("markdown=fit + passages + resolve(full)");
    assert_eq!(
        res_fit_full.formats.resolved.unwrap().extraction.id,
        full_cite.extraction
    );
    assert_eq!(
        res_fit_full.formats.passages.unwrap().extraction.content,
        MarkdownContent::Fit
    );

    let full_md_only: FormatsRequest =
        serde_json::from_value(json!({ "markdown": { "content": "full" } })).unwrap();
    let sel = PassageSelection {
        max_tokens: Some(128),
        token_count: Some(TokenCountMode::Exact),
        ..PassageSelection::default()
    };
    let res_full_sel_main = measured_formats_with_options(
        &doc(MULTIPAGE_FIXTURE),
        &full_md_only,
        Some(&main_cite),
        Some(&sel),
        &Context::default(),
    )
    .expect("markdown=full + selection + resolve(main)");
    assert_eq!(
        res_full_sel_main.formats.resolved.unwrap().extraction.id,
        main_cite.extraction
    );
    assert_eq!(
        res_full_sel_main
            .formats
            .passages
            .unwrap()
            .extraction
            .content,
        MarkdownContent::Full
    );

    // (2) Uppercase DATA-GOODFETCH-UNAVAILABLE + shadow-DOM unavailable redaction.
    let shadow_upper_html = r#"<!doctype html><html><head><title>Shadow</title></head><body><article>
<p>Public opening paragraph with enough length for readability extraction.</p>
<div DATA-GOODFETCH-UNAVAILABLE="Redacted"><p>UPPERCASE SECRET</p></div>
<x-card><template shadowrootmode="open"><p>Shadow public text with enough length for readability.</p><div data-goodfetch-unavailable="Redacted"><p>SHADOW SECRET</p></div></template></x-card>
<p>Public closing paragraph with enough length for readability extraction.</p>
</article></body></html>"#;
    let md_only: FormatsRequest = serde_json::from_value(json!({ "markdown": true })).unwrap();
    let md_and_pass: FormatsRequest =
        serde_json::from_value(json!({ "markdown": true, "passages": true })).unwrap();
    let plain = formats(&doc(shadow_upper_html), &md_only, &Context::default());
    let with_pass = formats(&doc(shadow_upper_html), &md_and_pass, &Context::default());
    assert_eq!(plain.markdown, with_pass.markdown);
    let md = with_pass.markdown.as_deref().expect("markdown");
    assert!(!md.contains("UPPERCASE SECRET"), "{md}");
    assert!(!md.contains("SHADOW SECRET"), "{md}");
    assert!(md.contains("Shadow public text"), "{md}");
    let pass = with_pass.passages.expect("passages");
    assert_eq!(pass.unavailable_ranges.len(), 2);
}

/// Regression (R4 B1 / `adv_r4_01a` & `adv_r4_01b`): `<h1>` demoted to `<h2>`
/// by `dom_smoothie` keeps exact `PageByteSpan` and `UnavailableRange` offsets
/// even when a later fenced code block contains a `# Heading` comment matching
/// the original `<h1>` text.
#[test]
fn demoted_h1_does_not_misalign_to_code_block_comment_in_main_content() {
    let md_only: FormatsRequest = serde_json::from_value(json!({ "markdown": true })).unwrap();
    let req: FormatsRequest =
        serde_json::from_value(json!({ "markdown": true, "passages": true })).unwrap();

    // adv_r4_01a: Page 1 h1 + redacted Page 2 + Page 3 fenced `# Setup Guide` + body.
    let html_a = r#"<!doctype html><html><head><title>Install</title></head><body><article>
<section data-goodfetch-page="1"><h1>Setup Guide</h1></section>
<section data-goodfetch-page="2" data-goodfetch-unavailable="Redacted"><p>Secret instructions.</p></section>
<section data-goodfetch-page="3">
<pre><code># Setup Guide
echo ready</code></pre>
<p>Long body paragraph describing installation steps in sufficient detail so readability preserves every section cleanly without stripping anything.</p>
</section>
</article></body></html>"#;
    let res_a = formats(&doc(html_a), &req, &Context::default());
    assert_eq!(
        res_a.markdown,
        formats(&doc(html_a), &md_only, &Context::default()).markdown
    );
    let md_a = res_a.markdown.as_deref().expect("markdown a");
    let pass_a = res_a.passages.expect("passages a");

    let heading_start = md_a.find("## Setup Guide").expect("demoted h2");
    let heading_end = heading_start + "## Setup Guide".len();
    let heading_ref = goodfetch_protocol::page::PassageRef {
        source_sha256: pass_a.source_sha256.clone(),
        extraction: pass_a.extraction.id.clone(),
        start: heading_start as u64,
        end: heading_end as u64,
        unit: RangeUnit::Utf8Bytes,
        page: Some(1),
        excerpt: Some("## Setup Guide".to_owned()),
    };
    let resolved_h =
        resolve_passage(&doc(html_a), &heading_ref, &Context::default()).expect("p1 heading");
    assert_eq!(resolved_h.page, Some(1));

    assert_eq!(pass_a.unavailable_ranges.len(), 1);
    assert_eq!(pass_a.unavailable_ranges[0].page, Some(2));
    assert_eq!(pass_a.unavailable_ranges[0].start, heading_end as u64);
    assert_eq!(pass_a.unavailable_ranges[0].end, heading_end as u64);

    let code_p = pass_a
        .passages
        .iter()
        .find(|p| p.excerpt.contains("# Setup Guide"))
        .expect("page 3 code block must remain in passages");
    assert_eq!(code_p.page, Some(3));
    let resolved_code = resolve_passage(&doc(html_a), &code_p.citation, &Context::default())
        .expect("page 3 code block resolves");
    assert_eq!(resolved_code.page, Some(3));

    let crossing = goodfetch_protocol::page::PassageRef {
        source_sha256: pass_a.source_sha256,
        extraction: pass_a.extraction.id,
        start: heading_start as u64,
        end: code_p.citation.end,
        unit: RangeUnit::Utf8Bytes,
        page: None,
        excerpt: None,
    };
    let err = resolve_passage(&doc(html_a), &crossing, &Context::default())
        .expect_err("crossing redacted page 2 into code block must fail");
    assert_eq!(err.reason, PassageRejectionReason::UnavailableContent);

    // adv_r4_01b: single page with h1 + fenced `# Overview` comment + body.
    let html_b = r#"<!doctype html><html><head><title>Doc</title></head><body><article>
<section data-goodfetch-page="1">
<h1>Overview</h1>
<pre><code># Overview
echo hi</code></pre>
<p>Detailed overview paragraph with enough prose for readability extraction to keep both the heading and the code sample on page one.</p>
</section>
</article></body></html>"#;
    let res_b = formats(&doc(html_b), &req, &Context::default());
    let md_b = res_b.markdown.as_deref().expect("markdown b");
    let pass_b = res_b.passages.expect("passages b");
    let ov_start = md_b.find("## Overview").expect("demoted overview");
    let ov_end = ov_start + "## Overview".len();
    let ov_ref = goodfetch_protocol::page::PassageRef {
        source_sha256: pass_b.source_sha256.clone(),
        extraction: pass_b.extraction.id.clone(),
        start: ov_start as u64,
        end: ov_end as u64,
        unit: RangeUnit::Utf8Bytes,
        page: Some(1),
        excerpt: Some("## Overview".to_owned()),
    };
    assert_eq!(
        resolve_passage(&doc(html_b), &ov_ref, &Context::default())
            .expect("p1 overview resolves")
            .page,
        Some(1)
    );
    let code_b = pass_b
        .passages
        .iter()
        .find(|p| p.excerpt.contains("# Overview"))
        .expect("p1 code block");
    assert_eq!(code_b.page, Some(1));
    assert_eq!(
        resolve_passage(&doc(html_b), &code_b.citation, &Context::default())
            .expect("p1 code resolves")
            .page,
        Some(1)
    );
}

/// Regression (R4 B1 / `adv_r4_02a` & `adv_r4_02b`): headings or sidebars
/// stripped by Readability on Page 1 never hijack alignment to an identical
/// heading on Page 3 across a redacted Page 2.
#[test]
fn readability_dropped_heading_or_aside_never_jumps_alignment_across_redacted_page() {
    let req: FormatsRequest =
        serde_json::from_value(json!({ "markdown": true, "passages": true })).unwrap();

    // adv_r4_02a: `<title>Overview</title>` causes Readability to strip Page 1 `<h1>Overview</h1>`.
    let html_a = r#"<!doctype html><html><head><title>Overview</title></head><body><article>
<section data-goodfetch-page="1">
<h1>Overview</h1>
<p>Page one body paragraph with sufficient length so readability retains the article content intact.</p>
</section>
<section data-goodfetch-page="2" data-goodfetch-unavailable="Redacted"><p>Secret page two.</p></section>
<section data-goodfetch-page="3">
<h2>Overview</h2>
<p>Page three body paragraph with sufficient length so readability retains the closing content intact.</p>
</section>
</article></body></html>"#;
    let pass_a = formats(&doc(html_a), &req, &Context::default())
        .passages
        .expect("passages a");
    let p1_a = pass_a
        .passages
        .iter()
        .find(|p| p.excerpt.starts_with("Page one body"))
        .expect("p1 a");
    let p3_a = pass_a
        .passages
        .iter()
        .find(|p| p.excerpt.starts_with("Page three body"))
        .expect("p3 a");
    assert_eq!(p1_a.page, Some(1));
    assert_eq!(p3_a.page, Some(3));
    assert_eq!(pass_a.unavailable_ranges.len(), 1);
    assert_eq!(pass_a.unavailable_ranges[0].start, p1_a.citation.end);
    assert_eq!(pass_a.unavailable_ranges[0].end, p1_a.citation.end);
    resolve_passage(&doc(html_a), &p1_a.citation, &Context::default()).expect("p1 a resolves");
    resolve_passage(&doc(html_a), &p3_a.citation, &Context::default()).expect("p3 a resolves");
    let cross_a = goodfetch_protocol::page::PassageRef {
        source_sha256: pass_a.source_sha256,
        extraction: pass_a.extraction.id,
        start: p1_a.citation.start,
        end: p3_a.citation.end,
        unit: RangeUnit::Utf8Bytes,
        page: None,
        excerpt: None,
    };
    let err_a = resolve_passage(&doc(html_a), &cross_a, &Context::default())
        .expect_err("crossing redacted page 2 must fail");
    assert_eq!(err_a.reason, PassageRejectionReason::UnavailableContent);

    // adv_r4_02b: Readability strips `<aside class="sidebar"><h2>Summary</h2></aside>` on Page 1.
    let html_b = r#"<!doctype html><html><head><title>Report</title></head><body><article>
<section data-goodfetch-page="1">
<aside class="sidebar"><h2>Summary</h2></aside>
<p>Page one analytical paragraph with enough prose for readability extraction to keep it.</p>
</section>
<section data-goodfetch-page="2" data-goodfetch-unavailable="Redacted"><p>Secret page two.</p></section>
<section data-goodfetch-page="3">
<h2>Summary</h2>
<p>Page three concluding paragraph with enough prose for readability extraction to keep it.</p>
</section>
</article></body></html>"#;
    let pass_b = formats(&doc(html_b), &req, &Context::default())
        .passages
        .expect("passages b");
    let p1_b = pass_b
        .passages
        .iter()
        .find(|p| p.excerpt.starts_with("Page one analytical"))
        .expect("p1 b");
    let p3_b = pass_b
        .passages
        .iter()
        .find(|p| p.excerpt.starts_with("Page three concluding"))
        .expect("p3 b");
    assert_eq!(p1_b.page, Some(1));
    assert_eq!(p3_b.page, Some(3));
    assert_eq!(pass_b.unavailable_ranges.len(), 1);
    assert_eq!(pass_b.unavailable_ranges[0].start, p1_b.citation.end);
    assert_eq!(pass_b.unavailable_ranges[0].end, p1_b.citation.end);
    resolve_passage(&doc(html_b), &p1_b.citation, &Context::default()).expect("p1 b resolves");
    resolve_passage(&doc(html_b), &p3_b.citation, &Context::default()).expect("p3 b resolves");
    let cross_b = goodfetch_protocol::page::PassageRef {
        source_sha256: pass_b.source_sha256,
        extraction: pass_b.extraction.id,
        start: p1_b.citation.start,
        end: p3_b.citation.end,
        unit: RangeUnit::Utf8Bytes,
        page: None,
        excerpt: None,
    };
    let err_b = resolve_passage(&doc(html_b), &cross_b, &Context::default())
        .expect_err("crossing redacted page 2 after dropped aside must fail");
    assert_eq!(err_b.reason, PassageRejectionReason::UnavailableContent);
}

/// Regression (R4 N1 / `adv_r4_03`): duplicate unannotated paragraph before a
/// page-annotated identical paragraph never steals `page: Some(1)` even when
/// no unavailable elements are present.
#[test]
fn duplicate_unannotated_paragraph_does_not_steal_later_page_attribution() {
    let html = r#"<!doctype html><html><head><title>Dup</title></head><body><article>
<p>Repeated summary paragraph with enough words so readability retains every occurrence.</p>
<section data-goodfetch-page="1"><p>Repeated summary paragraph with enough words so readability retains every occurrence.</p></section>
</article></body></html>"#;

    let full_req: FormatsRequest =
        serde_json::from_value(json!({ "markdown": { "content": "full" }, "passages": true }))
            .unwrap();
    let full_pass = formats(&doc(html), &full_req, &Context::default())
        .passages
        .expect("full passages");
    assert_eq!(full_pass.passages.len(), 2);
    assert_eq!(full_pass.passages[0].page, None);
    assert_eq!(full_pass.passages[1].page, Some(1));
    assert_eq!(
        resolve_passage(
            &doc(html),
            &full_pass.passages[1].citation,
            &Context::default()
        )
        .expect("full p1 resolves")
        .page,
        Some(1)
    );

    let main_req: FormatsRequest =
        serde_json::from_value(json!({ "markdown": true, "passages": true })).unwrap();
    let main_pass = formats(&doc(html), &main_req, &Context::default())
        .passages
        .expect("main passages");
    assert_eq!(main_pass.passages.len(), 2);
    assert_eq!(main_pass.passages[0].page, None);
    assert_eq!(main_pass.passages[1].page, Some(1));
    assert_eq!(
        resolve_passage(
            &doc(html),
            &main_pass.passages[1].citation,
            &Context::default()
        )
        .expect("main p1 resolves")
        .page,
        Some(1)
    );
}

fn assert_adv_r4_04_ol(md_only: &FormatsRequest, req: &FormatsRequest) {
    // adv_r4_04a: `<ol>` with page 1, redacted page 2, page 3.
    let ol_html = r#"<!doctype html><html><head><title>Ordered</title></head><body><article>
<p>Introductory paragraph ensuring readability retains the ordered list in full.</p>
<ol>
<li data-goodfetch-page="1">First ordered item public text with sufficient detail.</li>
<li data-goodfetch-page="2" data-goodfetch-unavailable="Redacted">Second ordered secret text.</li>
<li data-goodfetch-page="3">Third ordered item public text with sufficient detail.</li>
</ol>
</article></body></html>"#;
    let ol_res = formats(&doc(ol_html), req, &Context::default());
    assert_eq!(
        ol_res.markdown,
        formats(&doc(ol_html), md_only, &Context::default()).markdown
    );
    let ol_pass = ol_res.passages.expect("ol passages");
    let ol1 = ol_pass
        .passages
        .iter()
        .find(|p| p.excerpt.contains("First ordered item"))
        .expect("ol item 1");
    let ol3 = ol_pass
        .passages
        .iter()
        .find(|p| p.excerpt.contains("Third ordered item"))
        .expect("ol item 3");
    assert_eq!(ol1.page, Some(1));
    assert_eq!(ol3.page, Some(3));
    assert_eq!(ol_pass.unavailable_ranges.len(), 1);
    assert_eq!(ol_pass.unavailable_ranges[0].start, ol1.citation.end);
    assert_eq!(ol_pass.unavailable_ranges[0].end, ol1.citation.end);
    resolve_passage(&doc(ol_html), &ol1.citation, &Context::default()).expect("ol1 resolves");
    resolve_passage(&doc(ol_html), &ol3.citation, &Context::default()).expect("ol3 resolves");
    let ol_cross = goodfetch_protocol::page::PassageRef {
        source_sha256: ol_pass.source_sha256,
        extraction: ol_pass.extraction.id,
        start: ol1.citation.start,
        end: ol3.citation.end,
        unit: RangeUnit::Utf8Bytes,
        page: None,
        excerpt: None,
    };
    assert_eq!(
        resolve_passage(&doc(ol_html), &ol_cross, &Context::default())
            .expect_err("ol crossing redacted page 2 must fail")
            .reason,
        PassageRejectionReason::UnavailableContent
    );
}

fn assert_adv_r4_04_table(md_only: &FormatsRequest, req: &FormatsRequest) {
    // adv_r4_04b: `<table>` with `<tr>` page 1, redacted page 2, page 3 (plus hoisted `<thead>`).
    let table_html = r#"<!doctype html><html><head><title>Table</title></head><body><article>
<p>Introductory paragraph ensuring readability retains the data table and every row.</p>
<table>
<tbody>
<tr data-goodfetch-page="1"><td>Alpha</td><td>Public row one details</td></tr>
<tr data-goodfetch-page="2" data-goodfetch-unavailable="Redacted"><td>Secret</td><td>Hidden row two</td></tr>
<tr data-goodfetch-page="3"><td>Gamma</td><td>Public row three details</td></tr>
</tbody>
<thead><tr><th>Name</th><th>Notes</th></tr></thead>
</table>
</article></body></html>"#;
    let tbl_res = formats(&doc(table_html), req, &Context::default());
    assert_eq!(
        tbl_res.markdown,
        formats(&doc(table_html), md_only, &Context::default()).markdown
    );
    let tbl_pass = tbl_res.passages.expect("table passages");
    let row1 = tbl_pass
        .passages
        .iter()
        .find(|p| p.excerpt.contains("Public row one"))
        .expect("table row 1");
    let row3 = tbl_pass
        .passages
        .iter()
        .find(|p| p.excerpt.contains("Public row three"))
        .expect("table row 3");
    assert_eq!(row1.page, Some(1));
    assert_eq!(row3.page, Some(3));
    assert_eq!(tbl_pass.unavailable_ranges.len(), 1);
    assert_eq!(tbl_pass.unavailable_ranges[0].start, row1.citation.end);
    assert_eq!(tbl_pass.unavailable_ranges[0].end, row1.citation.end);
    resolve_passage(&doc(table_html), &row1.citation, &Context::default()).expect("row1 resolves");
    resolve_passage(&doc(table_html), &row3.citation, &Context::default()).expect("row3 resolves");
    let tbl_cross = goodfetch_protocol::page::PassageRef {
        source_sha256: tbl_pass.source_sha256,
        extraction: tbl_pass.extraction.id,
        start: row1.citation.start,
        end: row3.citation.end,
        unit: RangeUnit::Utf8Bytes,
        page: None,
        excerpt: None,
    };
    assert_eq!(
        resolve_passage(&doc(table_html), &tbl_cross, &Context::default())
            .expect_err("table crossing redacted row 2 must fail")
            .reason,
        PassageRejectionReason::UnavailableContent
    );
}

fn assert_adv_r4_04_blockquote(md_only: &FormatsRequest, req: &FormatsRequest) {
    // adv_r4_04c: `<blockquote>` with redacted middle `<p>`.
    let quote_html = r#"<!doctype html><html><head><title>Quote</title></head><body><article>
<p>Introductory paragraph ensuring readability retains the multi-paragraph blockquote.</p>
<blockquote>
<p>First quoted paragraph with public prose preserved cleanly.</p>
<p data-goodfetch-unavailable="Redacted">Secret quoted paragraph that must never appear.</p>
<p>Third quoted paragraph with public prose preserved cleanly.</p>
</blockquote>
</article></body></html>"#;
    let q_res = formats(&doc(quote_html), req, &Context::default());
    assert_eq!(
        q_res.markdown,
        formats(&doc(quote_html), md_only, &Context::default()).markdown
    );
    let q_pass = q_res.passages.expect("quote passages");
    let q1 = q_pass
        .passages
        .iter()
        .find(|p| p.excerpt.contains("First quoted paragraph"))
        .expect("quote 1");
    let q3 = q_pass
        .passages
        .iter()
        .find(|p| p.excerpt.contains("Third quoted paragraph"))
        .expect("quote 3");
    assert!(
        q_pass.passages.iter().all(|p| p.excerpt.trim() != ">"),
        "bare quote separator leaked as passage: {:#?}",
        q_pass.passages
    );
    assert_eq!(q_pass.unavailable_ranges.len(), 1);
    assert_eq!(q_pass.unavailable_ranges[0].start, q1.citation.end);
    resolve_passage(&doc(quote_html), &q1.citation, &Context::default()).expect("q1 resolves");
    resolve_passage(&doc(quote_html), &q3.citation, &Context::default()).expect("q3 resolves");
    let q_cross = goodfetch_protocol::page::PassageRef {
        source_sha256: q_pass.source_sha256,
        extraction: q_pass.extraction.id,
        start: q1.citation.start,
        end: q3.citation.end,
        unit: RangeUnit::Utf8Bytes,
        page: None,
        excerpt: None,
    };
    assert_eq!(
        resolve_passage(&doc(quote_html), &q_cross, &Context::default())
            .expect_err("blockquote crossing redacted paragraph must fail")
            .reason,
        PassageRejectionReason::UnavailableContent
    );
}

fn assert_adv_r4_04_inline_span(md_only: &FormatsRequest, req: &FormatsRequest) {
    // adv_r4_04d: inline `<span data-goodfetch-unavailable="Redacted">` inside `<p>`.
    let inline_html = r#"<!doctype html><html><head><title>Inline</title></head><body><article>
<p>Opening public context paragraph with plenty of words for readability extraction.</p>
<p>Public prefix text <span data-goodfetch-unavailable="Redacted">SECRET INLINE</span> public suffix text.</p>
<p>Closing public context paragraph with plenty of words for readability extraction.</p>
</article></body></html>"#;
    let in_res = formats(&doc(inline_html), req, &Context::default());
    assert_eq!(
        in_res.markdown,
        formats(&doc(inline_html), md_only, &Context::default()).markdown
    );
    let in_md = in_res.markdown.as_deref().expect("inline md");
    assert!(!in_md.contains("SECRET INLINE"), "{in_md}");
    let line = "Public prefix text public suffix text.";
    let line_start = in_md.find(line).expect("merged inline line");
    let line_end = line_start + line.len();
    let in_pass = in_res.passages.expect("inline passages");
    assert_eq!(in_pass.unavailable_ranges.len(), 1);
    let u = &in_pass.unavailable_ranges[0];
    assert_eq!(u.start, u.end);
    let u_pos = usize::try_from(u.start).unwrap();
    assert!(
        u_pos > line_start && u_pos < line_end,
        "inline unavailable offset {u_pos} must sit inside [{line_start}, {line_end})"
    );
    assert!(in_md.is_char_boundary(u_pos));
    assert!(
        in_pass
            .passages
            .iter()
            .all(|p| !p.excerpt.contains("Public prefix text")),
        "tainted inline paragraph must be excluded from passages"
    );
    let in_cross = goodfetch_protocol::page::PassageRef {
        source_sha256: in_pass.source_sha256.clone(),
        extraction: in_pass.extraction.id.clone(),
        start: line_start as u64,
        end: line_end as u64,
        unit: RangeUnit::Utf8Bytes,
        page: None,
        excerpt: None,
    };
    assert_eq!(
        resolve_passage(&doc(inline_html), &in_cross, &Context::default())
            .expect_err("inline redacted span must reject full line")
            .reason,
        PassageRejectionReason::UnavailableContent
    );
    let in_prefix = goodfetch_protocol::page::PassageRef {
        source_sha256: in_pass.source_sha256,
        extraction: in_pass.extraction.id,
        start: line_start as u64,
        end: u.start,
        unit: RangeUnit::Utf8Bytes,
        page: None,
        excerpt: None,
    };
    resolve_passage(&doc(inline_html), &in_prefix, &Context::default())
        .expect("public prefix before inline redaction resolves");
}

fn assert_adv_r4_04_nested_ul(md_only: &FormatsRequest, req: &FormatsRequest) {
    // adv_r4_04e: nested `<ul>` with redacted inner `<li>`.
    let nested_ul_html = r#"<!doctype html><html><head><title>NestedList</title></head><body><article>
<p>Introductory paragraph ensuring readability retains the nested unordered list.</p>
<ul>
<li>Outer item public text
  <ul>
    <li>Inner first item public text with sufficient length.</li>
    <li data-goodfetch-unavailable="Redacted">Inner secret item that must not appear.</li>
    <li>Inner third item public text with sufficient length.</li>
  </ul>
</li>
</ul>
</article></body></html>"#;
    let nu_res = formats(&doc(nested_ul_html), req, &Context::default());
    assert_eq!(
        nu_res.markdown,
        formats(&doc(nested_ul_html), md_only, &Context::default()).markdown
    );
    let nu_pass = nu_res.passages.expect("nested ul passages");
    let inner1 = nu_pass
        .passages
        .iter()
        .find(|p| p.excerpt.contains("Inner first item"))
        .expect("nested inner 1");
    let inner3 = nu_pass
        .passages
        .iter()
        .find(|p| p.excerpt.contains("Inner third item"))
        .expect("nested inner 3");
    assert_eq!(nu_pass.unavailable_ranges.len(), 1);
    assert_eq!(nu_pass.unavailable_ranges[0].start, inner1.citation.end);
    resolve_passage(&doc(nested_ul_html), &inner1.citation, &Context::default())
        .expect("nested inner 1 resolves");
    resolve_passage(&doc(nested_ul_html), &inner3.citation, &Context::default())
        .expect("nested inner 3 resolves");
    let nu_cross = goodfetch_protocol::page::PassageRef {
        source_sha256: nu_pass.source_sha256,
        extraction: nu_pass.extraction.id,
        start: inner1.citation.start,
        end: inner3.citation.end,
        unit: RangeUnit::Utf8Bytes,
        page: None,
        excerpt: None,
    };
    assert_eq!(
        resolve_passage(&doc(nested_ul_html), &nu_cross, &Context::default())
            .expect_err("crossing redacted nested ul item must fail")
            .reason,
        PassageRejectionReason::UnavailableContent
    );
}

fn assert_adv_r4_04_containers_for_slice(content_slice: &str) {
    let md_only: FormatsRequest = serde_json::from_value(json!({
        "markdown": { "content": content_slice }
    }))
    .unwrap();
    let req: FormatsRequest = serde_json::from_value(json!({
        "markdown": { "content": content_slice },
        "passages": true
    }))
    .unwrap();
    assert_adv_r4_04_ol(&md_only, &req);
    assert_adv_r4_04_table(&md_only, &req);
    assert_adv_r4_04_blockquote(&md_only, &req);
    assert_adv_r4_04_inline_span(&md_only, &req);
    assert_adv_r4_04_nested_ul(&md_only, &req);
}

/// Regression (R4 B2 / `adv_r4_04a..e`): `<ol>`, `<table>` (including hoisted
/// `<thead>`), `<blockquote>`, inline `<p><span>`, and nested `<ul>` preserve
/// exact page attribution and zero-width unavailable boundaries in both `full`
/// and `main` extractions.
#[test]
fn container_and_inline_redactions_preserve_exact_boundaries_in_full_and_main() {
    assert_adv_r4_04_containers_for_slice("full");
    assert_adv_r4_04_containers_for_slice("main");
}

/// Regression (R4 N2 / `adv_r4_05a..f`): `CommonMark` §6.3 inline link
/// validation and paragraph-block scanning prevent collisions with malformed
/// destinations, trailing tokens, multi-line inline code spans, and multi-line
/// numeric link reference definitions.
#[test]
fn numbered_links_enforces_commonmark_6_3_and_multiline_code_and_labels() {
    // adv_r4_05a: unescaped space in image bare destination keeps `1` reserved.
    let out_a = number_markdown_links("See ![1](foo bar) and [New](https://new.test).");
    assert!(out_a.contains("![1](foo bar)"), "{out_a}");
    assert!(out_a.contains("[New][2]"), "{out_a}");
    assert!(out_a.contains("[2]: https://new.test\n"), "{out_a}");
    assert!(!out_a.contains("[1]: "), "{out_a}");

    // adv_r4_05b: trailing token after quoted title keeps `1` reserved.
    let out_b = number_markdown_links(
        "See ![1](https://img.test \"title\" extra) and [New](https://new.test).",
    );
    assert!(
        out_b.contains("![1](https://img.test \"title\" extra)"),
        "{out_b}"
    );
    assert!(out_b.contains("[New][2]"), "{out_b}");
    assert!(!out_b.contains("[1]: "), "{out_b}");

    // adv_r4_05c: unescaped space in link bare destination is not rewritten and reserves `1`.
    let out_c = number_markdown_links("See [1](foo bar) and [New](https://new.test).");
    assert!(out_c.contains("[1](foo bar)"), "{out_c}");
    assert!(out_c.contains("[New][2]"), "{out_c}");
    assert!(!out_c.contains("[1]: "), "{out_c}");

    // adv_r4_05d: multi-line inline code span does not swallow `[1]` on line 2,
    // and inline links inside multi-line code spans stay untouched.
    let out_d = number_markdown_links("Start `code\nend` [1] `more` and [New](https://new.test).");
    assert!(out_d.contains("[New][2]"), "{out_d}");
    assert!(!out_d.contains("[1]: "), "{out_d}");
    let out_d2 = number_markdown_links(
        "Start `code\n[Skip](https://skip.test)` and [Keep](https://keep.test).",
    );
    assert!(out_d2.contains("[Skip](https://skip.test)"), "{out_d2}");
    assert!(out_d2.contains("[Keep][1]"), "{out_d2}");

    // adv_r4_05e: multi-line CommonMark §4.7 numeric link label `[\n1]:` reserves `1`.
    let out_e = number_markdown_links("[\n1]: https://old.test\n\nSee [New](https://new.test).");
    assert!(out_e.contains("[New][2]"), "{out_e}");
    assert!(!out_e.contains("[1]: "), "{out_e}");

    // adv_r4_05f: trailing non-title token after `<...>` destination keeps `1` reserved.
    let out_f =
        number_markdown_links("See ![1](<https://img.test> extra) and [New](https://new.test).");
    assert!(out_f.contains("![1](<https://img.test> extra)"), "{out_f}");
    assert!(out_f.contains("[New][2]"), "{out_f}");
    assert!(!out_f.contains("[1]: "), "{out_f}");
}

/// Custom `Found::of_html` extractor returning the document's `<body>` HTML.
struct BodyHtmlExtractor;

impl Extractor for BodyHtmlExtractor {
    fn identity(&self) -> ExtractorIdentity {
        ExtractorIdentity::borrowed("body_html_plugin", "1", "none")
    }

    fn main_content(&self, document: ParsedHtml, _url: &str) -> Option<Found> {
        let html = document.body()?.inner_html().to_string();
        Some(Found::of_html(html))
    }
}

/// Custom `Found::of_html` extractor that strips all `data-goodfetch-unavailable`
/// markers after source-tree redaction, verifying fail-closed behavior.
struct SentinelStrippingExtractor;

impl Extractor for SentinelStrippingExtractor {
    fn identity(&self) -> ExtractorIdentity {
        ExtractorIdentity::borrowed("stripping_plugin", "1", "none")
    }

    fn main_content(&self, document: ParsedHtml, _url: &str) -> Option<Found> {
        let body = document.body()?;
        let mut stack: Vec<_> = body.children_it(true).collect();
        while let Some(node) = stack.pop() {
            if !node.is_element() {
                continue;
            }
            if node.attr("data-goodfetch-unavailable").is_some()
                || node.attr("data-page-unavailable").is_some()
            {
                node.remove_from_parent();
                continue;
            }
            stack.extend(node.children_it(true));
        }
        let html = body.inner_html().to_string();
        Some(Found::of_html(html))
    }
}

fn assert_detached_multipage_preserves_pages_and_unavailable(ctx: &Context<'_>, label: &str) {
    let md_only: FormatsRequest = serde_json::from_value(json!({ "markdown": true })).unwrap();
    let full_req: FormatsRequest = serde_json::from_value(json!({
        "markdown": true,
        "passages": true,
        "html": { "kind": "main" },
        "text": true
    }))
    .unwrap();

    let plain = formats(&doc(MULTIPAGE_FIXTURE), &md_only, ctx);
    let result = formats(&doc(MULTIPAGE_FIXTURE), &full_req, ctx);

    // Zero Markdown/HTML/text leakage from unavailable sentinel carrier.
    assert_eq!(
        result.markdown, plain.markdown,
        "{label}: canonical markdown must match plain markdown byte-for-byte"
    );
    let text_out = result.text.as_deref().unwrap_or("");
    assert!(
        !text_out.contains("Page 3 scan unreadable"),
        "{label}: text leaked sentinel: {text_out}"
    );
    let html_out = result.html.as_deref().unwrap_or("");
    assert!(
        !html_out.contains("data-goodfetch-unavailable-id"),
        "{label}: html.main leaked internal sentinel id: {html_out}"
    );

    let passages = result.passages.expect("passages requested");
    assert_eq!(
        passages.unavailable_ranges.len(),
        1,
        "{label}: expected 1 unavailable range, got {:?}",
        passages.unavailable_ranges
    );
    let unavail = &passages.unavailable_ranges[0];
    assert_eq!(unavail.start, unavail.end, "{label}: expected zero-width");
    assert_eq!(unavail.page, Some(3), "{label}: expected page 3");
    assert_eq!(unavail.reason, "Page 3 scan unreadable", "{label}");

    let cafe: Vec<_> = passages
        .passages
        .iter()
        .filter(|p| p.excerpt.starts_with("Café resonance"))
        .collect();
    assert_eq!(cafe.len(), 2, "{label}: {cafe:#?}");
    assert_eq!(cafe[0].page, Some(2), "{label}");
    assert_eq!(cafe[1].page, Some(7), "{label}");
    assert!(
        unavail.start >= cafe[0].citation.end && unavail.start <= cafe[1].citation.start,
        "{label}: unavailable boundary {:?} must sit between page 2 ({}..{}) and page 7 ({}..{})",
        unavail,
        cafe[0].citation.start,
        cafe[0].citation.end,
        cafe[1].citation.start,
        cafe[1].citation.end,
    );

    let p2 = resolve_passage(&doc(MULTIPAGE_FIXTURE), &cafe[0].citation, ctx)
        .expect("page 2 citation resolves");
    let p7 = resolve_passage(&doc(MULTIPAGE_FIXTURE), &cafe[1].citation, ctx)
        .expect("page 7 citation resolves");
    assert_eq!(p2.page, Some(2), "{label}");
    assert_eq!(p7.page, Some(7), "{label}");

    let mut crossing = cafe[0].citation.clone();
    crossing.end = cafe[1].citation.end;
    crossing.page = None;
    crossing.excerpt = None;
    let err = resolve_passage(&doc(MULTIPAGE_FIXTURE), &crossing, ctx)
        .expect_err("crossing redacted page 3 must fail");
    assert_eq!(
        err.reason,
        PassageRejectionReason::UnavailableContent,
        "{label}"
    );
}

/// Regression (R5 B1 / `adv_r5_01a/b`): `BuiltIn::Trafilatura` and custom
/// `Found::of_html` extractors preserve `page_spans` and exact zero-width
/// `unavailable_ranges` with zero Markdown/text/HTML sentinel leakage, and
/// arbitrary `Found::of_html` extractors that strip unavailable markers fail
/// closed rather than returning `Ok` across redacted content.
#[test]
fn trafilatura_and_found_of_html_preserve_markers_and_fail_closed_when_stripped() {
    // adv_r5_01a: BuiltIn::Trafilatura on MULTIPAGE_FIXTURE.
    let trafilatura_ctx = Context {
        extractor: Chosen {
            built_in: BuiltIn::Trafilatura,
            attempts: Attempts::Retry,
        }
        .extractor(),
        ..Context::default()
    };
    assert_detached_multipage_preserves_pages_and_unavailable(&trafilatura_ctx, "trafilatura");

    // adv_r5_01b (preserving Found::of_html): BodyHtmlExtractor on MULTIPAGE_FIXTURE.
    let body_ctx = Context {
        extractor: &BodyHtmlExtractor,
        ..Context::default()
    };
    assert_detached_multipage_preserves_pages_and_unavailable(&body_ctx, "body_html");

    // adv_r5_01b (inline redaction inside Found::of_html).
    let inline_html = r#"<!doctype html><html><body><article>
<p>Before <span data-goodfetch-unavailable="Redacted">SECRET</span> after in one sentence.</p>
</article></body></html>"#;
    let req: FormatsRequest =
        serde_json::from_value(json!({ "markdown": true, "passages": true })).unwrap();
    let inline_res = formats(&doc(inline_html), &req, &body_ctx);
    let inline_md = inline_res.markdown.as_deref().unwrap();
    assert!(!inline_md.contains("SECRET"), "{inline_md}");
    let inline_pass = inline_res.passages.expect("inline passages");
    assert_eq!(inline_pass.unavailable_ranges.len(), 1);
    let cross_inline = goodfetch_protocol::page::PassageRef {
        source_sha256: inline_pass.source_sha256,
        extraction: inline_pass.extraction.id,
        start: 0,
        end: inline_md.trim_end().len() as u64,
        unit: RangeUnit::Utf8Bytes,
        page: None,
        excerpt: None,
    };
    assert_eq!(
        resolve_passage(&doc(inline_html), &cross_inline, &body_ctx)
            .expect_err("inline redaction crossing under Found::of_html must fail")
            .reason,
        PassageRejectionReason::UnavailableContent
    );

    // adv_r5_01b (sentinel-stripping Found::of_html): fails closed cleanly.
    let strip_ctx = Context {
        extractor: &SentinelStrippingExtractor,
        ..Context::default()
    };
    let stripped_res = formats(&doc(MULTIPAGE_FIXTURE), &req, &strip_ctx);
    let stripped_md = stripped_res.markdown.as_deref().unwrap();
    let stripped_pass = stripped_res.passages.expect("stripped passages");
    assert!(
        stripped_pass.unavailable_ranges.iter().any(|u| {
            u.start == 0
                && u.end == stripped_md.len() as u64
                && u.page == Some(3)
                && u.reason == "Page 3 scan unreadable"
        }),
        "expected fail-closed full-span unavailable range, got {:?}",
        stripped_pass.unavailable_ranges
    );
    let stripped_cross = goodfetch_protocol::page::PassageRef {
        source_sha256: stripped_pass.source_sha256,
        extraction: stripped_pass.extraction.id,
        start: 0,
        end: stripped_md.trim_end().len() as u64,
        unit: RangeUnit::Utf8Bytes,
        page: None,
        excerpt: None,
    };
    assert_eq!(
        resolve_passage(&doc(MULTIPAGE_FIXTURE), &stripped_cross, &strip_ctx)
            .expect_err("stripped Found::of_html must fail closed with UnavailableContent")
            .reason,
        PassageRejectionReason::UnavailableContent
    );
}

/// Regression (R5 B2 / `adv_r5_02a/b`): math spans with inline redactions
/// (`render_span`) and adjacent combined math spans across a redacted element
/// (`render_combined_inline`) place zero-width unavailable boundaries inside
/// the math expression rather than after it.
#[test]
fn math_spans_place_inline_and_inter_span_unavailable_boundaries_inside_delimiters() {
    let md_only: FormatsRequest =
        serde_json::from_value(json!({ "markdown": { "content": "full" } })).unwrap();
    let req: FormatsRequest = serde_json::from_value(json!({
        "markdown": { "content": "full" },
        "passages": true
    }))
    .unwrap();

    // adv_r5_02a: redacted element inside single math span (`TextSplit`).
    let html_a = r#"<!doctype html><html><body><article>
<p>Opening context paragraph.</p>
<p><span class="math math-inline">x + <span data-goodfetch-unavailable="Redacted">SECRET</span> y</span></p>
<p>Closing context paragraph.</p>
</article></body></html>"#;
    let res_a = formats(&doc(html_a), &req, &Context::default());
    assert_eq!(
        res_a.markdown,
        formats(&doc(html_a), &md_only, &Context::default()).markdown
    );
    let md_a = res_a.markdown.as_deref().unwrap();
    let math_start_a = md_a.find("$x +  y$").expect("math span present");
    let math_end_a = math_start_a + "$x +  y$".len();
    let pass_a = res_a.passages.expect("passages");
    assert!(
        !pass_a.passages.iter().any(|p| p.excerpt.contains("$x +")),
        "tainted math span must not leak into passages: {:#?}",
        pass_a.passages
    );
    assert_eq!(pass_a.unavailable_ranges.len(), 1);
    let u_a = &pass_a.unavailable_ranges[0];
    assert!(
        u_a.start > math_start_a as u64 && u_a.start < math_end_a as u64,
        "unavailable boundary {u_a:?} must sit inside $x +  y$ ({math_start_a}..{math_end_a})"
    );
    let cite_a = goodfetch_protocol::page::PassageRef {
        source_sha256: pass_a.source_sha256,
        extraction: pass_a.extraction.id,
        start: math_start_a as u64,
        end: math_end_a as u64,
        unit: RangeUnit::Utf8Bytes,
        page: None,
        excerpt: None,
    };
    assert_eq!(
        resolve_passage(&doc(html_a), &cite_a, &Context::default())
            .expect_err("crossing redacted interior of math span must fail")
            .reason,
        PassageRejectionReason::UnavailableContent
    );

    // adv_r5_02b: redacted element between two adjacent math spans (`render_combined_inline`).
    let html_b = r#"<!doctype html><html><body><article>
<p>Opening context paragraph.</p>
<p><span class="math math-inline">a</span><span data-goodfetch-unavailable="Redacted">SECRET</span><span class="math math-inline">b</span></p>
<p>Closing context paragraph.</p>
</article></body></html>"#;
    let res_b = formats(&doc(html_b), &req, &Context::default());
    assert_eq!(
        res_b.markdown,
        formats(&doc(html_b), &md_only, &Context::default()).markdown
    );
    let md_b = res_b.markdown.as_deref().unwrap();
    let math_start_b = md_b.find("$ab$").expect("combined math span present");
    let math_end_b = math_start_b + "$ab$".len();
    let pass_b = res_b.passages.expect("passages");
    assert!(
        !pass_b.passages.iter().any(|p| p.excerpt.contains("$ab$")),
        "tainted combined math span must not leak into passages: {:#?}",
        pass_b.passages
    );
    assert_eq!(pass_b.unavailable_ranges.len(), 1);
    let u_b = &pass_b.unavailable_ranges[0];
    assert!(
        u_b.start > math_start_b as u64 && u_b.start < math_end_b as u64,
        "unavailable boundary {u_b:?} must sit between a and b inside $ab$ ({math_start_b}..{math_end_b})"
    );
    let cite_b = goodfetch_protocol::page::PassageRef {
        source_sha256: pass_b.source_sha256,
        extraction: pass_b.extraction.id,
        start: math_start_b as u64,
        end: math_end_b as u64,
        unit: RangeUnit::Utf8Bytes,
        page: None,
        excerpt: None,
    };
    assert_eq!(
        resolve_passage(&doc(html_b), &cite_b, &Context::default())
            .expect_err("crossing redacted boundary between combined math spans must fail")
            .reason,
        PassageRejectionReason::UnavailableContent
    );
}

/// Regression (R5 B2 / `adv_r5_05a`): hoisted `<thead>` and hoisted `<caption>`
/// unavailable boundaries are pinned at their rendered position without
/// duplication or displacement to the end of the table.
#[test]
fn hoisted_thead_and_caption_pin_unavailable_boundaries_at_rendered_position() {
    let req: FormatsRequest = serde_json::from_value(json!({
        "markdown": { "content": "full" },
        "passages": true
    }))
    .unwrap();

    // adv_r5_05a: <thead> after <tbody> containing a redacted header row.
    let thead_html = r#"<!doctype html><html><body><table>
<tbody>
  <tr data-goodfetch-page="1"><td>Row 1</td><td>A</td></tr>
  <tr data-goodfetch-page="2"><td>Row 2</td><td>B</td></tr>
</tbody>
<thead>
  <tr><th>Col 1</th><th>Col 2</th></tr>
  <tr data-goodfetch-unavailable="Redacted"><th>Hidden</th><th>X</th></tr>
</thead>
</table></body></html>"#;
    let res = formats(&doc(thead_html), &req, &Context::default());
    let md = res.markdown.as_deref().unwrap();
    let pass = res.passages.expect("passages");
    assert_eq!(
        pass.unavailable_ranges.len(),
        1,
        "hoisted thead boundary must not duplicate: {:?}",
        pass.unavailable_ranges
    );
    let col_pos = md.find("| Col 1 | Col 2 |").expect("header row");
    let row1_pos = md.find("| Row 1 | A |").expect("row 1");
    let row1_end = row1_pos + "| Row 1 | A |".len();
    let u_pos = usize::try_from(pass.unavailable_ranges[0].start).unwrap();
    assert!(
        u_pos > col_pos && u_pos <= row1_pos,
        "hoisted thead unavailable boundary ({u_pos}) must sit between header ({col_pos}) and Row 1 ({row1_pos}), md={md:?}"
    );
    let cross_header_to_row1 = goodfetch_protocol::page::PassageRef {
        source_sha256: pass.source_sha256.clone(),
        extraction: pass.extraction.id.clone(),
        start: col_pos as u64,
        end: row1_end as u64,
        unit: RangeUnit::Utf8Bytes,
        page: None,
        excerpt: None,
    };
    assert_eq!(
        resolve_passage(&doc(thead_html), &cross_header_to_row1, &Context::default())
            .expect_err("crossing redacted hoisted thead row must fail")
            .reason,
        PassageRejectionReason::UnavailableContent
    );
    let row1_cite = goodfetch_protocol::page::PassageRef {
        source_sha256: pass.source_sha256,
        extraction: pass.extraction.id,
        start: row1_pos as u64,
        end: row1_end as u64,
        unit: RangeUnit::Utf8Bytes,
        page: Some(1),
        excerpt: None,
    };
    let resolved_row1 =
        resolve_passage(&doc(thead_html), &row1_cite, &Context::default()).expect("row 1 resolves");
    assert_eq!(resolved_row1.page, Some(1));

    // Hoisted <caption> after <tbody> containing an inline redacted span.
    let caption_html = r#"<!doctype html><html><body><table>
<tbody>
  <tr><td>Row 1</td><td>A</td></tr>
</tbody>
<thead>
  <tr><th>Col 1</th><th>Col 2</th></tr>
</thead>
<caption>Table <span data-goodfetch-unavailable="Redacted">SECRET</span> Summary</caption>
</table></body></html>"#;
    let cap_res = formats(&doc(caption_html), &req, &Context::default());
    let cap_md = cap_res.markdown.as_deref().unwrap();
    let cap_pass = cap_res.passages.expect("caption passages");
    assert_eq!(cap_pass.unavailable_ranges.len(), 1);
    let cap_start = cap_md.find("Table").expect("caption start");
    let cap_end = cap_md.find("Summary").expect("caption end") + "Summary".len();
    let cap_u = usize::try_from(cap_pass.unavailable_ranges[0].start).unwrap();
    assert!(
        cap_u > cap_start && cap_u < cap_end,
        "hoisted caption unavailable boundary ({cap_u}) must sit inside caption ({cap_start}..{cap_end}), md={cap_md:?}"
    );
    let cross_cap = goodfetch_protocol::page::PassageRef {
        source_sha256: cap_pass.source_sha256,
        extraction: cap_pass.extraction.id,
        start: cap_start as u64,
        end: cap_end as u64,
        unit: RangeUnit::Utf8Bytes,
        page: None,
        excerpt: None,
    };
    assert_eq!(
        resolve_passage(&doc(caption_html), &cross_cap, &Context::default())
            .expect_err("crossing redacted hoisted caption must fail")
            .reason,
        PassageRejectionReason::UnavailableContent
    );
}

/// Regression (R5 N2 / `adv_r5_03`): unavailable element nested inside a
/// `data-goodfetch-page` ancestor inherits `current_page` when it has no page
/// attribute of its own.
#[test]
fn nested_unavailable_element_inherits_enclosing_page_number() {
    let html = r#"<!doctype html><html><body><article>
<section data-goodfetch-page="2">
  <p>Opening context paragraph on page two.</p>
  <p data-goodfetch-unavailable="Redacted">Secret paragraph on page two.</p>
  <p>Closing context paragraph on page two.</p>
</section>
</article></body></html>"#;
    let req: FormatsRequest =
        serde_json::from_value(json!({ "markdown": true, "passages": true })).unwrap();
    let res = formats(&doc(html), &req, &Context::default());
    let pass = res.passages.expect("passages");
    assert_eq!(pass.unavailable_ranges.len(), 1);
    assert_eq!(pass.unavailable_ranges[0].page, Some(2));
    assert_eq!(pass.unavailable_ranges[0].reason, "Redacted");
}

/// Regression (R5 N3 / `adv_r5_04`): prefix-emitting containers whose own
/// `page` is `None` inherit a uniform child `data-goodfetch-page` onto their
/// opening and closing Markdown syntax tokens while keeping mixed containers
/// unannotated.
#[test]
fn child_annotated_page_inherits_onto_container_markdown_syntax_tokens() {
    let html = r#"<!doctype html><html><body>
<h1><span data-goodfetch-page="1">Heading One</span></h1>
<ul><li><p data-goodfetch-page="1">Unordered item text</p></li></ul>
<ol><li><p data-goodfetch-page="1">Ordered item text</p></li></ol>
<table>
  <thead><tr><th data-goodfetch-page="1">Col A</th><th data-goodfetch-page="1">Col B</th></tr></thead>
  <tbody><tr><td data-goodfetch-page="1">Val 1</td><td data-goodfetch-page="1">Val 2</td></tr></tbody>
</table>
<p><strong><span data-goodfetch-page="1">Strong text</span></strong></p>
<p><em><span data-goodfetch-page="1">Italic text</span></em></p>
<p><code><span data-goodfetch-page="1">code_ident</span></code></p>
<p><a href="https://example.test"><span data-goodfetch-page="1">Anchor label</span></a></p>
<h2><span data-goodfetch-page="1">Mixed</span> <span data-goodfetch-page="2">Pages</span></h2>
<h3><span data-goodfetch-page="1">Partial</span> plain</h3>
</body></html>"#;
    let req: FormatsRequest = serde_json::from_value(json!({
        "markdown": { "content": "full" },
        "passages": true
    }))
    .unwrap();
    let res = formats(&doc(html), &req, &Context::default());
    let pass = res.passages.expect("passages");

    let ul_p = pass
        .passages
        .iter()
        .find(|p| p.excerpt.contains("Unordered item text"))
        .expect("ul passage");
    assert_eq!(ul_p.page, Some(1), "ul: {ul_p:#?}");
    assert_eq!(
        resolve_passage(&doc(html), &ul_p.citation, &Context::default())
            .expect("ul resolves")
            .page,
        Some(1)
    );

    let ol_p = pass
        .passages
        .iter()
        .find(|p| p.excerpt.contains("Ordered item text"))
        .expect("ol passage");
    assert_eq!(ol_p.page, Some(1), "ol: {ol_p:#?}");

    let table_p = pass
        .passages
        .iter()
        .find(|p| p.excerpt.contains("Col A"))
        .expect("table passage");
    assert_eq!(table_p.page, Some(1), "table: {table_p:#?}");

    let strong_p = pass
        .passages
        .iter()
        .find(|p| p.excerpt == "**Strong text**")
        .expect("strong passage");
    assert_eq!(strong_p.page, Some(1), "strong: {strong_p:#?}");

    let em_p = pass
        .passages
        .iter()
        .find(|p| p.excerpt == "*Italic text*")
        .expect("em passage");
    assert_eq!(em_p.page, Some(1), "em: {em_p:#?}");

    let code_p = pass
        .passages
        .iter()
        .find(|p| p.excerpt == "`code_ident`")
        .expect("code passage");
    assert_eq!(code_p.page, Some(1), "code: {code_p:#?}");

    let anchor_p = pass
        .passages
        .iter()
        .find(|p| p.excerpt == "[Anchor label](https://example.test)")
        .expect("anchor passage");
    assert_eq!(anchor_p.page, Some(1), "anchor: {anchor_p:#?}");

    // Verify heading `# Heading One` also gets page 1 on resolution.
    let md = res.markdown.as_deref().unwrap();
    let h1_start = md.find("# Heading One").expect("h1");
    let h1_end = h1_start + "# Heading One".len();
    let h1_cite = goodfetch_protocol::page::PassageRef {
        source_sha256: pass.source_sha256.clone(),
        extraction: pass.extraction.id.clone(),
        start: h1_start as u64,
        end: h1_end as u64,
        unit: RangeUnit::Utf8Bytes,
        page: Some(1),
        excerpt: None,
    };
    assert_eq!(
        resolve_passage(&doc(html), &h1_cite, &Context::default())
            .expect("h1 resolves with page 1")
            .page,
        Some(1)
    );

    // Mixed and partial headings must NOT inherit a false uniform page.
    let h2_p = pass
        .passages
        .iter()
        .find(|p| p.excerpt == "## Mixed Pages")
        .expect("mixed h2");
    assert_eq!(h2_p.page, None, "mixed heading must stay page=None");
    let h3_p = pass
        .passages
        .iter()
        .find(|p| p.excerpt == "### Partial plain")
        .expect("partial h3");
    assert_eq!(h3_p.page, None, "partial heading must stay page=None");
}

/// Regression (R5 N1 / `adv_r5_06a/b/c/f/h/i`): `CommonMark` §2.4 ASCII
/// punctuation backslash escapes, §6.3 multi-line link titles (rejecting blank
/// lines), and fenced code blocks nested inside blockquotes and 4-space
/// ordered lists.
#[test]
fn numbered_links_enforces_ascii_punct_escapes_multiline_titles_and_container_fences() {
    // adv_r5_06a: `\ ` does NOT escape space in image bare destination -> reserves `1`.
    let out_a = number_markdown_links("See ![1](foo\\ bar) and [New](https://new.test).");
    assert!(out_a.contains("![1](foo\\ bar)"), "{out_a}");
    assert!(out_a.contains("[New][2]"), "{out_a}");
    assert!(!out_a.contains("[1]: "), "{out_a}");

    // adv_r5_06b: `\ ` does NOT escape space in link bare destination -> not rewritten, reserves `1`.
    let out_b = number_markdown_links("See [1](foo\\ bar) and [New](https://new.test).");
    assert!(out_b.contains("[1](foo\\ bar)"), "{out_b}");
    assert!(out_b.contains("[New][2]"), "{out_b}");
    assert!(!out_b.contains("[1]: "), "{out_b}");

    // adv_r5_06c: `\` before ASCII control char does NOT escape it -> reserves `1`.
    let out_c = number_markdown_links("See ![1](foo\\\x01bar) and [New](https://new.test).");
    assert!(out_c.contains("[New][2]"), "{out_c}");
    assert!(!out_c.contains("[1]: "), "{out_c}");

    // adv_r5_06f: multi-line link title rendered by Goodfetch is numbered cleanly;
    // blank line inside title is rejected and reserves `1`.
    let title_html = r#"<!doctype html><html><body><article>
<p><a href="https://a.test" title="Line 1&#10;Line 2">Link</a></p>
</article></body></html>"#;
    let numbered_req: FormatsRequest = serde_json::from_value(json!({
        "markdown": { "content": "full", "numbered_links": true }
    }))
    .unwrap();
    let title_md = formats(&doc(title_html), &numbered_req, &Context::default())
        .markdown
        .unwrap();
    assert!(title_md.contains("[Link][1]"), "{title_md}");
    assert!(
        title_md.contains("[1]: https://a.test \"Line 1\nLine 2\"\n"),
        "{title_md}"
    );
    let blank_title_out = number_markdown_links(
        "See [1](https://a.test \"Line 1\n\nLine 2\") and [New](https://new.test).",
    );
    assert!(blank_title_out.contains("[New][2]"), "{blank_title_out}");
    assert!(!blank_title_out.contains("[1]: "), "{blank_title_out}");

    // adv_r5_06h: fenced code block inside blockquote stays verbatim across blank `> ` line.
    let bq_html = r#"<!doctype html><html><body>
<blockquote><pre><code>let a = 1;

let b = "[Fake](https://fake.test)";</code></pre></blockquote>
<p><a href="https://real.test">Real</a></p>
</body></html>"#;
    let bq_md = formats(&doc(bq_html), &numbered_req, &Context::default())
        .markdown
        .unwrap();
    assert!(
        bq_md.contains("> let b = \"[Fake](https://fake.test)\";"),
        "blockquote fenced code was corrupted: {bq_md}"
    );
    assert!(bq_md.contains("[Real][1]"), "{bq_md}");
    assert!(!bq_md.contains("https://fake.test\n"), "{bq_md}");

    // adv_r5_06i: fenced code block inside 4-space-indented `<ol start="10">` stays verbatim across blank line.
    let ol_html = r#"<!doctype html><html><body>
<ol start="10"><li>Item ten<pre><code>let a = 1;

let b = "[Fake](https://fake.test)";</code></pre></li></ol>
<p><a href="https://real.test">Real</a></p>
</body></html>"#;
    let ol_md = formats(&doc(ol_html), &numbered_req, &Context::default())
        .markdown
        .unwrap();
    assert!(
        ol_md.contains("    let b = \"[Fake](https://fake.test)\";"),
        "ordered-list fenced code was corrupted: {ol_md}"
    );
    assert!(ol_md.contains("[Real][1]"), "{ol_md}");
    assert!(!ol_md.contains("https://fake.test\n"), "{ol_md}");
}

/// Custom `Found::of_html` extractor that moves injected unavailable sentinels
/// to the end of `<body>`, testing fail-closed ordering detection (`adv_r6_04`).
struct SentinelReorderingExtractor;

impl Extractor for SentinelReorderingExtractor {
    fn identity(&self) -> ExtractorIdentity {
        ExtractorIdentity::borrowed("reordering_plugin", "1", "none")
    }

    fn main_content(&self, document: ParsedHtml, _url: &str) -> Option<Found> {
        let body = document.body()?;
        let mut moved = Vec::new();
        let mut stack: Vec<_> = body.children_it(true).collect();
        while let Some(node) = stack.pop() {
            if !node.is_element() {
                continue;
            }
            if node.attr("data-goodfetch-unavailable-id").is_some() {
                moved.push(node);
                continue;
            }
            stack.extend(node.children_it(true));
        }
        for node in moved {
            body.append_child(&node);
        }
        let html = body.inner_html().to_string();
        Some(Found::of_html(html))
    }
}

/// Custom wrapper `Extractor` using default `preserves_node_ids() -> false`
/// while delegating to `DomSmoothie` (`article.preserves_node_ids == true`),
/// reproducing `adv_r6_09`.
struct WrappingDomSmoothieExtractor;

impl Extractor for WrappingDomSmoothieExtractor {
    fn identity(&self) -> ExtractorIdentity {
        ExtractorIdentity::borrowed("wrapping_dom_smoothie", "1", "none")
    }

    fn main_content(&self, document: ParsedHtml, url: &str) -> Option<Found> {
        Chosen {
            built_in: BuiltIn::DomSmoothie,
            attempts: Attempts::Retry,
        }
        .extractor()
        .main_content(document, url)
    }
}

/// Regression (R6 B1a / `adv_r6_01`): boilerplate-dropped unavailable markers
/// (e.g. `<aside>` before `<main>`, `<footer>` after `<main>`, or `<aside>`
/// inside `<main>`) under `BuiltIn::Trafilatura` preserve valid `<main>`
/// passages and localize zero-width boundaries at the exact position without
/// wiping the article.
#[test]
fn trafilatura_preserves_main_passages_when_boilerplate_contains_unavailable() {
    let traf_ctx = Context {
        extractor: Chosen {
            built_in: BuiltIn::Trafilatura,
            attempts: Attempts::Retry,
        }
        .extractor(),
        ..Context::default()
    };
    let req: FormatsRequest = serde_json::from_value(json!({
        "markdown": true,
        "passages": true,
        "html": { "kind": "main" },
        "text": true
    }))
    .unwrap();
    let md_only: FormatsRequest = serde_json::from_value(json!({ "markdown": true })).unwrap();

    // adv_r6_01: <aside> before <main> contains redacted ad.
    let html_before = r#"<!doctype html><html><body>
<aside><p data-goodfetch-unavailable="Paywall ad">Secret ad text</p></aside>
<main><article>
  <p data-goodfetch-page="1">First main paragraph with enough substance to survive extraction cleanly.</p>
  <p data-goodfetch-page="2">Second main paragraph with enough substance to survive extraction cleanly.</p>
</article></main>
</body></html>"#;
    let plain_before = formats(&doc(html_before), &md_only, &traf_ctx);
    let res_before = formats(&doc(html_before), &req, &traf_ctx);
    assert_eq!(res_before.markdown, plain_before.markdown);
    assert!(
        !res_before
            .html
            .as_deref()
            .unwrap_or("")
            .contains("data-goodfetch-unavailable-id")
    );
    let pass_before = res_before.passages.expect("passages");
    assert_eq!(
        pass_before.passages.len(),
        2,
        "valid main passages must not be wiped: {:#?}",
        pass_before.passages
    );
    assert_eq!(pass_before.passages[0].page, Some(1));
    assert_eq!(pass_before.passages[1].page, Some(2));
    assert_eq!(pass_before.unavailable_ranges.len(), 1);
    assert_eq!(pass_before.unavailable_ranges[0].start, 0);
    assert_eq!(pass_before.unavailable_ranges[0].end, 0);
    assert_eq!(
        resolve_passage(
            &doc(html_before),
            &pass_before.passages[0].citation,
            &traf_ctx
        )
        .expect("page 1 resolves")
        .page,
        Some(1)
    );
    assert_eq!(
        resolve_passage(
            &doc(html_before),
            &pass_before.passages[1].citation,
            &traf_ctx
        )
        .expect("page 2 resolves")
        .page,
        Some(2)
    );
}

/// Regression (R6 B1a): boilerplate `<footer>` after `<main>` containing an
/// unavailable marker under `BuiltIn::Trafilatura` places a zero-width
/// boundary at the end of `<main>` and preserves all valid passages.
#[test]
fn trafilatura_preserves_main_passages_when_footer_contains_unavailable() {
    let traf_ctx = Context {
        extractor: Chosen {
            built_in: BuiltIn::Trafilatura,
            attempts: Attempts::Retry,
        }
        .extractor(),
        ..Context::default()
    };
    let req: FormatsRequest =
        serde_json::from_value(json!({ "markdown": true, "passages": true })).unwrap();

    let html_after = r#"<!doctype html><html><body>
<main><article>
  <p data-goodfetch-page="1">First main paragraph with enough substance to survive extraction cleanly.</p>
  <p data-goodfetch-page="2">Second main paragraph with enough substance to survive extraction cleanly.</p>
</article></main>
<footer><p data-goodfetch-unavailable="Footer paywall">Secret footer</p></footer>
</body></html>"#;
    let res_after = formats(&doc(html_after), &req, &traf_ctx);
    let md_after = res_after.markdown.as_deref().unwrap();
    let pass_after = res_after.passages.expect("passages after");
    assert_eq!(pass_after.passages.len(), 2);
    assert_eq!(pass_after.unavailable_ranges.len(), 1);
    assert_eq!(
        pass_after.unavailable_ranges[0].start,
        pass_after.unavailable_ranges[0].end
    );
    assert_eq!(
        pass_after.unavailable_ranges[0].start,
        md_after.trim_end().len() as u64
    );
    assert_eq!(
        resolve_passage(
            &doc(html_after),
            &pass_after.passages[0].citation,
            &traf_ctx
        )
        .expect("page 1 resolves after")
        .page,
        Some(1)
    );
    assert_eq!(
        resolve_passage(
            &doc(html_after),
            &pass_after.passages[1].citation,
            &traf_ctx
        )
        .expect("page 2 resolves after")
        .page,
        Some(2)
    );
}

/// Regression (R6 B1a): boilerplate `<aside>` inside `<main>` containing an
/// unavailable marker under `BuiltIn::Trafilatura` localizes its zero-width
/// boundary between the surrounding passages rather than wiping the article.
#[test]
fn trafilatura_localizes_in_article_boilerplate_unavailable_boundary() {
    let traf_ctx = Context {
        extractor: Chosen {
            built_in: BuiltIn::Trafilatura,
            attempts: Attempts::Retry,
        }
        .extractor(),
        ..Context::default()
    };
    let req: FormatsRequest =
        serde_json::from_value(json!({ "markdown": true, "passages": true })).unwrap();

    let html_mid = r#"<!doctype html><html><body>
<main><article>
  <p data-goodfetch-page="1">First main paragraph with enough substance to survive extraction cleanly.</p>
  <aside><p data-goodfetch-unavailable="Mid paywall">Secret mid</p></aside>
  <p data-goodfetch-page="2">Second main paragraph with enough substance to survive extraction cleanly.</p>
</article></main>
</body></html>"#;
    let res_mid = formats(&doc(html_mid), &req, &traf_ctx);
    let pass_mid = res_mid.passages.expect("passages mid");
    assert_eq!(pass_mid.passages.len(), 2);
    assert_eq!(pass_mid.unavailable_ranges.len(), 1);
    let u_mid = &pass_mid.unavailable_ranges[0];
    assert_eq!(u_mid.start, u_mid.end);
    assert!(
        u_mid.start >= pass_mid.passages[0].citation.end
            && u_mid.start <= pass_mid.passages[1].citation.start,
        "mid boilerplate boundary {u_mid:?} must sit between p1 and p2"
    );
    let mut cross_mid = pass_mid.passages[0].citation.clone();
    cross_mid.end = pass_mid.passages[1].citation.end;
    cross_mid.page = None;
    cross_mid.excerpt = None;
    assert_eq!(
        resolve_passage(&doc(html_mid), &cross_mid, &traf_ctx)
            .expect_err("crossing mid boilerplate redaction must fail")
            .reason,
        PassageRejectionReason::UnavailableContent
    );
}

/// Regression (R6 B1b / `adv_r6_02`): `rs-trafilatura` wraps block-level
/// marker elements (`<figure data-goodfetch-page>`, layout `<table>`) in
/// `<div>` rather than `<span>`, preserving paragraph separation on both
/// `{ markdown: true }` and `{ markdown: true, passages: true }`.
#[test]
fn trafilatura_wraps_block_marker_containers_without_merging_paragraphs() {
    let traf_ctx = Context {
        extractor: Chosen {
            built_in: BuiltIn::Trafilatura,
            attempts: Attempts::Retry,
        }
        .extractor(),
        ..Context::default()
    };
    let md_only: FormatsRequest = serde_json::from_value(json!({ "markdown": true })).unwrap();
    let req: FormatsRequest =
        serde_json::from_value(json!({ "markdown": true, "passages": true })).unwrap();

    // adv_r6_02: <figure data-goodfetch-page> containers.
    let figure_html = r#"<!doctype html><html><body><main><article>
<figure data-goodfetch-page="1"><p>Page one figure paragraph must stay completely intact.</p></figure>
<figure data-goodfetch-page="2"><p>Page two figure paragraph must stay completely intact.</p></figure>
</article></main></body></html>"#;
    let plain_fig = formats(&doc(figure_html), &md_only, &traf_ctx);
    let res_fig = formats(&doc(figure_html), &req, &traf_ctx);
    assert_eq!(res_fig.markdown, plain_fig.markdown);
    let fig_md = res_fig.markdown.as_deref().unwrap();
    assert!(
        fig_md.contains("intact.\n\nPage two"),
        "figures must stay separated paragraphs, got: {fig_md:?}"
    );
    let fig_pass = res_fig.passages.expect("figure passages");
    assert_eq!(fig_pass.passages.len(), 2, "{:#?}", fig_pass.passages);
    assert_eq!(fig_pass.passages[0].page, Some(1));
    assert_eq!(fig_pass.passages[1].page, Some(2));

    // Layout <table> carrying data-goodfetch-page.
    let table_html = r#"<!doctype html><html><body><main><article>
<table role="presentation" data-goodfetch-page="1"><tr><td><p>Layout page one paragraph stays separate.</p></td></tr></table>
<table role="presentation" data-goodfetch-page="2"><tr><td><p>Layout page two paragraph stays separate.</p></td></tr></table>
</article></main></body></html>"#;
    let plain_tbl = formats(&doc(table_html), &md_only, &traf_ctx);
    let res_tbl = formats(&doc(table_html), &req, &traf_ctx);
    assert_eq!(res_tbl.markdown, plain_tbl.markdown);
    let tbl_md = res_tbl.markdown.as_deref().unwrap();
    assert!(
        tbl_md.contains("separate.\n\nLayout page two"),
        "layout tables must stay separated paragraphs, got: {tbl_md:?}"
    );
    let tbl_pass = res_tbl.passages.expect("table passages");
    assert_eq!(tbl_pass.passages.len(), 2, "{:#?}", tbl_pass.passages);
    assert_eq!(tbl_pass.passages[0].page, Some(1));
    assert_eq!(tbl_pass.passages[1].page, Some(2));
}

/// Regression (R6 N3 / `adv_r6_04`): a custom `Found::of_html` extractor that
/// moves/reorders an injected unavailable sentinel across page boundaries
/// fails closed on `resolve_passage`.
#[test]
fn reordered_or_duplicated_detached_sentinels_fail_closed() {
    let reorder_ctx = Context {
        extractor: &SentinelReorderingExtractor,
        ..Context::default()
    };
    let req: FormatsRequest =
        serde_json::from_value(json!({ "markdown": true, "passages": true })).unwrap();
    let res = formats(&doc(MULTIPAGE_FIXTURE), &req, &reorder_ctx);
    let md = res.markdown.as_deref().unwrap();
    let pass = res.passages.expect("passages");
    assert!(
        pass.unavailable_ranges.iter().any(|u| {
            u.start == 0
                && u.end == md.len() as u64
                && u.page == Some(3)
                && u.reason == "Page 3 scan unreadable"
        }),
        "reordered sentinel must fail closed across entire markdown, got {:?}",
        pass.unavailable_ranges
    );
    let p2_start = md.find("Café resonance").expect("page 2 start");
    let p7_end = md.rfind("verification text.").expect("page 7 end") + "verification text.".len();
    let crossing = goodfetch_protocol::page::PassageRef {
        source_sha256: pass.source_sha256,
        extraction: pass.extraction.id,
        start: p2_start as u64,
        end: p7_end as u64,
        unit: RangeUnit::Utf8Bytes,
        page: None,
        excerpt: None,
    };
    assert_eq!(
        resolve_passage(&doc(MULTIPAGE_FIXTURE), &crossing, &reorder_ctx)
            .expect_err("reordered sentinel crossing must fail closed")
            .reason,
        PassageRejectionReason::UnavailableContent
    );
}

/// Regression (R6 B2 / `adv_r6_05a`): unannotated math spans (`page: None`)
/// with a leading redacted child preserve the opening `$`/`$$` delimiter's
/// `ord` so the unavailable boundary lands inside the delimiters and
/// `resolve_passage` rejects crossing citations.
#[test]
fn math_spans_with_leading_redaction_and_no_page_reject_crossing_resolution() {
    let req: FormatsRequest = serde_json::from_value(json!({
        "markdown": { "content": "full" },
        "passages": true
    }))
    .unwrap();

    // adv_r6_05a: inline math span with leading redacted child.
    let inline_html = r#"<!doctype html><html><body><p><span class="math math-inline"><span data-goodfetch-unavailable="Redacted">SECRET</span>x</span></p></body></html>"#;
    let res_in = formats(&doc(inline_html), &req, &Context::default());
    let md_in = res_in.markdown.as_deref().unwrap();
    assert_eq!(md_in, "$x$\n");
    let pass_in = res_in.passages.expect("inline math passages");
    assert!(
        pass_in.passages.is_empty(),
        "tainted $x$ must not leak into passages: {:#?}",
        pass_in.passages
    );
    assert_eq!(pass_in.unavailable_ranges.len(), 1);
    assert_eq!(pass_in.unavailable_ranges[0].start, 1);
    assert_eq!(pass_in.unavailable_ranges[0].end, 1);
    let cite_in = goodfetch_protocol::page::PassageRef {
        source_sha256: pass_in.source_sha256,
        extraction: pass_in.extraction.id,
        start: 0,
        end: 3,
        unit: RangeUnit::Utf8Bytes,
        page: None,
        excerpt: None,
    };
    assert_eq!(
        resolve_passage(&doc(inline_html), &cite_in, &Context::default())
            .expect_err("crossing leading redaction inside $x$ must fail")
            .reason,
        PassageRejectionReason::UnavailableContent
    );

    // Display math span with leading redacted child.
    let display_html = r#"<!doctype html><html><body><p><span class="math math-display"><span data-goodfetch-unavailable="Redacted">SECRET</span>x</span></p></body></html>"#;
    let res_disp = formats(&doc(display_html), &req, &Context::default());
    let md_disp = res_disp.markdown.as_deref().unwrap();
    assert_eq!(md_disp, "$$x$$\n");
    let pass_disp = res_disp.passages.expect("display math passages");
    assert!(
        pass_disp.passages.is_empty(),
        "tainted $$x$$ must not leak into passages: {:#?}",
        pass_disp.passages
    );
    assert_eq!(pass_disp.unavailable_ranges.len(), 1);
    assert_eq!(pass_disp.unavailable_ranges[0].start, 2);
    assert_eq!(pass_disp.unavailable_ranges[0].end, 2);
    let cite_disp = goodfetch_protocol::page::PassageRef {
        source_sha256: pass_disp.source_sha256,
        extraction: pass_disp.extraction.id,
        start: 0,
        end: 5,
        unit: RangeUnit::Utf8Bytes,
        page: None,
        excerpt: None,
    };
    assert_eq!(
        resolve_passage(&doc(display_html), &cite_disp, &Context::default())
            .expect_err("crossing leading redaction inside $$x$$ must fail")
            .reason,
        PassageRejectionReason::UnavailableContent
    );
}

/// Regression (R6 N1 / `adv_r6_07a/b/c/d`): nested container fences
/// (`<ul><li><blockquote><pre><code>`, 4-space `<ol start="10"><li>Intro<blockquote><pre><code>`,
/// nested `<ul><li><ul><li><pre><code>`) stay verbatim, and multi-line link
/// titles inside blockquotes strip the blockquote `> ` prefix from reference
/// definitions.
#[test]
fn numbered_links_handles_nested_container_fences_and_blockquote_multiline_titles() {
    let numbered_req: FormatsRequest = serde_json::from_value(json!({
        "markdown": { "content": "full", "numbered_links": true }
    }))
    .unwrap();

    // adv_r6_07a: <ul><li><blockquote><pre><code> (`- > ``` `).
    let html_a = r#"<!doctype html><html><body>
<ul><li><blockquote><pre><code>let a = 1;

let b = "[Fake](https://fake.test)";</code></pre></blockquote></li></ul>
<p><a href="https://real.test">Real</a></p>
</body></html>"#;
    let md_a = formats(&doc(html_a), &numbered_req, &Context::default())
        .markdown
        .unwrap();
    assert!(
        md_a.contains("let b = \"[Fake](https://fake.test)\";"),
        "07a fence corrupted: {md_a}"
    );
    assert!(md_a.contains("[Real][1]"), "{md_a}");
    assert!(!md_a.contains("https://fake.test\n"), "{md_a}");

    // adv_r6_07b: <ol start="10"><li>Intro<blockquote><pre><code> (`    > ``` `).
    let html_b = r#"<!doctype html><html><body>
<ol start="10"><li>Intro<blockquote><pre><code>let a = 1;

let b = "[Fake](https://fake.test)";</code></pre></blockquote></li></ol>
<p><a href="https://real.test">Real</a></p>
</body></html>"#;
    let md_b = formats(&doc(html_b), &numbered_req, &Context::default())
        .markdown
        .unwrap();
    assert!(
        md_b.contains("let b = \"[Fake](https://fake.test)\";"),
        "07b fence corrupted: {md_b}"
    );
    assert!(md_b.contains("[Real][1]"), "{md_b}");
    assert!(!md_b.contains("https://fake.test\n"), "{md_b}");

    // adv_r6_07c: <ul><li><ul><li><pre><code> (`- - ``` `).
    let html_c = r#"<!doctype html><html><body>
<ul><li><ul><li><pre><code>let a = 1;

let b = "[Fake](https://fake.test)";</code></pre></li></ul></li></ul>
<p><a href="https://real.test">Real</a></p>
</body></html>"#;
    let md_c = formats(&doc(html_c), &numbered_req, &Context::default())
        .markdown
        .unwrap();
    assert!(
        md_c.contains("let b = \"[Fake](https://fake.test)\";"),
        "07c fence corrupted: {md_c}"
    );
    assert!(md_c.contains("[Real][1]"), "{md_c}");
    assert!(!md_c.contains("https://fake.test\n"), "{md_c}");

    // adv_r6_07d: multi-line link title inside <blockquote> strips `> ` in reference definition.
    let html_d = r#"<!doctype html><html><body>
<blockquote><p><a href="https://a.test" title="Line 1&#10;Line 2">Link</a></p></blockquote>
</body></html>"#;
    let md_d = formats(&doc(html_d), &numbered_req, &Context::default())
        .markdown
        .unwrap();
    assert!(md_d.contains("> [Link][1]"), "{md_d}");
    assert!(
        md_d.contains("[1]: https://a.test \"Line 1\nLine 2\"\n"),
        "07d leaked blockquote prefix into ref definition: {md_d:?}"
    );
    assert!(
        !md_d.contains("[1]: https://a.test \"Line 1\n> Line 2\""),
        "{md_d:?}"
    );
}

/// Regression (R6 N2 / `adv_r6_09`): stripping injected sentinels from a
/// node-ID-preserving `Article` returned by a wrapping `Extractor` re-merges
/// split text nodes so `{ markdown: true }` and `{ markdown: true, passages: true }`
/// stay byte-identical (`**abc**`, not `**ab****c**`) while keeping the exact
/// unavailable boundary.
#[test]
fn wrapping_extractor_remerges_text_nodes_after_stripping_injected_sentinels() {
    let wrap_ctx = Context {
        extractor: &WrappingDomSmoothieExtractor,
        ..Context::default()
    };
    let html = r#"<!doctype html><html><body><article>
<p><strong>a<span data-goodfetch-unavailable="Redacted">SECRET</span>b</strong><b>c</b></p>
</article></body></html>"#;
    let md_only: FormatsRequest = serde_json::from_value(json!({ "markdown": true })).unwrap();
    let req: FormatsRequest =
        serde_json::from_value(json!({ "markdown": true, "passages": true })).unwrap();

    let plain = formats(&doc(html), &md_only, &wrap_ctx);
    let res = formats(&doc(html), &req, &wrap_ctx);
    assert_eq!(plain.markdown.as_deref(), Some("**abc**\n"));
    assert_eq!(
        res.markdown, plain.markdown,
        "canonical markdown must match plain markdown byte-for-byte"
    );
    let pass = res.passages.expect("passages");
    assert_eq!(pass.unavailable_ranges.len(), 1);
    assert_eq!(pass.unavailable_ranges[0].start, 3);
    assert_eq!(pass.unavailable_ranges[0].end, 3);
    let cross = goodfetch_protocol::page::PassageRef {
        source_sha256: pass.source_sha256,
        extraction: pass.extraction.id,
        start: 0,
        end: 7,
        unit: RangeUnit::Utf8Bytes,
        page: None,
        excerpt: None,
    };
    assert_eq!(
        resolve_passage(&doc(html), &cross, &wrap_ctx)
            .expect_err("crossing redacted interior of **abc** must fail")
            .reason,
        PassageRejectionReason::UnavailableContent
    );
}

/// Regression (R7 B1 / `adv_r7_01a/c/d`): `rs-trafilatura`'s `is_layout_table`
/// excludes injected unavailable sentinel `<tr>`/`<td>`/`<th>` elements from
/// row and cell counts so `{ markdown: true }` and
/// `{ markdown: true, passages: true }` stay byte-identical with exact
/// zero-width unavailable boundaries.
#[test]
fn trafilatura_layout_table_excludes_unavailable_sentinels_from_row_and_cell_counts() {
    let traf_ctx = Context {
        extractor: Chosen {
            built_in: BuiltIn::Trafilatura,
            attempts: Attempts::Retry,
        }
        .extractor(),
        ..Context::default()
    };
    let md_only: FormatsRequest = serde_json::from_value(json!({ "markdown": true })).unwrap();
    let req: FormatsRequest =
        serde_json::from_value(json!({ "markdown": true, "passages": true })).unwrap();

    // adv_r7_01a: 1 redacted <tr> + 1 surviving <tr> with 2 <td> cells.
    let html_a = r#"<!doctype html><html><body><article>
<p>Intro paragraph with enough words for trafilatura main content extraction to succeed cleanly.</p>
<table>
  <tr data-goodfetch-unavailable="Redacted row"><td>Secret A</td><td>Secret B</td></tr>
  <tr><td>Visible cell A</td><td>Visible cell B</td></tr>
</table>
<p>Outro paragraph with enough words for trafilatura main content extraction to succeed cleanly.</p>
</article></body></html>"#;
    let plain_a = formats(&doc(html_a), &md_only, &traf_ctx);
    let res_a = formats(&doc(html_a), &req, &traf_ctx);
    assert_eq!(
        res_a.markdown, plain_a.markdown,
        "adv_r7_01a markdown diverged"
    );
    let md_a = res_a.markdown.as_deref().unwrap();
    assert!(!md_a.contains("Secret"), "{md_a}");
    let pass_a = res_a.passages.expect("passages a");
    assert_eq!(pass_a.unavailable_ranges.len(), 1);
    let u_a = &pass_a.unavailable_ranges[0];
    assert_eq!(u_a.start, u_a.end);
    let intro_a = pass_a
        .passages
        .iter()
        .find(|p| p.excerpt.starts_with("Intro paragraph"))
        .expect("intro a");
    let visible_a = pass_a
        .passages
        .iter()
        .find(|p| p.excerpt.contains("Visible cell A"))
        .expect("visible a");
    assert!(
        u_a.start >= intro_a.citation.end && u_a.start <= visible_a.citation.start,
        "adv_r7_01a boundary {u_a:?} must sit between intro and visible cell"
    );
    let mut cross_a = intro_a.citation.clone();
    cross_a.end = visible_a.citation.end;
    cross_a.excerpt = None;
    assert_eq!(
        resolve_passage(&doc(html_a), &cross_a, &traf_ctx)
            .expect_err("adv_r7_01a crossing must fail")
            .reason,
        PassageRejectionReason::UnavailableContent
    );

    // adv_r7_01c: <thead> with 1 surviving <tr> + <tbody> with 1 redacted <tr>.
    let html_c = r#"<!doctype html><html><body><article>
<p>Intro paragraph with enough words for trafilatura main content extraction to succeed cleanly.</p>
<table>
  <thead><tr><th>Header A</th><th>Header B</th></tr></thead>
  <tbody><tr data-goodfetch-unavailable="Redacted row"><td>Secret A</td><td>Secret B</td></tr></tbody>
</table>
<p>Outro paragraph with enough words for trafilatura main content extraction to succeed cleanly.</p>
</article></body></html>"#;
    let plain_c = formats(&doc(html_c), &md_only, &traf_ctx);
    let res_c = formats(&doc(html_c), &req, &traf_ctx);
    assert_eq!(
        res_c.markdown, plain_c.markdown,
        "adv_r7_01c markdown diverged"
    );
    let md_c = res_c.markdown.as_deref().unwrap();
    assert!(
        !md_c.contains("| Header A |"),
        "layout table rendered as GFM: {md_c}"
    );
    assert!(!md_c.contains("Secret"), "{md_c}");
    let pass_c = res_c.passages.expect("passages c");
    assert_eq!(pass_c.unavailable_ranges.len(), 1);
    let u_c = &pass_c.unavailable_ranges[0];
    assert_eq!(u_c.start, u_c.end);
    let header_c = pass_c
        .passages
        .iter()
        .find(|p| p.excerpt.contains("Header A"))
        .expect("header c");
    let outro_c = pass_c
        .passages
        .iter()
        .find(|p| p.excerpt.starts_with("Outro paragraph"))
        .expect("outro c");
    assert!(
        u_c.start >= header_c.citation.end && u_c.start <= outro_c.citation.start,
        "adv_r7_01c boundary {u_c:?} must sit between header and outro"
    );
    let mut cross_c = header_c.citation.clone();
    cross_c.end = outro_c.citation.end;
    cross_c.excerpt = None;
    assert_eq!(
        resolve_passage(&doc(html_c), &cross_c, &traf_ctx)
            .expect_err("adv_r7_01c crossing must fail")
            .reason,
        PassageRejectionReason::UnavailableContent
    );

    // adv_r7_01d: 2 <tr>s with 1 redacted <th> and 1 surviving <th>.
    let html_d = r#"<!doctype html><html><body><article>
<p>Intro paragraph with enough words for trafilatura main content extraction to succeed cleanly.</p>
<table>
  <tr><th data-goodfetch-unavailable="Redacted header">Secret</th></tr>
  <tr><th>Only surviving</th></tr>
</table>
<p>Outro paragraph with enough words for trafilatura main content extraction to succeed cleanly.</p>
</article></body></html>"#;
    let plain_d = formats(&doc(html_d), &md_only, &traf_ctx);
    let res_d = formats(&doc(html_d), &req, &traf_ctx);
    assert_eq!(
        res_d.markdown, plain_d.markdown,
        "adv_r7_01d markdown diverged"
    );
    let md_d = res_d.markdown.as_deref().unwrap();
    assert!(
        !md_d.contains("| Only surviving |"),
        "layout table rendered as GFM: {md_d}"
    );
    assert!(!md_d.contains("Secret"), "{md_d}");
    let pass_d = res_d.passages.expect("passages d");
    assert_eq!(pass_d.unavailable_ranges.len(), 1);
    let u_d = &pass_d.unavailable_ranges[0];
    assert_eq!(u_d.start, u_d.end);
    let intro_d = pass_d
        .passages
        .iter()
        .find(|p| p.excerpt.starts_with("Intro paragraph"))
        .expect("intro d");
    let surviving_d = pass_d
        .passages
        .iter()
        .find(|p| p.excerpt.contains("Only surviving"))
        .expect("surviving d");
    assert!(
        u_d.start >= intro_d.citation.end && u_d.start <= surviving_d.citation.start,
        "adv_r7_01d boundary {u_d:?} must sit between intro and surviving cell"
    );
    let mut cross_d = intro_d.citation.clone();
    cross_d.end = surviving_d.citation.end;
    cross_d.excerpt = None;
    assert_eq!(
        resolve_passage(&doc(html_d), &cross_d, &traf_ctx)
            .expect_err("adv_r7_01d crossing must fail")
            .reason,
        PassageRejectionReason::UnavailableContent
    );
}

/// Regression (R7 N1 / `adv_r7_06c`): multi-line link titles inside lists
/// (`<ul><li>`, `<blockquote><ul><li>`, `<ol start="10"><li>`) strip container
/// continuation indentation and blockquote prefixes so identical `(url, title)`
/// links deduplicate to a single reference number.
#[test]
fn numbered_links_strips_list_and_blockquote_list_indent_from_multiline_titles() {
    let numbered_req: FormatsRequest = serde_json::from_value(json!({
        "markdown": { "content": "full", "numbered_links": true }
    }))
    .unwrap();

    let html = r#"<!doctype html><html><body>
<p><a href="https://a.test" title="Line 1&#10;Line 2">Outside</a></p>
<ul><li><a href="https://a.test" title="Line 1&#10;Line 2">In list</a></li></ul>
<blockquote><ul><li><a href="https://a.test" title="Line 1&#10;Line 2">In quote list</a></li></ul></blockquote>
<ol start="10"><li><a href="https://a.test" title="Line 1&#10;Line 2">In ol10</a></li></ol>
</body></html>"#;

    let md = formats(&doc(html), &numbered_req, &Context::default())
        .markdown
        .unwrap();
    assert!(md.contains("[Outside][1]"), "{md}");
    assert!(md.contains("- [In list][1]"), "{md}");
    assert!(md.contains("> - [In quote list][1]"), "{md}");
    assert!(md.contains("10. [In ol10][1]"), "{md}");
    assert!(
        md.contains("[1]: https://a.test \"Line 1\nLine 2\"\n"),
        "list continuation indent leaked into ref definition: {md:?}"
    );
    assert!(
        !md.contains("[2]: "),
        "duplicate ref definitions emitted: {md:?}"
    );
}

/// Regression (R7 N2 / `adv_r7_05c/d`): trailing redacted children inside
/// `<span class="math math-inline">` and `<span class="math math-display">`
/// (and consecutive combined math spans) place their zero-width unavailable
/// boundary before the closing `$`/`$$` delimiter, while a redacted sibling
/// immediately following a clean math span stays outside `$x$`.
#[test]
fn math_span_trailing_redacted_child_rejects_resolve_passage() {
    let req: FormatsRequest = serde_json::from_value(json!({
        "markdown": { "content": "full" },
        "passages": true
    }))
    .unwrap();

    // adv_r7_05c: inline math span with trailing redacted child.
    let inline_html = r#"<!doctype html><html><body><p><span class="math math-inline">x<span data-goodfetch-unavailable="Redacted">SECRET</span></span></p></body></html>"#;
    let res_in = formats(&doc(inline_html), &req, &Context::default());
    assert_eq!(res_in.markdown.as_deref(), Some("$x$\n"));
    let pass_in = res_in.passages.expect("inline math passages");
    assert!(
        pass_in.passages.is_empty(),
        "tainted $x$ must not leak into passages: {:#?}",
        pass_in.passages
    );
    assert_eq!(pass_in.unavailable_ranges.len(), 1);
    assert_eq!(pass_in.unavailable_ranges[0].start, 2);
    assert_eq!(pass_in.unavailable_ranges[0].end, 2);
    let cite_in = goodfetch_protocol::page::PassageRef {
        source_sha256: pass_in.source_sha256,
        extraction: pass_in.extraction.id,
        start: 0,
        end: 3,
        unit: RangeUnit::Utf8Bytes,
        page: None,
        excerpt: None,
    };
    assert_eq!(
        resolve_passage(&doc(inline_html), &cite_in, &Context::default())
            .expect_err("crossing trailing redaction inside $x$ must fail")
            .reason,
        PassageRejectionReason::UnavailableContent
    );

    // adv_r7_05d: display math span with trailing redacted child.
    let display_html = r#"<!doctype html><html><body><p><span class="math math-display">x<span data-goodfetch-unavailable="Redacted">SECRET</span></span></p></body></html>"#;
    let res_disp = formats(&doc(display_html), &req, &Context::default());
    assert_eq!(res_disp.markdown.as_deref(), Some("$$x$$\n"));
    let pass_disp = res_disp.passages.expect("display math passages");
    assert!(
        pass_disp.passages.is_empty(),
        "tainted $$x$$ must not leak into passages: {:#?}",
        pass_disp.passages
    );
    assert_eq!(pass_disp.unavailable_ranges.len(), 1);
    assert_eq!(pass_disp.unavailable_ranges[0].start, 3);
    assert_eq!(pass_disp.unavailable_ranges[0].end, 3);
    let cite_disp = goodfetch_protocol::page::PassageRef {
        source_sha256: pass_disp.source_sha256,
        extraction: pass_disp.extraction.id,
        start: 0,
        end: 5,
        unit: RangeUnit::Utf8Bytes,
        page: None,
        excerpt: None,
    };
    assert_eq!(
        resolve_passage(&doc(display_html), &cite_disp, &Context::default())
            .expect_err("crossing trailing redaction inside $$x$$ must fail")
            .reason,
        PassageRejectionReason::UnavailableContent
    );

    // Combined consecutive math spans with trailing redacted child in the second span.
    let combined_html = r#"<!doctype html><html><body><p><span class="math math-inline">x</span><span class="math math-inline">y<span data-goodfetch-unavailable="Redacted">SECRET</span></span></p></body></html>"#;
    let res_comb = formats(&doc(combined_html), &req, &Context::default());
    assert_eq!(res_comb.markdown.as_deref(), Some("$xy$\n"));
    let pass_comb = res_comb.passages.expect("combined math passages");
    assert!(
        pass_comb.passages.is_empty(),
        "tainted $xy$ must not leak into passages: {:#?}",
        pass_comb.passages
    );
    assert_eq!(pass_comb.unavailable_ranges.len(), 1);
    assert_eq!(pass_comb.unavailable_ranges[0].start, 3);
    assert_eq!(pass_comb.unavailable_ranges[0].end, 3);
    let cite_comb = goodfetch_protocol::page::PassageRef {
        source_sha256: pass_comb.source_sha256,
        extraction: pass_comb.extraction.id,
        start: 0,
        end: 4,
        unit: RangeUnit::Utf8Bytes,
        page: None,
        excerpt: None,
    };
    assert_eq!(
        resolve_passage(&doc(combined_html), &cite_comb, &Context::default())
            .expect_err("crossing trailing redaction inside combined $xy$ must fail")
            .reason,
        PassageRejectionReason::UnavailableContent
    );

    // Clean math span followed by a sibling redacted element must stay citable.
    let sibling_html = r#"<!doctype html><html><body><p><span class="math math-inline">x</span><span data-goodfetch-unavailable="Redacted">AFTER</span></p></body></html>"#;
    let res_sib = formats(&doc(sibling_html), &req, &Context::default());
    assert_eq!(res_sib.markdown.as_deref(), Some("$x$\n"));
    let pass_sib = res_sib.passages.expect("sibling math passages");
    assert_eq!(pass_sib.passages.len(), 1);
    assert_eq!(pass_sib.passages[0].excerpt, "$x$");
    assert_eq!(pass_sib.unavailable_ranges.len(), 1);
    assert_eq!(pass_sib.unavailable_ranges[0].start, 3);
    assert_eq!(pass_sib.unavailable_ranges[0].end, 3);
    resolve_passage(
        &doc(sibling_html),
        &pass_sib.passages[0].citation,
        &Context::default(),
    )
    .expect("clean $x$ before sibling redaction must resolve");
}
