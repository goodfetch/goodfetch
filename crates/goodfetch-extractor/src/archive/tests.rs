use std::io::{Cursor, Write};

use flate2::Compression;
use flate2::write::GzEncoder;
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::convert::ConvertInvalidReason;
use tar::{Builder as TarBuilder, EntryType, Header as TarHeader};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use super::*;
use crate::bounded_io::ExpansionLimits;

impl ArchiveMember {
    const fn is_extracted(&self) -> bool {
        matches!(self.outcome, MemberOutcome::Extracted { .. })
    }

    const fn refusal_reason(&self) -> Option<MemberRefusalReason> {
        match self.outcome {
            MemberOutcome::Extracted { .. } => None,
            MemberOutcome::Refused { reason, .. } => Some(reason),
        }
    }
}

pub(crate) fn detect_archive_format(
    content_type: Option<&str>,
    filename: Option<&str>,
    bytes: &[u8],
) -> Option<ArchiveFormat> {
    if let Some(format) = content_type.and_then(ArchiveFormat::from_content_type) {
        return Some(format);
    }
    if let Some(name) = filename {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".tar.gz")
            || std::path::Path::new(name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("tgz"))
        {
            return Some(ArchiveFormat::TarGz);
        }
        if lower.ends_with(".tar.zst")
            || std::path::Path::new(name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("tzst"))
        {
            return Some(ArchiveFormat::TarZst);
        }
        if std::path::Path::new(name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("tar"))
        {
            return Some(ArchiveFormat::Tar);
        }
        if std::path::Path::new(name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
        {
            return Some(ArchiveFormat::Zip);
        }
    }
    if bytes.starts_with(b"PK\x03\x04")
        || bytes.starts_with(b"PK\x05\x06")
        || bytes.starts_with(b"PK\x07\x08")
    {
        return Some(ArchiveFormat::Zip);
    }
    if bytes.starts_with(&[0x1F, 0x8B]) {
        return Some(ArchiveFormat::TarGz);
    }
    if bytes.starts_with(&[0x28, 0xB5, 0x2F, 0xFD]) {
        return Some(ArchiveFormat::TarZst);
    }
    if bytes.len() >= 263 && &bytes[257..262] == b"ustar" {
        return Some(ArchiveFormat::Tar);
    }
    None
}

pub(crate) fn parse_archive(
    bytes: &[u8],
    format: ArchiveFormat,
    origin: &str,
    budget: &mut ExpansionBudget,
    work: &CountedWork,
) -> Result<ParsedArchive, ConvertError> {
    let mut depth_guard = budget.enter_depth()?;
    parse_archive_within_depth(bytes, format, origin, &mut depth_guard, work)
}

fn make_zip(entries: &[(&str, &[u8], SimpleFileOptions)]) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = ZipWriter::new(&mut cursor);
        for (name, data, options) in entries {
            writer.start_file(*name, *options).expect("start zip file");
            writer.write_all(data).expect("write zip entry");
        }
        writer.finish().expect("finish zip");
    }
    cursor.into_inner()
}

fn make_tar_bytes(build: impl FnOnce(&mut TarBuilder<Vec<u8>>)) -> Vec<u8> {
    let mut builder = TarBuilder::new(Vec::new());
    build(&mut builder);
    builder.into_inner().expect("finish tar")
}

