//! A handler's enqueues (ADRs 0093, 0099 and 0120): the builders
//! `ctx.enqueue` and `ctx.enqueue_links` return, whose options are builder
//! methods named after each and which awaiting sends, and the Payload an
//! `enqueue_links` gives its links, one for every link or a function of
//! each, ADR 0099's one name for both forms.

use std::fmt;
use std::future::{Future, IntoFuture};
use std::pin::Pin;
use std::sync::Arc;

use goodfetch_collie_client::Error;
use goodfetch_protocol::foxhound::frontier::{
    CrawlRequestEnqueueLinksByClickingElementsParams, CrawlRequestEnqueueLinksParams,
    CrawlRequestEnqueueParams, Enqueued, EnqueuedLinks, EnqueuedLinksByClickingElements, HttpBody,
    HttpMethod, LinkPattern, MatchedLink, PAYLOAD_INVALID, PayloadInvalidDetails, PayloadIssue,
};
use goodfetch_protocol::page::Locator;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::Attempt;
use crate::crawl::Label;

/// The Payload [`CrawlContext::enqueue_links`](crate::CrawlContext::enqueue_links)
/// gives the links it adds: one Payload for every link, which any Payload
/// converts into, or [`LinkPayload::with`] a function of each.
pub struct LinkPayload<Q>(Given<Q>);

/// A function that answers each link's Payload, or `None` to leave the
/// link out.
type AnswerOf<Q> = Box<dyn FnMut(&MatchedLink) -> Option<Q> + Send>;

/// How a [`LinkPayload`] was given.
enum Given<Q> {
    /// One Payload for every link.
    Every(Q),
    /// A function of each link.
    Each(AnswerOf<Q>),
}

impl<Q> LinkPayload<Q> {
    /// The Payload `payload_of` answers for each element the locator
    /// matched, in document order, as `crawl_request.links` reads it, or
    /// `None` to leave its link out, which the answer reports as
    /// `skipped_by_payload`. The function runs on the handler's task, once
    /// for each element, before any link is sent.
    pub fn with(payload_of: impl FnMut(&MatchedLink) -> Option<Q> + Send + 'static) -> Self {
        Self(Given::Each(Box::new(payload_of)))
    }
}

impl<Q> From<Q> for LinkPayload<Q> {
    /// `payload`, for every link.
    fn from(payload: Q) -> Self {
        Self(Given::Every(payload))
    }
}

impl<Q: fmt::Debug> fmt::Debug for LinkPayload<Q> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Given::Every(payload) => formatter.debug_tuple("LinkPayload").field(payload).finish(),
            Given::Each(_) => formatter.write_str("LinkPayload::with(..)"),
        }
    }
}

/// The enqueue of one request from inside a handler's attempt
/// (`crawl_request.enqueue`), which awaiting sends. Each request option is
/// a method named after it; nothing is sent until it is awaited.
#[must_use = "an enqueue is sent only when it is awaited"]
#[derive(Debug)]
pub struct Enqueue {
    attempt: Arc<Attempt>,
    /// The enqueue's params, or why it cannot be sent.
    params: Result<CrawlRequestEnqueueParams, Error>,
}

impl Enqueue {
    /// The enqueue, on `attempt`, of the request of `url` under `label`
    /// with `payload`, of the default method, priority and identity.
    pub(super) fn new<Q: Serialize + DeserializeOwned>(
        attempt: &Arc<Attempt>,
        url: String,
        label: &Label<Q>,
        payload: &Q,
    ) -> Self {
        Self {
            params: attempt.enqueue_params(url, label, payload),
            attempt: Arc::clone(attempt),
        }
    }

    /// The request, sent with `method`; `GET` by default. Any method is a
    /// read (ADR 0079).
    pub fn method(self, method: HttpMethod) -> Self {
        self.with(|params| params.method = method)
    }

    /// The request, sent with the extra request header `name: value` (ADR
    /// 0093). Forbidden headers (`Host`, `Cookie`, `Authorization`,
    /// `Proxy-*`, method overrides; ADR 0033) fail with `header_forbidden`.
    pub fn header(self, name: impl Into<String>, value: impl Into<String>) -> Self {
        let name = name.into();
        let value = value.into();
        self.with(|params| {
            params.headers.insert(name, value);
        })
    }

    /// The request, sent with the Secret-placeholder request header `name`
    /// (ADRs 0092 and 0104): resolved last at interception step 7, checked
    /// against each hop's URL, and never exposed to Hooks, routes, logs or a
    /// program's Fetch backend. `Authorization` is allowed only as a Secret
    /// placeholder value, optionally after an auth scheme such as `Bearer `,
    /// and is dropped at every cross-origin hop (ADR 0118).
    pub fn secret_header(
        self,
        name: impl Into<String>,
        value: goodfetch_protocol::page::request::SecretHeader,
    ) -> Self {
        let name = name.into();
        self.with(|params| {
            params.secret_headers.insert(name, value);
        })
    }

