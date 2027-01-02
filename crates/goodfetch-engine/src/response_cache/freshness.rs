//! What the Response cache may store, and whether what it holds answers a
//! request now (ADR 0046): RFC 9111's rules as one private cache applies
//! them, through `http-cache-semantics`, as pure functions of a request,
//! a stored response and the moment the caller's Clock gives. Nothing here
//! reads a clock, a file or the index.

use std::borrow::Cow;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use http::header::{HeaderMap, HeaderName, HeaderValue};
use http_cache_semantics::{AfterResponse, BeforeRequest, CacheOptions, CachePolicy};
use sha2::{Digest as _, Sha256};

use super::canonical;
use crate::mask::{Masks, Scope};

/// A request as the cache keys and judges it: its method, its URL without
/// its fragment, its headers, names in lower case, and its body, whose
/// canonical hash `replay` keys it by, taken once and only when asked.
#[derive(Clone, Debug)]
pub struct CacheRequest {
    /// Its method.
    pub method: String,
    /// Its URL, without its fragment.
    pub url: String,
    /// Its headers, names in lower case, in the order sent.
    headers: Vec<(String, String)>,
    body: Bytes,
    replay_key: OnceLock<String>,
}

impl PartialEq for CacheRequest {
    fn eq(&self, other: &Self) -> bool {
        (&self.method, &self.url, &self.headers, &self.body)
            == (&other.method, &other.url, &other.headers, &other.body)
    }
}

impl Eq for CacheRequest {}

impl CacheRequest {
    /// The request `method` sends to `url`, its fragment dropped, with
    /// `headers`, whose names are put in lower case, and `body`, empty for
    /// none.
    pub fn new(method: &str, url: &url::Url, headers: &[(String, String)], body: Bytes) -> Self {
        let mut url = url.clone();
        url.set_fragment(None);
        Self {
            method: method.to_owned(),
            url: url.into(),
            headers: headers
                .iter()
                .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
                .collect(),
            body,
            replay_key: OnceLock::new(),
        }
    }

    pub(super) fn from_wire(
        method: String,
        url: String,
        headers: Vec<(String, String)>,
        body: Bytes,
    ) -> Self {
        Self {
            method,
            url,
            headers,
            body,
            replay_key: OnceLock::new(),
        }
    }

    pub(super) fn headers_raw(&self) -> &[(String, String)] {
        &self.headers
    }

    pub(super) fn body_raw(&self) -> &[u8] {
        &self.body
    }

    /// The SHA-256 of its canonical body, as lower-case hex, which `replay`
    /// keys it by: hashed on the first call only.
    pub(crate) fn replay_key(&self) -> &str {
        self.replay_key.get_or_init(|| {
            canonical::body_sha256(first(&self.headers, "content-type"), &self.body)
        })
    }

    /// The canonical body hashes this request may match in a recording: its own
    /// canonical body hash, plus the hash of its masked body when `masks`
    /// redacts any Secret value from the body.
    pub(crate) fn replay_keys(&self, masks: &Masks) -> Vec<String> {
        let mut keys = vec![self.replay_key().to_owned()];
        if let Cow::Owned(masked) = masks.apply_bytes(&self.body, Scope::Kept) {
            keys.push(canonical::body_sha256(
                first(&self.headers, "content-type"),
                &masked,
            ));
        }
        keys
    }

    /// Whether this request carries a cookie or a credential header.
    pub(crate) fn is_credentialed(&self) -> bool {
        self.headers
            .iter()
            .any(|(name, _)| CREDENTIALS.contains(&name.as_str()))
    }

    /// Whether this request's URL, headers, or body carry any value masked by
    /// `masks` under `Scope::Kept`.
    pub(crate) fn carries_masked(&self, masks: &Masks) -> bool {
        let carries = |bytes: &[u8]| matches!(masks.apply_bytes(bytes, Scope::Kept), Cow::Owned(_));
        carries(self.url.as_bytes())
            || self
                .headers
                .iter()
                .any(|(_, value)| carries(value.as_bytes()))
            || carries(&self.body)
    }

