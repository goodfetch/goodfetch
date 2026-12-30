//! Sample comparison orchestration (`sample`, `browser_sample`, `replays`,
//! `aside`, `light_sampled`) and weighing helpers for `fetch.tier: auto`
//! (ADRs 0020, 0047, 0048, 0052).

use std::borrow::Cow;
use std::collections::BTreeSet;

use goodfetch_engine::response_limits::Limits;
use goodfetch_fetch_tier::{
    Capture, Chosen, HttpTier, RemovedFields, infer_plan, light_browser_unsent, tier_serves,
};
use goodfetch_protocol::foxhound::block::BlockCause;
use goodfetch_protocol::foxhound::crawl::{CrawlRequestHandled, RESPONSE_NOT_OK};
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_session_pool::SendsFrom;

use super::super::tier_driver::{
    AttemptCtx, BROWSER, BrowserRunArgs, FETCHED, HttpFetch, LIGHT_SAMPLED, REPLAYED, RunSession,
    SAMPLED, StickyFlags, TierOutcome, TierStep, browser_run, on_http, sent_from,
};
use super::super::{Answer, Tiering};
use crate::lease::SoFar;
use crate::run_state::Asking;
use crate::tier_choice::weighing::{self, StagedRun};
use crate::tier_choice::{Between, Replay, Weighed};

struct ReplayArgs<'a> {
    ctx: &'a AttemptCtx<'a>,
    session: RunSession<'a>,
    tiering: &'a Tiering,
    sender: RunSession<'a>,
    sent_on: &'a HttpTier,
    http: &'a HttpTier,
    browser_fetch: bool,
    capture: &'a Capture,
    browser: &'a StagedRun<'a>,
}

#[derive(Clone, Copy)]
struct BrowserSample<'a> {
    run: &'a TierOutcome,
    staged: Option<&'a crate::staging::SetAside>,
}

/// Converts an `IpBlock` or `response_not_ok` failure from a sample's
/// initial HTTP run into an unhandled `TierOutcome` with `has_document = true`
/// so the sample falls through to `browser_sample` without running the
/// handler on the rejected response.
fn sample_http_failure_fallback(
    mut outcome: TierOutcome,
    exempt: bool,
) -> Result<TierOutcome, Box<TierOutcome>> {
    if matches!(
        &outcome.answer,
        Answer::Failed(f)
            if f.block_cause() == Some(&BlockCause::IpBlock)
                || f.code == RESPONSE_NOT_OK.name
                || (exempt && f.block_cause().is_some_and(BlockCause::retires_session))
    ) {
        outcome.escalated = None;
        outcome.has_document = true;
        outcome.encoding = None;
        outcome.url = None;
        outcome.removed_fields = RemovedFields::EMPTY;
        outcome.lesson = None;
        Ok(outcome)
    } else {
        Err(Box::new(outcome))
    }
}

