//! `WebSub` callback registry and signature verification (W3C `WebSub`; ADR 0027,
//! ADR 0139, issue 1880).
//!
//! Each subscription gets its own unguessable callback path
//! (`/v1/websub/<id>`) and unique secret. Hub verification (`GET`) echoes
//! `hub.challenge` only when `hub.topic` matches; push deliveries (`POST`)
//! require a valid `X-Hub-Signature` (or `X-Hub-Signature-256`) HMAC over the
//! raw body:
//! - missing signature -> `400 Bad Request` (rejected, W3C `WebSub` §3.2.6),
//! - invalid signature -> `202 Accepted` (ignored and answered 2xx, W3C `WebSub`
//!   §7.1.2, notifying the Run to record a warning),
//! - valid signature -> `202 Accepted` and notifies the Run so the source's
//!   next read is brought forward (never replacing the read).

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;

use hmac::{Hmac, Mac as _};
use hyper::{HeaderMap, Method, StatusCode};
use secrecy::ExposeSecret as _;
pub use secrecy::SecretString;
use sha2::Sha256;
use subtle::ConstantTimeEq as _;
use tokio::sync::{mpsc, oneshot};
use url::Url;

use crate::sync::{AtomicU64, Mutex, Ordering};

/// One `WebSub` callback HTTP response returned by [`WebSubRegistry::handle`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebSubHttpResponse {
    /// HTTP status code.
    pub status: StatusCode,
    /// Plain-text response body (echoed `hub.challenge` on verification).
    pub body: String,
}

/// Notification delivered to a Run when a `WebSub` callback event occurs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebSubEvent {
    /// A verified hub push arrived for `topic`; the Run brings the source's
    /// next read forward without replacing the read.
    Push {
        /// The subscribed feed topic URL.
        topic: String,
    },
    /// A push arrived with an invalid `X-Hub-Signature`; ignored and answered
    /// 2xx, reported as a Run warning.
    BadSignature {
        /// The subscribed feed topic URL.
        topic: String,
    },
    /// A hub verified the subscription (`GET` with `hub.challenge`) with the
    /// granted lease duration in seconds (if provided by the hub).
    Verified {
        /// The subscribed feed topic URL.
        topic: String,
        /// Granted lease duration in seconds (`hub.lease_seconds`).
        lease_seconds: Option<u64>,
    },
}

struct Entry {
    topic: String,
    secret: SecretString,
    verified: bool,
    lease_seconds: Option<u64>,
    events: mpsc::Sender<WebSubEvent>,
    verified_once: Option<oneshot::Sender<Option<u64>>>,
}

/// Active `WebSub` subscriptions served by the Daemon's HTTP listener
/// (`/v1/websub/<id>`).
#[derive(Default)]
pub struct WebSubRegistry {
    entries: Mutex<HashMap<String, Entry>>,
    seq: AtomicU64,
}

impl std::fmt::Debug for WebSubRegistry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WebSubRegistry")
            .finish_non_exhaustive()
    }
}

/// Handle returned by [`WebSubRegistry::register`]; unregisters the
/// subscription when dropped.
pub struct SubscriptionGuard {
    registry: Arc<WebSubRegistry>,
    id: String,
}

impl SubscriptionGuard {
    /// The subscription's unique callback identifier (`/v1/websub/<id>`).
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }
}

impl Drop for SubscriptionGuard {
    fn drop(&mut self) {
        self.registry.unregister(&self.id);
    }
}

