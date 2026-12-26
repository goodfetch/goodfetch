mod doc_rtf;

use std::collections::BTreeMap;
use std::io::{Cursor, Write};

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::convert::{
    ConvertEncodingSource, ConvertFormats, ConvertInvalidReason, ConvertUnsupportedReason,
    DocumentTextStatus,
};
use goodfetch_protocol::page::{Asked, FormatsRequest, HtmlKind, MarkdownFormat};
use zip::CompressionMethod;
use zip::write::SimpleFileOptions;

use super::*;
use crate::bounded_io::{ExpansionBudget, ExpansionLimits};

impl WordFormat {
    pub(super) const fn content_type(self) -> &'static str {
        match self {
            Self::Docx => DOCX_CONTENT_TYPE,
            Self::Doc => DOC_CONTENT_TYPE,
            Self::Odt => ODT_CONTENT_TYPE,
            Self::Rtf => RTF_CONTENT_TYPE,
        }
    }
}

pub(super) fn parse_word_document(
    bytes: &[u8],
    format: WordFormat,
    limits: ExpansionLimits,
    forced_encoding: Option<&'static Encoding>,
    declared_charset: Option<&str>,
    work: &CountedWork,
) -> Result<ParsedWordDocument, ConvertError> {
    let mut budget = ExpansionBudget::new(limits, bytes.len());
    parse_word_document_with_budget(
        bytes,
        format,
        &mut budget,
        forced_encoding,
        declared_charset,
        work,
    )
}

pub(super) fn build_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut cursor);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for &(name, data) in entries {
            writer.start_file(name, opts).expect("start zip file");
            writer.write_all(data).expect("write zip entry");
        }
        writer.finish().expect("finish zip");
    }
    cursor.into_inner()
}

pub(super) fn default_work() -> CountedWork {
    CountedWork::default()
}

