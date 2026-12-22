//! Per-page hydrated-DOM, CSS, JS, and static asset dependency digester for
//! the built Docusaurus docs site (`N4`, spec `#4339` / `#4341`).
//!
//! Enumerates every `next` page from `target/docs-site/build/sitemap.xml`
//! (matching `website/tests/site.ts`), resolves its built HTML document,
//! transitively collects every local stylesheet, JavaScript bundle, font,
//! image, and static asset referenced by that page (without following `<a href>`
//! hyperlinks to sibling pages), and hashes them together with the global
//! accessibility audit configuration digest into a canonical per-page SHA-256
//! audit key.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::Path;
use std::sync::OnceLock;

use anyhow::{Context as _, Result, bail, ensure};
use regex::Regex;
use sha2::{Digest as _, Sha256};

/// Domain separator for per-page accessibility audit key hashing.
const PAGE_KEY_DOMAIN: &[u8] = b"goodfetch-docs-axe-page-v1\n";

/// Base URL prefix under which Goodfetch serves the built docs site.
const DOCS_BASE_PREFIX: &str = "/docs/";

/// `<link rel="...">` values that declare document navigation or metadata
/// rather than assets loaded to render the current page.
const IGNORED_LINK_RELS: [&str; 12] = [
    "canonical",
    "alternate",
    "prev",
    "next",
    "author",
    "license",
    "help",
    "bookmark",
    "search",
    "sitemap",
    "dns-prefetch",
    "preconnect",
];

/// Computed canonical accessibility audit key and transitive asset closure for
/// one `next` docs page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PageAuditKey {
    /// Canonical page identifier in `docs-axe.tsv` (`"/"` for root `""`,
    /// `"/collie/install"` for `"collie/install"`).
    pub(crate) page_id: String,
    /// Sitemap path relative to `/docs/` matching `website/tests/site.ts`
    /// (`""`, `"collie/install"`, `"next/collie/install"`).
    pub(crate) sitemap_path: String,
    /// Built HTML file relative to `build_dir`.
    pub(crate) html_file: String,
    /// Canonical 64-character lowercase hexadecimal SHA-256 per-page audit key.
    pub(crate) audit_key: String,
    /// Sorted list of local asset files transitively referenced by this page
    /// (excluding `html_file` itself).
    pub(crate) dependencies: Vec<String>,
}

/// Converts a `sitemap.xml` path (`""`, `"collie/install"`) into its canonical
/// non-empty ledger page identifier (`"/"`, `"/collie/install"`).
pub(crate) fn canonical_page_id(sitemap_path: &str) -> String {
    format!("/{}", sitemap_path.trim_start_matches('/'))
}

/// Validates that a canonical page identifier is well-formed for TSV storage.
pub(crate) fn is_valid_page_id(page_id: &str) -> bool {
    page_id.starts_with('/')
        && !page_id
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte == b'\t' || byte == b' ' || byte == b'\\')
}

/// Enumerates every `next` page path from `build_dir/sitemap.xml` using the
/// same version rules as `website/tests/site.ts` and `website/src/versions.ts`.
pub(crate) fn next_pages(root: &Path, build_dir: &Path) -> Result<Vec<String>> {
    let sitemap_path = build_dir.join("sitemap.xml");
    let sitemap = std::fs::read_to_string(&sitemap_path).with_context(|| {
        format!(
            "reading built docs sitemap `{}`: run `just docs-site-build` first",
            sitemap_path.display()
        )
    })?;
    let all_pages = parse_sitemap_pages(&sitemap);
    ensure!(
        !all_pages.is_empty(),
        "built docs sitemap `{}` lists zero `/docs/` pages",
        sitemap_path.display()
    );

    let has_cut_versions = read_has_cut_versions(root)?;
    let filtered: Vec<String> = if has_cut_versions {
        all_pages
            .into_iter()
            .filter(|path| path == "next" || path.starts_with("next/"))
            .collect()
    } else {
        all_pages
    };
    ensure!(
        !filtered.is_empty(),
        "built docs sitemap `{}` lists zero `next` pages",
        sitemap_path.display()
    );
    Ok(filtered)
}