impl WebSubRegistry {
    /// Creates an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a subscription for `topic` with its per-subscription `secret`,
    /// returning a [`SubscriptionGuard`] (with the unique callback id) and a
    /// oneshot receiver that fires when the hub verifies the subscription via
    /// `GET` `hub.challenge`.
    pub fn register(
        self: &Arc<Self>,
        topic: String,
        secret: SecretString,
        events: mpsc::Sender<WebSubEvent>,
    ) -> (SubscriptionGuard, oneshot::Receiver<Option<u64>>) {
        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        let id = format!("ws-{n:016x}-{}", random_hex_16());
        let (tx, rx) = oneshot::channel();
        let entry = Entry {
            topic,
            secret,
            verified: false,
            lease_seconds: None,
            events,
            verified_once: Some(tx),
        };
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id.clone(), entry);
        (
            SubscriptionGuard {
                registry: Arc::clone(self),
                id,
            },
            rx,
        )
    }

    /// Removes the subscription `id` from the registry.
    pub fn unregister(&self, id: &str) {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(id);
    }

    /// Whether subscription `id` has completed hub verification.
    #[must_use]
    pub fn is_verified(&self, id: &str) -> bool {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(id)
            .is_some_and(|e| e.verified)
    }

    /// Handles an incoming HTTP request to `/v1/websub/<id>`.
    #[must_use]
    pub fn handle(
        &self,
        method: &Method,
        id: &str,
        query: Option<&str>,
        headers: &HeaderMap,
        body: &[u8],
    ) -> WebSubHttpResponse {
        match *method {
            Method::GET => self.handle_verification(id, query),
            Method::POST => self.handle_delivery(id, headers, body),
            _ => WebSubHttpResponse {
                status: StatusCode::METHOD_NOT_ALLOWED,
                body: "WebSub callback accepts GET and POST only".to_owned(),
            },
        }
    }

    fn handle_verification(&self, id: &str, query: Option<&str>) -> WebSubHttpResponse {
        let params: HashMap<String, String> =
            url::form_urlencoded::parse(query.unwrap_or_default().as_bytes())
                .into_owned()
                .collect();
        let Some(mode) = params.get("hub.mode").map(String::as_str) else {
            return WebSubHttpResponse {
                status: StatusCode::BAD_REQUEST,
                body: "missing hub.mode".to_owned(),
            };
        };
        let Some(topic) = params.get("hub.topic").map(String::as_str) else {
            return WebSubHttpResponse {
                status: StatusCode::BAD_REQUEST,
                body: "missing hub.topic".to_owned(),
            };
        };
        let Some(challenge) = params.get("hub.challenge") else {
            return WebSubHttpResponse {
                status: StatusCode::BAD_REQUEST,
                body: "missing hub.challenge".to_owned(),
            };
        };
        if mode != "subscribe" {
            return WebSubHttpResponse {
                status: StatusCode::NOT_FOUND,
                body: "unsupported hub.mode".to_owned(),
            };
        }
        let lease_seconds = params
            .get("hub.lease_seconds")
            .and_then(|v| v.parse::<u64>().ok());

        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(entry) = entries.get_mut(id) else {
            return WebSubHttpResponse {
                status: StatusCode::NOT_FOUND,
                body: "unknown subscription".to_owned(),
            };
        };
        if entry.topic != topic {
            return WebSubHttpResponse {
                status: StatusCode::NOT_FOUND,
                body: "topic mismatch".to_owned(),
            };
        }
        if mode == "subscribe" {
            entry.verified = true;
            entry.lease_seconds = lease_seconds;
            if let Some(tx) = entry.verified_once.take() {
                let _ = tx.send(lease_seconds);
            }
            let _ = entry.events.try_send(WebSubEvent::Verified {
                topic: entry.topic.clone(),
                lease_seconds,
            });
        }
        WebSubHttpResponse {
            status: StatusCode::OK,
            body: challenge.clone(),
        }
    }

    fn handle_delivery(&self, id: &str, headers: &HeaderMap, body: &[u8]) -> WebSubHttpResponse {
        let sig_header = headers
            .get("x-hub-signature-256")
            .or_else(|| headers.get("x-hub-signature"))
            .and_then(|v| v.to_str().ok());
        let Some(signature) = sig_header else {
            // W3C WebSub §3.2.6 / issue 1880: delivery with no signature is rejected.
            return WebSubHttpResponse {
                status: StatusCode::BAD_REQUEST,
                body: "missing X-Hub-Signature header".to_owned(),
            };
        };

        let entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(entry) = entries.get(id) else {
            return WebSubHttpResponse {
                status: StatusCode::NOT_FOUND,
                body: "unknown subscription".to_owned(),
            };
        };

        if verify_signature(entry.secret.expose_secret(), signature, body) {
            let _ = entry.events.try_send(WebSubEvent::Push {
                topic: entry.topic.clone(),
            });
            WebSubHttpResponse {
                status: StatusCode::ACCEPTED,
                body: String::new(),
            }
        } else {
            // W3C WebSub §7.1.2 / issue 1880: bad signature is ignored and answered 2xx.
            let _ = entry.events.try_send(WebSubEvent::BadSignature {
                topic: entry.topic.clone(),
            });
            WebSubHttpResponse {
                status: StatusCode::ACCEPTED,
                body: String::new(),
            }
        }
    }
}

