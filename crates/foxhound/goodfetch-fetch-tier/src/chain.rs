//! A crawl request's redirect chain (ADR 0118; pitfalls U12 and U13): the
//! hops its fetch follows, every tier that fetches a document alike, as the
//! browser follows them.
//!
//! - **Redirects** follow Fetch's statuses and its method, body and header
//!   rules (the `redirects` module); any other 3xx fails with
//!   `response_not_ok`, and a status `crawl.handle_statuses` lists is the
//!   document, unfollowed.
//! - **A refresh stub** (the `refresh` module) to another HTTP(S) URL, with
//!   a delay up to `fetch.refresh.max_delay`, is one more hop, a `GET` made
//!   at once; one with no URL, to the document's own or to a URL of another
//!   scheme, such as `javascript:` or `data:`, is the document, unfollowed,
//!   as the browser keeps it. A handler's own navigation follows none
//!   ([`Following::refresh`]), its tier giving the stub (ADR 0118). Its
//!   markup is read on the CPU pool, never on an async worker.
//! - **At most `fetch.redirect.max` hops** after the first: one more fails
//!   with `too_many_redirects`, so a loop costs a site `fetch.redirect.max`
//!   + 1 requests.
//! - **A `Retry-After` on a 3xx** delays the next hop until then (RFC 9110
//!   §10.2.3); one further away than the crawl waits
//!   ([`goodfetch_frontier::longest_wait`]) fails with
//!   `response_unavailable` naming the 3xx's status and the time.
//! - **Each hop after the first goes through a [`HopGate`]**, which takes
//!   its permit, held until its answer's head arrived, or ends the request
//!   [skipped](Stop::Skipped). The first hop's permit is its admission's.
//!   The gate is told as each hop, the first included, is sent, and the
//!   hop a chain of redirects ends on is recorded through it: one another
//!   request's chain reached first ends the request `skipped` with
//!   `duplicate` (ADR 0120).
//! - **A hop that the transport's egress check refuses**, the first
//!   included, its URL or the address it would connect to (ADRs 0017 and
//!   0118), ends the request `skipped` with `domain_policy`: a redirect is
//!   no way around the policy, and its refusal is an outcome, not a
//!   failure (spec #565).

use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use goodfetch_counted_work::CountedWork;
use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::retry_after::{self, RetryAfter};
use goodfetch_engine::robots_txt::{Answer, MAX_REDIRECTS};
use goodfetch_engine::settings::Resolved;
use goodfetch_engine::tasks::TaskStarter;
use goodfetch_page::page_value::Permit;
use goodfetch_protocol::egress::EGRESS_REFUSED;
use goodfetch_protocol::foxhound::crawl::{
    CRAWL_HANDLE_STATUSES, RESPONSE_NOT_OK, RESPONSE_UNAVAILABLE,
};
use goodfetch_protocol::foxhound::fetch::{FETCH_REDIRECT_MAX, FETCH_REFRESH_MAX_DELAY};
use goodfetch_protocol::foxhound::outcomes::SkipReason;
use goodfetch_protocol::page::{RedirectLimit, TOO_MANY_REDIRECTS, TooManyRedirectsDetails};
use serde_json::json;
use url::Url;

use crate::driver::{FetchFailure, Fetched, Hop};
use crate::pending_bytes::PendingBytesGuard;
pub(crate) use crate::redirects::{self, Next, next as next_redirect};
use crate::refresh::{self, Refresh};

