//! Deterministic benchmark scenarios for `goodfetch-saved-file` (ADR 0071):
//! cross-platform save path safety validation and OS I/O error classification.

use std::io::ErrorKind;
use std::path::Path;

use goodfetch_saved_file::{PathShape, blames_path, check_path, os_code, reason_of};

const CASES: [(&str, PathShape); 10] = [
    ("export-2026.jsonl", PathShape::Name),
    ("cafe\u{0301}-report.parquet", PathShape::Name),
    ("CON.txt", PathShape::Name),
    ("traces/run-01/page-0001.png", PathShape::RelativePath),
    ("../escape/secret.txt", PathShape::RelativePath),
    ("dir/trailing-space ", PathShape::RelativePath),
    ("data/out/records.csv", PathShape::SavePath),
    ("\\\\?\\C:\\temp\\verbatim.bin", PathShape::SavePath),
    ("stream.txt:hidden", PathShape::SavePath),
    ("nested/clean/output.json", PathShape::SavePath),
];

const KINDS: [ErrorKind; 8] = [
    ErrorKind::NotFound,
    ErrorKind::PermissionDenied,
    ErrorKind::AlreadyExists,
    ErrorKind::InvalidInput,
    ErrorKind::ReadOnlyFilesystem,
    ErrorKind::StorageFull,
    ErrorKind::IsADirectory,
    ErrorKind::Other,
];

pub(crate) fn check_paths(repeats: usize) -> usize {
    let mut ok_count = 0usize;
    let mut err_count = 0usize;
    for idx in 0..repeats {
        let (raw, shape) = CASES[idx % CASES.len()];
        match check_path(Path::new(raw), shape) {
            Ok(()) => ok_count += 1,
            Err(_) => err_count += 1,
        }
    }
    assert!(
        ok_count > 0 && err_count > 0,
        "corpus must exercise both accepted ({ok_count}) and rejected ({err_count}) paths"
    );
    ok_count * 1_000 + err_count
}

pub(crate) fn classify_failures(repeats: usize) -> usize {
    let mut blamed = 0usize;
    for idx in 0..repeats {
        let kind = KINDS[idx % KINDS.len()];
        let reason = reason_of(kind);
        if blames_path(reason) {
            blamed += 1;
        }
        if let Some(code) = os_code(i32::try_from((idx % 30) + 1).unwrap_or(1)) {
            blamed += usize::from(!code.is_empty());
        }
    }
    assert!(blamed > 0, "failure classification must inspect reasons");
    blamed
}