/// Computes canonical SHA-256 per-page audit keys for every `next` page in
/// `build_dir/sitemap.xml`, keyed by [`PageAuditKey::page_id`].
pub(crate) fn compute_page_keys(
    root: &Path,
    build_dir: &Path,
    audit_config_digest: &[u8; 32],
) -> Result<BTreeMap<String, PageAuditKey>> {
    let pages = next_pages(root, build_dir)?;
    let mut cache = AssetCache::default();
    let mut out = BTreeMap::new();

    for sitemap_path in pages {
        let page_id = canonical_page_id(&sitemap_path);
        ensure!(
            is_valid_page_id(&page_id),
            "invalid docs sitemap page path {sitemap_path:?}"
        );
        let html_file = resolve_page_html(build_dir, &sitemap_path)?;
        let html_bytes = cache.read_bytes(build_dir, &html_file)?;
        let dependencies = collect_page_dependencies(build_dir, &html_file, &mut cache)?;

        let mut digest = Sha256::new();
        digest.update(PAGE_KEY_DOMAIN);
        digest.update(b"page\0");
        digest.update(page_id.as_bytes());
        digest.update(b"\0");

        digest.update(b"html\0");
        digest.update(html_file.as_bytes());
        digest.update(b"\0");
        digest.update((html_bytes.len() as u64).to_le_bytes());
        digest.update(&html_bytes);

        for dep in &dependencies {
            let dep_bytes = cache.read_bytes(build_dir, dep)?;
            digest.update(b"asset\0");
            digest.update(dep.as_bytes());
            digest.update(b"\0");
            digest.update((dep_bytes.len() as u64).to_le_bytes());
            digest.update(&dep_bytes);
        }

        digest.update(b"audit-config\0");
        digest.update(audit_config_digest);

        let audit_key = format!("{:x}", digest.finalize());
        out.insert(
            page_id.clone(),
            PageAuditKey {
                page_id,
                sitemap_path,
                html_file,
                audit_key,
                dependencies,
            },
        );
    }

    Ok(out)
}

fn parse_sitemap_pages(sitemap: &str) -> Vec<String> {
    static LOC_RE: OnceLock<Regex> = OnceLock::new();
    let regex = LOC_RE.get_or_init(|| {
        Regex::new(r"<loc>https://goodfetch\.dev/docs/([^<]*)</loc>")
            .expect("invariant: valid sitemap regex")
    });
    let mut pages = BTreeSet::new();
    for captures in regex.captures_iter(sitemap) {
        if let Some(matched) = captures.get(1) {
            pages.insert(matched.as_str().to_owned());
        }
    }
    pages.into_iter().collect()
}

fn read_has_cut_versions(root: &Path) -> Result<bool> {
    let versions_path = root.join("website/versions.json");
    let text = match std::fs::read_to_string(&versions_path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", versions_path.display()));
        }
    };
    let versions: Vec<String> = serde_json::from_str(&text)
        .with_context(|| format!("parsing {}", versions_path.display()))?;
    Ok(!versions.is_empty())
}

