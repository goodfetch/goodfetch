//! Parsing of Cargo rustflags for PGO corpus paths and linker symbol ordering.

/// Prefix forms that carry an inline PGO profile path in a single rustflag token.
const INLINE_PGO_PREFIXES: [&str; 4] = [
    "-Cprofile-use=",
    "-Cprofile_use=",
    "--codegen=profile-use=",
    "--codegen=profile_use=",
];

/// Suffix forms that carry a PGO profile path after a separate `-C` / `--codegen` token.
const SPLIT_PGO_PREFIXES: [&str; 2] = ["profile-use=", "profile_use="];

/// Resolves the effective rustflag token list from `CARGO_ENCODED_RUSTFLAGS`
/// (`0x1f`-delimited) or, when unset/empty, whitespace-split `RUSTFLAGS`.
pub fn effective_rustflags(encoded: Option<&str>, fallback: Option<&str>) -> Vec<String> {
    if let Some(raw_encoded) = encoded.filter(|raw| !raw.is_empty()) {
        return raw_encoded.split('\x1f').map(str::to_owned).collect();
    }
    match fallback {
        Some(raw) => raw.split_ascii_whitespace().map(str::to_owned).collect(),
        None => Vec::new(),
    }
}

/// Extracts the last non-empty PGO profile path from `rustflags`, handling both
/// `-Cprofile-use=<path>` and `ci/musl/cargo`'s `-Cprofile_use=<path>` forms as
/// well as `--codegen=...` and two-token `-C profile-use=<path>` spellings.
pub fn detect_pgo_profile_path(rustflags: &[String]) -> Option<String> {
    let mut selected: Option<String> = None;
    for (idx, token) in rustflags.iter().enumerate() {
        let extracted = INLINE_PGO_PREFIXES
            .iter()
            .find_map(|prefix| token.strip_prefix(prefix))
            .or_else(|| {
                if token == "-C" || token == "--codegen" {
                    let arg = rustflags.get(idx + 1)?.as_str();
                    SPLIT_PGO_PREFIXES
                        .iter()
                        .find_map(|prefix| arg.strip_prefix(prefix))
                } else {
                    None
                }
            });
        if let Some(path) = extracted.filter(|p| !p.is_empty()) {
            selected = Some(path.to_owned());
        }
    }
    selected
}

/// Reports whether linker symbol ordering is active via either
/// `GOODFETCH_MUSL_ORDER_FILE` or a `--symbol-ordering-file` linker argument.
pub fn detect_symbol_ordering(rustflags: &[String], has_musl_order_file: bool) -> bool {
    has_musl_order_file
        || rustflags
            .iter()
            .any(|token| token.contains("--symbol-ordering-file"))
}
