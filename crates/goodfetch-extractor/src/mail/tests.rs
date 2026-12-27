use data_encoding::BASE64;
use encoding_rs::WINDOWS_1252;
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::convert::ConvertInvalidReason;

use super::*;
use crate::bounded_io::ExpansionLimits;
use crate::classify_convert_content_type;
use crate::test_fixtures::{build_zip, nested_archive_origins};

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

pub(super) fn parse_mail(
    bytes: &[u8],
    format: MailFormat,
    origin: &str,
    forced_encoding: Option<&'static Encoding>,
    budget: &mut ExpansionBudget,
    work: &CountedWork,
) -> Result<ParsedMailbox, ConvertError> {
    parse_mail_with_dispatch(
        bytes,
        format,
        origin,
        forced_encoding,
        budget,
        work,
        |_, _| Ok(()),
    )
    .map(|result| result.mailbox)
}

#[rstest::rstest]
#[case::eml_mime(Some("message/rfc822"), b"", None, Some(MailFormat::Eml))]
#[case::mbox_mime(Some("application/mbox"), b"", None, Some(MailFormat::Mbox))]
#[case::msg_mime(Some("application/vnd.ms-outlook"), b"", None, Some(MailFormat::Msg))]
#[case::eml_extension(None, b"", Some("note.EML"), Some(MailFormat::Eml))]
#[case::mbox_extension(None, b"", Some("archive.mbox"), Some(MailFormat::Mbox))]
#[case::outlook_cfb(
    None,
    b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1",
    Some("outlook.msg"),
    Some(MailFormat::Msg)
)]
#[case::mbox_magic(
    None,
    b"From alice@example.com Mon Jan 1 00:00:00 2026\n",
    None,
    Some(MailFormat::Mbox)
)]
#[case::pdf(None, b"%PDF-1.4", Some("doc.pdf"), None)]
fn detect_mail_format_recognizes_mime_extension_and_mbox_magic(
    #[case] header: Option<&str>,
    #[case] bytes: &[u8],
    #[case] filename: Option<&str>,
    #[case] expected: Option<MailFormat>,
) {
    let (essence, _) = classify_convert_content_type(header, bytes, filename);
    assert_eq!(MailFormat::from_content_type(&essence), expected);
}

#[test]
fn eml_preserves_headers_bodies_attachment_order_provenance_and_refusals() {
    let pdf1_b64 = BASE64.encode(b"%PDF-1.4\nfirst pdf");
    let pdf2_b64 = BASE64.encode(b"%PDF-1.4\nsecond pdf");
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

    assert_eq!(mailbox.format.content_type(), "message/rfc822");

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

    assert_eq!(mailbox.format.label(), "mbox");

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

fn mail_with_nested_zip() -> String {
    let pdf1_b64 = BASE64.encode(b"%PDF-1.4\nfirst admitted");
    let pdf2_b64 = BASE64.encode(b"%PDF-1.4\nsecond admitted");
    let nested_zip = build_zip(&[("inner/doc.txt", &vec![b'Z'; 16 * 1024])]);
    let nested_zip_b64 = BASE64.encode(&nested_zip);

    format!(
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
    )
}

fn dispatch_attachments(
    eml: &str,
    budget: &mut ExpansionBudget,
    work: &CountedWork,
) -> Result<DispatchedMailbox<Vec<String>>, ConvertError> {
    parse_mail_with_dispatch(
        eml.as_bytes(),
        MailFormat::Eml,
        "combo.eml",
        None,
        budget,
        work,
        |attachment, shared| {
            nested_archive_origins(
                attachment.extracted_bytes(),
                Some(&attachment.content_type),
                attachment.normalized_filename.as_deref(),
                &attachment.origin,
                shared,
                work,
            )
        },
    )
}

#[test]
fn mail_dispatch_shares_one_budget_across_two_pdfs_refused_attachment_and_nested_zip() {
    let eml = mail_with_nested_zip();
    let work = CountedWork::default();
    let mut budget = ExpansionBudget::new(ExpansionLimits::default(), eml.len());

    let result = dispatch_attachments(&eml, &mut budget, &work).expect("within budget");

    assert_eq!(work.read(Row::PageDocumentParses), 2);
    assert_eq!(work.read(Row::PageParses), 0);
    assert_eq!(
        result.dispatched,
        [
            vec![],
            vec![],
            vec![],
            vec!["combo.eml#attachment/4:nested.zip#1:inner/doc.txt"]
        ]
    );
    assert_eq!(budget.depth(), 0);
}

#[test]
fn a_nested_zip_cannot_exceed_the_mailbox_expansion_budget() {
    let eml = mail_with_nested_zip();
    let mut budget = ExpansionBudget::new(
        ExpansionLimits {
            max_total_bytes: 4 * 1024,
            max_ratio: 0,
            ..ExpansionLimits::default()
        },
        eml.len(),
    );

    let work = CountedWork::default();
    let err = dispatch_attachments(&eml, &mut budget, &work)
        .expect_err("nested zip exceeding shared budget must fail closed");

    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));
    assert_eq!(work.read(Row::PageDocumentParses), 2);
    assert_eq!(budget.depth(), 0);
}
