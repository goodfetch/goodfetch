use std::fmt::Write as _;

use goodfetch_counted_work::CountedWork;
use goodfetch_protocol::convert::ConvertInvalidReason;

use super::super::*;
use super::fixtures::{
    biff_bof, biff_boundsheet, biff_eof, biff_label, biff_labelsst, biff_rec, build_xls_cfb,
};
use super::{parse_spreadsheet_document, parse_spreadsheet_document_with_limits};
use crate::bounded_io::ExpansionLimits;
use crate::test_fixtures::build_zip;

const CFB_MAGIC: &[u8; 8] = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1";
const ENDOFCHAIN: u32 = 0xFFFF_FFFE;
const FREESECT: u32 = 0xFFFF_FFFF;
const FATSECT: u32 = 0xFFFF_FFFD;
const DIFSECT: u32 = 0xFFFF_FFFC;

fn write_u16(buf: &mut [u8], offset: usize, val: u16) {
    buf[offset..offset + 2].copy_from_slice(&val.to_le_bytes());
}

fn write_u32(buf: &mut [u8], offset: usize, val: u32) {
    buf[offset..offset + 4].copy_from_slice(&val.to_le_bytes());
}

fn init_cfb_v3_header(
    total_sectors: usize,
    num_fat_sectors: u32,
    first_dir_sector: u32,
    first_minifat_sector: u32,
    num_minifat_sectors: u32,
    first_difat_sector: u32,
    num_difat_sectors: u32,
) -> Vec<u8> {
    let mut buf = vec![0_u8; 512 * (total_sectors + 1)];
    buf[0..8].copy_from_slice(CFB_MAGIC);
    write_u16(&mut buf, 26, 3);
    write_u16(&mut buf, 28, 0xFFFE);
    write_u16(&mut buf, 30, 9);
    write_u16(&mut buf, 32, 6);
    write_u32(&mut buf, 44, num_fat_sectors);
    write_u32(&mut buf, 48, first_dir_sector);
    write_u32(&mut buf, 56, 4096);
    write_u32(&mut buf, 60, first_minifat_sector);
    write_u32(&mut buf, 64, num_minifat_sectors);
    write_u32(&mut buf, 68, first_difat_sector);
    write_u32(&mut buf, 72, num_difat_sectors);
    for i in 0..109 {
        write_u32(&mut buf, 76 + i * 4, FREESECT);
    }
    buf
}

fn fill_sector_u32(buf: &mut [u8], sector: usize, value: u32) {
    let base = (sector + 1) * 512;
    for i in 0..128 {
        write_u32(buf, base + i * 4, value);
    }
}

fn set_sector_u32(buf: &mut [u8], sector: usize, index: usize, value: u32) {
    let base = (sector + 1) * 512;
    write_u32(buf, base + index * 4, value);
}

#[test]
fn xls_cfb_preflight_rejects_fat_cycle_hidden_by_num_fat_sectors_mismatch() {
    // Header claims num_fat_sectors = 1, but header DIFAT lists [0, 1, FREE...].
    // Under cfb 0.17.0 Permissive, sector 1 is still loaded into the FAT.
    // Sector 1 encodes a lasso cycle 128 -> 129 -> 129.
    let mut cfb = init_cfb_v3_header(4, 1, 2, ENDOFCHAIN, 0, ENDOFCHAIN, 0);
    write_u32(&mut cfb, 76, 0);
    write_u32(&mut cfb, 80, 1);

    fill_sector_u32(&mut cfb, 0, FREESECT);
    set_sector_u32(&mut cfb, 0, 0, FATSECT);
    set_sector_u32(&mut cfb, 0, 1, FATSECT);
    set_sector_u32(&mut cfb, 0, 2, ENDOFCHAIN);

    fill_sector_u32(&mut cfb, 1, FREESECT);
    // Sector 1 covers FAT indices 128..256: 128 -> 129 -> 129 (lasso cycle).
    set_sector_u32(&mut cfb, 1, 0, 129);
    set_sector_u32(&mut cfb, 1, 1, 129);

    let err = parse_spreadsheet_document(&cfb, XLS_CONTENT_TYPE, &CountedWork::default())
        .expect_err("FAT lasso cycle beyond declared num_fat_sectors must be rejected");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        }
    ));

    // Header DIFAT entry > MAX_REG_SECT (ENDOFCHAIN) must also be rejected.
    let mut bad_header_difat = init_cfb_v3_header(3, 1, 1, ENDOFCHAIN, 0, ENDOFCHAIN, 0);
    write_u32(&mut bad_header_difat, 76, 0);
    write_u32(&mut bad_header_difat, 80, ENDOFCHAIN);
    let err =
        parse_spreadsheet_document(&bad_header_difat, XLS_CONTENT_TYPE, &CountedWork::default())
            .expect_err("header DIFAT containing ENDOFCHAIN must be rejected");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        }
    ));
}

