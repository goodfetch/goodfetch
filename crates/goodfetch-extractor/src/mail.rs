//! Bounded offline email parsing (`.eml`, `.mbox`, `.msg`; spec #4755, #4858;
//! ADR 0119).
//!
//! Pure over caller-supplied bytes: zero filesystem extraction, zero network
//! requests, zero callbacks outside the caller's dispatch hook, zero model
//! downloads, and zero inactive reader initialization. Preserves message
//! headers, body text, attachment order, parent identity, 1-based position,
//! origin provenance, and explicit extraction/refusal outcomes while sharing
//! one [`ExpansionBudget`] across nested parts and containers.
#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "wired into convert.rs by the #4755-p2 integration worker"
    )
)]

mod cfb_preflight;
mod eml;
mod mbox;
mod msg;

use std::fmt::Write as _;

use encoding_rs::Encoding;
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::convert::{DocumentOmission, DocumentOmissionReason};

use crate::bounded_io::ExpansionBudget;
use crate::convert_error::ConvertError;

/// Canonical MIME essence for RFC 5322 email messages (`.eml`).
pub(crate) const EML_CONTENT_TYPE: &str = "message/rfc822";
/// Canonical MIME essence for Unix mailbox containers (`.mbox`).
pub(crate) const MBOX_CONTENT_TYPE: &str = "application/mbox";
/// Canonical MIME essence for Microsoft Outlook CFB messages (`.msg`).
pub(crate) const MSG_CONTENT_TYPE: &str = "application/vnd.ms-outlook";

/// CFB magic prefix shared by `.msg` and legacy Office binary containers.
const CFB_MAGIC: &[u8; 8] = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1";

/// Supported email container formats.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum MailFormat {
    /// Single RFC 5322 / MIME email message (`.eml`).
    Eml,
    /// Multi-message Unix mailbox with strict `From ` framing (`.mbox`).
    Mbox,
    /// Microsoft Outlook Compound File Binary message (`.msg`).
    Msg,
}

impl MailFormat {
    /// Canonical MIME type essence for this email format.
    pub(crate) const fn content_type(self) -> &'static str {
        match self {
            Self::Eml => EML_CONTENT_TYPE,
            Self::Mbox => MBOX_CONTENT_TYPE,
            Self::Msg => MSG_CONTENT_TYPE,
        }
    }

    /// Short display label used in diagnostics and rendered summaries.
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Eml => "eml",
            Self::Mbox => "mbox",
            Self::Msg => "msg",
        }
    }
}

/// Detects an email format from declared MIME essence, filename extension, and
/// leading header bytes.
pub(crate) fn detect_mail_format(
    content_type: Option<&str>,
    filename: Option<&str>,
    bytes: &[u8],
) -> Option<MailFormat> {
    if let Some(ct) = content_type {
        let essence = ct.split(';').next().unwrap_or("").trim();
        if essence.eq_ignore_ascii_case(EML_CONTENT_TYPE) {
            return Some(MailFormat::Eml);
        }
        if essence.eq_ignore_ascii_case(MBOX_CONTENT_TYPE) {
            return Some(MailFormat::Mbox);
        }
        if essence.eq_ignore_ascii_case(MSG_CONTENT_TYPE) {
            return Some(MailFormat::Msg);
        }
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

/// Extracted message envelope and routing headers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct MessageHeaders {
    /// Decoded `Subject` header or MAPI `PR_SUBJECT`.
    pub(crate) subject: Option<String>,
    /// Decoded `From` header or MAPI sender name/address.
    pub(crate) from: Option<String>,
    /// Decoded `To` header or MAPI `PR_DISPLAY_TO`.
    pub(crate) to: Option<String>,
    /// Decoded `Cc` header or MAPI `PR_DISPLAY_CC`.
    pub(crate) cc: Option<String>,
    /// Raw `Date` header when present.
    pub(crate) date: Option<String>,
    /// `Message-ID` header or MAPI `PR_INTERNET_MESSAGE_ID`.
    pub(crate) message_id: Option<String>,
}

/// Presentation role of an extracted or refused email attachment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum AttachmentDisposition {
    /// Explicit attachment (`Content-Disposition: attachment` or Outlook attachment).
    Attachment,
    /// Inline non-body part (e.g., inline PDF, archive, or image).
    Inline,
    /// Embedded `message/rfc822` or nested message payload.
    EmbeddedMessage,
}

