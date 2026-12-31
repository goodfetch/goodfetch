//! RPC handler registration wiring the page, session, route, dialog, event,
//! and function APIs onto [`goodfetch_engine::Contribution`] (ADR 0085, ADR 0087).

use std::collections::BTreeMap;
use std::sync::Arc;

use goodfetch_engine::browser_cache::PinnedArtifact;
use goodfetch_engine::{CallContext, CallError, Contribution, Enclose, Handler};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::live_view::SESSION_FOCUS_WINDOW;
use goodfetch_protocol::page::dialog::{
    DIALOG_ACCEPT, DIALOG_DISMISS, DialogAcceptParams, DialogAnswered, DialogDismissParams,
    PAGE_ON_DIALOG, PageOnDialogParams,
};
use goodfetch_protocol::page::events::{
    PAGE_ON, PAGE_WAIT_FOR_REQUEST_FINISHED, PageOnEnded, PageOnParams, RESPONSE_BODY,
    ResponseBodyParams, WaitForRequestFinishedParams,
};
use goodfetch_protocol::page::functions::{
    AddInitScriptParams, EvaluateParams, LOCATOR_EVALUATE_ALL, LocatorEvaluateAllParams,
    PAGE_ADD_INIT_SCRIPT, PAGE_EVALUATE,
};
use goodfetch_protocol::page::read::{PAGE_READ, PageReadParams};
use goodfetch_protocol::page::request::{PAGE_REQUEST, PageRequestParams};
use goodfetch_protocol::page::route::{
    PAGE_ROUTE, PageRouteParams, ROUTE_ABORT, ROUTE_CONTINUE, ROUTE_FALLBACK, ROUTE_FETCH,
    ROUTE_FULFILL, RouteAbortParams, RouteAnswered, RouteFetched, RouteFulfillParams,
    RouteOverridesParams, SESSION_ROUTE, SessionRouteParams,
};
use goodfetch_protocol::page::selectors::{
    LocateTextParams, PAGE_LOCATE_TEXT, PAGE_SUGGEST_RELATED, SuggestRelatedParams,
};
use goodfetch_protocol::page::session::{
    NewSessionPageParams, NewSessionParams, RUN_NEW_SESSION, SESSION_CLOSE, SESSION_NEW_PAGE,
    SessionClosed, SessionOpened, SessionParams,
};
use goodfetch_protocol::page::session_pages::{
    self, PageCloseParams, PageClosed, SESSION_ON, SESSION_PAGES, SessionEventName, SessionOnParams,
};
use goodfetch_protocol::page::{
    FormatsParams, GotoParams, NewPageParams, PAGE_CONTENT, PAGE_FORMATS, PAGE_GO_BACK,
    PAGE_GO_FORWARD, PAGE_GOTO, PAGE_RELOAD, PageContentParams, PageId, PageOpened, PageParams,
    RUN_NEW_PAGE, WaitUntil,
};

use super::actions::headers_sent;
use super::{
    Charge, Navigating, Pages, aria_snapshot, borrow, cdp_session, identity, in_call, input, lend,
    locator_actions, pattern_of, pause, recovery_ladder, scroll_collect, selectors, storage,
    uploads, waits,
};
use crate::browser_host::{self, RemoteSessions};
use crate::code_sources::CodeSources;
use crate::dialogs::{self, Dialogs};
use crate::interception::{Answer, Fulfillment, Interception, Overrides, Reply, Scope};
use crate::page_functions::{self, Injection, Matches};
use crate::page_navigation::Destination;
use crate::page_value::{HeldPlace, PageOpening};
use crate::sessions::{self, Sessions};