/// Follows a robots.txt redirect chain (RFC 9309 §2.3.1.2). Every 3xx
/// needs a valid Location, including the final response at the hop limit.
/// The caller applies its access policy, replay rules and body limits to
/// each hop and can end the chain with a robots.txt answer on failure.
///
/// # Cancel safety
///
/// Dropping the future drops the current hop's fetch.
pub async fn follow_robots_txt<Fut>(location: &Url, mut fetch_hop: impl FnMut(Hop) -> Fut) -> Answer
where
    Fut: Future<Output = Result<Fetched, Answer>>,
{
    let mut url = location.clone();
    let mut redirects = 0;
    loop {
        let fetched = match fetch_hop(Hop::get(url.clone())).await {
            Ok(fetched) => fetched,
            Err(answer) => return answer,
        };
        let status = fetched.status;
        if !(300..400).contains(&status) {
            return Answer::Response {
                status,
                body: fetched.body.to_vec(),
            };
        }
        let Some(next) = fetched
            .headers
            .get("location")
            .and_then(|to| url.join(to).ok())
        else {
            return Answer::Unreachable(format!("answered {status}"));
        };
        if redirects == MAX_REDIRECTS {
            return Answer::Response {
                status,
                body: Vec::new(),
            };
        }
        redirects += 1;
        url = next;
    }
}

/// What a crawl request's chain follows under: its crawl's settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Following {
    /// `fetch.redirect.max`: the hops followed after the first.
    pub max: u32,
    /// Whether refresh stubs are followed at all: a crawl request's own
    /// fetch follows them, a handler's own navigation none, its document
    /// tier giving the stub as the page (ADR 0118).
    pub refresh: bool,
    /// `fetch.refresh.max_delay`: `None` follows a refresh of any delay.
    pub refresh_max_delay: Option<Duration>,
    /// `crawl.handle_statuses`.
    pub handled: BTreeSet<u16>,
    /// The longest a site's `Retry-After` is waited
    /// ([`goodfetch_frontier::longest_wait`]); `None` waits for none.
    pub retry_after_max: Option<Duration>,
    /// Whether a `304 Not Modified` answering this chain's conditional revisit
    /// request ends [`Stop::NotModified`] instead of `response_not_ok` (ADR 0139).
    pub conditional_revisit: bool,
}

impl Following {
    /// What `settings` say.
    pub fn of(settings: &Resolved) -> Self {
        let handled = settings
            .value(&CRAWL_HANDLE_STATUSES)
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|status| u16::try_from(status.as_u64()?).ok())
            .collect();
        Self {
            max: u32::try_from(settings.get::<u64>(&FETCH_REDIRECT_MAX)).unwrap_or(u32::MAX),
            refresh: true,
            refresh_max_delay: settings.get(&FETCH_REFRESH_MAX_DELAY),
            handled,
            retry_after_max: goodfetch_frontier::longest_wait(settings),
            conditional_revisit: false,
        }
    }
}

/// Why a request ends `skipped` at a hop, its handler never run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skip {
    /// The outcome's reason.
    pub reason: SkipReason,
    /// What it says of the hop.
    pub message: String,
}

/// How a chain ends without a document.
#[derive(Debug)]
pub enum Stop {
    /// The attempt fails with this failure's error.
    Failed(FetchFailure),
    /// The request ends `skipped`.
    Skipped(Skip),
    /// A hop's robots.txt could not be read, with no earlier copy, while
    /// the crawl respects it, for the reason given: the hop is not sent,
    /// and the crawl request retries it as one whose own robots.txt could
    /// not be read, ending `skipped` with `robots_txt` once its retries ran
    /// out (ADR 0086).
    RobotsTxtUnreachable {
        /// Why it could not be read.
        message: String,
        /// Whether the hop is on the crawl request's own domain key, whose
        /// file it then is, as opposed to a healthy domain's redirect.
        on_own_domain: bool,
    },
    /// A `304 Not Modified` answered a Continuous crawl revisit's conditional
    /// request (ADR 0139): zero parses, carries the response's headers for
    /// validator and caching-hint updates.
    NotModified {
        /// The 304 response's headers (lowercase names).
        headers: Vec<(String, String)>,
    },
}

impl Stop {
    /// The attempt fails with `failure`'s error.
    pub fn failed(failure: impl Into<FetchFailure>) -> Self {
        Self::Failed(failure.into())
    }
}

/// How a chain ended without a document, with each redirect hop it
/// followed before it ended, in order: a request a hop ends `skipped`
/// still teaches them, the hop that reached a key admitted for another
/// request last among them (ADR 0120).
#[derive(Debug)]
pub struct Unfollowed {
    /// How it ended.
    pub stop: Stop,
    /// The redirect hops it followed before.
    pub redirects: Arc<[Redirected]>,
}

