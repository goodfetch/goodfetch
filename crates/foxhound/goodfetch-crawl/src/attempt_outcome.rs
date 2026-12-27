//! An attempt's outcome, one job of the run state's writer (ADR 0138):
//! what its Session's score changed, its tier choice once classified, then
//! its commit, its links, Lease's commit and Records included, or its work
//! item's end. What its page teaches the Frontier is no part of it: the
//! page noted it, and the end of a batch teaches it (#2169). A job's
//! failure rolls back that attempt's outcome alone, every other job of its
//! group left as it was.

use std::sync::Arc;
use std::time::SystemTime;

use goodfetch_counted_work::CountedWork;
use goodfetch_engine::admission::Keys;
use goodfetch_engine::egress::Policy;
use goodfetch_frontier::lastmod_trust::{self, ClaimKind, TrustThresholds};
use goodfetch_frontier::revisit::{self, RevisitRow};
use goodfetch_frontier::{sitemap, syndication};
use goodfetch_protocol::foxhound::continuous::{LastmodHint, RevisitPolicy};
use goodfetch_session_pool::Changes;
use rusqlite::Connection;

use crate::lease::{Commit, Committed};
use crate::tier_choice::{self, Unit};
use crate::work_items::{self, Again, AttemptKey, Changed, EndWrite, Leased, Unsuccessful};

/// How an attempt's work item ends.
pub(crate) enum Ending {
    /// It commits what it staged.
    Commit(Commit),
    /// It ends `unsuccessful`, at `ended_at`.
    End {
        work_item: String,
        lease_epoch: u64,
        unsuccessful: Unsuccessful,
        ended_at: SystemTime,
    },
    /// Its sitemap or syndication feed's `document` is read, its entries
    /// admitted under `egress` and `invariants` (ADRs 0093 and 0139).
    Source {
        attempt: AttemptKey<String>,
        egress: Arc<Policy>,
        invariants: Arc<goodfetch_frontier::Invariants>,
        document: SourceDocument,
        options: Box<SourceReadOptions>,
        keys: Keys,
        work: CountedWork,
    },
}

/// Options for reading a sitemap or syndication source document (ADR 0139).
#[derive(Clone, Debug, Default)]
pub(crate) struct SourceReadOptions {
    /// Sitemap date/age/change options.
    pub(crate) sitemap: sitemap::ReadOptions,
    /// `<changefreq>` and `<priority>` site-hint switches.
    pub(crate) hints: work_items::SitemapHintPolicy,
    /// When `crawl.continuous` is on, plan for scheduling the source's next
    /// standing re-read in the same writer transaction.
    pub(crate) revisit: Option<SourceRevisitPlan>,
}

/// Parameters for evaluating `<lastmod>` and `news:publication_date` claims
/// during a standing sitemap read (ADR 0139, spec #1836).
#[derive(Clone, Debug)]
pub(crate) struct LastmodClaimConfig {
    /// Per-Label settings (for `revisit.policy` and `revisit.site_hints.lastmod`).
    pub(crate) labels: Arc<crate::labels::Declared>,
    /// Run-level fallback `revisit.policy`.
    pub(crate) run_policy: RevisitPolicy,
    /// Run-level fallback `revisit.site_hints.lastmod`.
    pub(crate) run_hint: LastmodHint,
}

/// Parameters for scheduling a standing sitemap or syndication source's next
/// re-read in a Continuous crawl (ADR 0139).
#[derive(Clone, Debug)]
pub(crate) struct SourceRevisitPlan {
    /// `crawl.sitemap.revisit` policy (adaptive 24h / 1h..30d by default).
    pub(crate) sitemap_policy: RevisitPolicy,
    /// `crawl.sitemap.news_revisit` policy (adaptive 1h / 15m..24h by default).
    pub(crate) news_policy: RevisitPolicy,
    /// `crawl.syndication.revisit` policy (`entry_rate` 15m..24h by default).
    pub(crate) syndication_policy: RevisitPolicy,
    /// HTTP caching header floor switches (`revisit.site_hints.*`).
    pub(crate) site_hints: revisit::SiteHintSwitches,
    /// `revisit.site_hints.ttl` (`true` by default).
    pub(crate) use_ttl: bool,
    /// `revisit.site_hints.sy_update_period` (`true` by default).
    pub(crate) use_sy_update_period: bool,
    /// Current wall-clock time in milliseconds since the Unix epoch.
    pub(crate) now_ms: u64,
    /// The source's URL.
    pub(crate) url: String,
    /// The source's domain key.
    pub(crate) domain_key: String,
    /// Previous persisted revisit row for this source, if any.
    pub(crate) previous: Option<RevisitRow>,
    /// Whether `run.finish()` has been requested (schedule no further re-read).
    pub(crate) let_finish: bool,
    /// Per-Label policies and `<lastmod>` hint switches for claim evaluation.
    pub(crate) lastmod: Option<Arc<LastmodClaimConfig>>,
    pub(crate) subscription: Option<FeedSubscription>,
}

