use std::io::{Cursor, Write};

use cfb::CompoundFile;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

pub(super) fn build_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut buf = Vec::new();
    {
        let mut writer = ZipWriter::new(Cursor::new(&mut buf));
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for (name, data) in entries {
            writer.start_file(*name, options).expect("start zip entry");
            writer.write_all(data).expect("write zip entry");
        }
        writer.finish().expect("finish zip");
    }
    buf
}

pub(super) fn build_xls_cfb(stream_name: &str, payload: &[u8]) -> Vec<u8> {
    let mut buf = Cursor::new(Vec::new());
    {
        let mut comp = CompoundFile::create(&mut buf).expect("create cfb");
        let mut stream = comp
            .create_stream(format!("/{stream_name}"))
            .expect("create workbook stream");
        stream.write_all(payload).expect("write workbook stream");
    }
    buf.into_inner()
}

pub(super) fn biff_rec(id: u16, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&id.to_le_bytes());
    let len = u16::try_from(payload.len()).expect("biff record fits u16");
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

pub(super) fn biff_bof(dt: u16) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&0x0600_u16.to_le_bytes());
    payload.extend_from_slice(&dt.to_le_bytes());
    payload.extend_from_slice(&[0_u8; 12]);
    biff_rec(0x0809, &payload)
}

pub(super) fn biff_eof() -> Vec<u8> {
    biff_rec(0x000A, &[])
}

pub(super) fn biff_boundsheet(offset: u32, sheet_type: u8, name: &str) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&offset.to_le_bytes());
    payload.push(0x00);
    payload.push(sheet_type);
    payload.push(u8::try_from(name.len()).expect("short sheet name"));
    payload.push(0x00);
    payload.extend_from_slice(name.as_bytes());
    biff_rec(0x0085, &payload)
}

pub(super) fn biff_labelsst(row: u16, col: u16, sst_idx: u32) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&row.to_le_bytes());
    payload.extend_from_slice(&col.to_le_bytes());
    payload.extend_from_slice(&0_u16.to_le_bytes());
    payload.extend_from_slice(&sst_idx.to_le_bytes());
    biff_rec(0x00FD, &payload)
}

pub(super) fn biff_label(row: u16, col: u16, text: &str) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&row.to_le_bytes());
    payload.extend_from_slice(&col.to_le_bytes());
    payload.extend_from_slice(&0_u16.to_le_bytes());
    let cch = u16::try_from(text.len()).expect("short label");
    payload.extend_from_slice(&cch.to_le_bytes());
    payload.push(0x00);
    payload.extend_from_slice(text.as_bytes());
    biff_rec(0x0204, &payload)
}

pub(super) fn biff_number(row: u16, col: u16, num: f64) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&row.to_le_bytes());
    payload.extend_from_slice(&col.to_le_bytes());
    payload.extend_from_slice(&0_u16.to_le_bytes());
    payload.extend_from_slice(&num.to_le_bytes());
    biff_rec(0x0203, &payload)
}

pub(super) fn biff_rk(row: u16, col: u16, rk: u32) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&row.to_le_bytes());
    payload.extend_from_slice(&col.to_le_bytes());
    payload.extend_from_slice(&0_u16.to_le_bytes());
    payload.extend_from_slice(&rk.to_le_bytes());
    biff_rec(0x027E, &payload)
}

pub(super) fn biff_mulrk(row: u16, col_first: u16, rks: &[u32]) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&row.to_le_bytes());
    payload.extend_from_slice(&col_first.to_le_bytes());
    for rk in rks {
        payload.extend_from_slice(&0_u16.to_le_bytes());
        payload.extend_from_slice(&rk.to_le_bytes());
    }
    let col_last = col_first + u16::try_from(rks.len() - 1).expect("col count");
    payload.extend_from_slice(&col_last.to_le_bytes());
    biff_rec(0x00BD, &payload)
}

pub(super) fn biff_boolerr(row: u16, col: u16, val: u8, is_err: u8) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&row.to_le_bytes());
    payload.extend_from_slice(&col.to_le_bytes());
    payload.extend_from_slice(&0_u16.to_le_bytes());
    payload.push(val);
    payload.push(is_err);
    biff_rec(0x0205, &payload)
}

pub(super) fn biff_formula_num(row: u16, col: u16, cached: f64) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&row.to_le_bytes());
    payload.extend_from_slice(&col.to_le_bytes());
    payload.extend_from_slice(&0_u16.to_le_bytes());
    payload.extend_from_slice(&cached.to_le_bytes());
    payload.extend_from_slice(&[0_u8; 6]);
    payload.extend_from_slice(&2_u16.to_le_bytes());
    payload.extend_from_slice(&[0xDE, 0xAD]);
    biff_rec(0x0006, &payload)
}

