//! Google Cloud Storage JSON API primitives (media upload with
//! `ifGenerationMatch`, media download + metadata fallback, paginated object
//! listing, RS256 service-account JWT token exchange with caching and zero IMDS
//! probes, and JSON error translation).

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::sync::AsyncMutex;
use data_encoding::BASE64URL_NOPAD;
use hyper::body::Bytes;
use hyper::header::HeaderValue;
use hyper::{Method, Request};
use rustls::SignatureScheme;
use rustls::pki_types::PrivateKeyDer;
use rustls::pki_types::pem::PemObject as _;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use super::url::{ObjectLocation, encode_component};
use super::{ObjectVersion, PutCondition, StoreError, StoreKind};

const DEFAULT_GCS_ENDPOINT: &str = "https://storage.googleapis.com";
const DEFAULT_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";
const GCS_SCOPE: &str = "https://www.googleapis.com/auth/devstorage.read_write";
const ASSERTION_LIFETIME_SECS: u64 = 3600;

/// Cached `OAuth2` Bearer access token obtained via service-account JWT exchange.
#[derive(Clone)]
struct CachedToken {
    token: SecretString,
    expires_at: SystemTime,
}

/// Google service account key parsed from JSON, with an in-memory cached `OAuth2`
/// access token exchanged over `http_client` (zero IMDS probes, ADR 0043).
#[derive(Clone)]
pub(crate) struct ServiceAccountAuth {
    client_email: String,
    private_key: SecretString,
    private_key_id: Option<String>,
    token_uri: Url,
    cached: Arc<AsyncMutex<Option<CachedToken>>>,
}

impl std::fmt::Debug for ServiceAccountAuth {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ServiceAccountAuth")
            .field("client_email", &self.client_email)
            .field("token_uri", &self.token_uri.as_str())
            .finish_non_exhaustive()
    }
}

impl ServiceAccountAuth {
    /// Parses and validates a Google `service_account` JSON key up front.
    pub(crate) fn parse(text: &str) -> Result<Self, StoreError> {
        let file: Value = serde_json::from_str(text).map_err(|_| {
            StoreError::InvalidConfig("GCS service_account_key is not valid JSON".to_owned())
        })?;
        let field = |name: &str| file.get(name).and_then(Value::as_str);
        match field("type") {
            Some("service_account") => {}
            Some(other) => {
                return Err(StoreError::InvalidConfig(format!(
                    "GCS service_account_key has unsupported `type` `{other}`"
                )));
            }
            None => {
                return Err(StoreError::InvalidConfig(
                    "GCS service_account_key is missing `type`".to_owned(),
                ));
            }
        }
        let (Some(client_email), Some(private_key)) = (field("client_email"), field("private_key"))
        else {
            return Err(StoreError::InvalidConfig(
                "GCS service_account_key is missing `client_email` or `private_key`".to_owned(),
            ));
        };
        let raw_token_uri = field("token_uri").unwrap_or(DEFAULT_TOKEN_URI);
        let token_uri = Url::parse(raw_token_uri).map_err(|error| {
            StoreError::InvalidConfig(format!("GCS service_account_key `token_uri`: {error}"))
        })?;
        if !matches!(token_uri.scheme(), "http" | "https") || token_uri.host_str().is_none() {
            return Err(StoreError::InvalidConfig(
                "GCS service_account_key `token_uri` must be an http or https URL with a host"
                    .to_owned(),
            ));
        }
        let account = Self {
            client_email: client_email.to_owned(),
            private_key: SecretString::from(private_key.to_owned()),
            private_key_id: field("private_key_id").map(str::to_owned),
            token_uri,
            cached: Arc::new(AsyncMutex::new(None)),
        };
        // Validate that the private key loads and supports RS256 up front.
        let _ = account.load_signer()?;
        Ok(account)
    }

    pub(crate) fn token_uri(&self) -> &Url {
        &self.token_uri
    }

    fn load_signer(&self) -> Result<Box<dyn rustls::sign::Signer>, StoreError> {
        let der = PrivateKeyDer::from_pem_slice(self.private_key.expose_secret().as_bytes())
            .map_err(|_| {
                StoreError::InvalidConfig(
                    "GCS service_account_key `private_key` is not a valid PEM private key"
                        .to_owned(),
                )
            })?;
        crate::tls::ring_provider()
            .key_provider
            .load_private_key(der)
            .ok()
            .and_then(|key| key.choose_scheme(&[SignatureScheme::RSA_PKCS1_SHA256]))
            .ok_or_else(|| {
                StoreError::InvalidConfig(
                    "GCS service_account_key `private_key` is not an RSA key usable for RS256"
                        .to_owned(),
                )
            })
    }