#[derive(Clone, Debug)]
pub(crate) enum FeedSubscription {
    Listening,
    Registered {
        hub: goodfetch_frontier::Url,
        poll_factor: Option<u64>,
    },
}

#[derive(Debug)]
pub(crate) enum HubUpdate {
    Announced(goodfetch_frontier::Url),
    Withdrawn,
}

/// Parameters for judging an open `<lastmod>` / `news:publication_date` claim
/// (or recording a miss) inside the outcome's Run-state batch transaction
/// (ADR 0139, ADR 0140 F2, spec #1836).
#[derive(Clone, Debug)]
pub(crate) struct ClaimJudgement {
    /// URL host name.
    pub(crate) host: String,
    /// URL domain key.
    pub(crate) domain_key: String,
    /// Whether the visit observed a content change (`true`) or was unchanged (`false`).
    pub(crate) changed: bool,
    /// Whether this was a revisit (`visits > 1`), as opposed to a first visit.
    pub(crate) is_revisit: bool,
    /// Configured `crawl.sitemap.lastmod_trust.*` thresholds.
    pub(crate) thresholds: TrustThresholds,
}

/// The parsed document of a non-handler source fetch (sitemap or syndication
/// feed).
pub(crate) enum SourceDocument {
    Sitemap(sitemap::Document),
    Syndication(Box<FeedRead>),
}

pub(crate) struct FeedRead {
    /// None for a conditional read answered with 304.
    pub(crate) document: Option<syndication::FeedDocument>,
    pub(crate) headers: goodfetch_fetch_tier::SourceHeaders,
}

/// Feeds discovered via `<link rel="alternate">` on a committed page, admitted
/// in the same Run-state batch transaction (`crawl.syndication.discover`,
/// ADR 0139, ADR 0140 F2).
pub(crate) struct DiscoveredFeeds {
    pub(crate) feeds: Vec<String>,
    pub(crate) label: String,
    pub(crate) egress: Arc<Policy>,
    pub(crate) invariants: Arc<goodfetch_frontier::Invariants>,
    pub(crate) keys: Keys,
}

/// An attempt's outcome, written in one job.
pub(crate) struct Outcome {
    /// What its Session's score changed in the crawl's Session pool.
    pub(crate) scored: Changes,
    /// Its Label's tier choice on its domain, once its sample classified
    /// it.
    pub(crate) chosen: Option<(String, String, Unit)>,
    /// Updated Continuous crawl revisit row written in the same transaction
    /// when the attempt commits (ADR 0139, ADR 0140); `None` on batch crawls.
    pub(crate) revisit: Option<RevisitRow>,
    /// Whether `crawl.continuous.forget_after` is configured so `visited.last_seen_at`
    /// must be stamped alongside the revisit row (ADR 0139).
    pub(crate) touch_visited: bool,
    /// `<lastmod>` / `news:publication_date` claim judgement written in the
    /// same transaction as the outcome (0 extra transactions, ADR 0140 F2).
    pub(crate) claim_judgement: Option<ClaimJudgement>,
    /// RSS/Atom feeds discovered on a committed page (`crawl.syndication.discover`).
    pub(crate) discovered_feeds: Option<DiscoveredFeeds>,
    /// Updated WARC file committed lengths written in the same transaction as
    /// this attempt's outcome (ADR 0122).
    pub(crate) warc_files: Vec<goodfetch_engine::run_trace::CommittedWarcFile>,
    pub(crate) ending: Ending,
}

