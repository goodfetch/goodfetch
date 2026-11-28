//! Local `WebSub` hub on the Proving ground (W3C `WebSub`; ADR 0139, issue 1880).
//!
//! Binds a local HTTP server exposing `/feed.xml` (advertising `Link: <hub>;
//! rel="hub"`), `/hub` (accepting `POST` subscriptions, verifying each with a
//! `GET` `hub.challenge` callback), and [`LocalWebSubHub::publish`] to push
//! `X-Hub-Signature: sha256=<hex>` signed updates to verified subscribers.
#![expect(
    clippy::disallowed_types,
    reason = "the Proving ground opens its own local HTTP hub socket outside the engine transport (ADR 0060)"
)]
#![expect(
    dead_code,
    reason = "local Proving ground WebSub hub exercised by end-to-end tests"
)]

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};

use hmac::{Hmac, Mac as _};
use http_body_util::{BodyExt as _, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use sha2::Sha256;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug)]
struct Subscription {
    callback: String,
    topic: String,
    secret: String,
    lease_seconds: u64,
}

#[derive(Default)]
struct HubState {
    subscriptions: Vec<Subscription>,
    feed_xml: String,
    challenge_seq: u64,
}

/// A running local `WebSub` hub on loopback for end-to-end verification.
pub(crate) struct LocalWebSubHub {
    addr: SocketAddr,
    state: Arc<Mutex<HubState>>,
    cancel: CancellationToken,
}

