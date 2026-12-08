//! The handlers of the app-state waits (ADR 0080): those on the page's
//! requests, URL and load states, armed in its events when their call
//! arrives, `page.wait_for_function` and `locator.wait_for_function`, which
//! run their function until it is truthy, and the locator waits, through the guard's check, each under its
//! call's own `timeout`, else the Run's `timeout.wait`, and each a call on
//! its page, which raises what ended the page under it.

use std::time::Duration;

use goodfetch_engine::{CallContext, CallError, Contribution, Handler};
use goodfetch_protocol::connection::WaitedFor;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::functions::{Evaluated, World};
use goodfetch_protocol::page::waits::{
    Count, Counted, LOCATOR_WAIT_FOR, LOCATOR_WAIT_FOR_COUNT, LOCATOR_WAIT_FOR_FUNCTION,
    LocatorWaitForFunctionParams, LocatorWaitForParams, PAGE_WAIT_FOR_FUNCTION,
    PAGE_WAIT_FOR_LOAD_STATE, PAGE_WAIT_FOR_REQUEST, PAGE_WAIT_FOR_RESPONSE, PAGE_WAIT_FOR_URL,
    Reached, WaitForCountParams, WaitForExchangeParams, WaitForFunctionParams,
    WaitForLoadStateParams, WaitForUrlParams,
};
use goodfetch_protocol::page::{Locator, PageId};
use serde_json::{Value, json};
#[expect(
    clippy::disallowed_types,
    reason = "single-flag closed-root reprobe tracker outside loom tests"
)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use super::{Pages, in_call, pattern_of};
use crate::cdp::CdpPage;
use crate::guard::{self, Awaited, Wait, Waited, Window};
use crate::locator::LocatorRef;
use crate::page_events::WaitDeadline;
use crate::page_functions::{self, Injection, Matches, Returned};
use crate::page_reads::{ClosedRootSync, MainEvalAll};
use crate::page_worlds::ClosedRootsStatus;
use crate::sessions::PageEvent;

/// How long `page.wait_for_function` leaves between two checks when the
/// call names no interval: about one frame's.
const FRAME: Duration = Duration::from_millis(16);

/// Adds the handlers of the app-state waits: those on the page's requests,
/// URL and load states each armed when its call arrives, the others
/// checking from then on.
pub(super) fn with_wait_handlers(contribution: Contribution, pages: &Pages) -> Contribution {
    with_checking_handlers(with_armed_handlers(contribution, pages), pages)
}