    /// Signs an RFC 7523 RS256 JWT assertion for `now` (seconds since UNIX epoch).
    pub(crate) fn sign_assertion(&self, now: SystemTime) -> Result<SecretString, StoreError> {
        let signer = self.load_signer()?;
        let now_secs = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let mut header = json!({ "alg": "RS256", "typ": "JWT" });
        if let Some(id) = &self.private_key_id {
            header["kid"] = Value::from(id.as_str());
        }
        let claims = json!({
            "iss": self.client_email,
            "scope": GCS_SCOPE,
            "aud": self.token_uri.as_str(),
            "iat": now_secs,
            "exp": now_secs.saturating_add(ASSERTION_LIFETIME_SECS),
        });
        let encode = |value: &Value| BASE64URL_NOPAD.encode(value.to_string().as_bytes());
        let signing_input = format!("{}.{}", encode(&header), encode(&claims));
        let signature = signer.sign(signing_input.as_bytes()).map_err(|_| {
            StoreError::InvalidConfig("GCS service_account_key failed to sign RS256 JWT".to_owned())
        })?;
        Ok(SecretString::from(format!(
            "{signing_input}.{}",
            BASE64URL_NOPAD.encode(&signature)
        )))
    }

    /// Builds the `application/x-www-form-urlencoded` JWT-bearer exchange request.
    pub(crate) fn token_request(&self, now: SystemTime) -> Result<Request<Bytes>, StoreError> {
        let assertion = self.sign_assertion(now)?;
        let body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer")
            .append_pair("assertion", assertion.expose_secret())
            .finish();
        Request::builder()
            .method(Method::POST)
            .uri(self.token_uri.as_str())
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Bytes::from(body))
            .map_err(|error| StoreError::InvalidConfig(error.to_string()))
    }

    /// Returns a fresh cached token if still valid, else executes `exchange`
    /// under a lock to populate the cache.
    pub(super) async fn bearer_token<F, Fut>(
        &self,
        now: SystemTime,
        exchange: F,
    ) -> Result<SecretString, StoreError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<Bytes, StoreError>>,
    {
        let mut guard = self.cached.lock().await;
        if let Some(cached) = guard.as_ref()
            && now < cached.expires_at
        {
            return Ok(cached.token.clone());
        }
        let response_body = exchange().await?;
        let parsed: TokenResponse =
            serde_json::from_slice(&response_body).map_err(|_| StoreError::InvalidCredentials {
                store: StoreKind::Gcs,
            })?;
        let Some(access_token) = parsed.access_token.filter(|t| !t.is_empty()) else {
            return Err(StoreError::InvalidCredentials {
                store: StoreKind::Gcs,
            });
        };
        let expires_in = parsed.expires_in.unwrap_or(ASSERTION_LIFETIME_SECS);
        let refresh_margin = (expires_in / 10).min(60);
        let ttl = expires_in.saturating_sub(refresh_margin);
        let token = SecretString::from(access_token);
        *guard = Some(CachedToken {
            token: token.clone(),
            expires_at: now + Duration::from_secs(ttl),
        });
        Ok(token)
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    expires_in: Option<u64>,
}

/// GCS authentication mode. `None` sends unauthenticated requests with zero
/// implicit cloud IMDS/metadata probes (ADR 0043).
#[derive(Clone)]
pub(crate) enum GcsAuth {
    None,
    Bearer(SecretString),
    ServiceAccount(ServiceAccountAuth),
}

/// GCS configuration resolved from Checkpoint settings or a Sink destination URL.
#[derive(Clone)]
pub(crate) struct GcsConfig {
    pub(crate) endpoint: Option<String>,
    pub(crate) auth: GcsAuth,
}

impl std::fmt::Debug for GcsConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GcsConfig")
            .field("endpoint", &self.endpoint)
            .finish_non_exhaustive()
    }
}

impl GcsConfig {
    fn base(&self) -> &str {
        self.endpoint
            .as_deref()
            .unwrap_or(DEFAULT_GCS_ENDPOINT)
            .trim_end_matches('/')
    }

