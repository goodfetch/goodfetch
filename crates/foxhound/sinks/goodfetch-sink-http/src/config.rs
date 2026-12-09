//! Boundary configuration parsing for first-party HTTP/SaaS Sink processes
//! (`principle-boundary-discipline`, `principle-type-system-discipline`,
//! ADRs 0026 and 0067).

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::foxhound::export::{ExportCompression, ExportFormat};
use goodfetch_protocol::foxhound::sink::{SchemaContract, SinkSchema};
use rustls::RootCertStore;
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::error::HttpSinkError;

/// Environment variable supplying the resolved destination secret (JSON object
/// or URI).
pub const ENV_DESTINATION: &str = "GOODFETCH_SINK_DESTINATION";
/// Environment variable supplying the target folder, sheet, table, or database.
pub const ENV_TARGET: &str = "GOODFETCH_SINK_TARGET";
/// Environment variable supplying an optional explicit database/base/namespace.
pub const ENV_DATABASE: &str = "GOODFETCH_SINK_DATABASE";
/// Environment variable supplying the configured Sink name (`sinks.<name>`).
pub const ENV_SINK_NAME: &str = "GOODFETCH_SINK_NAME";
/// Environment variable supplying Files-mode encoding and part-rolling JSON.
pub const ENV_FILES_JSON: &str = "GOODFETCH_SINK_FILES_JSON";
/// Environment variable supplying Schema contract/flatten settings JSON.
pub const ENV_SCHEMA_JSON: &str = "GOODFETCH_SINK_SCHEMA_JSON";

/// Default maximum Records per Export part in Files mode (ADR 0026).
pub const DEFAULT_FILES_MAX_RECORDS: usize = 100_000;
/// Default maximum bytes per Export part in Files mode (256 MiB; ADR 0026).
pub const DEFAULT_FILES_MAX_BYTES: usize = 256 * 1024 * 1024;
/// Default maximum open part age in milliseconds (5 minutes; ADR 0026).
pub const DEFAULT_FILES_MAX_AGE_MS: u64 = 5 * 60 * 1_000;

/// Branded bearer / OAuth access token kept in [`SecretString`] whose
/// [`fmt::Debug`] never prints secret bytes (ADR 0067).
#[derive(Clone)]
pub struct BearerToken(SecretString);

impl BearerToken {
    /// Wraps a non-empty bearer token.
    ///
    /// # Errors
    ///
    /// Returns [`HttpSinkError`] (`Permanent`) if `raw` is empty or whitespace.
    pub fn parse(raw: impl Into<String>) -> Result<Self, HttpSinkError> {
        let s = raw.into();
        if s.trim().is_empty() {
            return Err(HttpSinkError::config(
                "missing OAuth access token or API token in Sink destination",
            ));
        }
        Ok(Self(SecretString::from(s)))
    }

    /// Exposes the raw token strictly at the outbound HTTP Authorization boundary.
    #[must_use]
    pub fn expose(&self) -> &str {
        self.0.expose_secret()
    }

    /// Formats the `Authorization: Bearer <token>` header value.
    #[must_use]
    pub fn authorization_header(&self) -> String {
        format!("Bearer {}", self.0.expose_secret())
    }
}

impl fmt::Debug for BearerToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BearerToken(<redacted>)")
    }
}

/// Validated HTTP(S) API base URL without a trailing slash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiBaseUrl(String);

impl ApiBaseUrl {
    /// Parses and validates an `http://` or `https://` base URL.
    ///
    /// # Errors
    ///
    /// Returns [`HttpSinkError`] (`Permanent`) if `raw` is not a valid HTTP(S) URL.
    pub fn parse(raw: &str) -> Result<Self, HttpSinkError> {
        let trimmed = raw.trim();
        let parsed = Url::parse(trimmed)
            .map_err(|err| HttpSinkError::config(format!("invalid API base URL: {err}")))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(HttpSinkError::config(format!(
                "API base URL must use http or https scheme, got `{}`",
                parsed.scheme()
            )));
        }
        Ok(Self(trimmed.trim_end_matches('/').to_owned()))
    }

    /// Base URL string without trailing slash.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Joins `path` (with or without leading `/`) onto this base URL.
    #[must_use]
    pub fn join_path(&self, path: &str) -> String {
        let rel = path.trim_start_matches('/');
        if rel.is_empty() {
            self.0.clone()
        } else {
            format!("{}/{rel}", self.0)
        }
    }
}