/// Typed reason an individual email attachment was refused while preserving
/// attachment order and sibling attachments.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum AttachmentRefusalReason {
    /// Filename contained `..`, absolute path prefix, Windows drive, or NUL.
    PathTraversal,
    /// Transfer encoding (`base64` / `quoted-printable`) could not be decoded.
    MalformedEncoding,
    /// Attachment stream or MIME part payload was missing or corrupt.
    MalformedPart,
    /// Embedded OLE/MAPI object stream is unsupported for direct byte extraction.
    UnsupportedObject,
}

impl AttachmentRefusalReason {
    /// Stable `snake_case` identifier for diagnostics and rendered output.
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::PathTraversal => "path_traversal",
            Self::MalformedEncoding => "malformed_encoding",
            Self::MalformedPart => "malformed_part",
            Self::UnsupportedObject => "unsupported_object",
        }
    }
}

/// Outcome recorded for one attachment inside a [`ParsedMessage`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AttachmentOutcome {
    /// Attachment bytes were extracted safely in memory within budget.
    Extracted {
        /// Decoded attachment payload bytes.
        bytes: Vec<u8>,
    },
    /// Attachment was refused for a typed safety or integrity reason.
    Refused {
        /// Typed refusal classification.
        reason: AttachmentRefusalReason,
        /// Human-readable diagnostic detail.
        detail: String,
    },
}

/// One attachment inside a [`ParsedMessage`], preserving exact parent identity,
/// 1-based position, origin string, filename metadata, and outcome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MailAttachment {
    /// Identity of the parent message containing this attachment.
    pub(crate) parent: String,
    /// 1-based attachment position within the parent message.
    pub(crate) position: usize,
    /// Unique provenance string identifying `(parent, position, name)`.
    pub(crate) origin: String,
    /// Raw filename declared by the MIME part or MAPI property, when present.
    pub(crate) raw_filename: Option<String>,
    /// Sanitized POSIX relative filename when declared and valid.
    pub(crate) normalized_filename: Option<String>,
    /// Declared or sniffed MIME essence.
    pub(crate) content_type: String,
    /// Presentation disposition of this attachment.
    pub(crate) disposition: AttachmentDisposition,
    /// Extracted payload byte count (0 when refused).
    pub(crate) size_bytes: usize,
    /// Explicit extraction or refusal outcome.
    pub(crate) outcome: AttachmentOutcome,
}

impl MailAttachment {
    /// Returns extracted bytes when admitted and extracted.
    pub(crate) fn extracted_bytes(&self) -> Option<&[u8]> {
        match &self.outcome {
            AttachmentOutcome::Extracted { bytes } => Some(bytes.as_slice()),
            AttachmentOutcome::Refused { .. } => None,
        }
    }

    /// Returns whether this attachment was extracted cleanly.
    pub(crate) const fn is_extracted(&self) -> bool {
        matches!(self.outcome, AttachmentOutcome::Extracted { .. })
    }

    /// Returns the refusal reason when this attachment was refused.
    pub(crate) const fn refusal_reason(&self) -> Option<AttachmentRefusalReason> {
        match self.outcome {
            AttachmentOutcome::Extracted { .. } => None,
            AttachmentOutcome::Refused { reason, .. } => Some(reason),
        }
    }
}

/// One parsed email message (standalone `.eml`/`.msg` or one item inside `.mbox`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ParsedMessage {
    /// Parent container identity.
    pub(crate) parent: String,
    /// 1-based message position inside its container (`1` for standalone `.eml`/`.msg`).
    pub(crate) position: usize,
    /// Unique provenance string identifying this message.
    pub(crate) origin: String,
    /// Leading `From ` envelope line for `.mbox` messages.
    pub(crate) envelope_from: Option<String>,
    /// Decoded routing and subject headers.
    pub(crate) headers: MessageHeaders,
    /// Extracted UTF-8 plain-text body, when present.
    pub(crate) plain_body: Option<String>,
    /// Extracted UTF-8 HTML body, when present.
    pub(crate) html_body: Option<String>,
    /// Ordered attachments with explicit extraction/refusal outcomes.
    pub(crate) attachments: Vec<MailAttachment>,
}

