mod fixtures;
mod security_regressions;

use std::collections::BTreeMap;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::convert::{
    ConvertFormats, ConvertInvalidReason, ConvertUnsupportedReason, DocumentOmissionReason,
    DocumentPageStatus, DocumentTextStatus,
};
use goodfetch_protocol::page::{Asked, FormatsRequest, HtmlFormat, HtmlKind, MarkdownFormat};

use self::fixtures::{
    biff_bof, biff_boolerr, biff_boundsheet, biff_eof, biff_formula_num, biff_formula_str,
    biff_label, biff_labelsst, biff_mulrk, biff_number, biff_rec, biff_rk, build_xls_cfb, rk_float,
    rk_int, sample_pptx_bytes, sample_xlsx_bytes,
};
use super::*;
use crate::bounded_io::ExpansionLimits;
use crate::test_fixtures::build_zip;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum DocumentKind {
    Workbook,
    Presentation,
}

impl SpreadsheetFormat {
    pub(super) const fn kind(self) -> DocumentKind {
        match self {
            Self::Xlsx | Self::Xls | Self::Ods => DocumentKind::Workbook,
            Self::Pptx | Self::Odp => DocumentKind::Presentation,
        }
    }
}

pub(super) fn is_spreadsheet_content_type(essence: &str) -> bool {
    SpreadsheetFormat::from_content_type(essence).is_some()
}

impl ParsedSpreadsheet {
    pub(super) const fn format(&self) -> SpreadsheetFormat {
        self.format
    }

    pub(super) fn sections(&self) -> &[ParsedSection] {
        &self.sections
    }

    pub(super) fn metadata(&self) -> &Metadata {
        &self.metadata
    }
}

pub(super) fn parse_spreadsheet_document(
    bytes: &[u8],
    content_type: &str,
    work: &CountedWork,
) -> Result<ParsedSpreadsheet, ConvertError> {
    parse_spreadsheet_document_with_limits(
        bytes,
        content_type,
        ExpansionLimits::default(),
        SheetLimits::default(),
        work,
    )
}

pub(super) fn parse_spreadsheet_document_with_limits(
    bytes: &[u8],
    content_type: &str,
    expansion_limits: ExpansionLimits,
    sheet_limits: SheetLimits,
    work: &CountedWork,
) -> Result<ParsedSpreadsheet, ConvertError> {
    let mut budget = ExpansionBudget::new(expansion_limits, bytes.len());
    parse_spreadsheet_document_with_budget(bytes, content_type, &mut budget, sheet_limits, work)
}

#[test]
fn xlsx_preserves_sheet_order_empty_cells_cached_formulas_and_single_parse() {
    let bytes = sample_xlsx_bytes();
    let work = CountedWork::default();
    let parsed = parse_spreadsheet_document(&bytes, XLSX_CONTENT_TYPE, &work).expect("valid xlsx");

    assert_eq!(work.read(Row::PageDocumentParses), 1);
    assert_eq!(work.read(Row::PageParses), 0);
    assert_eq!(parsed.format(), SpreadsheetFormat::Xlsx);
    assert_eq!(parsed.format().kind(), DocumentKind::Workbook);
    assert!(is_spreadsheet_content_type(XLSX_CONTENT_TYPE));
    assert!(!is_spreadsheet_content_type("application/pdf"));
    assert_eq!(parsed.text_status(), DocumentTextStatus::Present);
    assert_eq!(parsed.omissions(), []);
    assert_eq!(
        parsed.metadata().title.as_deref(),
        Some("Quarterly Metrics")
    );
    assert_eq!(
        parsed.metadata().meta.get("author").map(String::as_str),
        Some("Analyst")
    );

    let titles: Vec<&str> = parsed.sections().iter().map(|s| s.title.as_str()).collect();
    assert_eq!(titles, vec!["Summary", "Details"]);

    let summary_table = &parsed.tables()[0];
    assert_eq!(summary_table.caption.as_deref(), Some("Summary"));
    assert_eq!(summary_table.header_rows, vec![vec!["Item", "", "Total"]]);
    assert_eq!(
        summary_table.body_rows,
        vec![
            vec!["Widget", "", "42"],
            vec!["", "", ""],
            vec!["Flag", "TRUE", "OK | Done"],
        ]
    );

    assert!(parsed.combined_markdown().contains("## Summary"));
    assert!(parsed.combined_markdown().contains("| Widget |  | 42 |"));
    assert!(parsed.combined_markdown().contains("OK \\| Done"));
    assert!(parsed.combined_text().contains("Widget\t\t42"));

    let details_pos = parsed
        .combined_markdown()
        .find("## Details")
        .expect("Details heading");
    let summary_pos = parsed
        .combined_markdown()
        .find("## Summary")
        .expect("Summary heading");
    assert!(summary_pos < details_pos);
}