/// Adds the handlers of the waits on the page's requests, URL and load
/// states, each armed when its call arrives. Each judges the document a
/// navigation it waited for reached, its Block cause and its Page check,
/// raised by that wait (ADRs 0006 and 0092).
fn with_armed_handlers(contribution: Contribution, pages: &Pages) -> Contribution {
    let (requesting, responding, locating, loading) =
        (pages.clone(), pages.clone(), pages.clone(), pages.clone());
    contribution
        .with_handler(Handler::new(
            &PAGE_WAIT_FOR_REQUEST,
            move |params: WaitForExchangeParams, context: CallContext| {
                let pages = requesting.clone();
                let for_model = context.surface().acts_for_model();
                let armed = pages.events(&params.page_id).and_then(|events| {
                    let pattern = params.url.as_ref().map(pattern_of).transpose()?;
                    let deadline = events.wait_deadline(params.timeout)?;
                    Ok(events.wait_for_request(pattern, deadline, for_model))
                });
                in_call((PAGE_WAIT_FOR_REQUEST.name, context.form()), async move {
                    let request = Box::pin(pages.waited(&params.page_id, armed?, &context)).await?;
                    pages
                        .judge_waited(&params.page_id, PAGE_WAIT_FOR_REQUEST.name, &context)
                        .await?;
                    Ok::<_, CallError>(request)
                })
            },
        ))
        .with_handler(Handler::new(
            &PAGE_WAIT_FOR_RESPONSE,
            move |params: WaitForExchangeParams, context: CallContext| {
                let pages = responding.clone();
                let for_model = context.surface().acts_for_model();
                let owner = pages.sessions.page_owner(&params.page_id);
                let armed = pages.events(&params.page_id).and_then(|events| {
                    let pattern = params.url.as_ref().map(pattern_of).transpose()?;
                    let deadline = events.wait_deadline(params.timeout)?;
                    Ok(events.wait_for_response(pattern, deadline, for_model))
                });
                in_call((PAGE_WAIT_FOR_RESPONSE.name, context.form()), async move {
                    let armed = armed?;
                    if let Some(owner) = owner {
                        owner.interception().ensure_fetch().await?;
                    }
                    let response = Box::pin(pages.waited(&params.page_id, armed, &context)).await?;
                    pages
                        .judge_waited(&params.page_id, PAGE_WAIT_FOR_RESPONSE.name, &context)
                        .await?;
                    Ok::<_, CallError>(response)
                })
            },
        ))
        .with_handler(Handler::new(
            &PAGE_WAIT_FOR_URL,
            move |params: WaitForUrlParams, context: CallContext| {
                let pages = locating.clone();
                let for_model = context.surface().acts_for_model();
                let armed = pages.events(&params.page_id).and_then(|events| {
                    let pattern = pattern_of(&params.url)?;
                    let deadline = events.wait_deadline(params.timeout)?;
                    Ok(events.wait_for_url_for(
                        pattern,
                        params.wait_until.unwrap_or_default(),
                        deadline,
                        for_model,
                    ))
                });
                // The document the navigation it waited for reached is
                // judged for its Block cause, raised by this call (ADR
                // 0092).
                in_call((PAGE_WAIT_FOR_URL.name, context.form()), async move {
                    let reached = Box::pin(pages.waited(&params.page_id, armed?, &context)).await?;
                    pages
                        .judge_waited(&params.page_id, PAGE_WAIT_FOR_URL.name, &context)
                        .await?;
                    Ok::<_, CallError>(reached)
                })
            },
        ))
        .with_handler(Handler::new(
            &PAGE_WAIT_FOR_LOAD_STATE,
            move |params: WaitForLoadStateParams, context: CallContext| {
                let pages = loading.clone();
                let for_model = context.surface().acts_for_model();
                let armed = pages.events(&params.page_id).and_then(|events| {
                    let deadline = events.wait_deadline(params.timeout)?;
                    Ok(events.wait_for_load_state_for(
                        params.state.unwrap_or_default(),
                        deadline,
                        for_model,
                    ))
                });
                in_call(
                    (PAGE_WAIT_FOR_LOAD_STATE.name, context.form()),
                    async move {
                        let reached =
                            Box::pin(pages.waited(&params.page_id, armed?, &context)).await?;
                        pages
                            .judge_waited(&params.page_id, PAGE_WAIT_FOR_LOAD_STATE.name, &context)
                            .await?;
                        Ok::<_, CallError>(reached)
                    },
                )
            },
        ))
}

