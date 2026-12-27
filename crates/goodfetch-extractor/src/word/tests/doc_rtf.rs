use std::io::{Cursor, Write};

use goodfetch_protocol::convert::ConvertInvalidReason;

use super::super::*;
use super::{build_rho_cycle_cfb, parse_word_document};
use crate::bounded_io::ExpansionLimits;

fn build_synthetic_doc(
    flags: u16,
    cp1252_piece: &[u8],
    utf16_piece: &str,
    papx_runs: &[(u32, u32, u16, bool)],
    summary_title: Option<&str>,
) -> Vec<u8> {
    let mut word_doc = vec![0u8; 512];
    word_doc[0..2].copy_from_slice(&0xA5ECu16.to_le_bytes());
    word_doc[2..4].copy_from_slice(&0x00C1u16.to_le_bytes());
    word_doc[0x0A..0x0C].copy_from_slice(&flags.to_le_bytes());

    word_doc[32..34].copy_from_slice(&14u16.to_le_bytes());
    word_doc[62..64].copy_from_slice(&22u16.to_le_bytes());

    let utf16_units: Vec<u16> = utf16_piece.encode_utf16().collect();
    let total_ccp = u32::try_from(cp1252_piece.len() + utf16_units.len()).expect("ccp fits u32");
    word_doc[76..80].copy_from_slice(&total_ccp.to_le_bytes());
    word_doc[152..154].copy_from_slice(&34u16.to_le_bytes());

    let cp1252_offset = word_doc.len();
    word_doc.extend_from_slice(cp1252_piece);
    if !word_doc.len().is_multiple_of(2) {
        word_doc.push(0);
    }
    let utf16_offset = word_doc.len();
    for unit in &utf16_units {
        word_doc.extend_from_slice(&unit.to_le_bytes());
    }

    let mut table_stream = Vec::new();
    let mut fc_papx = 0u32;
    let mut lcb_papx = 0u32;
    if !papx_runs.is_empty() {
        while !word_doc.len().is_multiple_of(512) {
            word_doc.push(0);
        }
        let page_num = u32::try_from(word_doc.len() / 512).expect("page_num fits u32");
        let mut fkp = vec![0u8; 512];
        let crun = papx_runs.len();
        fkp[511] = u8::try_from(crun).expect("crun fits u8");
        let rgbx_base = 4 * (crun + 1);
        let mut papx_cursor = 508usize;
        for (idx, &(fc_s, fc_e, istd, is_ttp)) in papx_runs.iter().enumerate() {
            fkp[idx * 4..(idx + 1) * 4].copy_from_slice(&fc_s.to_le_bytes());
            if idx + 1 == crun {
                fkp[(idx + 1) * 4..(idx + 2) * 4].copy_from_slice(&fc_e.to_le_bytes());
            }
            let mut grpprl = Vec::new();
            grpprl.extend_from_slice(&istd.to_le_bytes());
            if is_ttp {
                grpprl.extend_from_slice(&0x2417u16.to_le_bytes());
                grpprl.push(1);
            }
            let cb = (grpprl.len() + 1).div_ceil(2);
            let total_bytes = 1 + (cb * 2 - 1);
            papx_cursor -= total_bytes;
            if !papx_cursor.is_multiple_of(2) {
                papx_cursor -= 1;
            }
            fkp[papx_cursor] = u8::try_from(cb).expect("cb fits u8");
            fkp[papx_cursor + 1..papx_cursor + 1 + grpprl.len()].copy_from_slice(&grpprl);
            fkp[rgbx_base + idx * 13] = u8::try_from(papx_cursor / 2).expect("bOffset fits u8");
        }
        word_doc.extend_from_slice(&fkp);

        fc_papx = u32::try_from(table_stream.len()).expect("fc_papx fits u32");
        let first_fc = papx_runs[0].0;
        let last_fc = papx_runs.last().expect("non-empty").1;
        table_stream.extend_from_slice(&first_fc.to_le_bytes());
        table_stream.extend_from_slice(&last_fc.to_le_bytes());
        table_stream.extend_from_slice(&page_num.to_le_bytes());
        lcb_papx = u32::try_from(table_stream.len()).expect("lcb_papx fits u32") - fc_papx;
    }

    let fc_clx = u32::try_from(table_stream.len()).expect("fc_clx fits u32");
    table_stream.push(0x01);
    table_stream.extend_from_slice(&2u16.to_le_bytes());
    table_stream.extend_from_slice(&[0x00, 0x00]);

    let cp_mid = u32::try_from(cp1252_piece.len()).expect("cp_mid fits u32");
    let mut plc_pcd = Vec::new();
    plc_pcd.extend_from_slice(&0u32.to_le_bytes());
    plc_pcd.extend_from_slice(&cp_mid.to_le_bytes());
    plc_pcd.extend_from_slice(&total_ccp.to_le_bytes());

    let fc0 = u32::try_from(cp1252_offset * 2).expect("fc0 fits u32") | 0x4000_0000;
    plc_pcd.extend_from_slice(&[0, 0]);
    plc_pcd.extend_from_slice(&fc0.to_le_bytes());
    plc_pcd.extend_from_slice(&[0, 0]);

    let fc1 = u32::try_from(utf16_offset).expect("fc1 fits u32");
    plc_pcd.extend_from_slice(&[0, 0]);
    plc_pcd.extend_from_slice(&fc1.to_le_bytes());
    plc_pcd.extend_from_slice(&[0, 0]);

    table_stream.push(0x02);
    table_stream.extend_from_slice(&u32::try_from(plc_pcd.len()).expect("len").to_le_bytes());
    table_stream.extend_from_slice(&plc_pcd);
    let lcb_clx = u32::try_from(table_stream.len()).expect("lcb_clx") - fc_clx;

    let rg_fc_start = 154usize;
    word_doc[rg_fc_start + 13 * 8..rg_fc_start + 13 * 8 + 4]
        .copy_from_slice(&fc_papx.to_le_bytes());
    word_doc[rg_fc_start + 13 * 8 + 4..rg_fc_start + 13 * 8 + 8]
        .copy_from_slice(&lcb_papx.to_le_bytes());
    word_doc[rg_fc_start + 33 * 8..rg_fc_start + 33 * 8 + 4].copy_from_slice(&fc_clx.to_le_bytes());
    word_doc[rg_fc_start + 33 * 8 + 4..rg_fc_start + 33 * 8 + 8]
        .copy_from_slice(&lcb_clx.to_le_bytes());

    let mut out = Cursor::new(Vec::new());
    {
        let mut comp = cfb::CompoundFile::create(&mut out).expect("create cfb");
        comp.create_stream("/WordDocument")
            .expect("create WordDocument")
            .write_all(&word_doc)
            .expect("write WordDocument");
        let tbl_name = if (flags & 0x0200) != 0 {
            "/1Table"
        } else {
            "/0Table"
        };
        comp.create_stream(tbl_name)
            .expect("create Table")
            .write_all(&table_stream)
            .expect("write Table");
        if let Some(title) = summary_title {
            let mut summary = vec![0u8; 48];
            summary[0] = 0xFE;
            summary[1] = 0xFF;
            summary[24..28].copy_from_slice(&1u32.to_le_bytes());
            summary[44..48].copy_from_slice(&48u32.to_le_bytes());
            let title_bytes = title.as_bytes();
            let prop_len = u32::try_from(title_bytes.len() + 1).expect("len");
            let section_size = 16 + 8 + prop_len;
            summary.extend_from_slice(&section_size.to_le_bytes());
            summary.extend_from_slice(&1u32.to_le_bytes());
            summary.extend_from_slice(&2u32.to_le_bytes());
            summary.extend_from_slice(&16u32.to_le_bytes());
            summary.extend_from_slice(&30u32.to_le_bytes());
            summary.extend_from_slice(&prop_len.to_le_bytes());
            summary.extend_from_slice(title_bytes);
            summary.push(0);
            comp.create_stream("/\x05SummaryInformation")
                .expect("create SummaryInformation")
                .write_all(&summary)
                .expect("write SummaryInformation");
        }
    }
    out.into_inner()
}

