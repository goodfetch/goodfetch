//! A handler's `enqueueLinks` (ADRs 0093 and 0120): `crawl_request.links`
//! reads each element a locator matches on the page a fetch tier served
//! the attempt, as the program's Payload function reads it, and
//! `crawl_request.enqueue_links` admits each element's link as an `href`
//! candidate, resolved against the document's base URL with its query in
//! the document's encoding, under the call's own `include` and `exclude`,
//! and answers each element: added, not added with its reason, `no_link`
//! or `skipped_by_payload`. Once the call's `limit` links are added, each
//! later link the Frontier would judge is not added, with `link_limit`. Every Payload is checked before any link is
//! admitted, so a `payload_invalid` adds none; the links are staged with
//! the attempt together, and commit or are discarded with it, as one
//! enqueue is (ADR 0093). On the browser tier, a link a person cannot see
//! is not added, with `trap_link` (ADR 0035; the Frontier's `trap_links`);
//! a served document has no layout, so a link its markup hides is added,
//! and marked as a suspected trap in its work item and, once its attempt
//! commits, in Provenance, `trap_link_suspected`: a browser tier never
//! follows it. A link hidden in a menu, a tab or a disclosure a person
//! opens, and not `nofollow`, is added on either tier, marked alike as
//! `revealable`, which every tier follows (owner decision O26). A link that
//! is not suspected and reaches a marked request again clears its mark; a
//! revealable one leaves it marked as revealable.
//!
//! A call's work has two parts (#2244; ADR 0142). On the task that serves
//! it, the page's own for a code-free page, with no run file: each link is
//! read, judged as a trap, given its Payload, which is checked, and keyed
//! by the Frontier under the Run's invariants and its domain policy. In
//! the crawl's Run state, which its delivery loop owns and the call asks
//! (`run_state::admission`): its lease, the call's `limit`, and the
//! Frontier's part that reads the visited set and the Bounds, and adds. A
//! program's call is answered so in a write of its own, counted as
//! `F3.transactions`, and its attempt's commit applies what that write
//! decided, running neither part again (#2245). A code-free page's links
//! are answered to nobody: they ride its attempt's outcome, whose one job
//! runs the second part the first time.

use std::collections::HashMap;
use std::sync::Arc;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::egress::Policy;
use goodfetch_engine::run_trace::RunTrace;
use goodfetch_engine::staging::AttemptWrites as _;
use goodfetch_engine::{CallContext, CallError, Handler};
use goodfetch_fetch_tier::{FetchTiers, LinksUnread, LocatorRef, ServedLinks, render_locator};
use goodfetch_frontier::payload::Payload;
use goodfetch_frontier::trap_links::{self, Mark, Sight, Trap, Verdict};
use goodfetch_frontier::{Narrowing, Patterns, Url, document_base, key_link, resolve_link};
use goodfetch_protocol::connection::{CLOSED, Form};
use goodfetch_protocol::foxhound::crawl::ATTEMPT_ENDED;
use goodfetch_protocol::foxhound::frontier::{
    AbortedDiscoveryRequest, CRAWL_REQUEST_ENQUEUE_LINKS,
    CRAWL_REQUEST_ENQUEUE_LINKS_BY_CLICKING_ELEMENTS, CRAWL_REQUEST_LINKS,
    CrawlRequestEnqueueLinksByClickingElementsParams, CrawlRequestEnqueueLinksParams,
    CrawlRequestLinks, CrawlRequestLinksParams, DiscoveryClickRefusal, EnqueuedLinks,
    EnqueuedLinksByClickingElements, MatchedLink,
};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::Locator;
use goodfetch_protocol::run::{RUN_STATE_UNAVAILABLE, RunDetails, RunId};
use serde_json::Value;

use crate::invariants::Invariants;
use crate::run_state::admission::{Link, LinksBatch, LinksRequest, Suspected};
use crate::run_state::{Asking, StateError};
use crate::serving::{Crawls, LiveCrawl};
use crate::staging::{Marked, Staging};
use crate::work_items::AttemptKey;

