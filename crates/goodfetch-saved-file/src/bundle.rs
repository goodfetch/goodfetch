//! `GFSE` (Goodfetch Static Export) framed folder bundle encoder and streaming
//! decoder shared by the engine and Collie's client crate (ADR 0116; spec #4758).
//!
//! Its calls block: callers run them under their owner's blocking policy.

use std::io::{self, Read, Write};
use std::path::Path;

use crate::failure::{os_code, reason_of};
use crate::folder::{FolderError, PartialFolder, StagedFile};

/// Magic prefix of a `GFSE` (Goodfetch Static Export) framed folder bundle:
/// 4-byte tag + 2-byte big-endian format version (`0x00, 0x01`).
pub const FOLDER_BUNDLE_MAGIC: &[u8; 6] = b"GFSE\x00\x01";

/// Maximum byte length of a single relative path entry in a `GFSE` bundle.
pub const FOLDER_BUNDLE_MAX_PATH_BYTES: usize = 4096;

/// Writes the `GFSE` bundle header (`b"GFSE\x00\x01"`).
pub fn write_bundle_header(writer: &mut impl Write) -> io::Result<()> {
    writer.write_all(FOLDER_BUNDLE_MAGIC)
}

/// Writes one entry (`[u32_be path_len][utf8 rel_path][u64_be body_len][body]`)
/// into a `GFSE` bundle.
pub fn write_bundle_entry(writer: &mut impl Write, rel_path: &str, body: &[u8]) -> io::Result<()> {
    let path_bytes = rel_path.as_bytes();
    let path_len = u32::try_from(path_bytes.len()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "bundle entry path exceeds u32 length",
        )
    })?;
    let body_len = u64::try_from(body.len()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "bundle entry body exceeds u64 length",
        )
    })?;
    writer.write_all(&path_len.to_be_bytes())?;
    writer.write_all(path_bytes)?;
    writer.write_all(&body_len.to_be_bytes())?;
    writer.write_all(body)
}

/// Writes the `GFSE` bundle end sentinel (`[u32_be 0]`).
pub fn write_bundle_trailer(writer: &mut impl Write) -> io::Result<()> {
    writer.write_all(&0_u32.to_be_bytes())
}

/// Streaming decoder for a `GFSE` framed folder bundle that writes entries
/// directly into a [`PartialFolder`] with O(chunk) memory.
#[derive(Debug)]
pub struct FolderBundleDecoder {
    state: DecodeState,
}

#[derive(Debug)]
enum DecodeState {
    Magic {
        buf: [u8; FOLDER_BUNDLE_MAGIC.len()],
        filled: usize,
    },
    PathLen {
        buf: [u8; 4],
        filled: usize,
    },
    Path {
        buf: Vec<u8>,
        remaining: usize,
    },
    BodyLen {
        rel_path: String,
        buf: [u8; 8],
        filled: usize,
    },
    Body {
        file: StagedFile,
        remaining: u64,
    },
    Finished,
}

