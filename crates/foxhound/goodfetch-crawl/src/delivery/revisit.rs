//! Per-attempt Continuous-crawl revisit planning, conditional-revisit setup,
//! sitemap/syndication source-read options, and post-attempt revisit row
//! scheduling (ADR 0139).

use goodfetch_fetch_tier::{ConditionalRevisit, SourceKind};
use goodfetch_frontier::revisit::{self, RevisitRow, SiteHintSwitches, SiteHints, VisitResult};
use goodfetch_protocol::foxhound::continuous::{RevisitChangeCheck, RevisitOnUnchanged};
use goodfetch_protocol::foxhound::report::REVISIT_BROWSER_SIGNATURE;

use super::attempt::{self, Answer, Attempt, Tiering};
use super::failure::Why;
use super::fetching::{Fetching, Read};
use super::warn_switched_off;
use super::websub;
use crate::attempt_outcome;
use crate::crawl_run::CrawlRun;
use crate::run_state::RunState;
use crate::work_items::{self, Leased};

/// Builds the Continuous crawl [`attempt::RevisitPlan`] and optional
/// [`ConditionalRevisit`] validators for a leased work item, emitting
/// [`REVISIT_BROWSER_SIGNATURE`] once when a browser-tier URL falls back to
/// `signature` (ADR 0139).
pub(super) async fn plan_revisit_for_lease(
    run: &std::sync::Arc<CrawlRun>,
    fetching: &Fetching<'_>,
    state: &RunState,
    leased: &Leased,
    tiering: Tiering,
) -> (Tiering, Option<ConditionalRevisit>) {
    if let Some(source) = leased.source {
        // A feed's validators belong to the source, independently of
        // change_check and on_unchanged on the Labels it feeds (ADR 0139).
        let conditional = match source {
            SourceKind::Sitemap => None,
            SourceKind::Syndication => leased.revisit_row.as_ref().and_then(validators),
        };
        return (tiering, conditional);
    }
    if !fetching.continuous {
        return (tiering, None);
    }
    let label = leased.crawl_request.label.as_str();
    let configured_check = fetching
        .labels
        .revisit_change_check(label, fetching.run_change_check);
    let on_unchanged = fetching
        .labels
        .revisit_on_unchanged(label, fetching.run_on_unchanged);
    let gone_after = fetching
        .labels
        .revisit_gone_after(label, fetching.run_gone_after);
    let prev_row = leased
        .revisit_row
        .as_ref()
        .or_else(|| state.revisit_row(&leased.crawl_request.id));
    let was_browser = prev_row
        .and_then(|row| row.last_tier.as_deref())
        .is_some_and(|tier| tier == "browser" || tier == "light_browser");
    let effective_check = if was_browser {
        RevisitChangeCheck::Signature
    } else {
        configured_check
    };
    if leased.is_revisit_attempt()
        && was_browser
        && configured_check != RevisitChangeCheck::Signature
        && fetching.browser_signature_warned.set(()).is_ok()
    {
        warn_switched_off(
            run,
            REVISIT_BROWSER_SIGNATURE,
            "A URL last served by a browser tier uses `signature` on revisit, whatever `revisit.change_check` says (ADR 0139).",
        )
        .await;
    }
    let conditional = if leased.is_revisit_attempt()
        && effective_check.uses_conditional()
        && on_unchanged == RevisitOnUnchanged::Skip
    {
        prev_row.and_then(validators)
    } else {
        None
    };
    (
        tiering.revisiting(attempt::RevisitPlan {
            continuous: true,
            change_check: effective_check,
            on_unchanged,
            gone_after,
            previous_consecutive_gone: prev_row.map_or(0, |row| row.consecutive_gone),
            previous_signature: prev_row.and_then(|row| row.signature.clone()),
        }),
        conditional,
    )
}

fn validators(row: &RevisitRow) -> Option<ConditionalRevisit> {
    (row.etag.is_some() || row.last_modified.is_some()).then(|| ConditionalRevisit {
        etag: row.etag.clone(),
        last_modified: row.last_modified.clone(),
    })
}