pub(super) fn build_rho_cycle_cfb() -> Vec<u8> {
    let mut bad_cfb = vec![0u8; 512 * 5];
    bad_cfb[0..8].copy_from_slice(b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1");
    bad_cfb[26..28].copy_from_slice(&3u16.to_le_bytes());
    bad_cfb[28..30].copy_from_slice(&0xFFFEu16.to_le_bytes());
    bad_cfb[30..32].copy_from_slice(&9u16.to_le_bytes());
    bad_cfb[32..34].copy_from_slice(&6u16.to_le_bytes());
    bad_cfb[44..48].copy_from_slice(&1u32.to_le_bytes());
    bad_cfb[56..60].copy_from_slice(&4096u32.to_le_bytes());
    bad_cfb[60..64].copy_from_slice(&0xFFFF_FFFEu32.to_le_bytes());
    bad_cfb[68..72].copy_from_slice(&0xFFFF_FFFEu32.to_le_bytes());
    bad_cfb[76..80].copy_from_slice(&3u32.to_le_bytes());
    for i in 1..109 {
        bad_cfb[76 + i * 4..80 + i * 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    }
    let fat_off = 4 * 512;
    bad_cfb[fat_off..fat_off + 4].copy_from_slice(&1u32.to_le_bytes());
    bad_cfb[fat_off + 4..fat_off + 8].copy_from_slice(&2u32.to_le_bytes());
    bad_cfb[fat_off + 8..fat_off + 12].copy_from_slice(&1u32.to_le_bytes());
    bad_cfb[fat_off + 12..fat_off + 16].copy_from_slice(&0xFFFF_FFFDu32.to_le_bytes());
    bad_cfb
}

#[test]
fn word_docx_parses_headings_tables_metadata_footnotes_and_ignores_external_rels() {
    let rels = br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
  <Relationship Id="rIdExt" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="https://evil.example/exfil" TargetMode="External"/>
</Relationships>"#;

    let doc_rels = br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="https://external.example/track" TargetMode="External"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/footnotes" Target="footnotes.xml"/>
</Relationships>"#;

    let core = br#"<?xml version="1.0" encoding="UTF-8"?>
<cp:coreProperties xmlns:cp="http://schemas.openxmlformats.org/package/2006/metadata/core-properties" xmlns:dc="http://purl.org/dc/elements/1.1/">
  <dc:title>Quarterly Report</dc:title>
  <dc:creator>Ada Lovelace</dc:creator>
  <dc:subject>Metrics</dc:subject>
  <dc:language>en-US</dc:language>
</cp:coreProperties>"#;

    let styles = br#"<?xml version="1.0" encoding="UTF-8"?>
<w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:style w:styleId="H1"><w:name w:val="heading 1"/></w:style>
  <w:style w:styleId="CustomSub"><w:basedOn w:val="H2Base"/></w:style>
  <w:style w:styleId="H2Base"><w:pPr><w:outlineLvl w:val="1"/></w:pPr></w:style>
</w:styles>"#;

    let document = br#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:pPr><w:pStyle w:val="H1"/></w:pPr><w:r><w:t>Executive Summary</w:t></w:r></w:p>
    <w:p><w:pPr><w:pStyle w:val="CustomSub"/></w:pPr><w:r><w:t>Revenue &amp; Growth &#x2014; Q4</w:t></w:r></w:p>
    <w:p>
      <w:r><w:instrText>HYPERLINK "https://external.example/track"</w:instrText></w:r>
      <w:r><w:t>Visible body</w:t></w:r>
      <w:del><w:r><w:delText>DELETED</w:delText></w:r></w:del>
      <w:hyperlink><w:r><w:t> link text</w:t></w:r></w:hyperlink>
    </w:p>
    <w:tbl>
      <w:tr>
        <w:trPr><w:tblHeader/></w:trPr>
        <w:tc><w:p><w:r><w:t>Region</w:t></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>A | B</w:t></w:r></w:p></w:tc>
      </w:tr>
      <w:tr>
        <w:tc><w:p><w:r><w:t>EMEA</w:t></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>42</w:t></w:r></w:p></w:tc>
      </w:tr>
    </w:tbl>
  </w:body>
</w:document>"#;

    let footnotes = br#"<?xml version="1.0" encoding="UTF-8"?>
<w:footnotes xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:footnote w:id="1"><w:p><w:r><w:t>Audited figures.</w:t></w:r></w:p></w:footnote>
</w:footnotes>"#;

    let zip_bytes = build_zip(&[
        ("_rels/.rels", rels),
        ("word/_rels/document.xml.rels", doc_rels),
        ("docProps/core.xml", core),
        ("word/styles.xml", styles),
        ("word/document.xml", document),
        ("word/footnotes.xml", footnotes),
    ]);

    let work = default_work();
    let parsed = parse_word_document(
        &zip_bytes,
        WordFormat::Docx,
        ExpansionLimits::default(),
        None,
        None,
        &work,
    )
    .expect("parse valid docx");

    assert_eq!(work.read(Row::PageDocumentParses), 1);
    assert_eq!(work.read(Row::PageParses), 0);
    assert_eq!(parsed.title.as_deref(), Some("Quarterly Report"));
    assert_eq!(parsed.metadata.lang.as_deref(), Some("en-US"));
    assert_eq!(
        parsed.metadata.meta.get("author").map(String::as_str),
        Some("Ada Lovelace")
    );
    assert_eq!(parsed.encoding.as_deref(), Some("UTF-8"));
    assert_eq!(parsed.text_status, DocumentTextStatus::Present);
    assert_eq!(
        parsed.headings,
        vec![
            WordHeading {
                level: 1,
                text: "Executive Summary".to_owned()
            },
            WordHeading {
                level: 2,
                text: "Revenue & Growth — Q4".to_owned()
            },
        ]
    );
    assert!(parsed.text.contains("Visible body link text"));
    assert!(!parsed.text.contains("DELETED"));
    assert!(!parsed.text.contains("HYPERLINK"));
    assert!(parsed.text.contains("Audited figures."));
    assert_eq!(parsed.tables.len(), 1);
    assert_eq!(parsed.tables[0].header_rows, vec![vec!["Region", "A | B"]]);
    assert_eq!(parsed.tables[0].body_rows, vec![vec!["EMEA", "42"]]);
    assert!(parsed.markdown.contains("# Executive Summary"));
    assert!(parsed.markdown.contains("## Revenue & Growth — Q4"));
    assert!(
        parsed
            .markdown
            .contains("| Region | A \\| B |\n| --- | --- |\n| EMEA | 42 |")
    );
}

fn nested_word_tables(
    format: WordFormat,
    depth: usize,
) -> Result<ParsedWordDocument, ConvertError> {
    let (member, xml) = match format {
        WordFormat::Docx => (
            "word/document.xml",
            format!(
                "<document>{}{}</document>",
                "<tbl><tr><tc>".repeat(depth),
                "</tc></tr></tbl>".repeat(depth)
            ),
        ),
        WordFormat::Odt => (
            "content.xml",
            format!(
                "<text>{}{}</text>",
                "<table><table-row><table-cell>".repeat(depth),
                "</table-cell></table-row></table>".repeat(depth)
            ),
        ),
        WordFormat::Doc | WordFormat::Rtf => unreachable!("only the XML readers use this fixture"),
    };
    parse_word_document(
        &build_zip(&[(member, xml.as_bytes())]),
        format,
        ExpansionLimits::default(),
        None,
        None,
        &default_work(),
    )
}

#[rstest::rstest]
#[case::docx(WordFormat::Docx)]
#[case::odt(WordFormat::Odt)]
fn accepts_32_nested_word_tables(#[case] format: WordFormat) {
    nested_word_tables(format, 32).expect("the last permitted table");
}

#[rstest::rstest]
#[case::docx(WordFormat::Docx)]
#[case::odt(WordFormat::Odt)]
fn rejects_33_nested_word_tables(#[case] format: WordFormat) {
    assert!(matches!(
        nested_word_tables(format, 33),
        Err(ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        })
    ));
}

const DOCX_NESTED: &[u8] =
    br#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
      <w:body><w:tbl><w:tr><w:tc>
        <w:p><w:pPr><w:outlineLvl w:val="1"/></w:pPr><w:r><w:t> Before </w:t></w:r></w:p>
        <w:tbl><w:tr><w:tc><w:p><w:r><w:t>Inner</w:t></w:r></w:p></w:tc></w:tr></w:tbl>
        <w:p><w:r><w:t>  </w:t></w:r></w:p>
        <w:p><w:r><w:t>After</w:t><w:br/><w:t>break</w:t></w:r></w:p>
      </w:tc></w:tr></w:tbl>
      <w:p><w:r><w:t>Outside</w:t></w:r></w:p></w:body></w:document>"#;
const ODT_NESTED: &[u8] = br#"<office:text xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
      xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"
      xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0">
      <table:table><table:table-row><table:table-cell>
        <text:h text:outline-level="2"> Before </text:h>
        <table:table><table:table-row><table:table-cell><text:p>Inner</text:p></table:table-cell></table:table-row></table:table>
        <text:p>  </text:p>
        <text:p>After<text:line-break/>break</text:p>
      </table:table-cell></table:table-row></table:table>
      <text:p>Outside</text:p></office:text>"#;

#[rstest::rstest]
#[case::docx(WordFormat::Docx, "word/document.xml", DOCX_NESTED)]
#[case::odt(WordFormat::Odt, "content.xml", ODT_NESTED)]
fn headings_in_cells_stay_in_their_table_across_nested_tables(
    #[case] format: WordFormat,
    #[case] member: &str,
    #[case] xml: &[u8],
) {
    let parsed = parse_word_document(
        &build_zip(&[(member, xml)]),
        format,
        ExpansionLimits::default(),
        None,
        None,
        &default_work(),
    )
    .expect("parse nested tables");
    assert_eq!(parsed.headings, []);
    assert_eq!(parsed.tables.len(), 2);
    assert_eq!(parsed.tables[0].body_rows, vec![vec!["Before After break"]]);
    assert_eq!(parsed.tables[1].body_rows, vec![vec!["Inner"]]);
    assert!(parsed.text.ends_with("Outside"));
}

#[test]
fn word_docx_decodes_windows1252_xml_declaration() {
    let xml = b"<?xml version=\"1.0\" encoding=\"windows-1252\"?><w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body><w:p><w:r><w:t>Caf\xe9</w:t></w:r></w:p></w:body></w:document>";
    let zip_bytes = build_zip(&[("word/document.xml", xml)]);

    let parsed = parse_word_document(
        &zip_bytes,
        WordFormat::Docx,
        ExpansionLimits::default(),
        None,
        None,
        &default_work(),
    )
    .expect("parse cp1252 docx");

    assert_eq!(parsed.text, "Café");
    assert_eq!(parsed.encoding.as_deref(), Some("windows-1252"));
    assert_eq!(parsed.encoding_source, Some(ConvertEncodingSource::Meta));
}

#[test]
fn word_docx_rejects_xxe_path_traversal_zip_bomb_and_encrypted_cfb() {
    let xxe = br#"<?xml version="1.0"?><!DOCTYPE foo [<!ENTITY xxe SYSTEM "file:///etc/passwd">]><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>&xxe;</w:t></w:r></w:p></w:body></w:document>"#;
    let xxe_zip = build_zip(&[("word/document.xml", xxe)]);
    let err = parse_word_document(
        &xxe_zip,
        WordFormat::Docx,
        ExpansionLimits::default(),
        None,
        None,
        &default_work(),
    )
    .expect_err("xxe must fail");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        }
    ));

    let traversal_zip = build_zip(&[
        ("../evil.xml", b"<x/>"),
        ("word/document.xml", b"<w:document/>"),
    ]);
    let err = parse_word_document(
        &traversal_zip,
        WordFormat::Docx,
        ExpansionLimits::default(),
        None,
        None,
        &default_work(),
    )
    .expect_err("path traversal must fail");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        }
    ));

    let huge = vec![b'A'; 50_000];
    let mut doc_xml = Vec::from(
        b"<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body><w:p><w:r><w:t>",
    );
    doc_xml.extend_from_slice(&huge);
    doc_xml.extend_from_slice(b"</w:t></w:r></w:p></w:body></w:document>");
    let bomb_zip = build_zip(&[("word/document.xml", &doc_xml)]);
    let tight = ExpansionLimits {
        max_total_bytes: 8_192,
        max_member_bytes: 8_192,
        max_ratio: 10,
        ..ExpansionLimits::default()
    };
    let err = parse_word_document(
        &bomb_zip,
        WordFormat::Docx,
        tight,
        None,
        None,
        &default_work(),
    )
    .expect_err("zip bomb must fail");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));

    let mut cfb_buf = Cursor::new(Vec::new());
    {
        let mut comp = cfb::CompoundFile::create(&mut cfb_buf).expect("create cfb");
        comp.create_stream("/EncryptionInfo")
            .expect("create EncryptionInfo")
            .write_all(b"enc")
            .expect("write");
        comp.create_stream("/EncryptedPackage")
            .expect("create EncryptedPackage")
            .write_all(b"pkg")
            .expect("write");
    }
    let err = parse_word_document(
        cfb_buf.get_ref(),
        WordFormat::Docx,
        ExpansionLimits::default(),
        None,
        None,
        &default_work(),
    )
    .expect_err("encrypted docx must fail");
    assert!(matches!(
        &err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            detail,
            ..
        } if detail.contains("encrypted")
    ));

    let rho_cfb = build_rho_cycle_cfb();
    let err = parse_word_document(
        &rho_cfb,
        WordFormat::Docx,
        ExpansionLimits::default(),
        None,
        None,
        &default_work(),
    )
    .expect_err("rho-cycle CFB masquerading as docx must be rejected before cfb::open_with");
    assert!(matches!(
        &err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            detail,
            ..
        } if detail.contains("cycle")
    ));
}