pub(super) fn register_handlers(
    contribution: Contribution,
    pages: &Pages,
    identity_pins: Vec<PinnedArtifact>,
    remote: &Arc<RemoteSessions>,
) -> Contribution {
    let contribution = with_page_handlers(contribution, pages);
    let contribution = with_page_read_handlers(contribution, pages);
    let contribution = aria_snapshot::with_aria_snapshot_handlers(contribution, pages);
    let contribution =
        with_session_handlers(contribution, &pages.sessions, &pages.code_sources, remote);
    let contribution = with_save_identity_handler(contribution, &pages.sessions);
    let contribution = storage::with_storage_handlers(contribution, pages);
    let contribution = recovery_ladder::with_recovery_handlers(contribution, pages);
    let contribution = locator_actions::with_locator_handlers(contribution, pages);
    let contribution = input::with_input_handlers(contribution, pages);
    let contribution = with_event_handlers(contribution, pages);
    let contribution = with_route_handlers(contribution, (&pages.interception, &pages.sessions));
    let contribution = with_dialog_handlers(contribution, (&pages.dialogs, &pages.sessions));
    let contribution = with_function_handlers(contribution, pages);
    let contribution = waits::with_wait_handlers(contribution, pages);
    let contribution = pause::with_pause_handlers(contribution, pages);
    let contribution = cdp_session::with_cdp_session_handlers(contribution, pages);
    let contribution = lend::with_lend_handlers(contribution, pages);
    let contribution = borrow::with_borrow_handlers(contribution, pages);
    let contribution = uploads::with_upload_handlers(contribution, pages);
    let contribution =
        identity::with_identity_handlers(contribution, identity_pins, pages.approvals.clone());
    let contribution = scroll_collect::with_scroll_collect_handler(contribution, pages);
    with_request_handler(contribution, pages)
}

/// What ends a call on a handler's page at its handler's end (ADR 0080):
/// the enclosing call a served page's Product names, else the one a browser
/// page's lease names; a call on a page no call encloses, as on every page
/// a program opens, keeps its answer. `observed` says whether a navigation
/// was under way on the page, or what document a served page held. Only a
/// Product whose pages a call may enclose is given it.
pub(super) fn enclosing_handler(pages: &Pages) -> Enclose {
    let found_in = Arc::new((pages.sessions.clone(), Arc::clone(&pages.product)));
    Enclose::new(move |operation, params, context, answer| {
        // `page.lend` waits against the requesting work item's lease itself
        // and fails with `attach_ended` + the lease's reason if the lease ends
        // first, never `deadline_exceeded` from `timeout.handler` (ADR 0003).
        if operation.name == goodfetch_protocol::page::lend::PAGE_LEND.name {
            return answer;
        }
        let Some(page_id) = params.page() else {
            return answer;
        };
        let page_id = PageId(page_id.into_owned());
        let (found_in, clock) = (Arc::clone(&found_in), context.engine().clock());
        Box::pin(async move {
            let (sessions, product) = &*found_in;
            if let Some(enclosing) = product.enclosing(&page_id) {
                let observe = || {
                    product.document(&page_id).map(|document| {
                        format!("page `{}` served from `{}`", page_id.0, document.url)
                    })
                };
                return enclosing.bound(&clock, answer, observe).await;
            }
            let Some(page) = sessions.page_raw(&page_id) else {
                return answer.await;
            };
            // Past its lease, the page refuses the call itself with
            // `attempt_ended` (ADRs 0003 and 0087), which the handler's
            // end, passed before the lease's, would answer first with
            // `deadline_exceeded`.
            let Some(enclosing) = page
                .driver
                .value()
                .lease()
                .filter(|lease| lease.check().is_ok())
                .and_then(|lease| lease.enclosing())
            else {
                return answer.await;
            };
            let observe = || {
                Some(if page.driver.navigation_waits() {
                    format!("a navigation under way on page `{}`", page_id.0)
                } else {
                    format!("no navigation under way on page `{}`", page_id.0)
                })
            };
            enclosing.bound(&clock, answer, observe).await
        })
    })
}