/// Parsed destination secret accepted by all 7 HTTP/SaaS Sink processes.
///
/// Accepts either:
/// 1. A JSON object (including the `StoredOAuthToken` format written by
///    `goodfetch auth <provider>`, plus optional destination parameters such as
///    `api_base`, `upload_base`, `folder_id`, `spreadsheet_id`, `base_id`,
///    `database_id`, `drive_id`, `root_path`, `max_cells`).
/// 2. A URI string (`https://...` or `<provider>://...`) whose credentials come
///    from userinfo password or `access_token`/`token`/`api_key` query
///    parameters, and whose optional `api_base`/`endpoint`/`upload_base` and
///    resource IDs come from query parameters or path.
#[derive(Clone)]
pub struct DestinationConfig {
    /// Bearer / OAuth access token.
    pub token: BearerToken,
    /// Optional refresh token (kept redacted; refreshed by `#1200`).
    pub refresh_token: Option<SecretString>,
    /// Primary API base URL (overridable for local emulators).
    pub api_base: ApiBaseUrl,
    /// Optional separate upload/content API base URL (Google Drive, Dropbox, Box).
    pub upload_base: ApiBaseUrl,
    /// Resource identifier parsed from JSON fields, URL path, or query params
    /// (`folder_id`, `spreadsheet_id`, `base_id`, `database_id`, `drive_id`,
    /// `root_path`, `max_cells`, etc.).
    pub params: BTreeMap<String, String>,
    /// Raw destination text kept solely for secret redaction.
    raw_secret: SecretString,
}

impl fmt::Debug for DestinationConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DestinationConfig")
            .field("token", &self.token)
            .field("has_refresh_token", &self.refresh_token.is_some())
            .field("api_base", &self.api_base)
            .field("upload_base", &self.upload_base)
            .field("params", &self.params)
            .finish()
    }
}

