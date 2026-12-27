//! A Run's HTTP tier reads sitemaps and syndication feeds (ADRs 0093 and
//! 0139). The domain policy applies at every hop, independently of scope.

use std::borrow::Cow;
use std::time::Duration;

use bytes::Bytes;
use goodfetch_engine::CallError;
use goodfetch_page::page_value::Permit;
use goodfetch_protocol::foxhound::crawl::{RESPONSE_NOT_OK, RESPONSE_UNAVAILABLE};
use url::Url;

use super::http_tier::HttpTier;
use crate::chain::{FollowRuntime, Gating, HopGate, Skip, Stop, follow};
use crate::driver::{FetchFailure, Hop};
use crate::gate::HandOver;

/// Response headers of a syndication source fetch relevant to revisit
/// scheduling (`ETag`, `Last-Modified`, caching floors; ADR 0139).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SourceHeaders {
    /// `ETag` validator header, if returned.
    pub etag: Option<String>,
    /// `Last-Modified` validator header, if returned.
    pub last_modified: Option<String>,
    /// `Cache-Control` header, if returned.
    pub cache_control: Option<String>,
    /// `Expires` header, if returned.
    pub expires: Option<String>,
    /// `Retry-After` header, if returned.
    pub retry_after: Option<String>,
    /// `Date` header, if returned.
    pub date: Option<String>,
    /// All `Link` headers returned on the response (RFC 8288; `WebSub` hub
    /// discovery, ADR 0139).
    pub link: Vec<String>,
}

impl SourceHeaders {
    fn from_pairs(pairs: &[(String, String)]) -> Self {
        let find = |target: &str| {
            pairs
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(target))
                .map(|(_, value)| value.clone())
        };
        let link = pairs
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("link"))
            .map(|(_, value)| value.clone())
            .collect();
        Self {
            etag: find("etag"),
            last_modified: find("last-modified"),
            cache_control: find("cache-control"),
            expires: find("expires"),
            retry_after: find("retry-after"),
            date: find("date"),
            link,
        }
    }
}

/// Failure sending a `WebSub` `POST` subscription or lease-renewal request
/// (W3C `WebSub` §5.1, ADR 0139).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebSubSubscribeError {
    /// The HTTP transport failed before receiving a response from `hub_origin`.
    Transport {
        /// Origin (`scheme://host[:port]`) of the `WebSub` hub, never the full URL.
        hub_origin: String,
        /// Machine error code from the transport failure.
        code: String,
    },
    /// The hub answered a non-2xx HTTP status code.
    UnexpectedStatus {
        /// Origin (`scheme://host[:port]`) of the `WebSub` hub, never the full URL.
        hub_origin: String,
        /// Non-2xx HTTP status code returned by the hub.
        status: u16,
    },
}

impl std::fmt::Display for WebSubSubscribeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport { hub_origin, code } => {
                write!(
                    f,
                    "WebSub subscribe request to `{hub_origin}` failed ({code})"
                )
            }
            Self::UnexpectedStatus { hub_origin, status } => write!(
                f,
                "WebSub hub `{hub_origin}` answered HTTP {status} to subscription request"
            ),
        }
    }
}

impl std::error::Error for WebSubSubscribeError {}

/// Which document a source work item fetches without running a handler.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceKind {
    /// A sitemap or the `Sitemap:` lines in robots.txt.
    Sitemap,
    /// An RSS or Atom feed.
    Syndication,
}

impl SourceKind {
    /// Name used for fetch and parse failures.
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::Sitemap => "sitemap",
            Self::Syndication => "syndication feed",
        }
    }
}

/// A source's response after redirects and content decoding (ADR 0139).
#[derive(Clone, Debug)]
pub enum SourceFetched {
    /// A 2xx response.
    Modified {
        /// The decoded document.
        body: Bytes,
        /// Response validators and caching floor headers.
        headers: SourceHeaders,
    },
    /// A conditional feed read confirmed the previous document.
    NotModified {
        /// Updated validators and caching headers from the 304.
        headers: SourceHeaders,
    },
}

impl HttpTier {
    /// Sends a `WebSub` `POST` subscription (or renewal) request to `hub` with
    /// `application/x-www-form-urlencoded` `form_body` (W3C `WebSub` §5.1,
    /// ADR 0139, issue 1880).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future cancels the outbound HTTP `POST` without mutating
    /// tier state. The hub may still have received the request and attempt a
    /// `hub.challenge` callback, which the engine's `WebSub` registry ignores
    /// if the subscription is no longer registered.
    ///
    /// # Errors
    ///
    /// Returns [`WebSubSubscribeError`] when the transport fails or the hub
    /// answers a non-2xx status.
    pub async fn websub_subscribe(
        &self,
        hub: &Url,
        form_body: Vec<u8>,
        clock: &goodfetch_engine::clock::Clock,
    ) -> Result<(), WebSubSubscribeError> {
        let hub_origin = hub.origin().ascii_serialization();
        let hop = Hop {
            url: hub.clone(),
            method: http::Method::POST,
            headers: [("content-type", "application/x-www-form-urlencoded")]
                .into_iter()
                .collect(),
            body: Some(Bytes::from(form_body)),
            read: false,
        };
        let answer =
            self.fetch_hop(&hop, clock)
                .await
                .map_err(|error| WebSubSubscribeError::Transport {
                    hub_origin: hub_origin.clone(),
                    code: error.error().code().to_owned(),
                })?;
        if (200..300).contains(&answer.status) {
            Ok(())
        } else {
            Err(WebSubSubscribeError::UnexpectedStatus {
                hub_origin,
                status: answer.status,
            })
        }
    }

