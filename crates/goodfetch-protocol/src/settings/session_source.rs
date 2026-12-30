//! `session.source`'s tagged union (ADRs 0056 and 0092), defined once: where
//! a Session's login comes from, exactly one kind, named by `kind`. Left
//! unset, or `null`, a Session opens fresh. Each kind's `domains` are
//! registrable domains. `client_browser` is `run.borrow()`'s and never
//! written here. The engine serves each kind once the ticket of that kind
//! builds its reader; until then, a Session opening from it raises
//! `capability_unavailable` naming the kind.

use std::collections::BTreeMap;
use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::catalog::ValueShape;
use crate::secret_reference::SecretReference;

/// The closed list of `session.source` `kind` values (ADR 0056).
pub const SESSION_SOURCE_KINDS: &[&str] = &[
    "saved_identity",
    "state_file",
    "cookie_header",
    "profile_directory",
    "installed_browser",
    "running_browser",
    "cdp_url",
];

/// A browser family, as ADR 0056 names them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BrowserName {
    /// Google Chrome.
    Chrome,
    /// Microsoft Edge.
    Edge,
    /// Brave.
    Brave,
    /// Chromium.
    Chromium,
    /// Firefox.
    Firefox,
    /// Safari.
    Safari,
}

impl BrowserName {
    /// The browser's spelling in `session.source` and Group placement keys.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Chrome => "chrome",
            Self::Edge => "edge",
            Self::Brave => "brave",
            Self::Chromium => "chromium",
            Self::Firefox => "firefox",
            Self::Safari => "safari",
        }
    }
}

/// The format of a `state_file`, detected when left out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StateFileFormat {
    /// Playwright's `storageState`.
    StorageState,
    /// A Netscape `cookies.txt`.
    CookiesTxt,
    /// A CDP `Network.Cookie` array.
    CdpCookies,
    /// A session export bundle, opened with `key` (ADR 0015).
    SessionExport,
}

/// Placeholder substituted for raw `cookie_header` secrets in `Debug` output
/// and settings explanations (STYLE.md; ADRs 0056 and 0092).
const REDACTED_COOKIE_HEADER: &str = "[REDACTED]";

/// Where a Session's login comes from (ADR 0056): exactly one kind.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SessionSource {
    /// A Saved identity, by its name.
    SavedIdentity {
        /// Its name.
        #[schemars(extend("arrived_in" = "0.1"))]
        name: String,
    },
    /// A file of cookies and storage, read on the program's machine or
    /// uploaded over the connection.
    StateFile {
        /// The file's path on a single-user engine's machine. Mutually
        /// exclusive with `upload`; refused on a Daemon with accounts.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        path: Option<String>,
        /// The state file's uploaded contents, required on a Daemon with
        /// accounts instead of `path`. Mutually exclusive with `path`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        upload: Option<String>,
        /// Its format, detected when left out.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        format: Option<StateFileFormat>,
        /// The Secret reference that opens a session export bundle: its
        /// age identity or its passphrase, never the value itself.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        key: Option<String>,
        /// The registrable domains its navigation is bound to.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        domains: Option<Vec<String>>,
    },
    /// A `Cookie` header's cookies, for one domain.
    CookieHeader {
        /// The header's value.
        #[schemars(extend("arrived_in" = "0.1"))]
        header: String,
        /// Its domain.
        #[schemars(extend("arrived_in" = "0.1"))]
        domain: String,
    },
    /// A Profile directory, used in place.
    ProfileDirectory {
        /// The directory.
        #[schemars(extend("arrived_in" = "0.1"))]
        path: String,
        /// Its browser family.
        #[schemars(extend("arrived_in" = "0.1"))]
        browser: BrowserName,
        /// A Chromium-family profile within it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        chromium_profile: Option<String>,
        /// The registrable domains its navigation is bound to.
        #[schemars(extend("arrived_in" = "0.1"))]
        domains: Vec<String>,
    },
    /// The data of a browser the person installed, read once.
    InstalledBrowser {
        /// Its browser family.
        #[schemars(extend("arrived_in" = "0.1"))]
        browser: BrowserName,
        /// A Chromium-family profile of it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        chromium_profile: Option<String>,
        /// The registrable domains its data is read for.
        #[schemars(extend("arrived_in" = "0.1"))]
        domains: Vec<String>,
        /// Optional non-default user data directory for the installed browser;
        /// when omitted, resolves the OS default user data directory.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        path: Option<String>,
        /// Optional explicit path to that installed browser's executable;
        /// when omitted, discovers the browser on standard OS install paths.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        executable: Option<String>,
    },
    /// A browser the person runs, reached through its consented connection.
    RunningBrowser {
        /// Its browser family.
        #[schemars(extend("arrived_in" = "0.1"))]
        browser: BrowserName,
        /// The registrable domains its navigation is bound to.
        #[schemars(extend("arrived_in" = "0.1"))]
        domains: Vec<String>,
        /// Optional user data directory holding `DevToolsActivePort`; when
        /// omitted, resolves the OS default user data directory for `browser`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        path: Option<String>,
    },
    /// A browser at a CDP address (ADR 0115).
    CdpUrl {
        /// The address.
        #[schemars(extend("arrived_in" = "0.1"))]
        url: String,
        /// Headers its connection sends, each value a Secret reference.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        headers: Option<BTreeMap<String, String>>,
        /// The registrable domains its navigation is bound to.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        domains: Option<Vec<String>>,
        /// Whether nothing else drives the browser (ADR 0114).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("arrived_in" = "0.1"))]
        exclusive: Option<bool>,
    },
}