#[test]
fn xls_cfb_preflight_rejects_extra_difat_fat_sector_when_num_difat_sectors_is_zero() {
    // 109 header DIFAT FAT sectors (0..109), DIFAT sector 109 (with num_difat_sectors = 0),
    // extra FAT sector 110 listed in DIFAT sector 109 containing a FAT lasso cycle,
    // and directory sector 111.
    let mut cfb = init_cfb_v3_header(112, 109, 111, ENDOFCHAIN, 0, 109, 0);
    for i in 0..109 {
        let sid = u32::try_from(i).expect("fits u32");
        write_u32(&mut cfb, 76 + i * 4, sid);
        fill_sector_u32(&mut cfb, i, FREESECT);
    }
    set_sector_u32(&mut cfb, 0, 109, DIFSECT);
    set_sector_u32(&mut cfb, 0, 110, FATSECT);
    set_sector_u32(&mut cfb, 0, 111, ENDOFCHAIN);

    // DIFAT sector 109: entry 0 = FAT sector 110, entries 1..127 = FREESECT, next = ENDOFCHAIN.
    fill_sector_u32(&mut cfb, 109, FREESECT);
    set_sector_u32(&mut cfb, 109, 0, 110);
    set_sector_u32(&mut cfb, 109, 127, ENDOFCHAIN);

    // FAT sector 110 covers indices 109*128..: create lasso cycle at its first two entries.
    let base_idx = 109_u32 * 128;
    fill_sector_u32(&mut cfb, 110, FREESECT);
    set_sector_u32(&mut cfb, 110, 0, base_idx + 1);
    set_sector_u32(&mut cfb, 110, 1, base_idx + 1);

    let err = parse_spreadsheet_document(&cfb, XLS_CONTENT_TYPE, &CountedWork::default())
        .expect_err("FAT cycle in extra DIFAT sector with num_difat_sectors == 0 must be rejected");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        }
    ));
}

#[test]
fn xls_cfb_preflight_rejects_minifat_lasso_cycle_when_num_minifat_sectors_is_zero() {
    // Header claims num_minifat_sectors = 0, but first_minifat_sector = 2 points
    // to a 2-sector MiniFAT chain (2 -> 3 -> ENDOFCHAIN) whose second sector
    // contains a MiniFAT lasso cycle.
    let mut cfb = init_cfb_v3_header(4, 1, 1, 2, 0, ENDOFCHAIN, 0);
    write_u32(&mut cfb, 76, 0);

    fill_sector_u32(&mut cfb, 0, FREESECT);
    set_sector_u32(&mut cfb, 0, 0, FATSECT);
    set_sector_u32(&mut cfb, 0, 1, ENDOFCHAIN);
    set_sector_u32(&mut cfb, 0, 2, 3);
    set_sector_u32(&mut cfb, 0, 3, ENDOFCHAIN);

    fill_sector_u32(&mut cfb, 2, FREESECT);
    fill_sector_u32(&mut cfb, 3, FREESECT);
    set_sector_u32(&mut cfb, 3, 0, 129);
    set_sector_u32(&mut cfb, 3, 1, 129);

    let err = parse_spreadsheet_document(&cfb, XLS_CONTENT_TYPE, &CountedWork::default())
        .expect_err("MiniFAT lasso cycle with num_minifat_sectors == 0 must be rejected");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        }
    ));
}