#[test]
fn word_doc_decodes_piece_table_cp1252_utf16_headings_fields_and_tables() {
    let mut cp1252 = Vec::new();
    cp1252.extend_from_slice(b"Title Caf\xe9\r");
    let heading_end = 512 + u32::try_from(cp1252.len()).expect("len");
    cp1252.extend_from_slice(b"Body \x80100 \x13HYPERLINK \"http://evil\"\x14SafeLink\x15\r");

    let utf16 = "日本語\rItem\x07Qty\x07\x07Apple\x075\x07\x07";
    let papx_runs = [(512u32, heading_end, 1u16, false)];

    let doc_bytes = build_synthetic_doc(0x0200, &cp1252, utf16, &papx_runs, Some("Legacy Spec"));

    let parsed = parse_word_document(
        &doc_bytes,
        WordFormat::Doc,
        ExpansionLimits::default(),
        None,
        None,
        &CountedWork::default(),
    )
    .expect("parse valid synthetic .doc");

    assert_eq!(parsed.content_type, DOC_CONTENT_TYPE);

    assert_eq!(parsed.title.as_deref(), Some("Legacy Spec"));
    assert_eq!(
        parsed.headings,
        vec![WordHeading {
            level: 1,
            text: "Title Café".to_owned()
        }]
    );
    assert!(parsed.text.contains("Body €100 SafeLink"));
    assert!(!parsed.text.contains("HYPERLINK"));
    assert!(parsed.text.contains("日本語"));
    assert_eq!(parsed.tables.len(), 1);
    assert_eq!(
        parsed.tables[0].body_rows,
        vec![vec!["Item", "Qty"], vec!["Apple", "5"]]
    );
    assert!(
        parsed
            .markdown
            .contains("| Item | Qty |\n| --- | --- |\n| Apple | 5 |")
    );
}

