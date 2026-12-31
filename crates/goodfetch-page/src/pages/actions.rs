//! Locator actions, form filling, `page.request`, `page.evaluate`, and
//! `page.add_init_script` operations on [`Pages`] (ADR 0085, ADR 0092).

use std::collections::BTreeMap;

use goodfetch_engine::hostile_input::check_headers;
use goodfetch_engine::response_limits::Limits;
use goodfetch_engine::settings::SettingsError;
use goodfetch_engine::settings_error::settings_error;
use goodfetch_engine::{CallContext, CallError, named};
use goodfetch_protocol::connection::Form;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::functions::{
    AddInitScriptParams, Evaluated, InitScriptEnded, LOCATOR_EVALUATE_ALL, PAGE_ADD_INIT_SCRIPT,
    World,
};
use goodfetch_protocol::page::request::{MAX_REDIRECTS, PAGE_REQUEST, PageRequestParams};
use goodfetch_protocol::page::{
    ACTION_FORCE, Acted, FillParams, LOCATOR_FILL, Locator, LocatorBool, PageId, PageResponse,
};
use goodfetch_protocol::settings::{
    SETTING_INVALID, SettingInvalidDetails, SettingLimit, SettingsLayer,
};
use serde_json::Value;

use super::{Pages, gesture};
use crate::browser_fetch;
use crate::cdp::CdpPage;
use crate::guard::{self, Action};
use crate::init_scripts::Pending;
use crate::page_events::Requested;
use crate::page_functions::{self, Injection};
use crate::placeholders::Placeholders;
use crate::sessions::{EngineWork, OpenPage, PageEvent};
use crate::trace;

/// The count of redirects `page.request` follows, `max_redirects` or its
/// default; `setting_invalid` above the browser-fetch tier's count, its
/// parameter spelled in its Client's form (ADRs 0099 and 0118).
pub(super) fn redirect_count(max_redirects: Option<u32>) -> Result<u32, CallError> {
    let count = max_redirects.unwrap_or(MAX_REDIRECTS);
    if count <= MAX_REDIRECTS {
        return Ok(count);
    }
    Err(CallError::new(
        &SETTING_INVALID,
        format!(
            "`{}` is {count}, above {MAX_REDIRECTS}: the browser-fetch tier that sends `page.request` follows at most {MAX_REDIRECTS} redirects",
            named::parameter(MAX_REDIRECTS_PARAMETER)
        ),
        &SettingInvalidDetails {
            key: MAX_REDIRECTS_PARAMETER.to_owned(),
            layer: Some(SettingsLayer::Run),
            reason: format!(
                "{count} is above {MAX_REDIRECTS}, the most redirects a request follows"
            ),
            limit: None,
            fix: None,
        },
    ))
}

/// `page.request`'s parameter that counts its redirects, by its canonical
/// name.
pub(super) const MAX_REDIRECTS_PARAMETER: &str = "max_redirects";

/// Refuses `headers`, which a call would have the browser send, when a
/// value holds a CR, an LF or a NUL: `header_value_invalid`, before
/// anything reaches CDP (ADR 0067).
pub(super) fn headers_sent(headers: Option<&BTreeMap<String, String>>) -> Result<(), CallError> {
    check_headers(
        headers
            .into_iter()
            .flatten()
            .map(|(name, value)| (name.as_str(), value.as_str())),
    )
    .map_err(|refused| refused.error())
}

impl Pages {
    /// Answers a non-waiting strict question (`locator.is_visible`,
    /// `locator.is_hidden`) in one page read, never taking a Gesture turn and
    /// raising `target_not_unique` immediately on more than one match (ADR 0085).
    #[tracing::instrument(name = "page", level = "debug", skip_all, fields(page_id = %locator.page_id.0, operation = operation, run_id = tracing::field::Empty))]
    pub(super) async fn ask(
        &self,
        operation: &'static str,
        locator: Locator,
        question: guard::Question,
        context: &CallContext,
    ) -> Result<LocatorBool, CallError> {
        let (page, _) = self
            .open(&locator.page_id, |_| Ok(None), Some(context))
            .await?;
        tracing::Span::current().record("run_id", page.run.identity.id().as_str());
        let value = page
            .life
            .call(
                PageEvent::read(context.acts_for_model()),
                guard::ask(
                    &page.owner,
                    operation,
                    crate::locator::LocatorRef::of(&locator),
                    &page.test_id_attribute,
                    context.form(),
                    question,
                ),
            )
            .await?;
        Ok(LocatorBool { value })
    }