pub(super) fn biff_formula_str(row: u16, col: u16, cached: &str) -> Vec<u8> {
    let mut formula_payload = Vec::new();
    formula_payload.extend_from_slice(&row.to_le_bytes());
    formula_payload.extend_from_slice(&col.to_le_bytes());
    formula_payload.extend_from_slice(&0_u16.to_le_bytes());
    formula_payload.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF]);
    formula_payload.extend_from_slice(&[0_u8; 6]);
    formula_payload.extend_from_slice(&0_u16.to_le_bytes());

    let mut str_payload = Vec::new();
    let cch = u16::try_from(cached.len()).expect("short cached str");
    str_payload.extend_from_slice(&cch.to_le_bytes());
    str_payload.push(0x00);
    str_payload.extend_from_slice(cached.as_bytes());

    let mut out = biff_rec(0x0006, &formula_payload);
    out.extend_from_slice(&biff_rec(0x0207, &str_payload));
    out
}

pub(super) fn rk_int(val: i32, div_100: bool) -> u32 {
    let shifted = (val << 2).to_ne_bytes();
    u32::from_ne_bytes(shifted) | 0x02 | u32::from(div_100)
}

pub(super) fn rk_float(val: f64, div_100: bool) -> u32 {
    let hi = u32::try_from(val.to_bits() >> 32).expect("upper 32 bits");
    (hi & 0xFFFF_FFFC) | u32::from(div_100)
}

pub(super) fn sample_xlsx_bytes() -> Vec<u8> {
    let workbook = r#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"
          xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
    <sheet name="Summary" sheetId="1" r:id="rId2"/>
    <sheet name="Details" sheetId="2" r:id="rId1"/>
  </sheets>
</workbook>"#;
    let rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/>
  <Relationship Id="rIdExt" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/externalLink" Target="https://evil.example/leak.xlsx" TargetMode="External"/>
</Relationships>"#;
    let shared = r#"<?xml version="1.0" encoding="UTF-8"?>
<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="3" uniqueCount="3">
  <si><t>Item</t></si>
  <si><r><t>Wid</t></r><r><t>get</t></r><rPh sb="0" eb="1"><t>ignore</t></rPh></si>
  <si><t>Flag</t></si>
</sst>"#;
    let sheet2 = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1">
      <c r="A1" t="s"><v>0</v></c>
      <c r="C1" t="inlineStr"><is><t>Total</t></is></c>
    </row>
    <row r="2">
      <c r="A2" t="s"><v>1</v></c>
      <c r="C2"><f>SUM(1,2,3)</f><v>42</v></c>
    </row>
    <row r="4">
      <c r="A4" t="s"><v>2</v></c>
      <c r="B4" t="b"><v>1</v></c>
      <c r="C4" t="str"><f>CONCAT("OK","Done")</f><v>OK | Done</v></c>
    </row>
  </sheetData>
</worksheet>"#;
    let sheet1 = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="A1" t="inlineStr"><is><t>Region</t></is></c><c r="B1" t="inlineStr"><is><t>Revenue</t></is></c></row>
    <row r="2"><c r="A2" t="inlineStr"><is><t>EU</t></is></c><c r="B2"><v>99.5</v></c></row>
  </sheetData>
</worksheet>"#;
    let core = r#"<?xml version="1.0" encoding="UTF-8"?>
<cp:coreProperties xmlns:cp="http://schemas.openxmlformats.org/package/2006/metadata/core-properties"
                   xmlns:dc="http://purl.org/dc/elements/1.1/">
  <dc:title>Quarterly Metrics</dc:title>
  <dc:creator>Analyst</dc:creator>
</cp:coreProperties>"#;
    build_zip(&[
        ("xl/workbook.xml", workbook.as_bytes()),
        ("xl/_rels/workbook.xml.rels", rels.as_bytes()),
        ("xl/sharedStrings.xml", shared.as_bytes()),
        ("xl/worksheets/sheet1.xml", sheet1.as_bytes()),
        ("xl/worksheets/sheet2.xml", sheet2.as_bytes()),
        ("docProps/core.xml", core.as_bytes()),
    ])
}