/// Computes `sha256=<hex>` for `body` under `secret` (W3C `WebSub` §7.1.2).
#[must_use]
pub fn sign_sha256(secret: &str, body: &[u8]) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("invariant: HMAC accepts any key");
    mac.update(body);
    let tag = mac.finalize().into_bytes();
    format!("sha256={}", encode_hex(&tag))
}

/// Verifies an `X-Hub-Signature` / `X-Hub-Signature-256` header (`sha256=<hex>`)
/// in constant time against `secret` and `body`.
#[must_use]
pub fn verify_signature(secret: &str, header: &str, body: &[u8]) -> bool {
    let Some((algo, hex_sig)) = header.trim().split_once('=') else {
        return false;
    };
    if !algo.eq_ignore_ascii_case("sha256") {
        return false;
    }
    let Some(given) = decode_hex(hex_sig.trim()) else {
        return false;
    };
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("invariant: HMAC accepts any key");
    mac.update(body);
    let expected = mac.finalize().into_bytes();
    if given.len() != expected.len() {
        return false;
    }
    bool::from(given.as_slice().ct_eq(expected.as_slice()))
}

/// Whether `url` points at a private, loopback, link-local, or unspecified
/// address that a `WebSub` hub subscription must refuse by default (ADR 0139,
/// issue 1880).
#[must_use]
pub fn is_private_hub_url(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return true;
    };
    let lower = host
        .trim_matches(|c| c == '[' || c == ']')
        .to_ascii_lowercase();
    if lower == "localhost"
        || lower.ends_with(".localhost")
        || lower
            .rsplit_once('.')
            .is_some_and(|(_, tld)| tld == "local")
    {
        return true;
    }
    if let Ok(ip) = lower.parse::<IpAddr>() {
        return is_private_ip(ip);
    }
    false
}

fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_documentation()
                || (v4.octets()[0] == 100 && (v4.octets()[1] & 0b1100_0000) == 64)
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                || v6
                    .to_ipv4_mapped()
                    .is_some_and(|v4| is_private_ip(IpAddr::V4(v4)))
        }
    }
}

/// Generates a fresh random 32-hex-char secret for one `WebSub` subscription.
#[must_use]
pub fn generate_secret() -> SecretString {
    SecretString::from(format!("{}{}", random_hex_16(), random_hex_16()))
}

/// Encodes a W3C `WebSub` `application/x-www-form-urlencoded` subscribe request
/// body for `callback`, `topic`, `secret`, and `lease_seconds`.
#[must_use]
pub fn encode_subscribe_form(
    callback: &str,
    topic: &str,
    secret: &SecretString,
    lease_seconds: u64,
) -> Vec<u8> {
    url::form_urlencoded::Serializer::new(String::new())
        .append_pair("hub.mode", "subscribe")
        .append_pair("hub.callback", callback)
        .append_pair("hub.topic", topic)
        .append_pair("hub.secret", secret.expose_secret())
        .append_pair("hub.lease_seconds", &lease_seconds.to_string())
        .finish()
        .into_bytes()
}

/// Convenience helper for verifying a subscription challenge without requiring
/// callers to depend on `hyper` directly.
#[must_use]
pub fn handle_get_challenge(registry: &WebSubRegistry, id: &str, query: &str) -> (u16, String) {
    let resp = registry.handle(&Method::GET, id, Some(query), &HeaderMap::new(), &[]);
    (resp.status.as_u16(), resp.body)
}

/// Convenience helper for delivering a push callback without requiring callers
/// to depend on `hyper` directly.
#[must_use]
pub fn handle_post_delivery(
    registry: &WebSubRegistry,
    id: &str,
    signature: Option<&str>,
    body: &[u8],
) -> u16 {
    let mut headers = HeaderMap::new();
    if let Some(sig) = signature
        && let Ok(val) = sig.parse()
    {
        headers.insert("x-hub-signature", val);
    }
    registry
        .handle(&Method::POST, id, None, &headers, body)
        .status
        .as_u16()
}

/// Parses an `application/x-www-form-urlencoded` body into key-value pairs.
#[must_use]
pub fn parse_form_urlencoded(body: &[u8]) -> HashMap<String, String> {
    url::form_urlencoded::parse(body).into_owned().collect()
}

