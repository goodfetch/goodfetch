//! Clean-room Microsoft Outlook `.msg` (MS-OXMSG) MAPI properties parser over
//! `cfb 0.17.0` with strict CFB preflight cycle/bounds checks (spec #4755,
//! #4858; ADR 0119).

use std::io::Cursor;

use cfb::{CompoundFile, OpenOptions};
use encoding_rs::Encoding;
use goodfetch_encoding::sniff;

use super::{
    AttachmentDisposition, AttachmentOutcome, AttachmentRefusalReason, MailAttachment,
    MessageHeaders, ParsedMessage, format_attachment_origin,
};
use crate::bounded_io::cfb::{CfbPreflightPolicy, preflight_cfb};
use crate::bounded_io::{
    ExpansionBudget, decode_text_bytes, decode_text_bytes_for, limit_exceeded_error, read_bounded,
    sanitize_archive_path, unreadable_document_error,
};
use crate::convert_error::ConvertError;

/// Internal stream buffer cap passed to `cfb::OpenOptions`.
const CFB_STREAM_BUFFER_CAP: usize = 64 * 1024;
/// Top-level MS-OXMSG `__properties_version1.0` fixed header length (32 bytes).
const MSG_PROPS_HEADER_LEN: usize = 32;
/// Fixed-size MAPI property entry size in `__properties_version1.0` (16 bytes).
const MAPI_PROP_ENTRY_LEN: usize = 16;

const PROP_PREFIX: &str = "__substg1.0_";
const ATTACH_STORAGE_PREFIX: &str = "__attach_version1.0_#";

#[derive(Clone, Copy)]
struct MsgTextEncoding<'a> {
    codepage_label: Option<&'a str>,
    forced: Option<&'static Encoding>,
}

/// Parses an Outlook `.msg` CFB container into message headers, plain/HTML
/// bodies, and ordered attachments under `budget`.
pub(super) fn parse_msg_message(
    bytes: &[u8],
    origin: &str,
    forced_encoding: Option<&'static Encoding>,
    budget: &mut ExpansionBudget,
) -> Result<ParsedMessage, ConvertError> {
    preflight_cfb(
        bytes,
        CfbPreflightPolicy::strict(budget.limits().max_entries),
    )?;

    let mut comp = OpenOptions::new()
        .max_buffer_size(CFB_STREAM_BUFFER_CAP)
        .open_with(Cursor::new(bytes))
        .map_err(|err| unreadable_document_error(format!("invalid Outlook .msg CFB: {err}")))?;

    let (root_streams, attach_storages) = collect_root_mapi_entries(&comp, budget)?;
    let codepage_label = read_message_codepage(&mut comp, &root_streams, budget)?;
    let encoding = MsgTextEncoding {
        codepage_label,
        forced: forced_encoding,
    };
    let headers = read_msg_headers(&mut comp, &root_streams, encoding, budget)?;
    let plain_body = read_string_prop(&mut comp, "/", &root_streams, "1000", encoding, budget)?;
    let html_body = read_html_prop(&mut comp, &root_streams, encoding, budget)?;

    let mut attachments = Vec::with_capacity(attach_storages.len());
    for (idx, storage_name) in attach_storages.into_iter().enumerate() {
        let att =
            parse_msg_attachment(&mut comp, origin, idx + 1, &storage_name, encoding, budget)?;
        attachments.push(att);
    }

    Ok(ParsedMessage {
        parent: origin.to_owned(),
        position: 1,
        origin: origin.to_owned(),
        envelope_from: None,
        headers,
        plain_body,
        html_body,
        attachments,
    })
}