fn append_tar_file(builder: &mut TarBuilder<Vec<u8>>, path: &str, data: &[u8]) {
    let mut header = TarHeader::new_gnu();
    header.set_entry_type(EntryType::Regular);
    header.set_size(data.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    // Write raw header name bytes directly to allow adversarial paths (`../`, `/etc/passwd`).
    append_tar_raw_entry(builder, header, path, data);
}

fn append_tar_raw_entry(
    builder: &mut TarBuilder<Vec<u8>>,
    mut header: TarHeader,
    raw_path: &str,
    data: &[u8],
) {
    let raw = header.as_mut_bytes();
    let name_bytes = raw_path.as_bytes();
    let copy_len = name_bytes.len().min(100);
    raw[..copy_len].copy_from_slice(&name_bytes[..copy_len]);
    raw[copy_len..100].fill(0);
    header.set_cksum();
    builder.append(&header, data).expect("append raw tar entry");
}

fn gzip_compress(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(bytes).expect("gzip write");
    encoder.finish().expect("gzip finish")
}

fn zstd_compress(bytes: &[u8]) -> Vec<u8> {
    zstd::stream::encode_all(Cursor::new(bytes), 1).expect("zstd compress")
}

#[test]
fn detect_archive_format_matches_mime_extension_and_magic() {
    assert_eq!(
        detect_archive_format(Some("application/zip"), None, b""),
        Some(ArchiveFormat::Zip)
    );
    assert_eq!(
        detect_archive_format(Some("application/x-tar"), None, b""),
        Some(ArchiveFormat::Tar)
    );
    assert_eq!(
        detect_archive_format(Some("application/gzip"), None, b""),
        Some(ArchiveFormat::TarGz)
    );
    assert_eq!(
        detect_archive_format(Some("application/zstd"), None, b""),
        Some(ArchiveFormat::TarZst)
    );
    assert_eq!(
        detect_archive_format(None, Some("bundle.tar.gz"), b""),
        Some(ArchiveFormat::TarGz)
    );
    assert_eq!(
        detect_archive_format(None, Some("bundle.tgz"), b""),
        Some(ArchiveFormat::TarGz)
    );
    assert_eq!(
        detect_archive_format(None, Some("bundle.tar.zst"), b""),
        Some(ArchiveFormat::TarZst)
    );
    assert_eq!(
        detect_archive_format(None, Some("bundle.tar"), b""),
        Some(ArchiveFormat::Tar)
    );
    assert_eq!(
        detect_archive_format(None, Some("bundle.zip"), b""),
        Some(ArchiveFormat::Zip)
    );
    assert_eq!(
        detect_archive_format(None, None, b"PK\x03\x04rest"),
        Some(ArchiveFormat::Zip)
    );
    assert_eq!(
        detect_archive_format(None, None, &[0x1F, 0x8B, 0x08, 0x00]),
        Some(ArchiveFormat::TarGz)
    );
    assert_eq!(
        detect_archive_format(None, None, &[0x28, 0xB5, 0x2F, 0xFD, 0x00]),
        Some(ArchiveFormat::TarZst)
    );
    assert_eq!(
        detect_archive_format(None, Some("notes.txt"), b"hello"),
        None
    );
}

#[test]
fn zip_archive_preserves_order_identity_mime_and_counts_one_parse() {
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let pdf1 = b"%PDF-1.4\nfirst pdf\n";
    let pdf2 = b"%PDF-1.4\nsecond pdf\n";
    let zip_bytes = make_zip(&[
        ("docs/first.pdf", pdf1, opts),
        ("notes.txt", b"hello archive", opts),
        ("docs/second.pdf", pdf2, opts),
    ]);

    let work = CountedWork::default();
    let mut budget = ExpansionBudget::new(ExpansionLimits::default(), zip_bytes.len());
    let parsed = parse_archive(
        &zip_bytes,
        ArchiveFormat::Zip,
        "bundle.zip",
        &mut budget,
        &work,
    )
    .expect("valid zip");

    assert_eq!(work.read(Row::PageDocumentParses), 1);
    assert_eq!(work.read(Row::PageParses), 0);
    assert_eq!(parsed.format, ArchiveFormat::Zip);
    assert_eq!(parsed.format.content_type(), ZIP_CONTENT_TYPE);
    assert_eq!(parsed.origin, "bundle.zip");
    assert_eq!(parsed.members.len(), 3);

    assert_eq!(parsed.members[0].parent, "bundle.zip");
    assert_eq!(parsed.members[0].position, 1);
    assert_eq!(parsed.members[0].origin, "bundle.zip#1:docs/first.pdf");
    assert_eq!(
        parsed.members[0].normalized_path.as_deref(),
        Some("docs/first.pdf")
    );
    assert_eq!(
        parsed.members[0].content_type.as_deref(),
        Some("application/pdf")
    );
    assert_eq!(parsed.members[0].extracted_bytes(), Some(pdf1.as_slice()));

    assert_eq!(parsed.members[1].position, 2);
    assert_eq!(parsed.members[1].origin, "bundle.zip#2:notes.txt");
    assert_eq!(
        parsed.members[1].content_type.as_deref(),
        Some("text/plain")
    );

    assert_eq!(parsed.members[2].position, 3);
    assert_eq!(parsed.members[2].origin, "bundle.zip#3:docs/second.pdf");
    assert_eq!(parsed.members[2].extracted_bytes(), Some(pdf2.as_slice()));
    assert_eq!(parsed.omissions().len(), 0);
    assert!(parsed.render_text().contains("docs/first.pdf"));
    assert!(parsed.render_markdown().contains("`docs/second.pdf`"));
    assert_eq!(budget.depth(), 0);
}

#[test]
fn tar_tar_gz_and_tar_zst_round_trip_with_order_and_provenance() {
    let tar_bytes = make_tar_bytes(|builder| {
        append_tar_file(builder, "alpha.pdf", b"%PDF-1.4\nalpha");
        append_tar_file(builder, "sub/beta.txt", b"beta text");
    });
    let tar_gz_bytes = gzip_compress(&tar_bytes);
    let tar_zst_bytes = zstd_compress(&tar_bytes);

    for (format, input, origin) in [
        (ArchiveFormat::Tar, tar_bytes.as_slice(), "pack.tar"),
        (ArchiveFormat::TarGz, tar_gz_bytes.as_slice(), "pack.tar.gz"),
        (
            ArchiveFormat::TarZst,
            tar_zst_bytes.as_slice(),
            "pack.tar.zst",
        ),
    ] {
        let work = CountedWork::default();
        let mut budget = ExpansionBudget::new(ExpansionLimits::default(), input.len());
        let parsed = parse_archive(input, format, origin, &mut budget, &work).expect("valid tar");
        assert_eq!(work.read(Row::PageDocumentParses), 1);
        assert_eq!(parsed.members.len(), 2);
        assert_eq!(parsed.members[0].position, 1);
        assert_eq!(parsed.members[0].origin, format!("{origin}#1:alpha.pdf"));
        assert_eq!(
            parsed.members[0].extracted_bytes(),
            Some(b"%PDF-1.4\nalpha".as_slice())
        );
        assert_eq!(parsed.members[1].position, 2);
        assert_eq!(parsed.members[1].origin, format!("{origin}#2:sub/beta.txt"));
        assert_eq!(
            parsed.members[1].extracted_bytes(),
            Some(b"beta text".as_slice())
        );
    }
}

#[test]
fn zip_rejects_traversal_symlinks_special_files_and_normalized_duplicates_without_shifting_siblings()
 {
    let regular = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = ZipWriter::new(&mut cursor);
        for (name, data) in [
            ("good1.pdf", b"%PDF-1.4\none".as_slice()),
            ("../escape.txt", b"evil".as_slice()),
            ("/etc/passwd", b"root:x:0:0".as_slice()),
            ("C:\\Windows\\win.ini", b"[fonts]".as_slice()),
        ] {
            writer.start_file(name, regular).expect("start zip file");
            writer.write_all(data).expect("write zip entry");
        }
        writer
            .add_symlink("link.txt", "/etc/shadow", regular)
            .expect("add symlink");
        writer
            .start_file("pipe.fifo", regular)
            .expect("start fifo placeholder");
        writer
            .start_file("./good1.pdf", regular)
            .expect("start normalized dup");
        writer.write_all(b"%PDF-1.4\ndup").expect("write dup");
        writer
            .start_file("good2.pdf", regular)
            .expect("start good2");
        writer.write_all(b"%PDF-1.4\ntwo").expect("write good2");
        writer.finish().expect("finish zip");
    }
    let mut zip_bytes = cursor.into_inner();
    // Patch `pipe.fifo` central directory entry external_attributes to Unix FIFO (`S_IFIFO = 0o010644`).
    let fifo_cd = zip_bytes
        .windows(b"pipe.fifo".len())
        .rposition(|w| w == b"pipe.fifo")
        .expect("fifo cdfh name")
        - 46;
    assert_eq!(&zip_bytes[fifo_cd..fifo_cd + 4], b"PK\x01\x02");
    zip_bytes[fifo_cd + 5] = 3; // version_made_by host OS = Unix
    zip_bytes[fifo_cd + 38..fifo_cd + 42].copy_from_slice(&(0o010_644u32 << 16).to_le_bytes());

    let work = CountedWork::default();
    let mut budget = ExpansionBudget::new(ExpansionLimits::default(), zip_bytes.len());
    let parsed = parse_archive(
        &zip_bytes,
        ArchiveFormat::Zip,
        "mixed.zip",
        &mut budget,
        &work,
    )
    .expect("mixed zip parses with per-member refusals");

    assert_eq!(parsed.members.len(), 8);
    assert!(parsed.members[0].is_extracted());
    assert_eq!(parsed.members[0].position, 1);

    assert_eq!(
        parsed.members[1].refusal_reason(),
        Some(MemberRefusalReason::PathTraversal)
    );
    assert_eq!(parsed.members[1].position, 2);

    assert_eq!(
        parsed.members[2].refusal_reason(),
        Some(MemberRefusalReason::PathTraversal)
    );
    assert_eq!(parsed.members[2].position, 3);

    assert_eq!(
        parsed.members[3].refusal_reason(),
        Some(MemberRefusalReason::PathTraversal)
    );
    assert_eq!(parsed.members[3].position, 4);

    assert_eq!(
        parsed.members[4].refusal_reason(),
        Some(MemberRefusalReason::Symlink)
    );
    assert_eq!(parsed.members[4].position, 5);

    assert_eq!(
        parsed.members[5].refusal_reason(),
        Some(MemberRefusalReason::SpecialFile)
    );
    assert_eq!(parsed.members[5].position, 6);

    assert_eq!(
        parsed.members[6].refusal_reason(),
        Some(MemberRefusalReason::DuplicateName)
    );
    assert_eq!(parsed.members[6].position, 7);

    assert!(parsed.members[7].is_extracted());
    assert_eq!(parsed.members[7].position, 8);
    assert_eq!(
        parsed.members[7].extracted_bytes(),
        Some(b"%PDF-1.4\ntwo".as_slice())
    );
    assert_eq!(parsed.omissions().len(), 6);
}