impl DestinationConfig {
    /// Parses `raw` (from `GOODFETCH_SINK_DESTINATION`) with default API and
    /// upload base URLs for a provider.
    ///
    /// # Errors
    ///
    /// Returns [`HttpSinkError`] (`Permanent`) when `raw` is empty, malformed,
    /// missing an access token, or carries an invalid `api_base`/`upload_base`.
    pub fn parse(
        raw: &str,
        default_api_base: &str,
        default_upload_base: &str,
    ) -> Result<Self, HttpSinkError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(HttpSinkError::config(
                "Sink destination is empty; configure a Secret reference holding credentials",
            ));
        }
        if trimmed.starts_with('{') {
            Self::parse_json(trimmed, default_api_base, default_upload_base)
        } else {
            Self::parse_uri(trimmed, default_api_base, default_upload_base)
        }
    }

    fn parse_json(
        trimmed: &str,
        default_api_base: &str,
        default_upload_base: &str,
    ) -> Result<Self, HttpSinkError> {
        let obj: serde_json::Map<String, Value> = serde_json::from_str(trimmed)
            .map_err(|_| HttpSinkError::config("Sink destination JSON could not be parsed"))?;

        let token_str = obj
            .get("access_token")
            .or_else(|| obj.get("token"))
            .or_else(|| obj.get("api_key"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let token = BearerToken::parse(token_str)?;

        let refresh_token = obj
            .get("refresh_token")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(|s| SecretString::from(s.to_owned()));

        let api_raw = obj
            .get("api_base")
            .or_else(|| obj.get("endpoint"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(default_api_base);
        let api_base = ApiBaseUrl::parse(api_raw)?;

        let upload_raw = obj
            .get("upload_base")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                obj.get("api_base")
                    .or_else(|| obj.get("endpoint"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
            })
            .unwrap_or(default_upload_base);
        let upload_base = ApiBaseUrl::parse(upload_raw)?;

        let mut params = BTreeMap::new();
        for (k, v) in &obj {
            if matches!(
                k.as_str(),
                "access_token"
                    | "refresh_token"
                    | "token"
                    | "api_key"
                    | "client_secret"
                    | "secret"
                    | "password"
                    | "api_base"
                    | "upload_base"
                    | "endpoint"
            ) {
                continue;
            }
            match v {
                Value::String(s) => {
                    params.insert(k.clone(), s.clone());
                }
                Value::Number(n) => {
                    params.insert(k.clone(), n.to_string());
                }
                Value::Bool(b) => {
                    params.insert(k.clone(), b.to_string());
                }
                _ => {}
            }
        }

        Ok(Self {
            token,
            refresh_token,
            api_base,
            upload_base,
            params,
            raw_secret: SecretString::from(trimmed.to_owned()),
        })
    }

    fn parse_uri(
        trimmed: &str,
        default_api_base: &str,
        default_upload_base: &str,
    ) -> Result<Self, HttpSinkError> {
        let url = Url::parse(trimmed)
            .map_err(|_| HttpSinkError::config("Sink destination must be a valid URI or JSON"))?;

        let mut query_token: Option<String> = None;
        let mut query_refresh: Option<String> = None;
        let mut query_api_base: Option<String> = None;
        let mut query_upload_base: Option<String> = None;
        let mut params = BTreeMap::new();

        for (k, v) in url.query_pairs() {
            match k.as_ref() {
                "access_token" | "token" | "api_key" => {
                    if !v.trim().is_empty() {
                        query_token = Some(v.into_owned());
                    }
                }
                "refresh_token" => {
                    if !v.trim().is_empty() {
                        query_refresh = Some(v.into_owned());
                    }
                }
                "api_base" | "endpoint" => {
                    if !v.trim().is_empty() {
                        query_api_base = Some(v.into_owned());
                    }
                }
                "upload_base" => {
                    if !v.trim().is_empty() {
                        query_upload_base = Some(v.into_owned());
                    }
                }
                other => {
                    params.insert(other.to_owned(), v.into_owned());
                }
            }
        }

        let token_str = query_token
            .or_else(|| url.password().map(str::to_owned))
            .or_else(|| (!url.username().is_empty()).then(|| url.username().to_owned()))
            .unwrap_or_default();
        let token = BearerToken::parse(token_str)?;

        let derived_base = if matches!(url.scheme(), "http" | "https") {
            let host = url
                .host_str()
                .ok_or_else(|| HttpSinkError::config("destination HTTP URL has no host"))?;
            let port_suffix = url.port().map_or_else(String::new, |p| format!(":{p}"));
            Some(format!("{}://{host}{port_suffix}", url.scheme()))
        } else {
            None
        };

        let api_str = query_api_base
            .as_deref()
            .or(derived_base.as_deref())
            .unwrap_or(default_api_base);
        let api_base = ApiBaseUrl::parse(api_str)?;

        let upload_str = query_upload_base
            .as_deref()
            .or(query_api_base.as_deref())
            .or(derived_base.as_deref())
            .unwrap_or(default_upload_base);
        let upload_base = ApiBaseUrl::parse(upload_str)?;

        let path_trimmed = url.path().trim_matches('/');
        if !path_trimmed.is_empty() {
            params
                .entry("path".to_owned())
                .or_insert_with(|| path_trimmed.to_owned());
        }
        if !matches!(url.scheme(), "http" | "https")
            && let Some(host) = url.host_str()
            && !host.is_empty()
        {
            params
                .entry("host".to_owned())
                .or_insert_with(|| host.to_owned());
        }

        Ok(Self {
            token,
            refresh_token: query_refresh.map(SecretString::from),
            api_base,
            upload_base,
            params,
            raw_secret: SecretString::from(trimmed.to_owned()),
        })
    }

    /// Returns a named parameter from `params`, ignoring empty/whitespace values.
    #[must_use]
    pub fn param(&self, key: &str) -> Option<&str> {
        self.params
            .get(key)
            .map(String::as_str)
            .filter(|v| !v.trim().is_empty())
    }

    /// Collects all secret strings held by this config for redaction in logs
    /// and error responses (ADR 0067).
    #[must_use]
    pub fn secrets_for_redaction(&self) -> Vec<&str> {
        let mut out = vec![self.token.expose(), self.raw_secret.expose_secret()];
        if let Some(ref refresh) = self.refresh_token {
            out.push(refresh.expose_secret());
        }
        out
    }
}

/// Wire JSON representation of Files-mode settings passed via
/// `GOODFETCH_SINK_FILES_JSON`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilesEnvConfig {
    /// Export format (`jsonl` by default).
    #[serde(default = "default_export_format")]
    pub format: ExportFormat,
    /// Export compression (`zstd` by default).
    #[serde(default = "default_export_compression")]
    pub compression: ExportCompression,
    /// Maximum Records per part (`100_000` by default).
    #[serde(default = "default_max_records")]
    pub max_records: usize,
    /// Maximum buffered bytes per part (`256 MiB` by default).
    #[serde(default = "default_max_bytes")]
    pub max_bytes: usize,
    /// Maximum open part age in milliseconds (`300_000` by default).
    #[serde(default = "default_max_age_ms")]
    pub max_age_ms: u64,
}

const fn default_export_format() -> ExportFormat {
    ExportFormat::Jsonl
}

const fn default_export_compression() -> ExportCompression {
    ExportCompression::Zstd
}

const fn default_max_records() -> usize {
    DEFAULT_FILES_MAX_RECORDS
}

const fn default_max_bytes() -> usize {
    DEFAULT_FILES_MAX_BYTES
}

const fn default_max_age_ms() -> u64 {
    DEFAULT_FILES_MAX_AGE_MS
}

impl Default for FilesEnvConfig {
    fn default() -> Self {
        Self {
            format: ExportFormat::Jsonl,
            compression: ExportCompression::Zstd,
            max_records: DEFAULT_FILES_MAX_RECORDS,
            max_bytes: DEFAULT_FILES_MAX_BYTES,
            max_age_ms: DEFAULT_FILES_MAX_AGE_MS,
        }
    }
}

impl FilesEnvConfig {
    /// Parses `GOODFETCH_SINK_FILES_JSON` if non-empty, clamping bounds to at
    /// least 1.
    ///
    /// # Errors
    ///
    /// Returns [`HttpSinkError`] (`Permanent`) if `raw` is malformed JSON.
    pub fn parse_opt(raw: Option<&str>) -> Result<Self, HttpSinkError> {
        let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(Self::default());
        };
        let mut cfg: Self = serde_json::from_str(text).map_err(|err| {
            HttpSinkError::config(format!("invalid {ENV_FILES_JSON} JSON: {err}"))
        })?;
        cfg.max_records = cfg.max_records.max(1);
        cfg.max_bytes = cfg.max_bytes.max(1);
        cfg.max_age_ms = cfg.max_age_ms.max(1);
        Ok(cfg)
    }

    /// Maximum age as a [`Duration`].
    #[must_use]
    pub const fn max_age(&self) -> Duration {
        Duration::from_millis(self.max_age_ms)
    }
}

/// Parsed Schema configuration from `GOODFETCH_SINK_SCHEMA_JSON`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SchemaEnvConfig {
    /// Schema evolution contract (`evolve` by default).
    pub contract: SchemaContract,
    /// Whether nested objects are flattened into dotted keys.
    pub flatten: bool,
}