impl fmt::Debug for SessionSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SavedIdentity { name } => formatter
                .debug_struct("SavedIdentity")
                .field("name", name)
                .finish(),
            Self::StateFile {
                path,
                upload,
                format,
                key,
                domains,
            } => formatter
                .debug_struct("StateFile")
                .field("path", path)
                .field("upload", &upload.as_ref().map(|_| REDACTED_COOKIE_HEADER))
                .field("format", format)
                .field("key", key)
                .field("domains", domains)
                .finish(),
            Self::CookieHeader { header: _, domain } => formatter
                .debug_struct("CookieHeader")
                .field("header", &REDACTED_COOKIE_HEADER)
                .field("domain", domain)
                .finish(),
            Self::ProfileDirectory {
                path,
                browser,
                chromium_profile,
                domains,
            } => formatter
                .debug_struct("ProfileDirectory")
                .field("path", path)
                .field("browser", browser)
                .field("chromium_profile", chromium_profile)
                .field("domains", domains)
                .finish(),
            Self::InstalledBrowser {
                browser,
                chromium_profile,
                domains,
                path,
                executable,
            } => formatter
                .debug_struct("InstalledBrowser")
                .field("browser", browser)
                .field("chromium_profile", chromium_profile)
                .field("domains", domains)
                .field("path", path)
                .field("executable", executable)
                .finish(),
            Self::RunningBrowser {
                browser,
                domains,
                path,
            } => formatter
                .debug_struct("RunningBrowser")
                .field("browser", browser)
                .field("domains", domains)
                .field("path", path)
                .finish(),
            Self::CdpUrl {
                url,
                headers,
                domains,
                exclusive,
            } => formatter
                .debug_struct("CdpUrl")
                .field("url", url)
                .field("headers", headers)
                .field("domains", domains)
                .field("exclusive", exclusive)
                .finish(),
        }
    }
}

impl crate::catalog::SettingJson for SessionSource {
    fn into_setting_json(self) -> serde_json::Value {
        crate::catalog::shape_json(self)
    }
}