#[test]
fn xlsx_sparse_sheet_distant_cells_refused_before_dense_allocation() {
    let workbook = r#"<?xml version="1.0"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"
          xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets><sheet name="Bomb" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#;
    let rels = r#"<?xml version="1.0"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
</Relationships>"#;
    let sparse_sheet = r#"<?xml version="1.0"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="A1" t="inlineStr"><is><t>top-left</t></is></c></row>
    <row r="1048576"><c r="XFD1048576" t="inlineStr"><is><t>bottom-right</t></is></c></row>
  </sheetData>
</worksheet>"#;
    let bytes = build_zip(&[
        ("xl/workbook.xml", workbook.as_bytes()),
        ("xl/_rels/workbook.xml.rels", rels.as_bytes()),
        ("xl/worksheets/sheet1.xml", sparse_sheet.as_bytes()),
    ]);

    let work = CountedWork::default();
    let err = parse_spreadsheet_document(&bytes, XLSX_CONTENT_TYPE, &work)
        .expect_err("A1 + XFD1048576 implied area must be refused");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));
}

#[test]
fn xlsx_missing_and_macro_sheets_produce_explicit_unshifted_omissions() {
    let workbook = r#"<?xml version="1.0"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"
          xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
    <sheet name="First" sheetId="1" r:id="rId1"/>
    <sheet name="Missing" sheetId="2" r:id="rId2"/>
    <sheet name="Macro" sheetId="3" r:id="rId3"/>
    <sheet name="Last" sheetId="4" r:id="rId4"/>
  </sheets>
</workbook>"#;
    let rels = r#"<?xml version="1.0"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/missing.xml"/>
  <Relationship Id="rId3" Type="http://schemas.microsoft.com/office/2006/relationships/xlMacrosheet" Target="macrosheets/sheet1.xml"/>
  <Relationship Id="rId4" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet4.xml"/>
</Relationships>"#;
    let ok_sheet = r#"<?xml version="1.0"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>ok</t></is></c></row></sheetData>
</worksheet>"#;
    let bytes = build_zip(&[
        ("xl/workbook.xml", workbook.as_bytes()),
        ("xl/_rels/workbook.xml.rels", rels.as_bytes()),
        ("xl/worksheets/sheet1.xml", ok_sheet.as_bytes()),
        ("xl/worksheets/sheet4.xml", ok_sheet.as_bytes()),
    ]);

    let parsed = parse_spreadsheet_document(&bytes, XLSX_CONTENT_TYPE, &CountedWork::default())
        .expect("partial workbook succeeds with explicit omissions");
    let pages = parsed.project_pages(true);
    assert_eq!(pages.len(), 4);
    assert_eq!(pages[0].page, 1);
    assert_eq!(pages[0].status, DocumentPageStatus::Text);
    assert_eq!(pages[1].page, 2);
    assert_eq!(pages[1].status, DocumentPageStatus::Unreadable);
    assert_eq!(pages[2].page, 3);
    assert_eq!(pages[2].status, DocumentPageStatus::Unreadable);
    assert_eq!(pages[3].page, 4);
    assert_eq!(pages[3].status, DocumentPageStatus::Text);
    assert_eq!(parsed.omissions().len(), 2);
    assert_eq!(parsed.omissions()[0].page, Some(2));
    assert_eq!(parsed.omissions()[1].page, Some(3));
}

