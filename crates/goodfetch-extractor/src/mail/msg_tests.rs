use std::io::{Cursor, Write};

use cfb::CompoundFile;
use encoding_rs::WINDOWS_1252;
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::convert::ConvertInvalidReason;

use super::tests::parse_mail;
use super::*;
use crate::bounded_io::ExpansionLimits;

const END_OF_CHAIN: u32 = 0xFFFF_FFFE;
const FREE_SECTOR: u32 = 0xFFFF_FFFF;

fn encode_utf16le_nul(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity((text.len() + 1) * 2);
    for unit in text.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn build_msg_properties_stream(cpid: Option<u32>) -> Vec<u8> {
    let mut buf = vec![0u8; 32];
    if let Some(codepage) = cpid {
        // Property type PT_LONG (0x0003), Property ID PR_INTERNET_CPID (0x3FDE).
        buf.extend_from_slice(&0x0003u16.to_le_bytes());
        buf.extend_from_slice(&0x3FDEu16.to_le_bytes());
        buf.extend_from_slice(&0x0000_0006u32.to_le_bytes());
        buf.extend_from_slice(&codepage.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
    }
    buf
}

fn write_cfb_stream(comp: &mut CompoundFile<Cursor<Vec<u8>>>, path: &str, data: &[u8]) {
    let mut stream = comp.create_stream(path).expect("create cfb stream");
    stream.write_all(data).expect("write cfb stream");
}

fn make_sample_msg_bytes() -> Vec<u8> {
    let cursor = Cursor::new(Vec::new());
    let mut comp = CompoundFile::create(cursor).expect("create cfb");

    write_cfb_stream(
        &mut comp,
        "/__properties_version1.0",
        &build_msg_properties_stream(Some(1252)),
    );
    write_cfb_stream(
        &mut comp,
        "/__substg1.0_0037001F",
        &encode_utf16le_nul("Quarterly Review"),
    );
    write_cfb_stream(
        &mut comp,
        "/__substg1.0_0C1A001F",
        &encode_utf16le_nul("Alice Example"),
    );
    write_cfb_stream(
        &mut comp,
        "/__substg1.0_0C1F001F",
        &encode_utf16le_nul("alice@example.com"),
    );
    write_cfb_stream(
        &mut comp,
        "/__substg1.0_0E04001F",
        &encode_utf16le_nul("bob@example.com"),
    );
    // Windows-1252 `café` in String8 (`001E`) to verify codepage decoding via `decode_text_bytes`.
    write_cfb_stream(&mut comp, "/__substg1.0_1000001E", b"Hello from Caf\xe9!\0");
    write_cfb_stream(&mut comp, "/__substg1.0_10130102", b"<p>HTML body</p>");

    // Attachment #00000002 created BEFORE #00000000 to verify deterministic index sorting.
    comp.create_storage("/__attach_version1.0_#00000002")
        .expect("att 2 storage");
    write_cfb_stream(
        &mut comp,
        "/__attach_version1.0_#00000002/__substg1.0_3707001F",
        &encode_utf16le_nul("second.pdf"),
    );
    write_cfb_stream(
        &mut comp,
        "/__attach_version1.0_#00000002/__substg1.0_370E001F",
        &encode_utf16le_nul("application/pdf"),
    );
    write_cfb_stream(
        &mut comp,
        "/__attach_version1.0_#00000002/__substg1.0_37010102",
        b"%PDF-1.4\nsecond",
    );

    // Attachment #00000000: valid first PDF.
    comp.create_storage("/__attach_version1.0_#00000000")
        .expect("att 0 storage");
    write_cfb_stream(
        &mut comp,
        "/__attach_version1.0_#00000000/__substg1.0_3707001F",
        &encode_utf16le_nul("first.pdf"),
    );
    write_cfb_stream(
        &mut comp,
        "/__attach_version1.0_#00000000/__substg1.0_37010102",
        b"%PDF-1.4\nfirst",
    );

    // Attachment #00000001: traversal filename -> Refused(PathTraversal).
    comp.create_storage("/__attach_version1.0_#00000001")
        .expect("att 1 storage");
    write_cfb_stream(
        &mut comp,
        "/__attach_version1.0_#00000001/__substg1.0_3707001F",
        &encode_utf16le_nul("../evil.exe"),
    );
    write_cfb_stream(
        &mut comp,
        "/__attach_version1.0_#00000001/__substg1.0_37010102",
        b"MZevil",
    );

    // Attachment #00000003: missing payload stream -> Refused(MalformedPart).
    comp.create_storage("/__attach_version1.0_#00000003")
        .expect("att 3 storage");
    write_cfb_stream(
        &mut comp,
        "/__attach_version1.0_#00000003/__substg1.0_3707001F",
        &encode_utf16le_nul("broken.bin"),
    );

    comp.into_inner().into_inner()
}

fn read_u32_le(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

#[test]
fn msg_parses_mapi_properties_and_attachments_in_order() {
    let msg_bytes = make_sample_msg_bytes();
    let work = CountedWork::default();
    let mut budget = ExpansionBudget::new(ExpansionLimits::default(), msg_bytes.len());
    let mailbox = parse_mail(
        &msg_bytes,
        MailFormat::Msg,
        "review.msg",
        None,
        &mut budget,
        &work,
    )
    .expect("valid msg");

    assert_eq!(mailbox.format.content_type(), "application/vnd.ms-outlook");

    assert_eq!(work.read(Row::PageDocumentParses), 1);
    assert_eq!(mailbox.messages.len(), 1);
    let msg = &mailbox.messages[0];
    assert_eq!(msg.headers.subject.as_deref(), Some("Quarterly Review"));
    assert_eq!(
        msg.headers.from.as_deref(),
        Some("Alice Example <alice@example.com>")
    );
    assert_eq!(msg.headers.to.as_deref(), Some("bob@example.com"));
    assert_eq!(msg.plain_body.as_deref(), Some("Hello from Café!"));
    assert_eq!(msg.html_body.as_deref(), Some("<p>HTML body</p>"));

    assert_eq!(msg.attachments.len(), 4);
    assert_eq!(msg.attachments[0].position, 1);
    assert_eq!(
        msg.attachments[0].origin,
        "review.msg#attachment/1:first.pdf"
    );
    assert_eq!(msg.attachments[0].content_type, "application/pdf");
    assert_eq!(
        msg.attachments[0].extracted_bytes(),
        Some(b"%PDF-1.4\nfirst".as_slice())
    );

    assert_eq!(msg.attachments[1].position, 2);
    assert_eq!(
        msg.attachments[1].refusal_reason(),
        Some(AttachmentRefusalReason::PathTraversal)
    );

    assert_eq!(msg.attachments[2].position, 3);
    assert_eq!(
        msg.attachments[2].origin,
        "review.msg#attachment/3:second.pdf"
    );
    assert_eq!(
        msg.attachments[2].extracted_bytes(),
        Some(b"%PDF-1.4\nsecond".as_slice())
    );

    assert_eq!(msg.attachments[3].position, 4);
    assert_eq!(
        msg.attachments[3].refusal_reason(),
        Some(AttachmentRefusalReason::MalformedPart)
    );
}

#[test]
fn msg_rejects_cfb_lasso_fat_cycle_and_directory_cycle_and_non_mapi_cfb() {
    // 1. Non-MAPI CFB fails closed.
    let mut non_mapi = CompoundFile::create(Cursor::new(Vec::new())).expect("create cfb");
    write_cfb_stream(&mut non_mapi, "/WordDocument", b"not an outlook msg");
    let non_mapi_bytes = non_mapi.into_inner().into_inner();
    let work = CountedWork::default();
    let mut budget = ExpansionBudget::new(ExpansionLimits::default(), non_mapi_bytes.len());
    let err = parse_mail(
        &non_mapi_bytes,
        MailFormat::Msg,
        "fake.msg",
        None,
        &mut budget,
        &work,
    )
    .expect_err("non-MAPI CFB must fail");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        }
    ));

    // 2. Crafted CFB v3 FAT lasso cycle (`sector A -> sector B -> sector B`):
    //    `cfb 0.17.0` only checks `current == first` and would infinite-loop without preflight!
    let mut lasso_bytes = make_sample_msg_bytes();
    let sector_shift = u16::from_le_bytes([lasso_bytes[30], lasso_bytes[31]]);
    let sector_size = 1usize << usize::from(sector_shift);
    let fat_sector = read_u32_le(&lasso_bytes, 76) as usize;
    let fat_offset = (fat_sector + 1) * sector_size;
    // Patch two entries inside the FAT sector into a lasso cycle: slot 0 -> 1, slot 1 -> 1.
    lasso_bytes[fat_offset..fat_offset + 4].copy_from_slice(&1u32.to_le_bytes());
    lasso_bytes[fat_offset + 4..fat_offset + 8].copy_from_slice(&1u32.to_le_bytes());

    let mut cycle_budget = ExpansionBudget::new(ExpansionLimits::default(), lasso_bytes.len());
    let err = parse_mail(
        &lasso_bytes,
        MailFormat::Msg,
        "lasso.msg",
        None,
        &mut cycle_budget,
        &work,
    )
    .expect_err("CFB FAT lasso cycle must fail closed immediately");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        }
    ));

    // 3. Crafted CFB directory cycle (`root.right_sibling -> 0`).
    let mut dir_cycle_bytes = make_sample_msg_bytes();
    let first_dir_sector = read_u32_le(&dir_cycle_bytes, 48) as usize;
    let dir_offset = (first_dir_sector + 1) * sector_size;
    dir_cycle_bytes[dir_offset + 72..dir_offset + 76].copy_from_slice(&0u32.to_le_bytes());

    let mut dir_budget = ExpansionBudget::new(ExpansionLimits::default(), dir_cycle_bytes.len());
    let err = parse_mail(
        &dir_cycle_bytes,
        MailFormat::Msg,
        "dir-cycle.msg",
        None,
        &mut dir_budget,
        &work,
    )
    .expect_err("CFB directory cycle must fail closed");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        }
    ));
}