impl ParsedMessage {
    /// Projects refused attachments into protocol [`DocumentOmission`] records.
    pub(crate) fn omissions(&self) -> Vec<DocumentOmission> {
        self.attachments
            .iter()
            .filter_map(|att| match &att.outcome {
                AttachmentOutcome::Extracted { .. } => None,
                AttachmentOutcome::Refused { reason, detail } => Some(DocumentOmission {
                    page: Some(u32::try_from(att.position).unwrap_or(u32::MAX)),
                    reason: DocumentOmissionReason::UnreadablePage,
                    detail: Some(format!("{} ({}): {detail}", att.origin, reason.code())),
                }),
            })
            .collect()
    }
}

/// Parsed email container holding 1 message (`.eml`, `.msg`) or 1..=N ordered
/// messages (`.mbox`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ParsedMailbox {
    /// Email container format parsed.
    pub(crate) format: MailFormat,
    /// Caller-supplied container identity/origin.
    pub(crate) origin: String,
    /// Ordered messages preserving 1..=N positions.
    pub(crate) messages: Vec<ParsedMessage>,
}

impl ParsedMailbox {
    /// Collects all refused-attachment omissions across every message in order.
    pub(crate) fn omissions(&self) -> Vec<DocumentOmission> {
        self.messages
            .iter()
            .flat_map(ParsedMessage::omissions)
            .collect()
    }

    /// Renders messages, headers, bodies, and attachment manifests as plain text.
    pub(crate) fn render_text(&self) -> String {
        let mut out = String::new();
        for (idx, msg) in self.messages.iter().enumerate() {
            if idx > 0 {
                out.push_str("\n\n---\n\n");
            }
            write_message_text(&mut out, msg);
        }
        out.trim_end().to_owned()
    }

    /// Renders messages, headers, bodies, and attachment manifests as Markdown.
    pub(crate) fn render_markdown(&self) -> String {
        let mut out = String::new();
        for (idx, msg) in self.messages.iter().enumerate() {
            if idx > 0 {
                out.push_str("\n\n---\n\n");
            }
            write_message_markdown(&mut out, msg);
        }
        out.trim_end().to_owned()
    }
}

/// Output of [`parse_mail_with_dispatch`], pairing the parsed mailbox with
/// per-attachment caller dispatch results in exact `(message, attachment)` order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DispatchedMailbox<T> {
    /// Parsed mailbox with all messages and attachment metadata/outcomes.
    pub(crate) mailbox: ParsedMailbox,
    /// Per-attachment dispatch results in exact order across messages.
    pub(crate) dispatched: Vec<T>,
}

