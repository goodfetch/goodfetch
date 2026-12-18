use std::io::{Cursor, Write};

use encoding_rs::WINDOWS_1252;
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::convert::ConvertInvalidReason;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use super::*;
use crate::archive::ArchiveFormat;
use crate::archive::tests::{detect_archive_format, parse_archive};
use crate::bounded_io::ExpansionLimits;

const CFB_MAGIC: &[u8; 8] = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1";

impl MailAttachment {
    pub(super) const fn is_extracted(&self) -> bool {
        matches!(self.outcome, AttachmentOutcome::Extracted { .. })
    }

    pub(super) const fn refusal_reason(&self) -> Option<AttachmentRefusalReason> {
        match self.outcome {
            AttachmentOutcome::Extracted { .. } => None,
            AttachmentOutcome::Refused { reason, .. } => Some(reason),
        }
    }
}

pub(super) fn detect_mail_format(
    content_type: Option<&str>,
    filename: Option<&str>,
    bytes: &[u8],
) -> Option<MailFormat> {
    if let Some(format) = content_type.and_then(MailFormat::from_content_type) {
        return Some(format);
    }
    if let Some(name) = filename {
        let ext = std::path::Path::new(name).extension();
        if ext.is_some_and(|e| e.eq_ignore_ascii_case("eml")) {
            return Some(MailFormat::Eml);
        }
        if ext.is_some_and(|e| e.eq_ignore_ascii_case("mbox")) {
            return Some(MailFormat::Mbox);
        }
        if ext.is_some_and(|e| e.eq_ignore_ascii_case("msg"))
            && (bytes.is_empty() || bytes.starts_with(CFB_MAGIC))
        {
            return Some(MailFormat::Msg);
        }
    }
    if bytes.starts_with(b"From ") {
        return Some(MailFormat::Mbox);
    }
    None
}

pub(super) fn parse_mail(
    bytes: &[u8],
    format: MailFormat,
    origin: &str,
    forced_encoding: Option<&'static Encoding>,
    budget: &mut ExpansionBudget,
    work: &CountedWork,
) -> Result<ParsedMailbox, ConvertError> {
    let mut depth_guard = budget.enter_depth()?;
    parse_mail_within_depth(
        bytes,
        format,
        origin,
        forced_encoding,
        &mut depth_guard,
        work,
    )
}

fn make_zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = ZipWriter::new(&mut cursor);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for (name, data) in entries {
            writer.start_file(*name, opts).expect("start zip file");
            writer.write_all(data).expect("write zip entry");
        }
        writer.finish().expect("finish zip");
    }
    cursor.into_inner()
}

fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0F) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[test]
fn detect_mail_format_recognizes_mime_extension_and_mbox_magic() {
    assert_eq!(
        detect_mail_format(Some("message/rfc822"), None, b""),
        Some(MailFormat::Eml)
    );
    assert_eq!(
        detect_mail_format(Some("application/mbox"), None, b""),
        Some(MailFormat::Mbox)
    );
    assert_eq!(
        detect_mail_format(Some("application/vnd.ms-outlook"), None, b""),
        Some(MailFormat::Msg)
    );
    assert_eq!(
        detect_mail_format(None, Some("note.EML"), b""),
        Some(MailFormat::Eml)
    );
    assert_eq!(
        detect_mail_format(None, Some("archive.mbox"), b""),
        Some(MailFormat::Mbox)
    );
    assert_eq!(
        detect_mail_format(
            None,
            Some("outlook.msg"),
            b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1"
        ),
        Some(MailFormat::Msg)
    );
    assert_eq!(
        detect_mail_format(
            None,
            None,
            b"From alice@example.com Mon Jan 1 00:00:00 2026\n"
        ),
        Some(MailFormat::Mbox)
    );
    assert_eq!(MailFormat::Eml.content_type(), EML_CONTENT_TYPE);
    assert_eq!(MailFormat::Mbox.label(), "mbox");
    assert_eq!(MailFormat::Msg.content_type(), MSG_CONTENT_TYPE);
    assert_eq!(detect_mail_format(None, Some("doc.pdf"), b"%PDF-1.4"), None);
}

