//! S3 and S3-compatible object-storage primitives (AWS `SigV4`, single-PUT,
//! conditional PUT, multipart upload with abort-on-error, GET with `ETag`,
//! paginated `ListObjectsV2`, and XML error translation).

use std::time::SystemTime;

use hyper::body::Bytes;
use hyper::header::HeaderValue;
use hyper::{Method, Request};
use url::Url;

use crate::aws_signing::{Credentials, Scope, Unsignable, signed_request};

use super::url::{ObjectLocation, encode_component, encode_path};
use super::{PutCondition, StoreError, StoreKind};

/// S3 configuration resolved from Checkpoint settings or a Sink destination URL.
#[derive(Clone, Debug)]
pub(crate) struct S3Config {
    pub(crate) endpoint: Option<String>,
    pub(crate) region: String,
    pub(crate) credentials: Option<Credentials>,
}

impl S3Config {
    /// Returns the validated HTTP(S) base endpoint URL for open-time egress judging.
    pub(super) fn endpoint_url(&self) -> Result<Url, StoreError> {
        let base = match &self.endpoint {
            Some(endpoint) => endpoint.trim_end_matches('/').to_owned(),
            None => format!("https://s3.{}.amazonaws.com", self.region),
        };
        let url = Url::parse(&base)
            .map_err(|error| StoreError::InvalidConfig(format!("S3 URL: {error}")))?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            return Err(StoreError::InvalidConfig(format!(
                "S3 endpoint `{base}` must be an http or https URL with a host"
            )));
        }
        Ok(url)
    }

    /// Builds the HTTP URL for `object`, using path-style addressing when a
    /// custom endpoint is configured (for `RustFS`, R2, `MinIO`, etc.) and
    /// standard regional endpoint otherwise.
    pub(super) fn object_url(
        &self,
        object: &ObjectLocation,
        query: Option<&str>,
    ) -> Result<Url, StoreError> {
        let base = self.endpoint_url()?;
        let base_str = base.as_str().trim_end_matches('/');
        let encoded_bucket = encode_component(&object.bucket);
        let encoded_key = encode_path(&object.key);
        let raw = match query {
            Some(q) => format!("{base_str}/{encoded_bucket}/{encoded_key}?{q}"),
            None => format!("{base_str}/{encoded_bucket}/{encoded_key}"),
        };
        Url::parse(&raw).map_err(|error| StoreError::InvalidConfig(format!("S3 URL: {error}")))
    }

    /// Builds the `ListObjectsV2` URL for `bucket` under optional `prefix` and
    /// `continuation_token`.
    pub(super) fn list_url(
        &self,
        bucket: &str,
        prefix: &str,
        continuation_token: Option<&str>,
    ) -> Result<Url, StoreError> {
        let base = self.endpoint_url()?;
        let base_str = base.as_str().trim_end_matches('/');
        let encoded_bucket = encode_component(bucket);
        let mut raw = format!("{base_str}/{encoded_bucket}?list-type=2");
        if let Some(token) = continuation_token {
            raw.push_str("&continuation-token=");
            raw.push_str(&encode_component(token));
        }
        if !prefix.is_empty() {
            raw.push_str("&prefix=");
            raw.push_str(&encode_component(prefix));
        }
        Url::parse(&raw).map_err(|error| StoreError::InvalidConfig(format!("S3 list URL: {error}")))
    }

    pub(super) fn sign(
        &self,
        method: Method,
        url: &Url,
        headers: &[(&str, &str)],
        body: Bytes,
        now: SystemTime,
    ) -> Result<Request<Bytes>, StoreError> {
        for (name, value) in headers {
            if HeaderValue::from_str(value).is_err() {
                return Err(StoreError::InvalidConfig(format!(
                    "S3 header `{name}` holds characters no HTTP header may carry"
                )));
            }
        }
        if let Some(credentials) = &self.credentials {
            signed_request(
                method,
                url,
                headers,
                body,
                Scope {
                    region: &self.region,
                    service: "s3",
                },
                credentials,
                now,
            )
            .map_err(|error| match error {
                Unsignable::AccessKeyId | Unsignable::SessionToken => {
                    StoreError::InvalidConfig(error.to_string())
                }
            })
        } else {
            let mut builder = Request::builder().method(method).uri(url.as_str());
            for (name, value) in headers {
                builder = builder.header(*name, *value);
            }
            builder
                .body(body)
                .map_err(|error| StoreError::InvalidConfig(error.to_string()))
        }
    }
}

/// Converts `condition` into the optional S3 precondition header `(name, value)`.
pub(super) fn condition_header(
    condition: &PutCondition,
) -> Result<Option<(&'static str, &str)>, StoreError> {
    match condition {
        PutCondition::Overwrite => Ok(None),
        PutCondition::Create => Ok(Some(("if-none-match", "*"))),
        PutCondition::Update(version) => {
            let Some(etag) = version.etag.as_deref().filter(|s| !s.is_empty()) else {
                return Err(StoreError::ConditionalUnsupported {
                    store: StoreKind::S3,
                });
            };
            Ok(Some(("if-match", etag)))
        }
    }
}