    /// Counts the elements matching `locator` in one page read without waiting
    /// or taking a Gesture turn, never raising `target_not_unique` (ADR 0085).
    #[tracing::instrument(name = "page", level = "debug", skip_all, fields(page_id = %locator.page_id.0, operation = operation, run_id = tracing::field::Empty))]
    pub(super) async fn count(
        &self,
        operation: &'static str,
        locator: Locator,
        context: &CallContext,
    ) -> Result<goodfetch_protocol::page::waits::Counted, CallError> {
        let (page, _) = self
            .open(&locator.page_id, |_| Ok(None), Some(context))
            .await?;
        tracing::Span::current().record("run_id", page.run.identity.id().as_str());
        let count = page
            .life
            .call(
                PageEvent::read(context.acts_for_model()),
                guard::count(
                    &page.owner,
                    operation,
                    crate::locator::LocatorRef::of(&locator),
                    &page.test_id_attribute,
                ),
            )
            .await?;
        Ok(goodfetch_protocol::page::waits::Counted { count })
    }

    /// Fills `params.locator` with either a literal `value` or a bound
    /// `secret` placeholder (ADR 0092, ticket #733). Literal strings such as
    /// `"%PATH%"` are typed verbatim; Secret placeholders are always passed
    /// through the typed `secret` field.
    pub(super) async fn fill(
        &self,
        params: FillParams,
        context: &CallContext,
    ) -> Result<Acted, CallError> {
        let placeholder = if let Some(secret) = params.secret {
            if !params.value.is_empty() {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    "pass either `value` or `secret` to `locator.fill`, not both",
                ));
            }
            Some(secret)
        } else {
            None
        };
        let action = if let Some(placeholder) = placeholder {
            let (page, _) = self
                .open(
                    &params.locator.page_id,
                    |page| Ok(Some(page.driver.action_deadline().clone())),
                    Some(context),
                )
                .await?;
            self.bound_secret(&page, &placeholder)
                .map(|secret| Action::FillSecret(Box::new(secret)))
        } else {
            Ok(Action::Fill(params.value))
        };
        self.act(
            LOCATOR_FILL.name,
            params.locator,
            action,
            params.force,
            context,
        )
        .await
    }

    /// Binds one Secret placeholder for typing into a form field on `page`,
    /// through `page`'s Session's settings beneath its Run's.
    pub(super) fn bound_secret(
        &self,
        page: &OpenPage,
        placeholder: &str,
    ) -> Result<crate::placeholders::BoundSecret, CallError> {
        let settings = self.session_settings(page)?;
        crate::placeholders::BoundSecret::bind(
            crate::placeholders::BindRun {
                run: &page.run.identity,
                engine: &page.run.engine,
                keys: &page.run.keys,
            },
            settings.as_ref(),
            placeholder,
            &self.code_sources,
        )
    }

    /// Performs `action` on the element `locator` matches, through the
    /// guard, returning [`Acted`].
    pub(super) async fn act(
        &self,
        operation: &'static str,
        locator: Locator,
        action: Result<Action, CallError>,
        force: Option<bool>,
        context: &CallContext,
    ) -> Result<Acted, CallError> {
        let _ = self
            .act_outcome(operation, locator, action, force, context)
            .await?;
        Ok(Acted {})
    }

    /// Performs `action` on the element `locator` matches, through the
    /// guard; `action` is the params' own failure when they name none.
    /// Marks Provenance unguarded when `force` (or `action.force`) is on
    /// (ADRs 0023 and 0085).
    #[tracing::instrument(name = "page", level = "debug", skip_all, fields(page_id = %locator.page_id.0, operation = operation, run_id = tracing::field::Empty))]
    pub(super) async fn act_outcome(
        &self,
        operation: &'static str,
        locator: Locator,
        action: Result<Action, CallError>,
        force: Option<bool>,
        context: &CallContext,
    ) -> Result<guard::Acted, CallError> {
        let action = action?;
        let (page, spent) = self
            .open(
                &locator.page_id,
                |page| Ok(Some(page.driver.action_deadline().clone())),
                Some(context),
            )
            .await?;
        tracing::Span::current().record("run_id", page.run.identity.id().as_str());
        let forced = if action.supports_force() {
            resolve_call_force(&page, force, context)?
        } else {
            false
        };
        let entry = forced.then(|| {
            serde_json::json!({
                "action": "forced_action",
                "operation": operation,
                "page_id": locator.page_id,
                "session_id": page.session,
                "unguarded": true,
            })
        });
        let in_flight_gesture = page.owner.enter_in_flight_gesture();
        let (outcome, forced_guard) = Box::pin(guard::track_forced_dispatch(
            forced,
            gesture(
                &page,
                operation,
                &locator,
                action,
                forced,
                spent,
                context.form(),
            ),
            || {
                if let Some(entry) = entry.clone() {
                    let trace = page.run.trace.clone();
                    page.run.identity.spawn(async move {
                        trace::provenance(&trace, entry).await;
                    });
                }
            },
        ))
        .await;
        drop(in_flight_gesture);
        if let Some(entry) = entry.as_ref()
            && (outcome.is_ok() || forced_guard.dispatched())
        {
            forced_guard.mark_dispatched();
            trace::provenance(&page.run.trace, entry.clone()).await;
        }
        forced_guard.disarm();
        let outcome = outcome?;
        if let Some(pending) = outcome.needs_human_pause.clone() {
            let pause_params = goodfetch_protocol::page::pause::PagePauseParams {
                page_id: locator.page_id.clone(),
                reason: Some(pending.reason),
                until: None,
                timeout: None,
            };
            if let Err(error) = Box::pin(self.pause_with_origin(
                pause_params,
                context.form(),
                goodfetch_protocol::run::PauseOrigin::Engine {
                    step: goodfetch_protocol::run::EngineStep::LoginRecovery,
                },
            ))
            .await
            {
                if error.code() == goodfetch_protocol::connection::DEADLINE_EXCEEDED.name {
                    return Err(crate::code_sources::code_source_unavailable(
                        &pending.placeholder,
                        &pending.source_name,
                        pending.provider,
                        goodfetch_protocol::secrets::SecretFailure::NoCode,
                        format!(
                            "Human pause for `{}` expired without a code: {}",
                            pending.placeholder,
                            error.message()
                        ),
                    ));
                }
                return Err(error);
            }
        }
        if outcome.password_filled {
            page.page_check.login.note_password_filled();
        }
        self.sessions
            .persist_page_state(
                &page,
                crate::sessions::PersistContext::after_input(operation),
            )
            .await?;
        Ok(outcome)
    }

    /// Sends the request `params` names from its page's Session, through
    /// the browser-fetch tier, from a page of the Session the engine opens
    /// for it and closes after it, and answers its response, whose body the
    /// page's events keep, whole or as cut, for `response.body`.
    #[tracing::instrument(name = "page", level = "debug", skip_all, fields(page_id = %params.page_id.0, operation = PAGE_REQUEST.name, run_id = tracing::field::Empty, url.origin = goodfetch_engine::log::origin(&params.url)))]
    pub(super) async fn request(
        &self,
        params: PageRequestParams,
        context: &CallContext,
    ) -> Result<PageResponse, CallError> {
        let max_redirects = redirect_count(params.max_redirects)?;
        headers_sent(params.headers.as_ref())?;
        let (page, spent) = self
            .open(
                &params.page_id,
                |page| page.driver.navigation_deadline(None),
                Some(context),
            )
            .await?;
        tracing::Span::current().record("run_id", page.run.identity.id().as_str());
        let steps = page.owner.engine_requests()?;
        let limits = Limits::of_run(page.run.identity.settings());
        let placeholders = self.placeholders(&page, &params)?;
        if let Some(placeholders) = &placeholders {
            placeholders.admit_driver(&page.driver, &params.url, params.post_data.is_some())?;
        }
        let observer = page.owner.response_observer();
        let request = browser_fetch::Request {
            url: &params.url,
            method: params.method.as_deref(),
            headers: params.headers.as_ref(),
            post_data: params.post_data.as_deref(),
            max_redirects,
            option: MAX_REDIRECTS_PARAMETER,
            limits,
            read: browser_fetch::BodyRead::Whole,
            placeholders: placeholders.as_ref(),
            observer: observer.as_ref(),
        };
        page.sending(PAGE_REQUEST.name).await?;
        if context.acts_for_model() {
            page.life
                .call(PageEvent::ModelRead, async { Ok(()) })
                .await?;
        }
        // A cancelled call closes the engine's page as it drops.
        // A command its lease check withheld ends the page (P31).
        let mut engine_page = self
            .sessions
            .engine_page(&page.session, &page.driver.value(), EngineWork::Request)
            .await
            .map_err(|error| page.life.withheld(error))?;
        let (driver, document_continued) = engine_page.fetch_parts();
        let fetched = browser_fetch::send(
            &driver.having_spent(spent),
            document_continued,
            &steps,
            &request,
        )
        .await;
        engine_page.close().await;
        let fetched = fetched.map_err(|error| page.life.withheld(error))?;
        // A page a program opened records what the response's robots.txt
        // says, beside the call, never before it (ADR 0086).
        self.sessions
            .read_robots_txt_for_response(&page, steps, &fetched.response.url);
        let kept = match fetched.body {
            browser_fetch::Body::Whole(bytes) => {
                let content_type = fetched
                    .response
                    .headers
                    .get("content-type")
                    .map(String::as_str);
                let handle = page
                    .run
                    .files
                    .store_body(
                        bytes.into(),
                        goodfetch_engine::run_files::BodyEncodingHint::content_type(content_type),
                    )
                    .await
                    .map_err(|error| {
                        CallError::protocol(
                            ProtocolFailure::InternalError,
                            format!(
                                "the response's body was not kept in the Run's folder: {error}"
                            ),
                        )
                    })?;
                Requested::Whole(handle)
            }
            browser_fetch::Body::Cut { received, expected } => Requested::Cut {
                url: fetched.response.url.clone(),
                received,
                expected,
            },
        };
        page.owner
            .keep_requested_body(fetched.response.request_id.clone(), kept);
        self.sessions
            .persist_page_state(
                &page,
                crate::sessions::PersistContext::after_input(PAGE_REQUEST.name),
            )
            .await?;
        Ok(fetched.response)
    }

    /// The Secret placeholders `params` carries, bound through `page`'s
    /// Session's settings beneath its Run's (ADR 0092); none, and no
    /// settings read, when it carries none.
    fn placeholders(
        &self,
        page: &OpenPage,
        params: &PageRequestParams,
    ) -> Result<Option<Placeholders>, CallError> {
        if params.secret_headers.is_none() && params.json_secrets.is_none() {
            return Ok(None);
        }
        let settings = self.session_settings(page)?;
        Placeholders::bind(
            (&page.run.identity, &page.run.keys),
            settings.as_ref(),
            params,
        )
    }

    /// Runs `prepared` for `locator.evaluate_all`: in the main frame when
    /// `locator.frames` is empty, or in the resolved child frame when
    /// frame-scoped (ADR 0085).
    #[tracing::instrument(name = "page", level = "debug", skip_all, fields(page_id = %locator.page_id.0, operation = LOCATOR_EVALUATE_ALL.name, run_id = tracing::field::Empty))]
    pub(super) async fn evaluate_locator(
        &self,
        locator: &Locator,
        function: &str,
        arg: Option<&Value>,
        prepared: &page_functions::Prepared,
        context: &CallContext,
    ) -> Result<Evaluated, CallError> {
        let operation = LOCATOR_EVALUATE_ALL.name;
        if locator.frames.is_empty() {
            return self
                .evaluate(
                    &locator.page_id,
                    prepared,
                    (Injection::EvaluateAll, operation),
                    context,
                )
                .await;
        }
        let form = context.form();
        let (page, _) = self
            .open(
                &locator.page_id,
                |page| Ok(Some(page.driver.action_deadline().clone())),
                Some(context),
            )
            .await?;
        tracing::Span::current().record("run_id", page.run.identity.id().as_str());
        if prepared.world() == World::Main {
            page.injections
                .mark(
                    &page.run.trace,
                    &page.session,
                    &locator.page_id,
                    Injection::EvaluateAll,
                )
                .await;
        }
        page.sending(operation).await?;
        let locator_ref = crate::locator::LocatorRef::of(locator);
        let returns = page
            .life
            .call(
                PageEvent::read(context.acts_for_model()),
                Box::pin(evaluate_locator_in_frames(
                    &page,
                    locator_ref,
                    function,
                    arg,
                    prepared,
                    (operation, form),
                )),
            )
            .await?;
        self.sessions
            .persist_page_state(
                &page,
                crate::sessions::PersistContext::after_input(operation),
            )
            .await?;
        page_functions::answered(returns, (form, operation))
    }

    /// Runs `prepared`, a page function's call as `page_functions` built
    /// it, on the page `page_id`, for the operation `operation`,
    /// and answers its JSON; a main-world call marks the Session in
    /// Provenance as `injection`. Its errors are spelled in `form`.
    #[tracing::instrument(name = "page", level = "debug", skip_all, fields(page_id = %page_id.0, operation = operation, run_id = tracing::field::Empty))]
    pub(super) async fn evaluate(
        &self,
        page_id: &PageId,
        prepared: &page_functions::Prepared,
        (injection, operation): (Injection, &'static str),
        context: &CallContext,
    ) -> Result<Evaluated, CallError> {
        let form = context.form();
        let (page, _) = self
            .open(
                page_id,
                |page| Ok(Some(page.driver.action_deadline().clone())),
                Some(context),
            )
            .await?;
        tracing::Span::current().record("run_id", page.run.identity.id().as_str());
        if prepared.world() == World::Main {
            page.injections
                .mark(&page.run.trace, &page.session, page_id, injection)
                .await;
        }
        page.sending(operation).await?;
        let returns = page
            .life
            .call(PageEvent::read(context.acts_for_model()), async {
                page.owner
                    .reads()
                    .await?
                    .evaluate(prepared, operation)
                    .await
            })
            .await?;
        self.sessions
            .persist_page_state(
                &page,
                crate::sessions::PersistContext::after_input(operation),
            )
            .await?;
        page_functions::answered(returns, (form, operation))
    }

    /// Registers the init script `params` names on its page, `pending`
    /// until it is (counted from now when its page was not open as the call
    /// arrived), and marks the Session in Provenance; answers once the page
    /// ended, or once its request part was replaced, which removed the
    /// script (ADR 0146), and removes the script when the call is dropped
    /// before.
    #[tracing::instrument(name = "page", level = "debug", skip_all, fields(page_id = %params.page_id.0, operation = PAGE_ADD_INIT_SCRIPT.name, run_id = tracing::field::Empty))]
    pub(super) async fn add_init_script(
        &self,
        params: AddInitScriptParams,
        pending: Option<Pending>,
        context: &CallContext,
    ) -> Result<InitScriptEnded, CallError> {
        let source = page_functions::init_script(&params.function, params.arg.as_ref())?;
        let page = self.opened(&params.page_id, Some(context)).await?;
        tracing::Span::current().record("run_id", page.run.identity.id().as_str());
        page.sending(PAGE_ADD_INIT_SCRIPT.name).await?;
        let pending = pending.unwrap_or_else(|| page.owner.begin_init_script());
        let registering = page
            .owner
            .register_init_script(source, pending, &params.page_id);
        let registered = page
            .life
            .call(PageEvent::read(context.acts_for_model()), registering)
            .await?;
        page.injections
            .mark(
                &page.run.trace,
                &page.session,
                &params.page_id,
                Injection::InitScript,
            )
            .await;
        let life = page.life.clone();
        drop(page);
        let request_ended = registered.request_ended();
        tokio::select! {
            () = life.terminal() => registered.ended(),
            // The replacement of the page's request part removed the script.
            () = request_ended => {}
        }
        Ok(InitScriptEnded {})
    }
}