/// What an outcome's job did to its work item.
#[derive(Debug)]
pub(crate) enum Ended {
    /// It committed.
    Committed(Committed),
    /// The run file holds a later lease of it: nothing ended it.
    LeaseLost,
    /// It ended unsuccessful, `ended` when the run file still held its
    /// lease, with the failure's code its Run's outcomes count, and
    /// whether it waits again, for a retry or released.
    Unsuccessful {
        ended: bool,
        recorded: Option<String>,
        again: Again,
    },
    /// A sitemap or feed was read while its lease still held: each work item
    /// its read added, keyed, in order, as its first lease takes it, plus
    /// the updated standing-source [`RevisitRow`] in a Continuous crawl,
    /// any visited URLs whose revisits were brought forward by trusted
    /// `<lastmod>` or `news:publication_date` claims, and whether the file
    /// was flagged `lastmod_generated`.
    SourceRead {
        added: Option<Vec<Leased>>,
        revisit: Option<Box<RevisitRow>>,
        brought_forward: Vec<RevisitRow>,
        forgotten_work_items: Vec<String>,
        lastmod_generated: bool,
        hub_update: Option<HubUpdate>,
    },
}

/// What an outcome's job answers.
#[derive(Debug)]
pub(crate) struct Written {
    /// How its work item ended.
    pub(crate) ended: Ended,
    /// What the job changed of the crawl's requests by state, for the
    /// crawl's Run state to count.
    pub(crate) changed: Changed,
    /// Accepted row bytes written by this outcome's job, counted toward
    /// `run_state.batch.bytes` once the savepoint succeeds.
    pub(crate) bytes: u64,
}

impl Outcome {
    /// Writes the outcome in `connection`'s transaction, returning how the work
    /// item ended and what changed. Only a Run with Batch delivery enabled
    /// writes `batch_deliveries` rows in the same transaction.
    ///
    /// # Errors
    ///
    /// The run state's: the job's savepoint then rolls it back whole.
    pub(crate) fn write_with_batch(
        self,
        connection: &Connection,
        batch_enabled: bool,
    ) -> rusqlite::Result<Written> {
        let Self {
            scored,
            chosen,
            revisit,
            touch_visited,
            claim_judgement,
            discovered_feeds,
            warc_files,
            ending,
        } = self;
        if !scored.is_empty() {
            scored.write(connection)?;
        }
        if let Some((label, domain_key, unit)) = chosen {
            tier_choice::record(connection, &label, &domain_key, &unit)?;
        }
        let mut changed = Changed::default();
        let ended = match ending {
            Ending::Commit(commit) => write_commit_ending(
                connection,
                commit,
                batch_enabled,
                revisit.map(|row| (row, touch_visited, claim_judgement)),
                discovered_feeds,
                &mut changed,
            )?,
            Ending::End {
                work_item,
                lease_epoch,
                unsuccessful,
                ended_at,
            } => {
                let ended = end(
                    &mut EndWrite {
                        connection,
                        ended_at,
                        changed: &mut changed,
                    },
                    AttemptKey::new(&work_item, lease_epoch),
                    unsuccessful,
                )?;
                if batch_enabled
                    && matches!(
                        ended,
                        Ended::Unsuccessful {
                            ended: true,
                            again: Again::Not,
                            ..
                        }
                    )
                {
                    crate::batch_ledger::record_work_item_outcome(connection, &work_item)?;
                }
                if matches!(
                    ended,
                    Ended::Unsuccessful {
                        ended: true,
                        again: Again::Not,
                        ..
                    }
                ) && let Some(row) = revisit
                {
                    write_revisit_and_claim(connection, &row, touch_visited, claim_judgement)?;
                }
                ended
            }
            Ending::Source {
                attempt,
                egress,
                invariants,
                document,
                options,
                keys,
                work,
            } => write_source(
                SourceWrite {
                    connection,
                    attempt: &attempt,
                    egress: &egress,
                    invariants: &invariants,
                    options: *options,
                    keys: &keys,
                    work: &work,
                    changed: &mut changed,
                },
                &document,
            )?,
        };
        record_warc_if_committed(connection, &ended, &warc_files)?;
        let bytes = ended_leasable_bytes(&ended);
        Ok(Written {
            ended,
            changed: changed.with_sitemaps(connection)?,
            bytes,
        })
    }
}