    /// Returns all concrete HTTP(S) endpoint URLs this GCS config may contact
    /// (the storage base endpoint, plus `token_uri` when using a service account).
    pub(super) fn endpoint_urls(&self) -> Result<Vec<Url>, StoreError> {
        let base = self.base();
        let storage_url = Url::parse(base)
            .map_err(|error| StoreError::InvalidConfig(format!("GCS URL: {error}")))?;
        if !matches!(storage_url.scheme(), "http" | "https") || storage_url.host_str().is_none() {
            return Err(StoreError::InvalidConfig(format!(
                "GCS endpoint `{base}` must be an http or https URL with a host"
            )));
        }
        let mut urls = vec![storage_url];
        if let GcsAuth::ServiceAccount(sa) = &self.auth {
            urls.push(sa.token_uri().clone());
        }
        Ok(urls)
    }

    pub(super) fn upload_url(
        &self,
        object: &ObjectLocation,
        condition: &PutCondition,
    ) -> Result<Url, StoreError> {
        let bucket = encode_component(&object.bucket);
        let name = encode_component(&object.key);
        let mut raw = format!(
            "{}/upload/storage/v1/b/{bucket}/o?uploadType=media&name={name}",
            self.base()
        );
        match condition {
            PutCondition::Overwrite => {}
            PutCondition::Create => raw.push_str("&ifGenerationMatch=0"),
            PutCondition::Update(version) => {
                let Some(gen_val) = version.generation.as_deref().filter(|s| !s.is_empty()) else {
                    return Err(StoreError::ConditionalUnsupported {
                        store: StoreKind::Gcs,
                    });
                };
                raw.push_str("&ifGenerationMatch=");
                raw.push_str(&encode_component(gen_val));
            }
        }
        Url::parse(&raw).map_err(|error| StoreError::InvalidConfig(format!("GCS URL: {error}")))
    }

    pub(super) fn download_url(&self, object: &ObjectLocation) -> Result<Url, StoreError> {
        let bucket = encode_component(&object.bucket);
        let name = encode_component(&object.key);
        let raw = format!("{}/storage/v1/b/{bucket}/o/{name}?alt=media", self.base());
        Url::parse(&raw).map_err(|error| StoreError::InvalidConfig(format!("GCS URL: {error}")))
    }

    pub(super) fn metadata_url(&self, object: &ObjectLocation) -> Result<Url, StoreError> {
        let bucket = encode_component(&object.bucket);
        let name = encode_component(&object.key);
        let raw = format!("{}/storage/v1/b/{bucket}/o/{name}", self.base());
        Url::parse(&raw).map_err(|error| StoreError::InvalidConfig(format!("GCS URL: {error}")))
    }

    pub(super) fn list_url(
        &self,
        bucket: &str,
        prefix: &str,
        page_token: Option<&str>,
    ) -> Result<Url, StoreError> {
        let bucket = encode_component(bucket);
        let mut raw = format!("{}/storage/v1/b/{bucket}/o", self.base());
        let mut sep = '?';
        if !prefix.is_empty() {
            raw.push(sep);
            raw.push_str("prefix=");
            raw.push_str(&encode_component(prefix));
            sep = '&';
        }
        if let Some(token) = page_token {
            raw.push(sep);
            raw.push_str("pageToken=");
            raw.push_str(&encode_component(token));
        }
        Url::parse(&raw)
            .map_err(|error| StoreError::InvalidConfig(format!("GCS list URL: {error}")))
    }

    pub(super) fn request_with_token(
        method: Method,
        url: &Url,
        content_type: Option<&str>,
        token: Option<&SecretString>,
        body: Bytes,
    ) -> Result<Request<Bytes>, StoreError> {
        let mut builder = Request::builder().method(method).uri(url.as_str());
        if let Some(ct) = content_type {
            builder = builder.header("content-type", ct);
        }
        if let Some(token) = token {
            let mut value = HeaderValue::from_str(&format!("Bearer {}", token.expose_secret()))
                .map_err(|_| {
                    StoreError::InvalidConfig(
                        "the GCS access token holds characters no HTTP header may carry".to_owned(),
                    )
                })?;
            value.set_sensitive(true);
            builder = builder.header("authorization", value);
        }
        builder
            .body(body)
            .map_err(|error| StoreError::InvalidConfig(error.to_string()))
    }
}

/// Parses GCS JSON object metadata (`GET /storage/v1/b/{b}/o/{k}`) for
/// `generation` and `etag` (fallback when `?alt=media` omits `x-goog-generation`).
pub(super) fn parse_metadata_json(body: &[u8]) -> ObjectVersion {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return ObjectVersion::default();
    };
    let generation = value.get("generation").and_then(|v| match v {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    });
    let etag = value
        .get("etag")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    ObjectVersion { etag, generation }
}

