//! Carried Session state (cookies and origin storage) across browser recycles,
//! state imports, run-state persistence, and `session-export` bundles (ADRs
//! 0015, 0040, 0056, 0092, 0102).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::{Duration, UNIX_EPOCH};

use goodfetch_cdp::generated::network;
use goodfetch_protocol::page::identity::DomainCookieExpiry;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// A Session's cookies and storage, taken from one browser for the next,
/// imported from a `state_file` / `cookie_header` (ADR 0056), or kept sealed
/// in run state for a resumed Run (ADRs 0040, 0092, 0102).
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Carried {
    cookies: Vec<network::CookieParam>,
    /// Each origin's `localStorage` items, in their order.
    storage: Vec<(String, Vec<(String, String)>)>,
    /// Each origin's `IndexedDB` databases (Playwright 1.64 `storageState`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    indexed_db: Vec<(String, Value)>,
    /// Each origin's OPFS files (Playwright 1.64 `storageState`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    opfs: Vec<(String, Value)>,
    /// Virtual authenticator credentials (Playwright 1.64 `storageState`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    virtual_authenticators: Option<Value>,
}

impl fmt::Debug for Carried {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Carried")
            .field("cookie_count", &self.cookies.len())
            .field("storage_origins", &self.storage.len())
            .field("indexed_db_origins", &self.indexed_db.len())
            .field("opfs_origins", &self.opfs.len())
            .field(
                "has_virtual_authenticators",
                &self.virtual_authenticators.is_some(),
            )
            .finish()
    }
}

/// Specific cookies and `localStorage` entries created or changed by a consent
/// acceptance, so `session.save_identity` can drop only consent state for
/// unapproved domains while keeping login cookies and other session state
/// (ADR 0048; ticket #2380).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ConsentAcceptedItems {
    /// `(normalized_domain, path, name)` of cookies set during acceptance.
    pub(crate) cookies: std::collections::BTreeSet<(String, String, String)>,
    /// `(origin, key)` of `localStorage` items set during acceptance.
    pub(crate) storage: std::collections::BTreeSet<(String, String)>,
}

impl ConsentAcceptedItems {
    /// Whether no cookies or `localStorage` entries were recorded.
    pub(crate) fn is_empty(&self) -> bool {
        self.cookies.is_empty() && self.storage.is_empty()
    }

    /// Merges `other`'s consent-set items into `self`.
    pub(crate) fn extend(&mut self, other: Self) {
        self.cookies.extend(other.cookies);
        self.storage.extend(other.storage);
    }
}

impl Carried {
    /// Builds [`Carried`] from cookies, `localStorage`, and `IndexedDB`
    /// captured from a live browser context.
    pub(super) fn from_captured(
        cookies: Vec<network::CookieParam>,
        storage: Vec<(String, Vec<(String, String)>)>,
        indexed_db: Vec<(String, Value)>,
    ) -> Self {
        Self {
            cookies,
            storage,
            indexed_db,
            opfs: Vec::new(),
            virtual_authenticators: None,
        }
    }

    pub(super) fn cookies(&self) -> &[network::CookieParam] {
        &self.cookies
    }

    pub(super) fn storage(&self) -> &[(String, Vec<(String, String)>)] {
        &self.storage
    }

    pub(super) fn indexed_db(&self) -> &[(String, Value)] {
        &self.indexed_db
    }

    pub(super) fn opfs(&self) -> &[(String, Value)] {
        &self.opfs
    }

    pub(super) fn virtual_authenticators(&self) -> Option<&Value> {
        self.virtual_authenticators.as_ref()
    }