impl From<Stop> for Unfollowed {
    fn from(stop: Stop) -> Self {
        Self {
            stop,
            redirects: Arc::new([]),
        }
    }
}

/// A boxed future a [`HopGate`] answers.
pub type Gating<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What admits each hop of a chain after its first, and waits a site's
/// `Retry-After` out for it, holding the request's lease meanwhile.
pub trait HopGate: Send + Sync {
    /// Admits `hop`: its permit, released once dropped, or why it is not
    /// sent.
    fn admit<'a>(&'a self, hop: &'a Hop) -> Gating<'a, Result<Permit, Stop>>;

    /// Waits until `until` before `hop` is sent.
    fn wait_until<'a>(&'a self, hop: &'a Hop, until: SystemTime) -> Gating<'a, ()>;

    /// Notes that `hop`'s answer of `status`, a redirect or a refresh stub
    /// the chain follows, carried a `Retry-After` of `value` that does not
    /// parse, which adds no wait (ADR 0118).
    fn unparsable_retry_after<'a>(
        &'a self,
        hop: &'a Hop,
        status: u16,
        value: &'a str,
    ) -> Gating<'a, ()>;

    /// Records that `hop`, the first included, is sent now: its request's
    /// start, from which its domain's delay counts (ADR 0086), later than
    /// its admission by whatever ran between them. `lead` is the chain's
    /// first hop, its request's own send, which a rated run sends only
    /// once its domain's sends left it a token: the answer comes once it
    /// may go.
    ///
    /// # Errors
    ///
    /// [`Stop::Failed`] when the send could not be recorded: the hop is
    /// then not sent, since its domain's delay could not be kept.
    fn sending<'a>(&'a self, hop: &'a Hop, lead: bool) -> Gating<'a, Result<(), Stop>>;

    /// Records that `hop`'s answer arrived `latency` after it was sent,
    /// for its domain's adaptive delay.
    fn answered<'a>(&'a self, hop: &'a Hop, latency: Duration) -> Gating<'a, ()>;

    /// Records that the chain ended on `hop`, one after its first, whose
    /// answer is its document.
    ///
    /// # Errors
    ///
    /// [`Stop::Skipped`] with `duplicate` when another request's chain or
    /// admission reached `hop`'s key first (ADR 0120).
    fn reached<'a>(&'a self, hop: &'a Hop) -> Gating<'a, Result<(), Stop>>;

    /// Called once a non-redirect hop's body finished downloading, before any
    /// markup read or CPU-pool analysis runs, to charge bytes under `waiting`
    /// while leaving an `all_bodies` reservation intact across redirect and
    /// refresh hops until [`Self::body_fetched`] settles the final document
    /// (spec #2194).
    fn body_waiting(&self, _bytes: u64) -> Option<PendingBytesGuard> {
        None
    }

    /// Called once the chain ends on its final document, settling any
    /// `all_bodies` reservation to the document's decoded byte length (or
    /// charging it under `waiting` when [`Self::body_waiting`] was not used)
    /// (spec #2194).
    fn body_fetched(&self, _bytes: u64) -> Option<PendingBytesGuard> {
        None
    }

    /// Gives the attempt's HTTP admission back once a hop's fetch finished,
    /// before its document's markup read waits for the CPU pool (ADR 0138;
    /// #3246).
    fn release_fetch_admission(&self) {}

    /// Takes a fresh HTTP admission before sending a follow-up redirect or
    /// refresh-stub hop (#3246).
    fn acquire_fetch_admission<'a>(&'a self, _hop: &'a Hop) -> Gating<'a, ()> {
        Box::pin(std::future::ready(()))
    }

    /// Releases the crawl request's lead Permit (`Ending::Done`) before a
    /// hop-0 redirect admits hop 1, while keeping the request's lease intact
    /// (ADR 0118; #4851).
    fn release_lead_permit(&self) -> Gating<'_, ()> {
        Box::pin(std::future::ready(()))
    }
}

