//! `session.source`'s tagged union (ADRs 0056 and 0092), defined once: where
//! a Session's login comes from, exactly one kind, named by `kind`. Left
//! unset, or `null`, a Session opens fresh. Each kind's `domains` are
//! registrable domains. `client_browser` is `run.borrow()`'s and never
//! written here. The engine serves each kind once the ticket of that kind
//! builds its reader; until then, a Session opening from it raises
//! `capability_unavailable` naming the kind.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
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

/// Where a Session's login comes from (ADR 0056): exactly one kind.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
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
        for domain in self.domains() {
            if domain == "*" {
                continue;
            }
            if domain.trim().is_empty() || domain.contains('*') {
                return Err(format!(
                    "`{domain}` is not a registrable domain: list registrable domains such as `example.com`, or write `*` explicitly to allow all domains"
                ));
            }
        }
        Ok(())
    }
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
    schema: || {
        let schema = SchemaSettings::draft2020_12()
            .with(|settings| settings.inline_subschemas = true)
            .into_generator()
            .into_root_schema_for::<SessionSource>();
        let mut schema = serde_json::to_value(schema).expect("invariant: a JSON Schema is JSON");
        if let Some(object) = schema.as_object_mut() {
            object.remove("$schema");
            object.remove("title");
        }
        schema
    },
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