/// Adds the handlers of the waits that check the page from when their call
/// arrives: the function waits and the locator waits.
fn with_checking_handlers(contribution: Contribution, pages: &Pages) -> Contribution {
    let contribution = with_function_wait_handlers(contribution, pages);
    let (waiting, counting) = (pages.clone(), pages.clone());
    contribution
        .with_handler(Handler::new(
            &LOCATOR_WAIT_FOR,
            move |params: LocatorWaitForParams, context: CallContext| {
                let pages = waiting.clone();
                let awaited = Awaited::State(params.state.unwrap_or_default());
                in_call((LOCATOR_WAIT_FOR.name, context.form()), async move {
                    let deadline = pages
                        .events(&params.locator.page_id)?
                        .wait_deadline(params.timeout)?;
                    pages
                        .wait_on_locator(
                            LOCATOR_WAIT_FOR.name,
                            params.locator,
                            (awaited, deadline),
                            &context,
                        )
                        .await?;
                    Ok::<Reached, CallError>(Reached {})
                })
            },
        ))
        .with_handler(Handler::new(
            &LOCATOR_WAIT_FOR_COUNT,
            move |params: WaitForCountParams, context: CallContext| {
                let pages = counting.clone();
                in_call((LOCATOR_WAIT_FOR_COUNT.name, context.form()), async move {
                    let count = count_of(params.count)?;
                    let deadline = pages
                        .events(&params.locator.page_id)?
                        .wait_deadline(params.timeout)?;
                    let waited = pages
                        .wait_on_locator(
                            LOCATOR_WAIT_FOR_COUNT.name,
                            params.locator,
                            (Awaited::Count(count), deadline),
                            &context,
                        )
                        .await?;
                    match waited {
                        Waited::Count(count) => Ok::<Counted, CallError>(Counted { count }),
                        Waited::State => Err(CallError::protocol(
                            ProtocolFailure::InternalError,
                            "a count wait reached a state, not a count",
                        )),
                    }
                })
            },
        ))
}

/// Adds the handlers of `page.wait_for_function` and `locator.wait_for_function`.
fn with_function_wait_handlers(contribution: Contribution, pages: &Pages) -> Contribution {
    let (functioning, locating) = (pages.clone(), pages.clone());
    contribution
        .with_handler(Handler::new(
            &PAGE_WAIT_FOR_FUNCTION,
            move |params: WaitForFunctionParams, context: CallContext| {
                let pages = functioning.clone();
                in_call((PAGE_WAIT_FOR_FUNCTION.name, context.form()), async move {
                    let world = params.world.unwrap_or_default();
                    let prepared =
                        page_functions::prepare(&params.function, params.arg.as_ref(), world);
                    let wait = FunctionWait {
                        page_id: &params.page_id,
                        prepared: &prepared,
                        locator: None,
                        polling_interval: params.polling_interval,
                        timeout: params.timeout,
                        by: (Injection::WaitForFunction, PAGE_WAIT_FOR_FUNCTION.name),
                    };
                    Box::pin(pages.wait_for_function(wait, &context)).await
                })
            },
        ))
        .with_handler(Handler::new(
            &LOCATOR_WAIT_FOR_FUNCTION,
            move |params: LocatorWaitForFunctionParams, context: CallContext| {
                let pages = locating.clone();
                in_call(
                    (LOCATOR_WAIT_FOR_FUNCTION.name, context.form()),
                    async move {
                        let world = params.world.unwrap_or_default();
                        let test_id_attribute = pages.test_id_attribute(&params.locator.page_id);
                        let locator_ref = LocatorRef::of(&params.locator);
                        let prepared = page_functions::prepare_on_locator(
                            &params.function,
                            params.arg.as_ref(),
                            (locator_ref, Matches::One),
                            &test_id_attribute,
                            world,
                        )?;
                        let wait = FunctionWait {
                            page_id: &params.locator.page_id,
                            prepared: &prepared,
                            locator: Some(LocatorWait {
                                locator: locator_ref,
                                function: &params.function,
                                arg: params.arg.as_ref(),
                                test_id_attribute: &test_id_attribute,
                            }),
                            polling_interval: params.polling_interval,
                            timeout: params.timeout,
                            by: (
                                Injection::LocatorWaitForFunction,
                                LOCATOR_WAIT_FOR_FUNCTION.name,
                            ),
                        };
                        Box::pin(pages.wait_for_function(wait, &context)).await
                    },
                )
            },
        ))
}

/// Locator context carried for `locator.wait_for_function` so main-world waits
/// bridge closed shadow roots through the guard's isolated world and pure XPath
/// locators skip closed-root probing (ADR 0121).
struct LocatorWait<'a> {
    locator: LocatorRef<'a>,
    function: &'a str,
    arg: Option<&'a Value>,
    test_id_attribute: &'a str,
}