    /// The comma-joined values of all headers named `name`, trimmed, or `None`
    /// when absent.
    pub(crate) fn header_joined(&self, name: &str) -> Option<String> {
        joined(&self.headers, name)
    }

    /// Consumes this request, dropping headers matched by `is_credential` and
    /// masking URL, remaining header values, and body under `Scope::Kept`.
    pub(crate) fn into_sanitized(
        self,
        masks: &Masks,
        is_credential: impl Fn(&str) -> bool,
    ) -> (String, String, Vec<(String, String)>, Vec<u8>) {
        let url = masks.apply(&self.url, Scope::Kept).into_owned();
        let body = masks.apply_bytes(&self.body, Scope::Kept).into_owned();
        let headers = self
            .headers
            .into_iter()
            .filter(|(name, _)| !is_credential(name))
            .map(|(name, value)| (name, masks.apply(&value, Scope::Kept).into_owned()))
            .collect();
        (self.method, url, headers, body)
    }

    /// The `Vary`-named variant of its URL this request asks for of `head`.
    pub(crate) fn variant(&self, head: &ResponseHead) -> Option<Variant> {
        let mut names: Vec<String> = directives(&head.headers, "vary").collect();
        if names.iter().any(|name| name == "*") {
            return None;
        }
        names.sort();
        names.dedup();
        let mut hash = Sha256::new();
        for name in &names {
            hash.update(name.as_bytes());
            match first(&self.headers, name) {
                Some(value) => {
                    hash.update(b"=");
                    hash.update(value.as_bytes());
                }
                None => hash.update(b"!"),
            }
            hash.update(b"\n");
        }
        let request_headers = self
            .headers
            .iter()
            .filter(|(name, _)| name == "host" || names.binary_search(name).is_ok())
            .cloned()
            .collect();
        Some(Variant {
            vary_key: data_encoding::HEXLOWER.encode(&hash.finalize()),
            request_headers,
        })
    }

    fn request_parts(&self) -> Option<http::request::Parts> {
        request_parts(&self.method, &self.url, &self.headers)
    }
}

/// A response's head: its status and its headers, names in lower case, in
/// the order received.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResponseHead {
    /// Its status.
    pub status: u16,
    /// Its headers, names in lower case, in the order received.
    pub headers: Vec<(String, String)>,
}

impl ResponseHead {
    /// The original Content-Encoding and Content-Length describe the wire
    /// bytes. Keeping either on a decoded body can break replay.
    #[must_use]
    pub fn for_decoded_body(mut self) -> Self {
        self.headers.retain(|(name, _)| {
            !name.eq_ignore_ascii_case("content-encoding")
                && !name.eq_ignore_ascii_case("content-length")
        });
        self
    }
}

/// What the index holds of one response, which freshness is judged on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Stored {
    /// The request's method.
    pub(crate) method: String,
    /// The request's URL, without its fragment.
    pub(crate) url: String,
    /// The request headers the response's `Vary` names, and `host`.
    pub(crate) request_headers: Vec<(String, String)>,
    /// The response's head.
    pub(crate) head: ResponseHead,
    /// When the response was received.
    pub(crate) fetched_at: SystemTime,
}

/// The variant of a URL a storable response answers: the key of its
/// `Vary`-named request headers, and those headers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Variant {
    /// The SHA-256 of the `Vary`-named request headers, as lower-case hex.
    pub(crate) vary_key: String,
    /// The `Vary`-named request headers, and `host`, as the request sent
    /// them.
    pub(crate) request_headers: Vec<(String, String)>,
}

/// Whether a stored response answers a request now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Freshness {
    /// Fresh: served with no request, `age` old.
    Fresh {
        /// How long it has sat in caches, as its `Age` header says.
        age: Duration,
    },
    /// Stale: the request is sent with these conditions, `If-None-Match`
    /// from its `ETag` and `If-Modified-Since` from its `Last-Modified`,
    /// whichever it has.
    Stale {
        /// The conditional headers to add, names in lower case.
        conditions: Vec<(String, String)>,
    },
    /// It answers another request: another URL, method or variant.
    Other,
}

