//! Bounded EPUB 2 & EPUB 3 (`application/epub+zip`) container opening,
//! DRM/encryption refusal, and strict spine-order chapter extraction
//! (spec #4755, #4859).

use std::collections::BTreeMap;
use std::io::Cursor;

use goodfetch_protocol::convert::{
    DocumentOmission, DocumentOmissionReason, DocumentPageStatus, DocumentTextStatus,
};
use zip::ZipArchive;
use zip::result::ZipError;

use super::opf::{ParsedOpf, parse_container_rootfile, parse_opf_document};
use super::path::{
    archive_parent_dir, preflight_xhtml_chapter, preflight_xml_strict,
    resolve_container_rootfile_path,
};
use super::xhtml::extract_xhtml_chapter;
use super::{EPUB_CONTENT_TYPE, MAX_EBOOK_OUTPUT_BYTES, ParsedEbook, ParsedEbookChapter};
use crate::bounded_io::{
    ExpansionBudget, decode_text_bytes_for, limit_exceeded_error, read_bounded,
    sanitize_archive_path, unreadable_document_error,
};
use crate::convert_error::ConvertError;

const CONTAINER_PATH: &str = "META-INF/container.xml";
const ENCRYPTION_PATH_LOWER: &str = "meta-inf/encryption.xml";
const RIGHTS_PATH_LOWER: &str = "meta-inf/rights.xml";
const MIMETYPE_PATH_LOWER: &str = "mimetype";

/// Parses an EPUB 2 or EPUB 3 archive using a caller-supplied shared
/// [`ExpansionBudget`] across `mimetype`, `META-INF/container.xml`, the OPF
/// package document, and every XHTML spine chapter.
pub(super) fn parse_epub_with_budget(
    bytes: &[u8],
    budget: &mut ExpansionBudget,
) -> Result<ParsedEbook, ConvertError> {
    let mut depth_guard = budget.enter_depth()?;
    let limits = depth_guard.limits();
    let mut archive =
        ZipArchive::new(Cursor::new(bytes)).map_err(|err| map_zip_open_error(&err))?;

    if archive.len() > limits.max_entries {
        return Err(limit_exceeded_error(format!(
            "EPUB archive entry count ({}) exceeded limit ({})",
            archive.len(),
            limits.max_entries
        )));
    }

    let index = build_archive_index(&mut archive, &mut depth_guard)?;

    // Refuse DRM-protected or encrypted/obfuscated EPUB packages explicitly.
    reject_drm_or_encryption(&mut archive, &index, &mut depth_guard)?;

    // Validate optional `mimetype` member when present.
    validate_optional_mimetype(&mut archive, &index, &mut depth_guard)?;

    // Locate and parse `META-INF/container.xml`.
    let container_idx = find_entry_ci(&index, CONTAINER_PATH).ok_or_else(|| {
        unreadable_document_error(
            "EPUB archive is missing required `META-INF/container.xml`".to_owned(),
        )
    })?;
    let container_bytes = read_zip_member(&mut archive, container_idx, &mut depth_guard)?;
    preflight_xml_strict(&container_bytes)?;
    let container_decoded = decode_text_bytes_for(&container_bytes, "application/xml", None, None)?;
    let raw_rootfile = parse_container_rootfile(&container_decoded.text)?;
    let opf_path = resolve_container_rootfile_path(&raw_rootfile)?;

    // Read and parse OPF package document.
    let opf_idx = find_entry_exact_or_ci(&index, &opf_path).ok_or_else(|| {
        unreadable_document_error(format!(
            "EPUB OPF package `{opf_path}` referenced by container.xml is missing from archive"
        ))
    })?;
    let opf_bytes = read_zip_member(&mut archive, opf_idx, &mut depth_guard)?;
    preflight_xml_strict(&opf_bytes)?;
    let opf_decoded =
        decode_text_bytes_for(&opf_bytes, "application/oebps-package+xml", None, None)?;
    let opf_dir = archive_parent_dir(&opf_path);
    let opf = parse_opf_document(&opf_decoded.text, opf_dir, limits.max_entries)?;

    if opf.spine.is_empty() {
        return Err(unreadable_document_error(
            "EPUB OPF spine contains no chapter references".to_owned(),
        ));
    }

    extract_spine_chapters(&mut archive, &index, opf, &mut depth_guard)
}

