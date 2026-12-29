//! Azure Blob Storage Block Blob primitives (`SharedKey` HMAC-SHA256 signing
//! including `If-Match`/`If-None-Match` in canonical `StringToSign`, SAS token
//! auth, `PutBlob` / `PutBlock` / `PutBlockList`, conditional PUT, GET with
//! `ETag`, paginated `ListBlobs`, and XML error translation).

use std::time::SystemTime;

use hmac::{Hmac, Mac as _};
use hyper::body::Bytes;
use hyper::header::HeaderValue;
use hyper::{Method, Request};
use secrecy::{ExposeSecret as _, SecretString};
use sha2::Sha256;
use url::Url;

use super::s3::xml_tag;
use super::url::{ObjectLocation, encode_component, encode_path};
use super::{PutCondition, StoreError, StoreKind};

const AZURE_STORAGE_VERSION: &str = "2020-10-02";

/// Azurite's well-known local emulator endpoint and `devstoreaccount1` key.
pub(super) const AZURITE_DEFAULT_ENDPOINT: &str = "http://127.0.0.1:10000/devstoreaccount1";
pub(super) const AZURITE_DEFAULT_ACCOUNT: &str = "devstoreaccount1";
pub(super) const AZURITE_DEFAULT_KEY: &str =
    "Eby8vdM02xNOcqFlqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/K1SZFPTOtr/KBHBeksoGMGw==";

/// Azure Blob authentication resolved from Secret references or Sink URLs.
#[derive(Clone)]
pub(crate) enum AzureAuth {
    /// Account name + Base64-encoded `SharedKey`.
    SharedKey { account: String, key: SecretString },
    /// SAS query token (without leading `?`).
    SasToken(SecretString),
}

/// Azure Blob configuration resolved from Checkpoint settings or Sink URLs.
#[derive(Clone)]
pub(crate) struct AzureConfig {
    pub(crate) endpoint: Option<String>,
    pub(crate) account: Option<String>,
    pub(crate) auth: Option<AzureAuth>,
}

impl std::fmt::Debug for AzureConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AzureConfig")
            .field("endpoint", &self.endpoint)
            .field("account", &self.account)
            .finish_non_exhaustive()
    }
}