/// Runtime handles a redirect chain uses while following hops.
#[derive(Clone, Copy)]
pub struct FollowRuntime<'a> {
    /// Clock measuring hop latency and retry-after delays.
    pub clock: &'a Clock,
    /// Task starter running markup refresh reads on the CPU pool.
    pub owner: &'a TaskStarter,
    /// Counted-work ledger recording markup reads.
    pub work: &'a CountedWork,
}

/// Follows the chain from `first` under `following`, each hop fetched with
/// `fetch` and each after the first admitted by `gate`, on `runtime.clock`,
/// each told to `gate` as it is sent and once its answer arrived, a document's
/// markup read on `runtime.owner`'s CPU pool; answers the document the chain
/// ends on.
///
/// # Errors
///
/// [`Stop::Failed`] with `fetch`'s error, `too_many_redirects`,
/// `response_not_ok` or `response_unavailable`; [`Stop::Skipped`] when
/// `gate` skips a hop or the hop its chain ends on, and with
/// `domain_policy` when `fetch` fails a hop, the first included, with
/// `egress_refused`.
///
/// # Cancel safety
///
/// Dropping the future drops the hop in flight and its permit.
pub async fn follow<F, Fut, E>(
    first: Hop,
    following: &Following,
    gate: &dyn HopGate,
    runtime: FollowRuntime<'_>,
    fetch: F,
) -> Result<Fetched, Stop>
where
    F: FnMut(Hop) -> Fut,
    Fut: Future<Output = Result<Fetched, E>>,
    E: Into<FetchFailure>,
{
    let reading = Arc::new(MarkupRefresh(runtime.work.clone()));
    follow_reading(
        first,
        following,
        gate,
        ReadingRuntime {
            clock: runtime.clock,
            owner: runtime.owner,
            reading: &reading,
        },
        fetch,
    )
    .await
    .map(|followed| followed.fetched)
    .map_err(|unfollowed| unfollowed.stop)
}

/// A redirect hop a chain followed, which the Frontier learns an
/// equivalent form from (ADR 0120): a redirect's, or a refresh stub's.
#[derive(Clone, Debug)]
pub struct Redirected {
    /// The URL that answered with the redirect.
    pub from: Url,
    /// The URL it led to, resolved.
    pub to: Url,
    /// The method the hop at `from` was sent with.
    pub method: http::Method,
    /// The body the hop at `from` was sent with, if any.
    pub body: Option<Bytes>,
    /// The HTTP status of the hop at `from` (e.g. `301`, `302`, or `200` for
    /// a refresh stub).
    pub status: u16,
    /// Whether this hop was a `Refresh` header or `<meta http-equiv="refresh">`
    /// stub rather than an HTTP 3xx redirect.
    pub refresh: bool,
}

impl Redirected {
    /// The redirect from `hop` to `next`.
    fn between(hop: Hop, next: &Hop, status: u16, refresh: bool) -> Self {
        Self {
            from: hop.url,
            to: next.url.clone(),
            method: hop.method,
            body: hop.body,
            status,
            refresh,
        }
    }
}

/// The document a chain ended on, with what its [`Reading`] read of it,
/// if it read it, each redirect hop it followed to reach it, in order, and
/// the pending-bytes guard holding the body until its served page closes.
pub(crate) struct Followed<T> {
    pub(crate) fetched: Fetched,
    pub(crate) read: Option<T>,
    pub(crate) redirects: Vec<Redirected>,
    pub(crate) body_guard: Option<PendingBytesGuard>,
}

