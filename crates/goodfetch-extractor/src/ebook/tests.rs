use std::collections::BTreeMap;
use std::io::{Cursor, Write};

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::convert::{
    ConvertFormats, ConvertInvalidReason, ConvertUnsupportedReason, DocumentOmissionReason,
    DocumentPageStatus, DocumentTextStatus,
};
use goodfetch_protocol::page::{
    Asked, FormatsRequest, HtmlFormat, HtmlKind, HtmlOptions, MarkdownFormat,
};
use zip::CompressionMethod;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

use super::*;
use crate::bounded_io::ExpansionLimits;

const SUPPORTED_EBOOK_EXTENSIONS: &[&str] = &[".epub", ".fb2"];

fn parse_ebook_document(
    bytes: &[u8],
    content_type: &str,
    limits: ExpansionLimits,
    work: &CountedWork,
) -> Result<ParsedEbook, ConvertError> {
    let mut budget = ExpansionBudget::new(limits, bytes.len());
    parse_ebook_document_with_budget(bytes, content_type, &mut budget, work)
}

fn parse_epub_document(
    bytes: &[u8],
    limits: ExpansionLimits,
    work: &CountedWork,
) -> Result<ParsedEbook, ConvertError> {
    parse_ebook_document(bytes, EPUB_CONTENT_TYPE, limits, work)
}

fn parse_fb2_document(
    bytes: &[u8],
    limits: ExpansionLimits,
    work: &CountedWork,
) -> Result<ParsedEbook, ConvertError> {
    parse_ebook_document(bytes, FB2_CONTENT_TYPE, limits, work)
}

fn build_zip(entries: &[(&str, &[u8], CompressionMethod)]) -> Vec<u8> {
    let mut buf = Cursor::new(Vec::new());
    {
        let mut writer = ZipWriter::new(&mut buf);
        for (name, data, method) in entries {
            let options = SimpleFileOptions::default().compression_method(*method);
            writer.start_file(*name, options).expect("start zip entry");
            writer.write_all(data).expect("write zip entry");
        }
        writer.finish().expect("finish zip");
    }
    buf.into_inner()
}

fn container_xml(opf_path: &str) -> Vec<u8> {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="{opf_path}" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#
    )
    .into_bytes()
}

#[test]
fn declared_ebook_types_and_sniffing_cover_supported_and_unsupported() {
    assert!(is_supported_ebook_content_type(EPUB_CONTENT_TYPE));
    assert!(is_supported_ebook_content_type(FB2_CONTENT_TYPE));
    assert!(!is_supported_ebook_content_type(
        "application/x-mobipocket-ebook"
    ));
    assert!(is_unsupported_ebook_content_type(
        "application/x-mobipocket-ebook"
    ));
    assert!(is_unsupported_ebook_content_type(
        "application/vnd.amazon.mobi8-ebook"
    ));
    assert!(SUPPORTED_EBOOK_EXTENSIONS.contains(&".epub"));
    assert!(UNSUPPORTED_EBOOK_EXTENSIONS.contains(&".mobi"));
    assert!(UNSUPPORTED_EBOOK_EXTENSIONS.contains(&".azw3"));

    let epub_bytes = build_zip(&[(
        "mimetype",
        EPUB_CONTENT_TYPE.as_bytes(),
        CompressionMethod::Stored,
    )]);
    assert_eq!(
        sniff_ebook_content_type(&epub_bytes, None),
        Some(EPUB_CONTENT_TYPE)
    );
    assert_eq!(
        sniff_ebook_content_type(b"<FictionBook><body/></FictionBook>", None),
        Some(FB2_CONTENT_TYPE)
    );

    let mut mobi = vec![0_u8; 80];
    mobi[60..68].copy_from_slice(b"BOOKMOBI");
    assert_eq!(
        sniff_ebook_content_type(&mobi, Some("novel.mobi")),
        Some("application/x-mobipocket-ebook")
    );
    assert_eq!(
        sniff_ebook_content_type(b"opaque", Some("book.azw3")),
        Some("application/vnd.amazon.mobi8-ebook")
    );
}