#[test]
fn only_unsafe_directories_take_a_member_position() {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for path in ["safe/", "/escape/"] {
        writer
            .add_directory(path, SimpleFileOptions::default())
            .expect("zip directory");
    }
    writer
        .start_file("safe/a.txt", SimpleFileOptions::default())
        .expect("zip file");
    writer.write_all(b"kept").expect("zip payload");
    let zip = writer.finish().expect("finish zip").into_inner();
    let tar = make_tar_bytes(|builder| {
        for path in ["safe/", "/escape/"] {
            let mut directory = TarHeader::new_gnu();
            directory.set_entry_type(EntryType::Directory);
            directory.set_size(0);
            append_tar_raw_entry(builder, directory, path, b"");
        }
        append_tar_file(builder, "safe/a.txt", b"kept");
    });

    for (format, bytes) in [(ArchiveFormat::Zip, zip), (ArchiveFormat::Tar, tar)] {
        let parsed = parse_archive(
            &bytes,
            format,
            "parent",
            &mut ExpansionBudget::new(ExpansionLimits::default(), bytes.len()),
            &CountedWork::default(),
        )
        .expect("directories preserve siblings");
        assert_eq!(parsed.members.len(), 2);
        assert_eq!(parsed.members[0].origin, "parent#1:/escape/");
        assert_eq!(
            parsed.members[0].refusal_reason(),
            Some(MemberRefusalReason::PathTraversal)
        );
        assert_eq!(parsed.members[1].origin, "parent#2:safe/a.txt");
        assert_eq!(
            parsed.members[1].extracted_bytes(),
            Some(b"kept".as_slice())
        );
    }
}

