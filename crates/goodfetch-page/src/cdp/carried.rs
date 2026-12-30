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

/// Wire tag used by live-browser `IndexedDB` capture/restore to preserve
/// structured-clone types across browser recycles (never emitted into exported
/// Playwright 1.64 `storageState` JSON).
pub(super) const CAPTURED_IDB_TAG: &str = "$gfIdbType";

/// One origin's carried `IndexedDB` databases, keeping external Playwright 1.64
/// `storageState` payloads distinct from live-browser captured payloads whose
/// record values and keys use [`CAPTURED_IDB_TAG`] structured-clone envelopes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "encoding", content = "databases", rename_all = "snake_case")]
pub(crate) enum IndexedDbOrigin {
    /// External Playwright 1.64 `storageState` `indexedDB` array (plain JSON).
    Playwright(Value),
    /// Live-browser captured `IndexedDB` array with structured-clone envelopes.
    Captured(Value),
}

/// A Session's cookies and storage, taken from one browser for the next,
/// imported from a `state_file` / `cookie_header` (ADR 0056), or kept sealed
/// in run state for a resumed Run (ADRs 0040, 0092, 0102).
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Carried {
    cookies: Vec<network::CookieParam>,
    /// Each origin's `localStorage` items, in their order.
    storage: Vec<(String, Vec<(String, String)>)>,
    /// Each origin's `IndexedDB` databases, tagged by source encoding.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    indexed_db: Vec<(String, IndexedDbOrigin)>,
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
            indexed_db: indexed_db
                .into_iter()
                .map(|(origin, dbs)| (origin, IndexedDbOrigin::Captured(dbs)))
                .collect(),
            opfs: Vec::new(),
            virtual_authenticators: None,
        }
    }

    /// Replaces the `localStorage` map in `base` with `storage`, keeping its
    /// cookies and extra storage intact (#4784).
    pub(crate) fn from_captured_storage(
        mut base: Self,
        storage: Vec<(String, Vec<(String, String)>)>,
    ) -> Self {
        base.storage = storage;
        base
    }

    pub(super) fn cookies(&self) -> &[network::CookieParam] {
        &self.cookies
    }

    pub(super) fn storage(&self) -> &[(String, Vec<(String, String)>)] {
        &self.storage
    }

    pub(super) fn indexed_db(&self) -> &[(String, IndexedDbOrigin)] {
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
                indexed_db.push((origin.origin.clone(), IndexedDbOrigin::Playwright(idb)));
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

    /// Non-sensitive summary of this snapshot (cookie count, origin count, and
    /// normalized domains; never raw cookie or storage values) for recovery
    /// reports and Provenance traces (ADR 0092; #4785).
    pub(crate) fn summary(&self) -> goodfetch_protocol::page::session::SessionStateSummary {
        let (cookie_count, origin_count) = self.counts();
        goodfetch_protocol::page::session::SessionStateSummary {
            cookie_count,
            origin_count,
            domains: self.domains().into_iter().collect(),
        }
    }

    /// Distinct non-secret domains held by cookies and storage origins,
    /// validated through `host_name::valid_key` so wildcard or non-LDH entries
    /// can never enter persisted identity metadata.
    pub(crate) fn domains(&self) -> BTreeSet<String> {
        let mut domains = BTreeSet::new();
        for cookie in &self.cookies {
            if let Some(normalized) = cookie.domain.as_deref().and_then(valid_cookie_host) {
                domains.insert(normalized);
            }
        }
        for origin in self.origins() {
            if let Ok(parsed) = url::Url::parse(&origin)
                && matches!(parsed.scheme(), "http" | "https")
                && let Some(host) = parsed.host_str()
                && let Some(normalized) = goodfetch_engine::host_name::valid_key(host)
            {
                domains.insert(normalized);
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
            let Some(normalized) = cookie.domain.as_deref().and_then(valid_cookie_host) else {
                continue;
            };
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
            let exported = match idb {
                IndexedDbOrigin::Playwright(dbs) => dbs.clone(),
                IndexedDbOrigin::Captured(dbs) => captured_idb_to_playwright_json(dbs),
            };
            entry.insert("indexedDB".to_owned(), exported);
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

/// Converts a live-browser captured `IndexedDB` array (whose record `value`
/// and `key` fields carry [`CAPTURED_IDB_TAG`] structured-clone envelopes)
/// into plain Playwright 1.64 `storageState` JSON without internal wire tags.
fn captured_idb_to_playwright_json(dbs: &Value) -> Value {
    let Some(list) = dbs.as_array() else {
        return dbs.clone();
    };
    Value::Array(
        list.iter()
            .map(|db| {
                let Some(db_obj) = db.as_object() else {
                    return db.clone();
                };
                let mut out_db = db_obj.clone();
                if let Some(stores) = db_obj.get("stores").and_then(Value::as_array) {
                    let out_stores = stores
                        .iter()
                        .map(|store| {
                            let Some(store_obj) = store.as_object() else {
                                return store.clone();
                            };
                            let mut out_store = store_obj.clone();
                            if let Some(records) =
                                store_obj.get("records").and_then(Value::as_array)
                            {
                                let out_records = records
                                    .iter()
                                    .map(|record| {
                                        let Some(rec_obj) = record.as_object() else {
                                            return record.clone();
                                        };
                                        let mut out_rec = rec_obj.clone();
                                        if let Some(value) = rec_obj.get("value") {
                                            let mut resolved = BTreeMap::new();
                                            out_rec.insert(
                                                "value".to_owned(),
                                                unwrap_captured_value(value, &mut resolved),
                                            );
                                        }
                                        if let Some(key) = rec_obj.get("key") {
                                            let mut resolved = BTreeMap::new();
                                            out_rec.insert(
                                                "key".to_owned(),
                                                unwrap_captured_value(key, &mut resolved),
                                            );
                                        }
                                        Value::Object(out_rec)
                                    })
                                    .collect();
                                out_store.insert("records".to_owned(), Value::Array(out_records));
                            }
                            Value::Object(out_store)
                        })
                        .collect();
                    out_db.insert("stores".to_owned(), Value::Array(out_stores));
                }
                Value::Object(out_db)
            })
            .collect(),
    )
}

/// Unwraps one [`CAPTURED_IDB_TAG`]-encoded structured-clone record value into
/// plain JSON. Cyclic `"ref"` back-edges (referencing an ancestor still being
/// unwrapped) resolve to `null`; non-cyclic shared references resolve to the
/// previously unwrapped value.
fn unwrap_captured_value(value: &Value, resolved: &mut BTreeMap<u64, Value>) -> Value {
    match value {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| unwrap_captured_value(item, resolved))
                .collect(),
        ),
        Value::Object(map) => {
            if let Some(kind) = map.get(CAPTURED_IDB_TAG).and_then(Value::as_str) {
                if kind == "ref" {
                    return map
                        .get("id")
                        .and_then(Value::as_u64)
                        .and_then(|id| resolved.get(&id).cloned())
                        .unwrap_or(Value::Null);
                }
                let out = unwrap_tagged_value(kind, map, resolved);
                if let Some(id) = map.get("id").and_then(Value::as_u64) {
                    resolved.insert(id, out.clone());
                }
                return out;
            }
            let mut obj = serde_json::Map::with_capacity(map.len());
            for (key, val) in map {
                obj.insert(key.clone(), unwrap_captured_value(val, resolved));
            }
            Value::Object(obj)
        }
        _ => value.clone(),
    }
}

/// Unwraps the body of one non-`"ref"` [`CAPTURED_IDB_TAG`] envelope into plain
/// JSON.
fn unwrap_tagged_value(
    kind: &str,
    map: &serde_json::Map<String, Value>,
    resolved: &mut BTreeMap<u64, Value>,
) -> Value {
    match kind {
        "undefined" => Value::Null,
        "number" => match map.get("v").and_then(Value::as_str) {
            Some("-0") => json!(0),
            _ => Value::Null,
        },
        "bigint" | "arraybuffer" | "view" | "blob" => map.get("v").cloned().unwrap_or(Value::Null),
        "date" => map
            .get("v")
            .and_then(Value::as_i64)
            .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
            .map_or(Value::Null, |ts| Value::String(ts.to_string())),
        "regexp" => Value::Object(serde_json::Map::new()),
        "file" => unwrap_captured_file(map),
        "map" => Value::Array(
            map.get("v")
                .and_then(Value::as_array)
                .map(|pairs| {
                    pairs
                        .iter()
                        .filter_map(|pair| {
                            let pair = pair.as_array()?;
                            (pair.len() == 2).then(|| {
                                Value::Array(vec![
                                    unwrap_captured_value(&pair[0], resolved),
                                    unwrap_captured_value(&pair[1], resolved),
                                ])
                            })
                        })
                        .collect()
                })
                .unwrap_or_default(),
        ),
        "set" | "array" => Value::Array(
            map.get("v")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .map(|item| unwrap_captured_value(item, resolved))
                        .collect()
                })
                .unwrap_or_default(),
        ),
        "object" => {
            let mut obj = serde_json::Map::new();
            if let Some(entries) = map.get("v").and_then(Value::as_array) {
                for pair in entries {
                    if let Some(pair) = pair.as_array()
                        && pair.len() == 2
                        && let Some(key) = pair[0].as_str()
                    {
                        obj.insert(key.to_owned(), unwrap_captured_value(&pair[1], resolved));
                    }
                }
            }
            Value::Object(obj)
        }
        _ => {
            let mut obj = serde_json::Map::new();
            for (key, val) in map {
                if key != CAPTURED_IDB_TAG {
                    obj.insert(key.clone(), unwrap_captured_value(val, resolved));
                }
            }
            Value::Object(obj)
        }
    }
}