/// A sample of the crawl's sample comparison: runs `http` (and optionally
/// `light_browser`), then `browser` (with Filter-list blocking comparison
/// when triggered), then optional `discovered_api` / `browser_fetch` replays
/// aside. The committing browser run wins settled state while sticky flags
/// (`handler_ran`, `moved`, `refused`) OR across every run in the plan.
pub(super) async fn sample(
    ctx: &AttemptCtx<'_>,
    session: RunSession<'_>,
    tiering: &Tiering,
    http: &HttpTier,
    browser_fetch: bool,
    permit: &mut Option<Asking>,
) -> (TierOutcome, Option<(Weighed, bool)>) {
    let (sender, sent_on) = match sent_from(session, tiering, http) {
        Ok(sender) => sender,
        Err(answer) => return (TierOutcome::from_answer(answer), None),
    };
    let mut run = match Box::pin(on_http(
        ctx,
        sender,
        tiering,
        sent_on,
        HttpFetch::plain(&SAMPLED),
        Chosen::Sample(None),
        permit,
    ))
    .await
    {
        TierStep::Completed(ran) => ran,
        TierStep::Ended(ended) => match sample_http_failure_fallback(ended, session.exempt) {
            Ok(ran) => ran,
            Err(ended) => return (*ended, None),
        },
    };
    if run.answer.unanswered() || !run.has_document {
        return (run, None);
    }
    session.moves(&mut run, &SAMPLED, Chosen::Sample(None));
    let mut sticky = run.sticky;
    ctx.lease.renew(ctx.lease.length());
    let cheaper = ctx.lease.restage();
    let light = match Box::pin(light_sampled(
        ctx,
        session,
        tiering,
        http,
        permit,
        &mut sticky,
    ))
    .await
    {
        Ok(light) => light,
        Err(ended) => return (ended.with_sticky(sticky), None),
    };
    let (mut browser, chosen_staged, capture, blocking_off) =
        match Box::pin(browser_sample(ctx, session, tiering, run.escalated, permit)).await {
            Ok(chosen) => chosen,
            Err(ended) => return (ended.with_sticky(sticky), None),
        };
    browser = browser.with_sticky(sticky);
    let mut extra_sticky = StickyFlags::default();
    let weighed = weigh_sample(
        WeighArgs {
            ctx,
            session,
            tiering,
            sender,
            sent_on,
            http,
            browser_fetch,
            run: &run,
            cheaper: &cheaper,
            light: light.as_ref(),
            browser: &browser,
            chosen_staged: chosen_staged.as_ref(),
            capture: &capture,
        },
        permit,
        &mut extra_sticky,
    )
    .await;
    browser = browser.with_sticky(extra_sticky);
    if let Some(staged) = chosen_staged {
        ctx.lease.put_back(staged);
    }
    (browser, weighed.map(|weighed| (weighed, blocking_off)))
}

struct WeighArgs<'a> {
    ctx: &'a AttemptCtx<'a>,
    session: RunSession<'a>,
    tiering: &'a Tiering,
    sender: RunSession<'a>,
    sent_on: &'a HttpTier,
    http: &'a HttpTier,
    browser_fetch: bool,
    run: &'a TierOutcome,
    cheaper: &'a SoFar,
    light: Option<&'a (TierOutcome, SoFar)>,
    browser: &'a TierOutcome,
    chosen_staged: Option<&'a crate::staging::SetAside>,
    capture: &'a Capture,
}

async fn weigh_sample(
    args: WeighArgs<'_>,
    permit: &mut Option<Asking>,
    extra_sticky: &mut StickyFlags,
) -> Option<Weighed> {
    let WeighArgs {
        ctx,
        session,
        tiering,
        sender,
        sent_on,
        http,
        browser_fetch,
        run,
        cheaper,
        light,
        browser,
        chosen_staged,
        capture,
    } = args;
    let browser_enqueues = chosen_staged
        .map(crate::staging::SetAside::enqueues)
        .unwrap_or_default();
    let browser_pushed = chosen_staged.map_or(&[][..], crate::staging::SetAside::records);
    match &browser.answer {
        Answer::Failed(failure) if failure.block_cause() == Some(&BlockCause::ConsentRequired) => {
            Some(Weighed::Walled)
        }
        Answer::Handled(CrawlRequestHandled { skipped: None, .. }) => {
            let not_compared = ctx.not_compared();
            let browser_run = StagedRun {
                pushed: browser_pushed,
                enqueues: &browser_enqueues,
                ended_at: browser.url.as_deref(),
                encoding: browser.encoding.as_deref(),
            };
            if matches_browser(run, cheaper, &browser_run, not_compared) {
                Some(Weighed::Matched)
            } else {
                let light = light.is_some_and(|(light, staged)| {
                    matches_browser(light, staged, &browser_run, not_compared)
                });
                let replayed = match run.escalated {
                    Some(call)
                        if tier_serves(call, &FetchTier::DiscoveredApi)
                            && !tier_serves(call, &FetchTier::Http) =>
                    {
                        Box::pin(replays(
                            ReplayArgs {
                                ctx,
                                session,
                                tiering,
                                sender,
                                sent_on,
                                http,
                                browser_fetch,
                                capture,
                                browser: &browser_run,
                            },
                            permit,
                            extra_sticky,
                        ))
                        .await
                    }
                    _ => None,
                };
                let fetch = if browser_fetch {
                    Box::pin(aside(
                        AsideArgs {
                            ctx,
                            session,
                            tiering,
                            http,
                            fetch: HttpFetch::plain(&FETCHED),
                            browser: &browser_run,
                        },
                        permit,
                        extra_sticky,
                    ))
                    .await
                } else {
                    false
                };
                Some(Weighed::Differed(Between {
                    api: replayed,
                    fetch,
                    light,
                }))
            }
        }
        _ => None,
    }
}