#[test]
fn eml_preserves_headers_bodies_attachment_order_provenance_and_refusals() {
    let pdf1_b64 = encode_base64(b"%PDF-1.4\nfirst pdf");
    let pdf2_b64 = encode_base64(b"%PDF-1.4\nsecond pdf");
    let eml = format!(
        "From: Alice <alice@example.com>\r\n\
         To: Bob <bob@example.com>\r\n\
         Subject: Monthly Reports\r\n\
         Date: Thu, 17 Dec 2026 10:00:00 +0000\r\n\
         Message-ID: <msg-1@example.com>\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: multipart/mixed; boundary=\"mix\"\r\n\
         \r\n\
         --mix\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         \r\n\
         Please see the attached PDFs.\r\n\
         --mix\r\n\
         Content-Type: text/html; charset=utf-8\r\n\
         \r\n\
         <p>Please see the attached PDFs.</p>\r\n\
         --mix\r\n\
         Content-Type: application/pdf\r\n\
         Content-Disposition: attachment; filename=\"report.pdf\"\r\n\
         Content-Transfer-Encoding: base64\r\n\
         \r\n\
         {pdf1_b64}\r\n\
         --mix\r\n\
         Content-Type: application/octet-stream\r\n\
         Content-Disposition: attachment; filename=\"../escape.sh\"\r\n\
         Content-Transfer-Encoding: base64\r\n\
         \r\n\
         ZXZpbA==\r\n\
         --mix\r\n\
         Content-Type: application/pdf\r\n\
         Content-Disposition: attachment; filename=\"report.pdf\"\r\n\
         Content-Transfer-Encoding: base64\r\n\
         \r\n\
         {pdf2_b64}\r\n\
         --mix\r\n\
         Content-Type: text/plain\r\n\
         Content-Disposition: attachment; filename=\"bad.txt\"\r\n\
         Content-Transfer-Encoding: base64\r\n\
         \r\n\
         !!!not-valid-base64!!!\r\n\
         --mix--\r\n"
    );

    let work = CountedWork::default();
    let mut budget = ExpansionBudget::new(ExpansionLimits::default(), eml.len());
    let mailbox = parse_mail(
        eml.as_bytes(),
        MailFormat::Eml,
        "monthly.eml",
        None,
        &mut budget,
        &work,
    )
    .expect("valid eml");

    assert_eq!(work.read(Row::PageDocumentParses), 1);
    assert_eq!(work.read(Row::PageParses), 0);
    assert_eq!(mailbox.messages.len(), 1);
    let msg = &mailbox.messages[0];
    assert_eq!(msg.headers.subject.as_deref(), Some("Monthly Reports"));
    assert_eq!(
        msg.headers.from.as_deref(),
        Some("Alice <alice@example.com>")
    );
    assert_eq!(msg.headers.to.as_deref(), Some("Bob <bob@example.com>"));
    assert_eq!(
        msg.plain_body.as_deref().map(str::trim),
        Some("Please see the attached PDFs.")
    );
    assert_eq!(
        msg.html_body.as_deref().map(str::trim),
        Some("<p>Please see the attached PDFs.</p>")
    );

    assert_eq!(msg.attachments.len(), 4);
    // Two same-named `report.pdf` attachments remain uniquely identified by `(parent, position)`.
    assert!(msg.attachments[0].is_extracted());
    assert_eq!(msg.attachments[0].parent, "monthly.eml");
    assert_eq!(msg.attachments[0].position, 1);
    assert_eq!(
        msg.attachments[0].origin,
        "monthly.eml#attachment/1:report.pdf"
    );
    assert_eq!(
        msg.attachments[0].extracted_bytes(),
        Some(b"%PDF-1.4\nfirst pdf".as_slice())
    );

    assert_eq!(msg.attachments[1].position, 2);
    assert_eq!(
        msg.attachments[1].refusal_reason(),
        Some(AttachmentRefusalReason::PathTraversal)
    );

    assert_eq!(msg.attachments[2].position, 3);
    assert_eq!(
        msg.attachments[2].origin,
        "monthly.eml#attachment/3:report.pdf"
    );
    assert_eq!(
        msg.attachments[2].extracted_bytes(),
        Some(b"%PDF-1.4\nsecond pdf".as_slice())
    );

    assert_eq!(msg.attachments[3].position, 4);
    assert_eq!(
        msg.attachments[3].refusal_reason(),
        Some(AttachmentRefusalReason::MalformedEncoding)
    );
    assert_eq!(mailbox.omissions().len(), 2);
    assert!(mailbox.render_text().contains("Monthly Reports"));
    assert!(mailbox.render_markdown().contains("# Monthly Reports"));
}