fn read_msg_headers(
    comp: &mut CompoundFile<Cursor<&[u8]>>,
    root_streams: &[String],
    encoding: MsgTextEncoding<'_>,
    budget: &mut ExpansionBudget,
) -> Result<MessageHeaders, ConvertError> {
    let subject = read_string_prop(comp, "/", root_streams, "0037", encoding, budget)?;
    let sender_name = read_string_prop(comp, "/", root_streams, "0C1A", encoding, budget)?;
    let sender_email = read_first_string_prop(
        comp,
        "/",
        root_streams,
        &["0C1F", "5D01", "0065"],
        encoding,
        budget,
    )?;
    let from = format_sender(sender_name, sender_email);
    let to = read_string_prop(comp, "/", root_streams, "0E04", encoding, budget)?;
    let cc = read_string_prop(comp, "/", root_streams, "0E03", encoding, budget)?;
    let message_id = read_string_prop(comp, "/", root_streams, "1035", encoding, budget)?;
    Ok(MessageHeaders {
        subject,
        from,
        to,
        cc,
        date: None,
        message_id,
    })
}

/// Collects top-level stream names and sorted `__attach_version1.0_#*` storage
/// names, verifying the CFB actually contains MS-OXMSG MAPI structures.
fn collect_root_mapi_entries(
    comp: &CompoundFile<Cursor<&[u8]>>,
    budget: &mut ExpansionBudget,
) -> Result<(Vec<String>, Vec<String>), ConvertError> {
    let mut streams = Vec::new();
    let mut attachments: Vec<(Option<u32>, String)> = Vec::new();
    let mut has_mapi_marker = false;

    for entry in comp.read_root_storage() {
        budget.reserve_entry()?;
        let name = entry.name().to_owned();
        let lower = name.to_ascii_lowercase();
        if lower == "__properties_version1.0"
            || lower.starts_with(PROP_PREFIX)
            || lower.starts_with("__recip_version1.0_#")
            || lower == "__nameid_version1.0"
        {
            has_mapi_marker = true;
        }
        if entry.is_storage() && lower.starts_with(ATTACH_STORAGE_PREFIX) {
            has_mapi_marker = true;
            let suffix = &lower[ATTACH_STORAGE_PREFIX.len()..];
            let index = u32::from_str_radix(suffix, 16).ok();
            attachments.push((index, name));
        } else if entry.is_stream() {
            streams.push(name);
        }
    }

    if !has_mapi_marker {
        return Err(unreadable_document_error(
            "CFB container does not contain Outlook MS-OXMSG MAPI streams".to_owned(),
        ));
    }

    attachments.sort_by(|(idx_a, name_a), (idx_b, name_b)| {
        idx_a.cmp(idx_b).then_with(|| {
            name_a
                .to_ascii_lowercase()
                .cmp(&name_b.to_ascii_lowercase())
        })
    });

    Ok((
        streams,
        attachments.into_iter().map(|(_, name)| name).collect(),
    ))
}

fn read_message_codepage(
    comp: &mut CompoundFile<Cursor<&[u8]>>,
    root_streams: &[String],
    budget: &mut ExpansionBudget,
) -> Result<Option<&'static str>, ConvertError> {
    let Some(prop_stream_name) = root_streams
        .iter()
        .find(|n| n.eq_ignore_ascii_case("__properties_version1.0"))
    else {
        return Ok(None);
    };

    let bytes = read_cfb_stream_bounded(comp, &format!("/{prop_stream_name}"), budget)?;
    if bytes.len() < MSG_PROPS_HEADER_LEN {
        return Ok(None);
    }

    let mut internet_cpid = None;
    let mut message_cpid = None;
    for chunk in bytes[MSG_PROPS_HEADER_LEN..]
        .as_chunks::<MAPI_PROP_ENTRY_LEN>()
        .0
    {
        let prop_type = u16::from_le_bytes([chunk[0], chunk[1]]);
        let prop_id = u16::from_le_bytes([chunk[2], chunk[3]]);
        if prop_type == 0x0003 {
            let value = u32::from_le_bytes([chunk[8], chunk[9], chunk[10], chunk[11]]);
            if prop_id == 0x3FDE {
                internet_cpid = Some(value);
            } else if prop_id == 0x3FFD {
                message_cpid = Some(value);
            }
        }
    }

    Ok(internet_cpid
        .or(message_cpid)
        .and_then(windows_codepage_to_whatwg_label))
}