/// The request headers that keep a request out of the public partition
/// ([`partition`](super::partition)), and that a Response recording's
/// replay leaves out of a `Vary` match, since a replayed Run sends its own.
pub(crate) const CREDENTIALS: &[&str] = &["cookie", "authorization", "proxy-authorization"];

/// The validators a revalidation sends.
const CONDITIONS: &[&str] = &["if-none-match", "if-modified-since"];

/// The options of a private cache: `private` responses stored, `s-maxage`
/// ignored, the library's 10 % heuristic for a response with only
/// `Last-Modified`.
fn options() -> CacheOptions {
    CacheOptions {
        shared: false,
        ..CacheOptions::default()
    }
}

/// Whether `revalidate` answers `request` from the cache: a GET or a HEAD.
/// Any other is sent as it is.
pub(crate) fn revalidates(request: &CacheRequest) -> bool {
    revalidates_method(&request.method)
}

/// Whether `revalidate` answers a request sent with `method`: a GET or a
/// HEAD.
pub(crate) fn revalidates_method(method: &str) -> bool {
    matches!(method, "GET" | "HEAD")
}

/// Whether `request` carries a cookie or a credential.
pub(crate) fn credentialed(request: &CacheRequest) -> bool {
    request.is_credentialed()
}

/// Whether `head` keeps its response out of the public partition: it sets
/// a cookie or is `private`.
pub(crate) fn personal(head: &ResponseHead) -> bool {
    head.headers.iter().any(|(name, _)| name == "set-cookie")
        || directives(&head.headers, "cache-control").any(|directive| directive == "private")
}

/// The variant `head`, the response to `request`, is stored as under
/// `revalidate`, in whichever partition keeps it
/// ([`partition`](super::partition)); none when it is not storable: a
/// method other than GET or HEAD, `no-store`, `Vary: *`, a status RFC 9111
/// does not let a private cache store or a header the `http` crate
/// refuses.
pub(crate) fn storable(request: &CacheRequest, head: &ResponseHead) -> Option<Variant> {
    if !revalidates(request) {
        return None;
    }
    let policy = CachePolicy::new_options(
        &request.request_parts()?,
        &response_parts(head)?,
        SystemTime::UNIX_EPOCH,
        options(),
    );
    if !policy.is_storable() {
        return None;
    }
    request.variant(head)
}

/// The variant of its URL `request` asks for of a response with `head`:
/// the SHA-256 of the request headers its `Vary` names; none for
/// `Vary: *`, which no request's headers name.
pub(crate) fn variant(request: &CacheRequest, head: &ResponseHead) -> Option<Variant> {
    request.variant(head)
}

/// Whether `stored` answers `request` at `now`.
pub(crate) fn freshness(stored: &Stored, request: &CacheRequest, now: SystemTime) -> Freshness {
    let (Some(policy), Some(presented)) = (policy(stored), request.request_parts()) else {
        return Freshness::Other;
    };
    match policy.before_request(&presented, now) {
        BeforeRequest::Fresh(_) => Freshness::Fresh {
            age: policy.age(now),
        },
        BeforeRequest::Stale {
            matches: true,
            request: revalidation,
        } => Freshness::Stale {
            conditions: CONDITIONS
                .iter()
                .filter_map(|name| {
                    let value = revalidation.headers.get(*name)?.to_str().ok()?;
                    Some(((*name).to_owned(), value.to_owned()))
                })
                .collect(),
        },
        BeforeRequest::Stale { matches: false, .. } => Freshness::Other,
    }
}

/// The stored headers that describe the body, which a 304 never updates
/// (RFC 9111, section 4.3.4).
const KEPT: &[&str] = &[
    "content-length",
    "content-encoding",
    "transfer-encoding",
    "content-range",
];