/// Builds [`attempt_outcome::SourceReadOptions`] for a sitemap or syndication
/// attempt (ADR 0139).
pub(super) fn source_read_options(
    run: &CrawlRun,
    read: Read,
    state: &RunState,
    fetching: &Fetching<'_>,
    websub: Option<&websub::WebSubManager>,
    attempt: &Attempt,
    now_ms: u64,
) -> Option<attempt_outcome::SourceReadOptions> {
    if !matches!(attempt.answer, Answer::SourceRead(_)) {
        return None;
    }
    let previous = if read.continuous {
        state
            .revisit_row(&attempt.leased.crawl_request.id)
            .or(attempt.leased.revisit_row.as_ref())
            .cloned()
    } else {
        None
    };
    let cfg = &fetching.sitemap;
    let max_entry_age = read
        .continuous
        .then_some(cfg.max_entry_age)
        .flatten()
        .map(|age| (now_ms, age));
    let sitemap = goodfetch_frontier::sitemap::ReadOptions {
        read_lastmod: cfg.read_lastmod,
        max_entry_age,
        previous_fetched_at: previous.as_ref().and_then(|row| row.last_fetched_at),
    };
    let hints = work_items::SitemapHintPolicy {
        labels: std::sync::Arc::clone(&fetching.labels),
        run_changefreq: cfg.changefreq,
        run_priority: cfg.priority,
    };
    let revisit = read.continuous.then(|| attempt_outcome::SourceRevisitPlan {
        sitemap_policy: cfg.revisit,
        news_policy: cfg.news_revisit,
        syndication_policy: cfg.syndication_revisit,
        site_hints: read.run_site_hints,
        use_ttl: cfg.feed_hints.ttl,
        use_sy_update_period: cfg.feed_hints.sy_update_period,
        now_ms,
        url: attempt.leased.crawl_request.url.clone(),
        domain_key: attempt.leased.waiting.key.clone(),
        previous,
        let_finish: run.is_let_finish(),
        lastmod: Some(std::sync::Arc::new(attempt_outcome::LastmodClaimConfig {
            labels: std::sync::Arc::clone(&hints.labels),
            run_policy: read.run_revisit_policy,
            run_hint: cfg.lastmod_hint,
        })),
        websub_poll_factor: websub
            .and_then(|ws| ws.poll_factor_for(&attempt.leased.crawl_request.url, now_ms)),
    });
    Some(attempt_outcome::SourceReadOptions {
        sitemap,
        hints,
        revisit,
    })
}

/// Computes site-hint floor timestamps from response headers in `meta` under
/// the Label's (or Run's) `revisit.site_hints.*` switches (ADR 0139).
fn site_hints_for(
    read: Read,
    fetching: &Fetching<'_>,
    label: &str,
    meta: Option<&attempt::RevisitMeta>,
    initial_interval_ms: Option<u64>,
    now_ms: u64,
) -> SiteHints {
    let mut hints = match meta {
        Some(meta) => {
            let (cache_control, expires, retry_after) = fetching.labels.revisit_site_hints(
                label,
                (
                    read.run_site_hints.cache_control,
                    read.run_site_hints.expires,
                    read.run_site_hints.retry_after,
                ),
            );
            SiteHints::from_headers(
                meta.cache_control.as_deref(),
                meta.expires.as_deref(),
                meta.retry_after.as_deref(),
                meta.date.as_deref(),
                SiteHintSwitches {
                    cache_control,
                    expires,
                    retry_after,
                },
                now_ms,
            )
        }
        None => SiteHints::default(),
    };
    hints.initial_interval_ms = initial_interval_ms;
    hints
}

/// Preserves prior revisit metadata while updating schedule and gone streak
/// for a revisit that ended `gone` or `failed` (ADR 0139).
fn preserved_revisit_row(
    attempt: &Attempt,
    prev_row: Option<&RevisitRow>,
    previous: goodfetch_frontier::revisit::PreviousState,
    next_visit_at: Option<u64>,
    last_fetched_at: Option<u64>,
    consecutive_gone: u32,
    at_min_floor: bool,
) -> RevisitRow {
    let request = &attempt.leased.crawl_request;
    let meta = attempt.revisit_meta.as_ref();
    RevisitRow {
        work_item: request.id.clone(),
        identity: request.url.clone(),
        domain_key: attempt.leased.waiting.key.clone(),
        next_visit_at,
        interval_ms: prev_row
            .and_then(|r| r.interval_ms)
            .or(previous.interval_ms),
        last_fetched_at,
        last_changed_at: prev_row.and_then(|r| r.last_changed_at),
        signature: prev_row.and_then(|r| r.signature.clone()),
        etag: prev_row.and_then(|r| r.etag.clone()),
        last_modified: prev_row.and_then(|r| r.last_modified.clone()),
        visits: previous.visits,
        changes: previous.changes,
        consecutive_gone,
        last_tier: meta
            .and_then(|m| m.tier.as_ref().map(|t| t.as_str().to_owned()))
            .or_else(|| prev_row.and_then(|r| r.last_tier.clone())),
        at_min_floor,
        floor_at_ms: prev_row.and_then(|r| r.floor_at_ms),
    }
}