fn ended_leasable_bytes(ended: &Ended) -> u64 {
    match ended {
        Ended::Committed(committed) => committed.bytes,
        Ended::SourceRead {
            added: Some(added), ..
        } => crate::lease::leasable_bytes(added),
        Ended::LeaseLost | Ended::Unsuccessful { .. } | Ended::SourceRead { added: None, .. } => 0,
    }
}

fn write_commit_ending(
    connection: &Connection,
    commit: Commit,
    batch_enabled: bool,
    revisit: Option<(RevisitRow, bool, Option<ClaimJudgement>)>,
    discovered_feeds: Option<DiscoveredFeeds>,
    changed: &mut Changed,
) -> rusqlite::Result<Ended> {
    let batch_work_item = batch_enabled.then(|| commit.work_item().to_owned());
    let Some(mut committed) = commit.write(connection, changed)? else {
        return Ok(Ended::LeaseLost);
    };
    if let Some(work_item) = batch_work_item.as_deref() {
        crate::batch_ledger::record_work_item_outcome(connection, work_item)?;
    }
    if let Some((row, touch_visited, claim_judgement)) = revisit {
        write_revisit_and_claim(connection, &row, touch_visited, claim_judgement)?;
    }
    if let Some(discovered) = discovered_feeds {
        let added = work_items::admit_discovered_feeds(
            connection,
            &discovered.invariants,
            &discovered.egress,
            &discovered.feeds,
            &discovered.label,
            (&discovered.keys, changed),
        )?;
        committed.bytes = committed
            .bytes
            .saturating_add(crate::lease::leasable_bytes(&added));
        committed.keyed.extend(added);
    }
    Ok(Ended::Committed(committed))
}

fn record_warc_if_committed(
    connection: &Connection,
    ended: &Ended,
    warc_files: &[goodfetch_engine::run_trace::CommittedWarcFile],
) -> rusqlite::Result<()> {
    if matches!(
        ended,
        Ended::Committed(_) | Ended::SourceRead { added: Some(_), .. }
    ) {
        crate::warc::record_committed(connection, warc_files)?;
    }
    Ok(())
}

/// Upserts `row`, prunes older outcomes for the URL, stamps `visited.last_seen_at`,
/// and judges any open `<lastmod>` / `news:publication_date` claim in the same
/// Run-state batch transaction (0 extra transactions, ADR 0139 / ADR 0140 F2).
fn write_revisit_and_claim(
    connection: &Connection,
    row: &RevisitRow,
    touch_visited: bool,
    claim_judgement: Option<ClaimJudgement>,
) -> rusqlite::Result<()> {
    revisit::upsert(connection, row)?;
    work_items::prune_old_outcomes(connection, &row.work_item)?;
    if touch_visited && let Some(seen_at_ms) = row.last_fetched_at {
        goodfetch_frontier::VisitedStore::new(connection)
            .touch_visited(&row.work_item, seen_at_ms)?;
    }
    if let Some(judge) = claim_judgement {
        lastmod_trust::judge_visit(
            connection,
            &row.work_item,
            &judge.host,
            &judge.domain_key,
            judge.changed,
            judge.is_revisit,
            judge.thresholds,
        )?;
    }
    Ok(())
}

/// Ends `attempt` `unsuccessful` as `write` says, as [`work_items::end`]
/// does.
pub(crate) fn end(
    write: &mut EndWrite<'_>,
    attempt: AttemptKey<&str>,
    unsuccessful: Unsuccessful,
) -> rusqlite::Result<Ended> {
    if let Unsuccessful::RateLimitRetry(failure) = unsuccessful {
        let staged = work_items::end_rate_limit_retry(
            write.connection,
            attempt.work_item,
            attempt.lease_epoch,
            &failure,
            write.ended_at,
            write.changed,
        )?;
        let (ended, recorded, again) = match staged {
            Some(true) => (true, Some(failure.code), Again::RateLimitRetried),
            Some(false) => (true, None, Again::Not),
            None => (false, None, Again::Not),
        };
        return Ok(Ended::Unsuccessful {
            ended,
            recorded,
            again,
        });
    }
    let (recorded, again) = match &unsuccessful {
        Unsuccessful::Retried(failure) => (Some(failure.code.clone()), Again::Retried),
        Unsuccessful::Failed(failure) => (Some(failure.code.clone()), Again::Not),
        Unsuccessful::Skipped { .. }
        | Unsuccessful::Blocked(_)
        | Unsuccessful::Unchanged
        | Unsuccessful::Gone => (None, Again::Not),
        Unsuccessful::Released => (None, Again::Released),
        Unsuccessful::RateLimitRetry(_) => unreachable!("handled above"),
    };
    let ended = work_items::end(
        write.connection,
        attempt.work_item,
        attempt.lease_epoch,
        unsuccessful,
        write.ended_at,
        write.changed,
    )?;
    Ok(Ended::Unsuccessful {
        ended,
        recorded,
        again,
    })
}

