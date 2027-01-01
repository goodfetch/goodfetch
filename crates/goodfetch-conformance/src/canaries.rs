//! Where a folder still holds a Secret canary (ADR 0067). The reset gate
//! reports one hit per file and encoding, with the same search forms as
//! test support.
#![expect(
    clippy::disallowed_methods,
    reason = "the harness is synchronous and runs no async worker"
)]

// The harness cannot depend on the test-support crate (ADR 0062).
#[path = "../../goodfetch-test-support/src/canaries/scan.rs"]
#[expect(
    unreachable_pub,
    reason = "test support exports Encoding, while the reset gate uses it internally"
)]
mod scan;

use std::io;
use std::path::{Path, PathBuf};

use goodfetch_protocol::wire_name;
use regex::bytes::Regex;

/// A canary's name and the forms it is searched in, each with its
/// encoding's name, as a literal search that runs at `memchr`'s speed
/// through a Browser cache's or a Daemon's copied executable's megabytes.
type Forms<'a> = (&'a str, Vec<(&'static str, Regex)>);

/// One place a file holds a canary.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Held {
    /// The canary's name, as the caller gave it.
    pub(crate) canary: String,
    /// The file.
    pub(crate) file: PathBuf,
    /// The encoding it was found in: `raw`, `json_escaped`, `url_encoded`,
    /// `base64` or `hex`.
    pub(crate) encoding: &'static str,
}

/// Every place a file under `root`, or `root` itself, holds one of
/// `canaries`, each a name and a value; a `root` that does not exist holds
/// none.
///
/// # Errors
///
/// When a file or a folder under it cannot be read.
pub(crate) fn held_under(root: &Path, canaries: &[(&str, &str)]) -> io::Result<Vec<Held>> {
    let forms: Vec<Forms<'_>> = canaries
        .iter()
        .map(|(name, value)| {
            let literal = |form: Vec<u8>| {
                let text =
                    String::from_utf8(form).expect("invariant: every form of a text is text");
                Regex::new(&regex::escape(&text)).expect("invariant: an escaped literal compiles")
            };
            let searched = scan::forms(value)
                .into_iter()
                .map(|(encoding, form)| (wire_name::of(&encoding), literal(form)))
                .collect();
            (*name, searched)
        })
        .collect();
    let mut held = Vec::new();
    for file in files(root)? {
        let Some(bytes) = scan::read_file(&file)? else {
            continue;
        };
        for (name, forms) in &forms {
            for (encoding, form) in forms {
                if form.is_match(&bytes) {
                    held.push(Held {
                        canary: (*name).to_owned(),
                        file: file.clone(),
                        encoding,
                    });
                }
            }
        }
    }
    Ok(held)
}

/// Every regular file under `path`, or `path` itself when it is one: a
/// socket, such as a Daemon's, holds no bytes, and a symbolic link is not
/// followed, so nothing outside `path` is read.
fn files(path: &Path) -> io::Result<Vec<PathBuf>> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    if metadata.is_file() {
        return Ok(vec![path.to_owned()]);
    }
    if !metadata.is_dir() {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    for entry in std::fs::read_dir(path)? {
        files.extend(self::files(&entry?.path())?);
    }
    files.sort();
    Ok(files)
}

#[cfg(test)]
mod tests;