impl AzureConfig {
    /// Returns the validated HTTP(S) base endpoint URL for open-time egress judging.
    pub(super) fn endpoint_url(&self) -> Result<Url, StoreError> {
        let base = match (&self.endpoint, &self.account) {
            (Some(endpoint), _) => endpoint.trim_end_matches('/').to_owned(),
            (None, Some(account)) if !account.is_empty() => {
                format!("https://{account}.blob.core.windows.net")
            }
            (None, _) => {
                return Err(StoreError::InvalidConfig(
                    "Azure Blob storage requires an `endpoint` or `account`".to_owned(),
                ));
            }
        };
        let url = Url::parse(&base)
            .map_err(|error| StoreError::InvalidConfig(format!("Azure URL: {error}")))?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            return Err(StoreError::InvalidConfig(format!(
                "Azure endpoint `{base}` must be an http or https URL with a host"
            )));
        }
        Ok(url)
    }

    pub(crate) fn blob_url(
        &self,
        object: &ObjectLocation,
        extra_query: &[(&str, &str)],
    ) -> Result<Url, StoreError> {
        let base = self.endpoint_url()?;
        let base_str = base.as_str().trim_end_matches('/');
        let container = encode_component(&object.bucket);
        let blob = encode_path(&object.key);
        let mut raw = format!("{base_str}/{container}/{blob}");
        self.append_query(&mut raw, extra_query);
        Url::parse(&raw).map_err(|error| StoreError::InvalidConfig(format!("Azure URL: {error}")))
    }

    pub(super) fn list_url(
        &self,
        container: &str,
        prefix: &str,
        marker: Option<&str>,
    ) -> Result<Url, StoreError> {
        let base = self.endpoint_url()?;
        let base_str = base.as_str().trim_end_matches('/');
        let container = encode_component(container);
        let mut raw = format!("{base_str}/{container}");
        let mut query = vec![("restype", "container"), ("comp", "list")];
        if !prefix.is_empty() {
            query.push(("prefix", prefix));
        }
        if let Some(m) = marker {
            query.push(("marker", m));
        }
        self.append_query(&mut raw, &query);
        Url::parse(&raw)
            .map_err(|error| StoreError::InvalidConfig(format!("Azure list URL: {error}")))
    }

    fn append_query(&self, raw: &mut String, extra_query: &[(&str, &str)]) {
        let mut sep = '?';
        for (k, v) in extra_query {
            use std::fmt::Write as _;
            let _ = write!(raw, "{sep}{}={}", encode_component(k), encode_component(v));
            sep = '&';
        }
        if let Some(AzureAuth::SasToken(sas)) = &self.auth {
            let trimmed = sas.expose_secret().trim_start_matches('?');
            if !trimmed.is_empty() {
                raw.push(sep);
                raw.push_str(trimmed);
            }
        }
    }

    pub(crate) fn signed_request(
        &self,
        method: &Method,
        url: &Url,
        extra_headers: &[(&str, &str)],
        body: Bytes,
        now: SystemTime,
    ) -> Result<Request<Bytes>, StoreError> {
        let date = httpdate::fmt_http_date(now);
        // Per Azure Storage API (2015-02-21+): Content-Length in StringToSign
        // MUST be empty when body length is 0.
        let content_length_for_sign = if body.is_empty() {
            String::new()
        } else {
            body.len().to_string()
        };
        let mut ms_headers: Vec<(String, String)> = vec![
            ("x-ms-date".to_owned(), date.clone()),
            ("x-ms-version".to_owned(), AZURE_STORAGE_VERSION.to_owned()),
        ];
        let mut content_type = String::new();
        let mut if_match = String::new();
        let mut if_none_match = String::new();
        for (name, value) in extra_headers {
            let lower = name.to_ascii_lowercase();
            match lower.as_str() {
                "content-type" => (*value).clone_into(&mut content_type),
                "if-match" => (*value).clone_into(&mut if_match),
                "if-none-match" => (*value).clone_into(&mut if_none_match),
                _ if lower.starts_with("x-ms-") => {
                    ms_headers.push((lower, (*value).to_owned()));
                }
                _ => {}
            }
        }
        ms_headers.sort_by(|a, b| a.0.cmp(&b.0));

        let mut builder = Request::builder()
            .method(method.clone())
            .uri(url.as_str())
            .header("x-ms-date", &date)
            .header("x-ms-version", AZURE_STORAGE_VERSION);
        if !body.is_empty() {
            builder = builder.header("content-length", &content_length_for_sign);
        } else if *method == Method::PUT {
            builder = builder.header("content-length", "0");
        }
        for (name, value) in extra_headers {
            builder = builder.header(*name, *value);
        }

        if let Some(AzureAuth::SharedKey { account, key }) = &self.auth {
            let auth_header = shared_key_authorization(
                method.as_str(),
                &content_length_for_sign,
                &content_type,
                &if_match,
                &if_none_match,
                &ms_headers,
                account,
                url,
                key.expose_secret(),
            )?;
            let mut val = HeaderValue::from_str(&auth_header).map_err(|_| {
                StoreError::InvalidConfig("invalid Azure Authorization header".to_owned())
            })?;
            val.set_sensitive(true);
            builder = builder.header("authorization", val);
        }

        builder
            .body(body)
            .map_err(|error| StoreError::InvalidConfig(error.to_string()))
    }
}

/// Converts `condition` into the optional Azure Blob precondition header `(name, value)`.
pub(super) fn condition_header(
    condition: &PutCondition,
) -> Result<Option<(&'static str, &str)>, StoreError> {
    match condition {
        PutCondition::Overwrite => Ok(None),
        PutCondition::Create => Ok(Some(("if-none-match", "*"))),
        PutCondition::Update(version) => {
            let Some(etag) = version.etag.as_deref().filter(|s| !s.is_empty()) else {
                return Err(StoreError::ConditionalUnsupported {
                    store: StoreKind::Azure,
                });
            };
            Ok(Some(("if-match", etag)))
        }
    }
}

