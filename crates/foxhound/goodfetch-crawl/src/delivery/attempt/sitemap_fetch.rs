//! A sitemap's fetch as one attempt (ADR 0093): the attempt of a sitemap
//! seed's work item, which reads its origin's robots.txt as a page's does,
//! fetches its sitemap on the Run's HTTP tier and reads it, plain or gzip,
//! within sitemaps.org's limits and the Run's response limits (ADR 0067),
//! running no handler.

use goodfetch_engine::response_limits::Limits;
use goodfetch_engine::robots_txt::Fetched;
use goodfetch_fetch_tier::{ConditionalRevisit, HttpTier, Reading, Request, SyndicationFetched};
use goodfetch_frontier::{ParsedUrl, sitemap, syndication};
use goodfetch_protocol::foxhound::crawl::RESPONSE_NOT_OK;
use serde_json::{Map, Value};

use super::{Answer, AttemptFailure, On, address_check, failed, fetch_failed};

impl On<'_> {
    /// The fetch of a sitemap seed's sitemap, or of the robots.txt whose
    /// `Sitemap:` lines it reads (ADR 0093), under the lease, on the Run's
    /// HTTP tier, whatever `fetch.tier` says: its URL judged by the address
    /// check first, then its origin's robots.txt read while the crawl obeys
    /// it, which may refuse it as it refuses a page, and the sitemap
    /// read, plain or gzip, within sitemaps.org's limits and the Run's
    /// response limits, no handler run, each hop's send recorded as its
    /// domain's start and its latency for the adaptive delay, for every run sharing
    /// it, through the attempt's hand-over as a page's hops are. A
    /// robots.txt seed reads the copy its origin's robots.txt read gave,
    /// with no second fetch, whether or not the crawl obeys robots.txt,
    /// since the crawl asked for its `Sitemap:` lines (ADR 0138). It runs
    /// no Hook, so in a crawl that takes each Permit after a request's
    /// before-request Hooks it takes its own first ([`On::permitted`]).
    pub(super) async fn sitemap(&self, http: &HttpTier) -> Answer {
        if let Some(ended) = self.permitted().await {
            return ended;
        }
        let (run, leased, lease) = (self.run, self.leased, self.lease);
        // A sitemap seed's Session sends from its own transport, keeping
        // its cookies there (`AttemptPlan::sends_from`).
        let http = &http.keeping_cookies_of(&self.session.id);
        tokio::select! {
            biased;
            answer = async {
                // The address check judges the seed's URL before anything is
                // sent for it, its robots.txt included, as a page's (spec
                // #565): a refused address ends it `skipped` with
                // `domain_policy`, never retried and never backing its
                // domain off.
                let url = match leased.url.clone() {
                    Some(url) => url,
                    None => match ParsedUrl::parse_counted(
                        run.identity().metrics().counted_work(),
                        &leased.crawl_request.url,
                    ) {
                        Ok(url) => url,
                        Err(_) => {
                            return unreadable(&leased.crawl_request.url, "its URL does not parse");
                        }
                    },
                };
                if let Err(refused) = address_check(
                    run.identity(),
                    http,
                    leased,
                    &leased.crawl_request.url,
                    Some(&url),
                )
                .await
                {
                    return refused;
                }
                let hand_over = self.hand_over;
                let read = match self
                    .site_preferences_judged(Request::Sitemap, url.as_url())
                    .await
                {
                    Ok(read) => read,
                    Err(refused) => return refused,
                };
                if sitemap::is_robots_txt(url.as_url()) {
                    hand_over.fetch_admission.give_back();
                    return match read.as_ref().map(Reading::copy) {
                        Some(Fetched::File(file)) => Answer::SourceRead(Box::new(
                            crate::attempt_outcome::SourceDocument::Sitemap(
                                sitemap::Document::Sitemaps(
                                    file.sitemaps()
                                        .iter()
                                        .map(sitemap::SitemapIndexEntry::loc)
                                        .collect(),
                                ),
                            ),
                        )),
                        Some(Fetched::Unreachable(reason)) => Answer::RobotsTxtUnreachable(format!(
                            "The site's robots.txt could not be read ({reason}), so its sitemaps were not read."
                        )),
                        Some(Fetched::Withheld(error)) => super::failed(&error.0),
                        Some(Fetched::NotRecorded(missing)) => {
                            super::failed(&missing.to_call_error())
                        }
                        Some(Fetched::NotFound(_) | Fetched::Unavailable(_)) | None => {
                            Answer::SourceRead(Box::new(
                                crate::attempt_outcome::SourceDocument::Sitemap(
                                    sitemap::Document::Sitemaps(Vec::new()),
                                ),
                            ))
                        }
                    };
                }
                let limits = Limits::of_run(run.identity().settings());
                let fetched = http.sitemap(&url, hand_over).await;
                hand_over.fetch_admission.give_back();
                match fetched {
                    Ok(body) => {
                        let _body_guard = hand_over
                            .attempt_bytes
                            .body_fetched(u64::try_from(body.len()).unwrap_or(u64::MAX));
                        match sitemap::read_file(url.as_str(), &body, limits) {
                            Ok(document) => Answer::SourceRead(Box::new(
                                crate::attempt_outcome::SourceDocument::Sitemap(document),
                            )),
                            Err(sitemap::Refusal::Unreadable(why)) => {
                                unreadable(url.as_str(), &why.0)
                            }
                            Err(sitemap::Refusal::Limit(exceeded)) => failed(&exceeded.error()),
                        }
                    }
                    Err(failure) => fetch_failed(&failure),
                }
            } => answer,
            _ = lease.ended() => Answer::LeaseEnded,
        }
    }

    /// The fetch of a syndication seed's feed (ADRs 0093 and 0139): same
    /// address check, robots.txt check and Politeness permit as [`Self::sitemap`],
    /// parsed as RSS 2.0, RSS 1.0 or Atom 1.0 within the Run's response limits
    /// and running no handler.
    pub(super) async fn syndication(&self, http: &HttpTier) -> Answer {
        if let Some(ended) = self.permitted().await {
            return ended;
        }
        let (run, leased, lease) = (self.run, self.leased, self.lease);
        let http = &http.keeping_cookies_of(&self.session.id);
        tokio::select! {
            biased;
            answer = async {
                let url = match leased.url.clone() {
                    Some(url) => url,
                    None => match ParsedUrl::parse_counted(
                        run.identity().metrics().counted_work(),
                        &leased.crawl_request.url,
                    ) {
                        Ok(url) => url,
                        Err(_) => {
                            return unreadable_source(
                                "syndication feed",
                                &leased.crawl_request.url,
                                "its URL does not parse",
                            );
                        }
                    },
                };
                if let Err(refused) = address_check(
                    run.identity(),
                    http,
                    leased,
                    &leased.crawl_request.url,
                    Some(&url),
                )
                .await
                {
                    return refused;
                }
                if let Err(refused) = self
                    .site_preferences_judged(Request::Sitemap, url.as_url())
                    .await
                {
                    return refused;
                }
                let limits = Limits::of_run(run.identity().settings());
                let conditional = leased.revisit_row.as_ref().and_then(|row| {
                    (row.etag.is_some() || row.last_modified.is_some()).then(|| {
                        ConditionalRevisit {
                            etag: row.etag.clone(),
                            last_modified: row.last_modified.clone(),
                        }
                    })
                });
                let fetched = http.syndication(&url, self.hand_over, conditional.as_ref()).await;
                self.hand_over.fetch_admission.give_back();
                match fetched {
                    Ok(SyndicationFetched::Modified { body, headers }) => {
                        let _body_guard = self
                            .hand_over
                            .attempt_bytes
                            .body_fetched(u64::try_from(body.len()).unwrap_or(u64::MAX));
                        match syndication::read_file(url.as_str(), &body, limits) {
                            Ok(document) => Answer::SourceRead(Box::new(
                                crate::attempt_outcome::SourceDocument::Syndication {
                                    document,
                                    headers,
                                },
                            )),
                            Err(sitemap::Refusal::Unreadable(why)) => {
                                unreadable_source("syndication feed", url.as_str(), &why.0)
                            }
                            Err(sitemap::Refusal::Limit(exceeded)) => failed(&exceeded.error()),
                        }
                    }
                    Ok(SyndicationFetched::NotModified { headers }) => {
                        let _body_guard = self.hand_over.attempt_bytes.body_fetched(0);
                        Answer::SourceRead(Box::new(
                            crate::attempt_outcome::SourceDocument::SyndicationUnchanged {
                                headers,
                            },
                        ))
                    }
                    Err(failure) => fetch_failed(&failure),
                }
            } => answer,
            _ = lease.ended() => Answer::LeaseEnded,
        }
    }
}

/// A sitemap's fetch whose file at `url` is no sitemap, for `why`: not
/// retried, since the site answers the same again; its seed reports it.
fn unreadable(url: &str, why: &str) -> Answer {
    unreadable_source("sitemap", url, why)
}

fn unreadable_source(kind: &str, url: &str, why: &str) -> Answer {
    let mut details = Map::new();
    details.insert("url".to_owned(), Value::from(url));
    Answer::failed(AttemptFailure::entered(
        RESPONSE_NOT_OK.name.to_owned(),
        false,
        format!("The {kind} {url} could not be read: {why}."),
        details,
    ))
}
