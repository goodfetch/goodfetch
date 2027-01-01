//! Secret canary input shared by test support and the reset gate (ADR 0067).
//! The callers keep their own file traversal and hit reporting rules.

use std::fmt::Write as _;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// The encodings a value is searched in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Encoding {
    /// The value's own bytes.
    Raw,
    /// Inside a JSON string: `"`, `\` and control characters escaped.
    JsonEscaped,
    /// Percent-encoded, in uppercase hex: every byte but `A-Z a-z 0-9 - . _
    /// ~`; as a browser encodes a form, keeping `*` and writing a space `+`;
    /// or as JavaScript's `encodeURIComponent` does, keeping `! ~ * ' ( )`
    /// too.
    UrlEncoded,
    /// Base64, standard or URL-safe, at any alignment inside a longer
    /// encoded run (such as a password in a Basic `Authorization` header).
    Base64,
    /// Hex, lowercase or uppercase.
    Hex,
}

/// Keep the first encoding of each distinct byte sequence so the same
/// occurrence is never reported twice for equivalent representations.
pub(super) fn forms(text: &str) -> Vec<(Encoding, Vec<u8>)> {
    let value = text.as_bytes();
    let mut forms: Vec<(Encoding, Vec<u8>)> = Vec::new();
    let mut add = |encoding: Encoding, form: Vec<u8>| {
        if !form.is_empty() && forms.iter().all(|(_, earlier)| *earlier != form) {
            forms.push((encoding, form));
        }
    };
    add(Encoding::Raw, value.to_vec());
    add(Encoding::JsonEscaped, json_escaped(text).into_bytes());
    add(
        Encoding::UrlEncoded,
        url_encoded(value, UNRESERVED).into_bytes(),
    );
    add(
        Encoding::UrlEncoded,
        url_encoded(value, FORM_KEPT)
            .replace("%20", "+")
            .into_bytes(),
    );
    add(
        Encoding::UrlEncoded,
        url_encoded(value, URI_COMPONENT_KEPT).into_bytes(),
    );
    for alphabet in [
        &data_encoding::BASE64_NOPAD,
        &data_encoding::BASE64URL_NOPAD,
    ] {
        for alignment in 0..3 {
            add(Encoding::Base64, base64_at(alphabet, value, alignment));
        }
    }
    add(
        Encoding::Hex,
        data_encoding::HEXLOWER.encode(value).into_bytes(),
    );
    add(
        Encoding::Hex,
        data_encoding::HEXUPPER.encode(value).into_bytes(),
    );
    forms
}

/// `value` as it stands inside a JSON string.
fn json_escaped(value: &str) -> String {
    let quoted = serde_json::to_string(value).expect("invariant: a string serializes to JSON");
    quoted[1..quoted.len() - 1].to_owned()
}

/// The marks RFC 3986 leaves unreserved.
const UNRESERVED: &[u8] = b"-._~";

/// The marks a browser keeps as it encodes a form
/// (`application/x-www-form-urlencoded`), which writes a space `+`.
const FORM_KEPT: &[u8] = b"*-._";

/// The marks JavaScript's `encodeURIComponent` keeps.
const URI_COMPONENT_KEPT: &[u8] = b"-_.!~*'()";

/// `value` percent-encoded, every byte but the ASCII letters, digits and
/// `kept`.
fn url_encoded(value: &[u8], kept: &[u8]) -> String {
    let mut encoded = String::new();
    for byte in value {
        if byte.is_ascii_alphanumeric() || kept.contains(byte) {
            encoded.push(char::from(*byte));
        } else {
            write!(encoded, "%{byte:02X}").expect("invariant: writing to a String succeeds");
        }
    }
    encoded
}

/// The base64 characters that encode `value` alone when it starts
/// `alignment` bytes into a group of three: the characters shared with the
/// bytes before or after it are cut.
fn base64_at(alphabet: &data_encoding::Encoding, value: &[u8], alignment: usize) -> Vec<u8> {
    let mut padded = vec![0; alignment];
    padded.extend_from_slice(value);
    let encoded = alphabet.encode(&padded).into_bytes();
    let start = [0, 2, 3][alignment];
    let end = padded.len() / 3 * 4 + padded.len() % 3;
    if start >= end {
        return Vec::new();
    }
    encoded[start..end].to_vec()
}