/// The sample's browser run(s), comparing Filter-list blocking on against
/// blocking off whenever the lists touched the blocking-on run (ADRs 0047
/// and 0052; issue 1637). Returns the committing browser [`TierOutcome`]
/// (requiring no manual document restore when keeping blocking-on).
async fn browser_sample(
    ctx: &AttemptCtx<'_>,
    session: RunSession<'_>,
    tiering: &Tiering,
    escalated: Option<&'static str>,
    permit: &mut Option<Asking>,
) -> Result<(TierOutcome, Option<crate::staging::SetAside>, Capture, bool), Box<TierOutcome>> {
    let limits = Limits::of_run(ctx.run.identity().settings());
    if tiering.blocking_off {
        let capture = Capture::under(limits);
        let browser = browser_run(
            ctx,
            session,
            BrowserRunArgs {
                tiers: &tiering.tiers,
                choice: &BROWSER,
                how: Chosen::Sample(escalated),
                capture: Some(&capture),
                filter_lists_off: true,
            },
            permit,
        )
        .await;
        let staged = ctx.lease.set_aside();
        if browser.answer.unanswered() {
            return Err(Box::new(browser));
        }
        return Ok((browser, staged, capture, true));
    }
    let capture_on = Capture::under(limits);
    let browser_on = browser_run(
        ctx,
        session,
        BrowserRunArgs {
            tiers: &tiering.tiers,
            choice: &BROWSER,
            how: Chosen::Sample(escalated),
            capture: Some(&capture_on),
            filter_lists_off: false,
        },
        permit,
    )
    .await;
    let on_staged = ctx.lease.set_aside();
    if browser_on.answer.unanswered() {
        return Err(Box::new(browser_on));
    }
    let facts = browser_on.sample_facts;
    let wall_allowed = ctx.wall_allowed();
    let all_wall_scripts =
        wall_allowed && facts.lists_blocked > 0 && facts.lists_blocked == facts.lists_blocked_wall;
    if facts.lists_blocked == 0 || all_wall_scripts {
        return Ok((browser_on, on_staged, capture_on, false));
    }
    ctx.lease.renew(ctx.lease.length());
    let capture_off = Capture::under(limits);
    let browser_off = browser_run(
        ctx,
        session,
        BrowserRunArgs {
            tiers: &tiering.tiers,
            choice: &BROWSER,
            how: Chosen::Sample(escalated),
            capture: Some(&capture_off),
            filter_lists_off: true,
        },
        permit,
    )
    .await;
    let off_staged = ctx.lease.set_aside();
    if browser_off.answer.unanswered() {
        return Err(Box::new(browser_off.merge_prior(&browser_on)));
    }
    let differs = blocking_differs(
        BrowserSample {
            run: &browser_on,
            staged: on_staged.as_ref(),
        },
        BrowserSample {
            run: &browser_off,
            staged: off_staged.as_ref(),
        },
        ctx.not_compared(),
        wall_allowed,
    );
    if differs {
        Ok((
            browser_off.merge_prior(&browser_on),
            off_staged,
            capture_off,
            true,
        ))
    } else {
        Ok((
            browser_on.merge_prior(&browser_off),
            on_staged,
            capture_on,
            false,
        ))
    }
}