/// A function wait: its page, its page function's call as
/// `page_functions` built it, its interval and its deadline, as
/// its call gave them, and the operation it is with its Provenance mark.
struct FunctionWait<'a> {
    page_id: &'a PageId,
    prepared: &'a page_functions::Prepared,
    locator: Option<LocatorWait<'a>>,
    polling_interval: Option<u64>,
    #[expect(
        clippy::option_option,
        reason = "three states (ADR 0080): absent for `timeout.wait`, `null` for none, a value"
    )]
    timeout: Option<Option<u64>>,
    by: (Injection, &'static str),
}

fn is_missing_target(returned: &Returned) -> bool {
    matches!(returned, Returned::Walked(Value::Object(map)) if map.contains_key("missing"))
}

/// `count`, or `invalid_params` when its least is above its most.
fn count_of(count: Count) -> Result<Count, CallError> {
    match (count.min, count.max) {
        (Some(min), Some(max)) if min > max => Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!("the count's `min`, {min}, is above its `max`, {max}"),
        )),
        _ => Ok(count),
    }
}

impl Pages {
    /// Answers `armed`, a wait on the page `page_id` armed when its call
    /// arrived, as a call on the page: a failure a handler left on the page
    /// is raised first, and a page that ends under the wait raises what
    /// ended it, `call_cancelled` or `page_crashed`, rather than `closed`.
    pub(super) async fn waited<T>(
        &self,
        page_id: &PageId,
        armed: impl Future<Output = Result<T, CallError>>,
        context: &CallContext,
    ) -> Result<T, CallError> {
        // It only listens, and its limit runs in `armed`: it waits for no
        // `Runtime` a `page.on` is turning on.
        if let Some(settling) = self.sessions.page_settling(page_id) {
            settling.await;
        }
        let page = self.opened(page_id, Some(context)).await?;
        page.life
            .call(PageEvent::read(context.surface().acts_for_model()), armed)
            .await
    }