#[test]
fn word_doc_rejects_encrypted_empty_cfb_rho_fat_cycle_and_piece_amplification() {
    // 1. Encrypted .doc (fEncrypted = 0x0100)
    let enc_doc = build_synthetic_doc(0x0300, b"secret\r", "", &[], None);
    let err = parse_word_document(
        &enc_doc,
        WordFormat::Doc,
        ExpansionLimits::default(),
        None,
        None,
        &CountedWork::default(),
    )
    .expect_err("encrypted .doc must fail");
    assert!(matches!(
        &err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            detail,
            ..
        } if detail.contains("encrypted")
    ));

    // 2. CFB container without WordDocument stream
    let mut empty_cfb = Cursor::new(Vec::new());
    {
        let mut comp = cfb::CompoundFile::create(&mut empty_cfb).expect("create cfb");
        comp.create_stream("/NotWord")
            .expect("create dummy")
            .write_all(b"hi")
            .expect("write");
    }
    let err = parse_word_document(
        empty_cfb.get_ref(),
        WordFormat::Doc,
        ExpansionLimits::default(),
        None,
        None,
        &CountedWork::default(),
    )
    .expect_err("cfb without WordDocument must fail");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        }
    ));

    // 3. Adversarial CFB with rho-shaped FAT cycle: 0 -> 1 -> 2 -> 1
    let bad_cfb = build_rho_cycle_cfb();

    let err = parse_word_document(
        &bad_cfb,
        WordFormat::Doc,
        ExpansionLimits::default(),
        None,
        None,
        &CountedWork::default(),
    )
    .expect_err("rho FAT cycle must be rejected cleanly");
    assert!(matches!(
        &err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            detail,
            ..
        } if detail.contains("cycle")
    ));

    // 3b. Adversarial `.doc` CFB with cyclic directory tree (`root.right_sibling -> 0`).
    let mut dir_cycle_doc = build_synthetic_doc(0x0200, b"hello\r", "", &[], None);
    let sector_shift = u16::from_le_bytes([dir_cycle_doc[30], dir_cycle_doc[31]]);
    let sector_size = 1usize << usize::from(sector_shift);
    let first_dir_sector = u32::from_le_bytes([
        dir_cycle_doc[48],
        dir_cycle_doc[49],
        dir_cycle_doc[50],
        dir_cycle_doc[51],
    ]) as usize;
    let dir_offset = (first_dir_sector + 1) * sector_size;
    dir_cycle_doc[dir_offset + 72..dir_offset + 76].copy_from_slice(&0u32.to_le_bytes());

    let err = parse_word_document(
        &dir_cycle_doc,
        WordFormat::Doc,
        ExpansionLimits::default(),
        None,
        None,
        &CountedWork::default(),
    )
    .expect_err("cyclic directory tree in .doc CFB must be rejected before opening");
    assert!(
        matches!(
            &err,
            ConvertError::Invalid {
                reason: ConvertInvalidReason::UnreadableDocument,
                detail,
                ..
            } if detail.contains("cycle")
        ),
        "expected UnreadableDocument cycle error, got: {err:?}"
    );

    // 4. Piece-table amplification bomb: 200 pieces aliasing the same 512-byte text slice
    let mut word_doc = vec![0u8; 1024];
    word_doc[0..2].copy_from_slice(&0xA5ECu16.to_le_bytes());
    word_doc[0x0A..0x0C].copy_from_slice(&0x0200u16.to_le_bytes());
    word_doc[32..34].copy_from_slice(&14u16.to_le_bytes());
    word_doc[62..64].copy_from_slice(&22u16.to_le_bytes());
    word_doc[76..80].copy_from_slice(&(200u32 * 512).to_le_bytes());
    word_doc[152..154].copy_from_slice(&34u16.to_le_bytes());
    word_doc[512..1024].fill(b'X');

    let mut plc_pcd = Vec::new();
    for i in 0..=200u32 {
        plc_pcd.extend_from_slice(&(i * 512).to_le_bytes());
    }
    let fc_alias = (512u32 * 2) | 0x4000_0000;
    for _ in 0..200 {
        plc_pcd.extend_from_slice(&[0, 0]);
        plc_pcd.extend_from_slice(&fc_alias.to_le_bytes());
        plc_pcd.extend_from_slice(&[0, 0]);
    }
    let mut table_stream = vec![0x02];
    table_stream.extend_from_slice(&u32::try_from(plc_pcd.len()).expect("len").to_le_bytes());
    table_stream.extend_from_slice(&plc_pcd);
    word_doc[154 + 33 * 8..154 + 33 * 8 + 4].copy_from_slice(&0u32.to_le_bytes());
    word_doc[154 + 33 * 8 + 4..154 + 33 * 8 + 8].copy_from_slice(
        &u32::try_from(table_stream.len())
            .expect("len")
            .to_le_bytes(),
    );

    let mut amp_buf = Cursor::new(Vec::new());
    {
        let mut comp = cfb::CompoundFile::create(&mut amp_buf).expect("create cfb");
        comp.create_stream("/WordDocument")
            .expect("wd")
            .write_all(&word_doc)
            .expect("w");
        comp.create_stream("/1Table")
            .expect("tbl")
            .write_all(&table_stream)
            .expect("w");
    }
    let tight = ExpansionLimits {
        max_total_bytes: 16_384,
        max_ratio: 0,
        ..ExpansionLimits::default()
    };
    let err = parse_word_document(
        amp_buf.get_ref(),
        WordFormat::Doc,
        tight,
        None,
        None,
        &CountedWork::default(),
    )
    .expect_err("piece-table amplification bomb must fail with LimitExceeded");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));
}