/// Adds the handlers of `page.evaluate`, of `locator.evaluate_all` and of
/// `page.add_init_script`, whose script is counted on its way in when its
/// call arrives, so that a navigation sent after it waits for it.
fn with_function_handlers(contribution: Contribution, pages: &Pages) -> Contribution {
    let (evaluating, evaluating_all, registering) = (pages.clone(), pages.clone(), pages.clone());
    contribution
        .with_handler(Handler::new(
            &PAGE_EVALUATE,
            move |params: EvaluateParams, context: CallContext| {
                let pages = evaluating.clone();
                async move {
                    let world = params.world.unwrap_or_default();
                    let prepared =
                        page_functions::prepare(&params.function, params.arg.as_ref(), world);
                    pages
                        .evaluate(
                            &params.page_id,
                            &prepared,
                            (Injection::Evaluate, PAGE_EVALUATE.name),
                            &context,
                        )
                        .await
                }
            },
        ))
        .with_handler(Handler::new(
            &LOCATOR_EVALUATE_ALL,
            move |params: LocatorEvaluateAllParams, context: CallContext| {
                let pages = evaluating_all.clone();
                async move {
                    let world = params.world.unwrap_or_default();
                    let test_id_attribute = pages.test_id_attribute(&params.locator.page_id);
                    let prepared = page_functions::prepare_on_locator(
                        &params.function,
                        params.arg.as_ref(),
                        (
                            crate::locator::LocatorRef::of(&params.locator),
                            Matches::All,
                        ),
                        &test_id_attribute,
                        world,
                    )?;
                    pages
                        .evaluate_locator(
                            &params.locator,
                            &params.function,
                            params.arg.as_ref(),
                            &prepared,
                            &context,
                        )
                        .await
                }
            },
        ))
        .with_handler(Handler::new(
            &PAGE_ADD_INIT_SCRIPT,
            move |params: AddInitScriptParams, context: CallContext| {
                let pending = registering
                    .sessions
                    .page_owner(&params.page_id)
                    .map(|owner| owner.begin_init_script());
                let pages = registering.clone();
                async move { pages.add_init_script(params, pending, &context).await }
            },
        ))
}

/// Adds the handler of `page.request`.
fn with_request_handler(contribution: Contribution, pages: &Pages) -> Contribution {
    let requesting = pages.clone();
    contribution.with_handler(Handler::new(
        &PAGE_REQUEST,
        move |params: PageRequestParams, context: CallContext| {
            let pages = requesting.clone();
            async move { Box::pin(pages.request(params, &context)).await }
        },
    ))
}

/// Adds the handlers of `page.on`, each listening from when its call
/// arrives until the call goes and sending its events on the call itself,
/// of `page.wait_for_request_finished`, armed when its call arrives, and
/// of `response.body`.
fn with_event_handlers(contribution: Contribution, pages: &Pages) -> Contribution {
    let (listening, waiting, reading) = (
        pages.sessions.clone(),
        pages.sessions.clone(),
        pages.sessions.clone(),
    );
    let (finishing, reading_pages) = (pages.clone(), pages.clone());
    contribution
        .with_handler(
            Handler::new(
                &PAGE_ON,
                move |params: PageOnParams, context: CallContext| {
                    let for_model = context.acts_for_model();
                    let needs_fetch = matches!(
                        params.event,
                        goodfetch_protocol::page::events::PageEventName::Response
                            | goodfetch_protocol::page::events::PageEventName::RequestFinished
                    );
                    let owner = listening.page_owner(&params.page_id);
                    let listened = owner
                        .as_ref()
                        .ok_or_else(|| sessions::page_closed(&params.page_id))
                        .map(|owner| owner.listen_event(params.event, for_model));
                    async move {
                        let listened = listened?;
                        if needs_fetch && let Some(owner) = owner {
                            owner.ensure_fetch().await?;
                        }
                        listened.serve(context.stream()).await?;
                        Ok::<PageOnEnded, CallError>(PageOnEnded {})
                    }
                },
            )
            .streaming(),
        )
        .with_handler(Handler::new(
            &PAGE_WAIT_FOR_REQUEST_FINISHED,
            move |params: WaitForRequestFinishedParams, context: CallContext| {
                let for_model = context.acts_for_model();
                let owner = waiting.page_owner(&params.page_id);
                let armed = owner
                    .as_ref()
                    .ok_or_else(|| sessions::page_closed(&params.page_id))
                    .and_then(|owner| {
                        let pattern = params.url.as_ref().map(pattern_of).transpose()?;
                        let deadline = owner.wait_deadline(params.timeout)?;
                        Ok(owner.wait_for_request_finished(
                            pattern,
                            context.form(),
                            deadline,
                            for_model,
                        ))
                    });
                let pages = finishing.clone();
                in_call(
                    (PAGE_WAIT_FOR_REQUEST_FINISHED.name, context.form()),
                    async move {
                        let armed = armed?;
                        if let Some(owner) = owner {
                            owner.ensure_fetch().await?;
                        }
                        pages.waited(&params.page_id, armed, &context).await
                    },
                )
            },
        ))
        .with_handler(Handler::new(
            &RESPONSE_BODY,
            move |params: ResponseBodyParams, context: CallContext| {
                let read = reading
                    .page_owner(&params.page_id)
                    .ok_or_else(|| sessions::page_closed(&params.page_id))
                    .and_then(|owner| {
                        let deadline = owner.wait_deadline(params.timeout)?;
                        Ok((owner, deadline))
                    });
                let (form, pages) = (context.form(), reading_pages.clone());
                let for_model = context.acts_for_model();
                // A body the engine kept reads from the Run's folder, even on
                // a crashed page (ADR 0085); any other read is a call on the
                // page, as its waits are: a page that ends under it raises
                // what ended it. A Client acting for a model still waits until
                // any Human pause on the page ends (ADR 0092).
                async move {
                    let (owner, deadline) = read?;
                    if !for_model && let Some(kept) = owner.kept_response_body(&params.request_id) {
                        return kept;
                    }
                    let body = Box::pin(async move {
                        if let Some(kept) = owner.kept_response_body(&params.request_id) {
                            return kept;
                        }
                        owner
                            .read_response_body(&params.request_id, form, deadline)
                            .await
                    });
                    pages.waited(&params.page_id, body, &context).await
                }
            },
        ))
}