    /// Runs the page function of `wait` on its page, again at its interval
    /// and in each new document, until its result is truthy, and answers
    /// that result, unless its deadline passes first; a main-world call
    /// marks the Session in Provenance. Its errors are spelled in
    /// `context`'s form.
    #[tracing::instrument(name = "page", level = "debug", skip_all, fields(page_id = %wait.page_id.0, operation = wait.by.1, run_id = tracing::field::Empty))]
    async fn wait_for_function(
        &self,
        wait: FunctionWait<'_>,
        context: &CallContext,
    ) -> Result<Evaluated, CallError> {
        let form = context.form();
        let (injection, operation) = wait.by;
        let interval = match wait.polling_interval {
            Some(0) => {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    "the polling interval is 0 ms: it is at least 1",
                ));
            }
            Some(millis) => Duration::from_millis(millis),
            None => FRAME,
        };
        let (page, spent) = self
            .open(
                wait.page_id,
                |_| {
                    let deadline = self.events(wait.page_id)?.wait_deadline(wait.timeout)?;
                    Ok(deadline.deadline().cloned())
                },
                Some(context),
            )
            .await?;
        tracing::Span::current().record("run_id", page.run.identity.id().as_str());
        let deadline = self
            .events(wait.page_id)?
            .wait_deadline(wait.timeout)?
            .having_spent(spent);
        if wait.prepared.world() == World::Main {
            page.injections
                .mark(&page.run.trace, &page.session, wait.page_id, injection)
                .await;
        }
        page.life
            .call(PageEvent::read(context.surface().acts_for_model()), async {
                let cdp = CdpPage::of(&page.driver);
                let reads = page.owner.reads(cdp.clone()).await?;
                let sync_closed = wait
                    .locator
                    .as_ref()
                    .is_some_and(|loc| !crate::locator::is_pure_xpath(loc.locator));
                let reprobe_closed = AtomicBool::new(false);
                let driver = &page.driver;
                let truthy = Box::pin(page_functions::until_truthy(
                    || async {
                        if wait.prepared.world() == World::Main && sync_closed {
                            let loc = wait
                                .locator
                                .as_ref()
                                .expect("invariant: sync_closed implies locator wait");
                            let force = reprobe_closed.load(Ordering::Relaxed);
                            let eval_single = || async {
                                let Some(captured) = Box::pin(guard::collect_for_evaluate_all(
                                    driver,
                                    &reads,
                                    operation,
                                    loc.locator,
                                    loc.test_id_attribute,
                                ))
                                .await?
                                else {
                                    return Ok(Returned::Walked(json!({ "missing": 0 })));
                                };
                                Box::pin(reads.evaluate_captured_single_main(
                                    &captured,
                                    MainEvalAll {
                                        get_item_call: guard::CALL_GET_EVAL_ITEM,
                                        drop_call: guard::CALL_DROP_EVAL_TARGET,
                                        function: loc.function,
                                        arg: loc.arg,
                                        operation,
                                        scroll_collect: false,
                                    },
                                ))
                                .await
                            };
                            if cdp.probe_main_closed_shadow_roots(force).await {
                                return eval_single().await;
                            }
                            let returned = reads.evaluate(wait.prepared, operation).await?;
                            if is_missing_target(&returned) {
                                reprobe_closed.store(true, Ordering::Relaxed);
                                if !force && cdp.probe_main_closed_shadow_roots(true).await {
                                    return eval_single().await;
                                }
                            }
                            return Ok(returned);
                        }
                        if wait.prepared.world() == World::Isolated && sync_closed {
                            let force = reprobe_closed.load(Ordering::Relaxed);
                            let sync_mode = if force {
                                ClosedRootSync::Force
                            } else {
                                ClosedRootSync::Cached
                            };
                            let returned = reads
                                .evaluate_with_closed_roots(wait.prepared, operation, sync_mode)
                                .await?;
                            if is_missing_target(&returned) {
                                reprobe_closed.store(true, Ordering::Relaxed);
                                if !force
                                    && cdp.worlds().closed_roots_status(None, cdp.main_frame()).0
                                        == ClosedRootsStatus::None
                                {
                                    return reads
                                        .evaluate_with_closed_roots(
                                            wait.prepared,
                                            operation,
                                            ClosedRootSync::Force,
                                        )
                                        .await;
                                }
                            }
                            return Ok(returned);
                        }
                        reads.evaluate(wait.prepared, operation).await
                    },
                    operation,
                    (interval, deadline.clock()),
                    form,
                ));
                deadline.within(WaitedFor::FUNCTION, truthy).await?
            })
            .await
    }

    /// Waits until the matches of `locator` are as `awaited` says, through
    /// the guard's check, until `deadline` passes, if the wait has one;
    /// answers what it reached.
    #[tracing::instrument(name = "page", level = "debug", skip_all, fields(page_id = %locator.page_id.0, operation = operation, run_id = tracing::field::Empty))]
    async fn wait_on_locator(
        &self,
        operation: &'static str,
        locator: Locator,
        (awaited, deadline): (Awaited, WaitDeadline),
        context: &CallContext,
    ) -> Result<Waited, CallError> {
        let (page, spent) = self
            .open(
                &locator.page_id,
                |_| Ok(deadline.deadline().cloned()),
                Some(context),
            )
            .await?;
        tracing::Span::current().record("run_id", page.run.identity.id().as_str());
        let wait = Wait {
            operation,
            locator: LocatorRef::of(&locator),
            awaited,
            window: deadline.deadline().map(|deadline| Window {
                limit: deadline.limit().clone(),
                duration: deadline.duration(),
                spent,
                progress: Some(page.run.progress.clone()),
            }),
            form: context.form(),
            owner: &page.owner,
            test_id_attribute: &page.test_id_attribute,
        };
        page.life
            .call(
                PageEvent::read(context.surface().acts_for_model()),
                Box::pin(guard::wait(&page.driver, wait, &page.clock)),
            )
            .await
    }
}