/// The handlers of `crawl_request.links`, `crawl_request.enqueue_links` and
/// `crawl_request.enqueue_links_by_clicking_elements` on the live crawls of
/// `crawls`, whose pages `tiers` serve.
pub(crate) fn handlers(crawls: &Crawls, tiers: &FetchTiers) -> [Handler; 3] {
    let (reading, enqueuing, clicking) = (crawls.clone(), crawls.clone(), crawls.clone());
    let (read_on, enqueue_on, click_on) = (tiers.clone(), tiers.clone(), tiers.clone());
    [
        Handler::new(&CRAWL_REQUEST_LINKS, move |params, context| {
            links(params, context, reading.clone(), read_on.clone())
        }),
        Handler::new(&CRAWL_REQUEST_ENQUEUE_LINKS, move |params, context| {
            enqueue_links(params, context, enqueuing.clone(), enqueue_on.clone())
        }),
        Handler::new(
            &CRAWL_REQUEST_ENQUEUE_LINKS_BY_CLICKING_ELEMENTS,
            move |params, context| {
                enqueue_links_by_clicking_elements(
                    params,
                    context,
                    clicking.clone(),
                    click_on.clone(),
                )
            },
        ),
    ]
}

/// The attempt a call names, in its Run.
struct Attempt<'a> {
    run_id: &'a RunId,
    key: AttemptKey<&'a str>,
}

impl Attempt<'_> {
    fn ended(&self, reason: &'static str) -> CallError {
        let AttemptKey {
            work_item,
            lease_epoch,
        } = self.key;
        CallError::new(
            &ATTEMPT_ENDED,
            format!(
                "Attempt {lease_epoch} of crawl request `{work_item}` of the crawl `{}` already ended ({reason}), so no link was read or enqueued.",
                self.run_id
            ),
            &serde_json::json!({
                "crawl_request_id": work_item,
                "reason": reason,
            }),
        )
    }

    fn unavailable(&self, error: impl std::fmt::Display) -> CallError {
        CallError::new(
            &RUN_STATE_UNAVAILABLE,
            format!(
                "The state of the Run `{}` could not take the links: {error}",
                self.run_id
            ),
            &RunDetails {
                run_id: self.run_id.clone(),
                path: None,
            },
        )
    }
}

/// The elements `locator` matches on the page a tier served, with the
/// base URL their links resolve against.
async fn served(
    tiers: &FetchTiers,
    locator: &Locator,
    operation: &'static str,
    work: &CountedWork,
) -> Result<(ServedLinks, Url), CallError> {
    let served = tiers
        .links(locator, operation, work)
        .await
        .ok_or_else(|| {
            CallError::new(
                &CLOSED,
                format!(
                    "No fetch tier serves the page `{}` now, so its links cannot be read: read the page its attempt was given while the attempt runs.",
                    locator.page_id.0
                ),
                &(),
            )
        })?
        .map_err(|unread| match unread {
            LinksUnread::Selector(invalid) => {
                CallError::protocol(ProtocolFailure::InvalidParams, invalid.to_string())
            }
            LinksUnread::Page(error) => error,
        })?;
    let base = document_base(&served.base_url, None).ok_or_else(|| {
        CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!(
                "The page's base URL `{}` is no absolute URL.",
                served.base_url
            ),
        )
    })?;
    Ok((served, base))
}

async fn links(
    params: CrawlRequestLinksParams,
    _context: CallContext,
    crawls: Crawls,
    tiers: FetchTiers,
) -> Result<CrawlRequestLinks, CallError> {
    let attempt = Attempt {
        run_id: &params.run_id,
        key: AttemptKey::new(params.crawl_request_id.as_str(), params.lease_epoch),
    };
    let Some(LiveCrawl { run, staging, .. }) = crawls.live(&params.run_id).await else {
        return Err(attempt.ended("run_closed"));
    };
    // The Lease is held in memory: the run file may not hold its claim yet,
    // in a batch its readers do not see (ADR 0142).
    if !staging.holds(&params.crawl_request_id, params.lease_epoch) {
        return Err(
            attempt.ended(staging.ended_reason(&params.crawl_request_id, params.lease_epoch))
        );
    }
    let (served, base) = served(
        &tiers,
        &params.locator,
        CRAWL_REQUEST_LINKS.name,
        run.identity().metrics().counted_work(),
    )
    .await?;
    Ok(CrawlRequestLinks {
        links: served
            .elements
            .into_iter()
            .map(|element| MatchedLink {
                url: element
                    .href
                    .as_deref()
                    .and_then(|href| resolve_link(href, &base, served.encoding))
                    .map(String::from),
                href: element.href,
                text: element.text,
                attributes: element.attributes.into_iter().collect(),
            })
            .collect(),
    })
}