    /// Builds [`Carried`] from an [`ImportedState`](crate::state_import::ImportedState).
    pub(crate) fn from_imported(imported: crate::state_import::ImportedState) -> Self {
        use goodfetch_protocol::session_export::SameSite;
        let cookies = imported
            .cookies
            .into_iter()
            .map(|cookie| network::CookieParam {
                name: cookie.name,
                value: cookie.value,
                url: None,
                domain: Some(cookie.domain),
                path: Some(cookie.path),
                secure: Some(cookie.secure),
                http_only: Some(cookie.http_only),
                same_site: cookie.same_site.map(|same_site| match same_site {
                    SameSite::Strict => network::CookieSameSite::Strict,
                    SameSite::Lax => network::CookieSameSite::Lax,
                    SameSite::None => network::CookieSameSite::None,
                }),
                expires: cookie.expires,
                priority: None,
                source_scheme: None,
                source_port: None,
                partition_key: None,
            })
            .collect();
        let mut storage = Vec::new();
        let mut indexed_db = Vec::new();
        let mut opfs = Vec::new();
        for origin in imported.origins {
            if !origin.local_storage.is_empty() {
                storage.push((origin.origin.clone(), origin.local_storage));
            }
            if let Some(idb) = origin.indexed_db {
                indexed_db.push((origin.origin.clone(), idb));
            }
            if let Some(files) = origin.opfs {
                opfs.push((origin.origin, files));
            }
        }
        Self {
            cookies,
            storage,
            indexed_db,
            opfs,
            virtual_authenticators: imported.virtual_authenticators,
        }
    }

    /// Whether no cookies, `localStorage`, `IndexedDB`, OPFS or virtual
    /// authenticator entries are carried.
    pub(crate) fn is_empty(&self) -> bool {
        self.cookies.is_empty()
            && self.storage.is_empty()
            && self.indexed_db.is_empty()
            && self.opfs.is_empty()
            && self.virtual_authenticators.is_none()
    }

    /// Encodes the carried state as JSON bytes for sealing in run state.
    pub(crate) fn to_bytes(&self) -> Result<Vec<u8>, serde_json::Error> {
        serde_json::to_vec(self)
    }

    /// Decodes carried state opened from run state.
    pub(crate) fn from_bytes(bytes: &[u8]) -> Result<Self, serde_json::Error> {
        serde_json::from_slice(bytes)
    }

