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
use crate::classify_convert_content_type;
use crate::test_fixtures::{build_zip, nested_archive_origins, zip_with_compression};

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

fn parse_archive(
    bytes: &[u8],
    format: ArchiveFormat,
    origin: &str,
    budget: &mut ExpansionBudget,
    work: &CountedWork,
) -> Result<ParsedArchive, ConvertError> {
    parse_archive_with_dispatch(bytes, format, origin, budget, work, |_, _| Ok(()))
        .map(|result| result.archive)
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

#[rstest::rstest]
#[case::zip_mime(Some("application/zip"), b"", None, Some(ArchiveFormat::Zip))]
#[case::tar_mime(Some("application/x-tar"), b"", None, Some(ArchiveFormat::Tar))]
#[case::gzip_mime(Some("application/gzip"), b"", None, Some(ArchiveFormat::TarGz))]
#[case::zstd_mime(Some("application/zstd"), b"", None, Some(ArchiveFormat::TarZst))]
#[case::tar_gz(None, b"", Some("bundle.tar.gz"), Some(ArchiveFormat::TarGz))]
#[case::tgz(None, b"", Some("bundle.tgz"), Some(ArchiveFormat::TarGz))]
#[case::tar_zst(None, b"", Some("bundle.tar.zst"), Some(ArchiveFormat::TarZst))]
#[case::tzst(None, b"", Some("bundle.tzst"), Some(ArchiveFormat::TarZst))]
#[case::tar(None, b"", Some("bundle.tar"), Some(ArchiveFormat::Tar))]
#[case::zip(None, b"", Some("bundle.zip"), Some(ArchiveFormat::Zip))]
#[case::zip_magic(None, b"PK\x03\x04rest", None, Some(ArchiveFormat::Zip))]
#[case::empty_zip_magic(None, b"PK\x05\x06", None, Some(ArchiveFormat::Zip))]
#[case::gzip_magic(None, b"\x1f\x8b\x08\x00", None, Some(ArchiveFormat::TarGz))]
#[case::zstd_magic(None, b"\x28\xb5\x2f\xfd\x00", None, Some(ArchiveFormat::TarZst))]
#[case::plain_text(None, b"hello", Some("notes.txt"), None)]
fn detect_archive_format_matches_mime_extension_and_magic(
    #[case] header: Option<&str>,
    #[case] bytes: &[u8],
    #[case] filename: Option<&str>,
    #[case] expected: Option<ArchiveFormat>,
) {
    let (essence, _) = classify_convert_content_type(header, bytes, filename);
    assert_eq!(ArchiveFormat::from_content_type(&essence), expected);
}

#[test]
fn zip_archive_preserves_order_identity_mime_and_counts_one_parse() {
    let pdf1 = b"%PDF-1.4\nfirst pdf\n";
    let pdf2 = b"%PDF-1.4\nsecond pdf\n";
    let zip_bytes = build_zip(&[
        ("docs/first.pdf", pdf1),
        ("notes.txt", b"hello archive"),
        ("docs/second.pdf", pdf2),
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

fn tar_bundle() -> Vec<u8> {
    make_tar_bytes(|builder| {
        append_tar_file(builder, "alpha.pdf", b"%PDF-1.4\nalpha");
        append_tar_file(builder, "sub/beta.txt", b"beta text");
    })
}

#[rstest::rstest]
#[case::tar(ArchiveFormat::Tar, &tar_bundle(), "pack.tar")]
#[case::gzip(ArchiveFormat::TarGz, &gzip_compress(&tar_bundle()), "pack.tar.gz")]
#[case::zstd(ArchiveFormat::TarZst, &zstd_compress(&tar_bundle()), "pack.tar.zst")]
fn tar_tar_gz_and_tar_zst_round_trip_with_order_and_provenance(
    #[case] format: ArchiveFormat,
    #[case] input: &[u8],
    #[case] origin: &str,
) {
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

fn zip_with_directories() -> Vec<u8> {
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
    writer.finish().expect("finish zip").into_inner()
}

fn tar_with_directories() -> Vec<u8> {
    make_tar_bytes(|builder| {
        for path in ["safe/", "/escape/"] {
            let mut directory = TarHeader::new_gnu();
            directory.set_entry_type(EntryType::Directory);
            directory.set_size(0);
            append_tar_raw_entry(builder, directory, path, b"");
        }
        append_tar_file(builder, "safe/a.txt", b"kept");
    })
}

#[rstest::rstest]
#[case::zip(ArchiveFormat::Zip, &zip_with_directories())]
#[case::tar(ArchiveFormat::Tar, &tar_with_directories())]
fn only_unsafe_directories_take_a_member_position(
    #[case] format: ArchiveFormat,
    #[case] bytes: &[u8],
) {
    let parsed = parse_archive(
        bytes,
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

#[test]
fn zip_rejects_exact_raw_duplicate_central_directory_entries() {
    let mut zip_bytes = zip_with_compression(&[
        ("dup1.txt", b"first", CompressionMethod::Stored),
        ("dup2.txt", b"second", CompressionMethod::Stored),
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
    let mut zip_bytes = zip_with_compression(&[
        ("ok1.txt", b"alpha", CompressionMethod::Stored),
        ("bad_crc.txt", b"corrupt-me", CompressionMethod::Stored),
        ("./locked.txt", b"secret-bytes", CompressionMethod::Stored),
        ("locked.txt", b"duplicate", CompressionMethod::Stored),
        ("ok2.txt", b"omega", CompressionMethod::Stored),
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

fn repeated_payload() -> Vec<u8> {
    vec![b'A'; 128 * 1024]
}

fn tar_with_repeated_payload() -> Vec<u8> {
    make_tar_bytes(|builder| append_tar_file(builder, "bomb.bin", &repeated_payload()))
}

#[rstest::rstest]
#[case::zip(ArchiveFormat::Zip, &build_zip(&[("bomb.bin", &repeated_payload())]))]
#[case::gzip(ArchiveFormat::TarGz, &gzip_compress(&tar_with_repeated_payload()))]
#[case::zstd(ArchiveFormat::TarZst, &zstd_compress(&tar_with_repeated_payload()))]
fn compression_bombs_fail_closed_across_zip_tar_gz_and_tar_zst(
    #[case] format: ArchiveFormat,
    #[case] bytes: &[u8],
) {
    let limits = ExpansionLimits {
        max_total_bytes: 64 * 1024 * 1024,
        max_member_bytes: 64 * 1024 * 1024,
        max_ratio: 10,
        ..ExpansionLimits::default()
    };
    let mut budget = ExpansionBudget::new(limits, bytes.len());

    let err = parse_archive(bytes, format, "bomb", &mut budget, &CountedWork::default())
        .expect_err("over-limit compression ratio");

    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));
}

fn nested_zip() -> Vec<u8> {
    let inner = zip_with_compression(&[("deep.pdf", b"%PDF-1.4\ndeep", CompressionMethod::Stored)]);
    zip_with_compression(&[
        ("one.pdf", b"%PDF-1.4\none", CompressionMethod::Stored),
        ("two.pdf", b"%PDF-1.4\ntwo", CompressionMethod::Stored),
        ("../refused.txt", b"bad", CompressionMethod::Stored),
        ("nested.zip", &inner, CompressionMethod::Stored),
    ])
}

fn dispatch_archive(
    bytes: &[u8],
    budget: &mut ExpansionBudget,
    work: &CountedWork,
) -> Result<DispatchedArchive<Vec<String>>, ConvertError> {
    parse_archive_with_dispatch(
        bytes,
        ArchiveFormat::Zip,
        "outer.zip",
        budget,
        work,
        |member, shared| {
            nested_archive_origins(
                member.extracted_bytes(),
                None,
                member.normalized_path.as_deref(),
                &member.origin,
                shared,
                work,
            )
        },
    )
}

#[rstest::rstest]
#[case::entry_count(ExpansionLimits { max_entries: 2, ..ExpansionLimits::default() })]
#[case::nested_depth(ExpansionLimits { max_depth: 1, max_ratio: 0, ..ExpansionLimits::default() })]
fn entry_count_and_nested_depth_and_shared_budget_limits_fail_closed(
    #[case] limits: ExpansionLimits,
) {
    let bytes = nested_zip();
    let mut budget = ExpansionBudget::new(limits, bytes.len());

    let err = dispatch_archive(&bytes, &mut budget, &CountedWork::default())
        .expect_err("over-limit archive must fail closed");

    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));
    assert_eq!(budget.depth(), 0);
}

#[test]
fn nested_archive_dispatch_preserves_origins_and_releases_the_shared_budget() {
    let bytes = nested_zip();
    let work = CountedWork::default();
    let mut budget = ExpansionBudget::new(
        ExpansionLimits {
            max_depth: 2,
            max_ratio: 0,
            ..ExpansionLimits::default()
        },
        bytes.len(),
    );

    let result = dispatch_archive(&bytes, &mut budget, &work).expect("nested zip within depth 2");

    assert_eq!(work.read(Row::PageDocumentParses), 2);
    assert_eq!(
        result.dispatched,
        [
            vec![],
            vec![],
            vec![],
            vec!["outer.zip#4:nested.zip#1:deep.pdf"]
        ]
    );
    assert_eq!(budget.depth(), 0);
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