#[test]
fn epub3_multi_chapter_strict_spine_order_headings_code_and_sanitization() {
    let opf = r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" xml:lang="en">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>  Rust Systems   Guide </dc:title>
    <dc:creator>Ada Lovelace</dc:creator>
    <dc:language>en</dc:language>
    <dc:description>Ordered chapters with code blocks.</dc:description>
    <meta property="dcterms:modified">2026-12-01T00:00:00Z</meta>
  </metadata>
  <manifest>
    <item id="ch3" href="text/ch3.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch1" href="text/ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch2" href="text/ch2.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine>
    <itemref idref="ch1"/>
    <itemref idref="ch2"/>
    <itemref idref="ch3"/>
  </spine>
</package>"#;

    let ch1 = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE html>
<html xmlns="http://www.w3.org/1999/xhtml">
  <head><title>First</title><script>alert(1)</script><style>body{color:red}</style></head>
  <body>
    <h1>Chapter One</h1>
    <p>Visit <a href="https://example.com/docs">Docs</a> and <a href="javascript:alert(1)">EvilLink</a> and <a href="file:///etc/passwd">LocalFile</a>.</p>
  </body>
</html>"#;

    let ch2 = r#"<!DOCTYPE html>
<html xmlns="http://www.w3.org/1999/xhtml">
  <body>
    <h2>Chapter Two</h2>
    <pre><code class="language-rust">fn main() {
    let s = "```nested```";
}</code></pre>
  </body>
</html>"#;

    let ch3 = r#"<!DOCTYPE html>
<html xmlns="http://www.w3.org/1999/xhtml">
  <body>
    <h1>Chapter Three</h1>
    <ul><li>Alpha</li><li>Beta</li></ul>
  </body>
</html>"#;

    // Deliberately store ZIP entries out of spine order (`ch3`, `ch1`, `ch2`).
    let bytes = build_zip(&[
        (
            "mimetype",
            EPUB_CONTENT_TYPE.as_bytes(),
            CompressionMethod::Stored,
        ),
        (
            "META-INF/container.xml",
            &container_xml("OEBPS/package.opf"),
            CompressionMethod::Deflated,
        ),
        (
            "OEBPS/package.opf",
            opf.as_bytes(),
            CompressionMethod::Deflated,
        ),
        (
            "OEBPS/text/ch3.xhtml",
            ch3.as_bytes(),
            CompressionMethod::Deflated,
        ),
        (
            "OEBPS/text/ch1.xhtml",
            ch1.as_bytes(),
            CompressionMethod::Deflated,
        ),
        (
            "OEBPS/text/ch2.xhtml",
            ch2.as_bytes(),
            CompressionMethod::Deflated,
        ),
    ]);

    let work = CountedWork::default();
    let parsed =
        parse_epub_document(&bytes, ExpansionLimits::default(), &work).expect("parse EPUB 3");

    assert_eq!(work.read(Row::PageDocumentParses), 1);
    assert_eq!(work.read(Row::PageParses), 0);
    assert_eq!(parsed.format, EbookFormat::Epub3);
    assert_eq!(parsed.text_status, DocumentTextStatus::Present);
    assert_eq!(parsed.metadata.title.as_deref(), Some("Rust Systems Guide"));
    assert_eq!(parsed.metadata.lang.as_deref(), Some("en"));
    assert_eq!(
        parsed.metadata.meta.get("creator").map(String::as_str),
        Some("Ada Lovelace")
    );
    assert_eq!(parsed.chapters.len(), 3);
    assert_eq!(parsed.chapters[0].index, 1);
    assert_eq!(parsed.chapters[0].title.as_deref(), Some("Chapter One"));
    assert_eq!(parsed.chapters[1].index, 2);
    assert_eq!(parsed.chapters[1].title.as_deref(), Some("Chapter Two"));
    assert_eq!(parsed.chapters[2].index, 3);
    assert_eq!(parsed.chapters[2].title.as_deref(), Some("Chapter Three"));

    // Verify strict spine order in combined output.
    let pos1 = parsed
        .combined_markdown
        .find("# Chapter One")
        .expect("ch1 heading");
    let pos2 = parsed
        .combined_markdown
        .find("## Chapter Two")
        .expect("ch2 heading");
    let pos3 = parsed
        .combined_markdown
        .find("# Chapter Three")
        .expect("ch3 heading");
    assert!(pos1 < pos2 && pos2 < pos3);

    // Active content and malicious schemes neutralized; safe link and code preserved.
    assert!(!parsed.combined_markdown.contains("alert(1)"));
    assert!(!parsed.combined_markdown.contains("javascript:"));
    assert!(!parsed.combined_markdown.contains("file:///"));
    assert!(!parsed.combined_markdown.contains("color:red"));
    assert!(
        parsed
            .combined_markdown
            .contains("[Docs](https://example.com/docs)")
    );
    assert!(parsed.combined_markdown.contains("EvilLink"));
    assert!(
        parsed
            .combined_markdown
            .contains("````rust\nfn main() {\n    let s = \"```nested```\";\n}\n````")
    );

    // Verify protocol projections and format refusals.
    assert_epub_projections_and_refusals(&parsed, bytes.len());
}