fn has_windows_drive_prefix(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn is_normal_relative_path(relative: &str) -> bool {
    let mut has_normal = false;
    for component in Path::new(relative).components() {
        match component {
            std::path::Component::Normal(part) => {
                let Some(text) = part.to_str() else {
                    return false;
                };
                if has_windows_drive_prefix(text) {
                    return false;
                }
                has_normal = true;
            }
            _ => return false,
        }
    }
    has_normal
}

fn resolve_page_html(build_dir: &Path, sitemap_path: &str) -> Result<String> {
    ensure!(
        !sitemap_path.contains('\\'),
        "docs sitemap page path {sitemap_path:?} contains invalid backslash"
    );
    let trimmed = sitemap_path.trim_matches('/');
    ensure!(
        !trimmed
            .split('/')
            .any(|segment| segment == ".." || has_windows_drive_prefix(segment)),
        "docs sitemap page path {sitemap_path:?} contains invalid traversal segment"
    );
    let candidates = if trimmed.is_empty() {
        vec!["index.html".to_owned()]
    } else {
        vec![format!("{trimmed}.html"), format!("{trimmed}/index.html")]
    };
    let canonical_build_dir = std::fs::canonicalize(build_dir)
        .with_context(|| format!("canonicalizing {}", build_dir.display()))?;
    for candidate in &candidates {
        ensure!(
            is_normal_relative_path(candidate),
            "docs sitemap page path {sitemap_path:?} produced non-normal path {candidate:?}"
        );
        let full = build_dir.join(candidate);
        if full.symlink_metadata().is_ok() {
            let canonical_target = std::fs::canonicalize(&full).with_context(|| {
                format!(
                    "resolving docs sitemap page candidate {} for {sitemap_path:?}",
                    full.display()
                )
            })?;
            ensure!(
                canonical_target.starts_with(&canonical_build_dir),
                "docs sitemap page path {sitemap_path:?} escapes build directory {}",
                build_dir.display()
            );
            if canonical_target.is_file() {
                return Ok(candidate.clone());
            }
        }
    }
    bail!(
        "built docs site `{}` is missing HTML for sitemap page {sitemap_path:?} (checked {})",
        build_dir.display(),
        candidates.join(", ")
    )
}

/// Memoizes file contents and parsed direct references across all pages in one
/// `compute_page_keys` invocation so shared CSS/JS bundles are read and scanned
/// once instead of once per page.
#[derive(Default)]
struct AssetCache {
    bytes: HashMap<String, Vec<u8>>,
    refs: HashMap<String, Vec<String>>,
}

impl AssetCache {
    fn read_bytes(&mut self, build_dir: &Path, relative: &str) -> Result<Vec<u8>> {
        if let Some(cached) = self.bytes.get(relative) {
            return Ok(cached.clone());
        }
        let full = build_dir.join(relative);
        let bytes = std::fs::read(&full)
            .with_context(|| format!("reading built docs file {}", full.display()))?;
        self.bytes.insert(relative.to_owned(), bytes.clone());
        Ok(bytes)
    }

    fn direct_refs(&mut self, build_dir: &Path, relative: &str) -> Result<Vec<String>> {
        if let Some(cached) = self.refs.get(relative) {
            return Ok(cached.clone());
        }
        let bytes = self.read_bytes(build_dir, relative)?;
        let raw_refs = match file_kind(relative) {
            FileKind::Html => {
                let text = String::from_utf8_lossy(&bytes);
                extract_html_refs(&text)
            }
            FileKind::Css => {
                let text = String::from_utf8_lossy(&bytes);
                extract_css_refs(&text)
            }
            FileKind::Js => {
                let text = String::from_utf8_lossy(&bytes);
                extract_js_refs(&text)
            }
            FileKind::Svg => {
                let text = String::from_utf8_lossy(&bytes);
                extract_svg_refs(&text)
            }
            FileKind::Static => Vec::new(),
        };
        let is_js = matches!(file_kind(relative), FileKind::Js);
        let mut resolved = BTreeSet::new();
        for raw in raw_refs {
            if let Some(target) = resolve_local_asset(build_dir, relative, &raw) {
                if is_js && matches!(file_kind(&target), FileKind::Html) {
                    continue;
                }
                resolved.insert(target);
            }
        }
        let list: Vec<String> = resolved.into_iter().collect();
        self.refs.insert(relative.to_owned(), list.clone());
        Ok(list)
    }
}

#[derive(Clone, Copy)]
enum FileKind {
    Html,
    Css,
    Js,
    Svg,
    Static,
}

fn file_kind(relative: &str) -> FileKind {
    let Some(ext) = Path::new(relative).extension().and_then(|ext| ext.to_str()) else {
        return FileKind::Static;
    };
    if ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm") {
        FileKind::Html
    } else if ext.eq_ignore_ascii_case("css") {
        FileKind::Css
    } else if ext.eq_ignore_ascii_case("js")
        || ext.eq_ignore_ascii_case("mjs")
        || ext.eq_ignore_ascii_case("cjs")
    {
        FileKind::Js
    } else if ext.eq_ignore_ascii_case("svg") {
        FileKind::Svg
    } else {
        FileKind::Static
    }
}

