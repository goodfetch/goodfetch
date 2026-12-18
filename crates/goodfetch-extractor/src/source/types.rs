//! Declared supported source, plain-text, and Markdown media types,
//! extension resolution, and binary-payload rejection guards (spec #4755, #4859).

use encoding_rs::Encoding;

use crate::bounded_io::unreadable_document_error;
use crate::convert_error::ConvertError;

/// Semantic category of a supported source or text document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SourceKind {
    /// Markdown document (`text/markdown`, `text/x-markdown`).
    Markdown,
    /// Unformatted plain text (`text/plain`).
    PlainText,
    /// Source code or structured text config rendered as fenced code in Markdown.
    Code,
}

/// Declared media-type specification for one supported source or Markdown format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SourceTypeSpec {
    /// Canonical lowercase MIME type essence.
    pub content_type: &'static str,
    /// Additional accepted MIME type aliases.
    pub aliases: &'static [&'static str],
    /// Filename extensions associated with this type (lowercase, leading dot).
    pub extensions: &'static [&'static str],
    /// Rendering category.
    pub kind: SourceKind,
    /// Markdown fenced-code info string (`""` for plain text / Markdown).
    pub fence_language: &'static str,
}

/// Complete declared table of supported Markdown, plain-text, and source-code
/// types (`#4859`).
pub(crate) const SUPPORTED_SOURCE_TYPES: &[SourceTypeSpec] = &[
    SourceTypeSpec {
        content_type: "text/markdown",
        aliases: &["text/x-markdown"],
        extensions: &[".md", ".markdown", ".mdown", ".mkd", ".mkdn", ".mdx"],
        kind: SourceKind::Markdown,
        fence_language: "",
    },
    SourceTypeSpec {
        content_type: "text/plain",
        aliases: &[],
        extensions: &[".txt", ".text", ".log", ".gitignore", ".editorconfig"],
        kind: SourceKind::PlainText,
        fence_language: "",
    },
    SourceTypeSpec {
        content_type: "text/x-rust",
        aliases: &["text/rust"],
        extensions: &[".rs"],
        kind: SourceKind::Code,
        fence_language: "rust",
    },
    SourceTypeSpec {
        content_type: "text/typescript",
        aliases: &["application/typescript", "text/x-typescript"],
        extensions: &[".ts", ".tsx", ".mts", ".cts"],
        kind: SourceKind::Code,
        fence_language: "typescript",
    },
    SourceTypeSpec {
        content_type: "text/javascript",
        aliases: &[
            "application/javascript",
            "application/x-javascript",
            "text/x-javascript",
        ],
        extensions: &[".js", ".jsx", ".mjs", ".cjs"],
        kind: SourceKind::Code,
        fence_language: "javascript",
    },
    SourceTypeSpec {
        content_type: "text/x-python",
        aliases: &["application/x-python-code", "text/python"],
        extensions: &[".py", ".pyi"],
        kind: SourceKind::Code,
        fence_language: "python",
    },
    SourceTypeSpec {
        content_type: "text/x-go",
        aliases: &["text/go"],
        extensions: &[".go"],
        kind: SourceKind::Code,
        fence_language: "go",
    },
    SourceTypeSpec {
        content_type: "application/json",
        aliases: &["text/json"],
        extensions: &[".json", ".jsonc"],
        kind: SourceKind::Code,
        fence_language: "json",
    },
    SourceTypeSpec {
        content_type: "application/toml",
        aliases: &["text/toml", "text/x-toml"],
        extensions: &[".toml"],
        kind: SourceKind::Code,
        fence_language: "toml",
    },
    SourceTypeSpec {
        content_type: "application/yaml",
        aliases: &["text/yaml", "text/x-yaml", "application/x-yaml"],
        extensions: &[".yaml", ".yml"],
        kind: SourceKind::Code,
        fence_language: "yaml",
    },
    SourceTypeSpec {
        content_type: "application/sql",
        aliases: &["text/sql", "text/x-sql"],
        extensions: &[".sql"],
        kind: SourceKind::Code,
        fence_language: "sql",
    },
    SourceTypeSpec {
        content_type: "text/css",
        aliases: &[],
        extensions: &[".css", ".scss", ".sass", ".less"],
        kind: SourceKind::Code,
        fence_language: "css",
    },
    SourceTypeSpec {
        content_type: "application/x-sh",
        aliases: &["text/x-shellscript", "text/x-sh"],
        extensions: &[".sh", ".bash", ".zsh", ".fish"],
        kind: SourceKind::Code,
        fence_language: "sh",
    },
    SourceTypeSpec {
        content_type: "text/x-c",
        aliases: &["text/x-csrc", "text/x-chdr"],
        extensions: &[".c", ".h"],
        kind: SourceKind::Code,
        fence_language: "c",
    },
    SourceTypeSpec {
        content_type: "text/x-c++",
        aliases: &["text/x-c++src", "text/x-c++hdr"],
        extensions: &[".cpp", ".cc", ".cxx", ".hpp", ".hh", ".hxx"],
        kind: SourceKind::Code,
        fence_language: "cpp",
    },
    SourceTypeSpec {
        content_type: "text/x-java",
        aliases: &["text/x-java-source"],
        extensions: &[".java"],
        kind: SourceKind::Code,
        fence_language: "java",
    },
    SourceTypeSpec {
        content_type: "text/x-ini",
        aliases: &["text/x-properties"],
        extensions: &[".ini", ".cfg", ".conf", ".properties"],
        kind: SourceKind::Code,
        fence_language: "ini",
    },
    SourceTypeSpec {
        content_type: "text/x-diff",
        aliases: &["text/x-patch"],
        extensions: &[".diff", ".patch"],
        kind: SourceKind::Code,
        fence_language: "diff",
    },
];