impl SchemaEnvConfig {
    /// Parses `GOODFETCH_SINK_SCHEMA_JSON` if non-empty.
    ///
    /// # Errors
    ///
    /// Returns [`HttpSinkError`] (`Permanent`) if `raw` is malformed JSON.
    pub fn parse_opt(raw: Option<&str>) -> Result<Self, HttpSinkError> {
        let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(Self::default());
        };
        let parsed: SinkSchema = serde_json::from_str(text).map_err(|err| {
            HttpSinkError::config(format!("invalid {ENV_SCHEMA_JSON} JSON: {err}"))
        })?;
        Ok(Self {
            contract: parsed.contract.unwrap_or_default(),
            flatten: parsed.flatten.unwrap_or(false),
        })
    }
}

/// Process environment inputs read once at startup.
#[derive(Clone)]
pub struct ProcessEnv {
    /// Resolved destination secret (`GOODFETCH_SINK_DESTINATION`).
    pub destination: SecretString,
    /// Target folder / sheet / table / database (`GOODFETCH_SINK_TARGET`).
    pub target: String,
    /// Optional explicit database / base / namespace (`GOODFETCH_SINK_DATABASE`).
    pub database: Option<String>,
    /// Configured Sink name (`GOODFETCH_SINK_NAME`).
    pub sink_name: String,
    /// Parsed Files-mode configuration (`GOODFETCH_SINK_FILES_JSON`).
    pub files: FilesEnvConfig,
    /// Parsed Schema configuration (`GOODFETCH_SINK_SCHEMA_JSON`).
    pub schema: SchemaEnvConfig,
}