/// Shared write-transaction inputs for recording a sitemap or syndication source read.
struct SourceWrite<'a> {
    connection: &'a Connection,
    attempt: &'a AttemptKey<String>,
    egress: &'a Policy,
    invariants: &'a goodfetch_frontier::Invariants,
    options: SourceReadOptions,
    keys: &'a Keys,
    work: &'a CountedWork,
    changed: &'a mut Changed,
}

/// Writes a sitemap or syndication source read and, in a Continuous crawl,
/// upserts its next standing-source [`RevisitRow`] in the same transaction.
fn write_source(write: SourceWrite<'_>, document: &SourceDocument) -> rusqlite::Result<Ended> {
    let mut forgotten_work_items = Vec::new();
    if let Some(forget_ms) = write.invariants.forget_after_ms()
        && let Some(now_ms) = write.options.revisit.as_ref().map(|plan| plan.now_ms)
    {
        let store = goodfetch_frontier::VisitedStore::new(write.connection);
        store.stamp_unseen(now_ms)?;
        let stale = store.forget_stale(now_ms.saturating_sub(forget_ms))?;
        if !stale.is_empty() {
            let (identities, work_items): (Vec<String>, Vec<String>) = stale.into_iter().unzip();
            if let Some(unwritten) = write.invariants.unwritten() {
                unwritten.forget(&identities);
            }
            forgotten_work_items = work_items;
        }
    }
    let work_item = write.attempt.work_item.as_str();
    let ctx = work_items::SourceReadContext {
        invariants: write.invariants,
        policy: write.egress,
        attempt: AttemptKey::new(work_item, write.attempt.lease_epoch),
        options: write.options.sitemap,
        keys: write.keys,
        work: write.work,
    };
    let mut revisit = None;
    let mut brought_forward = Vec::new();
    let mut lastmod_generated = false;
    let mut hub_update = None;
    let added = match document {
        SourceDocument::Sitemap(document) => {
            let read = work_items::read_sitemap(
                write.connection,
                ctx,
                document,
                &write.options.hints,
                write.changed,
            )?;
            if let (Some((_, outcome)), Some(plan)) = (&read, write.options.revisit) {
                if ctx.options.read_lastmod && !plan.let_finish {
                    (brought_forward, lastmod_generated) =
                        apply_sitemap_lastmod_claims(write.connection, document, &plan)?;
                }
                revisit = Some(schedule_sitemap_revisit(work_item, plan, *outcome));
            }
            read.map(|(added, _)| added)
        }
        SourceDocument::Syndication(feed) => {
            let document = feed.document.as_ref();
            let read =
                work_items::read_syndication(write.connection, ctx, document, write.changed)?;
            if let (Some((_, outcome)), Some(plan)) = (&read, write.options.revisit) {
                hub_update = feed_hub_update(&plan, feed, outcome.previous_hub.as_deref());
                if let Some(document) = document
                    && !plan.let_finish
                {
                    brought_forward =
                        apply_syndication_update_claims(write.connection, document, &plan)?;
                }
                revisit = Some(schedule_syndication_revisit(
                    write.connection,
                    work_item,
                    plan,
                    feed,
                    outcome,
                    hub_update.as_ref(),
                )?);
            }
            read.map(|(added, _)| added)
        }
    };
    if let Some(row) = &revisit {
        revisit::upsert(write.connection, row)?;
    }
    Ok(Ended::SourceRead {
        added: added
            .map(|added| work_items::leasable_added(write.connection, &added))
            .transpose()?,
        revisit: revisit.map(Box::new),
        brought_forward,
        forgotten_work_items,
        lastmod_generated,
        hub_update,
    })
}

