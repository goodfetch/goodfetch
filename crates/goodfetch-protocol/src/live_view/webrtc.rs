//! Live view WebRTC settings and ICE server contracts (ADRs 0031, 0043 and
//! 0130).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::ARRIVED_IN;
use crate::catalog::{Authority, Setting, SettingJson, ValueKind, ValueShape};
use crate::secret_reference::SecretReference;

/// The scheme of a STUN or TURN ICE server URI (RFCs 7064 and 7065).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IceServerScheme {
    /// `stun:` (default port 3478).
    Stun,
    /// `stuns:` (default port 5349).
    Stuns,
    /// `turn:` (default port 3478).
    Turn,
    /// `turns:` (default port 5349).
    Turns,
}

impl IceServerScheme {
    /// Default port for this scheme under RFCs 7064 and 7065.
    #[must_use]
    pub const fn default_port(self) -> u16 {
        match self {
            Self::Stun | Self::Turn => 3478,
            Self::Stuns | Self::Turns => 5349,
        }
    }
}

/// A parsed STUN or TURN URI (`stun:host[:port]`, `turn:host[:port]`, etc.).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParsedIceServerUrl<'a> {
    /// The URI scheme.
    pub scheme: IceServerScheme,
    /// The server host (domain name or IP literal without brackets).
    pub host: &'a str,
    /// Explicit port, or `None` to use [`IceServerScheme::default_port`].
    pub port: Option<u16>,
}

impl ParsedIceServerUrl<'_> {
    /// Explicit port when given, otherwise the scheme's RFC default port.
    #[must_use]
    pub const fn port_or_default(self) -> u16 {
        match self.port {
            Some(port) => port,
            None => self.scheme.default_port(),
        }
    }
}

/// Parses and validates a single STUN/TURN URI (`stun:`, `stuns:`, `turn:`,
/// or `turns:`) per RFCs 7064 and 7065.
///
/// # Errors
///
/// Explains what makes `raw` invalid for `setting_invalid`.
pub fn parse_ice_server_url(raw: &str) -> Result<ParsedIceServerUrl<'_>, String> {
    if raw.is_empty()
        || raw
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
    {
        return Err(format!(
            "ICE server URL `{raw}` must be non-empty and contain no whitespace or control characters"
        ));
    }
    let Some((scheme_raw, rest)) = raw.split_once(':') else {
        return Err(format!(
            "ICE server URL `{raw}` must start with `stun:`, `stuns:`, `turn:`, or `turns:`"
        ));
    };
    let scheme = if scheme_raw.eq_ignore_ascii_case("stun") {
        IceServerScheme::Stun
    } else if scheme_raw.eq_ignore_ascii_case("stuns") {
        IceServerScheme::Stuns
    } else if scheme_raw.eq_ignore_ascii_case("turn") {
        IceServerScheme::Turn
    } else if scheme_raw.eq_ignore_ascii_case("turns") {
        IceServerScheme::Turns
    } else {
        return Err(format!(
            "ICE server URL `{raw}` has unsupported scheme `{scheme_raw}`; expected `stun:`, `stuns:`, `turn:`, or `turns:`"
        ));
    };
    if rest.starts_with("//") {
        return Err(format!(
            "ICE server URL `{raw}` must omit `//` after the scheme (for example `stun:stun.example.com:3478`)"
        ));
    }
    let host_port = match rest.split_once('?') {
        Some((hp, query)) if !query.is_empty() => hp,
        Some(_) => {
            return Err(format!(
                "ICE server URL `{raw}` has an empty `?` query suffix"
            ));
        }
        None => rest,
    };
    if host_port.contains('/') || host_port.contains('@') {
        return Err(format!(
            "ICE server URL `{raw}` must contain only `host[:port]` (and optional `?transport=...`)"
        ));
    }
    let (host, port) = parse_host_port(raw, host_port)?;
    Ok(ParsedIceServerUrl { scheme, host, port })
}

fn parse_host_port<'a>(raw: &str, host_port: &'a str) -> Result<(&'a str, Option<u16>), String> {
    if let Some(after_open) = host_port.strip_prefix('[') {
        let Some((ipv6, tail)) = after_open.split_once(']') else {
            return Err(format!(
                "ICE server URL `{raw}` has an unclosed `[` around its IPv6 address"
            ));
        };
        if ipv6.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(format!(
                "ICE server URL `{raw}` has an invalid IPv6 address `{ipv6}`"
            ));
        }
        if tail.is_empty() {
            return Ok((ipv6, None));
        }
        let Some(port_str) = tail.strip_prefix(':') else {
            return Err(format!(
                "ICE server URL `{raw}` has unexpected text after `]`: `{tail}`"
            ));
        };
        let port = parse_port(raw, port_str)?;
        return Ok((ipv6, Some(port)));
    }
    let (host, port) = match host_port.rsplit_once(':') {
        Some((host, port_str)) => (host, Some(parse_port(raw, port_str)?)),
        None => (host_port, None),
    };
    if host.is_empty() || host.contains(':') {
        return Err(format!(
            "ICE server URL `{raw}` must name a non-empty host (wrap IPv6 literals in `[...]`)"
        ));
    }
    Ok((host, port))
}

fn parse_port(raw: &str, port_str: &str) -> Result<u16, String> {
    match port_str.parse::<u16>() {
        Ok(port) if port > 0 => Ok(port),
        _ => Err(format!(
            "ICE server URL `{raw}` has invalid port `{port_str}` (expected 1..=65535)"
        )),
    }
}