impl fmt::Debug for ProcessEnv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProcessEnv")
            .field("destination", &"<redacted>")
            .field("target", &self.target)
            .field("database", &self.database)
            .field("sink_name", &self.sink_name)
            .field("files", &self.files)
            .field("schema", &self.schema)
            .finish()
    }
}

/// Builds a pure-Rust rustls (`ring` + `webpki-roots`) HTTP client with
/// explicit connect/request timeouts and no system proxy surprises.
///
/// # Errors
///
/// Returns [`HttpSinkError`] (`Permanent`) if TLS or client setup fails.
pub fn build_http_client(timeout: Duration) -> Result<reqwest::Client, HttpSinkError> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|err| HttpSinkError::config(format!("failed to configure TLS versions: {err}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .no_proxy()
        .connect_timeout(Duration::from_secs(10))
        .timeout(timeout)
        .build()
        .map_err(|err| HttpSinkError::config(format!("failed to build HTTP client: {err}")))
}

#[cfg(test)]
mod tests {
    use goodfetch_protocol::foxhound::export::{ExportCompression, ExportFormat};
    use goodfetch_protocol::foxhound::sink::SchemaContract;

    use super::{DestinationConfig, FilesEnvConfig, SchemaEnvConfig};

    #[test]
    fn parses_stored_oauth_json_and_masks_debug() {
        let raw = r#"{
            "provider": "google_drive",
            "token_type": "Bearer",
            "access_token": "secret-access-123",
            "refresh_token": "secret-refresh-456",
            "api_base": "http://127.0.0.1:9000/",
            "folder_id": "folder-abc"
        }"#;
        let cfg = DestinationConfig::parse(
            raw,
            "https://www.googleapis.com",
            "https://www.googleapis.com",
        )
        .unwrap();
        assert_eq!(cfg.token.expose(), "secret-access-123");
        assert_eq!(cfg.api_base.as_str(), "http://127.0.0.1:9000");
        assert_eq!(cfg.upload_base.as_str(), "http://127.0.0.1:9000");
        assert_eq!(cfg.param("folder_id"), Some("folder-abc"));
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("secret-access-123"));
        assert!(!dbg.contains("secret-refresh-456"));
    }

    #[test]
    fn parses_uri_with_query_token_and_endpoint() {
        let raw =
            "airtable://appBase123/tblProducts?access_token=pat-xyz&api_base=http://127.0.0.1:8080";
        let cfg =
            DestinationConfig::parse(raw, "https://api.airtable.com", "https://api.airtable.com")
                .unwrap();
        assert_eq!(cfg.token.expose(), "pat-xyz");
        assert_eq!(cfg.api_base.as_str(), "http://127.0.0.1:8080");
        assert_eq!(cfg.param("host"), Some("appBase123"));
        assert_eq!(cfg.param("path"), Some("tblProducts"));
    }

    #[test]
    fn parses_files_and_schema_env_configs() {
        let files = FilesEnvConfig::parse_opt(Some(
            r#"{"format":"csv","compression":"gzip","max_records":5,"max_bytes":1024,"max_age_ms":5000}"#,
        ))
        .unwrap();
        assert_eq!(files.format, ExportFormat::Csv);
        assert_eq!(files.compression, ExportCompression::Gzip);
        assert_eq!(files.max_records, 5);
        assert_eq!(files.max_bytes, 1024);
        assert_eq!(files.max_age_ms, 5000);

        let schema =
            SchemaEnvConfig::parse_opt(Some(r#"{"contract":"freeze","flatten":true}"#)).unwrap();
        assert_eq!(schema.contract, SchemaContract::Freeze);
        assert!(schema.flatten);
    }
}
