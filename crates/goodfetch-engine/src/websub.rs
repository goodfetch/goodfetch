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
use tokio::sync::mpsc;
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

/// A callback is only valid for the registration that received it. A feed
/// can replace its hub while an event for the previous one is still queued.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebSubEvent {
    /// The subscription's unique callback identifier.
    pub callback_id: String,
    /// The subscribed feed topic URL.
    pub topic: String,
    /// What the listener received.
    pub kind: WebSubEventKind,
}

/// What a registered hub sent the listener.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebSubEventKind {
    /// A signed delivery brings the next read forward.
    Push,
    /// The listener answered 2xx but the Run should warn about the signature.
    BadSignature,
    /// The hub verified the subscription with a challenge.
    Verified {
        /// Granted lease duration in seconds (`hub.lease_seconds`).
        lease_seconds: Option<u64>,
    },
}

struct Entry {
    topic: String,
    secret: SecretString,
    events: mpsc::Sender<WebSubEvent>,
}

impl Entry {
    fn notify(&self, id: &str, kind: WebSubEventKind) {
        let _ = self.events.try_send(WebSubEvent {
            callback_id: id.to_owned(),
            topic: self.topic.clone(),
            kind,
        });
    }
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
        if let Some(mut entries) = self.registry.entries.lock_on_drop() {
            entries.remove(&self.id);
        }
    }
}

impl WebSubRegistry {
    /// Creates an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a topic until the returned guard is dropped.
    pub fn register(
        self: &Arc<Self>,
        topic: String,
        secret: SecretString,
        events: mpsc::Sender<WebSubEvent>,
    ) -> SubscriptionGuard {
        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        let id = format!("ws-{n:016x}-{}", random_hex_16());
        let entry = Entry {
            topic,
            secret,
            events,
        };
        self.entries.lock().insert(id.clone(), entry);
        SubscriptionGuard {
            registry: Arc::clone(self),
            id,
        }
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
        let params = parse_form_urlencoded(query.unwrap_or_default().as_bytes());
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

        let entries = self.entries.lock();
        let Some(entry) = entries.get(id) else {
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
        entry.notify(id, WebSubEventKind::Verified { lease_seconds });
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

        let entries = self.entries.lock();
        let Some(entry) = entries.get(id) else {
            return WebSubHttpResponse {
                status: StatusCode::NOT_FOUND,
                body: "unknown subscription".to_owned(),
            };
        };

        // W3C WebSub §7.1.2 allows acknowledging a bad signature without
        // processing the delivery. The Run records a warning in that case.
        let kind = if verify_signature(entry.secret.expose_secret(), signature, body) {
            WebSubEventKind::Push
        } else {
            WebSubEventKind::BadSignature
        };
        entry.notify(id, kind);
        WebSubHttpResponse {
            status: StatusCode::ACCEPTED,
            body: String::new(),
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

    const TOPIC: &str = "https://news.example/feed.xml";
    const CHALLENGE: &str = "hub.mode=subscribe&hub.topic=https%3A%2F%2Fnews.example%2Ffeed.xml&hub.challenge=ch-42&hub.lease_seconds=3600";

    fn event(id: &str, kind: WebSubEventKind) -> WebSubEvent {
        WebSubEvent {
            callback_id: id.to_owned(),
            topic: TOPIC.to_owned(),
            kind,
        }
    }

    fn verified(
        registry: &Arc<WebSubRegistry>,
        secret: SecretString,
    ) -> (SubscriptionGuard, mpsc::Receiver<WebSubEvent>) {
        let (tx, mut rx) = mpsc::channel(2);
        let guard = registry.register(TOPIC.to_owned(), secret, tx);
        let id = guard.id();
        assert_eq!(
            handle_get_challenge(registry, id, CHALLENGE),
            (200, "ch-42".to_owned())
        );
        assert_eq!(
            rx.try_recv().unwrap(),
            event(
                id,
                WebSubEventKind::Verified {
                    lease_seconds: Some(3600)
                }
            )
        );
        (guard, rx)
    }

    /// Covers: `row:CO-102`
    #[test]
    fn websub_registry_verifies_challenges_and_enforces_signatures() {
        let registry = Arc::new(WebSubRegistry::new());
        let secret = generate_secret();
        let signature = sign_sha256(secret.expose_secret(), b"<feed/>");
        let (guard, mut rx) = verified(&registry, secret);

        let status = handle_post_delivery(&registry, guard.id(), Some(&signature), b"<feed/>");

        assert_eq!(status, 202);
        assert_eq!(
            rx.try_recv().unwrap(),
            event(guard.id(), WebSubEventKind::Push)
        );
    }

    /// Covers: `row:CO-102`
    #[rstest::rstest]
    #[case::missing(None, 400, None)]
    #[case::bad(
        Some("sha256=0000000000000000000000000000000000000000000000000000000000000000"),
        202,
        Some(WebSubEventKind::BadSignature)
    )]
    fn a_delivery_without_a_valid_signature_never_signals_a_push(
        #[case] signature: Option<&str>,
        #[case] expected_status: u16,
        #[case] expected_event: Option<WebSubEventKind>,
    ) {
        let registry = Arc::new(WebSubRegistry::new());
        let (guard, mut rx) = verified(&registry, generate_secret());

        let status = handle_post_delivery(&registry, guard.id(), signature, b"<feed/>");

        assert_eq!(status, expected_status);
        assert_eq!(
            rx.try_recv().ok(),
            expected_event.map(|kind| event(guard.id(), kind))
        );
        assert!(rx.try_recv().is_err());
    }

    /// W3C `WebSub` §5.3 only permits verification of the requested action.
    /// Covers: `row:CO-102`
    #[rstest::rstest]
    #[case::unsubscribe(
        "hub.mode=unsubscribe&hub.topic=https://news.example/feed.xml&hub.challenge=ch-unsub"
    )]
    #[case::wrong_topic(
        "hub.mode=subscribe&hub.topic=https://other.example/&hub.challenge=ch-other"
    )]
    fn an_unrequested_challenge_leaves_the_subscription_intact(#[case] query: &str) {
        let registry = Arc::new(WebSubRegistry::new());
        let (guard, mut rx) = verified(&registry, generate_secret());

        assert_eq!(handle_get_challenge(&registry, guard.id(), query).0, 404);
        assert!(rx.try_recv().is_err());
        assert_eq!(
            handle_get_challenge(&registry, guard.id(), CHALLENGE).0,
            200
        );
    }

    /// Covers: `row:CO-102`
    #[test]
    fn dropping_the_registration_retires_its_callback() {
        let registry = Arc::new(WebSubRegistry::new());
        let (guard, mut rx) = verified(&registry, generate_secret());
        let id = guard.id().to_owned();

        drop(guard);

        assert_eq!(handle_get_challenge(&registry, &id, CHALLENGE).0, 404);
        assert!(rx.try_recv().is_err());
    }

    /// Covers: `row:CO-102`
    #[rstest::rstest]
    #[case::loopback("http://127.0.0.1:8080/hub", true)]
    #[case::private("http://10.0.0.5/hub", true)]
    #[case::localhost("http://localhost/hub", true)]
    #[case::public("https://hub.example.com/", false)]
    fn hub_address_policy(#[case] url: &str, #[case] private: bool) {
        assert_eq!(is_private_hub_url(&Url::parse(url).unwrap()), private);
    }
}