impl Default for FolderBundleDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl FolderBundleDecoder {
    /// Starts decoding a `GFSE` bundle from byte 0.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: DecodeState::Magic {
                buf: [0; FOLDER_BUNDLE_MAGIC.len()],
                filled: 0,
            },
        }
    }

    /// Consumes `chunk` bytes of the framed bundle, writing staged files into
    /// `folder`.
    pub fn push(
        &mut self,
        mut chunk: &[u8],
        folder: &mut PartialFolder,
    ) -> Result<(), FolderError> {
        while !chunk.is_empty() {
            chunk = self.step(chunk, folder)?;
        }
        Ok(())
    }

    /// Advances the decoder by one state transition, returning unconsumed bytes.
    fn step<'a>(
        &mut self,
        chunk: &'a [u8],
        folder: &mut PartialFolder,
    ) -> Result<&'a [u8], FolderError> {
        let state = std::mem::replace(&mut self.state, DecodeState::Finished);
        match state {
            DecodeState::Magic { mut buf, filled } => {
                let (filled, rest) = fill_fixed(&mut buf, filled, chunk);
                if filled == buf.len() {
                    if &buf != FOLDER_BUNDLE_MAGIC {
                        return Err(FolderError::InvalidBundle {
                            message: "static export bundle has invalid magic header".to_owned(),
                        });
                    }
                    self.state = DecodeState::PathLen {
                        buf: [0; 4],
                        filled: 0,
                    };
                } else {
                    self.state = DecodeState::Magic { buf, filled };
                }
                Ok(rest)
            }
            DecodeState::PathLen { mut buf, filled } => self.step_path_len(&mut buf, filled, chunk),
            DecodeState::Path {
                mut buf,
                mut remaining,
            } => {
                let take = remaining.min(chunk.len());
                buf.extend_from_slice(&chunk[..take]);
                remaining -= take;
                if remaining == 0 {
                    let rel_path =
                        String::from_utf8(buf).map_err(|_| FolderError::InvalidBundle {
                            message: "static export bundle entry path is not valid UTF-8"
                                .to_owned(),
                        })?;
                    self.state = DecodeState::BodyLen {
                        rel_path,
                        buf: [0; 8],
                        filled: 0,
                    };
                } else {
                    self.state = DecodeState::Path { buf, remaining };
                }
                Ok(&chunk[take..])
            }
            DecodeState::BodyLen {
                rel_path,
                mut buf,
                filled,
            } => self.step_body_len(rel_path, &mut buf, filled, chunk, folder),
            DecodeState::Body {
                mut file,
                mut remaining,
            } => {
                let take = usize::try_from(remaining)
                    .unwrap_or(usize::MAX)
                    .min(chunk.len());
                file.write_all(&chunk[..take])?;
                remaining -= u64::try_from(take).unwrap_or(u64::MAX);
                if remaining == 0 {
                    file.finish()?;
                    self.state = DecodeState::PathLen {
                        buf: [0; 4],
                        filled: 0,
                    };
                } else {
                    self.state = DecodeState::Body { file, remaining };
                }
                Ok(&chunk[take..])
            }
            DecodeState::Finished => Err(FolderError::InvalidBundle {
                message: "static export bundle has unexpected trailing bytes".to_owned(),
            }),
        }
    }

    fn step_path_len<'a>(
        &mut self,
        buf: &mut [u8; 4],
        filled: usize,
        chunk: &'a [u8],
    ) -> Result<&'a [u8], FolderError> {
        let (filled, rest) = fill_fixed(buf, filled, chunk);
        if filled == buf.len() {
            let path_len = usize::try_from(u32::from_be_bytes(*buf)).unwrap_or(usize::MAX);
            if path_len == 0 {
                self.state = DecodeState::Finished;
            } else if path_len > FOLDER_BUNDLE_MAX_PATH_BYTES {
                return Err(FolderError::InvalidBundle {
                    message: format!(
                        "static export bundle entry path length {path_len} exceeds limit"
                    ),
                });
            } else {
                self.state = DecodeState::Path {
                    buf: Vec::with_capacity(path_len),
                    remaining: path_len,
                };
            }
        } else {
            self.state = DecodeState::PathLen { buf: *buf, filled };
        }
        Ok(rest)
    }

    fn step_body_len<'a>(
        &mut self,
        rel_path: String,
        buf: &mut [u8; 8],
        filled: usize,
        chunk: &'a [u8],
        folder: &mut PartialFolder,
    ) -> Result<&'a [u8], FolderError> {
        let (filled, rest) = fill_fixed(buf, filled, chunk);
        if filled == buf.len() {
            let body_len = u64::from_be_bytes(*buf);
            let file = folder.open_staged_file(Path::new(&rel_path))?;
            if body_len == 0 {
                file.finish()?;
                self.state = DecodeState::PathLen {
                    buf: [0; 4],
                    filled: 0,
                };
            } else {
                self.state = DecodeState::Body {
                    file,
                    remaining: body_len,
                };
            }
        } else {
            self.state = DecodeState::BodyLen {
                rel_path,
                buf: *buf,
                filled,
            };
        }
        Ok(rest)
    }

    /// Confirms the bundle reached its `0`-length end sentinel.
    pub fn finish(self) -> Result<(), FolderError> {
        if matches!(self.state, DecodeState::Finished) {
            Ok(())
        } else {
            Err(FolderError::InvalidBundle {
                message: "static export bundle ended before its terminator".to_owned(),
            })
        }
    }
}

/// Fills `buf[filled..]` from `chunk`, returning the updated filled count and
/// the unconsumed remainder of `chunk`.
fn fill_fixed<'a>(buf: &mut [u8], filled: usize, chunk: &'a [u8]) -> (usize, &'a [u8]) {
    let take = (buf.len() - filled).min(chunk.len());
    buf[filled..filled + take].copy_from_slice(&chunk[..take]);
    (filled + take, &chunk[take..])
}