impl SessionSource {
    /// Its kind's name, as `kind` writes it.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::SavedIdentity { .. } => "saved_identity",
            Self::StateFile { .. } => "state_file",
            Self::CookieHeader { .. } => "cookie_header",
            Self::ProfileDirectory { .. } => "profile_directory",
            Self::InstalledBrowser { .. } => "installed_browser",
            Self::RunningBrowser { .. } => "running_browser",
            Self::CdpUrl { .. } => "cdp_url",
        }
    }

    /// Whether a `session.source` `kind` carries another browser's identity
    /// (an imported login or a Profile directory used in place), fixing
    /// `browser.locale` and `browser.timezone_id` (ADRs 0021, 0056 and 0083).
    #[must_use]
    pub fn kind_carries_an_identity(kind: &str) -> bool {
        matches!(
            kind,
            "state_file" | "cookie_header" | "installed_browser" | "profile_directory"
        )
    }

    /// Whether this source carries another browser's identity: an import,
    /// or a Profile directory used in place.
    #[must_use]
    pub fn carries_an_identity(&self) -> bool {
        Self::kind_carries_an_identity(self.kind())
    }

    /// Whether a `session.source` `kind` borrows a browser the person runs
    /// (`running_browser` or `cdp_url`), which keeps its own identity,
    /// window and device settings (ADRs 0056 and 0083).
    #[must_use]
    pub fn kind_is_borrowed(kind: &str) -> bool {
        matches!(kind, "running_browser" | "cdp_url")
    }

    /// Whether this source borrows a browser the person runs.
    #[must_use]
    pub fn is_borrowed(&self) -> bool {
        Self::kind_is_borrowed(self.kind())
    }

    /// Whether a Session pool never rotates, retires, or escalates a Session
    /// opened from this source: a Profile directory used in place or a
    /// Borrowed browser (ADR 0056).
    #[must_use]
    pub const fn is_exempt_from_pool_rotation(&self) -> bool {
        matches!(
            self,
            Self::ProfileDirectory { .. } | Self::RunningBrowser { .. } | Self::CdpUrl { .. }
        )
    }

    /// Whether this source kind reads from the engine's own machine unless
    /// served by a Browser host (ADR 0056): off by default on a Daemon with
    /// accounts unless Operator policy allows it or a Browser host serves it.
    #[must_use]
    pub const fn reads_on_daemon_machine(&self) -> bool {
        matches!(
            self,
            Self::ProfileDirectory { .. }
                | Self::InstalledBrowser { .. }
                | Self::RunningBrowser { .. }
                | Self::CdpUrl { .. }
        )
    }

    /// Whether this source kind always requires a non-empty `domains` list
    /// (`profile_directory`, `installed_browser`, `running_browser`, ADR 0056).
    #[must_use]
    pub const fn requires_domains(&self) -> bool {
        matches!(
            self,
            Self::ProfileDirectory { .. }
                | Self::InstalledBrowser { .. }
                | Self::RunningBrowser { .. }
        )
    }

    /// The registrable domains its kind lists in `domains`, as written;
    /// none for a kind without them or a source that leaves them out.
    pub fn domains(&self) -> &[String] {
        match self {
            Self::StateFile { domains, .. } | Self::CdpUrl { domains, .. } => {
                domains.as_deref().unwrap_or_default()
            }
            Self::ProfileDirectory { domains, .. }
            | Self::InstalledBrowser { domains, .. }
            | Self::RunningBrowser { domains, .. } => domains,
            Self::SavedIdentity { .. } | Self::CookieHeader { .. } => &[],
        }
    }

    /// A copy of this source safe to retain for inspection or show in
    /// explanations: replaces raw cookie material (`cookie_header`'s
    /// `header` and `state_file`'s uploaded body) with `[REDACTED]` while
    /// preserving `kind` and non-secret metadata (ADRs 0056 and 0092).
    #[must_use]
    pub fn redacted(&self) -> Self {
        match self {
            Self::CookieHeader { header: _, domain } => Self::CookieHeader {
                header: REDACTED_COOKIE_HEADER.to_owned(),
                domain: domain.clone(),
            },
            Self::StateFile {
                path,
                upload,
                format,
                key,
                domains,
            } => Self::StateFile {
                path: path.clone(),
                upload: upload.as_ref().map(|_| REDACTED_COOKIE_HEADER.to_owned()),
                format: *format,
                key: key.clone(),
                domains: domains.clone(),
            },
            other => other.clone(),
        }
    }

    /// Returns a copy of a `session.source` JSON value with any raw
    /// `cookie_header` `header` or uploaded `state_file` body replaced by
    /// `[REDACTED]` (ADRs 0056 and 0092).
    #[must_use]
    pub fn redact_json_value(value: &serde_json::Value) -> serde_json::Value {
        if let Some(object) = value.as_object() {
            match object.get("kind").and_then(serde_json::Value::as_str) {
                Some("cookie_header") => {
                    let mut redacted = object.clone();
                    if redacted.contains_key("header") {
                        redacted.insert(
                            "header".to_owned(),
                            serde_json::Value::String(REDACTED_COOKIE_HEADER.to_owned()),
                        );
                    }
                    return serde_json::Value::Object(redacted);
                }
                Some("state_file")
                    if object
                        .get("upload")
                        .is_some_and(serde_json::Value::is_string) =>
                {
                    let mut redacted = object.clone();
                    redacted.insert(
                        "upload".to_owned(),
                        serde_json::Value::String(REDACTED_COOKIE_HEADER.to_owned()),
                    );
                    return serde_json::Value::Object(redacted);
                }
                _ => {}
            }
        }
        value.clone()
    }

    /// Validates this `SessionSource`'s structural invariants (ADR 0056).
    ///
    /// # Errors
    ///
    /// Returns an actionable reason string when the source violates any
    /// structural, secret-reference, or wildcard rule.
    pub fn validate_shape(&self) -> Result<(), String> {
        if let Self::StateFile {
            path, upload, key, ..
        } = self
        {
            match (path.as_deref(), upload.as_deref()) {
                (Some(_), Some(_)) => {
                    return Err(
                        "set either `path` or `upload` on `state_file`, not both".to_owned()
                    );
                }
                (None, None) => {
                    return Err(
                        "`state_file` requires `path` or an uploaded body in `upload`".to_owned(),
                    );
                }
                (Some(path), None) if path.trim().is_empty() => {
                    return Err("`state_file.path` must not be empty".to_owned());
                }
                _ => {}
            }
            if let Some(key) = key {
                SecretReference::parse(key).map(drop).map_err(|error| {
                    format!(
                        "a `state_file`'s `key` is the Secret reference of the bundle's identity or passphrase, such as `env:LOGIN_PASSPHRASE`: {error}; a passphrase is never taken in its place"
                    )
                })?;
            }
        }
        if self.requires_domains() && self.domains().is_empty() {
            return Err(format!(
                "`{}` requires at least one registrable domain in `domains`, or write `[\"*\"]` explicitly to allow all domains",
                self.kind()
            ));
        }
        if let Self::CdpUrl {
            domains: Some(domains),
            ..
        } = self
            && domains.is_empty()
        {
            return Err(
                "`cdp_url.domains`, when given, must list at least one registrable domain or `\"*\"`"
                    .to_owned(),
            );
        }
        if let Self::CookieHeader { domain, .. } = self
            && !is_valid_host_token(domain, true)
        {
            return Err(format!(
                "`{domain}` is not a valid host for `cookie_header.domain`: give a single host or domain such as `example.com` without whitespace or wildcards"
            ));
        }
        for domain in self.domains() {
            if domain == "*" {
                continue;
            }
            if !is_valid_host_token(domain, false) {
                return Err(format!(
                    "`{domain}` is not a registrable domain: list registrable domains such as `example.com`, or write `*` explicitly to allow all domains"
                ));
            }
        }
        Ok(())
    }
}