#[test]
fn zip_rejects_exact_raw_duplicate_central_directory_entries() {
    let regular = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    let mut zip_bytes = make_zip(&[
        ("dup1.txt", b"first", regular),
        ("dup2.txt", b"second", regular),
    ]);
    // Patch the second entry's raw filename in both local and central headers so both are `dup1.txt`.
    let lfh_pos = zip_bytes
        .windows(b"dup2.txt".len())
        .position(|w| w == b"dup2.txt")
        .expect("lfh dup2");
    zip_bytes[lfh_pos..lfh_pos + b"dup1.txt".len()].copy_from_slice(b"dup1.txt");
    let cd_pos = zip_bytes
        .windows(b"dup2.txt".len())
        .rposition(|w| w == b"dup2.txt")
        .expect("cd dup2");
    zip_bytes[cd_pos..cd_pos + b"dup1.txt".len()].copy_from_slice(b"dup1.txt");

    let work = CountedWork::default();
    let mut budget = ExpansionBudget::new(ExpansionLimits::default(), zip_bytes.len());
    let err = parse_archive(
        &zip_bytes,
        ArchiveFormat::Zip,
        "dup.zip",
        &mut budget,
        &work,
    )
    .expect_err("raw duplicate ZIP central directory entry must fail closed");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        }
    ));
}