/// Binary magic signatures refused even if accompanied by a text MIME type.
const BINARY_MAGIC_PREFIXES: &[&[u8]] = &[
    b"\x7FELF",                          // ELF executable
    b"\x89PNG\r\n\x1A\n",                // PNG image
    b"\xFF\xD8\xFF",                     // JPEG image
    b"GIF87a",                           // GIF87a
    b"GIF89a",                           // GIF89a
    b"%PDF-",                            // PDF document
    b"PK\x03\x04",                       // ZIP / OOXML / EPUB / JAR
    b"\x1F\x8B\x08",                     // GZIP stream
    b"\x28\xB5\x2F\xFD",                 // Zstandard frame
    b"\x00asm",                          // WebAssembly binary
    b"\xFE\xED\xFA\xCE",                 // Mach-O 32-bit
    b"\xFE\xED\xFA\xCF",                 // Mach-O 64-bit
    b"\xCF\xFA\xED\xFE",                 // Mach-O 64-bit LE
    b"\xCA\xFE\xBA\xBE",                 // Java class / Mach-O fat
    b"SQLite format 3\x00",              // SQLite database
    b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1", // OLE2 / CFB
];

/// Returns the matching [`SourceTypeSpec`] for a MIME type essence (case-insensitive).
pub(crate) fn source_type_for_content_type(essence: &str) -> Option<&'static SourceTypeSpec> {
    let trimmed = essence.trim();
    SUPPORTED_SOURCE_TYPES.iter().find(|spec| {
        spec.content_type.eq_ignore_ascii_case(trimmed)
            || spec
                .aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(trimmed))
    })
}

/// Returns the matching [`SourceTypeSpec`] for a filename extension (case-insensitive).
pub(crate) fn source_type_for_extension(filename: &str) -> Option<&'static SourceTypeSpec> {
    let name_bytes = filename.as_bytes();
    SUPPORTED_SOURCE_TYPES.iter().find(|spec| {
        spec.extensions.iter().any(|ext| {
            let ext_bytes = ext.as_bytes();
            name_bytes.len() >= ext_bytes.len()
                && name_bytes[name_bytes.len() - ext_bytes.len()..].eq_ignore_ascii_case(ext_bytes)
        })
    })
}

/// Returns `true` when `essence` is a declared supported source or Markdown type.
pub(crate) fn is_supported_source_content_type(essence: &str) -> bool {
    source_type_for_content_type(essence).is_some()
}

/// Refines a filename-hinted source or Markdown MIME type within the first
/// 1,024 leading bytes, returning `None` for binary payloads.
pub(crate) fn sniff_source_content_type(
    bytes: &[u8],
    filename: Option<&str>,
) -> Option<&'static str> {
    let head = &bytes[..bytes.len().min(1024)];
    if is_binary_magic(head) || (!has_utf16_bom(head) && has_binary_control_bytes(head)) {
        return None;
    }
    if let Some(name) = filename
        && let Some(spec) = source_type_for_extension(name)
    {
        return Some(spec.content_type);
    }
    None
}

pub(super) fn refined_fence_language(
    spec: &'static SourceTypeSpec,
    filename: Option<&str>,
) -> &'static str {
    if let Some(ext) = filename
        .and_then(|name| std::path::Path::new(name).extension())
        .and_then(std::ffi::OsStr::to_str)
    {
        if ext.eq_ignore_ascii_case("tsx") {
            return "tsx";
        }
        if ext.eq_ignore_ascii_case("jsx") {
            return "jsx";
        }
        if ext.eq_ignore_ascii_case("scss") {
            return "scss";
        }
        if ext.eq_ignore_ascii_case("bash") {
            return "bash";
        }
    }
    spec.fence_language
}

pub(super) fn reject_binary_payload_bytes(
    bytes: &[u8],
    forced: Option<&'static Encoding>,
    declared_charset: Option<&str>,
) -> Result<(), ConvertError> {
    if is_binary_magic(bytes) {
        return Err(unreadable_document_error(
            "source input starts with a binary file signature and cannot be converted as text"
                .to_owned(),
        ));
    }
    let is_utf16 = has_utf16_bom(bytes)
        || forced.is_some_and(is_utf16_encoding)
        || declared_charset.is_some_and(|cs| {
            Encoding::for_label(cs.trim().as_bytes()).is_some_and(is_utf16_encoding)
        });
    if !is_utf16 && has_binary_control_bytes(bytes) {
        return Err(unreadable_document_error(
            "source input contains binary NUL or control bytes and cannot be converted as text"
                .to_owned(),
        ));
    }
    Ok(())
}

pub(super) fn contains_binary_control_chars(text: &str) -> bool {
    has_binary_control_bytes(text.as_bytes())
}

fn is_binary_magic(bytes: &[u8]) -> bool {
    BINARY_MAGIC_PREFIXES
        .iter()
        .any(|prefix| bytes.starts_with(prefix))
}

fn has_utf16_bom(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF])
}

fn is_utf16_encoding(enc: &'static Encoding) -> bool {
    enc == encoding_rs::UTF_16LE || enc == encoding_rs::UTF_16BE
}

fn has_binary_control_bytes(bytes: &[u8]) -> bool {
    bytes.iter().any(|&b| {
        b == 0x00 || (b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r' | b'\x0B' | b'\x0C' | b'\x1B'))
    })
}