#[test]
fn word_doc_caps_cell_mark_spam_and_preserves_empty_middle_cell_with_papx() {
    // 1. 0x07 cell-mark spam aliased across 2_000 pieces (> MAX_TOTAL_TABLE_CELLS = 500_000)
    let piece_count = 2_000u32;
    let mut word_doc = vec![0u8; 1024];
    word_doc[0..2].copy_from_slice(&0xA5ECu16.to_le_bytes());
    word_doc[0x0A..0x0C].copy_from_slice(&0x0200u16.to_le_bytes());
    word_doc[32..34].copy_from_slice(&14u16.to_le_bytes());
    word_doc[62..64].copy_from_slice(&22u16.to_le_bytes());
    word_doc[76..80].copy_from_slice(&(piece_count * 512).to_le_bytes());
    word_doc[152..154].copy_from_slice(&34u16.to_le_bytes());
    word_doc[512..1024].fill(0x07);

    let mut plc_pcd = Vec::new();
    for i in 0..=piece_count {
        plc_pcd.extend_from_slice(&(i * 512).to_le_bytes());
    }
    let fc_alias = (512u32 * 2) | 0x4000_0000;
    for _ in 0..piece_count {
        plc_pcd.extend_from_slice(&[0, 0]);
        plc_pcd.extend_from_slice(&fc_alias.to_le_bytes());
        plc_pcd.extend_from_slice(&[0, 0]);
    }
    let mut table_stream = vec![0x02];
    table_stream.extend_from_slice(&u32::try_from(plc_pcd.len()).expect("len").to_le_bytes());
    table_stream.extend_from_slice(&plc_pcd);
    word_doc[154 + 33 * 8..154 + 33 * 8 + 4].copy_from_slice(&0u32.to_le_bytes());
    word_doc[154 + 33 * 8 + 4..154 + 33 * 8 + 8].copy_from_slice(
        &u32::try_from(table_stream.len())
            .expect("len")
            .to_le_bytes(),
    );

    let mut spam_buf = Cursor::new(Vec::new());
    {
        let mut comp = cfb::CompoundFile::create(&mut spam_buf).expect("create cfb");
        comp.create_stream("/WordDocument")
            .expect("wd")
            .write_all(&word_doc)
            .expect("w");
        comp.create_stream("/1Table")
            .expect("tbl")
            .write_all(&table_stream)
            .expect("w");
    }
    let limits = ExpansionLimits {
        max_total_bytes: 8 * 1024 * 1024,
        max_ratio: 0,
        ..ExpansionLimits::default()
    };
    let err = parse_word_document(
        spam_buf.get_ref(),
        WordFormat::Doc,
        limits,
        None,
        None,
        &CountedWork::default(),
    )
    .expect_err("0x07 cell-mark spam must hit MAX_TOTAL_TABLE_CELLS");
    assert!(matches!(
        &err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            detail,
            ..
        } if detail.contains("cell count")
    ));

    // 2. Empty middle cell with PAPX (is_ttp=false) stays in the same row until explicit TTP
    let row_bytes = b"A\x07\x07C\x07\x07";
    let papx_runs = [(512u32, 517u32, 0u16, false), (517u32, 518u32, 0u16, true)];
    let doc_bytes = build_synthetic_doc(0x0200, row_bytes, "", &papx_runs, None);
    let parsed = parse_word_document(
        &doc_bytes,
        WordFormat::Doc,
        ExpansionLimits::default(),
        None,
        None,
        &CountedWork::default(),
    )
    .expect("parse doc with empty middle cell");
    assert_eq!(parsed.tables.len(), 1);
    assert_eq!(parsed.tables[0].body_rows, vec![vec!["A", "", "C"]]);
}