/// Percent-encodes a single query parameter value.
#[must_use]
pub fn encode_query_value(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

fn random_hex_16() -> String {
    let mut bytes = [0_u8; 8];
    getrandom::fill(&mut bytes).expect("invariant: OS entropy source is available");
    encode_hex(&bytes)
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn decode_hex(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    let bytes = hex.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let (pairs, _) = bytes.as_chunks::<2>();
    for pair in pairs {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Challenge verification, per-subscription secrets, valid push, bad
    /// signature (ignored + 2xx), missing signature (rejected 400), and
    /// private hub detection (issue 1880).
    ///
    /// Covers: row:CO-102
    #[test]
    fn websub_registry_verifies_challenges_and_enforces_signatures() {
        let registry = Arc::new(WebSubRegistry::new());
        let (tx, mut rx) = mpsc::channel(32);
        let secret = generate_secret();
        let secret_plain = secret.expose_secret().to_owned();
        let topic = "https://news.example/feed.xml".to_owned();

        let (guard, mut verified_rx) = registry.register(topic.clone(), secret, tx);
        let id = guard.id().to_owned();
        assert!(!registry.is_verified(&id));

        // 1. Challenge verification echoes hub.challenge and records lease.
        let query = format!(
            "hub.mode=subscribe&hub.topic={}&hub.challenge=ch-42&hub.lease_seconds=3600",
            url::form_urlencoded::byte_serialize(topic.as_bytes()).collect::<String>()
        );
        let resp = registry.handle(&Method::GET, &id, Some(&query), &HeaderMap::new(), &[]);
        assert_eq!(resp.status, StatusCode::OK);
        assert_eq!(resp.body, "ch-42");
        assert!(registry.is_verified(&id));
        assert_eq!(verified_rx.try_recv().unwrap(), Some(3600));
        assert_eq!(
            rx.try_recv().unwrap(),
            WebSubEvent::Verified {
                topic: topic.clone(),
                lease_seconds: Some(3600),
            }
        );

        // 1b. Unsolicited hub.mode=unsubscribe must be rejected with 404 (W3C WebSub §5.3).
        let unsub_query = format!(
            "hub.mode=unsubscribe&hub.topic={}&hub.challenge=ch-unsub",
            encode_query_value(&topic)
        );
        let unsub_resp = registry.handle(
            &Method::GET,
            &id,
            Some(&unsub_query),
            &HeaderMap::new(),
            &[],
        );
        assert_eq!(unsub_resp.status, StatusCode::NOT_FOUND);
        assert!(registry.is_verified(&id));

        // 2. Delivery with NO signature is rejected (400).
        let no_sig = registry.handle(&Method::POST, &id, None, &HeaderMap::new(), b"<feed/>");
        assert_eq!(no_sig.status, StatusCode::BAD_REQUEST);
        assert!(rx.try_recv().is_err());

        // 3. Delivery with BAD signature is ignored and answered 2xx, emitting BadSignature.
        let mut bad_headers = HeaderMap::new();
        bad_headers.insert(
            "x-hub-signature",
            "sha256=0000000000000000000000000000000000000000000000000000000000000000"
                .parse()
                .unwrap(),
        );
        let bad_sig = registry.handle(&Method::POST, &id, None, &bad_headers, b"<feed/>");
        assert!(bad_sig.status.is_success(), "{bad_sig:?}");
        assert_eq!(
            rx.try_recv().unwrap(),
            WebSubEvent::BadSignature {
                topic: topic.clone(),
            }
        );

        // 4. Delivery with VALID signature emits Push and answers 2xx.
        let mut good_headers = HeaderMap::new();
        good_headers.insert(
            "x-hub-signature",
            sign_sha256(&secret_plain, b"<feed/>").parse().unwrap(),
        );
        let good_sig = registry.handle(&Method::POST, &id, None, &good_headers, b"<feed/>");
        assert!(good_sig.status.is_success(), "{good_sig:?}");
        assert_eq!(
            rx.try_recv().unwrap(),
            WebSubEvent::Push {
                topic: topic.clone(),
            }
        );

        // 5. Private hub addresses are detected.
        assert!(is_private_hub_url(
            &Url::parse("http://127.0.0.1:8080/hub").unwrap()
        ));
        assert!(is_private_hub_url(
            &Url::parse("http://10.0.0.5/hub").unwrap()
        ));
        assert!(is_private_hub_url(
            &Url::parse("http://localhost/hub").unwrap()
        ));
        assert!(!is_private_hub_url(
            &Url::parse("https://hub.example.com/").unwrap()
        ));

        drop(guard);
        assert!(!registry.is_verified(&id));
    }
}
