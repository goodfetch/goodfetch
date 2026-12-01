//! Retries written in test sources and in the configurations beside them:
//! Vitest's `retry` and Playwright's `retries` (its `test.describe.configure`
//! included), pytest's `flaky` marker, and a rerun plugin in `uv.lock`.

use std::path::Path;

use anyhow::{Context as _, Result};
use serde::Deserialize;

use super::File;
use crate::check::Finding;

const LOCKFILE: &str = "uv.lock";

/// pytest plugins that run a failed test again.
const RERUN_PLUGINS: [&str; 3] = ["pytest-rerunfailures", "flaky", "pytest-retry"];

/// Vitest's option, then Playwright's.
const RETRY_OPTIONS: [&str; 2] = ["retry", "retries"];

/// Foxhound's crawl settings, as the formatter writes them: they retry a
/// crawl's request, not the test. Each matches the whole object, so a runner's
/// own key beside it (Vitest's `count`) is still found.
const CRAWL_HANDLER_FAILED_SETTING: &str = "retry: { handlerFailed: true }";
const CRAWL_MAX_SETTING_PREFIX: &str = "retry: { max: ";

#[derive(Deserialize)]
struct Lockfile {
    #[serde(rename = "package", default)]
    packages: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    name: String,
}

pub(super) fn check_lockfile(root: &Path) -> Result<Vec<Finding>> {
    let path = root.join(LOCKFILE);
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let lockfile: Lockfile =
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    Ok(lockfile
        .packages
        .iter()
        .filter(|package| RERUN_PLUGINS.contains(&package.name.as_str()))
        .map(|package| {
            Finding::new(
                "retry-plugin",
                LOCKFILE,
                format!("`{}` reruns failed tests (ADR 0064)", package.name),
            )
        })
        .collect())
}

/// An object property `retry` or `retries` whose value is anything but `0`
/// or Foxhound's crawl setting.
pub(super) fn check_javascript(file: &File, findings: &mut Vec<Finding>) {
    for line in file.text.lines() {
        let code = line.split("//").next().unwrap_or(line);
        let code = strip_crawl_retry_settings(code);
        for option in RETRY_OPTIONS {
            if let Some(value) = property_value(&code, option)
                && value != "0"
            {
                findings.push(Finding::new(
                    "retry-setting",
                    &file.path,
                    format!("`{option}: {value}` retries a failed test (ADR 0064)"),
                ));
            }
        }
    }
}

/// Removes Foxhound's single-key crawl retry settings (`retry: { handlerFailed: true }`
/// and `retry: { max: <ident-or-int> }`), leaving any multi-key object intact so
/// Vitest's `retry` options (such as `count`) are still reported.
fn strip_crawl_retry_settings(code: &str) -> String {
    let without_handler_failed = code.replace(CRAWL_HANDLER_FAILED_SETTING, "");
    strip_crawl_max_setting(&without_handler_failed)
}

fn strip_crawl_max_setting(code: &str) -> String {
    let mut out = String::with_capacity(code.len());
    let mut rest = code;
    while let Some(start) = rest.find(CRAWL_MAX_SETTING_PREFIX) {
        let after_prefix = &rest[start + CRAWL_MAX_SETTING_PREFIX.len()..];
        if let Some(close) = after_prefix.find('}')
            && is_ident_or_int(after_prefix[..close].trim())
        {
            out.push_str(&rest[..start]);
            rest = &after_prefix[close + 1..];
            continue;
        }
        let advance = start + CRAWL_MAX_SETTING_PREFIX.len();
        out.push_str(&rest[..advance]);
        rest = &rest[advance..];
    }
    out.push_str(rest);
    out
}

fn is_ident_or_int(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if first.is_ascii_digit() {
        chars.all(|c| c.is_ascii_digit())
    } else if first.is_ascii_alphabetic() || matches!(first, '_' | '$') {
        chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '$'))
    } else {
        false
    }
}

/// The value of `<name>: <value>` in a line of code, the name standing alone
/// (quoted or not) and the value running to the next `,`, `}` or line end.
fn property_value<'a>(code: &'a str, name: &str) -> Option<&'a str> {
    let mut from = 0;
    while let Some(found) = code[from..].find(name) {
        let start = from + found;
        let end = start + name.len();
        from = end;
        let before = code[..start].chars().next_back();
        if before.is_some_and(|character| {
            character.is_alphanumeric() || matches!(character, '_' | '$' | '.')
        }) {
            continue;
        }
        let after = code[end..].trim_start_matches(['"', '\'']).trim_start();
        let Some(value) = after.strip_prefix(':') else {
            continue;
        };
        let value = value.split([',', '}']).next().unwrap_or(value).trim();
        return Some(value);
    }
    None
}

/// A `RetryOnFailure` result in a typ or web-test expectation (ADR 0074).
pub(super) fn check_expectations(file: &File, findings: &mut Vec<Finding>) {
    for line in file.text.lines() {
        if super::commands::words(line)
            .iter()
            .any(|word| word == "RetryOnFailure")
        {
            findings.push(Finding::new(
                "retry-expectation",
                &file.path,
                format!("`{}` retries a failed test (ADR 0074)", line.trim()),
            ));
        }
    }
}

/// pytest's `flaky` marker, and the `flaky` plugin's decorator.
pub(super) fn check_python(file: &File, findings: &mut Vec<Finding>) {
    for line in file.text.lines() {
        let code = line.split('#').next().unwrap_or(line).trim();
        if code.contains("mark.flaky") || code.starts_with("@flaky") {
            findings.push(Finding::new(
                "flaky-marker",
                &file.path,
                format!("`{code}` reruns a failed test (ADR 0064)"),
            ));
        }
    }
}