#[test]
fn eml_honors_adr_0119_charset_resolution_and_never_guesses_undeclared_non_utf8() {
    let declared =
        b"Subject: Latin\r\nContent-Type: text/plain; charset=windows-1252\r\n\r\ncaf\xE9";
    let work = CountedWork::default();
    let mut budget = ExpansionBudget::new(ExpansionLimits::default(), declared.len());
    let mailbox = parse_mail(
        declared,
        MailFormat::Eml,
        "latin.eml",
        None,
        &mut budget,
        &work,
    )
    .expect("explicit windows-1252 charset decodes");
    assert_eq!(mailbox.messages[0].plain_body.as_deref(), Some("café"));

    let undeclared = b"Subject: Raw\r\nContent-Type: text/plain\r\n\r\ncaf\xE9";
    let mut budget = ExpansionBudget::new(ExpansionLimits::default(), undeclared.len());
    let err = parse_mail(
        undeclared,
        MailFormat::Eml,
        "undeclared.eml",
        None,
        &mut budget,
        &work,
    )
    .expect_err("undeclared non-UTF-8 body must not be guessed");
    assert!(matches!(err, ConvertError::EncodingUnresolved { .. }));

    // ADR 0119 retry with explicit forced encoding succeeds.
    let mut retry_budget = ExpansionBudget::new(ExpansionLimits::default(), undeclared.len());
    let retried = parse_mail(
        undeclared,
        MailFormat::Eml,
        "undeclared.eml",
        Some(WINDOWS_1252),
        &mut retry_budget,
        &work,
    )
    .expect("forced windows-1252 retry succeeds");
    assert_eq!(retried.messages[0].plain_body.as_deref(), Some("café"));
}

#[test]
fn eml_skips_empty_multipart_and_enforces_remaining_budget_predecode_cap() {
    let empty_multipart = concat!(
        "Subject: Empty Multi\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/mixed; boundary=\"empty\"\r\n",
        "\r\n",
        "--empty--\r\n"
    );
    let work = CountedWork::default();
    let mut budget = ExpansionBudget::new(ExpansionLimits::default(), empty_multipart.len());
    let mailbox = parse_mail(
        empty_multipart.as_bytes(),
        MailFormat::Eml,
        "empty.eml",
        None,
        &mut budget,
        &work,
    )
    .expect("empty multipart parses");
    assert!(
        mailbox.messages[0].attachments.is_empty(),
        "empty multipart/* must not be emitted as an inline attachment"
    );

    let big_body = format!(
        "Subject: Budget\r\nContent-Type: text/plain\r\n\r\n{}",
        "A".repeat(256)
    );
    let mut tight = ExpansionBudget::new(
        ExpansionLimits {
            max_total_bytes: 64,
            max_member_bytes: 1024,
            max_ratio: 0,
            ..ExpansionLimits::default()
        },
        big_body.len(),
    );
    let err = parse_mail(
        big_body.as_bytes(),
        MailFormat::Eml,
        "tight.eml",
        None,
        &mut tight,
        &work,
    )
    .expect_err("remaining budget smaller than max_member must fail pre-decode");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));
}

