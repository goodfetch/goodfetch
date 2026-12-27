//! The proxy-or-site rule (spec #577, **(shape)**): who answered a request
//! that went through the Session's proxy. A response is the proxy's when the
//! proxy answers the tunnel's `CONNECT` itself, or when the proxy forwarded
//! the request itself (an `http:` URL sent to an HTTP or HTTPS proxy, not
//! around it by `proxy.bypass`) and the last member of its `Proxy-Status`
//! header (RFC 9209), the member of the intermediary nearest the browser,
//! names an `error`, the error that intermediary met. Any other response is
//! the site's: over a tunnel or a SOCKS proxy only the site and its own
//! intermediaries can write the header. So a site's 403 or 429 stays the
//! site's and a proxy's own refusal never becomes a site's Block cause
//! (ADRs 0053 and 0088). Chromium reports the
//! proxy's answer to a `CONNECT`, a proxy it cannot reach and a SOCKS
//! refusal only as a network error of its own, so a request that failed is
//! the proxy's when its error is one of those, and the site's otherwise.

use crate::net_error::NetError;

/// Who answered a request that went through a proxy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Party {
    /// The proxy itself.
    Proxy,
    /// The site, through the proxy.
    Site,
}

/// What a request through the proxy met.
#[derive(Clone, Copy, Debug)]
pub enum Answer<'a> {
    /// No response: the browser's network error, such as
    /// [`NetError::TunnelRefused`] for a tunnel the proxy refused.
    Failure {
        /// The error.
        error: &'a NetError,
    },
    /// A response, with its `Proxy-Status` header if it carries one.
    Response {
        /// The header's value.
        proxy_status: Option<&'a str>,
        /// Whether the proxy forwarded the request itself: an `http:` URL
        /// sent to an HTTP or HTTPS proxy, which `proxy.bypass` does not
        /// send around it. Only then can the proxy add its own member to
        /// the response; through a tunnel or a SOCKS proxy, the field is
        /// the site's.
        forwarded: bool,
    },
}

impl Answer<'_> {
    /// The error named by the forwarding proxy. A site's own
    /// `Proxy-Status` after a tunnel does not describe the Session's proxy.
    #[must_use]
    pub fn response_error(self) -> Option<String> {
        match self {
            Self::Response {
                proxy_status: Some(field),
                forwarded: true,
            } => proxy_error(field),
            Self::Failure { .. } | Self::Response { .. } => None,
        }
    }
}

/// Who gave `answer`.
pub fn party(answer: Answer<'_>) -> Party {
    match answer {
        Answer::Failure { error } if error.from_the_proxy() => Party::Proxy,
        Answer::Response { .. } if answer.response_error().is_some() => Party::Proxy,
        Answer::Failure { .. } | Answer::Response { .. } => Party::Site,
    }
}

/// The error the last member of a `Proxy-Status` field, the nearest
/// intermediary's, names, such as `destination_ip_prohibited`.
pub fn proxy_error(field: &str) -> Option<String> {
    parameter(nearest(field)?, "error")
}

/// The last member of a `Proxy-Status` field: the intermediary nearest the
/// browser appends its own (RFC 9209).
pub fn nearest(field: &str) -> Option<&str> {
    split_outside_quotes(field, ',').pop()
}

/// A member's intermediary name, its item before any parameter.
pub fn name(member: &str) -> &str {
    split_outside_quotes(member, ';')
        .first()
        .map_or("", |item| item.trim())
}

/// The value of the parameter `name` of one member, unquoted; none when it
/// has none or an empty one.
pub fn parameter(member: &str, name: &str) -> Option<String> {
    split_outside_quotes(member, ';')
        .into_iter()
        .skip(1)
        .find_map(|parameter| {
            let (key, value) = parameter.split_once('=')?;
            (key.trim() == name).then(|| unquoted(value.trim()))
        })
        .filter(|value| !value.is_empty())
}

/// `text` split at each `separator` outside a quoted string.
fn split_outside_quotes(text: &str, separator: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut quoted = false;
    let mut escaped = false;
    for (at, character) in text.char_indices() {
        match character {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            _ if character == separator && !quoted => {
                parts.push(&text[start..at]);
                start = at + character.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(&text[start..]);
    parts
}

/// A token as it is, or a quoted string without its quotes and escapes.
fn unquoted(value: &str) -> String {
    let Some(inner) = value
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    else {
        return value.to_owned();
    };
    let mut text = String::with_capacity(inner.len());
    let mut escaped = false;
    for character in inner.chars() {
        if escaped || character != '\\' {
            text.push(character);
            escaped = false;
        } else {
            escaped = true;
        }
    }
    text
}
