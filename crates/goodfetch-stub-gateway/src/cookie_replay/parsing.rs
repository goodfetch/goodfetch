//! Pure parsing and settings resolution for Goodfetch Cloud's cookie-replay
//! policy (ADRs 0056, 0083, 0096 and 0150; ticket #4599).
//!
//! Resolves `browser.host`, `session.source`, and `session.pool.sources` across
//! `settings`, `declaration.settings`, `project.settings`, and crawl Label
//! settings with arbitrary nested and dotted key segments matching
//! `goodfetch-engine/src/settings/values.rs`, extracts all referenced
//! `state_file` paths, and normalizes domains and HTTP(S) URL hosts via
//! `url::Url::parse`.

use std::collections::BTreeMap;

use goodfetch_protocol::checkpoint::RUN_RESUME;
use goodfetch_protocol::page::browser_host::{BrowserHostMode, BrowserHostSetting};
use goodfetch_protocol::page::identity::IDENTITY_IMPORT;
use goodfetch_protocol::page::session::RUN_NEW_SESSION;
use goodfetch_protocol::run::{CATALOG_RUN_START, RECIPE_START, RUN_START};
use goodfetch_protocol::settings::session_source::SessionSource;
use serde_json::{Map, Value};

/// Operations that start a Run through the gateway (ADR 0096).
///
/// `"crawl.start"` stays a string literal so `goodfetch-stub-gateway` never
/// depends on `goodfetch_protocol::foxhound` (ADR 0087).
pub(crate) const START_METHODS: [&str; 4] = [
    RUN_START.name,
    "crawl.start",
    RECIPE_START.name,
    CATALOG_RUN_START.name,
];

/// Domains extracted from each readable `state_file`, keyed by its raw path.
pub(crate) type StateFileDomains = BTreeMap<String, Vec<String>>;

/// One raw Session source setting entry extracted from Run start/resume params.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ExtractedSource<'a> {
    /// A single `SessionSource` JSON value (from `session.source` or an
    /// element of `session.pool.sources`).
    Value { key: &'static str, value: &'a Value },
    /// A non-null, non-array `session.pool.sources` value, which fails closed
    /// on Cloud virtual browsers.
    InvalidPoolSources,
}

/// Returns whether `params` resolves `browser.host.mode` to `"personal"` across
/// `settings` over `declaration.settings` over `project.settings`.
#[must_use]
pub(crate) fn is_personal_browser_host(params: &Value) -> bool {
    let Some(raw) = resolve_setting(params, "browser.host") else {
        return false;
    };
    serde_json::from_value::<BrowserHostSetting>(raw.clone())
        .is_ok_and(|setting| setting.effective_mode() == BrowserHostMode::Personal)
}

/// Resolves whether `params` explicitly sets `browser.host` in any layer.
#[must_use]
pub(crate) fn explicit_browser_host_is_personal(params: &Value) -> Option<bool> {
    let raw = resolve_setting(params, "browser.host")?;
    Some(
        serde_json::from_value::<BrowserHostSetting>(raw.clone())
            .is_ok_and(|setting| setting.effective_mode() == BrowserHostMode::Personal),
    )
}

/// Collects every effective `session.source` and `session.pool.sources` entry
/// in start or resume `params` across `settings`, `declaration.settings`,
/// `project.settings`, and declared crawl Labels.
#[must_use]
pub(crate) fn extract_start_sources(params: &Value) -> Vec<ExtractedSource<'_>> {
    let mut out = Vec::new();
    if let Some(raw) = resolve_setting(params, "session.source")
        && !raw.is_null()
    {
        out.push(ExtractedSource::Value {
            key: "session.source",
            value: raw,
        });
    }
    if let Some(raw_pool) = resolve_setting(params, "session.pool.sources") {
        push_pool_sources(raw_pool, &mut out);
    }
    if let Some(labels) = params.get("labels").and_then(Value::as_object) {
        for label in labels.values() {
            if let Some(table) = label.get("settings").and_then(Value::as_object) {
                collect_table_sources(table, &mut out);
            }
        }
    }
    if let Some(labels) = params
        .get("declaration")
        .and_then(|declaration| declaration.get("labels"))
        .and_then(Value::as_array)
    {
        for label in labels {
            if let Some(table) = label.get("settings").and_then(Value::as_object) {
                collect_table_sources(table, &mut out);
            }
        }
    }
    out
}

fn collect_table_sources<'a>(table: &'a Map<String, Value>, out: &mut Vec<ExtractedSource<'a>>) {
    if let Some(raw) = lookup_setting_in_table(table, "session.source")
        && !raw.is_null()
    {
        out.push(ExtractedSource::Value {
            key: "session.source",
            value: raw,
        });
    }
    if let Some(raw_pool) = lookup_setting_in_table(table, "session.pool.sources") {
        push_pool_sources(raw_pool, out);
    }
}

fn push_pool_sources<'a>(raw_pool: &'a Value, out: &mut Vec<ExtractedSource<'a>>) {
    match raw_pool {
        Value::Null => {}
        Value::Array(items) => {
            for item in items {
                out.push(ExtractedSource::Value {
                    key: "session.pool.sources",
                    value: item,
                });
            }
        }
        _ => out.push(ExtractedSource::InvalidPoolSources),
    }
}

/// Resolves `target` across `settings` over `declaration.settings` over
/// `project.settings`. An explicit `null` in a nearer layer clears lower layers.
#[must_use]
pub(crate) fn resolve_setting<'a>(params: &'a Value, target: &str) -> Option<&'a Value> {
    let layers = [
        params.get("settings").and_then(Value::as_object),
        params
            .get("declaration")
            .and_then(|declaration| declaration.get("settings"))
            .and_then(Value::as_object),
        params
            .get("project")
            .and_then(|project| project.get("settings"))
            .and_then(Value::as_object),
    ];
    for table in layers.into_iter().flatten() {
        if let Some(found) = lookup_setting_in_table(table, target) {
            return Some(found);
        }
    }
    None
}