fn feed_hub_update(
    plan: &SourceRevisitPlan,
    feed: &FeedRead,
    previous: Option<&str>,
) -> Option<HubUpdate> {
    let registered = match plan.subscription.as_ref()? {
        FeedSubscription::Listening => None,
        FeedSubscription::Registered { hub, .. } => Some(hub.as_str()),
    };
    let base = goodfetch_frontier::Url::parse(&plan.url).ok()?;
    // A 304 revalidates the live address or, after resume, the saved one.
    // A new document replaces it even if no hub is announced.
    let fallback = feed
        .document
        .as_ref()
        .map_or(registered.or(previous), |doc| doc.hub.as_deref());
    match syndication::discover_hub(&feed.headers.link, fallback, &base) {
        Some(hub) => Some(HubUpdate::Announced(hub)),
        None if registered.is_some() => Some(HubUpdate::Withdrawn),
        None => None,
    }
}

/// Evaluates `<lastmod>` and `<news:publication_date>` claims on already-visited
/// URLs in a sitemap urlset, opening claims and bringing trusted revisits
/// forward in the same Run-state batch transaction (ADR 0139, spec #1836).
fn apply_sitemap_lastmod_claims(
    connection: &Connection,
    document: &sitemap::Document,
    plan: &SourceRevisitPlan,
) -> rusqlite::Result<(Vec<RevisitRow>, bool)> {
    let sitemap::Document::Entries { entries, .. } = document else {
        return Ok((Vec::new(), false));
    };
    let Some(lastmod_cfg) = plan.lastmod.as_deref() else {
        return Ok((Vec::new(), false));
    };
    let stamped = lastmod_trust::is_stamped_sitemap(entries);
    let base = goodfetch_frontier::Url::parse(&plan.url).ok();
    let mut brought_forward = Vec::new();
    for entry in entries {
        if entry.news_publication_date.is_none() && (stamped || entry.lastmod.is_none()) {
            continue;
        }
        let resolved = match &base {
            Some(base) => base.join(&entry.loc).ok(),
            None => goodfetch_frontier::Url::parse(&entry.loc).ok(),
        };
        let Some(url) = resolved else {
            continue;
        };
        let Some(mut row) = revisit::get_by_identity(connection, url.as_str())? else {
            continue;
        };
        let Some(last_fetched) = row.last_fetched_at else {
            continue;
        };
        let label = work_items::label_of(connection, &row.work_item)?.unwrap_or_default();
        let policy = lastmod_cfg
            .labels
            .revisit_policy(&label, &lastmod_cfg.run_policy);
        let hint = lastmod_cfg
            .labels
            .revisit_site_hints_lastmod(&label, lastmod_cfg.run_hint);
        let host = url.host_str().unwrap_or("");
        if host.is_empty() {
            continue;
        }
        let bring = if let Some(news_date) = entry.news_publication_date
            && lastmod_trust::is_claim_later(news_date, last_fetched, plan.now_ms)
        {
            lastmod_trust::open_claim(
                connection,
                &row.work_item,
                host,
                &row.domain_key,
                ClaimKind::News,
                plan.now_ms,
            )?;
            true
        } else if !stamped
            && let Some(lastmod_date) = entry.lastmod
            && hint != LastmodHint::Off
            && lastmod_trust::is_claim_later(lastmod_date, last_fetched, plan.now_ms)
        {
            lastmod_trust::open_claim(
                connection,
                &row.work_item,
                host,
                &row.domain_key,
                ClaimKind::Lastmod,
                plan.now_ms,
            )?;
            hint == LastmodHint::Always || lastmod_trust::is_host_trusted(connection, host)?
        } else {
            false
        };
        if bring
            && let Some(due) = lastmod_trust::brought_forward_due(
                plan.now_ms,
                last_fetched,
                row.floor_at_ms,
                policy,
            )
            && row.next_visit_at.is_some_and(|cur| due < cur)
        {
            row.next_visit_at = Some(due);
            revisit::upsert(connection, &row)?;
            brought_forward.push(row);
        }
    }
    Ok((brought_forward, stamped))
}