#[test]
fn xlsx_and_xls_shared_string_byte_amplification_refused_before_flush() {
    let payload = "X".repeat(4_096);
    let workbook = r#"<?xml version="1.0"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"
          xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets><sheet name="Amp" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#;
    let rels = r#"<?xml version="1.0"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
</Relationships>"#;
    let shared = format!(
        r#"<?xml version="1.0"?><sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><si><t>{payload}</t></si></sst>"#
    );
    let mut rows = String::new();
    for r in 1..=64 {
        let _ = write!(rows, r#"<row r="{r}"><c r="A{r}" t="s"><v>0</v></c></row>"#);
    }
    let sheet = format!(
        r#"<?xml version="1.0"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>{rows}</sheetData></worksheet>"#
    );
    let ooxml_bytes = build_zip(&[
        ("xl/workbook.xml", workbook.as_bytes()),
        ("xl/_rels/workbook.xml.rels", rels.as_bytes()),
        ("xl/sharedStrings.xml", shared.as_bytes()),
        ("xl/worksheets/sheet1.xml", sheet.as_bytes()),
    ]);

    let tight = SheetLimits {
        output_bytes: 32 * 1024,
        ..SheetLimits::default()
    };
    let err = parse_spreadsheet_document_with_limits(
        &ooxml_bytes,
        XLSX_CONTENT_TYPE,
        ExpansionLimits::default(),
        tight,
        &CountedWork::default(),
    )
    .expect_err("XLSX shared-string byte amplification must fail closed in SparseGrid::insert");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));

    // Same amplification vector in BIFF8 `.xls` via SST + repeated LABELSST.
    let mut sst = Vec::new();
    sst.extend_from_slice(&64_u32.to_le_bytes());
    sst.extend_from_slice(&1_u32.to_le_bytes());
    sst.extend_from_slice(&u16::try_from(payload.len()).expect("len").to_le_bytes());
    sst.push(0x00);
    sst.extend_from_slice(payload.as_bytes());
    let sst_rec = biff_rec(0x00FC, &sst);

    let mut xls_sheet = Vec::new();
    xls_sheet.extend_from_slice(&biff_bof(0x0010));
    for r in 0_u16..64 {
        xls_sheet.extend_from_slice(&biff_labelsst(r, 0, 0));
    }
    xls_sheet.extend_from_slice(&biff_eof());

    let bof_glob = biff_bof(0x0005);
    let bs_dummy = biff_boundsheet(0, 0x00, "Amp");
    let eof_glob = biff_eof();
    let off = u32::try_from(bof_glob.len() + bs_dummy.len() + sst_rec.len() + eof_glob.len())
        .expect("offset");
    let mut wb = Vec::new();
    wb.extend_from_slice(&bof_glob);
    wb.extend_from_slice(&biff_boundsheet(off, 0x00, "Amp"));
    wb.extend_from_slice(&sst_rec);
    wb.extend_from_slice(&eof_glob);
    wb.extend_from_slice(&xls_sheet);

    let biff_bytes = build_xls_cfb("Workbook", &wb);
    let err = parse_spreadsheet_document_with_limits(
        &biff_bytes,
        XLS_CONTENT_TYPE,
        ExpansionLimits::default(),
        tight,
        &CountedWork::default(),
    )
    .expect_err("XLS LABELSST byte amplification must fail closed in SparseGrid::insert");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));
}

#[test]
fn ods_and_odp_repeat_byte_amplification_refused_before_cloning() {
    // 100 KiB cell repeated 500x500 = 25 GiB amplified text (area 250_000 == implied_area).
    // Must fail in O(1) BEFORE cloning under default SheetLimits (16 MiB).
    let big = "Z".repeat(100 * 1024);
    let sheet_xml = format!(
        r#"<?xml version="1.0"?>
<office:document-content
    xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
    xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0"
    xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
  <office:body><office:spreadsheet>
    <table:table table:name="Amp">
      <table:table-row table:number-rows-repeated="500">
        <table:table-cell table:number-columns-repeated="500"><text:p>{big}</text:p></table:table-cell>
      </table:table-row>
    </table:table>
  </office:spreadsheet></office:body>
</office:document-content>"#
    );
    let sheet_zip = build_zip(&[("content.xml", sheet_xml.as_bytes())]);
    let err = parse_spreadsheet_document(&sheet_zip, ODS_CONTENT_TYPE, &CountedWork::default())
        .expect_err("ODS repeat byte amplification must be refused before cloning");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));

    let deck_xml = format!(
        r#"<?xml version="1.0"?>
<office:document-content
    xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
    xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0"
    xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0"
    xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
  <office:body><office:presentation>
    <draw:page draw:name="AmpSlide">
      <draw:frame>
        <table:table>
          <table:table-row table:number-rows-repeated="500">
            <table:table-cell table:number-columns-repeated="500"><text:p>{big}</text:p></table:table-cell>
          </table:table-row>
        </table:table>
      </draw:frame>
    </draw:page>
  </office:presentation></office:body>
</office:document-content>"#
    );
    let deck_zip = build_zip(&[("content.xml", deck_xml.as_bytes())]);
    let err = parse_spreadsheet_document(&deck_zip, ODP_CONTENT_TYPE, &CountedWork::default())
        .expect_err("ODP repeat byte amplification must be refused before cloning");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));
}