fn assert_epub_projections_and_refusals(parsed: &ParsedEbook, raw_len: usize) {
    let formats = ConvertFormats {
        markdown: Some(true),
        text: Some(true),
        per_page_markdown: Some(true),
        metadata: Some(true),
        ..ConvertFormats::default()
    };
    let result = ebook_convert_result(
        parsed,
        formats,
        &BTreeMap::new(),
        None,
        u64::try_from(raw_len).expect("len"),
    )
    .expect("project ConvertResult");
    assert_eq!(result.content_type, EPUB_CONTENT_TYPE);
    assert_eq!(result.pages.as_ref().map(Vec::len), Some(3));
    assert_eq!(result.omissions, Vec::new());

    let page_req = FormatsRequest {
        markdown: Some(MarkdownFormat::Asked(Asked)),
        text: Some(Asked),
        per_page_markdown: Some(Asked),
        metadata: Some(Asked),
        ..FormatsRequest::default()
    };
    let pf = ebook_page_formats(parsed, &page_req, "https://example.test/book.epub")
        .expect("project PageFormats");
    assert_eq!(pf.pages.as_ref().map(Vec::len), Some(3));

    // Incompatible formats refused explicitly.
    let html_err = validate_ebook_convert_formats(
        EPUB_CONTENT_TYPE,
        ConvertFormats {
            html: Some(HtmlKind::Raw),
            ..ConvertFormats::default()
        },
        &BTreeMap::new(),
    )
    .expect_err("html refused");
    assert!(matches!(
        html_err,
        ConvertError::Unsupported {
            reason: ConvertUnsupportedReason::IncompatibleFormats,
            ..
        }
    ));

    let pf_html_err = validate_ebook_page_formats(
        EPUB_CONTENT_TYPE,
        &FormatsRequest {
            html: Some(HtmlFormat::Options(HtmlOptions {
                kind: HtmlKind::Raw,
            })),
            ..FormatsRequest::default()
        },
    )
    .expect_err("page_formats html refused");
    assert!(matches!(
        pf_html_err,
        ConvertError::Unsupported {
            reason: ConvertUnsupportedReason::IncompatibleFormats,
            ..
        }
    ));
}

#[test]
fn epub2_parses_metadata_and_percent_encoded_href() {
    let opf = r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>EPUB Two Book</dc:title>
    <meta name="author" content="Grace Hopper"/>
  </metadata>
  <manifest>
    <item id="c1" href="chapter%201.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine>
    <itemref idref="c1"/>
  </spine>
</package>"#;

    let ch1 = r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><body><h1>Intro</h1><p>Hello &amp; welcome.</p></body></html>"#;

    let bytes = build_zip(&[
        (
            "META-INF/container.xml",
            &container_xml("content.opf"),
            CompressionMethod::Deflated,
        ),
        ("content.opf", opf.as_bytes(), CompressionMethod::Deflated),
        (
            "chapter 1.xhtml",
            ch1.as_bytes(),
            CompressionMethod::Deflated,
        ),
    ]);

    let work = CountedWork::default();
    let parsed = parse_epub_document(&bytes, ExpansionLimits::default(), &work).expect("EPUB 2");
    assert_eq!(parsed.format, EbookFormat::Epub2);
    assert_eq!(parsed.metadata.title.as_deref(), Some("EPUB Two Book"));
    assert_eq!(
        parsed.metadata.meta.get("author").map(String::as_str),
        Some("Grace Hopper")
    );
    assert!(parsed.combined_text.contains("Hello & welcome."));
}

