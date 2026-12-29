mod xml_tests;

use std::collections::BTreeMap;

use encoding_rs::WINDOWS_1252;
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::convert::{
    ConvertEncodingSource, ConvertFormats, ConvertInvalidReason, ConvertUnsupportedReason,
    DocumentTextStatus,
};
use goodfetch_protocol::page::{
    Asked, FormatsRequest, HtmlFormat, HtmlKind, HtmlOptions, MarkdownFormat, TablesFormat,
};
use serde_json::{Value, json};

use super::*;
use crate::bounded_io::{ExpansionBudget, ExpansionLimits};

pub(super) fn feed_budget(input_len: usize) -> ExpansionBudget {
    ExpansionBudget::new(default_feed_limits(), input_len)
}

#[test]
fn csv_quoted_delimiters_multiline_cells_and_escaped_quotes() {
    let raw = b"id,title,notes\r\n1,\"Alpha, Beta\",\"Line 1\nLine 2 with \"\"quotes\"\"\"\r\n2,\"Pipe | Cell\",\"Line A\r\nLine B\"\r\n";
    let mut budget = feed_budget(raw.len());
    let work = CountedWork::default();

    let doc = parse_csv_feed(raw, &CsvOptions::csv(), &mut budget, &work).expect("valid CSV");
    assert_eq!(doc.kind, FeedKind::Csv);
    assert_eq!(doc.content_type, CSV_CONTENT_TYPE);
    assert_eq!(doc.encoding.name, "UTF-8");
    assert_eq!(doc.encoding.source, ConvertEncodingSource::Utf8);
    assert_eq!(doc.columns, vec!["id", "title", "notes"]);
    assert_eq!(doc.records.len(), 2);

    assert_eq!(doc.records[0].source_order, 0);
    assert_eq!(doc.records[0].occurrence_index, 1);
    assert_eq!(doc.records[0].fields["title"], json!("Alpha, Beta"));
    assert_eq!(
        doc.records[0].fields["notes"],
        json!("Line 1\nLine 2 with \"quotes\"")
    );

    assert_eq!(doc.records[1].source_order, 1);
    assert_eq!(doc.records[1].occurrence_index, 2);
    assert_eq!(doc.records[1].fields["title"], json!("Pipe | Cell"));
    assert_eq!(doc.records[1].fields["notes"], json!("Line A\r\nLine B"));

    assert_eq!(doc.tables.len(), 1);
    assert_eq!(
        doc.tables[0].header_rows,
        vec![vec!["id", "title", "notes"]]
    );
    assert_eq!(doc.tables[0].body_rows.len(), 2);

    // GFM pipe table escapes pipes and embedded newlines so table rows stay intact.
    assert!(doc.markdown.contains("Pipe \\| Cell"));
    assert!(doc.markdown.contains("Line 1<br>Line 2 with \"quotes\""));
    assert!(doc.markdown.contains("Line A<br>Line B"));
    assert!(doc.text.contains("Alpha, Beta"));

    assert_eq!(work.read(Row::PageDocumentParses), 1);
    assert_eq!(work.read(Row::PageParses), 0);
}

#[test]
fn csv_adjacent_identical_rows_keep_distinct_occurrence_identity() {
    let raw = b"sku,qty\nWIDGET-1,5\nWIDGET-1,5\nWIDGET-1,5\n";
    let mut budget = feed_budget(raw.len());
    let work = CountedWork::default();

    let doc = parse_csv_feed(raw, &CsvOptions::csv(), &mut budget, &work).expect("valid CSV");
    assert_eq!(doc.records.len(), 3);

    for (idx, record) in doc.records.iter().enumerate() {
        let expected_order = u64::try_from(idx).expect("small index");
        assert_eq!(record.source_order, expected_order);
        assert_eq!(record.occurrence_index, expected_order + 1);
        assert_eq!(record.node_path, None);
        assert_eq!(record.fields["sku"], json!("WIDGET-1"));
        assert_eq!(record.fields["qty"], json!("5"));

        let staged = record.to_dataset_object();
        assert_eq!(staged["occurrence_index"], json!(expected_order + 1));
        assert_eq!(staged["source_order"], json!(expected_order));
        assert_eq!(staged["fields"]["sku"], json!("WIDGET-1"));
    }
}