/// Adds the handlers of `run.new_session`, `session.new_page`,
/// `session.close`, `session.pages`, `session.on` and `page.close`.
fn with_session_handlers(
    contribution: Contribution,
    sessions: &Sessions,
    code_sources: &CodeSources,
    remote: &Arc<RemoteSessions>,
) -> Contribution {
    let (opening, paging, closing) = (sessions.clone(), sessions.clone(), sessions.clone());
    let paging_sources = code_sources.clone();
    let opening_remote = Arc::clone(remote);
    let (listing, listening, closing_page) = (sessions.clone(), sessions.clone(), sessions.clone());
    contribution
        .with_handler(Handler::new(
            &SESSION_PAGES,
            move |params: SessionParams, context: CallContext| {
                let sessions = listing.clone();
                async move { sessions.pages(&params.session_id, &context).await }
            },
        ))
        .with_handler(Handler::new(
            &SESSION_ON,
            move |params: SessionOnParams, context: CallContext| {
                let sessions = listening.clone();
                // Counted when the call arrives, so no page opened meanwhile
                // is missed.
                let listener = match params.event {
                    SessionEventName::Page => sessions.listen_for_pages(&params.session_id),
                };
                async move {
                    sessions
                        .listen_to_pages(&params.session_id, listener, &context)
                        .await
                }
            },
        ))
        .with_handler(Handler::new(
            &session_pages::PAGE_CLOSE,
            move |params: PageCloseParams, _context: CallContext| {
                let sessions = closing_page.clone();
                async move {
                    sessions
                        .close_page(&params.page_id, params.run_before_unload.unwrap_or(false))
                        .await?;
                    Ok::<PageClosed, CallError>(PageClosed {})
                }
            },
        ))
        .with_handler(Handler::new(
            &RUN_NEW_SESSION,
            move |params: NewSessionParams, context: CallContext| {
                let sessions = opening.clone();
                let remote = Arc::clone(&opening_remote);
                async move {
                    if let Some(opened) = browser_host::maybe_open_remote(
                        &remote,
                        &RUN_NEW_SESSION,
                        &params,
                        params.run_id.clone(),
                        &context,
                    )
                    .await?
                    {
                        return serde_json::from_value::<SessionOpened>(opened).map_err(|error| {
                            CallError::protocol(ProtocolFailure::InternalError, error.to_string())
                        });
                    }
                    sessions.new_session(params, &context).await
                }
            },
        ))
        .with_handler(Handler::new(
            &SESSION_NEW_PAGE,
            move |params: NewSessionPageParams, context: CallContext| {
                let sessions = paging.clone();
                let code_sources = paging_sources.clone();
                async move {
                    let opened = Box::pin(sessions.new_page(
                        &params.session_id,
                        &params.settings,
                        &HeldPlace::default(),
                        PageOpening::from_attempt(params.attempt.as_ref()),
                        &context,
                    ))
                    .await?;
                    if let Ok(page) = sessions.page(&opened.page_id).await
                        && let Some(settings) = page.run.identity.settings()
                    {
                        code_sources
                            .ensure_webhooks(&page.run.engine, settings.resolved())
                            .await;
                    }
                    Ok(opened)
                }
            },
        ))
        .with_handler(Handler::new(
            &SESSION_CLOSE,
            move |params: SessionParams, context: CallContext| {
                let sessions = closing.clone();
                async move {
                    sessions.close(&params.session_id, &context).await?;
                    Ok::<SessionClosed, CallError>(SessionClosed {})
                }
            },
        ))
}