fn build_archive_index(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    budget: &mut ExpansionBudget,
) -> Result<BTreeMap<String, usize>, ConvertError> {
    let mut index = BTreeMap::new();
    for i in 0..archive.len() {
        budget.reserve_entry()?;
        let entry = archive.by_index_raw(i).map_err(map_zip_member_error)?;
        let raw_name = entry.name().map_err(map_zip_member_error)?.into_owned();
        let is_dir = entry.is_dir();
        drop(entry);

        if is_dir {
            let trimmed = raw_name.trim_end_matches(['/', '\\']);
            if !trimmed.is_empty() {
                let _ = sanitize_archive_path(trimmed)?;
            }
            continue;
        }
        let clean = sanitize_archive_path(&raw_name)?;
        index.entry(clean).or_insert(i);
    }
    Ok(index)
}

fn reject_drm_or_encryption(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    index: &BTreeMap<String, usize>,
    budget: &mut ExpansionBudget,
) -> Result<(), ConvertError> {
    if find_entry_ci(index, RIGHTS_PATH_LOWER).is_some() {
        return Err(unreadable_document_error(
            "EPUB is DRM-protected (`META-INF/rights.xml` present) and cannot be read".to_owned(),
        ));
    }
    if let Some(enc_idx) = find_entry_ci(index, ENCRYPTION_PATH_LOWER) {
        let enc_bytes = read_zip_member(archive, enc_idx, budget)?;
        preflight_xml_strict(&enc_bytes)?;
        return Err(unreadable_document_error(
            "EPUB contains encrypted or obfuscated content (`META-INF/encryption.xml` present) and cannot be read without decryption".to_owned(),
        ));
    }
    Ok(())
}

fn validate_optional_mimetype(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    index: &BTreeMap<String, usize>,
    budget: &mut ExpansionBudget,
) -> Result<(), ConvertError> {
    let Some(idx) = find_entry_ci(index, MIMETYPE_PATH_LOWER) else {
        return Ok(());
    };
    let bytes = read_zip_member(archive, idx, budget)?;
    let text = std::str::from_utf8(&bytes).map_err(|_| {
        unreadable_document_error("EPUB `mimetype` entry is not valid UTF-8".to_owned())
    })?;
    let trimmed = text.trim();
    if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case(EPUB_CONTENT_TYPE) {
        return Err(unreadable_document_error(format!(
            "EPUB `mimetype` entry declares `{trimmed}` instead of `{EPUB_CONTENT_TYPE}`"
        )));
    }
    Ok(())
}

fn read_zip_member(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    index: usize,
    budget: &mut ExpansionBudget,
) -> Result<Vec<u8>, ConvertError> {
    let entry = archive.by_index(index).map_err(map_zip_member_error)?;
    let max_member = budget.limits().max_member_bytes;
    read_bounded(entry, max_member, budget)
}

fn find_entry_exact_or_ci(index: &BTreeMap<String, usize>, path: &str) -> Option<usize> {
    index
        .get(path)
        .copied()
        .or_else(|| find_entry_ci(index, path))
}

fn find_entry_ci(index: &BTreeMap<String, usize>, target: &str) -> Option<usize> {
    index
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(target))
        .map(|(_, &idx)| idx)
}