fn parse_msg_attachment(
    comp: &mut CompoundFile<Cursor<&[u8]>>,
    message_origin: &str,
    position: usize,
    storage_name: &str,
    encoding: MsgTextEncoding<'_>,
    budget: &mut ExpansionBudget,
) -> Result<MailAttachment, ConvertError> {
    let storage_path = format!("/{storage_name}");
    let (child_streams, has_embedded_object) =
        collect_attachment_children(comp, &storage_path, storage_name, budget)?;

    let prefix = format!("{storage_path}/");
    let raw_filename = read_attachment_filename(comp, &prefix, &child_streams, encoding, budget)?;
    let mime_tag = read_string_prop(comp, &prefix, &child_streams, "370E", encoding, budget)?;

    let normalized_filename = match raw_filename.as_deref() {
        Some(raw) => match sanitize_archive_path(raw) {
            Ok(clean) => Some(clean),
            Err(err) => {
                return Ok(refused_msg_attachment(
                    message_origin,
                    position,
                    raw_filename,
                    None,
                    mime_tag,
                    AttachmentRefusalReason::PathTraversal,
                    err.to_string(),
                ));
            }
        },
        None => None,
    };

    let Some(data_stream) = find_prop_stream(&child_streams, "3701", "0102") else {
        let (reason, detail) = if has_embedded_object {
            (
                AttachmentRefusalReason::UnsupportedObject,
                "Outlook attachment is an embedded OLE/MAPI object (`3701000D`) rather than a binary stream".to_owned(),
            )
        } else {
            (
                AttachmentRefusalReason::MalformedPart,
                "Outlook attachment storage is missing binary payload stream `__substg1.0_37010102`"
                    .to_owned(),
            )
        };
        return Ok(refused_msg_attachment(
            message_origin,
            position,
            raw_filename,
            normalized_filename,
            mime_tag,
            reason,
            detail,
        ));
    };

    let bytes = read_cfb_stream_bounded(comp, &format!("{prefix}{data_stream}"), budget)?;
    let content_type = match mime_tag {
        Some(tag) if !tag.trim().is_empty() => tag.trim().to_ascii_lowercase(),
        _ => sniff(&bytes, normalized_filename.as_deref().unwrap_or("")).to_owned(),
    };
    let fallback = format!("attachment-{position}");
    let display = normalized_filename.as_deref().unwrap_or(&fallback);
    let origin = format_attachment_origin(message_origin, position, display);
    let size_bytes = bytes.len();

    Ok(MailAttachment {
        parent: message_origin.to_owned(),
        position,
        origin,
        raw_filename,
        normalized_filename,
        content_type,
        disposition: AttachmentDisposition::Attachment,
        size_bytes,
        outcome: AttachmentOutcome::Extracted { bytes },
    })
}

fn collect_attachment_children(
    comp: &CompoundFile<Cursor<&[u8]>>,
    storage_path: &str,
    storage_name: &str,
    budget: &mut ExpansionBudget,
) -> Result<(Vec<String>, bool), ConvertError> {
    let mut child_streams = Vec::new();
    let mut has_embedded_object = false;
    let entries = comp.read_storage(storage_path).map_err(|err| {
        unreadable_document_error(format!(
            "failed to read Outlook attachment storage `{storage_name}`: {err}"
        ))
    })?;
    for entry in entries {
        budget.reserve_entry()?;
        let name = entry.name().to_owned();
        if entry.is_stream() {
            child_streams.push(name);
        } else if entry.is_storage() && name.eq_ignore_ascii_case("__substg1.0_3701000D") {
            has_embedded_object = true;
        }
    }
    Ok((child_streams, has_embedded_object))
}