/// What a hop's document is read into when the chain reads its markup for
/// a refresh directive: decoded on the chain's task, then read, on the CPU
/// pool when the read needs it: its refresh directive first, then, on the
/// document the chain ends on, whatever else its reader reads of it, on
/// the same tree (ADR 0138; issue 2189).
pub(crate) trait Reading: Send + Sync + 'static {
    /// What it reads of the document the chain ends on.
    type Read: Send + 'static;

    /// A hop's document, decoded for its read.
    type Decoded: Send + 'static;

    /// Decodes `fetched`'s document, an HTML one by its type, on the
    /// chain's task: work that takes no hand-off to the CPU pool.
    fn decode(&self, fetched: Fetched) -> Self::Decoded;

    /// Whether the read of `decoded` runs on the CPU pool, as one that
    /// parses or reads a tree does.
    fn on_pool(&self, decoded: &Self::Decoded) -> bool;

    /// Reads `decoded`: its refresh directive, which ends the read when
    /// `follows` follows it.
    fn read(
        &self,
        decoded: Self::Decoded,
        follows: &dyn Fn(&Refresh) -> bool,
    ) -> HopRead<Self::Read>;

    /// The Counted work its reads count on, and each read's hand-off to
    /// the CPU pool with them.
    fn work(&self) -> &CountedWork;
}

/// What a [`Reading`] read of a hop's document.
pub(crate) enum HopRead<T> {
    /// A refresh directive the chain follows.
    Refresh(Refresh),
    /// The document the chain ends on, read.
    Document(T),
}

/// The [`Reading`] that reads a hop's refresh directive alone, parsing its
/// body for it.
struct MarkupRefresh(CountedWork);

impl Reading for MarkupRefresh {
    type Read = ();
    type Decoded = Fetched;

    fn decode(&self, fetched: Fetched) -> Fetched {
        fetched
    }

    /// Its read parses the body.
    fn on_pool(&self, _: &Fetched) -> bool {
        true
    }

    fn read(&self, fetched: Fetched, follows: &dyn Fn(&Refresh) -> bool) -> HopRead<()> {
        match refresh::in_markup(&fetched.url, &fetched.body, &self.0) {
            Some(refresh) if follows(&refresh) => HopRead::Refresh(refresh),
            Some(_) | None => HopRead::Document(()),
        }
    }

    fn work(&self) -> &CountedWork {
        &self.0
    }
}

/// [`follow`], each HTML hop's markup read by `reading` on `owner`'s CPU
/// pool: answers the document the chain ends on, with what `reading` read
/// of it when it read its markup, `None` when the chain ended on it
/// unread (a redirect's status it does not follow, a type that is no
/// HTML, a `Refresh` header, or a chain that follows no refresh stub),
/// and each redirect hop `gate` admitted on the way.
///
/// # Errors
///
/// Those of [`follow`], with each redirect hop followed before: the hop
/// whose key `gate` found admitted for another request among them, as a
/// redirect to it still counts as evidence (ADR 0120).
///
fn is_http_redirect(hop: &Hop, fetched: &Fetched, following: &Following) -> bool {
    !(following.handled.contains(&fetched.status)
        || (following.conditional_revisit && fetched.status == 304))
        && fetched.unaccepted.is_none()
        && matches!(
            redirects::next(hop, fetched.status, fetched.headers.get("location")),
            Next::Follow(_)
        )
}

/// Runtime handles and markup reader used by [`follow_reading`].
pub(crate) struct ReadingRuntime<'a, R> {
    pub(crate) clock: &'a Clock,
    pub(crate) owner: &'a TaskStarter,
    pub(crate) reading: &'a Arc<R>,
}

impl<R> Clone for ReadingRuntime<'_, R> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<R> Copy for ReadingRuntime<'_, R> {}