/// Resolves whether a locator action runs under `force` (`action.force`, ADRs
/// 0023, 0083 and 0085), enforcing any lower-layer lock and preventing a Client
/// acting for a model from weakening `action.force` to `true` via a per-call
/// override when the page's resolved layers keep it `false`.
pub(super) fn check_call_force(
    effective: Option<&goodfetch_engine::settings::Effective>,
    page_action_force: bool,
    force: Option<bool>,
    for_model: bool,
) -> Result<bool, SettingsError> {
    let Some(requested) = force else {
        return Ok(page_action_force);
    };
    if let Some(effective) = effective
        && let Some(layer) = effective.locked_by
        && Value::Bool(requested) != effective.value
    {
        let limit = SettingLimit {
            key: ACTION_FORCE.name.to_owned(),
            value: effective.value.clone(),
            layer,
            origin: None,
        };
        return Err(SettingsError::Locked {
            key: ACTION_FORCE.name.to_owned(),
            layer: SettingsLayer::Run,
            fix: format!(
                "leave `force` out of the call: the `{}` layer locks `{}` to {} for the Run",
                layer.as_str(),
                ACTION_FORCE.name,
                effective.value,
            ),
            limit,
        });
    }
    if requested && for_model && !page_action_force {
        let limit = SettingLimit {
            key: ACTION_FORCE.name.to_owned(),
            value: Value::Bool(page_action_force),
            layer: effective.map_or(SettingsLayer::Default, |eff| eff.layer),
            origin: effective.and_then(|eff| eff.origin),
        };
        return Err(SettingsError::Locked {
            key: ACTION_FORCE.name.to_owned(),
            layer: SettingsLayer::Run,
            fix: format!(
                "a Client acting for a model never sets `{}` to true via per-call `force`, which weakens the run, unless the layers below already give it: set it in the program's own code, in configuration or in an Operator policy",
                ACTION_FORCE.name,
            ),
            limit,
        });
    }
    Ok(requested)
}