#[test]
fn csv_header_dedup_blank_headers_and_positional_fallback() {
    let raw = b"id,,id,id_2\n1,a,2,3,extra\n4,b\n";
    let mut budget = feed_budget(raw.len());
    let work = CountedWork::default();

    let doc = parse_csv_feed(raw, &CsvOptions::csv(), &mut budget, &work).expect("flexible CSV");
    assert_eq!(doc.columns, vec!["id", "col_2", "id_2", "id_2_2", "col_5"]);
    assert_eq!(doc.records.len(), 2);

    assert_eq!(doc.records[0].fields["id"], json!("1"));
    assert_eq!(doc.records[0].fields["col_2"], json!("a"));
    assert_eq!(doc.records[0].fields["id_2"], json!("2"));
    assert_eq!(doc.records[0].fields["id_2_2"], json!("3"));
    assert_eq!(doc.records[0].fields["col_5"], json!("extra"));

    // Short row keeps deterministic null for absent trailing columns.
    assert_eq!(doc.records[1].fields["id"], json!("4"));
    assert_eq!(doc.records[1].fields["col_2"], json!("b"));
    assert_eq!(doc.records[1].fields["id_2"], Value::Null);
    assert_eq!(doc.tables[0].body_rows[1].len(), 5);

    // Positional mode treats every row as data with 1-based positional column names.
    let positional_raw = b"10,20\n30,40\n";
    let mut pos_budget = feed_budget(positional_raw.len());
    let pos_opts = CsvOptions {
        header_mode: CsvHeaderMode::Positional,
        ..CsvOptions::csv()
    };
    let pos_doc =
        parse_csv_feed(positional_raw, &pos_opts, &mut pos_budget, &work).expect("positional CSV");
    assert_eq!(pos_doc.columns, vec!["col_1", "col_2"]);
    assert_eq!(pos_doc.records.len(), 2);
    assert_eq!(pos_doc.records[0].fields["col_1"], json!("10"));
    assert_eq!(pos_doc.records[1].fields["col_2"], json!("40"));
    assert_eq!(pos_doc.tables[0].header_rows.len(), 0);
    assert_eq!(pos_doc.tables[0].body_rows.len(), 2);
}

#[test]
fn tsv_utf8_bom_and_empty_csv_inputs_parse_cleanly() {
    let tsv = b"key\tval\nalpha\t\"hello\tworld\nsecond\"\n";
    let mut budget = feed_budget(tsv.len());
    let work = CountedWork::default();
    let doc = parse_csv_feed(tsv, &CsvOptions::tsv(), &mut budget, &work).expect("valid TSV");
    assert_eq!(doc.kind, FeedKind::Tsv);
    assert_eq!(doc.content_type, TSV_CONTENT_TYPE);
    assert_eq!(doc.records.len(), 1);
    assert_eq!(doc.records[0].fields["val"], json!("hello\tworld\nsecond"));

    let bom_csv = b"\xEF\xBB\xBFname,val\nalpha,1\n";
    let mut b_bom = feed_budget(bom_csv.len());
    let doc_bom =
        parse_csv_feed(bom_csv, &CsvOptions::csv(), &mut b_bom, &work).expect("UTF-8 BOM CSV");
    assert_eq!(doc_bom.encoding.name, "UTF-8");
    assert_eq!(doc_bom.encoding.source, ConvertEncodingSource::Bom);
    assert_eq!(doc_bom.columns, vec!["name", "val"]);
    assert_eq!(doc_bom.records[0].fields["name"], json!("alpha"));

    let empty = b"";
    let mut empty_budget = feed_budget(0);
    let empty_doc =
        parse_csv_feed(empty, &CsvOptions::csv(), &mut empty_budget, &work).expect("empty CSV");
    assert_eq!(empty_doc.records.len(), 0);
    assert_eq!(empty_doc.tables.len(), 0);
    assert_eq!(empty_doc.markdown, "");
    assert_eq!(empty_doc.text, "");
}