fn read_attachment_filename(
    comp: &mut CompoundFile<Cursor<&[u8]>>,
    prefix: &str,
    child_streams: &[String],
    encoding: MsgTextEncoding<'_>,
    budget: &mut ExpansionBudget,
) -> Result<Option<String>, ConvertError> {
    read_first_string_prop(
        comp,
        prefix,
        child_streams,
        &["3707", "3704", "3001"],
        encoding,
        budget,
    )
}

fn refused_msg_attachment(
    message_origin: &str,
    position: usize,
    raw_filename: Option<String>,
    normalized_filename: Option<String>,
    mime_tag: Option<String>,
    reason: AttachmentRefusalReason,
    detail: String,
) -> MailAttachment {
    let fallback = format!("attachment-{position}");
    let display = normalized_filename
        .as_deref()
        .or(raw_filename.as_deref())
        .unwrap_or(&fallback);
    let origin = format_attachment_origin(message_origin, position, display);
    MailAttachment {
        parent: message_origin.to_owned(),
        position,
        origin,
        raw_filename,
        normalized_filename,
        content_type: mime_tag.unwrap_or_else(|| "application/octet-stream".to_owned()),
        disposition: AttachmentDisposition::Attachment,
        size_bytes: 0,
        outcome: AttachmentOutcome::Refused { reason, detail },
    }
}

fn read_first_string_prop(
    comp: &mut CompoundFile<Cursor<&[u8]>>,
    prefix: &str,
    streams: &[String],
    prop_ids: &[&str],
    encoding: MsgTextEncoding<'_>,
    budget: &mut ExpansionBudget,
) -> Result<Option<String>, ConvertError> {
    for &prop_id in prop_ids {
        if let Some(value) = read_string_prop(comp, prefix, streams, prop_id, encoding, budget)? {
            return Ok(Some(value));
        }
    }
    Ok(None)
}

fn read_string_prop(
    comp: &mut CompoundFile<Cursor<&[u8]>>,
    prefix: &str,
    streams: &[String],
    prop_id_hex: &str,
    encoding: MsgTextEncoding<'_>,
    budget: &mut ExpansionBudget,
) -> Result<Option<String>, ConvertError> {
    if let Some(unicode_stream) = find_prop_stream(streams, prop_id_hex, "001F") {
        let raw = read_cfb_stream_bounded(comp, &format!("{prefix}{unicode_stream}"), budget)?;
        let decoded = decode_utf16le_strip_nul(&raw)?;
        return Ok((!decoded.is_empty()).then_some(decoded));
    }
    if let Some(ansi_stream) = find_prop_stream(streams, prop_id_hex, "001E") {
        let raw = read_cfb_stream_bounded(comp, &format!("{prefix}{ansi_stream}"), budget)?;
        let trimmed = strip_trailing_nul_bytes(&raw);
        let decoded = decode_text_bytes(trimmed, encoding.forced, encoding.codepage_label)?;
        return Ok((!decoded.text.is_empty()).then_some(decoded.text));
    }
    Ok(None)
}

fn read_html_prop(
    comp: &mut CompoundFile<Cursor<&[u8]>>,
    streams: &[String],
    encoding: MsgTextEncoding<'_>,
    budget: &mut ExpansionBudget,
) -> Result<Option<String>, ConvertError> {
    if let Some(bin_stream) = find_prop_stream(streams, "1013", "0102") {
        let raw = read_cfb_stream_bounded(comp, &format!("/{bin_stream}"), budget)?;
        let trimmed = strip_trailing_nul_bytes(&raw);
        let decoded = decode_text_bytes_for(
            trimmed,
            "text/html",
            encoding.forced,
            encoding.codepage_label,
        )?;
        return Ok((!decoded.text.is_empty()).then_some(decoded.text));
    }
    read_string_prop(comp, "/", streams, "1013", encoding, budget)
}

fn find_prop_stream<'a>(
    streams: &'a [String],
    prop_id_hex: &str,
    prop_type_hex: &str,
) -> Option<&'a str> {
    let target = format!("{PROP_PREFIX}{prop_id_hex}{prop_type_hex}");
    streams
        .iter()
        .find(|name| name.eq_ignore_ascii_case(&target))
        .map(String::as_str)
}