pub(crate) async fn enqueue_links(
    params: CrawlRequestEnqueueLinksParams,
    context: CallContext,
    crawls: Crawls,
    tiers: FetchTiers,
) -> Result<EnqueuedLinks, CallError> {
    let attempt = Attempt {
        run_id: &params.run_id,
        key: AttemptKey::new(params.crawl_request_id.as_str(), params.lease_epoch),
    };
    let (asking, staging, batch) = prepared(&params, context.form(), &crawls, &tiers).await?;
    match asking.links(batch).await {
        Ok(Some(answered)) => answered,
        // The crawl ended with its attempts.
        Ok(None) => {
            Err(attempt.ended(staging.ended_reason(&params.crawl_request_id, params.lease_epoch)))
        }
        Err(StateError::Closed) => Err(attempt.ended("run_closed")),
        Err(error) => Err(attempt.unavailable(error)),
    }
}

/// Discovers script-only links by clicking every element `params.locator`
/// matches on the attempt's browser page in document order through the guard,
/// aborting navigations, popups and unsafe requests at interception, then
/// admits each discovered URL as an enqueue (issue 1087).
#[expect(
    clippy::too_many_lines,
    reason = "click-discovery enqueue handler validates attempt, patterns, payload, clicks, and stages enqueued URLs"
)]
async fn enqueue_links_by_clicking_elements(
    params: CrawlRequestEnqueueLinksByClickingElementsParams,
    context: CallContext,
    crawls: Crawls,
    tiers: FetchTiers,
) -> Result<EnqueuedLinksByClickingElements, CallError> {
    let attempt = Attempt {
        run_id: &params.run_id,
        key: AttemptKey::new(params.crawl_request_id.as_str(), params.lease_epoch),
    };
    let Some(LiveCrawl {
        run,
        egress,
        invariants,
        asking,
        staging,
        ..
    }) = crawls.live(&params.run_id).await
    else {
        return Err(attempt.ended("run_closed"));
    };
    if !staging.holds(&params.crawl_request_id, params.lease_epoch) {
        return Err(
            attempt.ended(staging.ended_reason(&params.crawl_request_id, params.lease_epoch))
        );
    }
    invariants.payloads().declares(&params.label)?;
    let work = run.identity().metrics().counted_work().clone();
    let include = Patterns::cached(&work, Row::BatchCompilations, &params.include)
        .map_err(CallError::from)?;
    let exclude = Patterns::cached(&work, Row::BatchCompilations, &params.exclude)
        .map_err(CallError::from)?;
    let every = params
        .payload
        .as_ref()
        .map(|p| Arc::new(Payload::of(p.clone(), &work)));
    invariants
        .payloads()
        .check(&params.label, every.as_deref(), &work)?;
    let discovered = tiers
        .discover_links_by_clicking(&params.locator, &context)
        .await?;
    let base = Url::parse(&discovered.base_url).map_err(|_| {
        CallError::protocol(
            ProtocolFailure::InternalError,
            format!(
                "the page's base URL `{}` could not be parsed",
                discovered.base_url
            ),
        )
    })?;
    let reading = Reading {
        invariants: &invariants,
        egress: &egress,
        label: &params.label,
        keeps_fragment: invariants.keeps_fragment(&params.label),
        avoids_trap_links: invariants.avoids_trap_links(&params.label),
        base: &base,
        encoding: goodfetch_frontier::Encoding::for_label(b"utf-8")
            .expect("invariant: utf-8 is a known encoding"),
        narrowing: Narrowing {
            include: &include,
            exclude: &exclude,
        },
        work: &work,
    };
    let mut refused_payload = None;
    let links = reading.read(
        discovered.urls.into_iter().map(|url| {
            (
                Some(url),
                Sight::Layout(trap_links::Seen::default()),
                Chosen::Payload(every.clone()),
            )
        }),
        &mut refused_payload,
    );
    let batch = LinksBatch {
        request: LinksRequest::of_clicking(&params),
        invariants,
        links,
        refused_payload,
    };
    let enqueued = match asking.links(batch).await {
        Ok(Some(answered)) => answered?,
        Ok(None) => {
            return Err(
                attempt.ended(staging.ended_reason(&params.crawl_request_id, params.lease_epoch))
            );
        }
        Err(StateError::Closed) => return Err(attempt.ended("run_closed")),
        Err(error) => return Err(attempt.unavailable(error)),
    };
    let aborted = discovered
        .aborted
        .into_iter()
        .map(|(method, url)| AbortedDiscoveryRequest::UnsafeRequestAborted { method, url })
        .collect();
    let refused = discovered
        .refused
        .into_iter()
        .map(|(index, code, message)| DiscoveryClickRefusal {
            index,
            code,
            message,
        })
        .collect();
    Ok(EnqueuedLinksByClickingElements {
        links: enqueued.links,
        aborted,
        refused,
    })
}