#[test]
fn ods_honors_repeats_empty_cells_trailing_padding_and_cached_values() {
    let content = r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content
    xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
    xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0"
    xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
  <office:body>
    <office:spreadsheet>
      <table:table table:name="Budget">
        <table:table-header-rows>
          <table:table-row>
            <table:table-cell><text:p>Dept</text:p></table:table-cell>
            <table:table-cell table:number-columns-repeated="1"/>
            <table:table-cell><text:p>Amount</text:p></table:table-cell>
          </table:table-row>
        </table:table-header-rows>
        <table:table-row table:number-rows-repeated="2">
          <table:table-cell><text:p>R&amp;D</text:p></table:table-cell>
          <table:table-cell/>
          <table:table-cell table:formula="of:=1+1" office:value="99"><text:p>99</text:p></table:table-cell>
        </table:table-row>
        <table:table-row table:number-rows-repeated="1048570">
          <table:table-cell table:number-columns-repeated="1024"/>
        </table:table-row>
      </table:table>
      <table:table table:name="BlankSheet"/>
    </office:spreadsheet>
  </office:body>
</office:document-content>"#;
    let bytes = build_zip(&[("content.xml", content.as_bytes())]);
    let work = CountedWork::default();
    let parsed = parse_spreadsheet_document(&bytes, ODS_CONTENT_TYPE, &work).expect("valid ods");

    assert_eq!(parsed.format(), SpreadsheetFormat::Ods);
    assert_eq!(parsed.format().kind(), DocumentKind::Workbook);
    assert_eq!(work.read(Row::PageDocumentParses), 1);
    assert_eq!(parsed.sections().len(), 2);
    assert_eq!(parsed.sections()[0].title, "Budget");
    assert_eq!(parsed.sections()[1].status, DocumentPageStatus::Blank);
    assert_eq!(
        parsed.omissions()[0].reason,
        DocumentOmissionReason::BlankPage
    );

    let table = &parsed.tables()[0];
    assert_eq!(table.header_rows, vec![vec!["Dept", "", "Amount"]]);
    assert_eq!(
        table.body_rows,
        vec![vec!["R&D", "", "99"], vec!["R&D", "", "99"]]
    );
}

#[test]
fn ods_huge_number_rows_repeated_refused_before_allocation() {
    let non_empty_bomb = r#"<?xml version="1.0"?>
<office:document-content
    xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
    xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0"
    xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
  <office:body><office:spreadsheet>
    <table:table table:name="Bomb">
      <table:table-row table:number-rows-repeated="500000">
        <table:table-cell><text:p>x</text:p></table:table-cell>
      </table:table-row>
    </table:table>
  </office:spreadsheet></office:body>
</office:document-content>"#;
    let bytes = build_zip(&[("content.xml", non_empty_bomb.as_bytes())]);
    let err = parse_spreadsheet_document(&bytes, ODS_CONTENT_TYPE, &CountedWork::default())
        .expect_err("non-empty huge row repeat must be refused");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));

    let sparse_gap_bomb = r#"<?xml version="1.0"?>
<office:document-content
    xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
    xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0"
    xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
  <office:body><office:spreadsheet>
    <table:table table:name="Gap">
      <table:table-row><table:table-cell><text:p>A</text:p></table:table-cell></table:table-row>
      <table:table-row table:number-rows-repeated="500000"><table:table-cell/></table:table-row>
      <table:table-row><table:table-cell><text:p>B</text:p></table:table-cell></table:table-row>
    </table:table>
  </office:spreadsheet></office:body>
</office:document-content>"#;
    let bytes = build_zip(&[("content.xml", sparse_gap_bomb.as_bytes())]);
    let err = parse_spreadsheet_document(&bytes, ODS_CONTENT_TYPE, &CountedWork::default())
        .expect_err("distant populated cells via empty row repeat must be refused");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));
}