/// Parsed page from GCS JSON `objects.list`.
pub(super) struct ListPage {
    pub(super) keys: Vec<String>,
    pub(super) next_page_token: Option<String>,
}

#[derive(Deserialize)]
struct GcsListResponse {
    #[serde(default)]
    items: Vec<GcsListItem>,
    #[serde(rename = "nextPageToken")]
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
struct GcsListItem {
    name: Option<String>,
}

/// Parses a GCS JSON `objects.list` response body into object names and next `pageToken`.
pub(super) fn parse_list_json(body: &[u8]) -> Result<ListPage, StoreError> {
    let parsed: GcsListResponse =
        serde_json::from_slice(body).map_err(|_| StoreError::Unrecognized {
            store: StoreKind::Gcs,
            status: 200,
            code: Some("InvalidListJson".to_owned()),
        })?;
    let keys = parsed
        .items
        .into_iter()
        .filter_map(|item| item.name)
        .collect();
    let next_page_token = parsed.next_page_token.filter(|token| !token.is_empty());
    Ok(ListPage {
        keys,
        next_page_token,
    })
}

#[derive(Deserialize)]
struct GcsErrorEnvelope {
    error: Option<GcsErrorBody>,
}

#[derive(Deserialize)]
struct GcsErrorBody {
    errors: Option<Vec<GcsErrorItem>>,
    status: Option<String>,
}

#[derive(Deserialize)]
struct GcsErrorItem {
    reason: Option<String>,
}

/// Translates a GCS JSON API error response at one translation point (ADR 0127).
pub(crate) fn translate_error(status: u16, body: &str) -> StoreError {
    let parsed = serde_json::from_str::<GcsErrorEnvelope>(body)
        .ok()
        .and_then(|env| env.error);
    let reason = parsed
        .as_ref()
        .and_then(|err| err.errors.as_ref())
        .and_then(|items| items.first())
        .and_then(|item| item.reason.clone())
        .or_else(|| parsed.and_then(|err| err.status));

    match (status, reason.as_deref()) {
        (_, Some("notFound" | "NOT_FOUND")) | (404, None) => StoreError::NotFound {
            store: StoreKind::Gcs,
        },
        (_, Some("authError" | "UNAUTHENTICATED")) | (401, _) => StoreError::InvalidCredentials {
            store: StoreKind::Gcs,
        },
        (_, Some("forbidden" | "PERMISSION_DENIED" | "insufficientPermissions")) | (403, None) => {
            StoreError::AccessDenied {
                store: StoreKind::Gcs,
            }
        }
        (_, Some("conditionNotMet" | "FAILED_PRECONDITION" | "conflict" | "ALREADY_EXISTS"))
        | (409 | 412, _) => StoreError::PreconditionFailed {
            store: StoreKind::Gcs,
        },
        (_, Some("UNIMPLEMENTED" | "notImplemented")) | (501, _) => {
            StoreError::ConditionalUnsupported {
                store: StoreKind::Gcs,
            }
        }
        (410, _) => StoreError::Gone {
            store: StoreKind::Gcs,
        },
        (
            _,
            Some(
                "rateLimitExceeded"
                | "userRateLimitExceeded"
                | "quotaExceeded"
                | "RESOURCE_EXHAUSTED",
            ),
        )
        | (429, _) => StoreError::Throttled {
            store: StoreKind::Gcs,
        },
        (_, Some("backendError" | "internalError" | "UNAVAILABLE" | "INTERNAL"))
        | (500 | 502 | 503 | 504, None) => StoreError::Transient {
            store: StoreKind::Gcs,
            status,
        },
        _ => StoreError::Unrecognized {
            store: StoreKind::Gcs,
            status,
            code: reason,
        },
    }
}

/// Translates an `OAuth2` token endpoint error response (`error` JSON field or HTTP status).
pub(super) fn translate_token_error(status: u16, body: &str) -> StoreError {
    let code = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_owned));
    match (status, code.as_deref()) {
        (_, Some("invalid_grant" | "invalid_client" | "unauthorized_client")) | (400 | 401, _) => {
            StoreError::InvalidCredentials {
                store: StoreKind::Gcs,
            }
        }
        (403, _) => StoreError::AccessDenied {
            store: StoreKind::Gcs,
        },
        (429, _) => StoreError::Throttled {
            store: StoreKind::Gcs,
        },
        (500 | 502 | 503 | 504, _) => StoreError::Transient {
            store: StoreKind::Gcs,
            status,
        },
        _ => StoreError::Unrecognized {
            store: StoreKind::Gcs,
            status,
            code,
        },
    }
}