#[test]
fn word_odt_parses_headings_tables_meta_and_bounds_repeated_cells() {
    let manifest = br#"<?xml version="1.0" encoding="UTF-8"?>
<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0">
  <manifest:file-entry manifest:full-path="/" manifest:media-type="application/vnd.oasis.opendocument.text"/>
  <manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/>
</manifest:manifest>"#;

    let meta = br#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-meta xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:dc="http://purl.org/dc/elements/1.1/">
  <office:meta>
    <dc:title>ODT Handbook</dc:title>
    <dc:creator>Grace Hopper</dc:creator>
    <dc:language>fr</dc:language>
  </office:meta>
</office:document-meta>"#;

    let content = br#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content
  xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
  xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"
  xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0"
  xmlns:xlink="http://www.w3.org/1999/xlink">
  <office:scripts><office:script>alert(1)</office:script></office:scripts>
  <office:body>
    <office:text>
      <text:h text:outline-level="1">Introduction</text:h>
      <text:p>Hello<text:s text:c="2"/>world <text:a xlink:href="https://evil.example">link</text:a>.</text:p>
      <draw:object><text:p>HIDDEN_DRAW_OBJECT</text:p></draw:object>
      <table:table>
        <table:table-header-rows>
          <table:table-row>
            <table:table-cell><text:p>Col1</text:p></table:table-cell>
            <table:table-cell><text:p>Col2</text:p></table:table-cell>
            <table:table-cell table:number-columns-repeated="1024"/>
          </table:table-row>
        </table:table-header-rows>
        <table:table-row>
          <table:table-cell><text:p>Alpha</text:p></table:table-cell>
          <table:table-cell><text:p>Beta</text:p></table:table-cell>
        </table:table-row>
      </table:table>
    </office:text>
  </office:body>
</office:document-content>"#;

    let odt_bytes = build_zip(&[
        ("mimetype", b"application/vnd.oasis.opendocument.text"),
        ("META-INF/manifest.xml", manifest),
        ("meta.xml", meta),
        ("content.xml", content),
    ]);

    let parsed = parse_word_document(
        &odt_bytes,
        WordFormat::Odt,
        ExpansionLimits::default(),
        None,
        None,
        &default_work(),
    )
    .expect("parse valid odt");

    assert_eq!(parsed.title.as_deref(), Some("ODT Handbook"));
    assert_eq!(parsed.metadata.lang.as_deref(), Some("fr"));
    assert_eq!(
        parsed.headings,
        vec![WordHeading {
            level: 1,
            text: "Introduction".to_owned()
        }]
    );
    assert!(parsed.text.contains("Hello world link."));
    assert!(!parsed.text.contains("alert(1)"));
    assert!(!parsed.text.contains("HIDDEN_DRAW_OBJECT"));
    assert_eq!(parsed.tables.len(), 1);
    assert_eq!(parsed.tables[0].header_rows, vec![vec!["Col1", "Col2"]]);
    assert_eq!(parsed.tables[0].body_rows, vec![vec!["Alpha", "Beta"]]);
    assert!(
        parsed
            .markdown
            .contains("| Col1 | Col2 |\n| --- | --- |\n| Alpha | Beta |")
    );
}

