//! Collision-safe local namespace for static HTML folder Exports (#4867):
//! canonicalizes captured URLs, resolves redirect chains, preserves `#fragment`
//! suffixes on rewritten links, generates deterministic query-variant paths
//! (`--q-<sha256_8>`), sanitizes unsafe/reserved/overlong/case-colliding
//! segments against `PathShape::RelativePath`, and computes POSIX relative
//! paths between exported files.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use goodfetch_saved_file::{PathShape, check_path, is_windows_device_name};
use icu_normalizer::ComposingNormalizerBorrowed;
use sha2::{Digest as _, Sha256};
use url::Url;

/// Maximum UTF-8 byte length of a sanitized segment before adding suffixes.
const MAX_SEGMENT_BYTES: usize = 96;

/// Maximum redirect hops followed when resolving a captured redirect chain.
const MAX_REDIRECT_HOPS: usize = 20;

/// Input item for namespace allocation.
#[derive(Clone, Debug)]
pub(super) struct ResourceSpec {
    pub(super) url: String,
    pub(super) content_type: String,
    pub(super) is_html: bool,
}

/// Allocated local paths, redirect resolution, and alias tracking for one
/// static Export snapshot.
#[derive(Clone, Debug)]
pub(super) struct Namespace {
    /// Entry HTML relative path (`index.html`).
    pub(super) entry_point: String,
    /// Canonical captured URL -> relative local path inside the static folder.
    url_to_path: BTreeMap<String, String>,
    /// Canonical redirect source URL -> canonical immediate target URL.
    redirects: BTreeMap<String, String>,
    /// Final canonical URL -> sorted unique captured redirect source URLs.
    redirect_from: BTreeMap<String, Vec<String>>,
    /// URLs that existed in the snapshot but were excluded by authorization or
    /// bounds (`max_pages`, `max_bytes`, `include_assets = false`, or 401/403).
    excluded: BTreeSet<String>,
}

impl Namespace {
    /// Allocates deterministic, collision-safe local paths for `resources` and
    /// wires `redirects` and `excluded` URLs.
    pub(super) fn build(
        resources: &[ResourceSpec],
        redirects: BTreeMap<String, String>,
        excluded: BTreeSet<String>,
    ) -> Self {
        let mut used_lower =
            BTreeSet::from(["manifest.json".to_owned(), "missing.json".to_owned()]);
        let mut used_dirs = BTreeSet::new();
        let mut url_to_path = BTreeMap::new();

        // Pick the entry HTML document: prefer the first HTML document (root `/`
        // if captured, else the first HTML capture).
        let entry_index = resources
            .iter()
            .position(|res| res.is_html && is_root_path(&res.url))
            .or_else(|| resources.iter().position(|res| res.is_html));

        let entry_point = if entry_index.is_some() {
            "index.html".to_owned()
        } else {
            String::new()
        };

        for (index, resource) in resources.iter().enumerate() {
            if url_to_path.contains_key(&resource.url) {
                continue;
            }
            let local_path = if Some(index) == entry_index {
                used_lower.insert("index.html".to_owned());
                "index.html".to_owned()
            } else {
                allocate_path(resource, &mut used_lower, &mut used_dirs)
            };
            url_to_path.insert(resource.url.clone(), local_path);
        }

        let mut redirect_from: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for source in redirects.keys() {
            let final_url = resolve_redirect_chain(source, &redirects);
            if final_url != *source && url_to_path.contains_key(&final_url) {
                redirect_from
                    .entry(final_url)
                    .or_default()
                    .insert(source.clone());
            }
        }
        let redirect_from = redirect_from
            .into_iter()
            .map(|(target, sources)| (target, sources.into_iter().collect()))
            .collect();

        Self {
            entry_point,
            url_to_path,
            redirects,
            redirect_from,
            excluded,
        }
    }

    /// Allocated relative path for canonical `url` (following captured redirects).
    pub(super) fn local_path_for(&self, url: &str) -> Option<&str> {
        let final_url = resolve_redirect_chain(url, &self.redirects);
        self.url_to_path.get(&final_url).map(String::as_str)
    }

    /// Final canonical URL after following captured redirect chains.
    pub(super) fn resolve_final(&self, url: &str) -> String {
        resolve_redirect_chain(url, &self.redirects)
    }

    /// Captured redirect source URLs that resolved to `canonical_url`.
    pub(super) fn redirect_sources_for(&self, canonical_url: &str) -> Vec<String> {
        self.redirect_from
            .get(canonical_url)
            .cloned()
            .unwrap_or_default()
    }