/// # Cancel safety
///
/// Those of [`follow`].
pub(crate) async fn follow_reading<F, Fut, E, R>(
    first: Hop,
    following: &Following,
    gate: &dyn HopGate,
    ReadingRuntime {
        clock,
        owner,
        reading,
    }: ReadingRuntime<'_, R>,
    mut fetch: F,
) -> Result<Followed<R::Read>, Unfollowed>
where
    F: FnMut(Hop) -> Fut,
    Fut: Future<Output = Result<Fetched, E>>,
    E: Into<FetchFailure>,
    R: Reading,
{
    let first_url = first.url.to_string();
    let mut redirects: Vec<Redirected> = Vec::new();
    let walked: Result<Followed<R::Read>, Stop> = async {
        let redirects = &mut redirects;
        let mut hop = first;
        let mut permit: Option<Permit> = None;
        loop {
            if !redirects.is_empty() {
                gate.acquire_fetch_admission(&hop).await;
            }
            if let Err(stop) = gate.sending(&hop, redirects.is_empty()).await {
                gate.release_fetch_admission();
                return Err(stop);
            }
            let sent = clock.now();
            let mut fetched = fetch(hop.clone()).await.map_err(|failure| {
                map_hop_failure(failure.into(), &hop.url, redirects.is_empty())
            })?;
            gate.answered(&hop, clock.now().duration_since(sent)).await;
            // The hop's answer arrived: its permit and HTTP admission are
            // released before any markup read waits for the CPU pool (ADRs
            // 0118 and 0138; #3246).
            drop(permit.take());
            gate.release_fetch_admission();
            let actual_len = u64::try_from(fetched.body.len()).unwrap_or(u64::MAX);
            // Under `waiting`, charge the body before `next_hop` may dispatch
            // CPU-pool markup analysis, skipping pure HTTP redirects that
            // never parse a body. Under `all_bodies`, `body_waiting` returns
            // `None` so the attempt's reserved slot stays held across HTTP
            // redirect and refresh hops until `Step::End` settles it.
            let waiting_guard = if is_http_redirect(&hop, &fetched, following) {
                None
            } else {
                gate.body_waiting(actual_len)
            };
            let (next, refresh) =
                match next_hop(&hop, &mut fetched, following, (owner, reading)).await? {
                    Step::Next { hop: next, refresh } => {
                        drop(waiting_guard);
                        (next, refresh)
                    }
                    Step::End(read) => {
                        if !redirects.is_empty() {
                            gate.reached(&hop).await?;
                        }
                        let body_guard = waiting_guard.or_else(|| gate.body_fetched(actual_len));
                        return Ok(Followed {
                            fetched,
                            read,
                            redirects: std::mem::take(redirects),
                            body_guard,
                        });
                    }
                };
            if redirects.len() >= usize::try_from(following.max).unwrap_or(usize::MAX) {
                let hops = redirects.iter().map(|hop| hop.to.to_string()).collect();
                return Err(Stop::failed(too_many_redirects(
                    &first_url,
                    hops,
                    following.max,
                )));
            }
            if redirects.is_empty() {
                gate.release_lead_permit().await;
            }
            match retry_after(&fetched, following, clock)? {
                Asked::Until(until) => gate.wait_until(&next, until).await,
                Asked::Unparsable(value) => {
                    gate.unparsable_retry_after(&hop, fetched.status, value)
                        .await;
                }
                Asked::Nothing => {}
            }
            match gate.admit(&next).await {
                Ok(admitted) => permit = Some(admitted),
                // The redirect still counts as evidence (ADR 0120).
                Err(Stop::Skipped(skip)) if skip.reason == SkipReason::Duplicate => {
                    redirects.push(Redirected::between(hop, &next, fetched.status, refresh));
                    return Err(Stop::Skipped(skip));
                }
                Err(stop) => return Err(stop),
            }
            redirects.push(Redirected::between(hop, &next, fetched.status, refresh));
            hop = next;
        }
    }
    .await;
    walked.map_err(|stop| Unfollowed {
        stop,
        redirects: redirects.into(),
    })
}

fn map_hop_failure(failure: FetchFailure, hop_url: &Url, is_first_hop: bool) -> Stop {
    if failure.error().code() != EGRESS_REFUSED.name {
        return Stop::Failed(failure);
    }
    let error = failure.error();
    let what = if is_first_hop {
        "The request to"
    } else {
        "A redirect to"
    };
    Stop::Skipped(Skip {
        reason: SkipReason::DomainPolicy,
        message: format!(
            "{what} `{hop_url}` reaches an address the Run's egress policy refuses: {}",
            error.message()
        ),
    })
}

/// Where a chain goes after a hop's answer.
enum Step<T> {
    /// To this hop, `refresh` marking a `Refresh` header or `<meta>` stub.
    Next { hop: Hop, refresh: bool },
    /// Nowhere: the answer is its document, with what its markup's reader
    /// read of it, if it read it.
    End(Option<T>),
}