#[test]
fn zip_refuses_corrupt_crc_and_encrypted_members_without_aborting_siblings() {
    let regular = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    let mut zip_bytes = make_zip(&[
        ("ok1.txt", b"alpha", regular),
        ("bad_crc.txt", b"corrupt-me", regular),
        ("./locked.txt", b"secret-bytes", regular),
        ("locked.txt", b"duplicate", regular),
        ("ok2.txt", b"omega", regular),
    ]);

    // Corrupt a payload byte inside `bad_crc.txt` so CRC-32 verification fails on read.
    let bad_pos = zip_bytes
        .windows(b"corrupt-me".len())
        .position(|w| w == b"corrupt-me")
        .expect("payload present");
    zip_bytes[bad_pos] ^= 0xFF;

    // Set general-purpose bit 0 (encrypted flag) on both the local header and
    // central directory header for `./locked.txt`.
    let lfh_pos = zip_bytes
        .windows(b"./locked.txt".len())
        .position(|w| w == b"./locked.txt")
        .expect("lfh filename")
        - 30;
    assert_eq!(&zip_bytes[lfh_pos..lfh_pos + 4], b"PK\x03\x04");
    zip_bytes[lfh_pos + 6] |= 0x01;

    let cd_pos = zip_bytes
        .windows(b"./locked.txt".len())
        .rposition(|w| w == b"./locked.txt")
        .expect("cdfh filename")
        - 46;
    assert_eq!(&zip_bytes[cd_pos..cd_pos + 4], b"PK\x01\x02");
    zip_bytes[cd_pos + 8] |= 0x01;

    let work = CountedWork::default();
    let mut budget = ExpansionBudget::new(ExpansionLimits::default(), zip_bytes.len());
    let parsed = parse_archive(
        &zip_bytes,
        ArchiveFormat::Zip,
        "damaged.zip",
        &mut budget,
        &work,
    )
    .expect("damaged zip isolates malformed & encrypted members");

    assert_eq!(parsed.members.len(), 5);
    assert_eq!(
        parsed.members[0].extracted_bytes(),
        Some(b"alpha".as_slice())
    );
    assert_eq!(
        parsed.members[1].refusal_reason(),
        Some(MemberRefusalReason::MalformedMember)
    );
    assert_eq!(
        parsed.members[2].refusal_reason(),
        Some(MemberRefusalReason::EncryptedMember)
    );
    assert_eq!(
        parsed.members[3].refusal_reason(),
        Some(MemberRefusalReason::DuplicateName)
    );
    assert_eq!(
        parsed.members[4].extracted_bytes(),
        Some(b"omega".as_slice())
    );
}

