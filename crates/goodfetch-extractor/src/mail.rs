//! Bounded offline email parsing (`.eml`, `.mbox`, `.msg`; spec #4755, #4858;
//! ADR 0119).
//!
//! Pure over caller-supplied bytes: zero filesystem extraction, zero network
//! requests, zero callbacks outside the caller's dispatch hook, zero model
//! downloads, and zero inactive reader initialization. Preserves message
//! headers, body text, attachment order, parent identity, 1-based position,
//! origin provenance, and explicit extraction/refusal outcomes while sharing
//! one [`ExpansionBudget`] across nested parts and containers.

mod cfb_preflight;
mod eml;
mod mbox;
mod msg;

use std::collections::BTreeMap;
use std::fmt::Write as _;

use encoding_rs::Encoding;
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::convert::{
    ConvertFormats, ConvertResult, DocumentOmission, DocumentOmissionReason, DocumentTextStatus,
};
use goodfetch_protocol::page::{FormatsRequest, Metadata, PageFormats, Table};

use crate::bounded_io::ExpansionBudget;
use crate::convert_error::ConvertError;
use crate::doc_formats::{
    DispatchedContainer, FamilyFormatPolicy, NestedDispatchOutcome, any_nested_text,
    append_nested_omissions, collect_nested_tables, project_dispatched_convert,
    project_dispatched_page, validate_family_convert_formats, validate_family_page_formats,
};

/// Canonical MIME essence for RFC 5322 email messages (`.eml`).
pub(crate) const EML_CONTENT_TYPE: &str = "message/rfc822";
/// Canonical MIME essence for Unix mailbox containers (`.mbox`).
pub(crate) const MBOX_CONTENT_TYPE: &str = "application/mbox";
/// Canonical MIME essence for Microsoft Outlook CFB messages (`.msg`).
pub(crate) const MSG_CONTENT_TYPE: &str = "application/vnd.ms-outlook";

