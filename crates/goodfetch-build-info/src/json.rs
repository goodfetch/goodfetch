//! Deterministic single-line JSON serialization for compile-time `BuildInfo`.

use std::fmt::Write as _;

/// Compile-time build metadata written to `OUT_DIR/build_info.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawBuildInfo {
    /// Global allocator linked into the executable (for example `"mimalloc"`).
    pub allocator: String,
    /// Cargo build profile (`PROFILE`, such as `"debug"` or `"release"`).
    pub profile: String,
    /// Lowercase SHA-256 hex digest of the active PGO profile file, if any.
    pub pgo_corpus_sha256: Option<String>,
    /// Whether linker symbol ordering was enabled for this build.
    pub symbol_ordering: bool,
    /// Cargo compilation target triple (`TARGET`).
    pub target_triple: String,
    /// Git commit SHA of the checkout, or `"unknown"` outside a workspace repo.
    pub commit_sha: String,
    /// Whether the checkout had uncommitted changes (or could not be queried).
    pub tree_dirty: bool,
}

/// Formats `info` as the exact single-line JSON object expected by
/// `--build-info-json`.
pub fn format_build_info_json(info: &RawBuildInfo) -> String {
    let mut buf = String::with_capacity(256);
    buf.push_str("{\"allocator\":");
    write_escaped_json_str(&mut buf, &info.allocator);
    buf.push_str(",\"profile\":");
    write_escaped_json_str(&mut buf, &info.profile);
    buf.push_str(",\"pgo_corpus_sha256\":");
    if let Some(digest) = info.pgo_corpus_sha256.as_deref() {
        write_escaped_json_str(&mut buf, digest);
    } else {
        buf.push_str("null");
    }
    buf.push_str(",\"symbol_ordering\":");
    buf.push_str(if info.symbol_ordering {
        "true"
    } else {
        "false"
    });
    buf.push_str(",\"target_triple\":");
    write_escaped_json_str(&mut buf, &info.target_triple);
    buf.push_str(",\"commit_sha\":");
    write_escaped_json_str(&mut buf, &info.commit_sha);
    buf.push_str(",\"tree_dirty\":");
    buf.push_str(if info.tree_dirty { "true" } else { "false" });
    buf.push('}');
    buf
}

fn write_escaped_json_str(buf: &mut String, text: &str) {
    buf.push('"');
    for ch in text.chars() {
        match ch {
            '"' => buf.push_str("\\\""),
            '\\' => buf.push_str("\\\\"),
            '\u{0008}' => buf.push_str("\\b"),
            '\u{000c}' => buf.push_str("\\f"),
            '\n' => buf.push_str("\\n"),
            '\r' => buf.push_str("\\r"),
            '\t' => buf.push_str("\\t"),
            ctrl if ctrl < '\u{0020}' => {
                let _ = write!(buf, "\\u{:04x}", u32::from(ctrl));
            }
            plain => buf.push(plain),
        }
    }
    buf.push('"');
}