/// Builds the `<lastmod>` / `news:publication_date` claim judgement for a
/// completed Continuous page visit (ADR 0139, spec #1836).
pub(super) fn planned_claim_judgement(
    read: Read,
    fetching: &Fetching<'_>,
    attempt: &Attempt,
    revisit_row: Option<&RevisitRow>,
) -> Option<attempt_outcome::ClaimJudgement> {
    if !read.continuous {
        return None;
    }
    let row = revisit_row?;
    let changed = match &attempt.answer {
        Answer::Handled(handled) if handled.skipped.is_none() => {
            !attempt.revisit_meta.as_ref().is_some_and(|m| m.unchanged)
        }
        Answer::Unchanged => false,
        _ => return None,
    };
    let host = goodfetch_frontier::Url::parse(&attempt.leased.crawl_request.url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_default();
    if host.is_empty() {
        return None;
    }
    Some(attempt_outcome::ClaimJudgement {
        host,
        domain_key: row.domain_key.clone(),
        changed,
        is_revisit: row.visits > 1,
        thresholds: fetching.sitemap.lastmod_trust,
    })
}

/// Computes the updated [`RevisitRow`] for a revisit ending `gone` or `failed`
/// (ADR 0139), or `None` for other endings.
fn planned_unsuccessful_revisit(
    run: &CrawlRun,
    read: Read,
    fetching: &Fetching<'_>,
    attempt: &Attempt,
    prev_row: Option<&RevisitRow>,
    previous: goodfetch_frontier::revisit::PreviousState,
    now_ms: u64,
) -> Option<RevisitRow> {
    let request = &attempt.leased.crawl_request;
    let is_revisit = attempt.leased.is_revisit_attempt() || prev_row.is_some();
    let meta = attempt.revisit_meta.as_ref();
    match &attempt.answer {
        Answer::Gone => {
            let consecutive_gone = meta.map_or_else(
                || prev_row.map_or(1, |r| r.consecutive_gone.saturating_add(1)),
                |m| m.consecutive_gone,
            );
            Some(preserved_revisit_row(
                attempt,
                prev_row,
                previous,
                None,
                Some(now_ms),
                consecutive_gone,
                false,
            ))
        }
        Answer::Failed(failed) if is_revisit => {
            let is_blocked = matches!(failed.why(), Why::Blocked(_));
            let is_gone_status = meta.is_some_and(|m| m.gone_status);
            let reschedule = !is_blocked
                && !run.is_let_finish()
                && (failed.retryable || is_gone_status || attempt.leased.is_source());
            let on_error_ms = fetching
                .labels
                .revisit_on_error(&request.label, read.run_revisit_on_error);
            let hints = site_hints_for(
                read,
                fetching,
                &request.label,
                meta,
                attempt.leased.initial_interval_ms,
                now_ms,
            );
            let next_visit_at = reschedule.then(|| {
                let policy_due = now_ms.saturating_add(on_error_ms.max(1));
                hints
                    .floor_at_ms
                    .map_or(policy_due, |floor| policy_due.max(floor))
            });
            let consecutive_gone = if is_gone_status {
                meta.map_or(0, |m| m.consecutive_gone)
            } else {
                prev_row.map_or(0, |r| r.consecutive_gone)
            };
            Some(preserved_revisit_row(
                attempt,
                prev_row,
                previous,
                next_visit_at,
                prev_row.and_then(|r| r.last_fetched_at),
                consecutive_gone,
                prev_row.is_some_and(|r| r.at_min_floor),
            ))
        }
        Answer::Handled(handled) if handled.skipped.is_some() && is_revisit => {
            Some(clear_revisit_schedule(attempt, prev_row, previous))
        }
        Answer::Refused(_)
        | Answer::HookSkipped(_)
        | Answer::RobotsTxtUnreachable(_)
        | Answer::HopsRobotsTxtUnreachable(_)
            if is_revisit =>
        {
            Some(clear_revisit_schedule(attempt, prev_row, previous))
        }
        Answer::ClientGone | Answer::LeaseEnded if is_revisit => {
            let on_error_ms = fetching
                .labels
                .revisit_on_error(&request.label, read.run_revisit_on_error);
            let next_visit_at =
                (!run.is_let_finish()).then(|| now_ms.saturating_add(on_error_ms.max(1)));
            Some(preserved_revisit_row(
                attempt,
                prev_row,
                previous,
                next_visit_at,
                prev_row.and_then(|r| r.last_fetched_at),
                prev_row.map_or(0, |r| r.consecutive_gone),
                prev_row.is_some_and(|r| r.at_min_floor),
            ))
        }
        _ => None,
    }
}

fn clear_revisit_schedule(
    attempt: &Attempt,
    prev_row: Option<&RevisitRow>,
    previous: goodfetch_frontier::revisit::PreviousState,
) -> RevisitRow {
    preserved_revisit_row(
        attempt,
        prev_row,
        previous,
        None,
        prev_row.and_then(|r| r.last_fetched_at),
        prev_row.map_or(0, |r| r.consecutive_gone),
        prev_row.is_some_and(|r| r.at_min_floor),
    )
}

/// Computes the updated [`RevisitRow`] for a Continuous crawl attempt that is
/// committing a handled page, ending `unchanged`, `gone`, `blocked`, or
/// `skipped`, or failing a revisit (`revisit.on_error`), or `None` on batch
/// crawls, successful source reads, or unsuccessful first visits (ADR 0139).
pub(super) fn planned_revisit(
    run: &CrawlRun,
    read: Read,
    state: &RunState,
    fetching: &Fetching<'_>,
    attempt: &Attempt,
    now_ms: u64,
) -> Option<RevisitRow> {
    if !read.continuous || matches!(&attempt.answer, Answer::SourceRead(_)) {
        return None;
    }
    let request = &attempt.leased.crawl_request;
    let prev_row = state
        .revisit_row(&request.id)
        .or(attempt.leased.revisit_row.as_ref());
    let previous = state
        .revisit_previous(&request.id)
        .unwrap_or(attempt.leased.revisit_previous);
    if let Some(row) =
        planned_unsuccessful_revisit(run, read, fetching, attempt, prev_row, previous, now_ms)
    {
        return Some(row);
    }
    let meta = attempt.revisit_meta.as_ref();
    let is_unchanged = match &attempt.answer {
        Answer::Unchanged => true,
        Answer::Handled(handled) if handled.skipped.is_none() => meta.is_some_and(|m| m.unchanged),
        _ => return None,
    };
    let policy = fetching
        .labels
        .revisit_policy(&request.label, &read.run_revisit_policy);
    let visit_result = if is_unchanged {
        VisitResult::Unchanged
    } else {
        VisitResult::Changed
    };
    let hints = site_hints_for(
        read,
        fetching,
        &request.label,
        meta,
        attempt.leased.initial_interval_ms,
        now_ms,
    );
    let scheduled = if run.is_let_finish() {
        None
    } else {
        revisit::next_visit(policy, previous, visit_result, hints, now_ms)
    };
    let meta = attempt.revisit_meta.as_ref();
    let (etag, last_modified, signature, last_tier) =
        if matches!(&attempt.answer, Answer::Unchanged) {
            // RFC 9110 §15.4.5: a 304 updates validators if present, otherwise keeps stored ones.
            (
                meta.and_then(|m| m.etag.clone())
                    .or_else(|| prev_row.and_then(|r| r.etag.clone())),
                meta.and_then(|m| m.last_modified.clone())
                    .or_else(|| prev_row.and_then(|r| r.last_modified.clone())),
                meta.and_then(|m| m.signature.clone())
                    .or_else(|| prev_row.and_then(|r| r.signature.clone())),
                meta.and_then(|m| m.tier.as_ref().map(|t| t.as_str().to_owned()))
                    .or_else(|| prev_row.and_then(|r| r.last_tier.clone())),
            )
        } else {
            (
                meta.and_then(|m| m.etag.clone()),
                meta.and_then(|m| m.last_modified.clone()),
                meta.and_then(|m| m.signature.clone()),
                meta.and_then(|m| m.tier.as_ref().map(|t| t.as_str().to_owned()))
                    .or_else(|| prev_row.and_then(|r| r.last_tier.clone())),
            )
        };
    Some(RevisitRow {
        work_item: request.id.clone(),
        identity: request.url.clone(),
        domain_key: attempt.leased.waiting.key.clone(),
        next_visit_at: scheduled.map(|s| s.next_visit_at),
        interval_ms: scheduled.map(|s| s.interval_ms),
        last_fetched_at: Some(now_ms),
        last_changed_at: if is_unchanged {
            prev_row.and_then(|r| r.last_changed_at)
        } else {
            Some(now_ms)
        },
        signature,
        etag,
        last_modified,
        visits: previous.visits.saturating_add(1),
        changes: if is_unchanged {
            previous.changes
        } else {
            previous.changes.saturating_add(1)
        },
        consecutive_gone: 0,
        last_tier,
        at_min_floor: scheduled.is_some_and(|s| s.clamped_at_min),
        floor_at_ms: hints.floor_at_ms,
    })
}