/// Evaluates feed entry update dates on already-visited URLs in a syndication
/// feed, bringing revisits forward without `<lastmod>` learning while tracking
/// false claims per host (ADR 0139, spec #1836).
fn apply_syndication_update_claims(
    connection: &Connection,
    document: &syndication::FeedDocument,
    plan: &SourceRevisitPlan,
) -> rusqlite::Result<Vec<RevisitRow>> {
    let Some(lastmod_cfg) = plan.lastmod.as_deref() else {
        return Ok(Vec::new());
    };
    let base = goodfetch_frontier::Url::parse(&plan.url).ok();
    let mut brought_forward = Vec::new();
    for entry in &document.entries {
        let Some(updated) = entry.updated_at else {
            continue;
        };
        let resolved = match &base {
            Some(base) => base.join(&entry.link).ok(),
            None => goodfetch_frontier::Url::parse(&entry.link).ok(),
        };
        let Some(url) = resolved else {
            continue;
        };
        let Some(mut row) = revisit::get_by_identity(connection, url.as_str())? else {
            continue;
        };
        let Some(last_fetched) = row.last_fetched_at else {
            continue;
        };
        if !lastmod_trust::is_claim_later(updated, last_fetched, plan.now_ms) {
            continue;
        }
        let host = url.host_str().unwrap_or("");
        if host.is_empty() {
            continue;
        }
        let label = work_items::label_of(connection, &row.work_item)?.unwrap_or_default();
        let policy = lastmod_cfg
            .labels
            .revisit_policy(&label, &lastmod_cfg.run_policy);
        lastmod_trust::open_claim(
            connection,
            &row.work_item,
            host,
            &row.domain_key,
            ClaimKind::News,
            plan.now_ms,
        )?;
        if let Some(due) =
            lastmod_trust::brought_forward_due(plan.now_ms, last_fetched, row.floor_at_ms, policy)
            && row.next_visit_at.is_some_and(|cur| due < cur)
        {
            row.next_visit_at = Some(due);
            revisit::upsert(connection, &row)?;
            brought_forward.push(row);
        }
    }
    Ok(brought_forward)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "elapsed duration and entry counts fit well within f64 precision"
)]
fn syndication_site_hints(
    plan: &SourceRevisitPlan,
    feed: &FeedRead,
    outcome: &syndication::ReadOutcome,
    has_validators: bool,
) -> revisit::SiteHints {
    let headers = &feed.headers;
    let mut hints = revisit::SiteHints::from_headers(
        headers.cache_control.as_deref(),
        headers.expires.as_deref(),
        headers.retry_after.as_deref(),
        headers.date.as_deref(),
        plan.site_hints,
        plan.now_ms,
    );
    if let Some(feed_floor_ms) = outcome
        .hints
        .floor_duration_ms(plan.use_ttl, plan.use_sy_update_period)
    {
        let feed_floor_at = plan.now_ms.saturating_add(feed_floor_ms);
        hints.floor_at_ms = Some(
            hints
                .floor_at_ms
                .map_or(feed_floor_at, |cur| cur.max(feed_floor_at)),
        );
    }
    hints.has_validators = has_validators;
    hints.entries_per_week = feed.document.as_ref().and_then(|doc| {
        if let Some(count) = doc.entries_in_last_week(plan.now_ms) {
            return Some(count as f64);
        }
        let added = outcome.added;
        let prev_fetched = plan.previous.as_ref().and_then(|r| r.last_fetched_at)?;
        let elapsed = plan.now_ms.saturating_sub(prev_fetched);
        (added > 0 && elapsed > 0)
            .then_some(added as f64 * (revisit::ONE_WEEK_MS as f64 / elapsed as f64))
    });
    hints
}