/// Unpacks a `GFSE` framed bundle from `reader` into a [`PartialFolder`] for
/// `target` and switches it atomically, cancelling cleanly before the switch
/// if `cancelled()` becomes true.
pub fn unpack_bundle_to_folder(
    reader: &mut impl Read,
    target: &Path,
    cancelled: &dyn Fn() -> bool,
) -> Result<(), FolderError> {
    if cancelled() {
        return Err(FolderError::Cancelled);
    }
    let mut folder = PartialFolder::create(target)?;
    let mut decoder = FolderBundleDecoder::new();
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        if cancelled() {
            return Err(FolderError::Cancelled);
        }
        let read = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(FolderError::Storage {
                    reason: reason_of(error.kind()),
                    os_code: error.raw_os_error().and_then(os_code),
                    message: format!("could not read the kept bundle: {error}"),
                    source: Some(error),
                });
            }
        };
        decoder.push(&buffer[..read], &mut folder)?;
    }
    if cancelled() {
        return Err(FolderError::Cancelled);
    }
    decoder.finish()?;
    folder.switch()
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "unit tests inspect temporary filesystem fixtures synchronously"
)]
mod tests {
    use super::*;

    #[test]
    fn bundle_round_trip_at_one_byte_chunks_and_refuses_truncation() {
        let mut encoded = Vec::new();
        write_bundle_header(&mut encoded).unwrap();
        write_bundle_entry(&mut encoded, "index.html", b"<h1>hi</h1>").unwrap();
        write_bundle_entry(&mut encoded, "assets/empty.bin", b"").unwrap();
        write_bundle_entry(&mut encoded, "assets/style.css", b"body{color:red}").unwrap();
        write_bundle_trailer(&mut encoded).unwrap();

        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("unpacked");
        let mut folder = PartialFolder::create(&target).unwrap();
        let mut decoder = FolderBundleDecoder::new();
        for byte in &encoded {
            decoder
                .push(std::slice::from_ref(byte), &mut folder)
                .unwrap();
        }
        decoder.finish().unwrap();
        folder.switch().unwrap();

        assert_eq!(
            std::fs::read(target.join("index.html")).unwrap(),
            b"<h1>hi</h1>"
        );
        assert_eq!(std::fs::read(target.join("assets/empty.bin")).unwrap(), b"");
        assert_eq!(
            std::fs::read(target.join("assets/style.css")).unwrap(),
            b"body{color:red}"
        );

        // Truncated bundle fails before switch and leaves prior output untouched.
        let prior = target.join("only-in-the-previous-export.txt");
        std::fs::write(&prior, b"preserve").unwrap();
        let mut truncated = &encoded[..encoded.len() - 2];
        let err = unpack_bundle_to_folder(&mut truncated, &target, &|| false)
            .expect_err("truncated bundle must fail");
        assert!(matches!(err, FolderError::InvalidBundle { .. }));
        assert_eq!(std::fs::read(prior).unwrap(), b"preserve");
        assert_eq!(
            std::fs::read(target.join("index.html")).unwrap(),
            b"<h1>hi</h1>"
        );
    }

    fn begin_path(length: u32) -> Result<(), FolderError> {
        let root = tempfile::tempdir().unwrap();
        let mut folder = PartialFolder::create(&root.path().join("unpacked café")).unwrap();
        let mut decoder = FolderBundleDecoder::new();
        decoder.push(FOLDER_BUNDLE_MAGIC, &mut folder).unwrap();
        decoder.push(&length.to_be_bytes(), &mut folder)
    }

    #[test]
    fn bundle_accepts_the_maximum_path_length() {
        begin_path(4096).expect("the maximum path length is accepted");
    }

    #[test]
    fn bundle_rejects_an_overlong_path_before_reading_it() {
        assert!(matches!(
            begin_path(4097),
            Err(FolderError::InvalidBundle { .. })
        ));
    }

    #[test]
    fn bundle_rejects_backslash_entry_paths_on_all_platforms() {
        let mut encoded = Vec::new();
        write_bundle_header(&mut encoded).unwrap();
        write_bundle_entry(&mut encoded, r"assets\style.css", b"body{}").unwrap();
        write_bundle_trailer(&mut encoded).unwrap();

        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("unpacked");
        let mut bytes = encoded.as_slice();
        let err = unpack_bundle_to_folder(&mut bytes, &target, &|| false)
            .expect_err("backslash in GFSE relative path must fail");
        assert!(matches!(
            err,
            FolderError::Path {
                reason: "invalid_filename",
                ..
            }
        ));
        assert!(!target.exists());
    }
}