impl LocalWebSubHub {
    /// Starts a local `WebSub` hub bound to `127.0.0.1:0` with `initial_feed`.
    pub(crate) async fn start(initial_feed: String) -> anyhow::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = listener.local_addr()?;
        let state = Arc::new(Mutex::new(HubState {
            subscriptions: Vec::new(),
            feed_xml: initial_feed,
            challenge_seq: 0,
        }));
        let cancel = CancellationToken::new();
        let hub_url = format!("http://{addr}/hub");
        let loop_state = Arc::clone(&state);
        let loop_cancel = cancel.clone();
        #[expect(
            clippy::disallowed_methods,
            reason = "Proving ground test hub owns its own background accept loop, stopped via CancellationToken on Drop"
        )]
        tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    () = loop_cancel.cancelled() => break,
                    res = listener.accept() => res,
                };
                let Ok((stream, _)) = accepted else { break };
                let state = Arc::clone(&loop_state);
                let hub_url = hub_url.clone();
                #[expect(
                    clippy::disallowed_methods,
                    reason = "per-connection HTTP/1 handler in local Proving ground hub"
                )]
                tokio::spawn(async move {
                    let svc = service_fn(move |req| {
                        let state = Arc::clone(&state);
                        let hub_url = hub_url.clone();
                        async move { Ok::<_, Infallible>(handle(req, state, &hub_url).await) }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });
        Ok(Self {
            addr,
            state,
            cancel,
        })
    }

    /// URL of `/feed.xml` on this local hub.
    #[must_use]
    pub(crate) fn feed_url(&self) -> String {
        format!("http://{}/feed.xml", self.addr)
    }

    /// URL of `/hub` on this local hub.
    #[must_use]
    pub(crate) fn hub_url(&self) -> String {
        format!("http://{}/hub", self.addr)
    }

    /// Number of verified subscriptions currently held by the hub.
    #[must_use]
    pub(crate) fn verified_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .subscriptions
            .len()
    }

    /// Updates `/feed.xml` and pushes a signed `X-Hub-Signature: sha256=<hex>`
    /// notification to every verified subscriber for `topic`.
    pub(crate) async fn publish(&self, topic: &str, new_feed_xml: String) -> Vec<StatusCode> {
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

impl Drop for LocalWebSubHub {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

async fn handle(
    req: Request<Incoming>,
    state: Arc<Mutex<HubState>>,
    hub_url: &str,
) -> Response<Full<Bytes>> {
    match (req.method(), req.uri().path()) {
        (&Method::GET, "/feed.xml") => {
            let body = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .feed_xml
                .clone();
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/atom+xml; charset=utf-8")
                .header("link", format!("<{hub_url}>; rel=\"hub\""))
                .body(Full::new(Bytes::from(body)))
                .expect("invariant: feed response builds")
        }
        (&Method::POST, "/hub") => {
            let Ok(collected) = req.into_body().collect().await else {
                return plain(StatusCode::BAD_REQUEST, "unreadable body");
            };
            let params: HashMap<String, String> =
                url::form_urlencoded::parse(&collected.to_bytes())
                    .into_owned()
                    .collect();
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
                let mut guard = state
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
            state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .subscriptions
                .push(Subscription {
                    callback,
                    topic,
                    secret,
                    lease_seconds,
                });
            plain(StatusCode::ACCEPTED, "subscribed")
        }
        _ => plain(StatusCode::NOT_FOUND, "not found"),
    }
}

fn plain(status: StatusCode, body: &str) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header("content-type", "text/plain; charset=utf-8")
        .body(Full::new(Bytes::from(body.to_owned())))
        .expect("invariant: plain response builds")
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
    use super::*;

    /// End-to-end Proving ground local `WebSub` hub test: serves `Link: rel="hub"`,
    /// verifies `hub.challenge`, and pushes signed `X-Hub-Signature` updates
    /// (issue 1880).
    ///
    /// Covers: row:CO-102
    #[expect(
        clippy::disallowed_methods,
        reason = "standalone Proving ground test runtime"
    )]
    #[tokio::test]
    async fn local_hub_discovers_verifies_and_pushes_signed_updates() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let initial = r#"<?xml version="1.0"?><feed xmlns="http://www.w3.org/2005/Atom"><entry><link href="http://example.test/1"/></entry></feed>"#.to_owned();
        let hub = LocalWebSubHub::start(initial).await.expect("hub starts");

        // 1. Feed advertises Link: <hub>; rel="hub".
        let client = reqwest::Client::new();
        let feed_resp = client.get(hub.feed_url()).send().await.expect("feed fetch");
        assert!(feed_resp.status().is_success());
        let link = feed_resp
            .headers()
            .get("link")
            .and_then(|v| v.to_str().ok())
            .expect("Link header");
        assert!(link.contains(&hub.hub_url()), "{link}");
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
        #[expect(
            clippy::disallowed_methods,
            reason = "test callback server cancelled before test exits"
        )]
        tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    () = cb_cancel_bg.cancelled() => break,
                    res = cb_listener.accept() => res,
                };
                let Ok((stream, _)) = accepted else { break };
                let pushes = Arc::clone(&pushes_bg);
                #[expect(
                    clippy::disallowed_methods,
                    reason = "test callback connection handler"
                )]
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
                                return Ok::<_, Infallible>(plain(StatusCode::OK, &challenge));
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
                            Ok::<_, Infallible>(plain(StatusCode::ACCEPTED, ""))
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
            .append_pair("hub.topic", &hub.feed_url())
            .append_pair("hub.secret", secret)
            .append_pair("hub.lease_seconds", "600")
            .finish();
        let sub_resp = client
            .post(hub.hub_url())
            .header("content-type", "application/x-www-form-urlencoded")
            .body(form)
            .send()
            .await
            .expect("subscribe");
        assert_eq!(sub_resp.status().as_u16(), 202);
        assert_eq!(hub.verified_count(), 1);

        // 4. Publish update and verify signed X-Hub-Signature delivery.
        let updated = r#"<?xml version="1.0"?><feed xmlns="http://www.w3.org/2005/Atom"><entry><link href="http://example.test/2"/></entry></feed>"#.to_owned();
        let statuses = hub.publish(&hub.feed_url(), updated.clone()).await;
        assert_eq!(statuses, vec![StatusCode::ACCEPTED]);
        let received = pushes.lock().unwrap().clone();
        assert_eq!(received.len(), 1);
        assert_eq!(
            received[0].0.as_deref(),
            Some(sign_sha256(secret, updated.as_bytes()).as_str())
        );
        assert_eq!(received[0].1, updated);

        cb_cancel.cancel();
    }
}