async fn replays(
    args: ReplayArgs<'_>,
    permit: &mut Option<Asking>,
    sticky: &mut StickyFlags,
) -> Option<Replay> {
    let ReplayArgs {
        ctx,
        session,
        tiering,
        sender,
        sent_on,
        http,
        browser_fetch,
        capture,
        browser,
    } = args;
    let document = ctx
        .leased
        .parsed_url(ctx.run.identity().metrics().counted_work())?;
    let calls = capture.calls();
    let plan = infer_plan(document.as_url(), &calls);
    tracing::debug!(run_id = %ctx.run.identity().id(), work_item = %ctx.leased.crawl_request.id, calls = calls.len(), ?plan, "a sample's browser calls were read as a plan");
    let plan = plan?;
    let from = if Box::pin(aside(
        AsideArgs {
            ctx,
            session: sender,
            tiering,
            http: sent_on,
            fetch: HttpFetch::replayed(&REPLAYED, Some(&plan)),
            browser,
        },
        permit,
        sticky,
    ))
    .await
    {
        sender.sends_from
    } else if browser_fetch
        && sender.sends_from == SendsFrom::Transport
        && Box::pin(aside(
            AsideArgs {
                ctx,
                session,
                tiering,
                http,
                fetch: HttpFetch::replayed(&REPLAYED, Some(&plan)),
                browser,
            },
            permit,
            sticky,
        ))
        .await
    {
        session.sends_from
    } else {
        return None;
    };
    Some(Replay { plan, from })
}

struct AsideArgs<'a> {
    ctx: &'a AttemptCtx<'a>,
    session: RunSession<'a>,
    tiering: &'a Tiering,
    http: &'a HttpTier,
    fetch: HttpFetch<'a>,
    browser: &'a StagedRun<'a>,
}

async fn aside(args: AsideArgs<'_>, permit: &mut Option<Asking>, sticky: &mut StickyFlags) -> bool {
    let AsideArgs {
        ctx,
        session,
        tiering,
        http,
        fetch,
        browser,
    } = args;
    let Some(browsers) = ctx.lease.set_aside() else {
        return false;
    };
    ctx.lease.renew(ctx.lease.length());
    let ran = Box::pin(on_http(
        ctx,
        session,
        tiering,
        http,
        fetch,
        Chosen::Sample(None),
        permit,
    ))
    .await;
    let staged = ctx.lease.restage();
    ctx.lease.put_back(browsers);
    match ran {
        TierStep::Completed(run) => {
            sticky.absorb(run.sticky);
            matches_browser(&run, &staged, browser, ctx.not_compared())
        }
        TierStep::Ended(ended) => {
            sticky.absorb(ended.sticky);
            false
        }
    }
}

async fn light_sampled(
    ctx: &AttemptCtx<'_>,
    session: RunSession<'_>,
    tiering: &Tiering,
    http: &HttpTier,
    permit: &mut Option<Asking>,
    sticky: &mut StickyFlags,
) -> Result<Option<(TierOutcome, SoFar)>, Box<TierOutcome>> {
    if !tiering.light
        || session.holds_login
        || light_browser_unsent(&ctx.leased.crawl_request).is_some()
    {
        return Ok(None);
    }
    match Box::pin(on_http(
        ctx,
        session,
        tiering,
        http,
        HttpFetch::plain(&LIGHT_SAMPLED),
        Chosen::Sample(None),
        permit,
    ))
    .await
    {
        TierStep::Completed(light) if light.answer.unanswered() => Err(Box::new(light)),
        TierStep::Completed(light) => {
            sticky.absorb(light.sticky);
            ctx.lease.renew(ctx.lease.length());
            Ok(Some((light, ctx.lease.restage())))
        }
        TierStep::Ended(ended) if ended.answer.unanswered() => Err(Box::new(ended)),
        TierStep::Ended(ended) => {
            sticky.absorb(ended.sticky);
            ctx.lease.renew(ctx.lease.length());
            drop(ctx.lease.restage());
            Ok(None)
        }
    }
}

/// The fields excluded from weighing: `not_compared` plus any fields ADR
/// 0047's extraction-side removal took elements out of (issue 1637).
fn removed_set(
    not_compared: &BTreeSet<String>,
    removed_fields: RemovedFields,
) -> Cow<'_, BTreeSet<String>> {
    if removed_fields.is_empty() {
        return Cow::Borrowed(not_compared);
    }
    let mut combined = not_compared.clone();
    for name in removed_fields.names() {
        combined.insert(name.to_owned());
    }
    Cow::Owned(combined)
}