fn collect_page_dependencies(
    build_dir: &Path,
    html_file: &str,
    cache: &mut AssetCache,
) -> Result<Vec<String>> {
    let mut visited = BTreeSet::new();
    let mut queue = VecDeque::new();
    visited.insert(html_file.to_owned());
    queue.push_back(html_file.to_owned());

    while let Some(current) = queue.pop_front() {
        for target in cache.direct_refs(build_dir, &current)? {
            if visited.insert(target.clone()) {
                queue.push_back(target);
            }
        }
    }

    visited.remove(html_file);
    Ok(visited.into_iter().collect())
}

fn strip_html_comments(html: &str) -> String {
    static COMMENT_RE: OnceLock<Regex> = OnceLock::new();
    let regex = COMMENT_RE.get_or_init(|| {
        Regex::new(r"(?s)<!--.*?-->").expect("invariant: valid HTML comment regex")
    });
    regex.replace_all(html, "").into_owned()
}

fn extract_html_refs(html: &str) -> Vec<String> {
    static STYLE_BLOCK_RE: OnceLock<Regex> = OnceLock::new();
    static SCRIPT_BLOCK_RE: OnceLock<Regex> = OnceLock::new();
    static OPEN_TAG_RE: OnceLock<Regex> = OnceLock::new();
    static ATTR_RE: OnceLock<Regex> = OnceLock::new();

    let style_re = STYLE_BLOCK_RE.get_or_init(|| {
        Regex::new(r"(?is)<style\b[^>]*>(.*?)</style>").expect("invariant: valid style block regex")
    });
    let script_re = SCRIPT_BLOCK_RE.get_or_init(|| {
        Regex::new(r"(?is)<script\b[^>]*>(.*?)</script>")
            .expect("invariant: valid script block regex")
    });
    let tag_re = OPEN_TAG_RE.get_or_init(|| {
        Regex::new(r#"<([a-zA-Z][a-zA-Z0-9:-]*)(\s(?:[^<>"']|"[^"]*"|'[^']*')*)?/?>"#)
            .expect("invariant: valid HTML tag regex")
    });
    let attr_re = ATTR_RE.get_or_init(|| {
        Regex::new(r#"([a-zA-Z_:][a-zA-Z0-9_.:-]*)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>`]+))"#)
            .expect("invariant: valid HTML attr regex")
    });

    let cleaned = strip_html_comments(html);
    let mut refs = Vec::new();

    for captures in style_re.captures_iter(&cleaned) {
        if let Some(body) = captures.get(1) {
            refs.extend(extract_css_refs(body.as_str()));
        }
    }
    for captures in script_re.captures_iter(&cleaned) {
        if let Some(body) = captures.get(1)
            && !body.as_str().trim().is_empty()
        {
            refs.extend(extract_js_refs(body.as_str()));
        }
    }

    for captures in tag_re.captures_iter(&cleaned) {
        let Some(tag_match) = captures.get(1) else {
            continue;
        };
        let Some(attrs_match) = captures.get(2) else {
            continue;
        };
        let tag = tag_match.as_str().to_ascii_lowercase();
        let mut attrs: HashMap<String, String> = HashMap::new();
        for attr in attr_re.captures_iter(attrs_match.as_str()) {
            let Some(name) = attr.get(1) else {
                continue;
            };
            let value = attr
                .get(2)
                .or_else(|| attr.get(3))
                .or_else(|| attr.get(4))
                .map_or("", |matched| matched.as_str());
            attrs.insert(name.as_str().to_ascii_lowercase(), value.to_owned());
        }

        if let Some(inline_style) = attrs.get("style") {
            refs.extend(extract_css_refs(inline_style));
        }
        collect_tag_asset_refs(&tag, &attrs, &mut refs);
    }

    refs
}

fn collect_tag_asset_refs(tag: &str, attrs: &HashMap<String, String>, refs: &mut Vec<String>) {
    match tag {
        "link" => {
            if let Some(rel) = attrs.get("rel") {
                let tokens: Vec<String> = rel
                    .split_ascii_whitespace()
                    .map(str::to_ascii_lowercase)
                    .collect();
                if !tokens.is_empty()
                    && tokens
                        .iter()
                        .all(|token| IGNORED_LINK_RELS.contains(&token.as_str()))
                {
                    return;
                }
            }
            if let Some(href) = attrs.get("href") {
                refs.push(href.clone());
            }
            if let Some(srcset) = attrs.get("imagesrcset") {
                refs.extend(parse_srcset(srcset));
            }
        }
        "script" => {
            if let Some(src) = attrs.get("src") {
                refs.push(src.clone());
            }
        }
        "img" | "source" | "video" | "audio" | "embed" | "iframe" | "track" | "input" => {
            if let Some(src) = attrs.get("src") {
                refs.push(src.clone());
            }
            if let Some(poster) = attrs.get("poster") {
                refs.push(poster.clone());
            }
            if let Some(srcset) = attrs.get("srcset") {
                refs.extend(parse_srcset(srcset));
            }
        }
        "object" => {
            if let Some(data) = attrs.get("data") {
                refs.push(data.clone());
            }
        }
        "image" | "use" => {
            if let Some(href) = attrs.get("href") {
                refs.push(href.clone());
            }
            if let Some(xlink) = attrs.get("xlink:href") {
                refs.push(xlink.clone());
            }
        }
        _ => {}
    }
}

fn parse_srcset(srcset: &str) -> Vec<String> {
    srcset
        .split(',')
        .filter_map(|candidate| candidate.split_ascii_whitespace().next())
        .filter(|url| !url.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn extract_css_refs(css: &str) -> Vec<String> {
    static COMMENT_RE: OnceLock<Regex> = OnceLock::new();
    static IMPORT_RE: OnceLock<Regex> = OnceLock::new();
    static URL_RE: OnceLock<Regex> = OnceLock::new();

    let comment_re = COMMENT_RE
        .get_or_init(|| Regex::new(r"(?s)/\*.*?\*/").expect("invariant: valid CSS comment regex"));
    let import_re = IMPORT_RE.get_or_init(|| {
        Regex::new(r#"(?i)@import\s+(?:url\(\s*)?(?:"([^"]+)"|'([^']+)'|([^"'\s;)]+))"#)
            .expect("invariant: valid CSS import regex")
    });
    let url_re = URL_RE.get_or_init(|| {
        Regex::new(r#"(?i)url\(\s*(?:"([^"]+)"|'([^']+)'|([^"'\s)]+))\s*\)"#)
            .expect("invariant: valid CSS url regex")
    });

    let cleaned = comment_re.replace_all(css, "");
    let mut refs = Vec::new();
    for regex in [import_re, url_re] {
        for captures in regex.captures_iter(&cleaned) {
            if let Some(matched) = captures
                .get(1)
                .or_else(|| captures.get(2))
                .or_else(|| captures.get(3))
            {
                refs.push(matched.as_str().to_owned());
            }
        }
    }
    refs
}

fn extract_js_refs(js: &str) -> Vec<String> {
    static IMPORT_FROM_RE: OnceLock<Regex> = OnceLock::new();
    static DYNAMIC_IMPORT_RE: OnceLock<Regex> = OnceLock::new();
    static NEW_URL_RE: OnceLock<Regex> = OnceLock::new();
    static ASSET_LITERAL_RE: OnceLock<Regex> = OnceLock::new();

    let import_from_re = IMPORT_FROM_RE.get_or_init(|| {
        Regex::new(r#"(?:^|[;\s{}])(?:import|export)\s+(?:[^"';]*?\s+from\s+)?["']([^"']+)["']"#)
            .expect("invariant: valid JS import regex")
    });
    let dynamic_import_re = DYNAMIC_IMPORT_RE.get_or_init(|| {
        Regex::new(r#"\bimport\s*\(\s*["']([^"']+)["']\s*\)"#)
            .expect("invariant: valid JS dynamic import regex")
    });
    let new_url_re = NEW_URL_RE.get_or_init(|| {
        Regex::new(r#"\bnew\s+URL\(\s*["']([^"']+)["']\s*,\s*import\.meta\.url\s*\)"#)
            .expect("invariant: valid JS new URL regex")
    });
    let asset_literal_re = ASSET_LITERAL_RE.get_or_init(|| {
        Regex::new(r#"["']((?:/docs/|/|\./|\.\./|assets/|img/)[^"'\s\\]+)["']"#)
            .expect("invariant: valid JS asset literal regex")
    });

    let mut refs = Vec::new();
    for regex in [
        import_from_re,
        dynamic_import_re,
        new_url_re,
        asset_literal_re,
    ] {
        for captures in regex.captures_iter(js) {
            if let Some(matched) = captures.get(1) {
                refs.push(matched.as_str().to_owned());
            }
        }
    }
    refs
}

fn extract_svg_refs(svg: &str) -> Vec<String> {
    let mut refs = extract_css_refs(svg);
    refs.extend(extract_html_refs(svg));
    refs
}

fn resolve_local_asset(build_dir: &Path, referrer_rel: &str, raw_url: &str) -> Option<String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("//") {
        return None;
    }
    let without_fragment = trimmed.split('#').next().unwrap_or("");
    let without_query = without_fragment.split('?').next().unwrap_or("");
    if without_query.is_empty() || has_url_scheme(without_query) {
        return None;
    }

    if let Some(stripped) = without_query.strip_prefix(DOCS_BASE_PREFIX) {
        return existing_normalized(build_dir, "", stripped);
    }
    if let Some(stripped) = without_query.strip_prefix('/') {
        return existing_normalized(build_dir, "", stripped);
    }

    let base_dir = referrer_rel
        .rsplit_once('/')
        .map_or("", |(directory, _)| directory);
    if let Some(found) = existing_normalized(build_dir, base_dir, without_query) {
        return Some(found);
    }
    if !without_query.starts_with('.') {
        return existing_normalized(build_dir, "", without_query);
    }
    None
}

fn has_url_scheme(url: &str) -> bool {
    let Some((scheme, _)) = url.split_once(':') else {
        return false;
    };
    !scheme.is_empty()
        && scheme
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
}

fn existing_normalized(build_dir: &Path, base_dir: &str, relative: &str) -> Option<String> {
    if base_dir.contains('\\') || relative.contains('\\') {
        return None;
    }
    let mut parts: Vec<&str> = if base_dir.is_empty() {
        Vec::new()
    } else {
        base_dir
            .split('/')
            .filter(|part| !part.is_empty())
            .collect()
    };
    for segment in relative.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other if has_windows_drive_prefix(other) => return None,
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return None;
    }
    let normalized = parts.join("/");
    if !is_normal_relative_path(&normalized) {
        return None;
    }
    let canonical_build_dir = std::fs::canonicalize(build_dir).ok()?;
    let canonical_target = std::fs::canonicalize(build_dir.join(&normalized)).ok()?;
    (canonical_target.starts_with(&canonical_build_dir) && canonical_target.is_file())
        .then_some(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, relative: &str, contents: &str) {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, contents).unwrap();
    }

    fn synthetic_site() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let build = dir.path().join("target/docs-site/build");
        write(
            &build,
            "sitemap.xml",
            r#"<?xml version="1.0"?><urlset>
                <url><loc>https://goodfetch.dev/docs/</loc></url>
                <url><loc>https://goodfetch.dev/docs/collie/install</loc></url>
                <url><loc>https://goodfetch.dev/docs/foxhound/crawl</loc></url>
            </urlset>"#,
        );
        write(
            &build,
            "index.html",
            r#"<!doctype html><html><head>
                <link rel="stylesheet" href="/docs/assets/css/styles.css">
                <script src="/docs/assets/js/main.js"></script>
            </head><body>
                <h1>Goodfetch</h1>
                <a href="/docs/collie/install">Install Collie</a>
            </body></html>"#,
        );
        write(
            &build,
            "collie/install.html",
            r#"<!doctype html><html><head>
                <link rel="stylesheet" href="/docs/assets/css/styles.css">
                <script src="/docs/assets/js/main.js"></script>
            </head><body>
                <h1>Install Collie</h1>
                <img src="/docs/img/collie-hero.png" alt="Collie">
                <a href="/docs/foxhound/crawl">Crawl</a>
            </body></html>"#,
        );
        write(
            &build,
            "foxhound/crawl.html",
            r#"<!doctype html><html><head>
                <link rel="stylesheet" href="/docs/assets/css/styles.css">
                <script src="/docs/assets/js/main.js"></script>
            </head><body>
                <h1>Crawl</h1>
                <img src="/docs/img/foxhound-hero.png" alt="Foxhound">
            </body></html>"#,
        );
        write(
            &build,
            "assets/css/styles.css",
            "@import './theme.css';\n@font-face { src: url('../fonts/inter.woff2'); }\n",
        );
        write(&build, "assets/css/theme.css", ":root { --fg: #111; }\n");
        write(&build, "assets/fonts/inter.woff2", "woff2-v1");
        write(
            &build,
            "assets/js/main.js",
            "import './hydration.js';\nconsole.log('main');\n",
        );
        write(&build, "assets/js/hydration.js", "export const v = 1;\n");
        write(&build, "img/collie-hero.png", "png-collie-v1");
        write(&build, "img/foxhound-hero.png", "png-foxhound-v1");
        (dir, build)
    }

    #[test]
    fn editing_one_page_html_changes_only_that_page_key_not_siblings() {
        let (dir, build) = synthetic_site();
        let config = [0x11u8; 32];
        let before = compute_page_keys(dir.path(), &build, &config).unwrap();
        assert_eq!(before.len(), 3);
        assert!(
            before["/collie/install"]
                .dependencies
                .contains(&"assets/css/theme.css".to_owned())
        );
        assert!(
            before["/collie/install"]
                .dependencies
                .contains(&"assets/fonts/inter.woff2".to_owned())
        );
        assert!(
            before["/collie/install"]
                .dependencies
                .contains(&"assets/js/hydration.js".to_owned())
        );
        assert!(
            before["/collie/install"]
                .dependencies
                .contains(&"img/collie-hero.png".to_owned())
        );
        assert!(
            !before["/collie/install"]
                .dependencies
                .contains(&"img/foxhound-hero.png".to_owned())
        );

        write(
            &build,
            "collie/install.html",
            r#"<!doctype html><html><head>
                <link rel="stylesheet" href="/docs/assets/css/styles.css">
                <script src="/docs/assets/js/main.js"></script>
            </head><body>
                <h1>Install Collie v2</h1>
                <img src="/docs/img/collie-hero.png" alt="Collie">
                <a href="/docs/foxhound/crawl">Crawl</a>
            </body></html>"#,
        );
        let after = compute_page_keys(dir.path(), &build, &config).unwrap();
        assert_ne!(
            before["/collie/install"].audit_key,
            after["/collie/install"].audit_key
        );
        assert_eq!(before["/"].audit_key, after["/"].audit_key);
        assert_eq!(
            before["/foxhound/crawl"].audit_key,
            after["/foxhound/crawl"].audit_key
        );
    }

    #[test]
    fn shared_css_js_font_and_page_local_assets_invalidate_only_affected_pages() {
        let config = [0x22u8; 32];

        // Page-local image invalidates only the page referencing it.
        {
            let (dir, build) = synthetic_site();
            let before = compute_page_keys(dir.path(), &build, &config).unwrap();
            write(&build, "img/collie-hero.png", "png-collie-v2");
            let after = compute_page_keys(dir.path(), &build, &config).unwrap();
            assert_ne!(
                before["/collie/install"].audit_key,
                after["/collie/install"].audit_key
            );
            assert_eq!(before["/"].audit_key, after["/"].audit_key);
            assert_eq!(
                before["/foxhound/crawl"].audit_key,
                after["/foxhound/crawl"].audit_key
            );
        }

        // Shared transitive CSS, font, and JS hydration bundle invalidate every page.
        for (asset, updated) in [
            ("assets/css/styles.css", "@import './theme.css';\nbody{}\n"),
            ("assets/css/theme.css", ":root { --fg: #222; }\n"),
            ("assets/fonts/inter.woff2", "woff2-v2"),
            ("assets/js/main.js", "import './hydration.js';\n// v2\n"),
            ("assets/js/hydration.js", "export const v = 2;\n"),
        ] {
            let (dir, build) = synthetic_site();
            let before = compute_page_keys(dir.path(), &build, &config).unwrap();
            write(&build, asset, updated);
            let after = compute_page_keys(dir.path(), &build, &config).unwrap();
            for page_id in ["/", "/collie/install", "/foxhound/crawl"] {
                assert_ne!(
                    before[page_id].audit_key, after[page_id].audit_key,
                    "mutating shared asset {asset} must invalidate {page_id}"
                );
            }
        }

        // Changing audit configuration digest invalidates every page.
        {
            let (dir, build) = synthetic_site();
            let before = compute_page_keys(dir.path(), &build, &[0x22u8; 32]).unwrap();
            let after = compute_page_keys(dir.path(), &build, &[0x33u8; 32]).unwrap();
            for page_id in ["/", "/collie/install", "/foxhound/crawl"] {
                assert_ne!(before[page_id].audit_key, after[page_id].audit_key);
            }
        }
    }

    #[test]
    fn next_pages_respects_versions_json_cut_versions() {
        let (dir, build) = synthetic_site();
        write(
            &build,
            "sitemap.xml",
            r#"<?xml version="1.0"?><urlset>
                <url><loc>https://goodfetch.dev/docs/collie/install</loc></url>
                <url><loc>https://goodfetch.dev/docs/next/collie/install</loc></url>
            </urlset>"#,
        );
        write(&build, "next/collie/install.html", "<html>next</html>");
        write(dir.path(), "website/versions.json", r#"["1.0.0"]"#);

        let pages = next_pages(dir.path(), &build).unwrap();
        assert_eq!(pages, vec!["next/collie/install".to_owned()]);
    }

    #[test]
    fn html_tag_with_gt_inside_quoted_attr_still_extracts_trailing_src() {
        let html = r#"<img alt="A -> B" src="/docs/img/x.png"><link title="x > y" href="/docs/assets/css/styles.css">"#;
        let refs = extract_html_refs(html);
        assert!(refs.iter().any(|r| r == "/docs/img/x.png"), "refs={refs:?}");
        assert!(
            refs.iter().any(|r| r == "/docs/assets/css/styles.css"),
            "refs={refs:?}"
        );
    }

    #[test]
    fn path_resolution_rejects_backslashes_drive_prefixes_and_escaping_symlinks() {
        let (dir, build) = synthetic_site();
        assert!(resolve_page_html(&build, r"collie\..\..\secret").is_err());
        assert!(resolve_page_html(&build, "C:/Windows/win.ini").is_err());
        assert!(existing_normalized(&build, "", r"assets\css\styles.css").is_none());
        assert!(existing_normalized(&build, "", "C:/Windows/win.ini").is_none());

        #[cfg(unix)]
        {
            let outside = dir.path().join("outside.html");
            std::fs::write(&outside, "<html>secret</html>").unwrap();
            std::os::unix::fs::symlink(&outside, build.join("escape.html")).unwrap();
            assert!(resolve_page_html(&build, "escape").is_err());
            assert!(existing_normalized(&build, "", "escape.html").is_none());
        }
        drop(dir);
    }
}