#[test]
fn xls_biff8_parses_sst_continue_rk_mulrk_formula_boolerr_and_empty_cells() {
    let mut sst_p1 = Vec::new();
    sst_p1.extend_from_slice(&2_u32.to_le_bytes());
    sst_p1.extend_from_slice(&2_u32.to_le_bytes());
    sst_p1.extend_from_slice(&6_u16.to_le_bytes());
    sst_p1.push(0x00);
    sst_p1.extend_from_slice(b"Header");
    sst_p1.extend_from_slice(&5_u16.to_le_bytes());
    sst_p1.push(0x00);
    sst_p1.extend_from_slice(b"Hi ");

    let mut sst_cont = Vec::new();
    sst_cont.push(0x01);
    for ch in "世界".encode_utf16() {
        sst_cont.extend_from_slice(&ch.to_le_bytes());
    }

    let mut sheet1 = Vec::new();
    sheet1.extend_from_slice(&biff_bof(0x0010));
    sheet1.extend_from_slice(&biff_labelsst(0, 0, 0));
    sheet1.extend_from_slice(&biff_label(0, 2, "Value"));
    sheet1.extend_from_slice(&biff_labelsst(1, 0, 1));
    sheet1.extend_from_slice(&biff_number(1, 2, 12.5));
    sheet1.extend_from_slice(&biff_rk(2, 0, rk_int(42, false)));
    sheet1.extend_from_slice(&biff_mulrk(
        2,
        1,
        &[rk_int(1234, true), rk_float(2.5, false)],
    ));
    sheet1.extend_from_slice(&biff_boolerr(3, 0, 1, 0));
    sheet1.extend_from_slice(&biff_boolerr(3, 1, 0x07, 1));
    sheet1.extend_from_slice(&biff_formula_num(3, 2, 77.0));
    sheet1.extend_from_slice(&biff_formula_str(4, 0, "cached-str"));
    sheet1.extend_from_slice(&biff_eof());

    let mut sheet2 = Vec::new();
    sheet2.extend_from_slice(&biff_bof(0x0010));
    sheet2.extend_from_slice(&biff_label(0, 0, "Second"));
    sheet2.extend_from_slice(&biff_eof());

    let bof_glob = biff_bof(0x0005);
    let sst_rec = biff_rec(0x00FC, &sst_p1);
    let cont_rec = biff_rec(0x003C, &sst_cont);
    let bs1_dummy = biff_boundsheet(0, 0x00, "Main");
    let bs2_dummy = biff_boundsheet(0, 0x00, "Notes");
    let eof_glob = biff_eof();

    let globals_len = bof_glob.len()
        + bs1_dummy.len()
        + bs2_dummy.len()
        + sst_rec.len()
        + cont_rec.len()
        + eof_glob.len();
    let s1_off = u32::try_from(globals_len).expect("offset fits u32");
    let s2_off = u32::try_from(globals_len + sheet1.len()).expect("offset fits u32");

    let mut workbook = Vec::new();
    workbook.extend_from_slice(&bof_glob);
    workbook.extend_from_slice(&biff_boundsheet(s1_off, 0x00, "Main"));
    workbook.extend_from_slice(&biff_boundsheet(s2_off, 0x00, "Notes"));
    workbook.extend_from_slice(&sst_rec);
    workbook.extend_from_slice(&cont_rec);
    workbook.extend_from_slice(&eof_glob);
    workbook.extend_from_slice(&sheet1);
    workbook.extend_from_slice(&sheet2);

    let bytes = build_xls_cfb("Workbook", &workbook);
    let work = CountedWork::default();
    let parsed = parse_spreadsheet_document(&bytes, XLS_CONTENT_TYPE, &work).expect("valid xls");

    assert_eq!(parsed.format(), SpreadsheetFormat::Xls);
    assert_eq!(parsed.format().kind(), DocumentKind::Workbook);
    assert_eq!(work.read(Row::PageDocumentParses), 1);
    assert_eq!(work.read(Row::PageParses), 0);
    assert_eq!(parsed.sections().len(), 2);
    assert_eq!(parsed.sections()[0].title, "Main");
    assert_eq!(parsed.sections()[1].title, "Notes");

    let t0 = &parsed.tables()[0];
    assert_eq!(t0.header_rows, vec![vec!["Header", "", "Value"]]);
    assert_eq!(
        t0.body_rows,
        vec![
            vec!["Hi 世界", "", "12.5"],
            vec!["42", "12.34", "2.5"],
            vec!["TRUE", "#DIV/0!", "77"],
            vec!["cached-str", "", ""],
        ]
    );
}

