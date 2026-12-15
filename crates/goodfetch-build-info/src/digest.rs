//! Streaming SHA-256 hashing backed by the workspace `sha2` crate.

use std::fmt::Write as _;
use std::io::{self, Read};
use std::path::Path;

use sha2::{Digest as _, Sha256};

/// Streaming read buffer size (64 KiB) for hashing PGO profile files.
const BUFFER_SIZE: usize = 64 * 1024;

/// Computes the lowercase 64-character hexadecimal SHA-256 digest of all bytes
/// read from `reader`.
pub fn sha256_reader(mut reader: impl Read) -> io::Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; BUFFER_SIZE];
    loop {
        let count = reader.read(&mut buf)?;
        if count == 0 {
            break;
        }
        hasher.update(&buf[..count]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

/// Computes the lowercase 64-character hexadecimal SHA-256 digest of the file at
/// `path`.
#[expect(
    clippy::disallowed_methods,
    reason = "build-time helper reads PGO profile inputs synchronously"
)]
pub fn sha256_file(path: &Path) -> io::Result<String> {
    sha256_reader(std::fs::File::open(path)?)
}