#[test]
fn odp_and_pptx_cumulative_table_area_refused_before_flush() {
    // ODP: 5 rows each with repeat="100" x 1_024 empty cells -> cumulative area
    // exceeds 250_000 on row 3 (300 * 1_024 = 307_200) before end_table().
    let mut odp_rows = String::new();
    for _ in 0..5 {
        odp_rows.push_str(
            r#"<table:table-row table:number-rows-repeated="100"><table:table-cell table:number-columns-repeated="1024"/></table:table-row>"#,
        );
    }
    let odp_xml = format!(
        r#"<?xml version="1.0"?>
<office:document-content
    xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
    xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0"
    xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0">
  <office:body><office:presentation>
    <draw:page draw:name="Wide"><draw:frame><table:table>{odp_rows}</table:table></draw:frame></draw:page>
  </office:presentation></office:body>
</office:document-content>"#
    );
    let odp_bytes = build_zip(&[("content.xml", odp_xml.as_bytes())]);
    let err = parse_spreadsheet_document(&odp_bytes, ODP_CONTENT_TYPE, &CountedWork::default())
        .expect_err("ODP cumulative repeated-row table area must be refused before flush");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));

    // PPTX: 20 rows x 10 <a:tc/> cells = 200 cells > tight implied_area 100
    // (while 20 <= rows_per_sheet and 10 <= cols_per_sheet).
    let pres = r#"<?xml version="1.0"?>
<p:presentation xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"
                xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <p:sldIdLst><p:sldId id="256" r:id="rId1"/></p:sldIdLst>
</p:presentation>"#;
    let rels = r#"<?xml version="1.0"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide1.xml"/>
</Relationships>"#;
    let row_xml = format!("<a:tr>{}</a:tr>", "<a:tc/>".repeat(10));
    let slide_xml = format!(
        r#"<?xml version="1.0"?>
<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"
       xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <p:cSld><p:spTree><p:graphicFrame><a:graphic><a:graphicData><a:tbl>{}</a:tbl></a:graphicData></a:graphic></p:graphicFrame></p:spTree></p:cSld>
</p:sld>"#,
        row_xml.repeat(20)
    );
    let pptx_bytes = build_zip(&[
        ("ppt/presentation.xml", pres.as_bytes()),
        ("ppt/_rels/presentation.xml.rels", rels.as_bytes()),
        ("ppt/slides/slide1.xml", slide_xml.as_bytes()),
    ]);
    let tight = SheetLimits {
        implied_area: 100,
        ..SheetLimits::default()
    };
    let err = parse_spreadsheet_document_with_limits(
        &pptx_bytes,
        PPTX_CONTENT_TYPE,
        ExpansionLimits::default(),
        tight,
        &CountedWork::default(),
    )
    .expect_err("PPTX cumulative table area must be refused before end_table()");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));

    // PPTX: cumulative table cell text bytes exceeding output_bytes fails before flush.
    let big_cell = "M".repeat(2_048);
    let text_row = format!(
        "<a:tr><a:tc><a:txBody><a:p><a:r><a:t>{big_cell}</a:t></a:r></a:p></a:txBody></a:tc></a:tr>"
    );
    let text_slide = format!(
        r#"<?xml version="1.0"?>
<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"
       xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <p:cSld><p:spTree><p:graphicFrame><a:graphic><a:graphicData><a:tbl>{}</a:tbl></a:graphicData></a:graphic></p:graphicFrame></p:spTree></p:cSld>
</p:sld>"#,
        text_row.repeat(10)
    );
    let pptx_text_bytes = build_zip(&[
        ("ppt/presentation.xml", pres.as_bytes()),
        ("ppt/_rels/presentation.xml.rels", rels.as_bytes()),
        ("ppt/slides/slide1.xml", text_slide.as_bytes()),
    ]);
    let tight_bytes = SheetLimits {
        output_bytes: 8 * 1024,
        ..SheetLimits::default()
    };
    let err = parse_spreadsheet_document_with_limits(
        &pptx_text_bytes,
        PPTX_CONTENT_TYPE,
        ExpansionLimits::default(),
        tight_bytes,
        &CountedWork::default(),
    )
    .expect_err("PPTX cumulative table text bytes must be refused before end_table()");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));
}