#[test]
fn xls_refuses_filepass_encrypted_sparse_dos_and_offset_cycles() {
    let mut enc = Vec::new();
    enc.extend_from_slice(&biff_bof(0x0005));
    enc.extend_from_slice(&biff_rec(0x002F, &[0x01, 0x00, 0x01, 0x00]));
    enc.extend_from_slice(&biff_eof());
    let enc_bytes = build_xls_cfb("Workbook", &enc);
    let err = parse_spreadsheet_document(&enc_bytes, XLS_CONTENT_TYPE, &CountedWork::default())
        .expect_err("FILEPASS must be refused");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        }
    ));

    let mut sparse_sheet = Vec::new();
    sparse_sheet.extend_from_slice(&biff_bof(0x0010));
    sparse_sheet.extend_from_slice(&biff_number(0, 0, 1.0));
    sparse_sheet.extend_from_slice(&biff_number(60_000, 100, 2.0));
    sparse_sheet.extend_from_slice(&biff_eof());

    let bof_glob = biff_bof(0x0005);
    let bs_dummy = biff_boundsheet(0, 0x00, "Sparse");
    let eof_glob = biff_eof();
    let off = u32::try_from(bof_glob.len() + bs_dummy.len() + eof_glob.len()).expect("off");
    let mut sparse_wb = Vec::new();
    sparse_wb.extend_from_slice(&bof_glob);
    sparse_wb.extend_from_slice(&biff_boundsheet(off, 0x00, "Sparse"));
    sparse_wb.extend_from_slice(&eof_glob);
    sparse_wb.extend_from_slice(&sparse_sheet);
    let sparse_bytes = build_xls_cfb("Workbook", &sparse_wb);
    let err = parse_spreadsheet_document(&sparse_bytes, XLS_CONTENT_TYPE, &CountedWork::default())
        .expect_err("sparse XLS sheet exceeding implied area must be refused");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));

    let mut ok_sheet = Vec::new();
    ok_sheet.extend_from_slice(&biff_bof(0x0010));
    ok_sheet.extend_from_slice(&biff_eof());
    let bs_a = biff_boundsheet(0, 0x00, "A");
    let bs_b = biff_boundsheet(0, 0x00, "B");
    let dup_off =
        u32::try_from(bof_glob.len() + bs_a.len() + bs_b.len() + eof_glob.len()).expect("off");
    let mut dup_wb = Vec::new();
    dup_wb.extend_from_slice(&bof_glob);
    dup_wb.extend_from_slice(&biff_boundsheet(dup_off, 0x00, "A"));
    dup_wb.extend_from_slice(&biff_boundsheet(dup_off, 0x00, "B"));
    dup_wb.extend_from_slice(&eof_glob);
    dup_wb.extend_from_slice(&ok_sheet);
    let dup_bytes = build_xls_cfb("Workbook", &dup_wb);
    let err = parse_spreadsheet_document(&dup_bytes, XLS_CONTENT_TYPE, &CountedWork::default())
        .expect_err("duplicate/cyclic BOUNDSHEET offset must be refused");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        }
    ));
}