/// Computes `Authorization: SharedKey <account>:<signature>` per Azure Blob Storage REST API.
#[expect(
    clippy::too_many_arguments,
    reason = "maps 1:1 to Azure SharedKey canonical StringToSign fields"
)]
pub(super) fn shared_key_authorization(
    method: &str,
    content_length: &str,
    content_type: &str,
    if_match: &str,
    if_none_match: &str,
    ms_headers: &[(String, String)],
    account: &str,
    url: &Url,
    base64_key: &str,
) -> Result<String, StoreError> {
    let decoded_key = data_encoding::BASE64
        .decode(base64_key.trim().as_bytes())
        .map_err(|_| {
            StoreError::InvalidConfig("the Azure account key is not valid Base64".to_owned())
        })?;
    let mut canonicalized_headers = String::new();
    for (name, value) in ms_headers {
        canonicalized_headers.push_str(name);
        canonicalized_headers.push(':');
        canonicalized_headers.push_str(value.trim());
        canonicalized_headers.push('\n');
    }
    let canonicalized_path = format!("/{account}{}", url.path());
    let mut query_pairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.into_owned()))
        .collect();
    query_pairs.sort();
    let mut canonicalized_resource = canonicalized_path;
    for (k, v) in query_pairs {
        canonicalized_resource.push('\n');
        canonicalized_resource.push_str(&k);
        canonicalized_resource.push(':');
        canonicalized_resource.push_str(&v);
    }

    // StringToSign for Blob Service (version 2009-09-19 and later):
    // 1: VERB
    // 2: Content-Encoding
    // 3: Content-Language
    // 4: Content-Length
    // 5: Content-MD5
    // 6: Content-Type
    // 7: Date
    // 8: If-Modified-Since
    // 9: If-Match
    // 10: If-None-Match
    // 11: If-Unmodified-Since
    // 12: Range
    // 13+: CanonicalizedHeaders + CanonicalizedResource
    let string_to_sign = format!(
        "{method}\n\n\n{content_length}\n\n{content_type}\n\n\n{if_match}\n{if_none_match}\n\n\n{canonicalized_headers}{canonicalized_resource}"
    );
    let mut mac = Hmac::<Sha256>::new_from_slice(&decoded_key)
        .expect("invariant: HMAC accepts any key length");
    mac.update(string_to_sign.as_bytes());
    let signature = data_encoding::BASE64.encode(&mac.finalize().into_bytes());
    Ok(format!("SharedKey {account}:{signature}"))
}

/// Parsed page from Azure Blob `ListBlobs` XML response.
pub(super) struct ListPage {
    pub(super) keys: Vec<String>,
    pub(super) next_marker: Option<String>,
}

/// Parses an Azure `<EnumerationResults>` XML body into blob names and next marker.
pub(super) fn parse_list_xml(body: &str) -> ListPage {
    let mut keys = Vec::new();
    let mut cursor = body;
    while let Some(start) = cursor.find("<Blob>") {
        let after = &cursor[start + "<Blob>".len()..];
        let Some(end) = after.find("</Blob>") else {
            break;
        };
        if let Some(name) = xml_tag(&after[..end], "Name") {
            keys.push(name);
        }
        cursor = &after[end + "</Blob>".len()..];
    }
    let next_marker = xml_tag(body, "NextMarker").filter(|m| !m.is_empty());
    ListPage { keys, next_marker }
}

/// Builds the `<BlockList>` XML body for committing uploaded blocks.
pub(super) fn block_list_xml(block_ids: &[String]) -> Bytes {
    let mut xml = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?><BlockList>");
    for id in block_ids {
        use std::fmt::Write as _;
        let _ = write!(xml, "<Latest>{id}</Latest>");
    }
    xml.push_str("</BlockList>");
    Bytes::from(xml)
}

/// Translates an Azure Blob Storage error response at one translation point (ADR 0127).
pub(crate) fn translate_error(status: u16, body: &str, header_code: Option<&str>) -> StoreError {
    let code = header_code
        .map(str::to_owned)
        .or_else(|| xml_tag(body, "Code"));
    match (status, code.as_deref()) {
        (_, Some("BlobNotFound" | "ResourceNotFound")) | (404, None) => StoreError::NotFound {
            store: StoreKind::Azure,
        },
        (_, Some("ContainerNotFound")) => StoreError::BucketNotFound {
            store: StoreKind::Azure,
        },
        (_, Some("AuthenticationFailed" | "InvalidAuthenticationInfo")) | (401, _) => {
            StoreError::InvalidCredentials {
                store: StoreKind::Azure,
            }
        }
        (
            _,
            Some(
                "AuthorizationFailure"
                | "AuthorizationPermissionMismatch"
                | "InsufficientAccountPermissions",
            ),
        )
        | (403, None) => StoreError::AccessDenied {
            store: StoreKind::Azure,
        },
        (
            _,
            Some(
                "ConditionNotMet"
                | "BlobAlreadyExists"
                | "LeaseIdMissing"
                | "LeaseIdMismatchWithBlobOperation",
            ),
        )
        | (409 | 412, _) => StoreError::PreconditionFailed {
            store: StoreKind::Azure,
        },
        (_, Some("UnsupportedHeader" | "NotImplemented")) | (501, _) => {
            StoreError::ConditionalUnsupported {
                store: StoreKind::Azure,
            }
        }
        (410, _) => StoreError::Gone {
            store: StoreKind::Azure,
        },
        (_, Some("ServerBusy" | "OperationTimedOut")) | (429, _) => StoreError::Throttled {
            store: StoreKind::Azure,
        },
        (_, Some("InternalError")) | (500 | 502 | 503 | 504, None) => StoreError::Transient {
            store: StoreKind::Azure,
            status,
        },
        _ => StoreError::Unrecognized {
            store: StoreKind::Azure,
            status,
            code,
        },
    }
}