#[test]
fn word_odt_rejects_encrypted_manifest_and_xxe() {
    let enc_manifest = br#"<?xml version="1.0"?>
<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0">
  <manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml">
    <manifest:encryption-data manifest:checksum-type="SHA1/1K"/>
  </manifest:file-entry>
</manifest:manifest>"#;
    let enc_odt = build_zip(&[
        ("META-INF/manifest.xml", enc_manifest),
        ("content.xml", b"ciphertext"),
    ]);
    let err = parse_word_document(
        &enc_odt,
        WordFormat::Odt,
        ExpansionLimits::default(),
        None,
        None,
        &default_work(),
    )
    .expect_err("encrypted odt must fail");
    assert!(matches!(
        &err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            detail,
            ..
        } if detail.contains("encrypted")
    ));

    let xxe_odt = build_zip(&[(
        "content.xml",
        b"<?xml version=\"1.0\"?><!DOCTYPE x><office:document-content/>",
    )]);
    let err = parse_word_document(
        &xxe_odt,
        WordFormat::Odt,
        ExpansionLimits::default(),
        None,
        None,
        &default_work(),
    )
    .expect_err("xxe odt must fail");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        }
    ));
}

#[test]
fn word_odt_rejects_repeated_large_cell_amplification_before_table_flush() {
    let payload = "X".repeat(1_024);
    let content = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content
  xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
  xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"
  xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0">
  <office:body>
    <office:text>
      <table:table>
        <table:table-row>
          <table:table-cell table:number-columns-repeated="64"><text:p>{payload}</text:p></table:table-cell>
        </table:table-row>
      </table:table>
    </office:text>
  </office:body>
</office:document-content>"#
    );
    let odt_bytes = build_zip(&[
        ("mimetype", b"application/vnd.oasis.opendocument.text"),
        ("content.xml", content.as_bytes()),
    ]);
    let tight = ExpansionLimits {
        max_total_bytes: 16_384,
        max_member_bytes: 16_384,
        max_ratio: 0,
        ..ExpansionLimits::default()
    };
    let err = parse_word_document(
        &odt_bytes,
        WordFormat::Odt,
        tight,
        None,
        None,
        &default_work(),
    )
    .expect_err("repeated large ODT cell must fail closed before pre-flush amplification");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));
}