#[test]
fn xls_cfb_preflight_rejects_fat_rho_cycle_before_opening() {
    let mut cfb_cycle = vec![0_u8; 512 * 5];
    cfb_cycle[0..8].copy_from_slice(b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1");
    cfb_cycle[26..28].copy_from_slice(&3_u16.to_le_bytes());
    cfb_cycle[28..30].copy_from_slice(&0xFFFE_u16.to_le_bytes());
    cfb_cycle[30..32].copy_from_slice(&9_u16.to_le_bytes());
    cfb_cycle[32..34].copy_from_slice(&6_u16.to_le_bytes());
    cfb_cycle[44..48].copy_from_slice(&1_u32.to_le_bytes());
    cfb_cycle[48..52].copy_from_slice(&1_u32.to_le_bytes());
    cfb_cycle[60..64].copy_from_slice(&0xFFFF_FFFE_u32.to_le_bytes());
    cfb_cycle[68..72].copy_from_slice(&0xFFFF_FFFE_u32.to_le_bytes());
    for i in 0..109 {
        let val = if i == 0 { 0_u32 } else { 0xFFFF_FFFF_u32 };
        cfb_cycle[76 + i * 4..80 + i * 4].copy_from_slice(&val.to_le_bytes());
    }
    let fat_base = 512;
    for i in 0..128 {
        let entry = match i {
            0 => 0xFFFF_FFFD_u32,
            1 => 0xFFFF_FFFE_u32,
            2 => 3_u32,
            3 => 2_u32,
            _ => 0xFFFF_FFFF_u32,
        };
        cfb_cycle[fat_base + i * 4..fat_base + (i + 1) * 4].copy_from_slice(&entry.to_le_bytes());
    }
    let err = parse_spreadsheet_document(&cfb_cycle, XLS_CONTENT_TYPE, &CountedWork::default())
        .expect_err("CFB FAT rho cycle must fail closed in O(N) preflight");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        }
    ));
}

#[test]
fn pptx_preserves_declared_slide_order_headings_tables_empty_cells_and_notes() {
    let bytes = sample_pptx_bytes();

    let work = CountedWork::default();
    let parsed = parse_spreadsheet_document(&bytes, PPTX_CONTENT_TYPE, &work).expect("valid pptx");
    assert_eq!(parsed.format(), SpreadsheetFormat::Pptx);
    assert_eq!(parsed.format().kind(), DocumentKind::Presentation);
    assert_eq!(work.read(Row::PageDocumentParses), 1);
    assert_eq!(parsed.sections().len(), 3);
    assert_eq!(parsed.sections()[0].title, "Architecture Overview");
    assert_eq!(
        parsed.sections()[0].headings,
        vec!["Architecture Overview", "Q4 Plan"]
    );
    assert_eq!(parsed.sections()[1].status, DocumentPageStatus::Blank);
    assert_eq!(parsed.sections()[2].index, 3);
    assert_eq!(parsed.sections()[2].title, "Closing");

    let table = &parsed.tables()[0];
    assert_eq!(table.header_rows, vec![vec!["Stage", "", "Owner"]]);
    assert_eq!(table.body_rows, vec![vec!["Build", "", "Core"]]);
    assert!(
        parsed
            .combined_markdown()
            .contains("Remember to mention latency budget.")
    );
}

#[test]
fn odp_preserves_slide_order_headings_tables_empty_cells_and_notes() {
    let content = r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content
    xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
    xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0"
    xmlns:presentation="urn:oasis:names:tc:opendocument:xmlns:presentation:1.0"
    xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0"
    xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
  <office:body>
    <office:presentation>
      <draw:page draw:name="Intro">
        <draw:frame presentation:class="title">
          <draw:text-box><text:p>Launch Plan</text:p></draw:text-box>
        </draw:frame>
        <draw:frame>
          <draw:text-box>
            <text:h text:outline-level="3">Milestones</text:h>
            <text:p>Ship<text:s text:c="1"/>M1</text:p>
          </draw:text-box>
        </draw:frame>
        <draw:frame>
          <table:table>
            <table:table-header-rows>
              <table:table-row>
                <table:table-cell><text:p>Task</text:p></table:table-cell>
                <table:table-cell/>
                <table:table-cell><text:p>Status</text:p></table:table-cell>
              </table:table-row>
            </table:table-header-rows>
            <table:table-row>
              <table:table-cell><text:p>Parser</text:p></table:table-cell>
              <table:table-cell/>
              <table:table-cell><text:p>Ready</text:p></table:table-cell>
            </table:table-row>
          </table:table>
        </draw:frame>
        <presentation:notes>
          <draw:frame><draw:text-box><text:p>Keep demo short.</text:p></draw:text-box></draw:frame>
        </presentation:notes>
      </draw:page>
      <draw:page draw:name="EmptySlide"/>
    </office:presentation>
  </office:body>
</office:document-content>"#;
    let bytes = build_zip(&[("content.xml", content.as_bytes())]);
    let parsed = parse_spreadsheet_document(&bytes, ODP_CONTENT_TYPE, &CountedWork::default())
        .expect("valid odp");

    assert_eq!(parsed.sections().len(), 2);
    assert_eq!(parsed.sections()[0].title, "Launch Plan");
    assert_eq!(
        parsed.sections()[0].headings,
        vec!["Launch Plan", "Milestones"]
    );
    assert_eq!(parsed.sections()[1].status, DocumentPageStatus::Blank);
    assert_eq!(
        parsed.tables()[0].header_rows,
        vec![vec!["Task", "", "Status"]]
    );
    assert_eq!(
        parsed.tables()[0].body_rows,
        vec![vec!["Parser", "", "Ready"]]
    );
    assert!(parsed.combined_markdown().contains("Keep demo short."));
    assert!(parsed.combined_markdown().contains("Ship M1"));
}