fn with_save_identity_handler(contribution: Contribution, sessions: &Sessions) -> Contribution {
    let saving = sessions.clone();
    let controlling = sessions.clone();
    contribution
        .with_handler(Handler::new(
            &goodfetch_protocol::page::session::SESSION_SAVE_IDENTITY,
            move |params: goodfetch_protocol::page::session::SaveIdentityParams,
                  context: CallContext| {
                let sessions = saving.clone();
                async move {
                    sessions
                        .save_identity(&params.session_id, &params.name, &context)
                        .await
                }
            },
        ))
        .with_handler(Handler::new(
            &SESSION_FOCUS_WINDOW,
            move |params: SessionParams, context: CallContext| {
                let sessions = controlling.clone();
                async move { sessions.focus_window(&params.session_id, &context).await }
            },
        ))
}

/// Adds the handlers of `page.route` and `session.route`, each arming its
/// route when its call arrives, and of the answers to their requests, each
/// delivered when its call arrives.
fn with_route_handlers(
    contribution: Contribution,
    (interception, sessions): (&Interception, &Sessions),
) -> Contribution {
    let (route_sessions, sessions) = (sessions.clone(), sessions.clone());
    let contribution = contribution
        .with_handler(Handler::new(
            &PAGE_ROUTE,
            move |params: PageRouteParams, context: CallContext| {
                let owner = route_sessions.page_owner(&params.page_id);
                let armed = owner.as_ref().map_or_else(
                    || Err(sessions::page_closed(&params.page_id)),
                    |owner| owner.arm_route(&params.url, context.client(), &context.id()),
                );
                async move {
                    let armed = armed?;
                    if let Some(owner) = owner {
                        owner.ensure_fetch().await?;
                    }
                    armed.ended().await
                }
            },
        ))
        .with_handler(Handler::new(
            &SESSION_ROUTE,
            move |params: SessionRouteParams, context: CallContext| {
                let session = sessions.interception_of(&params.session_id);
                let armed = session.as_ref().map_or_else(
                    |error| Err(error.clone()),
                    |session| {
                        Interception::arm(
                            Scope::Session(session),
                            &params.url,
                            context.client(),
                            &context.id(),
                        )
                    },
                );
                async move {
                    let armed = armed?;
                    if let Ok(session) = session {
                        session.ensure_fetch_all().await?;
                    }
                    armed.ended().await
                }
            },
        ));
    with_route_answer_handlers(contribution, interception)
}

fn with_route_answer_handlers(
    contribution: Contribution,
    interception: &Interception,
) -> Contribution {
    let (continuing, falling_back, fulfilling, aborting, fetching) = (
        interception.clone(),
        interception.clone(),
        interception.clone(),
        interception.clone(),
        interception.clone(),
    );
    contribution
        .with_handler(Handler::new(
            &ROUTE_CONTINUE,
            move |params: RouteOverridesParams, _context: CallContext| {
                let route_id = params.route_id.clone();
                let replied = headers_sent(params.headers.as_ref()).and_then(|()| {
                    continuing.answer(&route_id, Answer::Continue(overrides(params)))
                });
                async move { answered(replied?.await) }
            },
        ))
        .with_handler(Handler::new(
            &ROUTE_FALLBACK,
            move |params: RouteOverridesParams, _context: CallContext| {
                let route_id = params.route_id.clone();
                let replied = headers_sent(params.headers.as_ref()).and_then(|()| {
                    falling_back.answer(&route_id, Answer::Fallback(overrides(params)))
                });
                async move { answered(replied?.await) }
            },
        ))
        .with_handler(Handler::new(
            &ROUTE_FULFILL,
            move |params: RouteFulfillParams, _context: CallContext| {
                let route_id = params.route_id.clone();
                let replied = fulfillment(params).and_then(|fulfillment| {
                    fulfilling.answer(&route_id, Answer::Fulfill(fulfillment))
                });
                async move { answered(replied?.await) }
            },
        ))
        .with_handler(Handler::new(
            &ROUTE_ABORT,
            move |params: RouteAbortParams, _context: CallContext| {
                let replied = aborting.answer(
                    &params.route_id,
                    Answer::Abort(params.error_code.unwrap_or_default()),
                );
                async move { answered(replied?.await) }
            },
        ))
        .with_handler(Handler::new(
            &ROUTE_FETCH,
            move |params: RouteOverridesParams, _context: CallContext| {
                let route_id = params.route_id.clone();
                let replied = headers_sent(params.headers.as_ref())
                    .and_then(|()| fetching.answer(&route_id, Answer::Fetch(overrides(params))));
                async move {
                    match replied?.await? {
                        Reply::Fetched(fetched) => Ok::<RouteFetched, CallError>(fetched),
                        Reply::Answered => Err(CallError::protocol(
                            ProtocolFailure::InternalError,
                            "the pipeline answered a fetch with no response",
                        )),
                    }
                }
            },
        ))
}