#[test]
fn xls_biff8_compressed_latin1_and_embedded_chart_substream() {
    // CODEPAGE 932 (Shift-JIS) must NOT misdecode BIFF8 compressed 8-bit
    // XLUnicodeString bytes >= 0x80 (ISO-8859-1 / Latin-1), and an embedded
    // chart BOF/EOF substream inside a worksheet must not terminate the sheet.
    let mut sheet = Vec::new();
    sheet.extend_from_slice(&biff_bof(0x0010));
    // Raw compressed 8-bit LABEL at (0, 0) containing "pass\xE9" -> "passé".
    let mut latin1_label = Vec::new();
    latin1_label.extend_from_slice(&0_u16.to_le_bytes());
    latin1_label.extend_from_slice(&0_u16.to_le_bytes());
    latin1_label.extend_from_slice(&0_u16.to_le_bytes());
    latin1_label.extend_from_slice(&5_u16.to_le_bytes());
    latin1_label.push(0x00);
    latin1_label.extend_from_slice(&[b'p', b'a', b's', b's', 0xE9]);
    sheet.extend_from_slice(&biff_rec(0x0204, &latin1_label));
    // Embedded chart substream (BOF 0x0020 .. EOF).
    sheet.extend_from_slice(&biff_bof(0x0020));
    sheet.extend_from_slice(&biff_label(9, 9, "ChartNoise"));
    sheet.extend_from_slice(&biff_eof());
    // Worksheet cell AFTER the embedded chart substream.
    sheet.extend_from_slice(&biff_label(1, 0, "AfterChart"));
    sheet.extend_from_slice(&biff_eof());

    let bof_glob = biff_bof(0x0005);
    let cp_932 = biff_rec(0x0042, &932_u16.to_le_bytes());
    let bs_dummy = biff_boundsheet(0, 0x00, "Data");
    let eof_glob = biff_eof();
    let off = u32::try_from(bof_glob.len() + cp_932.len() + bs_dummy.len() + eof_glob.len())
        .expect("off");

    let mut wb = Vec::new();
    wb.extend_from_slice(&bof_glob);
    wb.extend_from_slice(&cp_932);
    wb.extend_from_slice(&biff_boundsheet(off, 0x00, "Data"));
    wb.extend_from_slice(&eof_glob);
    wb.extend_from_slice(&sheet);

    let bytes = build_xls_cfb("Workbook", &wb);
    let parsed = parse_spreadsheet_document(&bytes, XLS_CONTENT_TYPE, &CountedWork::default())
        .expect("valid xls with embedded chart");
    assert_eq!(parsed.tables()[0].header_rows, vec![vec!["passé"]]);
    assert_eq!(parsed.tables()[0].body_rows, vec![vec!["AfterChart"]]);
}

#[test]
fn xlsx_and_pptx_prefer_prefixed_rel_id_over_unprefixed_id() {
    let workbook = r#"<?xml version="1.0"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"
          xmlns:rel="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets><sheet name="Prefixed" id="999" rel:id="rId1"/></sheets>
</workbook>"#;
    let xl_rels = r#"<?xml version="1.0"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
</Relationships>"#;
    let sheet = r#"<?xml version="1.0"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>Resolved</t></is></c></row></sheetData>
</worksheet>"#;
    let xlsx_bytes = build_zip(&[
        ("xl/workbook.xml", workbook.as_bytes()),
        ("xl/_rels/workbook.xml.rels", xl_rels.as_bytes()),
        ("xl/worksheets/sheet1.xml", sheet.as_bytes()),
    ]);
    let parsed_xlsx =
        parse_spreadsheet_document(&xlsx_bytes, XLSX_CONTENT_TYPE, &CountedWork::default())
            .expect("prefixed rel:id resolves in xlsx");
    assert_eq!(parsed_xlsx.tables()[0].header_rows, vec![vec!["Resolved"]]);

    let pres = r#"<?xml version="1.0"?>
<p:presentation xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"
                xmlns:rel="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <p:sldIdLst><p:sldId id="256" rel:id="rId1"/></p:sldIdLst>
</p:presentation>"#;
    let ppt_rels = r#"<?xml version="1.0"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide1.xml"/>
</Relationships>"#;
    let slide = r#"<?xml version="1.0"?>
<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"
       xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <p:cSld><p:spTree><p:sp><p:nvSpPr><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>DeckOK</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld>
</p:sld>"#;
    let pptx_bytes = build_zip(&[
        ("ppt/presentation.xml", pres.as_bytes()),
        ("ppt/_rels/presentation.xml.rels", ppt_rels.as_bytes()),
        ("ppt/slides/slide1.xml", slide.as_bytes()),
    ]);
    let parsed_pptx =
        parse_spreadsheet_document(&pptx_bytes, PPTX_CONTENT_TYPE, &CountedWork::default())
            .expect("prefixed rel:id resolves in pptx");
    assert_eq!(parsed_pptx.combined_markdown(), "## DeckOK");
}