#[test]
fn word_rtf_parses_headings_unicode_bin_skip_codepages_and_tables() {
    let rtf = concat!(
        r"{\rtf1\ansi\ansicpg1252\uc1",
        r"{\fonttbl{\f0 Arial;}}",
        r"{\stylesheet{\s1 Heading 1;}{\s2 Heading 2;}}",
        r"{\info{\title {\b RTF} Overview}{\author Alan Turing}}",
        r"{\*\generator SecretIgnored 1.0}",
        r"\pard\s1 Section One\par",
        r"\pard\outlinelevel1 Subsection\par",
        r"\pard R\'e9sum\'e9 \u8212? \u-10179?\u-8704? ",
        r#"{\field{\*\fldinst HYPERLINK "https://evil.example"}{\fldrslt Visible Link}}"#,
        r"{\pict\bin5 {}\\!after}\par",
        r"\trowd\trhdr\pard\intbl Metric\cell Value\cell\row",
        r"\trowd\pard\intbl Latency\cell 12ms\cell\row",
        r"}",
    );

    let parsed = parse_word_document(
        rtf.as_bytes(),
        WordFormat::Rtf,
        ExpansionLimits::default(),
        None,
        None,
        &CountedWork::default(),
    )
    .expect("parse valid rtf");

    assert_eq!(parsed.title.as_deref(), Some("RTF Overview"));
    assert_eq!(
        parsed.metadata.meta.get("author").map(String::as_str),
        Some("Alan Turing")
    );
    assert_eq!(parsed.encoding.as_deref(), Some("windows-1252"));
    assert_eq!(
        parsed.headings,
        vec![
            WordHeading {
                level: 1,
                text: "Section One".to_owned()
            },
            WordHeading {
                level: 2,
                text: "Subsection".to_owned()
            },
        ]
    );
    assert!(parsed.text.contains("Résumé — 😀 Visible Link"));
    assert!(!parsed.text.contains("SecretIgnored"));
    assert!(!parsed.text.contains("HYPERLINK"));
    assert_eq!(parsed.tables.len(), 1);
    assert_eq!(parsed.tables[0].header_rows, vec![vec!["Metric", "Value"]]);
    assert_eq!(parsed.tables[0].body_rows, vec![vec!["Latency", "12ms"]]);
    assert!(
        parsed
            .markdown
            .contains("| Metric | Value |\n| --- | --- |\n| Latency | 12ms |")
    );
}