/// Adds the handlers of `page.on_dialog`, arming its handler on its page's
/// owner when its call arrives, and of the answers to its dialogs, each
/// delivered when its call arrives.
fn with_dialog_handlers(
    contribution: Contribution,
    (dialogs, sessions): (&Dialogs, &Sessions),
) -> Contribution {
    let (arming, accepting, dismissing) = (sessions.clone(), dialogs.clone(), dialogs.clone());
    contribution
        .with_handler(Handler::new(
            &PAGE_ON_DIALOG,
            move |params: PageOnDialogParams, context: CallContext| {
                let armed = arming
                    .page_owner(&params.page_id)
                    .ok_or_else(|| sessions::page_closed(&params.page_id))
                    .and_then(|owner| owner.arm_dialog(context.client(), &context.id()));
                async move { armed?.ended().await }
            },
        ))
        .with_handler(Handler::new(
            &DIALOG_ACCEPT,
            move |params: DialogAcceptParams, _context: CallContext| {
                let replied = accepting.answer(
                    &params.dialog_id,
                    dialogs::Answer::Accept(params.prompt_text),
                );
                async move {
                    replied?.await?;
                    Ok::<DialogAnswered, CallError>(DialogAnswered {})
                }
            },
        ))
        .with_handler(Handler::new(
            &DIALOG_DISMISS,
            move |params: DialogDismissParams, _context: CallContext| {
                let replied = dismissing.answer(&params.dialog_id, dialogs::Answer::Dismiss);
                async move {
                    replied?.await?;
                    Ok::<DialogAnswered, CallError>(DialogAnswered {})
                }
            },
        ))
}

/// The overrides `params` names.
fn overrides(params: RouteOverridesParams) -> Overrides {
    Overrides {
        url: params.url,
        method: params.method,
        headers: params.headers.map(|headers| headers.into_iter().collect()),
        secret_headers: params.secret_headers,
        post_data: params.post_data,
    }
}

/// The response `params` names: 200 and an empty body unless it says
/// otherwise, its `content_type` over its headers' own.
///
/// # Errors
///
/// `header_value_invalid` for a header value, its `content_type`'s
/// included, holding a CR, an LF or a NUL.
fn fulfillment(params: RouteFulfillParams) -> Result<Fulfillment, CallError> {
    let mut headers: BTreeMap<String, String> = params
        .headers
        .unwrap_or_default()
        .into_iter()
        .filter(|(name, _)| {
            params.content_type.is_none() || !name.eq_ignore_ascii_case("content-type")
        })
        .collect();
    if let Some(content_type) = params.content_type {
        headers.insert("content-type".to_owned(), content_type);
    }
    headers_sent(Some(&headers))?;
    Ok(Fulfillment {
        status: params.status.unwrap_or(200),
        headers,
        body: params.body.unwrap_or_default(),
    })
}

/// What an answer to a route answers once the pipeline acted on it.
fn answered(reply: Result<Reply, CallError>) -> Result<RouteAnswered, CallError> {
    reply.map(|_| RouteAnswered {})
}

/// Opens a page in the Run's default Session, routing to a Browser host when
/// `browser.host` is configured on the Run.
async fn open_default_page(
    pages: Pages,
    params: NewPageParams,
    context: CallContext,
) -> Result<PageOpened, CallError> {
    if let Some(opened) = Box::pin(browser_host::maybe_open_remote(
        &pages.remote,
        &RUN_NEW_PAGE,
        &params,
        params.run_id.clone(),
        &context,
    ))
    .await?
    {
        return serde_json::from_value::<PageOpened>(opened).map_err(|error| {
            CallError::protocol(ProtocolFailure::InternalError, error.to_string())
        });
    }
    let opened = Box::pin(pages.sessions.new_default_page(
        &params.run_id,
        &params.settings,
        params.attempt.as_ref(),
        &context,
    ))
    .await?;
    if let Ok(page) = pages.sessions.page(&opened.page_id).await
        && let Some(settings) = page.run.identity.settings()
    {
        pages
            .code_sources
            .ensure_webhooks(&page.run.engine, settings.resolved())
            .await;
    }
    Ok(opened)
}