/// The hop `fetched`, the answer of `hop`, leads to: a redirect's, or,
/// while `following` follows refresh stubs, an HTTP(S) refresh stub's
/// within `fetch.refresh.max_delay`, its markup decoded by `reading` on
/// the chain's task, then read on `owner`'s blocking pool when the read
/// needs it; [`Step::End`] when it is the chain's document. The read takes
/// the pass `fetched` holds, which only it reads.
async fn next_hop<R: Reading>(
    hop: &Hop,
    fetched: &mut Fetched,
    following: &Following,
    (owner, reading): (&TaskStarter, &Arc<R>),
) -> Result<Step<R::Read>, Stop> {
    // A 304 answering a Continuous crawl revisit's conditional request ends
    // `unchanged` immediately with zero HTML decode or parse (ADR 0118, ADR 0139).
    if following.conditional_revisit && fetched.status == 304 {
        return Err(Stop::NotModified {
            headers: fetched.headers.as_pairs().to_vec(),
        });
    }
    // A response its Label does not take is the chain's end, unread.
    if following.handled.contains(&fetched.status) || fetched.unaccepted.is_some() {
        return Ok(Step::End(None));
    }
    let location = fetched.headers.get("location");
    match redirects::next(hop, fetched.status, location) {
        Next::Follow(next) => {
            return Ok(Step::Next {
                hop: next,
                refresh: false,
            });
        }
        Next::NotOk(reason) => return Err(Stop::failed(not_ok(fetched, &reason))),
        Next::Answer => {}
    }
    if !following.refresh {
        return Ok(Step::End(None));
    }
    let html = fetched
        .headers
        .get("content-type")
        .is_none_or(|content_type| {
            let essence = content_type
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            essence == "text/html" || essence == "application/xhtml+xml"
        });
    let max_delay = following.refresh_max_delay;
    let refresh = match refresh::in_header(&fetched.url, &fetched.headers) {
        Some(refresh) => refresh,
        None if html => {
            let counted = reading.work();
            // The read takes the pass, which is never cloned.
            let pass = fetched.pass.take();
            let read = Fetched {
                pass,
                ..fetched.clone()
            };
            let at = read.url.clone();
            let decoded = reading.decode(read);
            let read = if reading.on_pool(&decoded) {
                let reading = Arc::clone(reading);
                owner
                    .analysis(counted, move || {
                        reading.read(decoded, &|refresh| follows(refresh, max_delay, &at))
                    })
                    .await
            } else {
                reading.read(decoded, &|refresh| follows(refresh, max_delay, &at))
            };
            match read {
                HopRead::Refresh(refresh) => refresh,
                HopRead::Document(read) => return Ok(Step::End(Some(read))),
            }
        }
        None => return Ok(Step::End(None)),
    };
    if !follows(&refresh, max_delay, &fetched.url) {
        return Ok(Step::End(None));
    }
    let from = Hop {
        url: fetched.url.clone(),
        ..hop.clone()
    };
    Ok(Step::Next {
        hop: redirects::hop_to(&from, refresh.url, true),
        refresh: true,
    })
}

/// Whether a chain follows `refresh`, the directive of the document at
/// `url`: one within `max_delay` (`fetch.refresh.max_delay`) to an HTTP(S)
/// URL other than the document's own. The browser refreshes only to an
/// HTTP(S) URL: to `javascript:`, `data:` or another scheme, it keeps the
/// stub as the document.
pub(crate) fn follows(refresh: &Refresh, max_delay: Option<Duration>, url: &Url) -> bool {
    let within = max_delay.is_none_or(|max| refresh.delay <= max);
    let fetchable = matches!(refresh.url.scheme(), "http" | "https");
    within && fetchable && !refresh.reloads(url)
}

/// What a redirect's `Retry-After` asks of its next hop.
pub(crate) enum Asked<'f> {
    /// No wait: none was sent, it asks for none, or the crawl waits for
    /// none.
    Nothing,
    /// A wait until this time.
    Until(SystemTime),
    /// A value that does not parse, which adds no wait (ADR 0118).
    Unparsable(&'f str),
}