#[test]
fn epub_missing_manifest_item_and_missing_member_preserve_positions_and_record_omissions() {
    let opf = r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>Partial</dc:title></metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch3" href="missing.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch4" href="ch4.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine>
    <itemref idref="ch1"/>
    <itemref idref="ch2_unlisted"/>
    <itemref idref="ch3"/>
    <itemref idref="ch4"/>
  </spine>
</package>"#;

    let bytes = build_zip(&[
        (
            "META-INF/container.xml",
            &container_xml("content.opf"),
            CompressionMethod::Deflated,
        ),
        ("content.opf", opf.as_bytes(), CompressionMethod::Deflated),
        (
            "ch1.xhtml",
            b"<html><body><p>One</p></body></html>",
            CompressionMethod::Deflated,
        ),
        (
            "ch4.xhtml",
            b"<html><body><p>Four</p></body></html>",
            CompressionMethod::Deflated,
        ),
    ]);

    let work = CountedWork::default();
    let parsed = parse_epub_document(&bytes, ExpansionLimits::default(), &work).expect("partial");
    assert_eq!(parsed.chapters.len(), 4);
    assert_eq!(parsed.chapters[0].index, 1);
    assert_eq!(parsed.chapters[0].status, DocumentPageStatus::Text);
    assert_eq!(parsed.chapters[1].index, 2);
    assert_eq!(parsed.chapters[1].status, DocumentPageStatus::Unreadable);
    assert_eq!(parsed.chapters[2].index, 3);
    assert_eq!(parsed.chapters[2].status, DocumentPageStatus::Unreadable);
    assert_eq!(parsed.chapters[3].index, 4);
    assert_eq!(parsed.chapters[3].status, DocumentPageStatus::Text);
    assert_eq!(parsed.omissions.len(), 2);
    assert_eq!(parsed.omissions[0].page, Some(2));
    assert_eq!(
        parsed.omissions[0].reason,
        DocumentOmissionReason::UnreadablePage
    );
    assert_eq!(parsed.omissions[1].page, Some(3));
    assert_eq!(
        parsed.omissions[1].reason,
        DocumentOmissionReason::UnreadablePage
    );
    assert_eq!(parsed.combined_text, "One\n\nFour");
}

#[test]
fn epub_refuses_drm_and_encrypted_packages() {
    let opf = r#"<package version="3.0"><metadata/><manifest><item id="c" href="c.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="c"/></spine></package>"#;

    let encrypted = build_zip(&[
        (
            "META-INF/container.xml",
            &container_xml("content.opf"),
            CompressionMethod::Deflated,
        ),
        (
            "META-INF/encryption.xml",
            b"<encryption><EncryptedData/></encryption>",
            CompressionMethod::Deflated,
        ),
        ("content.opf", opf.as_bytes(), CompressionMethod::Deflated),
        (
            "c.xhtml",
            b"<html><body><p>secret</p></body></html>",
            CompressionMethod::Deflated,
        ),
    ]);
    let work = CountedWork::default();
    let err = parse_epub_document(&encrypted, ExpansionLimits::default(), &work)
        .expect_err("encrypted EPUB refused");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        }
    ));

    let drm = build_zip(&[
        (
            "META-INF/container.xml",
            &container_xml("content.opf"),
            CompressionMethod::Deflated,
        ),
        (
            "META-INF/rights.xml",
            b"<rights/>",
            CompressionMethod::Deflated,
        ),
        ("content.opf", opf.as_bytes(), CompressionMethod::Deflated),
        (
            "c.xhtml",
            b"<html><body><p>secret</p></body></html>",
            CompressionMethod::Deflated,
        ),
    ]);
    let err2 =
        parse_epub_document(&drm, ExpansionLimits::default(), &work).expect_err("DRM refused");
    assert!(matches!(
        err2,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        }
    ));
}