#[test]
fn word_format_validation_and_projections_reject_incompatible_formats() {
    assert_eq!(
        WordFormat::from_content_type(DOCX_CONTENT_TYPE),
        Some(WordFormat::Docx)
    );
    assert_eq!(
        WordFormat::from_content_type(DOC_CONTENT_TYPE),
        Some(WordFormat::Doc)
    );
    assert_eq!(
        WordFormat::from_content_type(ODT_CONTENT_TYPE),
        Some(WordFormat::Odt)
    );
    assert_eq!(
        WordFormat::from_content_type(RTF_CONTENT_TYPE),
        Some(WordFormat::Rtf)
    );
    assert_eq!(
        WordFormat::from_content_type(TEXT_RTF_CONTENT_TYPE),
        Some(WordFormat::Rtf)
    );
    assert_eq!(WordFormat::from_content_type("text/plain"), None);
    assert_eq!(WordFormat::Docx.content_type(), DOCX_CONTENT_TYPE);
    assert_eq!(WordFormat::Doc.content_type(), DOC_CONTENT_TYPE);
    assert_eq!(WordFormat::Odt.content_type(), ODT_CONTENT_TYPE);
    assert_eq!(WordFormat::Rtf.content_type(), RTF_CONTENT_TYPE);

    let rtf = br"{\rtf1\ansi\pard Hello\par\trowd\intbl A\cell B\cell\row}";
    let parsed = parse_word_document(
        rtf,
        WordFormat::Rtf,
        ExpansionLimits::default(),
        None,
        None,
        &default_work(),
    )
    .expect("parse rtf");

    let empty_fields = BTreeMap::new();
    let ok_formats = ConvertFormats {
        markdown: Some(true),
        text: Some(true),
        tables: Some(true),
        metadata: Some(true),
        ..ConvertFormats::default()
    };
    let result = word_convert_result(
        &parsed,
        ok_formats,
        &empty_fields,
        None,
        u64::try_from(rtf.len()).expect("len"),
    )
    .expect("convert projection");
    assert_eq!(result.content_type, RTF_CONTENT_TYPE);
    assert!(result.markdown.is_some());
    assert!(result.text.is_some());
    assert_eq!(result.tables.as_ref().map(Vec::len), Some(1));
    assert!(result.metadata.is_some());

    let bad_html = ConvertFormats {
        markdown: Some(true),
        html: Some(HtmlKind::Raw),
        ..ConvertFormats::default()
    };
    let err = validate_word_convert_formats(DOCX_CONTENT_TYPE, bad_html, &empty_fields)
        .expect_err("html must be refused");
    assert!(matches!(
        err,
        ConvertError::Unsupported {
            reason: ConvertUnsupportedReason::IncompatibleFormats,
            ..
        }
    ));

    let bad_ocr = ConvertFormats {
        ocr: Some(true),
        ..ConvertFormats::default()
    };
    let err = validate_word_convert_formats(DOCX_CONTENT_TYPE, bad_ocr, &empty_fields)
        .expect_err("ocr must be refused");
    assert!(matches!(
        err,
        ConvertError::Unsupported {
            reason: ConvertUnsupportedReason::OcrAssetsUnavailable,
            ..
        }
    ));

    let page_req = FormatsRequest {
        markdown: Some(MarkdownFormat::Asked(Asked)),
        tables: Some(Asked),
        ..FormatsRequest::default()
    };
    let page_formats =
        word_page_formats(&parsed, &page_req, "https://example.com/report.rtf").expect("page");
    assert!(page_formats.markdown.is_some());
    assert_eq!(page_formats.tables.as_ref().map(Vec::len), Some(1));
}

#[test]
fn word_shared_expansion_budget_persists_across_nested_document_parse() {
    let rtf = br"{\rtf1\ansi Hello world}";
    let limits = ExpansionLimits {
        max_total_bytes: 32,
        max_ratio: 0,
        ..ExpansionLimits::default()
    };
    let mut budget = ExpansionBudget::new(limits, 32);
    budget.reserve_bytes(20).expect("prior container usage");

    let err = parse_word_document_with_budget(
        rtf,
        WordFormat::Rtf,
        &mut budget,
        None,
        None,
        &default_work(),
    )
    .expect_err("remaining 12 bytes cannot fit 24-byte rtf");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));
}