#[test]
fn csv_supports_windows_1252_shift_jis_utf16_bom_and_refuses_guessing() {
    let work = CountedWork::default();

    // Windows-1252: "name,city\npassé,München\n" -> é = 0xE9, ü = 0xFC
    let win1252 = b"name,city\npass\xE9,M\xFCnchen\n";
    let mut b1 = feed_budget(win1252.len());
    let unresolved = parse_csv_feed(win1252, &CsvOptions::csv(), &mut b1, &work)
        .expect_err("undeclared non-UTF-8 must not guess");
    assert!(matches!(
        unresolved,
        ConvertError::EncodingUnresolved { .. }
    ));

    let mut b2 = feed_budget(win1252.len());
    let forced_opts = CsvOptions {
        forced_encoding: Some(WINDOWS_1252),
        ..CsvOptions::csv()
    };
    let doc_w1252 =
        parse_csv_feed(win1252, &forced_opts, &mut b2, &work).expect("forced windows-1252");
    assert_eq!(doc_w1252.encoding.name, "windows-1252");
    assert_eq!(doc_w1252.encoding.source, ConvertEncodingSource::Forced);
    assert_eq!(doc_w1252.records[0].fields["name"], json!("passé"));
    assert_eq!(doc_w1252.records[0].fields["city"], json!("München"));

    // Shift_JIS: "k,v\n1,東京\n" (東 = 0x93 0x8C, 京 = 0x8B 0x9E)
    let sjis = b"k,v\n1,\x93\x8C\x8B\x9E\n";
    let mut b3 = feed_budget(sjis.len());
    let sjis_opts = CsvOptions {
        declared_charset: Some("shift_jis"),
        ..CsvOptions::csv()
    };
    let doc_sjis = parse_csv_feed(sjis, &sjis_opts, &mut b3, &work).expect("header Shift_JIS");
    assert_eq!(doc_sjis.encoding.name, "Shift_JIS");
    assert_eq!(doc_sjis.encoding.source, ConvertEncodingSource::Header);
    assert_eq!(doc_sjis.records[0].fields["v"], json!("東京"));

    // UTF-16LE with BOM
    let mut utf16 = vec![0xFF, 0xFE];
    for unit in "a,b\n1,€\n".encode_utf16() {
        utf16.extend_from_slice(&unit.to_le_bytes());
    }
    let mut b4 = feed_budget(utf16.len());
    let doc_utf16 =
        parse_csv_feed(&utf16, &CsvOptions::csv(), &mut b4, &work).expect("UTF-16LE BOM");
    assert_eq!(doc_utf16.encoding.name, "UTF-16LE");
    assert_eq!(doc_utf16.encoding.source, ConvertEncodingSource::Bom);
    assert_eq!(doc_utf16.records[0].fields["b"], json!("€"));
}

#[test]
fn csv_rejects_malformed_quotes_strict_columns_and_budget_overflow() {
    let work = CountedWork::default();

    for malformed in [
        b"a,b\n1,\"unclosed\n2,3".as_slice(),
        b"a,b\n1,foo\"bar\n".as_slice(),
        b"a,b\n\"hello\"trailing,2\n".as_slice(),
    ] {
        let mut budget = feed_budget(malformed.len());
        let err = parse_csv_feed(malformed, &CsvOptions::csv(), &mut budget, &work)
            .expect_err("malformed CSV quotes must fail");
        assert!(matches!(
            err,
            ConvertError::Invalid {
                reason: ConvertInvalidReason::UnreadableDocument,
                ..
            }
        ));
    }

    // Strict column mode rejects ragged row.
    let ragged = b"a,b\n1,2,3\n";
    let mut b_strict = feed_budget(ragged.len());
    let strict_opts = CsvOptions {
        strict_columns: true,
        ..CsvOptions::csv()
    };
    let err = parse_csv_feed(ragged, &strict_opts, &mut b_strict, &work)
        .expect_err("strict columns rejects ragged row");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        }
    ));

    // Entry limit exceeded on too many rows.
    let many_rows = b"a\n1\n2\n3\n4\n";
    let mut b_entries = ExpansionBudget::new(
        ExpansionLimits {
            max_entries: 3,
            ..default_feed_limits()
        },
        many_rows.len(),
    );
    let err = parse_csv_feed(many_rows, &CsvOptions::csv(), &mut b_entries, &work)
        .expect_err("max_entries exceeded");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));

    // Byte / per-member limit exceeded on huge cell.
    let huge_cell = format!("a\n{}\n", "x".repeat(128));
    let mut b_cell = ExpansionBudget::new(
        ExpansionLimits {
            max_member_bytes: 64,
            ..default_feed_limits()
        },
        huge_cell.len(),
    );
    let err = parse_csv_feed(huge_cell.as_bytes(), &CsvOptions::csv(), &mut b_cell, &work)
        .expect_err("per-member cell limit exceeded");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));
}