    /// The origins whose storage entries this state carries.
    pub(crate) fn origins(&self) -> impl Iterator<Item = String> + '_ {
        self.storage
            .iter()
            .map(|(origin, _)| origin.clone())
            .chain(self.indexed_db.iter().map(|(origin, _)| origin.clone()))
            .chain(self.opfs.iter().map(|(origin, _)| origin.clone()))
    }

    /// The carried `localStorage` entries keyed by origin, for merging
    /// updates from a resumed Session's pages.
    pub(crate) fn storage_map(&self) -> BTreeMap<String, Vec<(String, String)>> {
        self.storage.iter().cloned().collect()
    }

    /// Preserves any `indexedDB`, `opfs`, or `virtualAuthenticators` entries
    /// from `prior` when saving a Session that was seeded from an import
    /// carrying them.
    pub(crate) fn inherit_extra_storage_from(&mut self, prior: &Self) {
        if self.indexed_db.is_empty() && !prior.indexed_db.is_empty() {
            self.indexed_db.clone_from(&prior.indexed_db);
        }
        if self.opfs.is_empty() && !prior.opfs.is_empty() {
            self.opfs.clone_from(&prior.opfs);
        }
        if self.virtual_authenticators.is_none() && prior.virtual_authenticators.is_some() {
            self.virtual_authenticators
                .clone_from(&prior.virtual_authenticators);
        }
    }

    /// Number of stored cookies and origins.
    pub(crate) fn counts(&self) -> (u64, u64) {
        let mut origins: BTreeSet<&str> = BTreeSet::new();
        for (origin, _) in &self.storage {
            origins.insert(origin.as_str());
        }
        for (origin, _) in &self.indexed_db {
            origins.insert(origin.as_str());
        }
        for (origin, _) in &self.opfs {
            origins.insert(origin.as_str());
        }
        (self.cookies.len() as u64, origins.len() as u64)
    }

    /// Distinct non-secret domains held by cookies and storage origins.
    pub(crate) fn domains(&self) -> BTreeSet<String> {
        let mut domains = BTreeSet::new();
        for cookie in &self.cookies {
            if let Some(domain) = &cookie.domain {
                let normalized = domain.trim_start_matches('.').to_ascii_lowercase();
                if !normalized.is_empty() {
                    domains.insert(normalized);
                }
            }
        }
        for origin in self.origins() {
            if let Ok(parsed) = url::Url::parse(&origin)
                && let Some(host) = parsed.host_str()
            {
                domains.insert(host.to_ascii_lowercase());
            }
        }
        domains
    }

    /// Earliest persistent cookie expiry per normalized domain, sorted by
    /// domain (ADR 0056, ADR 0092).
    pub(crate) fn domain_expiries(&self) -> Vec<DomainCookieExpiry> {
        let mut earliest: BTreeMap<String, f64> = BTreeMap::new();
        for cookie in &self.cookies {
            let Some(exp) = cookie.expires.filter(|exp| exp.is_finite() && *exp > 0.0) else {
                continue;
            };
            let Some(domain) = &cookie.domain else {
                continue;
            };
            let normalized = domain.trim_start_matches('.').to_ascii_lowercase();
            if normalized.is_empty() {
                continue;
            }
            earliest
                .entry(normalized)
                .and_modify(|current| {
                    if exp < *current {
                        *current = exp;
                    }
                })
                .or_insert(exp);
        }
        earliest
            .into_iter()
            .filter_map(|(domain, exp)| {
                let duration = Duration::try_from_secs_f64(exp).ok()?;
                let earliest_expiry = UNIX_EPOCH.checked_add(duration)?;
                Some(DomainCookieExpiry {
                    domain,
                    earliest_expiry,
                })
            })
            .collect()
    }

    /// Computes the specific cookies and `localStorage` items created or
    /// changed between `before` and `after` a consent-wall acceptance
    /// (ADR 0048; ticket #2380). Pre-existing login cookies and storage items
    /// whose values did not change are excluded.
    pub(crate) fn diff_consent_items(before: &Self, after: &Self) -> ConsentAcceptedItems {
        let mut items = ConsentAcceptedItems::default();
        let before_cookies: BTreeMap<(String, String, String), &str> = before
            .cookies
            .iter()
            .map(|c| (cookie_identity_key(c), c.value.as_str()))
            .collect();
        for cookie in &after.cookies {
            let key = cookie_identity_key(cookie);
            if before_cookies.get(&key).copied() != Some(cookie.value.as_str()) {
                items.cookies.insert(key);
            }
        }
        let mut before_storage: BTreeMap<(&str, &str), &str> = BTreeMap::new();
        for (origin, pairs) in &before.storage {
            for (k, v) in pairs {
                before_storage.insert((origin.as_str(), k.as_str()), v.as_str());
            }
        }
        for (origin, pairs) in &after.storage {
            for (k, v) in pairs {
                if before_storage.get(&(origin.as_str(), k.as_str())).copied() != Some(v.as_str()) {
                    items.storage.insert((origin.clone(), k.clone()));
                }
            }
        }
        items
    }

    /// Drops only the specific cookies and `localStorage` entries recorded in
    /// `items`, leaving login cookies, other storage keys, `IndexedDB`, and OPFS
    /// intact (ADR 0048; ticket #2380).
    pub(crate) fn drop_consent_items(&mut self, items: &ConsentAcceptedItems) {
        if items.is_empty() {
            return;
        }
        if !items.cookies.is_empty() {
            self.cookies
                .retain(|c| !items.cookies.contains(&cookie_identity_key(c)));
        }
        if !items.storage.is_empty() {
            for (origin, pairs) in &mut self.storage {
                pairs.retain(|(k, _)| !items.storage.contains(&(origin.clone(), k.clone())));
            }
            self.storage.retain(|(_, pairs)| !pairs.is_empty());
        }
    }

    /// Converts this carried state into a `session-export` document (ADR 0015)
    /// carrying optional Saved identity metadata.
    pub(crate) fn to_session_export(
        &self,
        identity: Option<goodfetch_protocol::session_export::ExportedIdentity>,
    ) -> goodfetch_protocol::session_export::SessionExport {
        use goodfetch_protocol::formats::SESSION_EXPORT;
        use goodfetch_protocol::session_export::{
            ExportedCookie, ExportedOrigin, SameSite, SessionExport, SessionValue, StorageItem,
        };
        let cookies = self
            .cookies
            .iter()
            .map(|cookie| ExportedCookie {
                name: cookie.name.clone(),
                value: SessionValue::new(cookie.value.clone()),
                domain: cookie.domain.clone().unwrap_or_default(),
                path: cookie.path.clone().unwrap_or_else(|| "/".to_owned()),
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "Unix epoch seconds fit comfortably in i64"
                )]
                expires: cookie.expires.map(|value| value as i64),
                http_only: cookie.http_only.unwrap_or(false),
                secure: cookie.secure.unwrap_or(false),
                same_site: cookie.same_site.and_then(|same_site| match same_site {
                    network::CookieSameSite::Strict => Some(SameSite::Strict),
                    network::CookieSameSite::Lax => Some(SameSite::Lax),
                    network::CookieSameSite::None => Some(SameSite::None),
                    network::CookieSameSite::Unlisted => None,
                }),
            })
            .collect();
        let origins = self
            .storage
            .iter()
            .map(|(origin, items)| ExportedOrigin {
                origin: origin.clone(),
                local_storage: items
                    .iter()
                    .map(|(name, value)| StorageItem {
                        name: name.clone(),
                        value: SessionValue::new(value.clone()),
                    })
                    .collect(),
                session_storage: Vec::new(),
            })
            .collect();
        SessionExport {
            format_version: SESSION_EXPORT.version,
            cookies,
            origins,
            identity,
        }
    }

    /// Serializes this carried state as clear-text Playwright 1.64 `storageState`
    /// JSON (cookies, `localStorage`, `indexedDB`, `opfs`, ADR 0056).
    pub(crate) fn to_storage_state_json(&self) -> Result<String, serde_json::Error> {
        let cookies: Vec<Value> = self
            .cookies
            .iter()
            .map(|cookie| {
                let same_site = match cookie.same_site {
                    Some(network::CookieSameSite::Strict) => "Strict",
                    Some(network::CookieSameSite::None) => "None",
                    Some(network::CookieSameSite::Lax | network::CookieSameSite::Unlisted)
                    | None => "Lax",
                };
                json!({
                    "name": cookie.name,
                    "value": cookie.value,
                    "domain": cookie.domain.as_deref().unwrap_or(""),
                    "path": cookie.path.as_deref().unwrap_or("/"),
                    "expires": cookie.expires.unwrap_or(-1.0),
                    "httpOnly": cookie.http_only.unwrap_or(false),
                    "secure": cookie.secure.unwrap_or(false),
                    "sameSite": same_site,
                })
            })
            .collect();
        let mut by_origin: BTreeMap<String, serde_json::Map<String, Value>> = BTreeMap::new();
        for (origin, items) in &self.storage {
            let entry = by_origin.entry(origin.clone()).or_default();
            entry.insert("origin".to_owned(), json!(origin));
            entry.insert(
                "localStorage".to_owned(),
                Value::Array(
                    items
                        .iter()
                        .map(|(name, value)| json!({ "name": name, "value": value }))
                        .collect(),
                ),
            );
        }
        for (origin, idb) in &self.indexed_db {
            let entry = by_origin.entry(origin.clone()).or_default();
            entry
                .entry("origin".to_owned())
                .or_insert_with(|| json!(origin));
            entry
                .entry("localStorage".to_owned())
                .or_insert_with(|| Value::Array(Vec::new()));
            entry.insert("indexedDB".to_owned(), idb.clone());
        }
        for (origin, opfs) in &self.opfs {
            let entry = by_origin.entry(origin.clone()).or_default();
            entry
                .entry("origin".to_owned())
                .or_insert_with(|| json!(origin));
            entry
                .entry("localStorage".to_owned())
                .or_insert_with(|| Value::Array(Vec::new()));
            entry.insert("opfs".to_owned(), opfs.clone());
        }
        let origins: Vec<Value> = by_origin.into_values().map(Value::Object).collect();
        let mut root = serde_json::Map::new();
        root.insert("cookies".to_owned(), Value::Array(cookies));
        root.insert("origins".to_owned(), Value::Array(origins));
        if let Some(authenticators) = &self.virtual_authenticators {
            root.insert("virtualAuthenticators".to_owned(), authenticators.clone());
        }
        serde_json::to_string_pretty(&Value::Object(root))
    }
}