/// One ICE server entry in `live_view.webrtc.ice_servers` (ADRs 0031, 0043
/// and 0130).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LiveViewIceServer {
    /// One or more STUN or TURN URIs (`stun:`, `stuns:`, `turn:`, or
    /// `turns:`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub urls: Vec<String>,
    /// Optional TURN username.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub username: Option<String>,
    /// Optional TURN credential, as a Secret reference (`env:`, `keychain:`,
    /// `op://`, `caller:`), never a raw secret value (ADR 0015).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub credential: Option<String>,
}

impl SettingJson for LiveViewIceServer {
    fn into_setting_json(self) -> Value {
        serde_json::to_value(self).expect("invariant: LiveViewIceServer always serializes as JSON")
    }
}

fn check_ice_server(value: &Value) -> Result<(), String> {
    let entry: LiveViewIceServer = serde_json::from_value(value.clone()).map_err(|error| {
        format!(
            "expected an ICE server `{{ urls, username?, credential? }}` with `urls` a non-empty list of STUN/TURN URIs: {error}"
        )
    })?;
    if entry.urls.is_empty() {
        return Err("ICE server `urls` must list at least one STUN or TURN URI".to_owned());
    }
    for url in &entry.urls {
        parse_ice_server_url(url)?;
    }
    if let Some(username) = &entry.username
        && username.trim().is_empty()
    {
        return Err("ICE server `username` must not be empty when set".to_owned());
    }
    if let Some(credential) = &entry.credential {
        SecretReference::parse(credential).map_err(|error| {
            format!(
                "ICE server `credential` must be a Secret reference such as `env:TURN_SECRET`: {error}; a raw value is never taken in its place"
            )
        })?;
    }
    Ok(())
}

/// The shape of one entry in `live_view.webrtc.ice_servers`.
pub const LIVE_VIEW_ICE_SERVER_SHAPE: ValueShape = ValueShape {
    name: "LiveViewIceServer",
    check: check_ice_server,
    schema: ValueShape::inline_schema::<LiveViewIceServer>,
    examples: || {
        vec![
            json!({ "urls": ["stun:stun.example.com:3478"] }),
            json!({
                "urls": ["turns:turn.example.com:5349?transport=tcp"],
                "username": "live-view",
                "credential": "env:TURN_CREDENTIAL",
            }),
        ]
    },
};

const ICE_SERVER_KIND: ValueKind = ValueKind::Shape(&LIVE_VIEW_ICE_SERVER_SHAPE);

fn no_ice_servers() -> Value {
    json!([])
}

/// `live_view.webrtc.ice_servers` (ADRs 0031, 0043 and 0130).
pub const WEBRTC_ICE_SERVERS: Setting = Setting {
    name: "live_view.webrtc.ice_servers",
    description: "STUN and TURN servers for a Daemon's Live view WebRTC peers: empty by default, so WebRTC uses host candidates only and makes no external network connection unless configured (ADR 0043). Each entry lists `urls` (`stun:`, `stuns:`, `turn:`, or `turns:` URIs) and optional `username` and `credential` (a Secret reference, never a raw secret). Set in user configuration or an Operator policy only.",
    kind: ValueKind::List(&ICE_SERVER_KIND),
    default: no_ice_servers,
    clearable: false,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use serde_json::{Value, json};

    use super::{IceServerScheme, ParsedIceServerUrl, WEBRTC_ICE_SERVERS, parse_ice_server_url};

    /// Covers: `setting:live_view.webrtc.ice_servers`
    #[test]
    fn default_is_empty_and_accepted() {
        let default = (WEBRTC_ICE_SERVERS.default)();
        assert_eq!(default, json!([]));
        assert!(WEBRTC_ICE_SERVERS.kind.check(&default).is_ok());
    }

    #[test]
    fn accepts_stun_and_turn_entries_with_secret_reference_credential() {
        let value = json!([
            { "urls": ["stun:stun.example.com:3478", "stun:[::1]:3478"] },
            {
                "urls": ["turns:turn.example.com:5349?transport=tcp"],
                "username": "viewer",
                "credential": "env:TURN_SECRET",
            }
        ]);
        assert!(WEBRTC_ICE_SERVERS.kind.check(&value).is_ok());
    }

    /// Covers: `setting:live_view.webrtc.ice_servers`
    #[rstest]
    #[case::empty_urls(json!([{ "urls": [] }]))]
    #[case::http_scheme(json!([{ "urls": ["https://example.com"] }]))]
    #[case::double_slash(json!([{ "urls": ["stun://stun.example.com:3478"] }]))]
    #[case::zero_port(json!([{ "urls": ["stun:stun.example.com:0"] }]))]
    #[case::raw_credential(json!([{ "urls": ["turn:turn.example.com"], "credential": "plaintext-secret" }]))]
    #[case::blank_username(json!([{ "urls": ["turn:turn.example.com"], "username": "  " }]))]
    #[case::unknown_field(json!([{ "urls": ["stun:stun.example.com"], "extra": true }]))]
    fn rejects_empty_urls_bad_schemes_and_raw_credentials(#[case] bad: Value) {
        assert!(
            WEBRTC_ICE_SERVERS.kind.check(&bad).is_err(),
            "expected {bad} to be rejected"
        );
    }

    #[test]
    fn parses_host_port_and_default_ports() {
        assert_eq!(
            parse_ice_server_url("stun:127.0.0.1:19302").unwrap(),
            ParsedIceServerUrl {
                scheme: IceServerScheme::Stun,
                host: "127.0.0.1",
                port: Some(19302),
            }
        );
        let stuns = parse_ice_server_url("stuns:[::1]").unwrap();
        assert_eq!(stuns.scheme, IceServerScheme::Stuns);
        assert_eq!(stuns.host, "::1");
        assert_eq!(stuns.port, None);
        assert_eq!(stuns.port_or_default(), 5349);
    }
}