#[test]
fn epub_rejects_path_traversal_and_external_references_in_container_and_opf() {
    let work = CountedWork::default();

    // 1. Traversal in container.xml full-path.
    let bad_container = build_zip(&[(
        "META-INF/container.xml",
        &container_xml("../outside.opf"),
        CompressionMethod::Deflated,
    )]);
    assert!(matches!(
        parse_epub_document(&bad_container, ExpansionLimits::default(), &work),
        Err(ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        })
    ));

    // 2. Traversal and external URL schemes in OPF manifest href.
    for malicious_href in [
        "../secret.xhtml",
        "%2e%2e/secret.xhtml",
        "https://evil.test/ch1.xhtml",
        "file:///etc/passwd",
        "//evil.test/ch1.xhtml",
        "/etc/passwd",
    ] {
        let opf = format!(
            r#"<package version="3.0"><metadata/><manifest><item id="c" href="{malicious_href}" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="c"/></spine></package>"#
        );
        let bytes = build_zip(&[
            (
                "META-INF/container.xml",
                &container_xml("OEBPS/content.opf"),
                CompressionMethod::Deflated,
            ),
            (
                "OEBPS/content.opf",
                opf.as_bytes(),
                CompressionMethod::Deflated,
            ),
        ]);
        let err = parse_epub_document(&bytes, ExpansionLimits::default(), &work)
            .expect_err(malicious_href);
        assert!(matches!(
            err,
            ConvertError::Invalid {
                reason: ConvertInvalidReason::UnreadableDocument,
                ..
            }
        ));
    }

    // 3. Traversal entry directly in ZIP central directory.
    let zip_slip = build_zip(&[
        (
            "META-INF/container.xml",
            &container_xml("content.opf"),
            CompressionMethod::Deflated,
        ),
        (
            "../escape.xhtml",
            b"<html><body>pwn</body></html>",
            CompressionMethod::Deflated,
        ),
    ]);
    assert!(matches!(
        parse_epub_document(&zip_slip, ExpansionLimits::default(), &work),
        Err(ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        })
    ));
}

#[test]
fn epub_rejects_xxe_dtd_in_container_opf_and_chapter() {
    let work = CountedWork::default();

    // XXE in container.xml
    let xxe_container = build_zip(&[(
        "META-INF/container.xml",
        br#"<?xml version="1.0"?><!DOCTYPE container SYSTEM "http://evil.test/xxe.dtd"><container/>"#,
        CompressionMethod::Deflated,
    )]);
    assert!(matches!(
        parse_epub_document(&xxe_container, ExpansionLimits::default(), &work),
        Err(ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        })
    ));

    // XXE in OPF
    let xxe_opf = build_zip(&[
        ("META-INF/container.xml", &container_xml("content.opf"), CompressionMethod::Deflated),
        (
            "content.opf",
            br#"<?xml version="1.0"?><!DOCTYPE package [<!ENTITY xxe SYSTEM "file:///etc/passwd">]><package/>"#,
            CompressionMethod::Deflated,
        ),
    ]);
    assert!(matches!(
        parse_epub_document(&xxe_opf, ExpansionLimits::default(), &work),
        Err(ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        })
    ));

    // XXE in XHTML chapter
    let opf = r#"<package version="3.0"><metadata/><manifest><item id="c" href="c.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="c"/></spine></package>"#;
    let xxe_chapter = build_zip(&[
        ("META-INF/container.xml", &container_xml("content.opf"), CompressionMethod::Deflated),
        ("content.opf", opf.as_bytes(), CompressionMethod::Deflated),
        (
            "c.xhtml",
            br#"<?xml version="1.0"?><!DOCTYPE html [<!ENTITY xxe SYSTEM "file:///etc/passwd">]><html><body>&xxe;</body></html>"#,
            CompressionMethod::Deflated,
        ),
    ]);
    assert!(matches!(
        parse_epub_document(&xxe_chapter, ExpansionLimits::default(), &work),
        Err(ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        })
    ));
}