#[test]
fn parse_feed_dispatch_and_convert_or_page_format_projections() {
    let work = CountedWork::default();
    let csv = b"k,v\n1,hello\n";
    let mut budget = feed_budget(csv.len());

    let parsed = parse_feed(
        csv,
        CSV_CONTENT_TYPE,
        &FeedParseOptions::default(),
        &mut budget,
        &work,
    )
    .expect("parse_feed CSV");
    assert_eq!(parsed.kind, FeedKind::Csv);
    assert!(parsed.kind.is_delimited());
    assert!(!parsed.kind.is_xml());
    assert_eq!(parsed.kind.canonical_content_type(), CSV_CONTENT_TYPE);

    // Unsupported MIME type refused cleanly.
    let mut b_unsup = feed_budget(4);
    let err = parse_feed(
        b"data",
        "application/octet-stream",
        &FeedParseOptions::default(),
        &mut b_unsup,
        &work,
    )
    .expect_err("unsupported content type");
    assert!(matches!(
        err,
        ConvertError::Unsupported {
            reason: ConvertUnsupportedReason::UnsupportedContentType,
            ..
        }
    ));

    // Offline ConvertResult projection (zero Dataset created)
    let doc = crate::parse_document(
        csv,
        CSV_CONTENT_TYPE,
        &crate::DocumentParseOptions::default(),
        &CountedWork::default(),
    )
    .expect("parse csv via ParsedDocument");
    let formats = ConvertFormats {
        markdown: Some(true),
        text: Some(true),
        tables: Some(true),
        metadata: Some(true),
        ..ConvertFormats::default()
    };
    let res = crate::document_convert_result(
        &doc,
        formats,
        &BTreeMap::new(),
        None,
        u64::try_from(csv.len()).expect("len"),
    )
    .expect("convert projection");
    assert_eq!(res.content_type, CSV_CONTENT_TYPE);
    assert_eq!(res.encoding.as_deref(), Some("UTF-8"));
    assert_eq!(res.text_status, Some(DocumentTextStatus::Present));
    assert!(res.markdown.is_some());
    assert!(res.text.is_some());
    assert_eq!(res.tables.as_ref().map(Vec::len), Some(1));
    assert!(res.metadata.is_some());
    assert!(res.html.is_none());

    // Incompatible HTML/DOM and OCR formats refused explicitly.
    let bad_html = ConvertFormats {
        markdown: Some(true),
        html: Some(HtmlKind::Raw),
        ..ConvertFormats::default()
    };
    assert!(matches!(
        crate::validate_document_convert_formats(CSV_CONTENT_TYPE, bad_html, &BTreeMap::new()),
        Err(ConvertError::Unsupported {
            reason: ConvertUnsupportedReason::IncompatibleFormats,
            ..
        })
    ));

    let bad_ocr = ConvertFormats {
        ocr: Some(true),
        ..ConvertFormats::default()
    };
    assert!(matches!(
        crate::validate_document_convert_formats(CSV_CONTENT_TYPE, bad_ocr, &BTreeMap::new()),
        Err(ConvertError::Unsupported {
            reason: ConvertUnsupportedReason::OcrAssetsUnavailable,
            ..
        })
    ));

    // `page.formats` projection and incompatibility checks
    let page_req = FormatsRequest {
        markdown: Some(MarkdownFormat::Asked(Asked)),
        text: Some(Asked),
        tables: Some(TablesFormat::Asked(Asked)),
        metadata: Some(Asked),
        html: None,
        links: None,
        images: None,
        media: None,
        contacts: None,
        passages: None,
        per_page_markdown: None,
        layout: None,
        ocr: None,
    };
    let page_answer = crate::document_page_formats(&doc, &page_req, "https://example.com/data.csv")
        .expect("page.formats projection");
    assert_eq!(page_answer.url, "https://example.com/data.csv");
    assert!(page_answer.markdown.is_some());
    assert_eq!(page_answer.tables.as_ref().map(Vec::len), Some(1));

    let bad_page_req = FormatsRequest {
        html: Some(HtmlFormat::Options(HtmlOptions {
            kind: HtmlKind::Raw,
        })),
        ..page_req
    };
    assert!(matches!(
        crate::validate_document_page_formats(CSV_CONTENT_TYPE, &bad_page_req, None, None),
        Err(ConvertError::Unsupported {
            reason: ConvertUnsupportedReason::IncompatibleFormats,
            ..
        })
    ));

    // Non-feed XML media types must not match FeedKind::from_content_type.
    for excluded in [
        "image/svg+xml",
        "application/xhtml+xml",
        "application/mathml+xml",
        "application/vnd.google-earth.kml+xml",
        "application/vnd.ms-excel+xml",
        "text/vnd.example+xml",
    ] {
        assert_eq!(
            FeedKind::from_content_type(excluded),
            None,
            "{excluded} must be excluded"
        );
    }
    assert_eq!(
        FeedKind::from_content_type("application/sitemap+xml"),
        Some(FeedKind::XmlGeneric)
    );
}