#[test]
fn word_rtf_decodes_multibyte_shift_jis_codepage() {
    let rtf = br"{\rtf1\ansi\ansicpg932 \'93\'fa\'96\'7b}";
    let parsed = parse_word_document(
        rtf,
        WordFormat::Rtf,
        ExpansionLimits::default(),
        None,
        None,
        &CountedWork::default(),
    )
    .expect("parse shift_jis rtf");
    assert_eq!(parsed.text, "日本");
    assert_eq!(parsed.encoding.as_deref(), Some("Shift_JIS"));
}

#[test]
fn word_rtf_rejects_bad_bin_deep_nesting_and_corrupt_inputs() {
    let err = parse_word_document(
        br"{\rtf1 \bin-4 abcd}",
        WordFormat::Rtf,
        ExpansionLimits::default(),
        None,
        None,
        &CountedWork::default(),
    )
    .expect_err("negative bin must fail");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        }
    ));

    let err = parse_word_document(
        br"{\rtf1 \bin100 short}",
        WordFormat::Rtf,
        ExpansionLimits::default(),
        None,
        None,
        &CountedWork::default(),
    )
    .expect_err("truncated bin must fail");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        }
    ));

    let tight = ExpansionLimits {
        max_member_bytes: 16,
        ..ExpansionLimits::default()
    };
    let err = parse_word_document(
        br"{\rtf1 \bin32 01234567890123456789012345678901}",
        WordFormat::Rtf,
        tight,
        None,
        None,
        &CountedWork::default(),
    )
    .expect_err("oversized bin must fail with LimitExceeded");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));

    let mut deep = String::from(r"{\rtf1 ");
    for _ in 0..140 {
        deep.push('{');
    }
    for _ in 0..140 {
        deep.push('}');
    }
    deep.push('}');
    let err = parse_word_document(
        deep.as_bytes(),
        WordFormat::Rtf,
        ExpansionLimits::default(),
        None,
        None,
        &CountedWork::default(),
    )
    .expect_err("deep nesting must fail");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));

    for bad in [b"not rtf at all".as_slice(), br"{\rtf1 unclosed"] {
        let err = parse_word_document(
            bad,
            WordFormat::Rtf,
            ExpansionLimits::default(),
            None,
            None,
            &CountedWork::default(),
        )
        .expect_err("corrupt rtf must fail");
        assert!(matches!(
            err,
            ConvertError::Invalid {
                reason: ConvertInvalidReason::UnreadableDocument,
                ..
            }
        ));
    }
}