/// Parses an `.eml`, `.mbox`, or `.msg` container offline within `budget`,
/// counting exactly one [`Row::PageDocumentParses`] and guarding nesting depth
/// via [`ExpansionBudget::enter_depth`].
///
/// # Errors
///
/// Returns [`ConvertError::Invalid`] on malformed/corrupt email/CFB framing or
/// [`ConvertInvalidReason::LimitExceeded`] when nesting depth, message/part
/// count, or decoded byte caps are exceeded, or [`ConvertError::EncodingUnresolved`]
/// when a text body part has undeclared non-UTF-8 bytes (ADR 0119).
pub(crate) fn parse_mail(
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

/// Parses an email container and invokes `on_attachment` for every attachment
/// across every message in order **while holding the container's [`DepthGuard`]
/// active**, so nested archives, PDFs, or embedded `.eml` attachments share the
/// exact same nesting depth, entry count, byte count, and expansion ratio budget.
pub(crate) fn parse_mail_with_dispatch<T, F>(
    bytes: &[u8],
    format: MailFormat,
    origin: &str,
    forced_encoding: Option<&'static Encoding>,
    budget: &mut ExpansionBudget,
    work: &CountedWork,
    mut on_attachment: F,
) -> Result<DispatchedMailbox<T>, ConvertError>
where
    F: FnMut(&MailAttachment, &mut ExpansionBudget) -> Result<T, ConvertError>,
{
    let mut depth_guard = budget.enter_depth()?;
    let mailbox = parse_mail_within_depth(
        bytes,
        format,
        origin,
        forced_encoding,
        &mut depth_guard,
        work,
    )?;
    let total_attachments = mailbox.messages.iter().map(|m| m.attachments.len()).sum();
    let mut dispatched = Vec::with_capacity(total_attachments);
    for message in &mailbox.messages {
        for attachment in &message.attachments {
            let value = on_attachment(attachment, &mut depth_guard)?;
            dispatched.push(value);
        }
    }
    Ok(DispatchedMailbox {
        mailbox,
        dispatched,
    })
}

fn parse_mail_within_depth(
    bytes: &[u8],
    format: MailFormat,
    origin: &str,
    forced_encoding: Option<&'static Encoding>,
    budget: &mut ExpansionBudget,
    work: &CountedWork,
) -> Result<ParsedMailbox, ConvertError> {
    work.count(Row::PageDocumentParses);
    let messages = match format {
        MailFormat::Eml => vec![eml::parse_eml_message(
            bytes,
            origin,
            1,
            origin,
            None,
            forced_encoding,
            budget,
        )?],
        MailFormat::Mbox => mbox::parse_mbox_messages(bytes, origin, forced_encoding, budget)?,
        MailFormat::Msg => vec![msg::parse_msg_message(
            bytes,
            origin,
            forced_encoding,
            budget,
        )?],
    };
    Ok(ParsedMailbox {
        format,
        origin: origin.to_owned(),
        messages,
    })
}

pub(super) fn format_attachment_origin(
    parent_message: &str,
    position: usize,
    display_name: &str,
) -> String {
    format!("{parent_message}#attachment/{position}:{display_name}")
}

fn write_message_text(out: &mut String, msg: &ParsedMessage) {
    if let Some(subject) = &msg.headers.subject {
        let _ = writeln!(out, "Subject: {subject}");
    }
    if let Some(from) = &msg.headers.from {
        let _ = writeln!(out, "From: {from}");
    }
    if let Some(to) = &msg.headers.to {
        let _ = writeln!(out, "To: {to}");
    }
    if let Some(cc) = &msg.headers.cc {
        let _ = writeln!(out, "Cc: {cc}");
    }
    if let Some(date) = &msg.headers.date {
        let _ = writeln!(out, "Date: {date}");
    }
    if let Some(body) = msg.plain_body.as_deref().or(msg.html_body.as_deref())
        && !body.is_empty()
    {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(body.trim_end());
        out.push('\n');
    }
    if !msg.attachments.is_empty() {
        out.push_str("\nAttachments:\n");
        for att in &msg.attachments {
            let name = att
                .normalized_filename
                .as_deref()
                .or(att.raw_filename.as_deref())
                .unwrap_or("<unnamed>");
            match &att.outcome {
                AttachmentOutcome::Extracted { bytes } => {
                    let _ = writeln!(
                        out,
                        "  [{}] {} ({}, {} bytes) — extracted",
                        att.position,
                        name,
                        att.content_type,
                        bytes.len()
                    );
                }
                AttachmentOutcome::Refused { reason, detail } => {
                    let _ = writeln!(
                        out,
                        "  [{}] {} — refused ({}): {}",
                        att.position,
                        name,
                        reason.code(),
                        detail
                    );
                }
            }
        }
    }
}

fn write_message_markdown(out: &mut String, msg: &ParsedMessage) {
    let title = msg.headers.subject.as_deref().unwrap_or("(No Subject)");
    let _ = writeln!(out, "# {title}\n");
    if let Some(from) = &msg.headers.from {
        let _ = writeln!(out, "- **From:** {from}");
    }
    if let Some(to) = &msg.headers.to {
        let _ = writeln!(out, "- **To:** {to}");
    }
    if let Some(cc) = &msg.headers.cc {
        let _ = writeln!(out, "- **Cc:** {cc}");
    }
    if let Some(date) = &msg.headers.date {
        let _ = writeln!(out, "- **Date:** {date}");
    }
    if let Some(body) = msg.plain_body.as_deref().or(msg.html_body.as_deref())
        && !body.is_empty()
    {
        out.push('\n');
        out.push_str(body.trim_end());
        out.push('\n');
    }
    if !msg.attachments.is_empty() {
        out.push_str("\n## Attachments\n\n");
        for att in &msg.attachments {
            let name = att
                .normalized_filename
                .as_deref()
                .or(att.raw_filename.as_deref())
                .unwrap_or("<unnamed>");
            match &att.outcome {
                AttachmentOutcome::Extracted { bytes } => {
                    let _ = writeln!(
                        out,
                        "- `{}` (position {}, `{}`, {} bytes): extracted",
                        name,
                        att.position,
                        att.content_type,
                        bytes.len()
                    );
                }
                AttachmentOutcome::Refused { reason, detail } => {
                    let _ = writeln!(
                        out,
                        "- `{}` (position {}): refused (`{}` — {})",
                        name,
                        att.position,
                        reason.code(),
                        detail
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod msg_tests;
#[cfg(test)]
mod tests;