/// What a redirect's `Retry-After` asks its next hop to wait for, read on
/// `clock`; nothing when the crawl waits for none, which reads no value.
///
/// # Errors
///
/// `response_unavailable` with the redirect's status and the time, when it
/// is further away than the crawl waits.
pub(crate) fn retry_after_of<'f>(
    url: &str,
    status: u16,
    retry_after_header: Option<&'f str>,
    date_header: Option<&str>,
    following: &Following,
    clock: &Clock,
) -> Result<Asked<'f>, Stop> {
    let (Some(value), Some(bound)) = (retry_after_header, following.retry_after_max) else {
        return Ok(Asked::Nothing);
    };
    let now = clock.wall();
    let until = match retry_after::read(value, date_header, now) {
        RetryAfter::Until(until) => until,
        RetryAfter::NoWait => return Ok(Asked::Nothing),
        RetryAfter::Unparsable => return Ok(Asked::Unparsable(value)),
    };
    if until.duration_since(now).is_ok_and(|wait| wait > bound) {
        return Err(Stop::failed(unavailable_error(url, status, until)));
    }
    Ok(Asked::Until(until))
}

fn retry_after<'f>(
    fetched: &'f Fetched,
    following: &Following,
    clock: &Clock,
) -> Result<Asked<'f>, Stop> {
    retry_after_of(
        fetched.url.as_str(),
        fetched.status,
        fetched.headers.get("retry-after"),
        fetched.headers.get("date"),
        following,
        clock,
    )
}

/// The `fix` of a 3xx that is not followed.
const NOT_OK_FIX: &str =
    "List the status in `crawl.handle_statuses` for the handler to be given the response as it is.";

/// `response_not_ok` for a 3xx at `url` with `status` not followed for `reason`.
pub(crate) fn not_ok_error(url: &str, status: u16, reason: &str) -> CallError {
    CallError::new(
        &RESPONSE_NOT_OK,
        format!("{url} answered a {status} that is not followed: {reason}."),
        &json!({ "url": url, "status": status, "fix": NOT_OK_FIX }),
    )
}

/// `response_not_ok` for `fetched`, a 3xx not followed for `reason`.
fn not_ok(fetched: &Fetched, reason: &str) -> CallError {
    not_ok_error(fetched.url.as_str(), fetched.status, reason)
}

/// The `fix` of a redirect whose `Retry-After` asks for a wait further away
/// than `politeness.retry_after.max` (ADR 0118).
const RETRY_AFTER_FIX: &str = "The site asked for no request to its domain before `retry_after`, further away than `politeness.retry_after.max`: re-admit the request with `run.retry_failed` once the site is back, or raise `politeness.retry_after.max` for the crawl to wait that long.";

/// `response_unavailable` for a redirect at `url` with `status` whose
/// `Retry-After` asks for `until`, further away than the crawl waits (ADR 0118).
pub(crate) fn unavailable_error(url: &str, status: u16, until: SystemTime) -> CallError {
    CallError::new(
        &RESPONSE_UNAVAILABLE,
        format!(
            "{url} answered a {status} whose `Retry-After` asks for no request before {}, further away than `politeness.retry_after.max`.",
            retry_after::detail(until)
        ),
        &json!({
            "url": url,
            "status": status,
            "retry_after": retry_after::detail(until),
            "fix": RETRY_AFTER_FIX,
        }),
    )
}

/// `too_many_redirects` for the chain from `url` past `max` redirects,
/// each of `hops` followed.
pub(crate) fn too_many_redirects(url: &str, hops: Vec<String>, max: u32) -> CallError {
    CallError::new(
        &TOO_MANY_REDIRECTS,
        format!(
            "The fetch of {url} was redirected again after {} redirects, past `fetch.redirect.max`'s {max}.",
            hops.len()
        ),
        &TooManyRedirectsDetails {
            url: url.to_owned(),
            hops,
            limit: RedirectLimit::Setting {
                name: FETCH_REDIRECT_MAX.name.to_owned(),
                count: max,
            },
        },
    )
}

#[cfg(test)]
mod tests;