/// Whether `answer` failed with `blocked` for `consent_required` (ADR 0048).
pub(super) fn is_consent_wall(answer: &Answer) -> bool {
    matches!(
        answer,
        Answer::Failed(failure) if failure.block_cause() == Some(&BlockCause::ConsentRequired)
    )
}

/// Whether `answer` failed with a non-consent Block cause during the
/// forced-tier consent wall probe (ADRs 0048 and 0138).
pub(super) fn is_non_consent_block(answer: &Answer) -> bool {
    matches!(
        answer,
        Answer::Failed(failure)
            if matches!(failure.block_cause(), Some(cause) if *cause != BlockCause::ConsentRequired)
    )
}

/// Whether `answer` failed because no browser could be started for the forced
/// wall probe (ADR 0048; issue 1638).
pub(super) fn browser_could_not_start(answer: &Answer) -> bool {
    matches!(
        answer,
        Answer::Failed(failure)
            if matches!(
                failure.code.as_str(),
                "browser_not_installed"
                    | "artifact_unavailable_offline"
                    | "artifact_download_failed"
                    | "browser_launch_failed"
                    | "capability_unavailable"
            )
    )
}

fn is_wall_block(answer: &Answer) -> bool {
    matches!(
        answer,
        Answer::Failed(failure)
            if matches!(
                failure.block_cause(),
                Some(BlockCause::ConsentRequired | BlockCause::PaymentRequired)
            )
    )
}

fn blocking_differs(
    on: BrowserSample<'_>,
    off: BrowserSample<'_>,
    not_compared: &BTreeSet<String>,
    wall_allowed: bool,
) -> bool {
    let BrowserSample {
        run: on,
        staged: on_staged,
    } = on;
    let BrowserSample {
        run: off,
        staged: off_staged,
    } = off;
    if wall_allowed && matches!(on.answer, Answer::Handled(_)) && is_wall_block(&off.answer) {
        return false;
    }
    match (&on.answer, &off.answer) {
        (
            Answer::Handled(CrawlRequestHandled { skipped: None, .. }),
            Answer::Handled(CrawlRequestHandled { skipped: None, .. }),
        ) => {
            let on_enqueues = on_staged
                .map(crate::staging::SetAside::enqueues)
                .unwrap_or_default();
            let off_enqueues = off_staged
                .map(crate::staging::SetAside::enqueues)
                .unwrap_or_default();
            let removed = removed_set(not_compared, on.sample_facts.removed_fields);
            !weighing::weigh(
                &StagedRun {
                    pushed: on_staged.map_or(&[][..], crate::staging::SetAside::records),
                    enqueues: &on_enqueues,
                    ended_at: on.url.as_deref(),
                    encoding: on.encoding.as_deref(),
                },
                &StagedRun {
                    pushed: off_staged.map_or(&[][..], crate::staging::SetAside::records),
                    enqueues: &off_enqueues,
                    ended_at: off.url.as_deref(),
                    encoding: off.encoding.as_deref(),
                },
                &removed,
            )
        }
        (
            Answer::Handled(CrawlRequestHandled {
                skipped: Some(_), ..
            }),
            Answer::Handled(CrawlRequestHandled { skipped: None, .. }),
        )
        | (Answer::Failed(_), Answer::Handled(_)) => true,
        (Answer::Handled(_), Answer::Failed(_)) if !wall_allowed && is_wall_block(&off.answer) => {
            true
        }
        _ => false,
    }
}

fn matches_browser(
    run: &TierOutcome,
    staged: &SoFar,
    browser: &StagedRun<'_>,
    not_compared: &BTreeSet<String>,
) -> bool {
    let TierOutcome {
        answer: Answer::Handled(CrawlRequestHandled { skipped: None, .. }),
        escalated: None,
        removed_fields,
        ..
    } = run
    else {
        return false;
    };
    let removed = removed_set(not_compared, *removed_fields);
    weighing::weigh(
        &StagedRun {
            pushed: staged.records.records(),
            enqueues: &staged.enqueues,
            ended_at: run.url.as_deref(),
            encoding: run.encoding.as_deref(),
        },
        browser,
        &removed,
    )
}