#[test]
fn epub_enforces_single_shared_expansion_budget_against_zip_bomb() {
    let opf = r#"<package version="3.0"><metadata/><manifest>
      <item id="c1" href="c1.xhtml" media-type="application/xhtml+xml"/>
      <item id="c2" href="c2.xhtml" media-type="application/xhtml+xml"/>
    </manifest><spine><itemref idref="c1"/><itemref idref="c2"/></spine></package>"#;

    // Highly compressible chapters that explode far beyond a tight ratio/total cap.
    let big_body = format!("<html><body><p>{}</p></body></html>", "A".repeat(40_000));
    let bytes = build_zip(&[
        (
            "META-INF/container.xml",
            &container_xml("content.opf"),
            CompressionMethod::Deflated,
        ),
        ("content.opf", opf.as_bytes(), CompressionMethod::Deflated),
        ("c1.xhtml", big_body.as_bytes(), CompressionMethod::Deflated),
        ("c2.xhtml", big_body.as_bytes(), CompressionMethod::Deflated),
    ]);

    let work = CountedWork::default();
    let tight = ExpansionLimits {
        max_total_bytes: 50_000,
        max_member_bytes: 45_000,
        max_ratio: 10,
        ..ExpansionLimits::default()
    };
    let err = parse_epub_document(&bytes, tight, &work).expect_err("zip bomb refused");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));
}

#[test]
fn unsupported_ebook_formats_are_refused_explicitly() {
    let work = CountedWork::default();
    for unsupported in [
        "application/x-mobipocket-ebook",
        "application/vnd.amazon.mobi8-ebook",
        "application/vnd.amazon.ebook",
    ] {
        let err =
            parse_ebook_document(b"fake-mobi", unsupported, ExpansionLimits::default(), &work)
                .expect_err(unsupported);
        assert!(matches!(
            err,
            ConvertError::Unsupported {
                reason: ConvertUnsupportedReason::UnsupportedContentType,
                ..
            }
        ));
    }

    // Even if mislabeled as EPUB, Mobipocket magic is refused explicitly.
    let mut mobi = vec![0_u8; 80];
    mobi[60..68].copy_from_slice(b"BOOKMOBI");
    let err = parse_ebook_document(&mobi, EPUB_CONTENT_TYPE, ExpansionLimits::default(), &work)
        .expect_err("mislabeled mobi refused");
    assert!(matches!(
        err,
        ConvertError::Unsupported {
            reason: ConvertUnsupportedReason::UnsupportedContentType,
            ..
        }
    ));
}

#[test]
fn fb2_ordered_sections_metadata_and_xxe_refusal() {
    let fb2 = br#"<?xml version="1.0" encoding="UTF-8"?>
<FictionBook xmlns="http://www.gribuser.ru/xml/fictionbook/2.0">
  <description>
    <title-info>
      <author><first-name>Jules</first-name><last-name>Verne</last-name></author>
      <book-title>Around the World</book-title>
      <lang>en</lang>
    </title-info>
  </description>
  <body>
    <section><title><p>Part I</p></title><p>London departure.</p></section>
    <section><title><p>Part II</p></title><p>Suez canal.</p></section>
  </body>
</FictionBook>"#;

    let work = CountedWork::default();
    let parsed = parse_fb2_document(fb2, ExpansionLimits::default(), &work).expect("parse FB2");
    assert_eq!(work.read(Row::PageDocumentParses), 1);
    assert_eq!(work.read(Row::PageParses), 0);
    assert_eq!(parsed.format, EbookFormat::Fb2);
    assert_eq!(parsed.metadata.title.as_deref(), Some("Around the World"));
    assert_eq!(
        parsed.metadata.meta.get("creator").map(String::as_str),
        Some("Jules Verne")
    );
    assert_eq!(parsed.chapters.len(), 2);
    assert!(
        parsed
            .combined_markdown
            .contains("# Part I\n\nLondon departure.")
    );
    assert!(
        parsed
            .combined_markdown
            .contains("# Part II\n\nSuez canal.")
    );

    let xxe_fb2 = br#"<?xml version="1.0"?><!DOCTYPE FictionBook SYSTEM "http://evil.test/fb2.dtd"><FictionBook/>"#;
    assert!(matches!(
        parse_fb2_document(xxe_fb2, ExpansionLimits::default(), &work),
        Err(ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        })
    ));
}