    /// The request, sent with `body`.
    pub fn body(self, body: impl Into<Vec<u8>>) -> Self {
        let body = HttpBody::new(body.into());
        self.with(|params| params.body = Some(body))
    }

    /// The request, of `priority` among the requests of its domain: higher
    /// goes first, and a priority never orders requests of different
    /// domains.
    pub fn priority(self, priority: i64) -> Self {
        self.with(|params| params.priority = priority)
    }

    /// The request, ahead of every request its domain holds pending,
    /// whatever their priority: of two such requests, the later goes
    /// first.
    pub fn forefront(self) -> Self {
        self.with(|params| params.forefront = true)
    }

    /// The request, identified in the Frontier by `key` in place of its
    /// method, its URL's key and its body's hash: two requests of one key
    /// are one Crawl request, whatever their URLs.
    pub fn key(self, key: impl Into<String>) -> Self {
        let key = key.into();
        self.with(|params| params.key = Some(key))
    }

    /// The enqueue with `set` applied to its params.
    fn with(mut self, set: impl FnOnce(&mut CrawlRequestEnqueueParams)) -> Self {
        if let Ok(params) = &mut self.params {
            set(params);
        }
        self
    }
}

impl IntoFuture for Enqueue {
    type Output = Result<Enqueued, Error>;
    type IntoFuture = Pin<Box<dyn Future<Output = Result<Enqueued, Error>> + Send + 'static>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.attempt.enqueue(self.params))
    }
}

/// A Payload function encoded for its Label: the JSON of each link's
/// answer, given its position, `null` for one left out.
type PayloadOf = Box<dyn FnMut(usize, &MatchedLink) -> Result<Value, Error> + Send>;

/// Defines the shared link-filtering option builder methods (`include`,
/// `exclude`, `limit`, `priority`) on [`EnqueueLinks`] and
/// [`EnqueueLinksByClickingElements`].
macro_rules! link_option_methods {
    () => {
        /// The links, each matching one of `patterns` ([`LinkPattern`], globs or
        /// regular expressions as `crawl.scope.include`'s), which only narrow the
        /// crawl's scope.
        pub fn include<I>(self, patterns: I) -> Self
        where
            I: IntoIterator,
            I::Item: Into<LinkPattern>,
        {
            let patterns = patterns.into_iter().map(Into::into).collect();
            self.with(|params| params.include = patterns)
        }

        /// The links, each matching none of `patterns` ([`LinkPattern`]), besides
        /// the crawl's scope.
        pub fn exclude<I>(self, patterns: I) -> Self
        where
            I: IntoIterator,
            I::Item: Into<LinkPattern>,
        {
            let patterns = patterns.into_iter().map(Into::into).collect();
            self.with(|params| params.exclude = patterns)
        }

        /// At most `limit` links added: once they are, each later link the
        /// Frontier would judge is not added, with `link_limit`.
        pub fn limit(self, limit: u64) -> Self {
            self.with(|params| params.limit = Some(limit))
        }

        /// The links, of `priority` among the requests of their domain, as
        /// [`Enqueue::priority`].
        pub fn priority(self, priority: i64) -> Self {
            self.with(|params| params.priority = priority)
        }
    };
}

/// The enqueue of every link a locator matches from inside a handler's
/// attempt (`crawl_request.enqueue_links`), which awaiting sends. Each
/// option is a method named after it; nothing is sent until it is awaited.
#[must_use = "an enqueue of links is sent only when it is awaited"]
pub struct EnqueueLinks {
    attempt: Arc<Attempt>,
    /// The enqueue's params, or why it cannot be sent.
    params: Result<CrawlRequestEnqueueLinksParams, Error>,
    /// The Payload function each link's Payload is the answer of, when the
    /// enqueue was given one, which `crawl_request.links` feeds first.
    payload_of: Option<PayloadOf>,
}

impl EnqueueLinks {
    /// The enqueue, on `attempt`, of the link of each element `locator`
    /// matches under `label` with `payload`, with no pattern, limit or
    /// priority.
    pub(super) fn new<Q: Serialize + DeserializeOwned + 'static>(
        attempt: &Arc<Attempt>,
        locator: &Locator,
        label: &Label<Q>,
        payload: LinkPayload<Q>,
    ) -> Self {
        let mut payload_of = None;
        let params = attempt.enqueue_links_params(locator, label, || match payload.0 {
            Given::Every(payload) => label.encode(&payload).map(Some),
            Given::Each(mut each) => {
                let label = label.clone();
                let encoded: PayloadOf = Box::new(move |at, link| match each(link) {
                    Some(payload) => kept_payload(&label, at, &payload),
                    None => Ok(Value::Null),
                });
                payload_of = Some(encoded);
                Ok(None)
            }
        });
        Self {
            attempt: Arc::clone(attempt),
            params,
            payload_of,
        }
    }

    link_option_methods!();

    /// The enqueue with `set` applied to its params.
    fn with(mut self, set: impl FnOnce(&mut CrawlRequestEnqueueLinksParams)) -> Self {
        if let Ok(params) = &mut self.params {
            set(params);
        }
        self
    }
}