#[test]
fn csv_refuses_ragged_oom_bombs_and_unifies_late_wide_schema() {
    let work = CountedWork::default();

    // 1. Wide-header + narrow-rows OOM bomb: 4,096 header cols x 300 1-col rows (> MAX_CSV_CELLS).
    let mut wide_header_bomb = String::with_capacity(6_000);
    wide_header_bomb.push_str(&",".repeat(4_095));
    wide_header_bomb.push('\n');
    for _ in 0..300 {
        wide_header_bomb.push_str("x\n");
    }
    let mut b_wide = feed_budget(wide_header_bomb.len());
    let err = parse_csv_feed(
        wide_header_bomb.as_bytes(),
        &CsvOptions::csv(),
        &mut b_wide,
        &work,
    )
    .expect_err("wide-header + narrow-rows bomb must fail with LimitExceeded");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));

    // 2. Narrow-header + late-wide-row OOM bomb: 1-col header + 300 1-col rows + 1 trailing 4,096-col row.
    let mut late_wide_bomb = String::with_capacity(6_000);
    late_wide_bomb.push_str("a\n");
    for _ in 0..300 {
        late_wide_bomb.push_str("x\n");
    }
    late_wide_bomb.push_str(&",".repeat(4_095));
    late_wide_bomb.push('\n');
    let mut b_late = feed_budget(late_wide_bomb.len());
    let err = parse_csv_feed(
        late_wide_bomb.as_bytes(),
        &CsvOptions::csv(),
        &mut b_late,
        &work,
    )
    .expect_err("narrow-header + late-wide-row bomb must fail with LimitExceeded");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));

    // 3. Sub-MAX_CSV_CELLS ragged expansion (4,096 cols x 200 rows = 819,200 cells) stopped by byte budget.
    let mut budget_bomb = String::with_capacity(5_000);
    budget_bomb.push_str(&",".repeat(4_095));
    budget_bomb.push('\n');
    for _ in 0..200 {
        budget_bomb.push_str("x\n");
    }
    let mut b_mem = feed_budget(budget_bomb.len());
    let err = parse_csv_feed(
        budget_bomb.as_bytes(),
        &CsvOptions::csv(),
        &mut b_mem,
        &work,
    )
    .expect_err("sub-MAX_CSV_CELLS ragged expansion must fail byte budget");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));

    // 4. Late wide row unifies record schema for earlier short rows too.
    let ragged = b"a,b\n1\n2,3,4\n";
    let mut b_ragged = feed_budget(ragged.len());
    let doc = parse_csv_feed(ragged, &CsvOptions::csv(), &mut b_ragged, &work)
        .expect("small ragged CSV parses cleanly");
    assert_eq!(doc.columns, vec!["a", "b", "col_3"]);
    assert_eq!(doc.records.len(), 2);
    assert_eq!(doc.records[0].fields.get("a"), Some(&json!("1")));
    assert_eq!(doc.records[0].fields.get("b"), Some(&Value::Null));
    assert_eq!(doc.records[0].fields.get("col_3"), Some(&Value::Null));
    assert_eq!(doc.records[1].fields.get("col_3"), Some(&json!("4")));
    assert_eq!(doc.tables[0].body_rows[0], vec!["1", "", ""]);
    assert_eq!(doc.tables[0].body_rows[1], vec!["2", "3", "4"]);
}