#[cfg(test)]
mod blocking_sample_tests {
    use std::collections::BTreeSet;
    use std::sync::Arc;

    use goodfetch_counted_work::CountedWork;
    use goodfetch_dataset::Datasets;
    use goodfetch_fetch_tier::{BrowserSampleFacts, RemovedFields};
    use goodfetch_protocol::foxhound::crawl::{CrawlRequestHandled, RESPONSE_NOT_OK};
    use goodfetch_protocol::foxhound::dataset::{DatasetDeclaration, RecordData};
    use goodfetch_protocol::page::FormatsRequest;
    use goodfetch_protocol::run::CrawlRequestRef;
    use serde_json::{Map, Value, json};

    use super::super::super::super::failure::AttemptFailure;
    use super::super::super::tier_driver::TierOutcome;
    use super::{Answer, BrowserSample, blocking_differs, sample_http_failure_fallback};
    use crate::staging::{SetAside, Staging};
    use crate::work_items::AttemptKey;

    fn handled() -> Answer {
        Answer::Handled(CrawlRequestHandled::default())
    }

    fn staged(records: &[Value]) -> SetAside {
        let datasets = Datasets::declare(&[DatasetDeclaration {
            name: "pages".to_owned(),
            schema: None,
            key: Vec::new(),
        }])
        .unwrap();
        let checked = datasets
            .check_pushed(
                "pages",
                records
                    .iter()
                    .map(|value| RecordData::of(value).unwrap())
                    .collect(),
                &CountedWork::default(),
            )
            .unwrap();
        let staging = Staging::default();
        let request = Arc::new(CrawlRequestRef {
            id: "1".to_owned(),
            url: "http://clean-up.test/needs-script".to_owned(),
            label: "page".to_owned(),
        });
        staging.open(request, 1);
        staging
            .push_with_fields("1", 1, checked, None)
            .unwrap()
            .unwrap();
        staging.set_aside(AttemptKey::new("1", 1)).unwrap()
    }

    fn run(answer: Answer, removed_fields: RemovedFields) -> TierOutcome {
        let mut outcome = TierOutcome::from_answer(answer);
        outcome.encoding = Some("UTF-8".to_owned());
        outcome.url = Some("http://clean-up.test/needs-script".to_owned());
        outcome.sample_facts = BrowserSampleFacts {
            lists_blocked: 1,
            lists_blocked_wall: 0,
            removed_fields,
        };
        outcome
    }

    fn wall_failure(cause: &str) -> Answer {
        let mut details = Map::new();
        details.insert("cause".to_owned(), json!(cause));
        Answer::failed(AttemptFailure::entered(
            "blocked".to_owned(),
            false,
            "wall".to_owned(),
            details,
        ))
    }

    #[test]
    fn differs_when_blocking_off_adds_content_and_ignores_removed_fields() {
        let none = BTreeSet::new();
        let on = run(handled(), RemovedFields::EMPTY);
        let on_staged = staged(&[json!({ "title": "Article", "text": "" })]);
        let off = run(handled(), RemovedFields::EMPTY);
        let off_staged = staged(&[json!({ "title": "Article", "text": "Rendered by script" })]);
        assert!(blocking_differs(
            BrowserSample {
                run: &on,
                staged: Some(&on_staged),
            },
            BrowserSample {
                run: &off,
                staged: Some(&off_staged),
            },
            &none,
            false
        ));

        let text_request: FormatsRequest = serde_json::from_value(json!({ "text": true })).unwrap();
        let on_removed = run(handled(), RemovedFields::of_request(&text_request));
        let on_removed_staged = staged(&[json!({ "title": "Article", "text": "Clean" })]);
        let off_removed = run(handled(), RemovedFields::EMPTY);
        let off_removed_staged = staged(&[json!({ "title": "Article", "text": "Clean + ad" })]);
        assert!(!blocking_differs(
            BrowserSample {
                run: &on_removed,
                staged: Some(&on_removed_staged),
            },
            BrowserSample {
                run: &off_removed,
                staged: Some(&off_removed_staged),
            },
            &none,
            false
        ));
    }