    /// Fetches a source on the Run's HTTP tier. Every hop records its domain's
    /// start and latency for adaptive delay (ADR 0086). A syndication revisit
    /// can use the validators of its previous read (ADR 0139).
    ///
    /// # Errors
    ///
    /// The fetch driver's and chain's errors, `response_unavailable` for a 408,
    /// 429 or 5xx, and `response_not_ok` for other unsuccessful responses.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future closes the fetch's connection.
    pub async fn fetch_source(
        &self,
        source: SourceKind,
        url: &Url,
        hand_over: &HandOver,
    ) -> Result<SourceFetched, FetchFailure> {
        let run = &hand_over.run().identity;
        let clock = run.clock();
        let gate = SourceHops(hand_over);
        let mut hop = Hop::get(url.clone());
        let mut following = Cow::Borrowed(self.following());
        if source == SourceKind::Syndication
            && let Some(validators) = &hand_over.conditional_revisit
        {
            validators.apply(&mut hop, following.to_mut());
        }
        let kind = source.description();
        let following = following.as_ref();
        let fetched = match follow(
            hop,
            following,
            &gate,
            FollowRuntime {
                clock: &clock,
                owner: run.owner(),
                work: run.metrics().counted_work(),
            },
            |hop| async move { self.fetch_source_hop(&hop, &clock, following).await },
        )
        .await
        {
            Ok(fetched) => fetched,
            Err(Stop::NotModified { headers, .. }) => {
                return Ok(SourceFetched::NotModified {
                    headers: SourceHeaders::from_pairs(&headers),
                });
            }
            Err(Stop::Failed(failure)) => return Err(failure),
            Err(
                Stop::Skipped(Skip { message, .. }) | Stop::RobotsTxtUnreachable { message, .. },
            ) => {
                return Err(CallError::new(
                    &RESPONSE_NOT_OK,
                    message,
                    &serde_json::json!({ "url": url.as_str() }),
                )
                .into());
            }
        };
        let status = fetched.status;
        if (200..300).contains(&status) {
            return Ok(SourceFetched::Modified {
                body: fetched.body,
                headers: SourceHeaders::from_pairs(fetched.headers.as_pairs()),
            });
        }
        let details = serde_json::json!({ "url": fetched.url.as_str(), "status": status });
        let unavailable = status == 408 || status == 429 || (500..600).contains(&status);
        Err(FetchFailure::from(if unavailable {
            CallError::new(
                &RESPONSE_UNAVAILABLE,
                format!("The {kind} {} answered {status}.", fetched.url),
                &details,
            )
        } else {
            CallError::new(
                &RESPONSE_NOT_OK,
                format!(
                    "The {kind} {} answered {status}, not a {kind}.",
                    fetched.url
                ),
                &details,
            )
        }))
    }
}

/// The hops of a source fetch after its first: each sent at once, under
/// the domain policy its transport enforces, with no scope to leave and no
/// handler page whose gate would admit it; a redirect's `Retry-After`
/// waited out on the Run's clock; each hop's send, the first's included,
/// and its answer's latency recorded through the attempt's hand-over.
struct SourceHops<'h>(&'h HandOver);

impl HopGate for SourceHops<'_> {
    fn admit<'a>(&'a self, _hop: &'a Hop) -> Gating<'a, Result<Permit, Stop>> {
        Box::pin(async { Ok(Permit::unlimited()) })
    }

    fn wait_until<'a>(&'a self, _hop: &'a Hop, until: std::time::SystemTime) -> Gating<'a, ()> {
        Box::pin(async move {
            if self.0.of_run.replaying() {
                return;
            }
            let clock = self.0.run().identity.clock();
            if let Ok(wait) = until.duration_since(clock.wall()) {
                clock.sleep(wait).await;
            }
        })
    }

    fn unparsable_retry_after<'a>(
        &'a self,
        hop: &'a Hop,
        status: u16,
        value: &'a str,
    ) -> Gating<'a, ()> {
        Box::pin(
            self.0
                .unparsable_retry_after(hop.url.as_str(), status, value),
        )
    }

    fn sending<'a>(&'a self, hop: &'a Hop, lead: bool) -> Gating<'a, Result<(), Stop>> {
        Box::pin(self.0.sending(hop, lead))
    }

    fn answered<'a>(&'a self, hop: &'a Hop, latency: Duration) -> Gating<'a, ()> {
        Box::pin(self.0.of_run.answered(hop, latency))
    }

    fn reached<'a>(&'a self, _hop: &'a Hop) -> Gating<'a, Result<(), Stop>> {
        Box::pin(async { Ok(()) })
    }
}