#[test]
fn tar_rejects_traversal_symlinks_hardlinks_fifos_and_duplicates() {
    let tar_bytes = make_tar_bytes(|builder| {
        append_tar_file(builder, "keep.txt", b"kept");
        append_tar_file(builder, "../escape.txt", b"nope");
        append_tar_file(builder, "/etc/passwd", b"nope");

        let mut symlink = TarHeader::new_gnu();
        symlink.set_entry_type(EntryType::Symlink);
        symlink.set_size(0);
        symlink.set_mode(0o777);
        append_tar_raw_entry(builder, symlink, "sym.txt", b"");

        let mut hardlink = TarHeader::new_gnu();
        hardlink.set_entry_type(EntryType::Link);
        hardlink.set_size(0);
        hardlink.set_mode(0o644);
        append_tar_raw_entry(builder, hardlink, "hard.txt", b"");

        let mut fifo = TarHeader::new_gnu();
        fifo.set_entry_type(EntryType::Fifo);
        fifo.set_size(0);
        fifo.set_mode(0o644);
        append_tar_raw_entry(builder, fifo, "pipe.fifo", b"");

        append_tar_file(builder, "./keep.txt", b"duplicate");
        append_tar_file(builder, "final.txt", b"tail");
    });

    let work = CountedWork::default();
    let mut budget = ExpansionBudget::new(ExpansionLimits::default(), tar_bytes.len());
    let parsed = parse_archive(
        &tar_bytes,
        ArchiveFormat::Tar,
        "evil.tar",
        &mut budget,
        &work,
    )
    .expect("tar parses with per-member refusals");

    assert_eq!(parsed.members.len(), 8);
    assert_eq!(
        parsed.members[0].extracted_bytes(),
        Some(b"kept".as_slice())
    );
    assert_eq!(
        parsed.members[1].refusal_reason(),
        Some(MemberRefusalReason::PathTraversal)
    );
    assert_eq!(
        parsed.members[2].refusal_reason(),
        Some(MemberRefusalReason::PathTraversal)
    );
    assert_eq!(
        parsed.members[3].refusal_reason(),
        Some(MemberRefusalReason::Symlink)
    );
    assert_eq!(
        parsed.members[4].refusal_reason(),
        Some(MemberRefusalReason::HardLink)
    );
    assert_eq!(
        parsed.members[5].refusal_reason(),
        Some(MemberRefusalReason::SpecialFile)
    );
    assert_eq!(
        parsed.members[6].refusal_reason(),
        Some(MemberRefusalReason::DuplicateName)
    );
    assert_eq!(
        parsed.members[7].extracted_bytes(),
        Some(b"tail".as_slice())
    );
}