    #[test]
    fn wall_domains_ignores_wall_only_difference_while_outside_keeps_blocking_off() {
        let none = BTreeSet::new();
        let on = run(handled(), RemovedFields::EMPTY);
        let on_staged = staged(&[json!({ "title": "Article" })]);
        let off_wall = run(wall_failure("consent_required"), RemovedFields::EMPTY);
        assert!(!blocking_differs(
            BrowserSample {
                run: &on,
                staged: Some(&on_staged),
            },
            BrowserSample {
                run: &off_wall,
                staged: None,
            },
            &none,
            true
        ));
        assert!(blocking_differs(
            BrowserSample {
                run: &on,
                staged: Some(&on_staged),
            },
            BrowserSample {
                run: &off_wall,
                staged: None,
            },
            &none,
            false
        ));
    }

    #[test]
    fn sample_fallback_continues_to_browser_on_ip_block_and_response_not_ok_only() {
        let mut not_ok_details = Map::new();
        not_ok_details.insert("status".to_owned(), json!(403));
        let not_ok = Answer::failed(AttemptFailure::entered(
            RESPONSE_NOT_OK.name.to_owned(),
            false,
            "http://rungs.localhost/identity/1 answered 403.".to_owned(),
            not_ok_details,
        ));
        assert!(sample_http_failure_fallback(TierOutcome::from_answer(not_ok), false).is_ok());

        let ip_block = wall_failure("ip_block");
        assert!(sample_http_failure_fallback(TierOutcome::from_answer(ip_block), false).is_ok());

        let mut unavailable_details = Map::new();
        unavailable_details.insert("status".to_owned(), json!(503));
        let unavailable = Answer::failed(AttemptFailure::entered(
            goodfetch_protocol::foxhound::crawl::RESPONSE_UNAVAILABLE
                .name
                .to_owned(),
            true,
            "http://rungs.localhost/busy answered 503.".to_owned(),
            unavailable_details,
        ));
        assert!(
            sample_http_failure_fallback(TierOutcome::from_answer(unavailable), false).is_err()
        );

        let rate_limited = wall_failure("rate_limit");
        assert!(
            sample_http_failure_fallback(TierOutcome::from_answer(rate_limited), false).is_err()
        );
        assert!(
            sample_http_failure_fallback(TierOutcome::from_answer(Answer::LeaseEnded), false)
                .is_err()
        );
    }

    #[test]
    fn exempt_sample_fallback_continues_to_browser_on_retiring_blocks() {
        assert!(
            sample_http_failure_fallback(
                TierOutcome::from_answer(wall_failure("rate_limit")),
                true
            )
            .is_ok(),
            "exempt sample must fall through to browser on rate_limit"
        );
        assert!(
            sample_http_failure_fallback(TierOutcome::from_answer(wall_failure("challenge")), true)
                .is_ok(),
            "exempt sample must fall through to browser on challenge"
        );
        assert!(
            sample_http_failure_fallback(TierOutcome::from_answer(wall_failure("captcha")), true)
                .is_ok(),
            "exempt sample must fall through to browser on captcha"
        );
        assert!(
            sample_http_failure_fallback(TierOutcome::from_answer(wall_failure("ip_block")), true)
                .is_ok(),
            "exempt sample must fall through to browser on ip_block"
        );
        assert!(
            sample_http_failure_fallback(
                TierOutcome::from_answer(wall_failure("payment_required")),
                true,
            )
            .is_err(),
            "exempt sample must not fall through on non-retiring payment_required"
        );
        assert!(
            sample_http_failure_fallback(
                TierOutcome::from_answer(wall_failure("consent_required")),
                true,
            )
            .is_err(),
            "exempt sample must not fall through on non-retiring consent_required"
        );
        assert!(
            sample_http_failure_fallback(TierOutcome::from_answer(Answer::LeaseEnded), true)
                .is_err()
        );
    }
}