fn unwrap_captured_file(map: &serde_json::Map<String, Value>) -> Value {
    let mut file = serde_json::Map::new();
    for (src, dst) in [
        ("name", "name"),
        ("type", "type"),
        ("lastModified", "lastModified"),
        ("v", "contentBase64"),
    ] {
        if let Some(val) = map.get(src) {
            file.insert(dst.to_owned(), val.clone());
        }
    }
    Value::Object(file)
}

fn valid_cookie_host(domain: &str) -> Option<String> {
    let trimmed = domain.trim();
    let candidate = trimmed.strip_prefix('.').unwrap_or(trimmed);
    goodfetch_engine::host_name::valid_key(candidate)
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

    #[test]
    fn to_storage_state_json_unwraps_captured_indexed_db_without_leaking_tags() {
        use serde_json::json;

        let captured_dbs = json!([{
            "name": "app",
            "version": 2,
            "stores": [{
                "name": "kv",
                "autoIncrement": false,
                "keyPath": null,
                "indexes": [],
                "records": [
                    {
                        "key": { "$gfIdbType": "date", "v": 1_700_000_000_000_i64 },
                        "value": {
                            "when": { "$gfIdbType": "date", "v": 1_700_000_000_000_i64 },
                            "undef": { "$gfIdbType": "undefined" },
                            "nanVal": { "$gfIdbType": "number", "v": "NaN" },
                            "negZero": { "$gfIdbType": "number", "v": "-0" },
                            "big": { "$gfIdbType": "bigint", "v": "9007199254740993" },
                            "pattern": { "$gfIdbType": "regexp", "source": "a+", "flags": "i" },
                            "bytes": { "$gfIdbType": "view", "ctor": "Uint8Array", "v": "AQID" },
                            "blob": { "$gfIdbType": "blob", "type": "text/plain", "v": "aGk=" },
                            "file": {
                                "$gfIdbType": "file", "name": "a.txt", "type": "text/plain",
                                "lastModified": 1234, "v": "aGk="
                            },
                            "map": { "$gfIdbType": "map", "v": [["m", 3]] },
                            "set": { "$gfIdbType": "set", "v": ["s1", "s2"] },
                            "shared": {
                                "a": { "$gfIdbType": "object", "id": 0, "v": [["n", 7]] },
                                "b": { "$gfIdbType": "ref", "id": 0 },
                            },
                        },
                    },
                    {
                        "key": "cycle",
                        "value": {
                            "$gfIdbType": "object",
                            "id": 0,
                            "v": [["x", 1], ["self", { "$gfIdbType": "ref", "id": 0 }]],
                        },
                    },
                    {
                        "key": "escaped",
                        "value": {
                            "$gfIdbType": "object",
                            "v": [["$gfIdbType", "user-data"], ["nested", 1]],
                        },
                    },
                ],
            }],
        }]);

        let carried = Carried::from_captured(
            Vec::new(),
            Vec::new(),
            vec![("https://shop.test".to_owned(), captured_dbs)],
        );
        let round_tripped = Carried::from_bytes(&carried.to_bytes().unwrap()).unwrap();
        assert_eq!(round_tripped, carried);

        let exported: serde_json::Value =
            serde_json::from_str(&round_tripped.to_storage_state_json().unwrap()).unwrap();
        let records = exported["origins"][0]["indexedDB"][0]["stores"][0]["records"]
            .as_array()
            .unwrap();

        assert_eq!(records[0]["key"], json!("2023-11-14T22:13:20Z"));
        assert_eq!(
            records[0]["value"],
            json!({
                "when": "2023-11-14T22:13:20Z",
                "undef": null, "nanVal": null, "negZero": 0,
                "big": "9007199254740993", "pattern": {},
                "bytes": "AQID", "blob": "aGk=",
                "file": { "name": "a.txt", "type": "text/plain", "lastModified": 1234, "contentBase64": "aGk=" },
                "map": [["m", 3]], "set": ["s1", "s2"],
                "shared": { "a": { "n": 7 }, "b": { "n": 7 } },
            })
        );
        let first_two = serde_json::to_string(&records[..2]).unwrap();
        assert!(
            !first_two.contains(super::CAPTURED_IDB_TAG),
            "internal wire tag leaked into exported storageState: {first_two}"
        );
        assert_eq!(records[1]["value"], json!({ "x": 1, "self": null }));
        assert_eq!(
            records[2]["value"],
            json!({ "$gfIdbType": "user-data", "nested": 1 })
        );
    }

    #[test]
    fn from_imported_preserves_playwright_indexed_db_verbatim_on_export() {
        use serde_json::json;

        let playwright_dbs = json!([{
            "name": "app",
            "version": 1,
            "stores": [{
                "name": "kv",
                "autoIncrement": false,
                "keyPath": null,
                "indexes": [],
                "records": [
                    { "key": "k1", "value": { "$gfIdbType": "undefined" } },
                    { "key": "k2", "value": { "$gfIdbType": "map", "v": "x" } },
                ],
            }],
        }]);
        let raw = serde_json::to_vec(&json!({
            "cookies": [],
            "origins": [{
                "origin": "https://shop.test",
                "localStorage": [],
                "indexedDB": playwright_dbs,
            }],
        }))
        .unwrap();
        let imported = crate::state_import::parse_storage_state(&raw).unwrap();
        let carried = Carried::from_imported(imported);
        assert_eq!(
            carried.indexed_db(),
            &[(
                "https://shop.test".to_owned(),
                super::IndexedDbOrigin::Playwright(playwright_dbs.clone()),
            )]
        );
        let round_tripped = Carried::from_bytes(&carried.to_bytes().unwrap()).unwrap();
        assert_eq!(round_tripped, carried);

        let exported: serde_json::Value =
            serde_json::from_str(&round_tripped.to_storage_state_json().unwrap()).unwrap();
        assert_eq!(exported["origins"][0]["indexedDB"], playwright_dbs);
    }

    /// B1-2: `Carried::domains()` and `Carried::domain_expiries()` must only
    /// report valid post-IDNA host keys, never `"*"`, fullwidth `"＊"`, or
    /// non-LDH hosts that would poison `widened_identity_domains`.
    #[test]
    fn carried_domains_drops_wildcard_and_invalid_hosts() {
        let with_expiry = |name: &str, domain: &str, expires: f64| {
            let mut item = cookie(name, "v", domain, "/");
            item.expires = Some(expires);
            item
        };
        let cookies = vec![
            with_expiry("c0", "orig.test", 1_900_000_000.0),
            with_expiry("c1", "*", 1_900_000_001.0),
            with_expiry("c2", "my_sub.evil.test", 1_900_000_002.0),
            with_expiry("c3", "＊", 1_900_000_003.0),
        ];
        let carried = Carried::from_captured(
            cookies,
            vec![
                ("https://orig.test".to_owned(), vec![]),
                ("https://*".to_owned(), vec![]),
                ("https://my_sub.evil.test".to_owned(), vec![]),
                ("https://evil.test..".to_owned(), vec![]),
            ],
            Vec::new(),
        );
        let domains: Vec<String> = carried.domains().into_iter().collect();
        assert_eq!(domains, vec!["orig.test".to_owned()]);
        let expiries = carried.domain_expiries();
        assert_eq!(expiries.len(), 1);
        assert_eq!(expiries[0].domain, "orig.test");
        assert_eq!(
            crate::approvals::widened_identity_domains(&domains, &["bank.com".to_owned()]),
            vec!["bank.com".to_owned()]
        );
    }
}