#[test]
fn security_rejects_xxe_traversal_encryption_zip_bombs_and_corrupt_inputs() {
    let xxe_xml = b"<?xml version=\"1.0\"?><!DOCTYPE foo [<!ENTITY xxe SYSTEM \"file:///etc/passwd\">]><workbook/>";
    let xxe_xlsx = build_zip(&[("xl/workbook.xml", xxe_xml)]);
    let err = parse_spreadsheet_document(&xxe_xlsx, XLSX_CONTENT_TYPE, &CountedWork::default())
        .expect_err("XXE in xlsx rejected");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        }
    ));

    let xxe_ods = build_zip(&[("content.xml", xxe_xml)]);
    assert!(
        parse_spreadsheet_document(&xxe_ods, ODS_CONTENT_TYPE, &CountedWork::default()).is_err()
    );
    assert!(
        parse_spreadsheet_document(&xxe_ods, ODP_CONTENT_TYPE, &CountedWork::default()).is_err()
    );

    let xxe_pptx = build_zip(&[("ppt/presentation.xml", xxe_xml)]);
    assert!(
        parse_spreadsheet_document(&xxe_pptx, PPTX_CONTENT_TYPE, &CountedWork::default()).is_err()
    );

    let trav = build_zip(&[("../evil.xml", b"<x/>")]);
    assert!(parse_spreadsheet_document(&trav, XLSX_CONTENT_TYPE, &CountedWork::default()).is_err());

    let cfb_wrapped = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1encrypted-ooxml";
    assert!(
        parse_spreadsheet_document(cfb_wrapped, XLSX_CONTENT_TYPE, &CountedWork::default())
            .is_err()
    );
    assert!(
        parse_spreadsheet_document(cfb_wrapped, PPTX_CONTENT_TYPE, &CountedWork::default())
            .is_err()
    );

    let enc_manifest = r#"<?xml version="1.0"?>
<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0">
  <manifest:file-entry manifest:full-path="content.xml">
    <manifest:encryption-data/>
  </manifest:file-entry>