    /// Whether `url` (or its redirect target) was excluded by authorization or
    /// bounds rather than simply not captured.
    pub(super) fn is_excluded(&self, url: &str) -> bool {
        if self.excluded.contains(url) {
            return true;
        }
        let final_url = resolve_redirect_chain(url, &self.redirects);
        self.excluded.contains(&final_url)
    }
}

/// Canonicalizes an `http`/`https` URL, separating its fragment (`#...`).
pub(super) fn canonical_url(raw: &str) -> Option<(String, Option<String>)> {
    let mut parsed = Url::parse(raw.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let fragment = parsed.fragment().map(str::to_owned);
    parsed.set_fragment(None);
    Some((parsed.to_string(), fragment))
}

/// Resolves `raw_ref` against `base` (handling relative URLs, `<base href>`,
/// protocol-relative URLs, query-only references, and `#fragments`).
pub(super) fn resolve_url(base: &str, raw_ref: &str) -> Option<(String, Option<String>)> {
    let base_url = Url::parse(base).ok()?;
    let mut joined = base_url.join(raw_ref.trim()).ok()?;
    if !matches!(joined.scheme(), "http" | "https") {
        return None;
    }
    let fragment = joined.fragment().map(str::to_owned);
    joined.set_fragment(None);
    Some((joined.to_string(), fragment))
}

/// Computes a POSIX relative path from `from_file` (e.g. `pages/a/b.html`) to
/// `to_file` (e.g. `assets/a/app.css`), appending `#fragment` if given.
pub(super) fn relative_link(from_file: &str, to_file: &str, fragment: Option<&str>) -> String {
    let from_parts: Vec<&str> = from_file.split('/').collect();
    let to_parts: Vec<&str> = to_file.split('/').collect();
    let from_dir = &from_parts[..from_parts.len().saturating_sub(1)];
    let to_dir = &to_parts[..to_parts.len().saturating_sub(1)];
    let to_name = to_parts.last().copied().unwrap_or(to_file);

    let common = from_dir
        .iter()
        .zip(to_dir.iter())
        .take_while(|(a, b)| a == b)
        .count();

    let mut out = String::new();
    for _ in common..from_dir.len() {
        out.push_str("../");
    }
    for segment in &to_dir[common..] {
        out.push_str(segment);
        out.push('/');
    }
    out.push_str(to_name);
    if let Some(frag) = fragment {
        out.push('#');
        out.push_str(frag);
    }
    out
}

/// Lowercase hex SHA-256 of `bytes`.
pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    data_encoding::HEXLOWER.encode(&Sha256::digest(bytes))
}

/// First 8 lowercase hex characters of `SHA-256(text)`.
fn short_hash(text: &str) -> String {
    sha256_hex(text.as_bytes())[..8].to_owned()
}

fn resolve_redirect_chain(start: &str, redirects: &BTreeMap<String, String>) -> String {
    let mut current = start;
    let mut visited = BTreeSet::new();
    for _ in 0..MAX_REDIRECT_HOPS {
        if !visited.insert(current) {
            break;
        }
        let Some(next) = redirects.get(current) else {
            break;
        };
        current = next.as_str();
    }
    current.to_owned()
}

fn is_root_path(url: &str) -> bool {
    Url::parse(url).is_ok_and(|u| (u.path() == "/" || u.path().is_empty()) && u.query().is_none())
}

fn allocate_path(
    resource: &ResourceSpec,
    used_lower: &mut BTreeSet<String>,
    used_dirs: &mut BTreeSet<String>,
) -> String {
    let root_dir = if resource.is_html { "pages" } else { "assets" };
    let parsed = Url::parse(&resource.url).ok();
    let host_raw = parsed
        .as_ref()
        .and_then(|u| match (u.host_str(), u.port()) {
            (Some(host), Some(port)) => Some(format!("{host}_{port}")),
            (Some(host), None) => Some(host.to_owned()),
            _ => None,
        })
        .unwrap_or_else(|| "host".to_owned());
    let host_seg = sanitize_segment(&host_raw);

    let raw_path = parsed.as_ref().map_or("/", Url::path);
    let query = parsed
        .as_ref()
        .and_then(Url::query)
        .filter(|q| !q.is_empty());

    let (dir_segs, stem, ext) = split_url_path(raw_path, resource);
    let query_suffix = query.map(|q| format!("--q-{}", short_hash(q)));

    let mut base_dirs = vec![root_dir.to_owned(), host_seg];
    base_dirs.extend(dir_segs);

    // Ensure no directory segment collides with an already-allocated file path.
    let mut dir_prefix = String::new();
    for seg in &mut base_dirs {
        let probe = if dir_prefix.is_empty() {
            seg.to_ascii_lowercase()
        } else {
            format!("{dir_prefix}/{}", seg.to_ascii_lowercase())
        };
        if used_lower.contains(&probe) {
            seg.push_str("_dir");
        }
        if !dir_prefix.is_empty() {
            dir_prefix.push('/');
        }
        dir_prefix.push_str(&seg.to_ascii_lowercase());
        used_dirs.insert(dir_prefix.clone());
    }

    let base_stem = match &query_suffix {
        Some(suffix) => format!("{stem}{suffix}"),
        None => stem,
    };

    for attempt in 0_u32.. {
        let filename = if attempt == 0 {
            format!("{base_stem}{ext}")
        } else {
            format!("{base_stem}--c-{attempt}{ext}")
        };
        let safe_file = sanitize_segment(&filename);
        let candidate = format!("{}/{safe_file}", base_dirs.join("/"));
        let lower = candidate.to_ascii_lowercase();
        if !used_lower.contains(&lower)
            && !used_dirs.contains(&lower)
            && check_path(Path::new(&candidate), PathShape::RelativePath).is_ok()
        {
            used_lower.insert(lower);
            return candidate;
        }
    }

    // Fallback unreachable in practice, guaranteed valid `PathShape::RelativePath`.
    let fallback_ext = if resource.is_html { ".html" } else { ".bin" };
    let fallback = format!(
        "{root_dir}/item-{}{fallback_ext}",
        &sha256_hex(resource.url.as_bytes())[..16]
    );
    used_lower.insert(fallback.to_ascii_lowercase());
    fallback
}