/// Stages the links `params` names with its attempt as
/// [`enqueue_links`] does, unanswered and unrun: its attempt's commit
/// admits them, the first time, in its outcome's one job (ADR 0138), so a
/// code-free attempt, which reads no answer, writes nothing for them
/// before. A link added through a link suspected a trap is marked in
/// Provenance once that commit kept it.
///
/// # Errors
///
/// As [`enqueue_links`]'s before its write, `attempt_ended` once the
/// attempt ended, and [`Staging::defer`]'s refusals.
pub(crate) async fn defer_links(
    params: &CrawlRequestEnqueueLinksParams,
    crawls: &Crawls,
    tiers: &FetchTiers,
) -> Result<(), CallError> {
    let attempt = Attempt {
        run_id: &params.run_id,
        key: AttemptKey::new(params.crawl_request_id.as_str(), params.lease_epoch),
    };
    let (_, staging, batch) = prepared(params, Form::Catalog, crawls, tiers).await?;
    match batch.defer(&staging) {
        Some(deferred) => deferred,
        None => {
            Err(attempt.ended(staging.ended_reason(&params.crawl_request_id, params.lease_epoch)))
        }
    }
}

/// How the live crawl of `params`'s Run is asked, its staging, and the
/// batch of links its locator matches on the served page, owned for the
/// job that admits it, once the crawl declares its Label (`label_unknown`
/// before the page is read), its Payloads fitted and checked, its patterns
/// compiled and each link keyed, on the task that serves the call, with no
/// run file (#2244).
async fn prepared(
    params: &CrawlRequestEnqueueLinksParams,
    form: Form,
    crawls: &Crawls,
    tiers: &FetchTiers,
) -> Result<(Asking, Staging, LinksBatch), CallError> {
    let attempt = Attempt {
        run_id: &params.run_id,
        key: AttemptKey::new(params.crawl_request_id.as_str(), params.lease_epoch),
    };
    if params.payload.is_some() && params.payloads.is_some() {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            "An `enqueueLinks` call takes `payload`, one Payload for every link, or `payloads`, one per link, never both.".to_owned(),
        ));
    }
    let Some(LiveCrawl {
        run,
        egress,
        invariants,
        asking,
        staging,
        ..
    }) = crawls.live(&params.run_id).await
    else {
        return Err(attempt.ended("run_closed"));
    };
    // A Label the crawl does not declare adds no link, even from a page
    // with none (ADR 0093).
    invariants.payloads().declares(&params.label)?;
    let work = run.identity().metrics().counted_work().clone();
    // Each glob compiles once for the engine, from its cache (#1896).
    let include = Patterns::cached(&work, Row::BatchCompilations, &params.include)
        .map_err(CallError::from)?;
    let exclude = Patterns::cached(&work, Row::BatchCompilations, &params.exclude)
        .map_err(CallError::from)?;
    let (served, base) = served(
        tiers,
        &params.locator,
        CRAWL_REQUEST_ENQUEUE_LINKS.name,
        &work,
    )
    .await?;
    payloads_fit(params, form, served.elements.len())?;
    // Each Payload is serialized once, the call's one for every link
    // shared by them all (#1896).
    let every = params
        .payload
        .as_ref()
        .map(|payload| Arc::new(Payload::of(payload.clone(), &work)));
    let reading = Reading {
        invariants: &invariants,
        egress: &egress,
        label: &params.label,
        keeps_fragment: invariants.keeps_fragment(&params.label),
        avoids_trap_links: invariants.avoids_trap_links(&params.label),
        base: &base,
        encoding: served.encoding,
        narrowing: Narrowing {
            include: &include,
            exclude: &exclude,
        },
        work: &work,
    };
    let mut refused_payload = None;
    let links = reading.read(
        served
            .elements
            .into_iter()
            .enumerate()
            .map(|(at, element)| {
                let payload = match &params.payloads {
                    Some(payloads) => match &payloads[at] {
                        Value::Null => Chosen::Skipped,
                        payload => {
                            Chosen::Payload(Some(Arc::new(Payload::of(payload.clone(), &work))))
                        }
                    },
                    None => Chosen::Payload(every.clone()),
                };
                (element.href, element.sight, payload)
            }),
        &mut refused_payload,
    );
    let batch = LinksBatch {
        request: LinksRequest::of(params),
        invariants,
        links,
        refused_payload,
    };
    Ok((asking, staging, batch))
}