#[test]
fn compression_bombs_fail_closed_across_zip_tar_gz_and_tar_zst() {
    let payload = vec![b'A'; 128 * 1024];

    // 1. ZIP ratio bomb.
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let zip_bomb = make_zip(&[("bomb.bin", &payload, opts)]);
    let work = CountedWork::default();
    let limits = ExpansionLimits {
        max_total_bytes: 64 * 1024 * 1024,
        max_member_bytes: 64 * 1024 * 1024,
        max_ratio: 10,
        ..ExpansionLimits::default()
    };
    let mut budget = ExpansionBudget::new(limits, zip_bomb.len());
    let err = parse_archive(
        &zip_bomb,
        ArchiveFormat::Zip,
        "bomb.zip",
        &mut budget,
        &work,
    )
    .expect_err("zip ratio bomb must fail closed");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));

    // 2. `.tar.gz` bomb.
    let tar_payload = make_tar_bytes(|b| append_tar_file(b, "bomb.bin", &payload));
    let tgz_bomb = gzip_compress(&tar_payload);
    let mut budget = ExpansionBudget::new(limits, tgz_bomb.len());
    let err = parse_archive(
        &tgz_bomb,
        ArchiveFormat::TarGz,
        "bomb.tar.gz",
        &mut budget,
        &work,
    )
    .expect_err("tar.gz ratio bomb must fail closed");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));

    // 3. `.tar.zst` bomb.
    let tzst_bomb = zstd_compress(&tar_payload);
    let mut budget = ExpansionBudget::new(limits, tzst_bomb.len());
    let err = parse_archive(
        &tzst_bomb,
        ArchiveFormat::TarZst,
        "bomb.tar.zst",
        &mut budget,
        &work,
    )
    .expect_err("tar.zst ratio bomb must fail closed");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));
}

#[test]
fn entry_count_and_nested_depth_and_shared_budget_limits_fail_closed() {
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);

    // Entry-count cap.
    let many_zip = make_zip(&[
        ("a.txt", b"1", opts),
        ("b.txt", b"2", opts),
        ("c.txt", b"3", opts),
    ]);
    let work = CountedWork::default();
    let mut entry_budget = ExpansionBudget::new(
        ExpansionLimits {
            max_entries: 2,
            ..ExpansionLimits::default()
        },
        many_zip.len(),
    );
    let err = parse_archive(
        &many_zip,
        ArchiveFormat::Zip,
        "many.zip",
        &mut entry_budget,
        &work,
    )
    .expect_err("entry count cap must fail closed");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));

    // Nested archive exceeding `max_depth = 1` via `parse_archive_with_dispatch`.
    let inner_zip = make_zip(&[("deep.pdf", b"%PDF-1.4\ndeep", opts)]);
    let outer_zip = make_zip(&[
        ("one.pdf", b"%PDF-1.4\none", opts),
        ("two.pdf", b"%PDF-1.4\ntwo", opts),
        ("../refused.txt", b"bad", opts),
        ("nested.zip", &inner_zip, opts),
    ]);

    let work = CountedWork::default();
    let mut depth_budget = ExpansionBudget::new(
        ExpansionLimits {
            max_depth: 1,
            max_ratio: 0,
            ..ExpansionLimits::default()
        },
        outer_zip.len(),
    );
    let err = parse_archive_with_dispatch(
        &outer_zip,
        ArchiveFormat::Zip,
        "outer.zip",
        &mut depth_budget,
        &work,
        |member, shared_budget| {
            if let Some(bytes) = member.extracted_bytes()
                && detect_archive_format(
                    member.content_type.as_deref(),
                    member.normalized_path.as_deref(),
                    bytes,
                ) == Some(ArchiveFormat::Zip)
            {
                let _ = parse_archive(
                    bytes,
                    ArchiveFormat::Zip,
                    &member.origin,
                    shared_budget,
                    &work,
                )?;
            }
            Ok(())
        },
    )
    .expect_err("nested zip exceeding max_depth must fail closed");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));
    assert_eq!(depth_budget.depth(), 0);

    // Same nested zip succeeds with `max_depth = 2`, counting 2 envelopes total
    // and sharing one aggregate byte budget.
    let work2 = CountedWork::default();
    let mut ok_budget = ExpansionBudget::new(
        ExpansionLimits {
            max_depth: 2,
            max_ratio: 0,
            ..ExpansionLimits::default()
        },
        outer_zip.len(),
    );
    let mut nested_origins = Vec::new();
    let dispatched = parse_archive_with_dispatch(
        &outer_zip,
        ArchiveFormat::Zip,
        "outer.zip",
        &mut ok_budget,
        &work2,
        |member, shared_budget| {
            if let Some(bytes) = member.extracted_bytes()
                && detect_archive_format(
                    member.content_type.as_deref(),
                    member.normalized_path.as_deref(),
                    bytes,
                ) == Some(ArchiveFormat::Zip)
            {
                let inner = parse_archive(
                    bytes,
                    ArchiveFormat::Zip,
                    &member.origin,
                    shared_budget,
                    &work2,
                )?;
                for child in &inner.members {
                    nested_origins.push(child.origin.clone());
                }
            }
            Ok(member.origin.clone())
        },
    )
    .expect("nested zip succeeds within depth 2");
    assert_eq!(work2.read(Row::PageDocumentParses), 2);
    assert_eq!(dispatched.dispatched.len(), 4);
    assert_eq!(
        nested_origins,
        vec!["outer.zip#4:nested.zip#1:deep.pdf".to_owned()]
    );
    assert_eq!(ok_budget.depth(), 0);
}