/// The stored response's headers updated by `head`, a `304 Not Modified`
/// answering the revalidation of `stored` for `request` at `now`; none when
/// `head` is no such answer, or its validators name another response, so
/// the stored body may not be served.
///
/// Each stored header the 304 also sends takes the 304's values in its
/// place, but those that describe the body (RFC 9111, section 4.3.4), and
/// the stored order is kept; a header only the 304 sends is not added.
pub(crate) fn not_modified(
    stored: &Stored,
    request: &CacheRequest,
    head: &ResponseHead,
    now: SystemTime,
) -> Option<Vec<(String, String)>> {
    let policy = policy(stored)?;
    let presented = request.request_parts()?;
    match policy.after_response(&presented, &response_parts(head)?, now) {
        AfterResponse::NotModified(..) => {}
        AfterResponse::Modified(..) => return None,
    }
    let mut headers = Vec::with_capacity(stored.head.headers.len());
    let mut replaced: Vec<&str> = Vec::new();
    for (name, value) in &stored.head.headers {
        let updated =
            !KEPT.contains(&name.as_str()) && head.headers.iter().any(|(sent, _)| sent == name);
        if !updated {
            headers.push((name.clone(), value.clone()));
        } else if !replaced.contains(&name.as_str()) {
            replaced.push(name);
            headers.extend(
                head.headers
                    .iter()
                    .filter(|(sent, _)| sent == name)
                    .cloned(),
            );
        }
    }
    Some(headers)
}

/// The headers a hit is served with: the stored ones, its `Age` replaced
/// by `age`, in whole seconds (RFC 9111, section 5.1).
pub(crate) fn served_headers(stored: &[(String, String)], age: Duration) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = stored
        .iter()
        .filter(|(name, _)| name != "age")
        .cloned()
        .collect();
    headers.push(("age".to_owned(), age.as_secs().to_string()));
    headers
}

/// The policy `stored` was stored under, rebuilt from what the index holds;
/// none when a stored header no longer parses.
fn policy(stored: &Stored) -> Option<CachePolicy> {
    Some(CachePolicy::new_options(
        &request_parts(&stored.method, &stored.url, &stored.request_headers)?,
        &response_parts(&stored.head)?,
        stored.fetched_at,
        options(),
    ))
}

/// The comma-separated values of every `name` header in `headers`, trimmed
/// and in lower case, a directive's argument dropped.
fn directives<'a>(
    headers: &'a [(String, String)],
    name: &'a str,
) -> impl Iterator<Item = String> + 'a {
    headers
        .iter()
        .filter(move |(header, _)| header == name)
        .flat_map(|(_, value)| value.split(','))
        .map(|directive| {
            directive
                .split('=')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
        })
        .filter(|directive| !directive.is_empty())
}

/// The first value of the header `name` in `headers`.
pub(crate) fn first<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(header, _)| header == name)
        .map(|(_, value)| value.as_str())
}

/// The values of `headers`' `name`, trimmed and joined with `, `, as a
/// header sent several times reads; `None` when it is not sent.
pub(crate) fn joined(headers: &[(String, String)], name: &str) -> Option<String> {
    let values: Vec<&str> = headers
        .iter()
        .filter(|(header, _)| header == name)
        .map(|(_, value)| value.trim())
        .collect();
    (!values.is_empty()).then(|| values.join(", "))
}

fn header_map(headers: &[(String, String)]) -> Option<HeaderMap> {
    let mut map = HeaderMap::with_capacity(headers.len());
    for (name, value) in headers {
        map.append(
            HeaderName::from_bytes(name.as_bytes()).ok()?,
            HeaderValue::from_str(value).ok()?,
        );
    }
    Some(map)
}

fn request_parts(
    method: &str,
    url: &str,
    headers: &[(String, String)],
) -> Option<http::request::Parts> {
    let (mut parts, ()) = http::Request::builder()
        .method(method)
        .uri(url)
        .body(())
        .ok()?
        .into_parts();
    parts.headers = header_map(headers)?;
    Some(parts)
}

fn response_parts(head: &ResponseHead) -> Option<http::response::Parts> {
    let (mut parts, ()) = http::Response::builder()
        .status(head.status)
        .body(())
        .ok()?
        .into_parts();
    parts.headers = header_map(&head.headers)?;
    Some(parts)
}

#[cfg(test)]
mod tests;