#[test]
fn msg_rejects_cfb_permissive_minifat_difat_and_duplicate_fat0_bypasses() {
    let base = make_sample_msg_bytes();
    let sector_shift = u16::from_le_bytes([base[30], base[31]]);
    let sector_size = 1usize << usize::from(sector_shift);
    let entries_per_sector = sector_size / 4;
    let work = CountedWork::default();

    // 1. MiniFAT skip bypass: `num_minifat_sectors == 0` while `first_minifat_sector != END_OF_CHAIN`
    //    pointing to a MiniFAT lasso cycle (`0 -> 1 -> 1`).
    let mut minifat_bypass = base.clone();
    let first_minifat = read_u32_le(&minifat_bypass, 60);
    assert_ne!(first_minifat, END_OF_CHAIN, "sample msg must have MiniFAT");
    minifat_bypass[64..68].copy_from_slice(&0u32.to_le_bytes());
    let minifat_offset = (first_minifat as usize + 1) * sector_size;
    minifat_bypass[minifat_offset..minifat_offset + 4].copy_from_slice(&1u32.to_le_bytes());
    minifat_bypass[minifat_offset + 4..minifat_offset + 8].copy_from_slice(&1u32.to_le_bytes());

    let mut budget = ExpansionBudget::new(ExpansionLimits::default(), minifat_bypass.len());
    let err = parse_mail(
        &minifat_bypass,
        MailFormat::Msg,
        "minifat-bypass.msg",
        None,
        &mut budget,
        &work,
    )
    .expect_err("MiniFAT lasso with num_minifat_sectors=0 must fail closed");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        }
    ));

    // 2. DIFAT skip bypass: `num_difat_sectors == 0` while `first_difat_sector != END_OF_CHAIN`
    //    pointing to a DIFAT sector that loads a FAT sector containing a lasso cycle.
    let mut difat_bypass = base.clone();
    let min_sectors = entries_per_sector + 4;
    while (difat_bypass.len() - sector_size) / sector_size < min_sectors {
        difat_bypass.extend(std::iter::repeat_n(0u8, sector_size));
    }
    let difat_sec = u32::try_from((difat_bypass.len() - sector_size) / sector_size).expect("u32");
    let bad_fat_sec = difat_sec + 1;
    let mut difat_sector_bytes = vec![0xFFu8; sector_size];
    difat_sector_bytes[0..4].copy_from_slice(&bad_fat_sec.to_le_bytes());
    difat_sector_bytes[(entries_per_sector - 1) * 4..sector_size]
        .copy_from_slice(&END_OF_CHAIN.to_le_bytes());
    difat_bypass.extend_from_slice(&difat_sector_bytes);

    let mut bad_fat_bytes = vec![0xFFu8; sector_size];
    let lasso_target = u32::try_from(entries_per_sector + 1).expect("u32");
    bad_fat_bytes[0..4].copy_from_slice(&lasso_target.to_le_bytes());
    bad_fat_bytes[4..8].copy_from_slice(&lasso_target.to_le_bytes());
    difat_bypass.extend_from_slice(&bad_fat_bytes);

    difat_bypass[68..72].copy_from_slice(&difat_sec.to_le_bytes());
    difat_bypass[72..76].copy_from_slice(&0u32.to_le_bytes());

    let mut budget = ExpansionBudget::new(ExpansionLimits::default(), difat_bypass.len());
    let err = parse_mail(
        &difat_bypass,
        MailFormat::Msg,
        "difat-bypass.msg",
        None,
        &mut budget,
        &work,
    )
    .expect_err("DIFAT chain with num_difat_sectors=0 must fail closed");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        }
    ));

    // 3. Duplicate FAT sector `0` index desync bypass: header DIFAT `[0, 0, fat1, FREE...]`
    //    where `fat1` holds a lasso cycle (`128 -> 129 -> 129`) that would shift indices
    //    under `cfb::Validation::Permissive`.
    let mut dup_fat0 = base;
    let fat0 = read_u32_le(&dup_fat0, 76);
    assert_eq!(fat0, 0, "sample msg header DIFAT[0] should be sector 0");
    while (dup_fat0.len() - sector_size) / sector_size < min_sectors {
        dup_fat0.extend(std::iter::repeat_n(0u8, sector_size));
    }
    let fat1 = u32::try_from((dup_fat0.len() - sector_size) / sector_size).expect("u32");
    dup_fat0.extend_from_slice(&bad_fat_bytes);

    dup_fat0[76..80].copy_from_slice(&0u32.to_le_bytes());
    dup_fat0[80..84].copy_from_slice(&0u32.to_le_bytes());
    dup_fat0[84..88].copy_from_slice(&fat1.to_le_bytes());
    for slot in 3..109 {
        let off = 76 + slot * 4;
        dup_fat0[off..off + 4].copy_from_slice(&FREE_SECTOR.to_le_bytes());
    }

    let mut budget = ExpansionBudget::new(ExpansionLimits::default(), dup_fat0.len());
    let err = parse_mail(
        &dup_fat0,
        MailFormat::Msg,
        "dup-fat0.msg",
        None,
        &mut budget,
        &work,
    )
    .expect_err("duplicate FAT sector 0 in DIFAT must fail closed");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        }
    ));
}