/// Adds the handlers of `run.new_page` and the navigations.
fn with_page_handlers(contribution: Contribution, pages: &Pages) -> Contribution {
    let (opening, going, reloading, going_back, going_forward) = (
        pages.clone(),
        pages.clone(),
        pages.clone(),
        pages.clone(),
        pages.clone(),
    );
    contribution
        .with_handler(Handler::new(
            &RUN_NEW_PAGE,
            move |params: NewPageParams, context: CallContext| {
                // Boxed: a page's opening, its browser's launch included, is
                // past clippy's large-future size on Windows.
                Box::pin(open_default_page(opening.clone(), params, context))
            },
        ))
        .with_handler(Handler::new(
            &PAGE_GOTO,
            move |params: GotoParams, context: CallContext| {
                let pages = going.clone();
                async move {
                    pages
                        .navigate(
                            &params.page_id,
                            Destination::Url(&params.url),
                            Navigating::Program,
                            params.wait_until.unwrap_or_default(),
                            params.timeout,
                            Charge::OneRequest,
                            &context,
                        )
                        .await
                }
            },
        ))
        .with_handler(Handler::new(
            &PAGE_RELOAD,
            move |params: PageParams, context: CallContext| {
                let pages = reloading.clone();
                async move {
                    pages
                        .navigate(
                            &params.page_id,
                            Destination::Reload,
                            Navigating::Program,
                            WaitUntil::Load,
                            params.timeout,
                            Charge::Nothing,
                            &context,
                        )
                        .await
                }
            },
        ))
        .with_handler(Handler::new(
            &PAGE_GO_BACK,
            move |params: PageParams, context: CallContext| {
                let pages = going_back.clone();
                async move {
                    pages
                        .navigate(
                            &params.page_id,
                            Destination::Back,
                            Navigating::Program,
                            WaitUntil::Load,
                            params.timeout,
                            Charge::Nothing,
                            &context,
                        )
                        .await
                }
            },
        ))
        .with_handler(Handler::new(
            &PAGE_GO_FORWARD,
            move |params: PageParams, context: CallContext| {
                let pages = going_forward.clone();
                async move {
                    pages
                        .navigate(
                            &params.page_id,
                            Destination::Forward,
                            Navigating::Program,
                            WaitUntil::Load,
                            params.timeout,
                            Charge::Nothing,
                            &context,
                        )
                        .await
                }
            },
        ))
}

/// Adds the handlers of the page's reads, `page.content`, `page.formats`,
/// `page.read`, `page.locate_text`, and `page.suggest_related`.
fn with_page_read_handlers(contribution: Contribution, pages: &Pages) -> Contribution {
    let (content, formatting, reading, locating, suggesting) = (
        pages.clone(),
        pages.clone(),
        pages.clone(),
        pages.clone(),
        pages.clone(),
    );
    contribution
        .with_handler(Handler::new(
            &PAGE_CONTENT,
            move |params: PageContentParams, context: CallContext| {
                let pages = content.clone();
                async move { pages.content(params, Some(&context)).await }
            },
        ))
        .with_handler(Handler::new(
            &PAGE_FORMATS,
            move |params: FormatsParams, context: CallContext| {
                let pages = formatting.clone();
                async move { pages.formats(params, Some(&context)).await }
            },
        ))
        .with_handler(Handler::new(
            &PAGE_READ,
            move |params: PageReadParams, context: CallContext| {
                let pages = reading.clone();
                async move { pages.read_fields(params, &context).await }
            },
        ))
        .with_handler(Handler::new(
            &PAGE_LOCATE_TEXT,
            move |params: LocateTextParams, context: CallContext| {
                let pages = locating.clone();
                async move { selectors::locate_text(&pages, params, &context).await }
            },
        ))
        .with_handler(Handler::new(
            &PAGE_SUGGEST_RELATED,
            move |params: SuggestRelatedParams, context: CallContext| {
                let pages = suggesting.clone();
                async move { selectors::suggest_related(&pages, params, &context).await }
            },
        ))
}