fn read_cfb_stream_bounded(
    comp: &mut CompoundFile<Cursor<&[u8]>>,
    path: &str,
    budget: &mut ExpansionBudget,
) -> Result<Vec<u8>, ConvertError> {
    let entry = comp.entry(path).map_err(|err| {
        unreadable_document_error(format!("Outlook .msg stream `{path}` not readable: {err}"))
    })?;
    let max_member = u64::try_from(budget.limits().max_member_bytes).unwrap_or(u64::MAX);
    if entry.len() > max_member {
        return Err(limit_exceeded_error(format!(
            "Outlook .msg stream `{path}` ({} bytes) exceeded per-member limit ({max_member} bytes)",
            entry.len()
        )));
    }
    let remaining = u64::try_from(budget.remaining_bytes()).unwrap_or(u64::MAX);
    if entry.len() > remaining {
        return Err(limit_exceeded_error(format!(
            "Outlook .msg stream `{path}` ({} bytes) exceeded remaining expansion budget ({remaining} bytes)",
            entry.len()
        )));
    }
    let stream = comp.open_stream(path).map_err(|err| {
        unreadable_document_error(format!(
            "failed to open Outlook .msg stream `{path}`: {err}"
        ))
    })?;
    read_bounded(stream, budget.limits().max_member_bytes, budget)
}

fn decode_utf16le_strip_nul(bytes: &[u8]) -> Result<String, ConvertError> {
    if !bytes.len().is_multiple_of(2) {
        return Err(unreadable_document_error(format!(
            "MAPI UTF-16LE property stream has odd byte length ({})",
            bytes.len()
        )));
    }
    let mut units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_le_bytes(pair))
        .collect();
    while units.last() == Some(&0) {
        units.pop();
    }
    String::from_utf16(&units).map_err(|err| {
        unreadable_document_error(format!("invalid UTF-16LE sequence in MAPI property: {err}"))
    })
}

fn strip_trailing_nul_bytes(mut bytes: &[u8]) -> &[u8] {
    while let Some(rest) = bytes.strip_suffix(&[0]) {
        bytes = rest;
    }
    bytes
}

fn format_sender(name: Option<String>, email: Option<String>) -> Option<String> {
    match (name, email) {
        (Some(n), Some(e)) => {
            let nt = n.trim();
            let et = e.trim();
            if nt.is_empty() {
                (!et.is_empty()).then(|| et.to_owned())
            } else if et.is_empty() || nt.eq_ignore_ascii_case(et) {
                Some(nt.to_owned())
            } else {
                Some(format!("{nt} <{et}>"))
            }
        }
        (Some(n), None) => {
            let nt = n.trim();
            (!nt.is_empty()).then(|| nt.to_owned())
        }
        (None, Some(e)) => {
            let et = e.trim();
            (!et.is_empty()).then(|| et.to_owned())
        }
        (None, None) => None,
    }
}

fn windows_codepage_to_whatwg_label(cpid: u32) -> Option<&'static str> {
    match cpid {
        932 => Some("shift_jis"),
        936 => Some("gbk"),
        949 => Some("euc-kr"),
        950 => Some("big5"),
        1250 => Some("windows-1250"),
        1251 => Some("windows-1251"),
        1252 => Some("windows-1252"),
        1253 => Some("windows-1253"),
        1254 => Some("windows-1254"),
        1255 => Some("windows-1255"),
        1256 => Some("windows-1256"),
        1257 => Some("windows-1257"),
        1258 => Some("windows-1258"),
        20127 | 65001 => Some("utf-8"),
        28591 => Some("iso-8859-1"),
        28592 => Some("iso-8859-2"),
        28595 => Some("iso-8859-5"),
        28597 => Some("iso-8859-7"),
        28598 => Some("iso-8859-8"),
        28599 => Some("iso-8859-9"),
        28605 => Some("iso-8859-15"),
        _ => None,
    }
}