/// The engine can remove a file such as a SQLite WAL after it was listed.
#[cfg(not(windows))]
pub(super) fn read_file(file: &Path) -> io::Result<Option<Vec<u8>>> {
    match std::fs::read(file) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Reads `file` for canary scanning on Windows: opens with
/// `FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE` so live engine
/// handles never block opening, and falls back to reading all unlocked byte
/// ranges when a live `daemon.lock`, `run.lock` or SQLite `-shm`/`-wal` holds a mandatory
/// `LockFileEx` byte-range lock (`ERROR_LOCK_VIOLATION` / `os error 33`).
#[cfg(windows)]
pub(super) fn read_file(file: &Path) -> io::Result<Option<Vec<u8>>> {
    use std::io::Read as _;
    use std::os::windows::fs::OpenOptionsExt as _;

    // Win32 FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE
    const SHARE_ALL: u32 = 0x1 | 0x2 | 0x4;

    let mut handle = match std::fs::OpenOptions::new()
        .read(true)
        .share_mode(SHARE_ALL)
        .open(file)
    {
        Ok(handle) => handle,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) if is_windows_lock_or_sharing_error(&error) && is_lock_metadata_file(file) => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    match handle.read_to_end(&mut bytes) {
        Ok(_) => Ok(Some(bytes)),
        Err(error) if is_windows_lock_error(&error) => {
            let len = handle.metadata()?.len();
            read_unlocked_ranges(len, |offset, buf| {
                use std::io::{Seek as _, SeekFrom};
                handle.seek(SeekFrom::Start(offset))?;
                handle.read(buf)
            })
            .map(Some)
        }
        Err(error) => Err(error),
    }
}

/// Win32 `ERROR_SHARING_VIOLATION` (`32`) and `ERROR_LOCK_VIOLATION` (`33`).
#[cfg(any(windows, test))]
pub(super) const ERROR_SHARING_VIOLATION: i32 = 32;
#[cfg(any(windows, test))]
pub(super) const ERROR_LOCK_VIOLATION: i32 = 33;

#[cfg(any(windows, test))]
pub(super) fn is_windows_lock_error(error: &io::Error) -> bool {
    error.raw_os_error() == Some(ERROR_LOCK_VIOLATION)
}

#[cfg(any(windows, test))]
pub(super) fn is_windows_lock_or_sharing_error(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION)
    )
}

#[cfg(any(windows, test))]
pub(super) fn is_lock_metadata_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    name.eq_ignore_ascii_case("lock")
        || path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("lock"))
        || name.to_ascii_lowercase().ends_with("-shm")
}

/// Reads a file of length `len` around mandatory Windows byte-range locks
/// (`ERROR_LOCK_VIOLATION`), such as SQLite's `-shm`/`-wal` locks, and returns
/// the bytes it could read, in order.
///
/// It reads 4096-byte chunks. A chunk that hits a lock is halved down to 64
/// bytes, then skipped 64 bytes at a time; from the fifth skip in a row, each
/// skip doubles (128, 256, ...) up to 4096 bytes. So the scan misses each
/// locked region, up to 63 unlocked bytes before it (the first skipped window
/// starts at most 63 bytes before the lock), and after it at most one byte less
/// than the last skipped window: up to 63 bytes after one of the first four
/// skips, and never more than 4095. The next successful read starts 4096-byte
/// chunks again.
#[cfg(any(windows, test))]
pub(super) fn read_unlocked_ranges(
    len: u64,
    mut read_at: impl FnMut(u64, &mut [u8]) -> io::Result<usize>,
) -> io::Result<Vec<u8>> {
    const MAX_CHUNK: u64 = 4096;
    const MIN_STEP: u64 = 64;

    if len == 0 {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut buf = vec![0_u8; usize::try_from(MAX_CHUNK).expect("invariant: 4096 fits usize")];
    let mut offset = 0_u64;
    let mut step = MAX_CHUNK;
    let mut consecutive_skips = 0_u32;

    while offset < len {
        let to_read = step.min(len - offset);
        let slice_len = usize::try_from(to_read).expect("invariant: to_read <= MAX_CHUNK");
        match read_at(offset, &mut buf[..slice_len]) {
            Ok(0) => break,
            Ok(n) => {
                out.extend_from_slice(&buf[..n]);
                offset += u64::try_from(n).expect("invariant: n <= slice_len");
                step = MAX_CHUNK;
                consecutive_skips = 0;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if is_windows_lock_error(&error) => {
                if step > MIN_STEP && consecutive_skips == 0 {
                    step = (step / 2).max(MIN_STEP);
                } else {
                    offset = offset.saturating_add(to_read);
                    consecutive_skips = consecutive_skips.saturating_add(1);
                    if consecutive_skips >= 4 {
                        step = (step.saturating_mul(2)).min(MAX_CHUNK);
                    }
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(out)
}
