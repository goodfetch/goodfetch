//! `proxy.bypass` read as the browser reads it (Chromium's proxy bypass
//! rules, which Playwright's `bypass` hands it): a URL the rules match goes
//! to its site directly, never through the Session's proxy, so the engine
//! neither counts it against the proxy's limits nor reads its answer as the
//! proxy's. A rule is a host pattern, `*` matching any run of characters
//! and a leading dot read as `*.`, with an optional `scheme://` before it
//! and `:port` after it; an IP range, `address/prefix`; or `<local>`, a
//! name without a dot. `<-loopback>`, which keeps loopback on the proxy,
//! matches nothing.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Pre-compiled `proxy.bypass` rules for a Session (ADR 0140, C5-6): parsed
/// once when the Session opens so per-request checks never split strings,
/// lowercase patterns, or parse CIDR ranges again.
#[derive(Clone, Debug, Default)]
pub(crate) struct BypassRules(Vec<CompiledRule>);

#[derive(Clone, Debug)]
enum CompiledRule {
    Local,
    Ipv4Range {
        network: u32,
        mask: u32,
    },
    Ipv6Range {
        network: u128,
        mask: u128,
    },
    Host {
        scheme: Option<String>,
        port: Option<u16>,
        pattern: String,
    },
}

impl BypassRules {
    /// Parses `bypass` into pre-compiled rules.
    pub(crate) fn parse(bypass: Option<&str>) -> Self {
        let Some(bypass) = bypass else {
            return Self(Vec::new());
        };
        let compiled = rules(bypass).filter_map(CompiledRule::parse).collect();
        Self(compiled)
    }

    /// Whether a request to `url` skips the proxy.
    pub(crate) fn matches(&self, url: &str) -> bool {
        if self.0.is_empty() {
            return false;
        }
        let Ok(parsed) = url::Url::parse(url) else {
            return false;
        };
        self.matches_url(&parsed)
    }

    /// Whether a request to the already-parsed `url` skips the proxy.
    pub(crate) fn matches_url(&self, url: &url::Url) -> bool {
        if self.0.is_empty() {
            return false;
        }
        let Some(host) = host_of(url) else {
            return false;
        };
        let host_ip = match url.host() {
            Some(url::Host::Ipv4(addr)) => Some(IpAddr::V4(addr)),
            Some(url::Host::Ipv6(addr)) => Some(IpAddr::V6(addr)),
            _ => None,
        };
        self.0.iter().any(|rule| rule.matches(url, &host, host_ip))
    }
}

impl CompiledRule {
    fn parse(rule: &str) -> Option<Self> {
        match rule {
            "<-loopback>" => return None,
            "<local>" => return Some(Self::Local),
            _ => {}
        }
        if let Some((network, prefix)) = rule.split_once('/')
            && !rule.contains("://")
        {
            let network = network.trim_start_matches('[').trim_end_matches(']');
            let (Ok(addr), Ok(prefix)) = (network.parse::<IpAddr>(), prefix.parse::<u32>()) else {
                return None;
            };
            return match addr {
                IpAddr::V4(addr) if prefix <= 32 => {
                    let mask = u32::MAX.checked_shl(32 - prefix).unwrap_or(0);
                    Some(Self::Ipv4Range {
                        network: u32::from(addr) & mask,
                        mask,
                    })
                }
                IpAddr::V6(addr) if prefix <= 128 => {
                    let mask = u128::MAX.checked_shl(128 - prefix).unwrap_or(0);
                    Some(Self::Ipv6Range {
                        network: u128::from(addr) & mask,
                        mask,
                    })
                }
                _ => None,
            };
        }
        let (scheme, rest) = match rule.split_once("://") {
            Some((scheme, rest)) => (Some(scheme.to_ascii_lowercase()), rest),
            None => (None, rule),
        };
        let (pattern, port) = split_port(rest);
        let pattern = pattern.to_ascii_lowercase();
        let pattern = if pattern.starts_with('.') {
            format!("*{pattern}")
        } else {
            pattern
        };
        Some(Self::Host {
            scheme,
            port,
            pattern,
        })
    }

    fn matches(&self, url: &url::Url, host: &str, host_ip: Option<IpAddr>) -> bool {
        match self {
            Self::Local => !host.contains(['.', ':']),
            Self::Ipv4Range { network, mask } => match host_ip {
                Some(IpAddr::V4(addr)) => u32::from(addr) & mask == *network,
                _ => host
                    .parse::<Ipv4Addr>()
                    .is_ok_and(|addr| u32::from(addr) & mask == *network),
            },
            Self::Ipv6Range { network, mask } => match host_ip {
                Some(IpAddr::V6(addr)) => u128::from(addr) & mask == *network,
                _ => host
                    .parse::<Ipv6Addr>()
                    .is_ok_and(|addr| u128::from(addr) & mask == *network),
            },
            Self::Host {
                scheme,
                port,
                pattern,
            } => {
                if scheme
                    .as_deref()
                    .is_some_and(|scheme| !scheme.eq_ignore_ascii_case(url.scheme()))
                {
                    return false;
                }
                if let Some(port) = port
                    && url.port_or_known_default() != Some(*port)
                {
                    return false;
                }
                glob(pattern, host)
            }
        }
    }
}

/// Whether a request to `url` skips the proxy under `bypass`, the
/// Session's `proxy.bypass`.
#[cfg(test)]
pub(crate) fn bypassed(bypass: Option<&str>, url: &str) -> bool {
    BypassRules::parse(bypass).matches(url)
}

/// The rules of `bypass`, the Session's `proxy.bypass`, each trimmed: the
/// list split on commas, as Playwright splits it, and on semicolons, as
/// Chromium splits the list it is then handed, so the browser and the
/// engine read the same rules.
pub(crate) fn rules(bypass: &str) -> impl Iterator<Item = &str> {
    bypass
        .split([',', ';'])
        .map(str::trim)
        .filter(|rule| !rule.is_empty())
}

/// `url`'s host, lowercase, an IPv6 address without its brackets.
fn host_of(url: &url::Url) -> Option<String> {
    Some(match url.host()? {
        url::Host::Domain(name) => name.to_ascii_lowercase(),
        url::Host::Ipv4(address) => address.to_string(),
        url::Host::Ipv6(address) => address.to_string(),
    })
}

/// A host pattern and the port after it, if it names one: `[::1]:8080`,
/// `host:8080`, or a pattern alone.
fn split_port(rest: &str) -> (&str, Option<u16>) {
    if let Some(inner) = rest.strip_prefix('[')
        && let Some((address, after)) = inner.split_once(']')
    {
        return (
            address,
            after.strip_prefix(':').and_then(|port| port.parse().ok()),
        );
    }
    match rest.rsplit_once(':') {
        Some((pattern, port)) if !pattern.contains(':') => match port.parse() {
            Ok(port) => (pattern, Some(port)),
            Err(_) => (rest, None),
        },
        _ => (rest, None),
    }
}

/// Whether `text` matches `pattern`, whose `*` matches any run of
/// characters, the empty one included.
fn glob(pattern: &str, text: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let parts: Vec<&str> = parts.collect();
    let Some((last, middle)) = parts.split_last() else {
        return rest.is_empty();
    };
    for part in middle {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.len() >= last.len() && rest.ends_with(last)
}

#[cfg(test)]
mod tests;