#[test]
fn fb2_and_opf_decode_xml_entities_cdata_multi_title_and_html5_void_tags() {
    let work = CountedWork::default();

    // 1. FB2 entities, CDATA, and multi-<p> <title> joined by a single space.
    let fb2 = br#"<?xml version="1.0" encoding="UTF-8"?>
<FictionBook xmlns="http://www.gribuser.ru/xml/fictionbook/2.0">
  <description><title-info>
    <author><first-name>A &amp; B</first-name><last-name>O&apos;Neil</last-name></author>
    <book-title><![CDATA[Tom & Jerry]]> &#x2014; &quot;Vol 1&quot;</book-title>
  </title-info></description>
  <body><section>
    <title><p>Part I</p><p>Departure &amp; Return</p></title>
    <p>1 &lt; 2 &amp; 3 &gt; 2 <![CDATA[<raw>]]></p>
  </section></body>
</FictionBook>"#;
    let parsed_fb2 = parse_fb2_document(fb2, ExpansionLimits::default(), &work).expect("FB2");
    assert_eq!(
        parsed_fb2.metadata.title.as_deref(),
        Some("Tom & Jerry \u{2014} \"Vol 1\"")
    );
    assert_eq!(
        parsed_fb2.metadata.meta.get("creator").map(String::as_str),
        Some("A & B O'Neil")
    );
    assert_eq!(
        parsed_fb2.chapters[0].title.as_deref(),
        Some("Part I Departure & Return")
    );
    assert!(parsed_fb2.combined_text.contains("1 < 2 & 3 > 2 <raw>"));

    // 2. OPF metadata entities + CDATA, and HTML5 text/html void elements in <head>/<body>.
    let opf = r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>Cats &amp; Dogs &#x2014; <![CDATA[A & B]]></dc:title>
    <dc:creator>O&apos;Reilly &amp; Co</dc:creator>
    <dc:description>&lt;Intro&gt; &quot;Guide&quot;</dc:description>
    <meta property="dcterms:source">Ed &amp; Rev</meta>
  </metadata>
  <manifest><item id="c1" href="c1.html" media-type="text/html"/></manifest>
  <spine><itemref idref="c1"/></spine>
</package>"#;
    let html_ch = format!(
        r#"<!DOCTYPE html><html><head><meta charset="utf-8"><link rel="stylesheet" href="a.css"><title>HTML5</title></head><body><h1>Body</h1><p>One<br>Two</p><img src="a.png" alt="Pic"><hr>{}</body></html>"#,
        "<br>".repeat(260)
    );
    let d = CompressionMethod::Deflated;
    let cxml = container_xml("content.opf");
    let epub = build_zip(&[
        ("META-INF/container.xml", &cxml, d),
        ("content.opf", opf.as_bytes(), d),
        ("c1.html", html_ch.as_bytes(), d),
    ]);
    let pe = parse_epub_document(&epub, ExpansionLimits::default(), &work).expect("EPUB HTML5");
    assert_eq!(
        pe.metadata.title.as_deref(),
        Some("Cats & Dogs \u{2014} A & B")
    );
    assert_eq!(
        pe.metadata.meta.get("creator").map(String::as_str),
        Some("O'Reilly & Co")
    );
    assert_eq!(
        pe.metadata.description.as_deref(),
        Some("<Intro> \"Guide\"")
    );
    assert_eq!(
        pe.metadata.meta.get("dcterms:source").map(String::as_str),
        Some("Ed & Rev")
    );
    assert!(
        pe.combined_text.contains("Body")
            && pe.combined_text.contains("One\nTwo")
            && pe.combined_text.contains("Pic")
    );
}