#[test]
fn tar_supports_pax_size_skips_xglobal_header_and_charges_partial_decompression_error() {
    let payload = b"pax extended size payload";
    let pax_record = format!("size={}\n", payload.len());
    let pax_len = pax_record.len() + format!("{}", pax_record.len() + 2).len() + 1;
    let pax_body = format!("{pax_len} {pax_record}");

    let tar_bytes = make_tar_bytes(|builder| {
        let mut global = TarHeader::new_ustar();
        global.set_entry_type(EntryType::XGlobalHeader);
        let comment = b"52 comment=git-archive-metadata-0123456789abcdef\n";
        global.set_size(comment.len() as u64);
        global.set_mode(0o644);
        append_tar_raw_entry(builder, global, "pax_global_header", comment);

        let mut xhdr = TarHeader::new_ustar();
        xhdr.set_entry_type(EntryType::XHeader);
        xhdr.set_size(pax_body.len() as u64);
        xhdr.set_mode(0o644);
        append_tar_raw_entry(builder, xhdr, "PaxHeaders/doc.txt", pax_body.as_bytes());

        // Write raw file header with octal size = 0; `tar::Entry::size()` resolves PAX `size=`.
        let mut file_hdr = TarHeader::new_ustar();
        file_hdr.set_entry_type(EntryType::Regular);
        file_hdr.set_size(0);
        file_hdr.set_mode(0o644);
        append_tar_raw_entry(builder, file_hdr, "doc.txt", &[]);
        // Append the actual file payload + 512-byte padding directly into the tar stream.
        let inner = builder.get_mut();
        inner.extend_from_slice(payload);
        let pad = (512 - (payload.len() % 512)) % 512;
        inner.extend(std::iter::repeat_n(0u8, pad));
    });

    let work = CountedWork::default();
    let mut budget = ExpansionBudget::new(ExpansionLimits::default(), tar_bytes.len());
    let parsed = parse_archive(
        &tar_bytes,
        ArchiveFormat::Tar,
        "pax.tar",
        &mut budget,
        &work,
    )
    .expect("PAX size and XGlobalHeader must parse cleanly");
    assert_eq!(parsed.members.len(), 1);
    assert_eq!(parsed.members[0].position, 1);
    assert_eq!(
        parsed.members[0].extracted_bytes(),
        Some(payload.as_slice())
    );

    // Truncated `.tar.gz` stream charges partial decompressed bytes on error.
    let big_tar = make_tar_bytes(|b| append_tar_file(b, "data.bin", &vec![b'Q'; 4096]));
    let mut truncated_gz = gzip_compress(&big_tar);
    truncated_gz.truncate(truncated_gz.len().saturating_sub(4));
    let mut err_budget = ExpansionBudget::new(ExpansionLimits::default(), truncated_gz.len());
    let err = parse_archive(
        &truncated_gz,
        ArchiveFormat::TarGz,
        "trunc.tar.gz",
        &mut err_budget,
        &work,
    )
    .expect_err("truncated tar.gz must fail");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        }
    ));
    assert!(
        err_budget.bytes_used() > 0,
        "partial decompressed bytes must be charged on decompression error"
    );
}