fn cookie_identity_key(cookie: &network::CookieParam) -> (String, String, String) {
    let domain = cookie
        .domain
        .as_deref()
        .unwrap_or("")
        .trim_start_matches('.')
        .to_ascii_lowercase();
    let path = cookie.path.as_deref().unwrap_or("/").to_owned();
    (domain, path, cookie.name.clone())
}

#[cfg(test)]
mod tests {
    use goodfetch_cdp::generated::network::CookieParam;

    use super::Carried;

    fn cookie(name: &str, value: &str, domain: &str, path: &str) -> CookieParam {
        CookieParam {
            name: name.to_owned(),
            value: value.to_owned(),
            url: None,
            domain: Some(domain.to_owned()),
            path: Some(path.to_owned()),
            secure: None,
            http_only: None,
            same_site: None,
            expires: None,
            priority: None,
            source_scheme: None,
            source_port: None,
            partition_key: None,
        }
    }

    #[test]
    fn consent_diff_drops_only_consent_items_and_keeps_login_state() {
        let before = Carried::from_captured(
            vec![cookie("session", "login_tok", ".consent.test", "/")],
            vec![(
                "https://consent.test".to_owned(),
                vec![("auth_token".to_owned(), "keep_me".to_owned())],
            )],
            Vec::new(),
        );
        let mut after = Carried::from_captured(
            vec![
                cookie("session", "login_tok", ".consent.test", "/"),
                cookie("consent_ok", "1", "consent.test", "/"),
            ],
            vec![(
                "https://consent.test".to_owned(),
                vec![
                    ("auth_token".to_owned(), "keep_me".to_owned()),
                    ("consent_pref".to_owned(), "accepted".to_owned()),
                ],
            )],
            Vec::new(),
        );

        let diff = Carried::diff_consent_items(&before, &after);
        assert!(diff.cookies.contains(&(
            "consent.test".to_owned(),
            "/".to_owned(),
            "consent_ok".to_owned(),
        )));
        assert!(!diff.cookies.contains(&(
            "consent.test".to_owned(),
            "/".to_owned(),
            "session".to_owned(),
        )));
        assert!(
            diff.storage
                .contains(&("https://consent.test".to_owned(), "consent_pref".to_owned()))
        );
        assert!(
            !diff
                .storage
                .contains(&("https://consent.test".to_owned(), "auth_token".to_owned()))
        );

        after.drop_consent_items(&diff);
        let json: serde_json::Value =
            serde_json::from_str(&after.to_storage_state_json().unwrap()).unwrap();
        let cookies = json["cookies"].as_array().unwrap();
        assert_eq!(cookies.len(), 1);
        assert_eq!(cookies[0]["name"], "session");
        assert_eq!(cookies[0]["value"], "login_tok");
        let storage = json["origins"][0]["localStorage"].as_array().unwrap();
        assert_eq!(storage.len(), 1);
        assert_eq!(storage[0]["name"], "auth_token");
        assert_eq!(storage[0]["value"], "keep_me");
    }
}