/// CFB magic prefix shared by `.msg` and legacy Office binary containers.
#[cfg(test)]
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
    /// Maps a MIME type essence (ASCII case-insensitive) to a supported
    /// [`MailFormat`].
    pub(crate) fn from_content_type(essence: &str) -> Option<Self> {
        let normalized = essence.split(';').next().unwrap_or("").trim();
        if normalized.eq_ignore_ascii_case(EML_CONTENT_TYPE) {
            return Some(Self::Eml);
        }
        if normalized.eq_ignore_ascii_case(MBOX_CONTENT_TYPE) {
            return Some(Self::Mbox);
        }
        if normalized.eq_ignore_ascii_case(MSG_CONTENT_TYPE) {
            return Some(Self::Msg);
        }
        None
    }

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
#[cfg(test)]
pub(crate) fn detect_mail_format(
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
    #[cfg(test)]
    pub(crate) const fn is_extracted(&self) -> bool {
        matches!(self.outcome, AttachmentOutcome::Extracted { .. })
    }

    /// Returns the refusal reason when this attachment was refused.
    #[cfg(test)]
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
#[cfg(test)]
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

const MAIL_FORMAT_POLICY: FamilyFormatPolicy = FamilyFormatPolicy {
    family: "Email",
    tables: true,
    per_page_markdown: false,
    supported_list: "`markdown`, `text`, `tables`, and `metadata`",
};

impl DispatchedMailbox<NestedDispatchOutcome> {
    fn attachment_pairs(&self) -> impl Iterator<Item = (&MailAttachment, &NestedDispatchOutcome)> {
        self.mailbox
            .messages
            .iter()
            .flat_map(|msg| msg.attachments.iter())
            .zip(self.dispatched.iter())
    }
}

impl DispatchedContainer for DispatchedMailbox<NestedDispatchOutcome> {
    fn content_type(&self) -> &'static str {
        self.mailbox.format.content_type()
    }

    fn policy(&self) -> &'static FamilyFormatPolicy {
        &MAIL_FORMAT_POLICY
    }

    fn render_text(&self) -> String {
        let mut out = self.mailbox.render_text();
        for (att, outcome) in self.attachment_pairs() {
            if let NestedDispatchOutcome::Parsed(content) = outcome
                && !content.text.trim().is_empty()
            {
                let name = att
                    .normalized_filename
                    .as_deref()
                    .or(att.raw_filename.as_deref())
                    .unwrap_or("<unnamed>");
                let _ = write!(
                    out,
                    "\n\n--- Attachment [{}] {} ({}) ---\n{}",
                    att.position,
                    name,
                    content.content_type,
                    content.text.trim_end()
                );
            }
        }
        out
    }

    fn render_markdown(&self) -> String {
        let mut out = self.mailbox.render_markdown();
        for (att, outcome) in self.attachment_pairs() {
            if let NestedDispatchOutcome::Parsed(content) = outcome
                && !content.markdown.trim().is_empty()
            {
                let name = att
                    .normalized_filename
                    .as_deref()
                    .or(att.raw_filename.as_deref())
                    .unwrap_or("<unnamed>");
                let _ = write!(
                    out,
                    "\n\n### Attachment `{}` (position {}, `{}`)\n\n{}",
                    name,
                    att.position,
                    content.content_type,
                    content.markdown.trim_end()
                );
            }
        }
        out
    }

    fn tables(&self) -> Vec<Table> {
        collect_nested_tables(&self.dispatched)
    }

    fn omissions(&self) -> Vec<DocumentOmission> {
        let mut omissions = self.mailbox.omissions();
        append_nested_omissions(
            &mut omissions,
            self.attachment_pairs()
                .map(|(att, outcome)| (att.position, att.origin.as_str(), outcome)),
        );
        omissions
    }

    fn metadata(&self) -> Metadata {
        let mut meta = BTreeMap::new();
        meta.insert(
            "mail_format".to_owned(),
            self.mailbox.format.label().to_owned(),
        );
        meta.insert(
            "message_count".to_owned(),
            self.mailbox.messages.len().to_string(),
        );
        let title = self.mailbox.messages.first().and_then(|first| {
            for (k, v) in [
                ("from", &first.headers.from),
                ("to", &first.headers.to),
                ("date", &first.headers.date),
                ("message_id", &first.headers.message_id),
            ] {
                if let Some(val) = v {
                    meta.insert(k.to_owned(), val.clone());
                }
            }
            first.headers.subject.clone()
        });
        Metadata {
            title,
            description: None,
            canonical: None,
            lang: None,
            open_graph: Vec::new(),
            twitter: Vec::new(),
            json_ld: Vec::new(),
            microdata: Vec::new(),
            meta,
        }
    }

    fn text_status(&self) -> DocumentTextStatus {
        let has_message_text = self.mailbox.messages.iter().any(|m| {
            m.plain_body
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
                || m.html_body.as_deref().is_some_and(|s| !s.trim().is_empty())
                || m.headers.subject.is_some()
        });
        if has_message_text || any_nested_text(&self.dispatched) {
            DocumentTextStatus::Present
        } else {
            DocumentTextStatus::InsufficientText
        }
    }
}

/// Validates `document.convert` format compatibility for an email container
/// BEFORE parsing.
pub(crate) fn validate_mail_convert_formats(
    content_type: &str,
    formats: ConvertFormats,
    fields: &BTreeMap<String, String>,
) -> Result<(), ConvertError> {
    validate_family_convert_formats(content_type, formats, fields, &MAIL_FORMAT_POLICY)
}

/// Projects a [`DispatchedMailbox`] into a protocol [`ConvertResult`].
pub(crate) fn mail_convert_result(
    parsed: &DispatchedMailbox<NestedDispatchOutcome>,
    formats: ConvertFormats,
    fields: &BTreeMap<String, String>,
    base_url: Option<String>,
    raw_bytes_length: u64,
) -> Result<ConvertResult, ConvertError> {
    project_dispatched_convert(parsed, formats, fields, base_url, raw_bytes_length)
}

/// Validates `page.formats` compatibility for an email container BEFORE
/// parsing.
pub(crate) fn validate_mail_page_formats(
    content_type: &str,
    request: &FormatsRequest,
) -> Result<(), ConvertError> {
    validate_family_page_formats(content_type, request, &MAIL_FORMAT_POLICY)
}

/// Projects a [`DispatchedMailbox`] into a protocol [`PageFormats`] answer.
pub(crate) fn mail_page_formats(
    parsed: &DispatchedMailbox<NestedDispatchOutcome>,
    request: &FormatsRequest,
    url: &str,
) -> Result<PageFormats, ConvertError> {
    project_dispatched_page(parsed, request, url)
}

#[cfg(test)]
mod msg_tests;
#[cfg(test)]
mod tests;
