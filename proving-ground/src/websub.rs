//! Local `WebSub` hub on the Proving ground (W3C `WebSub`; ADR 0139, issue 1880).
//!
//! Exposed on the Proving ground's control address under `/websub/`:
//! - `GET /websub/feed.xml`: serves the current Atom feed advertising
//!   `Link: <http://<host>/websub/hub>; rel="hub"`.
//! - `POST /websub/hub`: accepts `application/x-www-form-urlencoded` subscribe
//!   requests, verifies each via a `GET` `hub.challenge` callback, and records
//!   the verified subscription.
//! - `POST /websub/publish`: updates the feed XML to the request body and
//!   pushes `X-Hub-Signature: sha256=<hex>` signed deliveries to every verified
//!   subscriber of `topic` (query parameter `?topic=...`, defaulting to
//!   `http://<host>/websub/feed.xml`).
//! - `GET /websub/subscriptions`: reports the verified subscription count.
#![expect(
    clippy::disallowed_types,
    reason = "the Proving ground's local WebSub hub holds its own subscriber table outside the engine transport (ADR 0060)"
)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use hmac::{Hmac, Mac as _};
use hyper::body::Bytes;
use hyper::{Method, StatusCode};
use serde_json::json;
use sha2::Sha256;

use crate::exchange::Reply;

/// Default Atom feed served at `/websub/feed.xml` before any publish.
const DEFAULT_FEED_XML: &str = r#"<?xml version="1.0" encoding="utf-8"?><feed xmlns="http://www.w3.org/2005/Atom"><title>Proving Ground WebSub Feed</title><entry><id>urn:pg:websub:1</id><link href="http://example.test/1"/></entry></feed>"#;

#[derive(Clone, Debug)]
struct Subscription {
    callback: String,
    topic: String,
    secret: String,
}

struct HubState {
    subscriptions: Vec<Subscription>,
    feed_xml: String,
    challenge_seq: u64,
}

/// Local `WebSub` hub wired into the Proving ground's [`crate::site::Site`].
pub(crate) struct WebSubHub {
    state: Arc<Mutex<HubState>>,
}

impl WebSubHub {
    /// Creates a new [`WebSubHub`] initialized with [`DEFAULT_FEED_XML`].
    pub(crate) fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(HubState {
                subscriptions: Vec::new(),
                feed_xml: DEFAULT_FEED_XML.to_owned(),
                challenge_seq: 0,
            })),
        }
    }

    /// Handles `/websub/*` requests on the Proving ground's control address;
    /// returns `None` for any other path.
    pub(crate) async fn respond(
        &self,
        method: &Method,
        host: &str,
        path: &str,
        query: &str,
        body: &Bytes,
    ) -> Option<Reply> {
        if !path.starts_with("/websub/") {
            return None;
        }
        let hub_url = format!("http://{host}/websub/hub");
        let default_topic = format!("http://{host}/websub/feed.xml");
        let reply = match (method, path) {
            (&Method::GET, "/websub/feed.xml") => {
                let feed = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .feed_xml
                    .clone();
                Reply {
                    status: StatusCode::OK,
                    content_type: "application/atom+xml; charset=utf-8",
                    headers: vec![("link", format!("<{hub_url}>; rel=\"hub\""))],
                    body: feed.into(),
                }
            }
            (&Method::POST, "/websub/hub") => self.handle_subscribe(body).await,
            (&Method::POST, "/websub/publish") => {
                let params: HashMap<String, String> = url::form_urlencoded::parse(query.as_bytes())
                    .into_owned()
                    .collect();
                let topic = params.get("topic").cloned().unwrap_or(default_topic);
                let new_feed = String::from_utf8_lossy(body).into_owned();
                let statuses: Vec<u16> = self
                    .publish(&topic, new_feed)
                    .await
                    .into_iter()
                    .map(|status| status.as_u16())
                    .collect();
                Reply::json(StatusCode::OK, &json!({ "statuses": statuses }))
            }
            (&Method::GET, "/websub/subscriptions") => {
                let verified = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .subscriptions
                    .len();
                Reply::json(StatusCode::OK, &json!({ "verified": verified }))
            }
            _ => plain(StatusCode::NOT_FOUND, "not found"),
        };
        Some(reply)
    }

    async fn handle_subscribe(&self, body: &Bytes) -> Reply {
        let params: HashMap<String, String> =
            url::form_urlencoded::parse(body).into_owned().collect();
        let (Some(mode), Some(callback), Some(topic), Some(secret)) = (
            params.get("hub.mode").cloned(),
            params.get("hub.callback").cloned(),
            params.get("hub.topic").cloned(),
            params.get("hub.secret").cloned(),
        ) else {
            return plain(StatusCode::BAD_REQUEST, "missing hub.* form fields");
        };
        if mode != "subscribe" {
            return plain(StatusCode::BAD_REQUEST, "unsupported hub.mode");
        }
        let lease_seconds = params
            .get("hub.lease_seconds")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(3600);
        let challenge = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.challenge_seq += 1;
            format!("pg-challenge-{}", guard.challenge_seq)
        };
        let verify_url = format!(
            "{callback}?hub.mode=subscribe&hub.topic={}&hub.challenge={challenge}&hub.lease_seconds={lease_seconds}",
            url::form_urlencoded::byte_serialize(topic.as_bytes()).collect::<String>()
        );
        let client = reqwest::Client::new();
        let verified = match client.get(&verify_url).send().await {
            Ok(resp) if resp.status().is_success() => {
                resp.text().await.is_ok_and(|echoed| echoed == challenge)
            }
            _ => false,
        };
        if !verified {
            return plain(StatusCode::BAD_GATEWAY, "callback verification failed");
        }
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .subscriptions
            .push(Subscription {
                callback,
                topic,
                secret,
            });
        plain(StatusCode::ACCEPTED, "subscribed")
    }

    async fn publish(&self, topic: &str, new_feed_xml: String) -> Vec<StatusCode> {
        let targets: Vec<Subscription> = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.feed_xml.clone_from(&new_feed_xml);
            guard
                .subscriptions
                .iter()
                .filter(|s| s.topic == topic)
                .cloned()
                .collect()
        };
        let client = reqwest::Client::new();
        let mut statuses = Vec::with_capacity(targets.len());
        for sub in targets {
            let sig = sign_sha256(&sub.secret, new_feed_xml.as_bytes());
            if let Ok(resp) = client
                .post(&sub.callback)
                .header("content-type", "application/atom+xml")
                .header("x-hub-signature", sig)
                .body(new_feed_xml.clone())
                .send()
                .await
            {
                statuses
                    .push(StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::OK));
            }
        }
        statuses
    }
}