/// Extracts `<tag>value</tag>` from an XML body, unescaping basic XML entities.
pub(super) fn xml_tag(body: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = body.find(&open)? + open.len();
    let end = body[start..].find(&close)?;
    Some(unescape_xml(body[start..start + end].trim()))
}

/// Unescapes the five standard XML entities plus numeric character references.
pub(super) fn unescape_xml(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let Some(semi) = after.find(';') else {
            out.push('&');
            rest = after;
            continue;
        };
        let entity = &after[..semi];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            num if num.starts_with('#') => {
                let code =
                    if let Some(hex) = num.strip_prefix("#x").or_else(|| num.strip_prefix("#X")) {
                        u32::from_str_radix(hex, 16).ok()
                    } else {
                        num[1..].parse::<u32>().ok()
                    };
                if let Some(ch) = code.and_then(char::from_u32) {
                    out.push(ch);
                } else {
                    out.push('&');
                    out.push_str(entity);
                    out.push(';');
                }
            }
            _ => {
                out.push('&');
                out.push_str(entity);
                out.push(';');
            }
        }
        rest = &after[semi + 1..];
    }
    out.push_str(rest);
    out
}

/// Parsed page from S3 `ListObjectsV2` XML response.
pub(super) struct ListPage {
    pub(super) keys: Vec<String>,
    pub(super) next_continuation_token: Option<String>,
}

/// Parses an S3 `<ListBucketResult>` XML body into object keys and the next
/// continuation token when `<IsTruncated>true</IsTruncated>`.
pub(super) fn parse_list_xml(body: &str) -> ListPage {
    let mut keys = Vec::new();
    let mut cursor = body;
    while let Some(start) = cursor.find("<Contents>") {
        let after = &cursor[start + "<Contents>".len()..];
        let Some(end) = after.find("</Contents>") else {
            break;
        };
        if let Some(key) = xml_tag(&after[..end], "Key") {
            keys.push(key);
        }
        cursor = &after[end + "</Contents>".len()..];
    }
    let truncated =
        xml_tag(body, "IsTruncated").is_some_and(|flag| flag.eq_ignore_ascii_case("true"));
    let next_continuation_token = if truncated {
        xml_tag(body, "NextContinuationToken").filter(|token| !token.is_empty())
    } else {
        None
    };
    ListPage {
        keys,
        next_continuation_token,
    }
}

/// Translates an S3 HTTP error response at one translation point (ADR 0127).
pub(crate) fn translate_error(status: u16, body: &str) -> StoreError {
    let code = xml_tag(body, "Code");
    match (status, code.as_deref()) {
        (_, Some("NoSuchKey")) | (404, None) => StoreError::NotFound {
            store: StoreKind::S3,
        },
        (_, Some("NoSuchBucket")) => StoreError::BucketNotFound {
            store: StoreKind::S3,
        },
        (
            _,
            Some(
                "InvalidAccessKeyId"
                | "SignatureDoesNotMatch"
                | "ExpiredToken"
                | "InvalidToken"
                | "AuthFailure",
            ),
        )
        | (401, _) => StoreError::InvalidCredentials {
            store: StoreKind::S3,
        },
        (_, Some("AccessDenied" | "AccountProblem")) | (403, None) => StoreError::AccessDenied {
            store: StoreKind::S3,
        },
        (_, Some("PreconditionFailed" | "ConditionalRequestConflict")) | (409 | 412, _) => {
            StoreError::PreconditionFailed {
                store: StoreKind::S3,
            }
        }
        (_, Some("NotImplemented")) | (501, _) => StoreError::ConditionalUnsupported {
            store: StoreKind::S3,
        },
        (410, _) => StoreError::Gone {
            store: StoreKind::S3,
        },
        (_, Some("SlowDown" | "Throttling" | "ThrottlingException" | "RequestLimitExceeded"))
        | (429, _) => StoreError::Throttled {
            store: StoreKind::S3,
        },
        (
            _,
            Some("InternalError" | "ServiceUnavailable" | "RequestTimeout" | "OperationAborted"),
        )
        | (500 | 502 | 503 | 504, None) => StoreError::Transient {
            store: StoreKind::S3,
            status,
        },
        _ => StoreError::Unrecognized {
            store: StoreKind::S3,
            status,
            code,
        },
    }
}

/// Builds the `<CompleteMultipartUpload>` XML body for `(part_number, etag)`.
pub(super) fn complete_multipart_xml(parts: &[(u32, String)]) -> Bytes {
    let mut xml = String::from("<CompleteMultipartUpload>");
    for (number, etag) in parts {
        use std::fmt::Write as _;
        let _ = write!(
            xml,
            "<Part><PartNumber>{number}</PartNumber><ETag>{etag}</ETag></Part>"
        );
    }
    xml.push_str("</CompleteMultipartUpload>");
    Bytes::from(xml)
}