/// Computes the next standing-source [`RevisitRow`] for a syndication feed read
/// (or 304 Not Modified) in a Continuous crawl under `crawl.syndication.revisit`
/// (`entry_rate` by default) with HTTP caching headers, `<ttl>`, and
/// `sy:updatePeriod` as floors (ADR 0139).
fn schedule_syndication_revisit(
    connection: &Connection,
    work_item: &str,
    plan: SourceRevisitPlan,
    feed: &FeedRead,
    outcome: &syndication::ReadOutcome,
    hub_update: Option<&HubUpdate>,
) -> rusqlite::Result<RevisitRow> {
    let hub = match hub_update {
        Some(HubUpdate::Announced(hub)) => Some(hub),
        _ => None,
    };
    let mut previous = previous_revisit_state(plan.previous.as_ref());
    previous.interval_ms = outcome.policy_interval_ms;
    let changed = outcome.changed;
    let visit_result = visit_result_for(changed);
    let revalidated = plan.previous.as_ref().filter(|_| feed.document.is_none());
    let etag = feed
        .headers
        .etag
        .clone()
        .or_else(|| revalidated?.etag.clone());
    let last_modified = feed
        .headers
        .last_modified
        .clone()
        .or_else(|| revalidated?.last_modified.clone());
    let hints = syndication_site_hints(
        &plan,
        feed,
        outcome,
        etag.is_some() || last_modified.is_some(),
    );
    let scheduled = (!plan.let_finish)
        .then(|| {
            revisit::next_visit(
                &plan.syndication_policy,
                previous,
                visit_result,
                hints,
                plan.now_ms,
            )
        })
        .flatten();
    outcome.record_poll(connection, work_item, scheduled.map(|s| s.interval_ms), hub)?;
    let scheduled = scheduled.map(|mut s| {
        if let Some(FeedSubscription::Registered {
            hub: verified,
            poll_factor: Some(poll_factor),
        }) = &plan.subscription
            && hub == Some(verified)
        {
            s.interval_ms = s.interval_ms.saturating_mul(*poll_factor);
            s.next_visit_at = plan
                .now_ms
                .saturating_add(s.interval_ms)
                .max(s.next_visit_at);
        }
        s
    });
    Ok(source_revisit_row(
        work_item,
        plan,
        previous,
        scheduled,
        changed,
        SourceRowValidators {
            etag,
            last_modified,
            floor_at_ms: hints.floor_at_ms,
        },
    ))
}

/// Computes the next standing-source [`RevisitRow`] for a sitemap read in a
/// Continuous crawl (ADR 0139).
fn schedule_sitemap_revisit(
    work_item: &str,
    plan: SourceRevisitPlan,
    outcome: sitemap::ReadOutcome,
) -> RevisitRow {
    let policy = if outcome.is_news {
        &plan.news_policy
    } else {
        &plan.sitemap_policy
    };
    let previous = previous_revisit_state(plan.previous.as_ref());
    let scheduled = (!plan.let_finish)
        .then(|| {
            revisit::next_visit(
                policy,
                previous,
                visit_result_for(outcome.changed),
                revisit::SiteHints::default(),
                plan.now_ms,
            )
        })
        .flatten();
    source_revisit_row(
        work_item,
        plan,
        previous,
        scheduled,
        outcome.changed,
        SourceRowValidators::default(),
    )
}

const fn visit_result_for(changed: bool) -> revisit::VisitResult {
    if changed {
        revisit::VisitResult::Changed
    } else {
        revisit::VisitResult::Unchanged
    }
}

fn previous_revisit_state(previous: Option<&RevisitRow>) -> revisit::PreviousState {
    previous.map_or_else(revisit::PreviousState::default, |row| {
        revisit::PreviousState {
            interval_ms: row.interval_ms,
            visits: row.visits,
            changes: row.changes,
        }
    })
}

#[derive(Default)]
struct SourceRowValidators {
    etag: Option<String>,
    last_modified: Option<String>,
    floor_at_ms: Option<u64>,
}

fn source_revisit_row(
    work_item: &str,
    plan: SourceRevisitPlan,
    previous: revisit::PreviousState,
    scheduled: Option<revisit::Scheduled>,
    changed: bool,
    validators: SourceRowValidators,
) -> RevisitRow {
    RevisitRow {
        work_item: work_item.to_owned(),
        identity: plan.url,
        domain_key: plan.domain_key,
        next_visit_at: scheduled.map(|s| s.next_visit_at),
        interval_ms: scheduled.map(|s| s.interval_ms),
        last_fetched_at: Some(plan.now_ms),
        last_changed_at: if changed {
            Some(plan.now_ms)
        } else {
            plan.previous.as_ref().and_then(|r| r.last_changed_at)
        },
        signature: None,
        etag: validators.etag,
        last_modified: validators.last_modified,
        visits: previous.visits.saturating_add(1),
        changes: previous.changes.saturating_add(u64::from(changed)),
        consecutive_gone: 0,
        last_tier: Some("source".to_owned()),
        at_min_floor: scheduled.is_some_and(|s| s.clamped_at_min),
        floor_at_ms: validators.floor_at_ms,
    }
}

#[cfg(test)]
mod tests;