fn plain(status: StatusCode, body: &str) -> Reply {
    Reply {
        status,
        content_type: "text/plain; charset=utf-8",
        headers: Vec::new(),
        body: body.to_owned().into(),
    }
}

fn sign_sha256(secret: &str, body: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("invariant: HMAC accepts any key");
    mac.update(body);
    let tag = mac.finalize().into_bytes();
    let mut out = String::with_capacity(7 + tag.len() * 2);
    out.push_str("sha256=");
    for &b in &tag {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::net::Ipv4Addr;

    use http_body_util::{BodyExt as _, Full};
    use hyper::body::Incoming;
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper::{Request, Response};
    use hyper_util::rt::TokioIo;
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;

    use super::*;

    fn reply_to_response(reply: Reply) -> Response<Full<Bytes>> {
        let mut builder = Response::builder()
            .status(reply.status)
            .header("content-type", reply.content_type);
        for (name, value) in reply.headers {
            builder = builder.header(name, value);
        }
        builder
            .body(Full::new(reply.body))
            .expect("invariant: reply builds")
    }

    /// End-to-end Proving ground `WebSubHub` route test: serves
    /// `GET /websub/feed.xml` with `Link: rel="hub"`, verifies `hub.challenge`
    /// on `POST /websub/hub`, and pushes signed `X-Hub-Signature` deliveries on
    /// `POST /websub/publish` (issue 1880).
    ///
    /// Covers: row:CO-102
    #[expect(
        clippy::disallowed_methods,
        clippy::too_many_lines,
        reason = "standalone Proving ground test runtime driving end-to-end discovery, verification, and signed push"
    )]
    #[tokio::test]
    async fn proving_ground_websub_routes_discover_verify_and_push_signed_updates() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let hub = Arc::new(WebSubHub::new());
        let hub_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("hub bind");
        let hub_addr = hub_listener.local_addr().unwrap();
        let hub_cancel = CancellationToken::new();
        let hub_cancel_bg = hub_cancel.clone();
        let hub_bg = Arc::clone(&hub);
        tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    () = hub_cancel_bg.cancelled() => break,
                    res = hub_listener.accept() => res,
                };
                let Ok((stream, _)) = accepted else { break };
                let hub = Arc::clone(&hub_bg);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let hub = Arc::clone(&hub);
                        async move {
                            let host = req
                                .headers()
                                .get("host")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or_default()
                                .to_owned();
                            let method = req.method().clone();
                            let path = req.uri().path().to_owned();
                            let query = req.uri().query().unwrap_or_default().to_owned();
                            let body = req
                                .into_body()
                                .collect()
                                .await
                                .map(http_body_util::Collected::to_bytes)
                                .unwrap_or_default();
                            let reply = hub
                                .respond(&method, &host, &path, &query, &body)
                                .await
                                .unwrap_or_else(|| plain(StatusCode::NOT_FOUND, "not found"));
                            Ok::<_, Infallible>(reply_to_response(reply))
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        let feed_url = format!("http://{hub_addr}/websub/feed.xml");
        let hub_url = format!("http://{hub_addr}/websub/hub");
        let publish_url = format!("http://{hub_addr}/websub/publish");
        let subs_url = format!("http://{hub_addr}/websub/subscriptions");

        // 1. Feed advertises Link: <hub>; rel="hub".
        let client = reqwest::Client::new();
        let feed_resp = client.get(&feed_url).send().await.expect("feed fetch");
        assert!(feed_resp.status().is_success());
        let link = feed_resp
            .headers()
            .get("link")
            .and_then(|v| v.to_str().ok())
            .expect("Link header");
        assert!(link.contains(&hub_url), "{link}");
        assert!(link.contains("rel=\"hub\""), "{link}");

        // 2. Start a minimal callback listener that echoes hub.challenge and records pushes.
        let cb_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("cb bind");
        let cb_addr = cb_listener.local_addr().unwrap();
        let pushes = Arc::new(Mutex::new(Vec::<(Option<String>, String)>::new()));
        let pushes_bg = Arc::clone(&pushes);
        let cb_cancel = CancellationToken::new();
        let cb_cancel_bg = cb_cancel.clone();
        tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    () = cb_cancel_bg.cancelled() => break,
                    res = cb_listener.accept() => res,
                };
                let Ok((stream, _)) = accepted else { break };
                let pushes = Arc::clone(&pushes_bg);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let pushes = Arc::clone(&pushes);
                        async move {
                            if *req.method() == Method::GET {
                                let q: HashMap<String, String> = url::form_urlencoded::parse(
                                    req.uri().query().unwrap_or_default().as_bytes(),
                                )
                                .into_owned()
                                .collect();
                                let challenge = q.get("hub.challenge").cloned().unwrap_or_default();
                                return Ok::<_, Infallible>(reply_to_response(plain(
                                    StatusCode::OK,
                                    &challenge,
                                )));
                            }
                            let sig = req
                                .headers()
                                .get("x-hub-signature")
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_owned);
                            let body = req
                                .into_body()
                                .collect()
                                .await
                                .map(|b| String::from_utf8_lossy(&b.to_bytes()).into_owned())
                                .unwrap_or_default();
                            pushes.lock().unwrap().push((sig, body));
                            Ok::<_, Infallible>(reply_to_response(plain(StatusCode::ACCEPTED, "")))
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        // 3. Subscribe and verify hub.challenge completes.
        let secret = "super-secret-per-sub-key";
        let cb_url = format!("http://{cb_addr}/v1/websub/sub-1");
        let form = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("hub.mode", "subscribe")
            .append_pair("hub.callback", &cb_url)
            .append_pair("hub.topic", &feed_url)
            .append_pair("hub.secret", secret)
            .append_pair("hub.lease_seconds", "600")
            .finish();
        let sub_resp = client
            .post(&hub_url)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(form)
            .send()
            .await
            .expect("subscribe");
        assert_eq!(sub_resp.status().as_u16(), 202);

        let subs_json: serde_json::Value = client
            .get(&subs_url)
            .send()
            .await
            .expect("subs")
            .json()
            .await
            .expect("subs json");
        assert_eq!(subs_json["verified"], json!(1));

        // 4. Publish update via POST /websub/publish and verify signed X-Hub-Signature delivery.
        let updated = r#"<?xml version="1.0"?><feed xmlns="http://www.w3.org/2005/Atom"><entry><link href="http://example.test/2"/></entry></feed>"#.to_owned();
        let pub_resp: serde_json::Value = client
            .post(&publish_url)
            .body(updated.clone())
            .send()
            .await
            .expect("publish")
            .json()
            .await
            .expect("publish json");
        assert_eq!(pub_resp["statuses"], json!([202]));
        let received = pushes.lock().unwrap().clone();
        assert_eq!(received.len(), 1);
        assert_eq!(
            received[0].0.as_deref(),
            Some(sign_sha256(secret, updated.as_bytes()).as_str())
        );
        assert_eq!(received[0].1, updated);

        cb_cancel.cancel();
        hub_cancel.cancel();
    }
}