fn extract_spine_chapters(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    index: &BTreeMap<String, usize>,
    opf: ParsedOpf,
    budget: &mut ExpansionBudget,
) -> Result<ParsedEbook, ConvertError> {
    let mut chapters = Vec::with_capacity(opf.spine.len());
    let mut omissions = Vec::new();
    let mut combined_text_parts = Vec::new();
    let mut combined_markdown_parts = Vec::new();
    let mut output_bytes_used = 0_usize;
    let mut has_any_text = false;

    for (idx, itemref) in opf.spine.iter().enumerate() {
        let chapter_num = u32::try_from(idx + 1).unwrap_or(u32::MAX);

        let Some(manifest_item) = opf.manifest.get(&itemref.idref) else {
            let detail = format!(
                "EPUB spine item `{}` at chapter {chapter_num} is missing from OPF manifest",
                itemref.idref
            );
            record_unreadable_chapter(
                &mut chapters,
                &mut omissions,
                chapter_num,
                itemref.idref.clone(),
                None,
                itemref.linear,
                detail,
            );
            continue;
        };

        let Some(member_idx) = find_entry_exact_or_ci(index, &manifest_item.href) else {
            let detail = format!(
                "EPUB spine chapter `{}` (`{}`) is missing from archive",
                manifest_item.href, itemref.idref
            );
            record_unreadable_chapter(
                &mut chapters,
                &mut omissions,
                chapter_num,
                itemref.idref.clone(),
                Some(manifest_item.href.clone()),
                itemref.linear,
                detail,
            );
            continue;
        };

        if !is_readable_spine_media_type(&manifest_item.media_type) {
            let detail = format!(
                "EPUB spine chapter `{}` has unsupported media type `{}`",
                manifest_item.href, manifest_item.media_type
            );
            record_unreadable_chapter(
                &mut chapters,
                &mut omissions,
                chapter_num,
                itemref.idref.clone(),
                Some(manifest_item.href.clone()),
                itemref.linear,
                detail,
            );
            continue;
        }

        let chapter_bytes = read_zip_member(archive, member_idx, budget)?;
        let remaining_output = MAX_EBOOK_OUTPUT_BYTES.saturating_sub(output_bytes_used);
        let outcome =
            extract_chapter_content(&chapter_bytes, &manifest_item.media_type, remaining_output)?;
        push_extracted_chapter(
            &mut ChapterAccum {
                chapters: &mut chapters,
                omissions: &mut omissions,
                combined_text_parts: &mut combined_text_parts,
                combined_markdown_parts: &mut combined_markdown_parts,
                output_bytes_used: &mut output_bytes_used,
                has_any_text: &mut has_any_text,
            },
            chapter_num,
            itemref.idref.clone(),
            manifest_item.href.clone(),
            itemref.linear,
            outcome,
        )?;
    }

    let text_status = if has_any_text {
        DocumentTextStatus::Present
    } else {
        DocumentTextStatus::InsufficientText
    };

    Ok(ParsedEbook {
        content_type: EPUB_CONTENT_TYPE.to_owned(),
        format: opf.format,
        text_status,
        chapters,
        omissions,
        combined_text: combined_text_parts.join("\n\n"),
        combined_markdown: combined_markdown_parts.join("\n\n"),
        metadata: opf.metadata,
    })
}

struct ChapterContent {
    headings: Vec<super::EbookHeading>,
    title: Option<String>,
    text: String,
    markdown: String,
}

struct ChapterAccum<'a> {
    chapters: &'a mut Vec<ParsedEbookChapter>,
    omissions: &'a mut Vec<DocumentOmission>,
    combined_text_parts: &'a mut Vec<String>,
    combined_markdown_parts: &'a mut Vec<String>,
    output_bytes_used: &'a mut usize,
    has_any_text: &'a mut bool,
}

fn extract_chapter_content(
    chapter_bytes: &[u8],
    media_type: &str,
    remaining_output: usize,
) -> Result<ChapterContent, ConvertError> {
    if media_type == "text/plain" {
        let decoded = decode_text_bytes_for(chapter_bytes, "text/plain", None, None)?;
        let trimmed = decoded.text.trim().to_owned();
        return Ok(ChapterContent {
            headings: Vec::new(),
            title: None,
            text: trimmed.clone(),
            markdown: trimmed,
        });
    }
    preflight_xhtml_chapter(chapter_bytes)?;
    let ct = if media_type.is_empty() {
        "application/xhtml+xml"
    } else {
        media_type
    };
    let decoded = decode_text_bytes_for(chapter_bytes, ct, None, None)?;
    let extracted = extract_xhtml_chapter(&decoded.text, remaining_output)?;
    let title = extracted
        .headings
        .first()
        .map(|h| h.text.clone())
        .or(extracted.head_title);
    Ok(ChapterContent {
        headings: extracted.headings,
        title,
        text: extracted.text,
        markdown: extracted.markdown,
    })
}