#[test]
fn msg_short_circuits_unicode_mapi_properties_over_undecodable_ansi_fallbacks() {
    let mut comp = CompoundFile::create(Cursor::new(Vec::new())).expect("create cfb");
    // Deliberately omit `__properties_version1.0` so non-UTF-8 ANSI (`001E`) streams
    // have no codepage and would fail with `EncodingUnresolved` if eagerly decoded.
    write_cfb_stream(
        &mut comp,
        "/__substg1.0_0037001F",
        &encode_utf16le_nul("Unicode Priority"),
    );
    write_cfb_stream(
        &mut comp,
        "/__substg1.0_0C1F001F",
        &encode_utf16le_nul("alice@example.com"),
    );
    write_cfb_stream(&mut comp, "/__substg1.0_5D01001E", b"Caf\xe9@example.com\0");
    write_cfb_stream(
        &mut comp,
        "/__substg1.0_1000001F",
        &encode_utf16le_nul("Body text"),
    );

    comp.create_storage("/__attach_version1.0_#00000000")
        .expect("att 0 storage");
    write_cfb_stream(
        &mut comp,
        "/__attach_version1.0_#00000000/__substg1.0_3707001F",
        &encode_utf16le_nul("résumé.pdf"),
    );
    write_cfb_stream(
        &mut comp,
        "/__attach_version1.0_#00000000/__substg1.0_3704001E",
        b"r\xE9sum\xE9.pdf\0",
    );
    write_cfb_stream(
        &mut comp,
        "/__attach_version1.0_#00000000/__substg1.0_37010102",
        b"%PDF-1.4\nok",
    );

    let bytes = comp.into_inner().into_inner();
    let work = CountedWork::default();
    let mut budget = ExpansionBudget::new(ExpansionLimits::default(), bytes.len());
    let mailbox = parse_mail(
        &bytes,
        MailFormat::Msg,
        "unicode-priority.msg",
        None,
        &mut budget,
        &work,
    )
    .expect("valid Unicode primary properties must short-circuit undecodable ANSI fallbacks");

    let msg = &mailbox.messages[0];
    assert_eq!(msg.headers.from.as_deref(), Some("alice@example.com"));
    assert_eq!(msg.attachments.len(), 1);
    assert_eq!(
        msg.attachments[0].normalized_filename.as_deref(),
        Some("résumé.pdf")
    );

    // Also verify ADR 0119 forced encoding retry works for undeclared ANSI `.msg` bodies.
    let mut ansi_comp = CompoundFile::create(Cursor::new(Vec::new())).expect("create cfb");
    write_cfb_stream(&mut ansi_comp, "/__substg1.0_1000001E", b"Caf\xe9\0");
    let ansi_bytes = ansi_comp.into_inner().into_inner();

    let mut budget_unresolved = ExpansionBudget::new(ExpansionLimits::default(), ansi_bytes.len());
    let err = parse_mail(
        &ansi_bytes,
        MailFormat::Msg,
        "undeclared.msg",
        None,
        &mut budget_unresolved,
        &work,
    )
    .expect_err("undeclared non-UTF-8 ANSI body without forced encoding must fail");
    assert!(matches!(err, ConvertError::EncodingUnresolved { .. }));

    let mut budget_forced = ExpansionBudget::new(ExpansionLimits::default(), ansi_bytes.len());
    let retried = parse_mail(
        &ansi_bytes,
        MailFormat::Msg,
        "undeclared.msg",
        Some(WINDOWS_1252),
        &mut budget_forced,
        &work,
    )
    .expect("forced windows-1252 retry succeeds");
    assert_eq!(retried.messages[0].plain_body.as_deref(), Some("Café"));
}
