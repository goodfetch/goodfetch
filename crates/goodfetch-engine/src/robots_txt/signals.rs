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
///
/// Well-formed RFC 9651 dictionaries are parsed through
/// [`sfv::visitor::DictionaryVisitor`] so quoted strings, escape sequences,
/// inner lists, byte sequences, and parameters never split members on embedded
/// commas or semicolons. When a line mixes non-RFC-9651 members (such as
/// uppercase keys like `Train-AI=y`) beside valid lowercase members, a
/// structured-value-aware fallback recovers valid lowercase entries without
/// allowing embedded delimiters to inject preferences.
pub fn parse_content_usage_dictionary(value: &str) -> Vec<(String, bool)> {
    // Strip HTTP OWS (SP / HTAB, RFC 9110 §5.6.3) so `sfv::Parser` accepts
    // valid RFC 9651 dictionaries padded with leading/trailing tabs.
    let trimmed = value.trim_matches([' ', '\t']);
    if let Ok(preferences) =
        sfv::Parser::new(trimmed).parse_dictionary_with_visitor(ContentUsageVisitor::default())
    {
        return preferences;
    }
    parse_content_usage_dictionary_lenient(trimmed)
}

#[derive(Default)]
struct ContentUsageVisitor {
    preferences: Vec<(String, bool)>,
}

struct ContentUsageEntryVisitor<'a, 'de> {
    preferences: &'a mut Vec<(String, bool)>,
    key: &'de sfv::KeyRef,
}

impl<'de> sfv::visitor::DictionaryVisitor<'de> for ContentUsageVisitor {
    type Out = Vec<(String, bool)>;
    type Error = std::convert::Infallible;

    fn entry(
        &mut self,
        key: &'de sfv::KeyRef,
    ) -> Result<impl sfv::visitor::EntryVisitor<'de>, Self::Error> {
        Ok(ContentUsageEntryVisitor {
            preferences: &mut self.preferences,
            key,
        })
    }

    fn finish(self) -> Result<Self::Out, Self::Error> {
        Ok(self.preferences)
    }
}

impl<'de> sfv::visitor::EntryVisitor<'de> for ContentUsageEntryVisitor<'_, 'de> {
    type Error = std::convert::Infallible;

    fn item(self) -> Result<impl sfv::visitor::ItemVisitor<'de>, Self::Error> {
        Ok(move |bare_item: sfv::BareItemFromInput<'de>| {
            if let sfv::BareItemFromInput::Token(token) = bare_item
                && let Some(allowed) = parse_content_usage_token(token.as_str())
            {
                record_content_usage_preference(self.preferences, self.key.as_str(), allowed);
            }
            Ok::<_, std::convert::Infallible>(sfv::visitor::Ignored)
        })
    }

    fn inner_list(self) -> Result<impl sfv::visitor::InnerListVisitor<'de>, Self::Error> {
        Ok(sfv::visitor::Ignored)
    }
}

fn parse_content_usage_token(token: &str) -> Option<bool> {
    match token {
        "y" => Some(true),
        "n" => Some(false),
        _ => None,
    }
}

fn record_content_usage_preference(
    preferences: &mut Vec<(String, bool)>,
    category: &str,
    allowed: bool,
) {
    if let Some(existing) = preferences.iter_mut().find(|(key, _)| key == category) {
        existing.1 = allowed;
    } else {
        preferences.push((category.to_owned(), allowed));
    }
}

fn parse_content_usage_dictionary_lenient(mut rest: &str) -> Vec<(String, bool)> {
    let mut preferences = Vec::new();
    loop {
        let member = if let Some(comma) = find_top_level_byte(rest, b',', false) {
            let head = &rest[..comma];
            rest = &rest[comma + 1..];
            head
        } else {
            let tail = rest;
            rest = "";
            tail
        };
        if let Some((category, preference)) = member.split_once('=') {
            let category = category.trim();
            if is_rfc9651_key(category) {
                let raw_value = match find_top_level_byte(preference, b';', true) {
                    Some(semi) => &preference[..semi],
                    None => preference,
                }
                .trim();
                if let Some(allowed) = parse_content_usage_token(raw_value) {
                    record_content_usage_preference(&mut preferences, category, allowed);
                }
            }
        }
        if rest.is_empty() {
            break;
        }
    }
    preferences
}

/// Finds the first occurrence of `target` outside RFC 9651 quoted strings
/// (honoring `\` escapes), RFC 9651 §3.3.8 display strings (`%"..."`, where
/// `\` is literal), parenthesized inner lists, and valid `:base64:` byte
/// sequences.
fn find_top_level_byte(value: &str, target: u8, value_start: bool) -> Option<usize> {
    let bytes = value.as_bytes();
    let mut in_string = false;
    let mut in_display_string = false;
    let mut escaped = false;
    let mut in_byte_seq = false;
    let mut paren_depth: usize = 0;

    for (index, &byte) in bytes.iter().enumerate() {
        if in_display_string {
            if byte == b'"' {
                in_display_string = false;
            }
            continue;
        }
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        if in_byte_seq {
            if byte == b':' {
                in_byte_seq = false;
            }
            continue;
        }
        match byte {
            b'"' if index > 0 && bytes[index - 1] == b'%' => in_display_string = true,
            b'"' => in_string = true,
            b':' if ((index == 0 && value_start)
                || (index > 0 && matches!(bytes[index - 1], b'=' | b'(' | b' ' | b'\t')))
                && has_valid_byte_sequence_end(&bytes[index + 1..]) =>
            {
                in_byte_seq = true;
            }
            b'(' => paren_depth = paren_depth.saturating_add(1),
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b if b == target && paren_depth == 0 => return Some(index),
            _ => {}
        }
    }
    None
}

/// Whether `rest` (the bytes strictly after an opening `:`) contains a closing
/// `:` preceded exclusively by valid RFC 9651 §3.3.5 base64 octets.
fn has_valid_byte_sequence_end(rest: &[u8]) -> bool {
    let Some(end) = rest.iter().position(|&b| b == b':') else {
        return false;
    };
    rest[..end]
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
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