fn push_extracted_chapter(
    acc: &mut ChapterAccum<'_>,
    chapter_num: u32,
    idref: String,
    href: String,
    linear: bool,
    content: ChapterContent,
) -> Result<(), ConvertError> {
    if content.text.is_empty() && content.markdown.is_empty() {
        acc.omissions.push(DocumentOmission {
            page: Some(chapter_num),
            reason: DocumentOmissionReason::BlankPage,
            detail: Some(format!("EPUB spine chapter `{href}` has no readable text")),
        });
        acc.chapters.push(ParsedEbookChapter {
            index: chapter_num,
            idref: Some(idref),
            href: Some(href),
            title: content.title,
            linear,
            status: DocumentPageStatus::Blank,
            headings: content.headings,
            text: None,
            markdown: None,
            omission_reason: Some(DocumentOmissionReason::BlankPage),
            omission_detail: None,
        });
        return Ok(());
    }

    let produced = content.text.len().saturating_add(content.markdown.len());
    *acc.output_bytes_used = acc.output_bytes_used.saturating_add(produced);
    if *acc.output_bytes_used > MAX_EBOOK_OUTPUT_BYTES {
        return Err(limit_exceeded_error(format!(
            "EPUB extracted output ({} bytes) exceeded limit ({MAX_EBOOK_OUTPUT_BYTES} bytes)",
            *acc.output_bytes_used
        )));
    }

    *acc.has_any_text = true;
    acc.combined_text_parts.push(content.text.clone());
    acc.combined_markdown_parts.push(content.markdown.clone());
    acc.chapters.push(ParsedEbookChapter {
        index: chapter_num,
        idref: Some(idref),
        href: Some(href),
        title: content.title,
        linear,
        status: DocumentPageStatus::Text,
        headings: content.headings,
        text: Some(content.text),
        markdown: Some(content.markdown),
        omission_reason: None,
        omission_detail: None,
    });
    Ok(())
}

fn record_unreadable_chapter(
    chapters: &mut Vec<ParsedEbookChapter>,
    omissions: &mut Vec<DocumentOmission>,
    chapter_num: u32,
    idref: String,
    href: Option<String>,
    linear: bool,
    detail: String,
) {
    omissions.push(DocumentOmission {
        page: Some(chapter_num),
        reason: DocumentOmissionReason::UnreadablePage,
        detail: Some(detail.clone()),
    });
    chapters.push(ParsedEbookChapter {
        index: chapter_num,
        idref: Some(idref),
        href,
        title: None,
        linear,
        status: DocumentPageStatus::Unreadable,
        headings: Vec::new(),
        text: None,
        markdown: None,
        omission_reason: Some(DocumentOmissionReason::UnreadablePage),
        omission_detail: Some(detail),
    });
}

fn is_readable_spine_media_type(media_type: &str) -> bool {
    matches!(
        media_type,
        "" | "application/xhtml+xml"
            | "text/html"
            | "application/xml"
            | "text/xml"
            | "image/svg+xml"
            | "text/plain"
            | "application/x-dtbook+xml"
    )
}

fn map_zip_open_error(err: &ZipError) -> ConvertError {
    unreadable_document_error(format!("EPUB ZIP archive could not be opened: {err}"))
}

fn map_zip_member_error(err: ZipError) -> ConvertError {
    match err {
        ZipError::UnsupportedArchive(msg) => unreadable_document_error(format!(
            "EPUB archive member uses unsupported or encrypted compression ({msg})"
        )),
        other => {
            unreadable_document_error(format!("EPUB archive member could not be read: {other}"))
        }
    }
}