/// What the task that serves a links call reads each of its links with:
/// the Run's invariants and its domain policy, the call's Label and
/// patterns, and the document's base URL and encoding.
pub(super) struct Reading<'a> {
    pub(super) invariants: &'a Invariants,
    pub(super) egress: &'a Policy,
    pub(super) label: &'a str,
    /// Whether a request of the call's Label keeps its URL's fragment.
    pub(super) keeps_fragment: bool,
    /// Whether links enqueued to the call's Label avoid trap links
    /// (`crawl.trap_links.avoid`).
    pub(super) avoids_trap_links: bool,
    pub(super) base: &'a Url,
    pub(super) encoding: &'static goodfetch_frontier::Encoding,
    pub(super) narrowing: Narrowing<'a>,
    pub(super) work: &'a CountedWork,
}

impl Reading<'_> {
    /// Keys `href` under this batch's constant invariants, egress policy,
    /// base URL, encoding, fragment policy and narrowing.
    pub(super) fn key(&self, href: &str) -> goodfetch_frontier::Keyed {
        key_link(
            self.invariants.frontier(),
            self.egress,
            goodfetch_frontier::Link {
                href,
                base: self.base,
                encoding: self.encoding,
                keeps_fragment: self.keeps_fragment,
                narrowing: self.narrowing,
            },
        )
    }

    /// Reads every matched element of `items` in order for one batch.
    pub(super) fn read<I>(&self, items: I, refused: &mut Option<CallError>) -> Vec<Link>
    where
        I: IntoIterator<Item = (Option<String>, Sight, Chosen)>,
        I::IntoIter: ExactSizeIterator,
    {
        self.read_with(items, refused, |href| self.key(href))
    }

    /// Reads every matched element of `items` in order using `key` to compute
    /// [`goodfetch_frontier::Keyed`] for each link that reaches keying,
    /// caching `key(href)` by raw `href` for this batch alone (every other
    /// input to [`key_link`] is constant across a `Reading` batch). Payload
    /// validation, trap-link judgement (`Sight`), and element order still run
    /// per occurrence (#4793).
    pub(super) fn read_with<I>(
        &self,
        items: I,
        refused: &mut Option<CallError>,
        mut key: impl FnMut(&str) -> goodfetch_frontier::Keyed,
    ) -> Vec<Link>
    where
        I: IntoIterator<Item = (Option<String>, Sight, Chosen)>,
        I::IntoIter: ExactSizeIterator,
    {
        let iter = items.into_iter();
        let total = iter.len();
        let mut links = Vec::with_capacity(total);
        // Maps raw `href` to the index in `links` of the first `Link::Keyed`
        // entry keyed for it in this batch so unique links move their `Keyed`
        // without cloning and repeated `href`s reuse it without calling
        // `key_link` again.
        let mut keyed_at: HashMap<String, usize> = HashMap::new();
        for (index, (href, sight, chosen)) in iter.enumerate() {
            let cache_for_later = index + 1 < total;
            let link = self.link(href, sight, chosen, refused, |href| {
                if let Some(&prior) = keyed_at.get(href) {
                    let Link::Keyed { keyed, .. } = &links[prior] else {
                        unreachable!("invariant: keyed_at indexes only Link::Keyed entries");
                    };
                    keyed.clone()
                } else {
                    let keyed = key(href);
                    if cache_for_later {
                        keyed_at.insert(href.to_owned(), links.len());
                    }
                    keyed
                }
            });
            links.push(link);
        }
        links
    }

    /// Reads one matched element, its `href`, how a person sees it and the
    /// Payload `chosen` for it: the part of its admission that takes no run
    /// file (#2244). The refusal of the first Payload that does not fit the
    /// Label's schema or the cap is kept in `refused`, each link that has
    /// one being checked.
    fn link(
        &self,
        href: Option<String>,
        sight: Sight,
        chosen: Chosen,
        refused: &mut Option<CallError>,
        key: impl FnOnce(&str) -> goodfetch_frontier::Keyed,
    ) -> Link {
        let Some(href) = href else {
            return Link::NoHref;
        };
        if let Chosen::Payload(payload) = &chosen
            && refused.is_none()
        {
            *refused = self
                .invariants
                .payloads()
                .check(self.label, payload.as_deref(), self.work)
                .err();
        }
        let trap = if self.avoids_trap_links {
            match Judged::of(sight) {
                Some(Judged::Trap(trap)) => return Link::Trap { href, trap },
                Some(Judged::Suspected(trap)) => Some(Suspected::Hidden(trap)),
                Some(Judged::Revealable) => Some(Suspected::Revealable),
                None => None,
            }
        } else {
            None
        };
        let Chosen::Payload(payload) = chosen else {
            return Link::Skipped { href };
        };
        let keyed = key(&href);
        Link::Keyed {
            href,
            keyed,
            payload,
            trap,
        }
    }
}