fn split_url_path(raw_path: &str, resource: &ResourceSpec) -> (Vec<String>, String, String) {
    let trailing_slash = raw_path.ends_with('/');
    let mut parts: Vec<String> = raw_path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(percent_decode_lossy)
        .map(|s| sanitize_segment(&s))
        .collect();

    if trailing_slash || parts.is_empty() {
        let ext = if resource.is_html {
            ".html".to_owned()
        } else {
            extension_for_content_type(&resource.content_type).to_owned()
        };
        return (parts, "index".to_owned(), ext);
    }

    let last = parts.pop().unwrap_or_else(|| "index".to_owned());
    let (raw_stem, raw_ext) = split_stem_ext(&last);
    let ext = if resource.is_html {
        ".html".to_owned()
    } else if !raw_ext.is_empty() {
        raw_ext
    } else {
        extension_for_content_type(&resource.content_type).to_owned()
    };
    let stem = if raw_stem.is_empty() {
        "index".to_owned()
    } else {
        raw_stem
    };
    (parts, stem, ext)
}

fn split_stem_ext(filename: &str) -> (String, String) {
    if let Some((stem, ext)) = filename.rsplit_once('.')
        && !stem.is_empty()
        && !ext.is_empty()
        && ext.len() <= 10
        && ext.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return (stem.to_owned(), format!(".{}", ext.to_ascii_lowercase()));
    }
    (filename.to_owned(), String::new())
}

fn extension_for_content_type(content_type: &str) -> &'static str {
    let mime = content_type
        .split(';')
        .next()
        .map(str::trim)
        .unwrap_or_default()
        .to_ascii_lowercase();
    match mime.as_str() {
        "text/html" | "application/xhtml+xml" => ".html",
        "text/css" => ".css",
        "image/png" => ".png",
        "image/jpeg" => ".jpg",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        "image/svg+xml" => ".svg",
        "image/x-icon" | "image/vnd.microsoft.icon" => ".ico",
        "font/woff2" => ".woff2",
        "font/woff" => ".woff",
        "font/ttf" => ".ttf",
        "application/json" => ".json",
        "text/plain" => ".txt",
        _ => ".bin",
    }
}

