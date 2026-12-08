//! `Content-Signal` (Cloudflare Content Signals Policy) and `Content-Usage`
//! (`draft-ietf-aipref-attach-05`) directive types, strict RFC 9651 key
//! validation, and path-specificity evaluation for `robots.txt` groups.

use super::{Group, pattern_octets, target_octets, wildcard_match};

/// The value of a `Content-Signal` directive entry (Cloudflare's Content
/// Signals Policy): `yes`, `no`, or a non-boolean lowercase enum token
/// (such as `immediate`, `reference`, or `full` for `use=...`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContentSignalValue {
    /// `yes`.
    Yes,
    /// `no`.
    No,
    /// A non-boolean lowercase enum token (e.g. `immediate`, `reference`, `full`).
    Token(String),
}

/// One `Content-Usage` line inside a `User-agent` group
/// (`draft-ietf-aipref-attach-05`): an optional path pattern (matching as a
/// robots.txt rule's pattern does) and its validated RFC 9651 lowercase
/// key/value preferences (`true` for `y`, `false` for `n`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContentUsageRule {
    /// The optional path pattern as written (`None` for group-wide rules).
    pattern: Option<String>,
    /// The pattern as compared: percent-encoded, `*` its wildcard (empty when
    /// `pattern` is `None`).
    octets: Vec<u8>,
    /// Whether a final `$` anchors `pattern` at the target's end.
    anchored: bool,
    /// Valid `(key, allowed)` pairs from this line, last valid entry winning
    /// per repeated key.
    preferences: Vec<(String, bool)>,
    /// Its line, from 1.
    line: usize,
}

impl ContentUsageRule {
    /// Its optional path pattern, as written (`None` when group-wide).
    pub fn pattern(&self) -> Option<&str> {
        self.pattern.as_deref()
    }

    /// Its valid RFC 9651 `(key, allowed)` preferences (`true` for `y`,
    /// `false` for `n`).
    pub fn preferences(&self) -> &[(String, bool)] {
        &self.preferences
    }

    /// Its line, from 1.
    pub fn line(&self) -> usize {
        self.line
    }

    /// Whether this rule applies to `target` (a URL's path and query as
    /// [`super::target`] gives them).
    pub fn matches_target(&self, target: &str) -> bool {
        self.matches_octets(&target_octets(target))
    }

    /// Whether this rule matches `target`, already encoded by `target_octets`.
    fn matches_octets(&self, target: &[u8]) -> bool {
        if self.pattern.is_none() {
            return true;
        }
        wildcard_match(&self.octets, self.anchored, target)
    }

    /// Its path specificity, comparable to RFC 9309 rule length (`0` when
    /// group-wide).
    pub fn specificity(&self) -> usize {
        if self.pattern.is_none() {
            0
        } else {
            self.octets.len() + usize::from(self.anchored)
        }
    }
}

/// The signals of a `Content-Signal` line's `value`: each `name=yes`,
/// `name=no`, or `name=<lowercase-token>`, its name in lowercase; any other
/// member says nothing.
pub(super) fn content_signals(
    value: &str,
) -> impl Iterator<Item = (String, ContentSignalValue)> + '_ {
    value.split(',').filter_map(|member| {
        let (name, preference) = member.split_once('=')?;
        let name = name.trim().to_ascii_lowercase();
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
        {
            return None;
        }
        let preference = preference.trim();
        let parsed = if preference.eq_ignore_ascii_case("yes") {
            ContentSignalValue::Yes
        } else if preference.eq_ignore_ascii_case("no") {
            ContentSignalValue::No
        } else if is_lowercase_enum_token(preference) {
            ContentSignalValue::Token(preference.to_owned())
        } else {
            return None;
        };
        Some((name, parsed))
    })
}

/// Whether `value` is a non-boolean lowercase enum token (`[a-z][a-z0-9_-]*`).
fn is_lowercase_enum_token(value: &str) -> bool {
    let mut bytes = value.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    first.is_ascii_lowercase()
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

/// Whether `key` is a valid RFC 9651 §3.1.2 lowercase dictionary key:
/// `( lcalpha / "*" ) *( lcalpha / DIGIT / "_" / "-" / "." / "*" )`.
pub fn is_rfc9651_key(key: &str) -> bool {
    let mut bytes = key.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_lowercase() || first == b'*')
        && bytes.all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-' | b'.' | b'*')
        })
}

/// Parses an RFC 9651 `Content-Usage` dictionary (`key=y` / `key=n` members),
/// strictly validating keys against [`is_rfc9651_key`] and keeping the last
/// valid entry per repeated key.
pub fn parse_content_usage_dictionary(value: &str) -> Vec<(String, bool)> {
    let mut preferences: Vec<(String, bool)> = Vec::new();
    for member in value.split(',') {
        let Some((category, preference)) = member.split_once('=') else {
            continue;
        };
        let category = category.trim();
        if !is_rfc9651_key(category) {
            continue;
        }
        let raw_value = preference.split(';').next().unwrap_or_default().trim();
        let allowed = match raw_value {
            "y" => true,
            "n" => false,
            _ => continue,
        };
        if let Some(existing) = preferences.iter_mut().find(|(key, _)| key == category) {
            existing.1 = allowed;
        } else {
            preferences.push((category.to_owned(), allowed));
        }
    }
    preferences
}

/// Parses one `Content-Usage:` line's `value` (`aipref-attach-05`): either a
/// group-wide dictionary or `<path> <dictionary>` where `<path>` starts with
/// `/`. Returns `None` if no valid RFC 9651 preference entries exist.
pub(super) fn parse_content_usage_rule(value: &str, line: usize) -> Option<ContentUsageRule> {
    let (pattern, dict) = if value.starts_with('/') {
        let split = value.find([' ', '\t'])?;
        let path = &value[..split];
        let rest = value[split..].trim_start_matches([' ', '\t']);
        (Some(path), rest)
    } else {
        (None, value)
    };
    let preferences = parse_content_usage_dictionary(dict);
    if preferences.is_empty() {
        return None;
    }
    let (octets, anchored) = match pattern {
        Some(path) => pattern_octets(path),
        None => (Vec::new(), false),
    };
    Some(ContentUsageRule {
        pattern: pattern.map(str::to_owned),
        octets,
        anchored,
        preferences,
        line,
    })
}

/// Effective `Content-Usage` preferences declared by `groups` for `target` (as
/// [`super::target`] gives it): matching rules are combined from least specific
/// (group-wide) to most specific (longest path pattern), with later rules in
/// file order winning ties on the same specificity, and the last valid value
/// winning per repeated key.
pub fn content_usage_for<'a>(
    groups: impl IntoIterator<Item = &'a Group>,
    target: &str,
) -> Vec<(String, bool)> {
    let encoded_target = target_octets(target);
    let mut matching: Vec<&ContentUsageRule> = Vec::new();
    let mut ordered: Vec<&Group> = groups.into_iter().collect();
    ordered.sort_by_key(|group| group.line());
    for group in ordered {
        for rule in group.content_usage() {
            if rule.matches_octets(&encoded_target) {
                matching.push(rule);
            }
        }
    }
    matching.sort_by_key(|rule| rule.specificity());
    let mut combined: Vec<(String, bool)> = Vec::new();
    for rule in matching {
        for (key, allowed) in rule.preferences() {
            if let Some(existing) = combined.iter_mut().find(|(k, _)| k == key) {
                existing.1 = *allowed;
            } else {
                combined.push((key.clone(), *allowed));
            }
        }
    }
    combined
}