/// Whether `domain` is a structurally valid host or domain entry under a strict
/// allowlist: non-empty, at most one leading `.` when `allow_leading_dot` is
/// true, IPv6 addresses parsed strictly (never with a leading `.`), and
/// otherwise at most one trailing ASCII `.` with non-empty `.`-separated labels
/// that neither start nor end with `-` and contain only ASCII alphanumeric/`-`
/// or Unicode alphabetic characters (excluding Unicode `No` symbols such as
/// `⒈` / `⑴` that fail post-IDNA LDH validation).
fn is_valid_host_token(domain: &str, allow_leading_dot: bool) -> bool {
    if domain.is_empty() {
        return false;
    }
    let had_leading_dot = allow_leading_dot && domain.starts_with('.');
    let candidate = if had_leading_dot {
        &domain[1..]
    } else {
        domain
    };
    if candidate.is_empty() {
        return false;
    }
    if candidate.contains(':') || candidate.contains('[') || candidate.contains(']') {
        if had_leading_dot {
            return false;
        }
        let inner = candidate
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
            .unwrap_or(candidate);
        return inner.parse::<std::net::Ipv6Addr>().is_ok();
    }
    let without_trailing_dot = candidate.strip_suffix('.').unwrap_or(candidate);
    if without_trailing_dot.is_empty() {
        return false;
    }
    without_trailing_dot.split('.').all(|label| {
        !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.chars().all(|ch| {
                if ch.is_ascii() {
                    ch.is_ascii_alphanumeric() || ch == '-'
                } else {
                    ch.is_alphabetic()
                }
            })
    })
}

