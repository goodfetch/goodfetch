//! One leased source fetch on the Run's HTTP tier. Sitemaps and feeds use
//! the same address check, robots.txt policy, Politeness and response limits
//! (ADRs 0067, 0093 and 0139). Neither runs a handler.

use goodfetch_engine::response_limits::Limits;
use goodfetch_engine::robots_txt::Fetched;
use goodfetch_fetch_tier::{HttpTier, Reading, Request, SourceFetched, SourceKind};
use goodfetch_frontier::{sitemap, syndication};
use goodfetch_protocol::foxhound::crawl::RESPONSE_NOT_OK;
use serde_json::{Map, Value};

use super::{Answer, AttemptFailure, On, address_check, failed, fetch_failed};
use crate::attempt_outcome::{FeedRead, SourceDocument};

impl On<'_> {
    /// A source runs no before-request Hook. Even when ordinary requests
    /// take their Permit after those Hooks, a source needs its Permit first.
    pub(super) async fn source(&self, http: &HttpTier, kind: SourceKind) -> Answer {
        if let Some(ended) = self.permitted().await {
            return ended;
        }
        let http = http.keeping_cookies_of(&self.session.id);
        tokio::select! {
            biased;
            answer = self.read_source(&http, kind) => answer,
            _ = self.lease.ended() => Answer::LeaseEnded,
        }
    }

    async fn read_source(&self, http: &HttpTier, kind: SourceKind) -> Answer {
        let identity = self.run.identity();
        let Some(url) = self.leased.parsed_url(identity.metrics().counted_work()) else {
            return unreadable(
                kind,
                &self.leased.crawl_request.url,
                "its URL does not parse",
            );
        };
        if let Err(refused) = address_check(identity, http, self.leased, url.as_url()).await {
            return refused;
        }
        let robots = match self
            .site_preferences_judged(Request::Source, url.as_url())
            .await
        {
            Ok(read) => read,
            Err(refused) => return refused,
        };
        let hand_over = self.hand_over;
        if kind == SourceKind::Sitemap && sitemap::is_robots_txt(url.as_url()) {
            hand_over.fetch_admission.give_back();
            return robots_sitemaps(robots.as_ref().map(Reading::copy));
        }

        let limits = Limits::of_run(identity.settings());
        let fetched = http.fetch_source(kind, &url, hand_over).await;
        hand_over.fetch_admission.give_back();
        match fetched {
            Ok(SourceFetched::Modified { body, headers }) => {
                let _body_guard = hand_over
                    .attempt_bytes
                    .body_fetched(u64::try_from(body.len()).unwrap_or(u64::MAX));
                let document = match kind {
                    SourceKind::Sitemap => {
                        sitemap::read_file(url.as_str(), &body, limits).map(SourceDocument::Sitemap)
                    }
                    SourceKind::Syndication => syndication::read_file(url.as_str(), &body, limits)
                        .map(|document| {
                            SourceDocument::Syndication(Box::new(FeedRead {
                                document: Some(document),
                                headers,
                            }))
                        }),
                };
                match document {
                    Ok(document) => Answer::SourceRead(document),
                    Err(sitemap::Refusal::Unreadable(why)) => {
                        unreadable(kind, url.as_str(), &why.0)
                    }
                    Err(sitemap::Refusal::Limit(exceeded)) => failed(&exceeded.error()),
                }
            }
            Ok(SourceFetched::NotModified { headers }) => {
                let _body_guard = hand_over.attempt_bytes.body_fetched(0);
                Answer::SourceRead(SourceDocument::Syndication(Box::new(FeedRead {
                    document: None,
                    headers,
                })))
            }
            Err(failure) => fetch_failed(&failure),
        }
    }
}

/// A robots.txt seed uses the copy already read for the site, even when
/// the crawl ignores robots.txt. A second request could see a different file.
fn robots_sitemaps(copy: Option<&Fetched>) -> Answer {
    let entries = match copy {
        Some(Fetched::File(file)) => file
            .sitemaps()
            .iter()
            .map(sitemap::SitemapIndexEntry::loc)
            .collect(),
        Some(Fetched::Unreachable(reason)) => {
            return Answer::RobotsTxtUnreachable(format!(
                "The site's robots.txt could not be read ({reason}), so its sitemaps were not read."
            ));
        }
        Some(Fetched::Withheld(error)) => return failed(&error.0),
        Some(Fetched::NotRecorded(missing)) => return failed(&missing.to_call_error()),
        Some(Fetched::NotFound(_) | Fetched::Unavailable(_)) | None => Vec::new(),
    };
    Answer::SourceRead(SourceDocument::Sitemap(sitemap::Document::Sitemaps(
        entries,
    )))
}

fn unreadable(kind: SourceKind, url: &str, why: &str) -> Answer {
    let kind = kind.description();
    let mut details = Map::new();
    details.insert("url".to_owned(), Value::from(url));
    Answer::failed(AttemptFailure::entered(
        RESPONSE_NOT_OK.name.to_owned(),
        false,
        format!("The {kind} {url} could not be read: {why}."),
        details,
    ))
}