/// Walks a JSON settings object for `target` supporting arbitrary nested and
/// dotted key segments (matching `goodfetch-engine/src/settings/values.rs`).
#[must_use]
pub(crate) fn lookup_setting_in_table<'a>(
    table: &'a Map<String, Value>,
    target: &str,
) -> Option<&'a Value> {
    fn walk<'a>(prefix: &str, table: &'a Map<String, Value>, target: &str) -> Option<&'a Value> {
        let mut found = None;
        for (name, value) in table {
            let path = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}.{name}")
            };
            if path == target {
                found = Some(value);
            } else if target
                .strip_prefix(&path)
                .is_some_and(|rest| rest.starts_with('.'))
                && let Some(subtable) = value.as_object()
                && let Some(nested) = walk(&path, subtable, target)
            {
                found = Some(nested);
            }
        }
        found
    }
    walk("", table, target)
}

/// Returns every distinct `state_file` path referenced by `method` and `params`,
/// so the gateway can read all of them on a blocking thread before policy checks.
#[must_use]
pub(crate) fn state_file_paths_from_params(method: &str, params: &Value) -> Vec<String> {
    let mut paths = Vec::new();
    if START_METHODS.contains(&method) || method == RUN_RESUME.name {
        for extracted in extract_start_sources(params) {
            if let ExtractedSource::Value { value, .. } = extracted
                && let Ok(SessionSource::StateFile {
                    path: Some(path), ..
                }) = serde_json::from_value::<SessionSource>(value.clone())
            {
                paths.push(path);
            }
        }
    } else if (method == RUN_NEW_SESSION.name || method == IDENTITY_IMPORT.name)
        && let Some(raw_source) = params.get("source")
        && let Ok(SessionSource::StateFile {
            path: Some(path), ..
        }) = serde_json::from_value::<SessionSource>(raw_source.clone())
    {
        paths.push(path);
    }
    dedup_sorted(paths)
}

/// Extracts cookie and storage origin domains from a plaintext `storageState`
/// JSON document, a CDP cookie JSON array, or a Netscape `cookies.txt` file.
/// Returns `None` for encrypted `session_export` bundles or unparsable input.
#[must_use]
pub(crate) fn extract_domains_from_state_file_text(text: &str) -> Option<Vec<String>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        let mut domains = Vec::new();
        if let Some(cookies) = value.get("cookies").and_then(Value::as_array) {
            for cookie in cookies {
                if let Some(domain) = cookie.get("domain").and_then(Value::as_str) {
                    domains.push(domain.to_owned());
                }
            }
        }
        if let Some(origins) = value.get("origins").and_then(Value::as_array) {
            for origin in origins {
                if let Some(url) = origin.get("origin").and_then(Value::as_str) {
                    match extract_url_host(url) {
                        Some(host) => domains.push(host),
                        None => domains.push(url.to_owned()),
                    }
                }
            }
        }
        if let Some(array) = value.as_array() {
            for cookie in array {
                if let Some(domain) = cookie.get("domain").and_then(Value::as_str) {
                    domains.push(domain.to_owned());
                }
            }
        }
        return (!domains.is_empty()).then_some(domains);
    }

    // Netscape cookies.txt fallback: 7 tab-separated columns where column 0 is
    // the cookie domain.
    let mut domains = Vec::new();
    for line in trimmed.lines() {
        let line = line.trim();
        if line.is_empty() || (line.starts_with('#') && !line.starts_with("#HttpOnly_")) {
            continue;
        }
        let line = line.strip_prefix("#HttpOnly_").unwrap_or(line);
        let mut columns = line.split('\t');
        if let (Some(domain), Some(_), Some(_), Some(_), Some(_), Some(_), Some(_)) = (
            columns.next(),
            columns.next(),
            columns.next(),
            columns.next(),
            columns.next(),
            columns.next(),
            columns.next(),
        ) {
            domains.push(domain.to_owned());
        }
    }
    (!domains.is_empty()).then_some(domains)
}

/// Normalizes a domain name (lowercase, trims whitespace and leading/trailing
/// dots). Rejects empty strings, wildcards (`*`), whitespace, slashes,
/// backslashes, or `@`.
#[must_use]
pub(crate) fn normalize_domain(raw: &str) -> Option<String> {
    let trimmed = raw
        .trim()
        .trim_start_matches('.')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if trimmed.is_empty()
        || trimmed.contains('*')
        || trimmed.contains(char::is_whitespace)
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('@')
    {
        return None;
    }
    Some(trimmed)
}

/// Extracts the normalized host from an `http://` or `https://` URL string
/// using WHATWG URL parsing (`url::Url::parse`), rejecting non-HTTP(S) schemes,
/// handling case-insensitive schemes (`HTTPS://`), and preventing `\` authority
/// smuggling.
#[must_use]
pub(crate) fn extract_url_host(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?;
    let host = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(host);
    normalize_domain(host)
}

/// Whether `target` equals `allowed` or is a strict subdomain of `allowed`.
#[must_use]
pub(crate) fn domain_matches(target: &str, allowed: &str) -> bool {
    target == allowed
        || target
            .strip_suffix(allowed)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

/// Returns `items` sorted and deduplicated.
#[must_use]
pub(crate) fn dedup_sorted(mut items: Vec<String>) -> Vec<String> {
    items.sort_unstable();
    items.dedup();
    items
}