impl fmt::Debug for EnqueueLinks {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EnqueueLinks")
            .field("params", &self.params)
            .field("payload_of", &self.payload_of.as_ref().map(|_| ".."))
            .finish_non_exhaustive()
    }
}

impl IntoFuture for EnqueueLinks {
    type Output = Result<EnqueuedLinks, Error>;
    type IntoFuture = Pin<Box<dyn Future<Output = Result<EnqueuedLinks, Error>> + Send + 'static>>;

    /// With a Payload function, reads each element the locator matches
    /// (`crawl_request.links`) and sends the function's answer for each as
    /// `payloads`, in that order; a refused answer fails the call before
    /// any link is sent.
    fn into_future(self) -> Self::IntoFuture {
        let Self {
            attempt,
            params,
            payload_of,
        } = self;
        Box::pin(async move {
            let mut params = params?;
            if let Some(mut payload_of) = payload_of {
                let read = Arc::clone(&attempt)
                    .read_links(params.locator.clone())
                    .await?;
                let payloads = read
                    .links
                    .iter()
                    .enumerate()
                    .map(|(at, link)| payload_of(at, link))
                    .collect::<Result<_, _>>()?;
                params.payloads = Some(payloads);
            }
            attempt.enqueue_links(params).await
        })
    }
}

/// The enqueue of script-only links discovered by clicking each element a
/// locator matches from inside a handler's attempt
/// (`crawl_request.enqueue_links_by_clicking_elements`), which awaiting sends.
/// Browser tier only; call last in a handler because clicks change the page's
/// state. Each option is a method named after it; nothing is sent until it is
/// awaited.
#[must_use = "an enqueue of links is sent only when it is awaited"]
#[derive(Debug)]
pub struct EnqueueLinksByClickingElements {
    attempt: Arc<Attempt>,
    /// The enqueue's params, or why it cannot be sent.
    params: Result<CrawlRequestEnqueueLinksByClickingElementsParams, Error>,
}

impl EnqueueLinksByClickingElements {
    /// The click-discovery enqueue, on `attempt`, of the links discovered by
    /// clicking each element `locator` matches under `label` with `payload`,
    /// with no pattern, limit or priority.
    pub(super) fn new<Q: Serialize + DeserializeOwned>(
        attempt: &Arc<Attempt>,
        locator: &Locator,
        label: &Label<Q>,
        payload: &Q,
    ) -> Self {
        Self {
            params: attempt.enqueue_links_by_clicking_elements_params(locator, label, payload),
            attempt: Arc::clone(attempt),
        }
    }

    link_option_methods!();

    /// The enqueue with `set` applied to its params.
    fn with(
        mut self,
        set: impl FnOnce(&mut CrawlRequestEnqueueLinksByClickingElementsParams),
    ) -> Self {
        if let Ok(params) = &mut self.params {
            set(params);
        }
        self
    }
}

impl IntoFuture for EnqueueLinksByClickingElements {
    type Output = Result<EnqueuedLinksByClickingElements, Error>;
    type IntoFuture = Pin<
        Box<dyn Future<Output = Result<EnqueuedLinksByClickingElements, Error>> + Send + 'static>,
    >;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.attempt.enqueue_links_by_clicking_elements(self.params))
    }
}

/// The JSON of `payload`, a Payload function's answer for the link at
/// `at` that keeps it, or its `payload_invalid`: one `label` refuses, or
/// one that is `null`, which would leave the link out, as a Label of no
/// Payload's `()` is.
fn kept_payload<Q: Serialize + DeserializeOwned>(
    label: &Label<Q>,
    at: usize,
    payload: &Q,
) -> Result<Value, Error> {
    let encoded = label.encode(payload)?;
    if !encoded.is_null() {
        return Ok(encoded);
    }
    Err(Error::of_sdk(
        &PAYLOAD_INVALID,
        &format!(
            "the Payload function's answer for the link at {at} is `null`, which no link of the Label `{}` takes",
            label.name
        ),
        "Give a Label without a Payload one Payload for every link, `()`, and answer `None` to leave a link out.",
        &PayloadInvalidDetails {
            label: label.name.to_string(),
            issues: vec![PayloadIssue {
                path: String::new(),
                message: format!("the answer for the link at {at} is `null`"),
            }],
            limit: None,
            size: None,
            max_size: None,
        },
    )
    .mark_local_validation())
}