</manifest:manifest>"#;
    let enc_ods = build_zip(&[
        ("META-INF/manifest.xml", enc_manifest.as_bytes()),
        ("content.xml", b"ciphertext"),
    ]);
    assert!(
        parse_spreadsheet_document(&enc_ods, ODS_CONTENT_TYPE, &CountedWork::default()).is_err()
    );
    assert!(
        parse_spreadsheet_document(&enc_ods, ODP_CONTENT_TYPE, &CountedWork::default()).is_err()
    );

    let bomb_body = format!(
        "<?xml version=\"1.0\"?><office:document-content xmlns:office=\"urn:oasis:names:tc:opendocument:xmlns:office:1.0\" xmlns:table=\"urn:oasis:names:tc:opendocument:xmlns:table:1.0\" xmlns:text=\"urn:oasis:names:tc:opendocument:xmlns:text:1.0\"><office:body><office:spreadsheet><table:table table:name=\"B\"><table:table-row><table:table-cell><text:p>{}</text:p></table:table-cell></table:table-row></table:table></office:spreadsheet></office:body></office:document-content>",
        "A".repeat(256 * 1024)
    );
    let bomb_zip = build_zip(&[("content.xml", bomb_body.as_bytes())]);
    let tight_limits = ExpansionLimits {
        max_total_bytes: 64 * 1024,
        max_member_bytes: 64 * 1024,
        max_ratio: 10,
        ..ExpansionLimits::default()
    };
    let err = parse_spreadsheet_document_with_limits(
        &bomb_zip,
        ODS_CONTENT_TYPE,
        tight_limits,
        SheetLimits::default(),
        &CountedWork::default(),
    )
    .expect_err("zip bomb exceeds single ExpansionBudget");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));

    for ct in [
        XLSX_CONTENT_TYPE,
        XLS_CONTENT_TYPE,
        ODS_CONTENT_TYPE,
        PPTX_CONTENT_TYPE,
        ODP_CONTENT_TYPE,
    ] {
        let err = parse_spreadsheet_document(b"not a valid file", ct, &CountedWork::default())
            .expect_err("garbage must fail cleanly");
        assert!(matches!(
            err,
            ConvertError::Invalid {
                reason: ConvertInvalidReason::UnreadableDocument,
                ..
            }
        ));
    }
}

#[test]
fn convert_and_page_formats_projections_validate_and_match() {
    let bytes = sample_xlsx_bytes();
    let parsed = parse_spreadsheet_document(&bytes, XLSX_CONTENT_TYPE, &CountedWork::default())
        .expect("parse sample xlsx");

    let bad_convert = ConvertFormats {
        markdown: Some(true),
        html: Some(HtmlKind::Raw),
        ..ConvertFormats::default()
    };
    assert!(matches!(
        validate_spreadsheet_convert_formats(XLSX_CONTENT_TYPE, bad_convert, &BTreeMap::new()),
        Err(ConvertError::Unsupported {
            reason: ConvertUnsupportedReason::IncompatibleFormats,
            ..
        })
    ));

    let ocr_convert = ConvertFormats {
        ocr: Some(true),
        ..ConvertFormats::default()
    };
    assert!(matches!(
        validate_spreadsheet_convert_formats(XLSX_CONTENT_TYPE, ocr_convert, &BTreeMap::new()),
        Err(ConvertError::Unsupported {
            reason: ConvertUnsupportedReason::OcrAssetsUnavailable,
            ..
        })
    ));

    let bad_page = FormatsRequest {
        html: Some(HtmlFormat::Options(goodfetch_protocol::page::HtmlOptions {
            kind: HtmlKind::Main,
        })),
        ..FormatsRequest::default()
    };
    assert!(matches!(
        validate_spreadsheet_page_formats(XLSX_CONTENT_TYPE, &bad_page),
        Err(ConvertError::Unsupported {
            reason: ConvertUnsupportedReason::IncompatibleFormats,
            ..
        })
    ));

    let convert_res = spreadsheet_convert_result(
        &parsed,
        ConvertFormats {
            markdown: Some(true),
            text: Some(true),
            tables: Some(true),
            metadata: Some(true),
            per_page_markdown: Some(true),
            ..ConvertFormats::default()
        },
        &BTreeMap::new(),
        None,
        u64::try_from(bytes.len()).expect("len"),
    )
    .expect("convert projection");

    let page_res = spreadsheet_page_formats(
        &parsed,
        &FormatsRequest {
            markdown: Some(MarkdownFormat::Asked(Asked)),
            text: Some(Asked),
            tables: Some(Asked),
            metadata: Some(Asked),
            per_page_markdown: Some(Asked),
            ..FormatsRequest::default()
        },
        "https://example.test/metrics.xlsx",
    )
    .expect("page.formats projection");

    assert_eq!(convert_res.markdown, page_res.markdown);
    assert_eq!(convert_res.text, page_res.text);
    assert_eq!(convert_res.tables, page_res.tables);
    assert_eq!(convert_res.metadata, page_res.metadata);
    assert_eq!(convert_res.pages, page_res.pages);
    assert_eq!(convert_res.text_status, page_res.text_status);
}