pub(super) fn resolve_call_force(
    page: &OpenPage,
    force: Option<bool>,
    context: &CallContext,
) -> Result<bool, CallError> {
    let settings = page.run.identity.settings();
    let effective = settings
        .as_ref()
        .and_then(|settings| settings.resolved().effective(&ACTION_FORCE));
    check_call_force(
        effective,
        page.action_force,
        force,
        context.acts_for_model(),
    )
    .map_err(|error| settings_error(&error, context))
}

async fn evaluate_locator_in_frames(
    page: &OpenPage,
    locator_ref: crate::locator::LocatorRef<'_>,
    function: &str,
    arg: Option<&Value>,
    prepared: &page_functions::Prepared,
    (operation, form): (&'static str, Form),
) -> Result<page_functions::Returned, CallError> {
    let cdp = CdpPage::of(&page.driver);
    let reads = page.owner.reads().await?;
    let frames = match guard::frames::resolve(
        &cdp,
        &reads,
        locator_ref.frames,
        &page.test_id_attribute,
        operation,
        false,
        crate::cdp::SyncMode::Cached,
    )
    .await?
    {
        guard::frames::FrameTargets::Invalid { selector, message } => {
            return Err(crate::locator::unparsed(selector.as_deref(), &message));
        }
        guard::frames::FrameTargets::Empty(_) | guard::frames::FrameTargets::Ambiguous(_) => {
            let empty = page_functions::prepare_empty_locator_all(function, arg, prepared.world());
            return reads.evaluate(&empty, operation).await;
        }
        guard::frames::FrameTargets::Frames(frames) => frames,
    };
    if frames.len() == 1 {
        let frame = &frames[0];
        return reads
            .evaluate_in_frame((&frame.session, &frame.frame_id), prepared, operation)
            .await;
    }
    let matched = guard::frames::matching_frames(
        &cdp,
        &reads,
        &frames,
        locator_ref,
        &page.test_id_attribute,
        operation,
        crate::cdp::SyncMode::Cached,
    )
    .await?;
    match matched.len() {
        0 => {
            let empty = page_functions::prepare_empty_locator_all(function, arg, prepared.world());
            let frame = &frames[0];
            reads
                .evaluate_in_frame((&frame.session, &frame.frame_id), &empty, operation)
                .await
        }
        1 => {
            let frame = &matched[0].0;
            reads
                .evaluate_in_frame((&frame.session, &frame.frame_id), prepared, operation)
                .await
        }
        _ => {
            let matching_list: Vec<_> = matched.into_iter().map(|(frame, _)| frame).collect();
            Err(guard::frames::target_not_unique_across(
                &reads,
                &matching_list,
                locator_ref,
                &page.test_id_attribute,
                operation,
                form,
            )
            .await?)
        }
    }
}