/// `invalid_params` when `params`'s `payloads` do not give one Payload for each
/// of the `elements` its locator matches.
fn payloads_fit(
    params: &CrawlRequestEnqueueLinksParams,
    form: Form,
    elements: usize,
) -> Result<(), CallError> {
    match &params.payloads {
        Some(payloads) if payloads.len() != elements => {
            let rendered = if params.locator.steps.is_empty() {
                params.locator.selector.clone()
            } else {
                render_locator(form, LocatorRef::of(&params.locator), None)
            };
            Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!(
                    "`payloads` holds {} Payloads, but the locator `{rendered}` matches {elements} elements: give one per element, in the order `crawl_request.links` read them.",
                    payloads.len(),
                ),
            ))
        }
        _ => Ok(()),
    }
}

/// What the program chose for one matched element's link.
pub(super) enum Chosen {
    /// Its Payload, if any, serialized once.
    Payload(Option<Arc<Payload>>),
    /// Its Payload function skipped it.
    Skipped,
}

/// What `trap_links` made of a link a person may not see.
#[derive(Clone, Copy, Debug)]
enum Judged {
    /// Its browser page's layout hides it: it is not added.
    Trap(Trap),
    /// Its served document's markup hides it, which no layout confirms: it
    /// is added, marked as a suspected trap a browser tier never follows.
    Suspected(Trap),
    /// A menu, a tab or a disclosure a person opens hides it, on either
    /// tier: it is added, marked as a suspected trap every tier follows.
    Revealable,
}

impl Judged {
    /// What `trap_links` makes of the link `sight` describes; `None` for
    /// one a person sees.
    fn of(sight: Sight) -> Option<Self> {
        let (seen, hidden): (_, fn(Trap) -> Self) = match sight {
            Sight::Layout(seen) => (seen, Self::Trap),
            Sight::Markup(seen) => (seen, Self::Suspected),
        };
        match trap_links::judge(&seen) {
            Verdict::Seen => None,
            Verdict::Revealable => Some(Self::Revealable),
            Verdict::Trap(trap) => Some(hidden(trap)),
        }
    }
}

/// Marks in the Run's Provenance, `trap_link_suspected`, each request of
/// `suspected`, with its URL, that the attempt of the request `from`
/// committed as added through a link its served document's markup hides,
/// or that a menu, a tab or a disclosure a person opens hides
/// (`revealable`, followed on every tier) (ADR 0035), once that attempt
/// committed: a discarded attempt marks nothing.
pub(crate) async fn mark_suspected(trace: &RunTrace, from: &str, suspected: &[Marked]) {
    if !trace.logs_provenance() {
        return;
    }
    for Marked { id, url, mark } in suspected {
        let entry = serde_json::json!({
            "action": trap_links::SUSPECTED_ACTION,
            "crawl_request_id": id,
            "url": url,
            "from": from,
            "revealable": *mark == Mark::Revealable,
        });
        if let Err(error) = trace.provenance(entry).await {
            tracing::warn!(%error, "a suspected trap link's Provenance entry cannot be written");
        }
    }
}
