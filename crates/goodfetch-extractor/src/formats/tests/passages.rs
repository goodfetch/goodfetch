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
    Attempts, BuiltIn, Chosen, CleanUp, Context, Document, DocumentPage, Extractor,
    ExtractorIdentity, Found, Serialization, canonical_from_pages, extract_passages,
    extraction_identity, formats, measured_formats, measured_formats_with_resolve,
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

/// Covers: spec #4757 / ticket #4864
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

/// Covers: spec #4757 / ticket #4864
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

/// Covers: spec #4757 / ticket #4864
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

/// Covers: spec #4757 / ticket #4864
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

/// Covers: spec #4757 / ticket #4864 (Foxhound file-reader structured pages seam)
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

/// Covers: spec #4757 / ticket #4864 (F1 counted work on 3+ units enabled & disabled)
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
        let resolved =
            measured_formats_with_resolve(&doc(html), &plain_req, Some(first_cite), &resolve_ctx)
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

/// Covers: spec #4757 / ticket #4864 (images and code spans stay intact in numbered links)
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