#[test]
fn eml_enforces_mime_nesting_depth_budget() {
    let nested = concat!(
        "Content-Type: multipart/mixed; boundary=\"b1\"\r\n\r\n",
        "--b1\r\n",
        "Content-Type: multipart/mixed; boundary=\"b2\"\r\n\r\n",
        "--b2\r\n",
        "Content-Type: text/plain\r\n\r\n",
        "too deep\r\n",
        "--b2--\r\n",
        "--b1--\r\n"
    );
    let work = CountedWork::default();
    let mut budget = ExpansionBudget::new(
        ExpansionLimits {
            max_depth: 2,
            ..ExpansionLimits::default()
        },
        nested.len(),
    );
    let err = parse_mail(
        nested.as_bytes(),
        MailFormat::Eml,
        "deep.eml",
        None,
        &mut budget,
        &work,
    )
    .expect_err("deep MIME nesting must fail closed");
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
fn mbox_frames_multiple_messages_unescapes_from_lines_and_enforces_limits() {
    let mbox = concat!(
        "From alice@example.com Thu Dec 17 09:00:00 2026\n",
        "From: alice@example.com\n",
        "Subject: First\n",
        "\n",
        "Line one.\n",
        ">From someone quoted\n",
        "\n",
        "From bob@example.com Thu Dec 17 10:00:00 2026\n",
        "From: bob@example.com\n",
        "Subject: Second\n",
        "\n",
        "Second body.\n"
    );

    let work = CountedWork::default();
    let mut budget = ExpansionBudget::new(ExpansionLimits::default(), mbox.len());
    let mailbox = parse_mail(
        mbox.as_bytes(),
        MailFormat::Mbox,
        "inbox.mbox",
        None,
        &mut budget,
        &work,
    )
    .expect("valid mbox");

    assert_eq!(work.read(Row::PageDocumentParses), 1);
    assert_eq!(mailbox.messages.len(), 2);
    assert_eq!(mailbox.messages[0].position, 1);
    assert_eq!(mailbox.messages[0].origin, "inbox.mbox#message/1");
    assert_eq!(
        mailbox.messages[0].headers.subject.as_deref(),
        Some("First")
    );
    assert!(
        mailbox.messages[0]
            .plain_body
            .as_deref()
            .expect("body 1")
            .contains("From someone quoted")
    );
    assert_eq!(mailbox.messages[1].position, 2);
    assert_eq!(mailbox.messages[1].origin, "inbox.mbox#message/2");
    assert_eq!(
        mailbox.messages[1].headers.subject.as_deref(),
        Some("Second")
    );

    // Invalid mbox without leading `From ` line fails closed.
    let mut bad_budget = ExpansionBudget::new(ExpansionLimits::default(), 64);
    let err = parse_mail(
        b"Subject: Not an mbox\n\nBody\n",
        MailFormat::Mbox,
        "bad.mbox",
        None,
        &mut bad_budget,
        &work,
    )
    .expect_err("non-mbox must fail");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        }
    ));

    // Bounded message count limit fails closed.
    let mut tight_budget = ExpansionBudget::new(
        ExpansionLimits {
            max_entries: 1,
            ..ExpansionLimits::default()
        },
        mbox.len(),
    );
    let err = parse_mail(
        mbox.as_bytes(),
        MailFormat::Mbox,
        "inbox.mbox",
        None,
        &mut tight_budget,
        &work,
    )
    .expect_err("mbox exceeding max_entries must fail");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));
}