/// Validates a `SessionSource`'s structural invariants (ADR 0056).
fn check_session_source_shape(value: &serde_json::Value) -> Result<(), String> {
    let source = serde_json::from_value::<SessionSource>(value.clone())
        .map_err(|error| format!("expected a Session source, one `kind` of ADR 0056's: {error}"))?;
    source.validate_shape()
}

/// `session.source`'s values: a [`SessionSource`].
pub const SESSION_SOURCE_SHAPE: ValueShape = ValueShape {
    name: "SessionSource",
    check: check_session_source_shape,
    schema: ValueShape::inline_schema::<SessionSource>,
    examples: || {
        vec![
            json!({ "kind": "saved_identity", "name": "example" }),
            json!({
                "kind": "state_file",
                "path": "state.json",
                "format": "storage_state",
                "key": "env:EXAMPLE",
                "domains": ["example.com"],
            }),
            json!({
                "kind": "state_file",
                "upload": "{\"cookies\":[],\"origins\":[]}",
                "format": "storage_state",
                "domains": ["example.com"],
            }),
            json!({ "kind": "cookie_header", "header": "id=1", "domain": "example.com" }),
            json!({
                "kind": "profile_directory",
                "path": "profile",
                "browser": "chrome",
                "chromium_profile": "Default",
                "domains": ["example.com"],
            }),
            json!({
                "kind": "installed_browser",
                "browser": "chrome",
                "chromium_profile": "Default",
                "domains": ["example.com"],
                "path": "chrome-work-profile",
                "executable": "/opt/google/chrome/chrome",
            }),
            json!({
                "kind": "cdp_url",
                "url": "ws://127.0.0.1:9222/devtools/browser/example",
                "headers": { "authorization": "env:EXAMPLE" },
                "domains": ["example.com"],
                "exclusive": true,
            }),
        ]
    },
};

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use serde_json::json;

    use super::{BrowserName, SessionSource};

    #[rstest]
    #[case::chrome(BrowserName::Chrome)]
    #[case::edge(BrowserName::Edge)]
    #[case::brave(BrowserName::Brave)]
    #[case::chromium(BrowserName::Chromium)]
    #[case::firefox(BrowserName::Firefox)]
    #[case::safari(BrowserName::Safari)]
    fn browser_names_use_the_wire_spelling(#[case] browser: BrowserName) {
        assert_eq!(json!(browser), browser.as_str());
    }

    const COOKIE_CANARY: &str = "goodfetch-test-cookie-canary-value";

    #[test]
    fn cookie_header_debug_and_redacted_never_expose_raw_header() {
        let source = SessionSource::CookieHeader {
            header: format!("sid={COOKIE_CANARY}"),
            domain: "example.com".to_owned(),
        };

        let debug = format!("{source:?}");
        assert!(!debug.contains(COOKIE_CANARY), "{debug}");
        assert!(debug.contains("[REDACTED]"), "{debug}");
        assert!(debug.contains("example.com"), "{debug}");

        let redacted = source.redacted();
        assert_eq!(
            redacted,
            SessionSource::CookieHeader {
                header: "[REDACTED]".to_owned(),
                domain: "example.com".to_owned(),
            }
        );

        let raw_json = serde_json::to_value(&source).unwrap();
        let redacted_json = SessionSource::redact_json_value(&raw_json);
        assert_eq!(
            redacted_json,
            json!({
                "kind": "cookie_header",
                "header": "[REDACTED]",
                "domain": "example.com",
            })
        );
    }

    /// Profile directories used in place and Borrowed browsers (`running_browser`,
    /// `cdp_url`) are exempt from Session pool rotation and retirement (ADR 0056);
    /// imported and saved sources rotate normally.
    ///
    /// Covers: story:6-254
    #[test]
    fn pool_rotation_exemption_matches_adr_0056() {
        let exempt = [
            SessionSource::ProfileDirectory {
                path: "/tmp/profile".to_owned(),
                browser: BrowserName::Chrome,
                chromium_profile: None,
                domains: vec!["example.com".to_owned()],
            },
            SessionSource::RunningBrowser {
                browser: BrowserName::Chrome,
                domains: vec!["example.com".to_owned()],
                path: None,
            },
            SessionSource::CdpUrl {
                url: "ws://127.0.0.1:9222/devtools/browser/example".to_owned(),
                headers: None,
                domains: Some(vec!["example.com".to_owned()]),
                exclusive: None,
            },
        ];
        let rotatable = [
            SessionSource::SavedIdentity {
                name: "account".to_owned(),
            },
            SessionSource::StateFile {
                path: Some("state.json".to_owned()),
                upload: None,
                format: None,
                key: None,
                domains: None,
            },
            SessionSource::CookieHeader {
                header: "a=1".to_owned(),
                domain: "example.com".to_owned(),
            },
            SessionSource::InstalledBrowser {
                browser: BrowserName::Chrome,
                chromium_profile: None,
                domains: vec!["example.com".to_owned()],
                path: None,
                executable: None,
            },
        ];
        assert!(
            exempt
                .iter()
                .all(SessionSource::is_exempt_from_pool_rotation)
        );
        assert!(
            rotatable
                .iter()
                .all(|source| !source.is_exempt_from_pool_rotation())
        );
    }

    #[rstest]
    #[case::cookie_header_surrounding_spaces(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: " evil.test ".to_owned() })]
    #[case::cookie_header_tab_newline(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "\tevil.test\n".to_owned() })]
    #[case::cookie_header_internal_space(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "exa mple.test".to_owned() })]
    #[case::cookie_header_empty(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: String::new() })]
    #[case::cookie_header_wildcard(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "*".to_owned() })]
    #[case::cookie_header_partial_wildcard(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "*.evil.test".to_owned() })]
    #[case::cookie_header_path_slash(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "evil.test/login".to_owned() })]
    #[case::cookie_header_port(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "evil.test:8080".to_owned() })]
    #[case::cookie_header_double_dot(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "..evil.test".to_owned() })]
    #[case::cookie_header_root_dot(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: ".".to_owned() })]
    #[case::state_file_padded_subdomain(SessionSource::StateFile { path: Some("state.json".to_owned()), upload: None, format: None, key: None, domains: Some(vec![" sub.evil.test ".to_owned()]) })]
    #[case::state_file_tab_newline(SessionSource::StateFile { path: Some("state.json".to_owned()), upload: None, format: None, key: None, domains: Some(vec!["\tevil.test\n".to_owned()]) })]
    #[case::state_file_leading_dot(SessionSource::StateFile { path: Some("state.json".to_owned()), upload: None, format: None, key: None, domains: Some(vec![".evil.test".to_owned()]) })]
    #[case::running_browser_padded_star(SessionSource::RunningBrowser { browser: BrowserName::Chrome, domains: vec![" * ".to_owned()], path: None })]
    #[case::running_browser_host_with_port(SessionSource::RunningBrowser { browser: BrowserName::Chrome, domains: vec!["evil.test:443".to_owned()], path: None })]
    #[case::cookie_header_fullwidth_star(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "＊".to_owned() })]
    #[case::cookie_header_fullwidth_star_dot(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "＊.".to_owned() })]
    #[case::cookie_header_zwsp_fullwidth_star(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "\u{200B}＊".to_owned() })]
    #[case::cookie_header_semicolon_injection(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "evil.test;foo=bar".to_owned() })]
    #[case::cookie_header_bang(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "evil.test!foo".to_owned() })]
    #[case::cookie_header_trailing_fullwidth_star(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "evil.＊".to_owned() })]
    #[case::cookie_header_leading_fullwidth_star(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "＊.evil.test".to_owned() })]
    #[case::cookie_header_zwsp_prefix(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "\u{200B}evil.test".to_owned() })]
    #[case::cookie_header_bom_prefix(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "\u{FEFF}evil.test".to_owned() })]
    #[case::cookie_header_soft_hyphen(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "evil\u{00AD}test.com".to_owned() })]
    #[case::cookie_header_word_joiner(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "evil\u{2060}test.com".to_owned() })]
    #[case::cookie_header_ideographic_leading_dot(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "。sub.evil.test".to_owned() })]
    #[case::cookie_header_ideographic_trailing_dot(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "sub.evil.test.。".to_owned() })]
    #[case::cookie_header_double_trailing_dot(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "sub.evil.test..".to_owned() })]
    #[case::cookie_header_underscore(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "evil_test.com".to_owned() })]
    #[case::cookie_header_leading_hyphen(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "-evil.test".to_owned() })]
    #[case::cookie_header_trailing_hyphen(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "evil-.test".to_owned() })]
    #[case::running_browser_fullwidth_star(SessionSource::RunningBrowser { browser: BrowserName::Chrome, domains: vec!["＊".to_owned()], path: None })]
    #[case::running_browser_zwsp_fullwidth_star(SessionSource::RunningBrowser { browser: BrowserName::Chrome, domains: vec!["\u{200B}＊".to_owned()], path: None })]
    #[case::state_file_semicolon_injection(SessionSource::StateFile { path: Some("state.json".to_owned()), upload: None, format: None, key: None, domains: Some(vec!["evil.test;foo=bar".to_owned()]) })]
    #[case::state_file_double_trailing_dot(SessionSource::StateFile { path: Some("state.json".to_owned()), upload: None, format: None, key: None, domains: Some(vec!["sub.evil.test..".to_owned()]) })]
    #[case::cookie_header_unicode_no_digit_full_stop(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "⒈evil.test".to_owned() })]
    #[case::cookie_header_unicode_no_parenthesized_digit(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "⑴evil.test".to_owned() })]
    #[case::cookie_header_unicode_no_superscript(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "²evil.test".to_owned() })]
    #[case::state_file_unicode_no_digit_full_stop(SessionSource::StateFile { path: Some("state.json".to_owned()), upload: None, format: None, key: None, domains: Some(vec!["⒈.evil.test".to_owned()]) })]
    #[case::state_file_unicode_no_parenthesized_digit(SessionSource::StateFile { path: Some("state.json".to_owned()), upload: None, format: None, key: None, domains: Some(vec!["⑴.evil.test".to_owned()]) })]
    fn validate_shape_rejects_whitespace_and_invalid_host_strings(#[case] source: SessionSource) {
        assert!(
            source.validate_shape().is_err(),
            "expected validate_shape to reject {source:?}"
        );
    }

    #[rstest]
    #[case::cookie_header_domain(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "evil.test".to_owned() })]
    #[case::cookie_header_subdomain(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "sub.evil.test".to_owned() })]
    #[case::cookie_header_leading_dot(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: ".evil.test".to_owned() })]
    #[case::cookie_header_ipv4(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "127.0.0.1".to_owned() })]
    #[case::cookie_header_ipv6(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "::1".to_owned() })]
    #[case::cookie_header_bracketed_ipv6(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "[::1]".to_owned() })]
    #[case::state_file_valid_domains(SessionSource::StateFile { path: Some("state.json".to_owned()), upload: None, format: None, key: None, domains: Some(vec!["example.com".to_owned(), "127.0.0.1".to_owned(), "localhost".to_owned(), "::1".to_owned(), "[::1]".to_owned()]) })]
    #[case::running_browser_explicit_star(SessionSource::RunningBrowser { browser: BrowserName::Chrome, domains: vec!["*".to_owned()], path: None })]
    #[case::cookie_header_idn(SessionSource::CookieHeader { header: "k=v".to_owned(), domain: "Bücher.Test".to_owned() })]
    #[case::state_file_idn_and_fqdn(SessionSource::StateFile { path: Some("state.json".to_owned()), upload: None, format: None, key: None, domains: Some(vec!["Bücher.Test".to_owned(), "Account.Example.CO.UK.".to_owned()]) })]
    fn validate_shape_accepts_valid_host_strings(#[case] source: SessionSource) {
        assert_eq!(source.validate_shape(), Ok(()), "source: {source:?}");
    }
}