pub(super) fn sample_pptx_bytes() -> Vec<u8> {
    let pres = r#"<?xml version="1.0"?>
<p:presentation xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"
                xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <p:sldIdLst>
    <p:sldId id="256" r:id="rId2"/>
    <p:sldId id="257" r:id="rIdBlank"/>
    <p:sldId id="258" r:id="rId1"/>
  </p:sldIdLst>
</p:presentation>"#;
    let rels = r#"<?xml version="1.0"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide2.xml"/>
  <Relationship Id="rIdBlank" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide_blank.xml"/>
</Relationships>"#;
    let slide2 = r#"<?xml version="1.0"?>
<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"
       xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <p:cSld><p:spTree>
    <p:sp>
      <p:nvSpPr><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr>
      <p:txBody><a:p><a:r><a:t>Architecture Overview</a:t></a:r></a:p></p:txBody>
    </p:sp>
    <p:sp>
      <p:nvSpPr><p:nvPr><p:ph type="subTitle"/></p:nvPr></p:nvSpPr>
      <p:txBody><a:p><a:r><a:t>Q4 Plan</a:t></a:r></a:p></p:txBody>
    </p:sp>
    <p:sp>
      <p:nvSpPr><p:nvPr/></p:nvSpPr>
      <p:txBody><a:p><a:r><a:t>Key takeaway</a:t></a:r></a:p></p:txBody>
    </p:sp>
    <p:graphicFrame><a:graphic><a:graphicData><a:tbl>
      <a:tblPr firstRow="1"/>
      <a:tr>
        <a:tc><a:txBody><a:p><a:r><a:t>Stage</a:t></a:r></a:p></a:txBody></a:tc>
        <a:tc><a:txBody><a:p/></a:txBody></a:tc>
        <a:tc><a:txBody><a:p><a:r><a:t>Owner</a:t></a:r></a:p></a:txBody></a:tc>
      </a:tr>
      <a:tr>
        <a:tc><a:txBody><a:p><a:r><a:t>Build</a:t></a:r></a:p></a:txBody></a:tc>
        <a:tc/>
        <a:tc><a:txBody><a:p><a:r><a:t>Core</a:t></a:r></a:p></a:txBody></a:tc>
      </a:tr>
    </a:tbl></a:graphicData></a:graphic></p:graphicFrame>
  </p:spTree></p:cSld>
</p:sld>"#;
    let slide2_rels = r#"<?xml version="1.0"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rIdN" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/notesSlide" Target="../notesSlides/notesSlide1.xml"/>
</Relationships>"#;
    let notes1 = r#"<?xml version="1.0"?>
<p:notes xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"
         xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <p:cSld><p:spTree>
    <p:sp>
      <p:nvSpPr><p:nvPr><p:ph type="body"/></p:nvPr></p:nvSpPr>
      <p:txBody><a:p><a:r><a:t>Remember to mention latency budget.</a:t></a:r></a:p></p:txBody>
    </p:sp>
    <p:sp>
      <p:nvSpPr><p:nvPr><p:ph type="sldNum"/></p:nvPr></p:nvSpPr>
      <p:txBody><a:p><a:r><a:t>1</a:t></a:r></a:p></p:txBody>
    </p:sp>
  </p:spTree></p:cSld>
</p:notes>"#;
    let slide_blank = r#"<?xml version="1.0"?>
<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"
       xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <p:cSld><p:spTree>
    <p:sp>
      <p:nvSpPr><p:nvPr><p:ph type="sldNum"/></p:nvPr></p:nvSpPr>
      <p:txBody><a:p><a:r><a:t>2</a:t></a:r></a:p></p:txBody>
    </p:sp>
  </p:spTree></p:cSld>
</p:sld>"#;
    let slide1 = r#"<?xml version="1.0"?>
<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"
       xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <p:cSld><p:spTree>
    <p:sp>
      <p:nvSpPr><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr>
      <p:txBody><a:p><a:r><a:t>Closing</a:t></a:r></a:p></p:txBody>
    </p:sp>
  </p:spTree></p:cSld>
</p:sld>"#;
    build_zip(&[
        ("ppt/presentation.xml", pres.as_bytes()),
        ("ppt/_rels/presentation.xml.rels", rels.as_bytes()),
        ("ppt/slides/slide1.xml", slide1.as_bytes()),
        ("ppt/slides/slide2.xml", slide2.as_bytes()),
        ("ppt/slides/_rels/slide2.xml.rels", slide2_rels.as_bytes()),
        ("ppt/notesSlides/notesSlide1.xml", notes1.as_bytes()),
        ("ppt/slides/slide_blank.xml", slide_blank.as_bytes()),
    ])
}