#[test]
fn mail_dispatch_shares_one_budget_across_two_pdfs_refused_attachment_and_nested_zip() {
    let pdf1_b64 = encode_base64(b"%PDF-1.4\nfirst admitted");
    let pdf2_b64 = encode_base64(b"%PDF-1.4\nsecond admitted");
    let nested_zip = make_zip_bytes(&[("inner/doc.txt", &vec![b'Z'; 16 * 1024])]);
    let nested_zip_b64 = encode_base64(&nested_zip);

    let eml = format!(
        "Subject: Combined Container Test\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: multipart/mixed; boundary=\"bnd\"\r\n\
         \r\n\
         --bnd\r\n\
         Content-Type: text/plain\r\n\
         \r\n\
         Body text.\r\n\
         --bnd\r\n\
         Content-Type: application/pdf\r\n\
         Content-Disposition: attachment; filename=\"a.pdf\"\r\n\
         Content-Transfer-Encoding: base64\r\n\
         \r\n\
         {pdf1_b64}\r\n\
         --bnd\r\n\
         Content-Type: application/pdf\r\n\
         Content-Disposition: attachment; filename=\"b.pdf\"\r\n\
         Content-Transfer-Encoding: base64\r\n\
         \r\n\
         {pdf2_b64}\r\n\
         --bnd\r\n\
         Content-Type: text/plain\r\n\
         Content-Disposition: attachment; filename=\"../refused.txt\"\r\n\
         Content-Transfer-Encoding: base64\r\n\
         \r\n\
         bm9wZQ==\r\n\
         --bnd\r\n\
         Content-Type: application/zip\r\n\
         Content-Disposition: attachment; filename=\"nested.zip\"\r\n\
         Content-Transfer-Encoding: base64\r\n\
         \r\n\
         {nested_zip_b64}\r\n\
         --bnd--\r\n"
    );

    // 1. Within budget: two PDFs extracted, traversal refused, nested ZIP parsed once.
    let work = CountedWork::default();
    let mut ok_budget = ExpansionBudget::new(ExpansionLimits::default(), eml.len());
    let mut nested_member_origins = Vec::new();
    let dispatched = parse_mail_with_dispatch(
        eml.as_bytes(),
        MailFormat::Eml,
        "combo.eml",
        None,
        &mut ok_budget,
        &work,
        |att, shared_budget| {
            if let Some(bytes) = att.extracted_bytes()
                && detect_archive_format(
                    Some(&att.content_type),
                    att.normalized_filename.as_deref(),
                    bytes,
                ) == Some(ArchiveFormat::Zip)
            {
                let inner =
                    parse_archive(bytes, ArchiveFormat::Zip, &att.origin, shared_budget, &work)?;
                for m in &inner.members {
                    nested_member_origins.push(m.origin.clone());
                }
            }
            Ok(att.origin.clone())
        },
    )
    .expect("within budget succeeds");

    assert_eq!(work.read(Row::PageDocumentParses), 2);
    assert_eq!(work.read(Row::PageParses), 0);
    assert_eq!(dispatched.dispatched.len(), 4);
    assert_eq!(
        nested_member_origins,
        vec!["combo.eml#attachment/4:nested.zip#1:inner/doc.txt".to_owned()]
    );
    assert_eq!(ok_budget.depth(), 0);

    // 2. Tighter total budget: outer email succeeds, nested ZIP crosses the shared operation budget!
    let work_over = CountedWork::default();
    let mut tight_budget = ExpansionBudget::new(
        ExpansionLimits {
            max_total_bytes: 4 * 1024,
            max_ratio: 0,
            ..ExpansionLimits::default()
        },
        eml.len(),
    );
    let err = parse_mail_with_dispatch(
        eml.as_bytes(),
        MailFormat::Eml,
        "combo.eml",
        None,
        &mut tight_budget,
        &work_over,
        |att, shared_budget| {
            if let Some(bytes) = att.extracted_bytes()
                && detect_archive_format(
                    Some(&att.content_type),
                    att.normalized_filename.as_deref(),
                    bytes,
                ) == Some(ArchiveFormat::Zip)
            {
                let _ = parse_archive(
                    bytes,
                    ArchiveFormat::Zip,
                    &att.origin,
                    shared_budget,
                    &work_over,
                )?;
            }
            Ok(())
        },
    )
    .expect_err("nested zip exceeding shared budget must fail closed");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));
    assert_eq!(tight_budget.depth(), 0);
}