fn percent_decode_lossy(segment: &str) -> String {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Sanitizes one path segment to be valid under `PathShape::RelativePath` on
/// Linux, macOS, and Windows.
fn sanitize_segment(raw: &str) -> String {
    let nfc = ComposingNormalizerBorrowed::new_nfc().normalize(raw);
    let mut cleaned = String::with_capacity(nfc.len());
    for ch in nfc.chars() {
        if ch.is_control()
            || matches!(
                ch,
                '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*' | '\u{7f}'
            )
        {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }

    // Strip leading/trailing dots and spaces so Windows never strips them and
    // `.`/`..` cannot slip through.
    let trimmed = cleaned.trim_matches(|c: char| c == '.' || c == ' ');
    let mut seg = if trimmed.is_empty() {
        format!("seg-{}", short_hash(raw))
    } else {
        trimmed.to_owned()
    };

    if is_windows_device_name(seg.as_bytes()) {
        seg.insert(0, '_');
    }

    // Truncate overlong segments cleanly at a UTF-8 char boundary + hash suffix.
    if seg.len() > MAX_SEGMENT_BYTES {
        let mut end = MAX_SEGMENT_BYTES - 9;
        while end > 0 && !seg.is_char_boundary(end) {
            end -= 1;
        }
        let prefix = seg[..end].trim_end_matches(['.', ' ']);
        seg = format!("{prefix}-{}", short_hash(raw));
    }

    // Final guarantee against `PathShape::Name`.
    if check_path(Path::new(&seg), PathShape::Name).is_err() {
        return format!("seg-{}", short_hash(raw));
    }
    seg
}

#[cfg(test)]
mod tests {
    use super::*;

    fn html(url: &str) -> ResourceSpec {
        ResourceSpec {
            url: url.to_owned(),
            content_type: "text/html".to_owned(),
            is_html: true,
        }
    }

    #[rstest::rstest]
    #[case::space_before_extension("cOn%20.txt", "_cOn .txt")]
    #[case::superscript_port("lpt%C2%B2.bin", "_lpt².bin")]
    #[case::console_output("CONOUT$.x", "_CONOUT$.x")]
    #[case::ordinary_number("com10", "com10")]
    #[case::ordinary_prefix("conifer", "conifer")]
    #[case::before_shortening(&format!("Aux.{}", "0".repeat(120)), &format!("_Aux.{}-fa3cf1de", "0".repeat(82)))]
    fn export_paths_escape_device_names_before_shortening(
        #[case] raw: &str,
        #[case] expected: &str,
    ) {
        let url = format!("https://example.test/{raw}/");
        let ns = Namespace::build(
            &[html("https://example.test/"), html(&url)],
            BTreeMap::new(),
            BTreeSet::new(),
        );
        let path = ns.local_path_for(&url).expect("exported document");
        assert_eq!(path, format!("pages/example.test/{expected}/index.html"));
        assert_eq!(check_path(Path::new(path), PathShape::RelativePath), Ok(()));
    }

    #[test]
    fn allocates_query_variants_unsafe_names_case_collisions_and_redirects() {
        let long_seg = "a".repeat(300);
        let resources = vec![
            html("https://example.test/"),
            html("https://example.test/page?v=1"),
            html("https://example.test/page?v=2"),
            html("https://example.test/CON"),
            html("https://example.test/Case"),
            html("https://example.test/case"),
            html(&format!("https://example.test/{long_seg}")),
            html("https://example.test/final-target"),
        ];
        let redirects = BTreeMap::from([
            (
                "https://example.test/old".to_owned(),
                "https://example.test/mid".to_owned(),
            ),
            (
                "https://example.test/mid".to_owned(),
                "https://example.test/final-target".to_owned(),
            ),
        ]);
        let ns = Namespace::build(&resources, redirects, BTreeSet::new());

        assert_eq!(ns.entry_point, "index.html");
        assert_eq!(
            ns.local_path_for("https://example.test/"),
            Some("index.html")
        );

        let q1 = ns.local_path_for("https://example.test/page?v=1").unwrap();
        let q2 = ns.local_path_for("https://example.test/page?v=2").unwrap();
        assert_ne!(q1, q2);
        assert!(q1.contains("--q-"));
        assert!(q2.contains("--q-"));

        let con = ns.local_path_for("https://example.test/CON").unwrap();
        assert_eq!(check_path(Path::new(con), PathShape::RelativePath), Ok(()));

        let upper = ns.local_path_for("https://example.test/Case").unwrap();
        let lower = ns.local_path_for("https://example.test/case").unwrap();
        assert_ne!(upper.to_ascii_lowercase(), lower.to_ascii_lowercase());

        let long_path = ns
            .local_path_for(&format!("https://example.test/{long_seg}"))
            .unwrap();
        assert_eq!(
            check_path(Path::new(long_path), PathShape::RelativePath),
            Ok(())
        );

        // Redirect chain resolves to final target and preserves sources.
        let target_path = ns.local_path_for("https://example.test/final-target");
        assert_eq!(ns.local_path_for("https://example.test/old"), target_path);
        assert_eq!(
            ns.redirect_sources_for("https://example.test/final-target"),
            vec![
                "https://example.test/mid".to_owned(),
                "https://example.test/old".to_owned()
            ]
        );
    }

    #[test]
    fn relative_link_preserves_fragment_across_nested_directories() {
        assert_eq!(
            relative_link(
                "pages/example.test/blog/post.html",
                "assets/example.test/style.css",
                None
            ),
            "../../../assets/example.test/style.css"
        );
        assert_eq!(
            relative_link(
                "pages/example.test/a.html",
                "pages/example.test/b.html",
                Some("section-2")
            ),
            "b.html#section-2"
        );
    }
}
