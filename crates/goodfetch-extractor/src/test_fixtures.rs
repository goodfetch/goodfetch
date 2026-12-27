//! Shared in-memory archive and format fixture helpers for `goodfetch-extractor`
//! unit tests.

use std::io::{Cursor, Write as _};

use goodfetch_counted_work::CountedWork;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::archive::{ArchiveFormat, parse_archive_with_dispatch};
use crate::bounded_io::ExpansionBudget;
use crate::{ConvertError, classify_convert_content_type};

pub(crate) fn build_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let entries: Vec<_> = entries
        .iter()
        .map(|&(name, data)| (name, data, CompressionMethod::Deflated))
        .collect();
    zip_with_compression(&entries)
}

pub(crate) fn zip_with_compression(entries: &[(&str, &[u8], CompressionMethod)]) -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for &(name, data, method) in entries {
        let options = SimpleFileOptions::default().compression_method(method);
        writer.start_file(name, options).expect("start zip entry");
        writer.write_all(data).expect("write zip entry");
    }
    writer.finish().expect("finish zip").into_inner()
}

pub(crate) fn nested_archive_origins(
    bytes: Option<&[u8]>,
    header: Option<&str>,
    filename: Option<&str>,
    origin: &str,
    budget: &mut ExpansionBudget,
    work: &CountedWork,
) -> Result<Vec<String>, ConvertError> {
    let Some(bytes) = bytes else {
        return Ok(Vec::new());
    };
    let (essence, _) = classify_convert_content_type(header, bytes, filename);
    let Some(format) = ArchiveFormat::from_content_type(&essence) else {
        return Ok(Vec::new());
    };
    parse_archive_with_dispatch(bytes, format, origin, budget, work, |member, _| {
        Ok(member.origin.clone())
    })
    .map(|result| result.dispatched)
}

pub(crate) fn mobipocket_header() -> [u8; 72] {
    let mut bytes = [0; 72];
    bytes[60..68].copy_from_slice(b"BOOKMOBI");
    bytes
}
