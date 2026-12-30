//! The page API's operations, the formats of a page's document among them
//! (ADR 0007), over the engine's Sessions and their pages (`sessions`, ADRs
//! 0085 and 0092): `run.new_page` opens a page in the Run's default
//! Session, `run.new_session` a Session of the Run's own, `session.new_page`
//! a page in it and `session.close` closes it; `session.pages` lists a
//! Session's pages, its popups among them, `session.on` announces each one
//! as it opens, and `page.close` closes one. A locator action reaches its
//! page's driver through the guard, under the Run's `timeout.action`. A
//! navigation the browser turns into a download answers no response and
//! publishes `page.download` on the engine's event stream. `page.goto`
//! judges its URL's scheme first: a `file:` URL, or any other scheme but
//! HTTP's and `about:blank`, only for the program's own code, and a
//! `javascript:` URL only in a frame the domain policy allows
//! (`egress::navigation`). Every page is
//! under the interception from its opening: `page.route` and
//! `session.route` arm their routes there, `route.*` answer the requests
//! those routes hold, and a failure a route's handler left on a page is
//! raised by the navigation waiting on its request, or else by the page's
//! next call. A page's events are published while `page.on` listens to
//! them, and `response.body` and `page.wait_for_request_finished` read its
//! responses' bodies (`page_events`). `page.request` sends a request from
//! the page's Session through the browser-fetch tier (`browser_fetch`) and
//! keeps its response's body for `response.body`. `page.on_dialog` arms a
//! dialog handler and `dialog.*` answer the dialogs it is asked about
//! (`dialogs`); a failure a dialog handler left is raised by the action the
//! dialog blocked, or else by the page's next call. `page.evaluate` runs a
//! page function and `page.add_init_script` registers an init script
//! (`page_functions`), which the page's navigations wait for. The
//! app-state waits are armed when their call arrives (ADR 0080): those on
//! the page's requests, URL and load states in its events
//! (`page_events`), `page.wait_for_function` by running its function until
//! it is truthy (`page_functions`), and the locator waits through the
//! guard's check, each under the Run's `timeout.wait`. Every document a
//! navigation reached is judged by its Page check (`recovery`), and a page
//! that blocking may have broken is loaded once more with blocking off
//! (`blocking_off`, ADR 0047), the Product's classifier telling its Block
//! cause (`blocks`); on a page a program opened, Provenance records what
//! its robots.txt says of each document and of each `page.request`'s
//! response, never gating it (the Sessions' `robots_txt`, ADR 0086).
//!
//! Size: one table of the page API's handlers over the engine's shared
//! pages, each call opening its page through one `open` that raises what
//! the page left for it, a Block cause among them, kept whole so every call
//! meets its page the same way.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_counted_work::{ParsedHtml, Row};
use goodfetch_engine::browser_cache::PinnedArtifact;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::egress::{self, Navigator};
use goodfetch_engine::hostile_input::check_headers;
use goodfetch_engine::ledger::{ChargeError, Refusal as LedgerRefusal};
use goodfetch_engine::response_limits::Limits;
use goodfetch_engine::run::{limit_not_understood, limit_reached};
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::settings::{RunSettings, SettingsError};
use goodfetch_engine::settings_error::settings_error;
use goodfetch_engine::{
    CallContext, CallError, Contribution, Enclose, Guard, Handler, RunOfCall,
    SessionSettingsAnswer, named,
};
use goodfetch_extractor::{BuiltIn, Serialization};
use goodfetch_protocol::connection::{Form, WaitedFor};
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
    AddInitScriptParams, EvaluateParams, Evaluated, InitScriptEnded, LOCATOR_EVALUATE_ALL,
    LocatorEvaluateAllParams, PAGE_ADD_INIT_SCRIPT, PAGE_EVALUATE, World,
};
use goodfetch_protocol::page::read::{PAGE_READ, PageRead, PageReadParams};
use goodfetch_protocol::page::request::{MAX_REDIRECTS, PAGE_REQUEST, PageRequestParams};
use goodfetch_protocol::page::route::UrlMatcher;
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
    ACTION_FORCE, Acted, DEFAULT_TEST_ID_ATTRIBUTE, FillParams, FormatsParams, FormatsRequest,
    GotoParams, LOCATOR_FILL, Locator, LocatorBool, Navigated, NewPageParams, PAGE_CONTENT,
    PAGE_FORMATS, PAGE_GO_BACK, PAGE_GO_FORWARD, PAGE_GOTO, PAGE_RELOAD, PageContent,
    PageContentParams, PageFormats, PageId, PageOpened, PageParams, PageResponse, RUN_NEW_PAGE,
    SessionId, WaitUntil,
};
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::settings::{
    SETTING_INVALID, SettingInvalidDetails, SettingLimit, SettingsLayer,
};
use goodfetch_protocol::usage::REQUESTS;
use serde::Serialize;
use serde_json::{Map, Value};

use crate::approvals::Approvals;
use crate::block_detection::BlockPlan;
use crate::blocks::{Block, BlockClassifier, NoBlocks};
use crate::browser_fetch;
use crate::browser_host::{self, RemoteSessions};
use crate::browser_run::BrowserRun;
use crate::cdp::launch::Launcher;
use crate::cdp::{CdpPage, SerializedDocument};
use crate::code_sources::CodeSources;
use crate::dialogs::{self, Dialogs};
use crate::document_request::{DocumentRequest, Unread};
use crate::extractor;
use crate::fields;
use crate::guard::{self, Action, Request, SentMark, Window};
use crate::init_scripts::Pending;
use crate::interception::{
    Answer, ConsentHandling, Fulfillment, Interception, Overrides, Reply, Scope,
};
use crate::page_events::{PageEvents, Requested};
use crate::page_functions::{self, Injection, Matches};
use crate::page_navigation::{self, Destination};
use crate::page_owner::VerdictWait;
use crate::page_reads;
use crate::page_value::{
    BeforeNavigate, BrowserPages, BrowserSampleFacts, CosmeticSelectors, DiscoveredByClicking,
    EngineFetch, EngineFetched, FetchedBody, HandlerPages, HeldPlace, Opening, OwnFetch,
    PageOpening, PageValue, PooledSession, ProgramPages, ServedFormatsAhead,
};
use crate::placeholders::{HeaderPlaceholders, Placeholders};
use crate::proxy;
use crate::recovery;
use crate::sessions::{self, EngineWork, OpenPage, PageEvent, Sessions, interception_run};
use crate::trace;
use crate::url_pattern::UrlPattern;

mod aria_snapshot;
mod arrival;
pub(crate) mod blocked;
mod blocking_off;
mod borrow;
mod cdp_session;
mod challenge_ladder;
mod clean_up;
mod discovery;
mod hooks;
mod identity;
mod input;
mod lend;
mod locator_actions;
mod pause;
mod plugin_extractor;
mod recovery_ladder;
mod scroll_collect;
mod selectors;
pub(crate) mod served_formats;
mod storage;
mod uploads;
mod waits;

/// What `recovery`'s composed detection read saw for the Consent prompt
/// runner's first pass on the winning navigation document, paired with that
/// document's committed `loaderId` when known (#4553, #1615).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum ConsentObserved {
    #[default]
    None,
    /// `page_check.js` read `"settled"`: the first pass already ended on the
    /// main document (either a promptless clean page or a fast CMP whose
    /// `Message::Outcome` + `Message::Settled` may still be draining).
    Settled { loader: Option<String> },
    /// `page_check.js` read active detection (`"detecting"`, etc.).
    Detected { loader: Option<String> },
}

impl ConsentObserved {
    pub(super) fn loader(&self) -> Option<&str> {
        match self {
            Self::None => None,
            Self::Settled { loader } | Self::Detected { loader } => loader.as_deref(),
        }
    }

    pub(super) fn into_loader(self) -> Option<String> {
        match self {
            Self::None => None,
            Self::Settled { loader } | Self::Detected { loader } => loader,
        }
    }

    fn set_loader(&mut self, next: String) {
        if let Self::Settled { loader } | Self::Detected { loader } = self {
            *loader = Some(next);
        }
    }

    pub(super) fn is_observed(&self) -> bool {
        !matches!(self, Self::None)
    }

    fn is_active_detection(&self) -> bool {
        matches!(self, Self::Detected { .. })
    }
}

/// What a navigation's one composed detection read found (ADR 0140's C4):
/// its Block cause, whether Consent detected a prompt, and the read passed
/// on to `recovery::judge_with_read`.
struct DetectedNavigation {
    block: Option<crate::blocks::Block>,
    consent_observed: ConsentObserved,
    read: recovery::NavigationRead,
}

/// Whether [`Pages::judge_unjudged_once`] persists crawl pool Session state
/// directly or defers persistence to its caller (e.g. `finish_pause_state` or
/// `consent_verdict` after `record_consent_pause_outcome`; #1615).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PoolPersist {
    Persist,
    Defer,
}

/// Failure outcome from [`Pages::judge_unjudged_once`].
enum UnjudgedOutcome {
    /// A Challenge or Captcha that enters the Challenge ladder.
    Challenge {
        initial: Box<challenge_ladder::ChallengeInitial>,
        requested: String,
    },
    /// A Page check failure (`logged_out`) that enters lost-login recovery.
    Recoverable { error: CallError, requested: String },
    /// Any other terminal failure (`blocked`, read failure, etc.).
    Error(CallError),
}

/// What the page crate adds to the engine (ADR 0087): its run state's
/// Sessions table and the handlers of `run.new_page`, of the Sessions'
/// operations, of the navigations `page.goto`, `page.reload`,
/// `page.go_back` and `page.go_forward`, of `page.formats` and of the
/// locator actions, and of the routes and their answers, whose browsers
/// come from `pins`, the builds the Product version pins.
/// Every page it opens carries an empty value and registers no response
/// observer, as a Collie program's pages do, and no document has a Block
/// cause.
pub fn contribution(pins: Vec<PinnedArtifact>) -> Contribution {
    contribution_with(
        (pins, Launcher::Executable),
        ProgramPages,
        Arc::new(NoBlocks),
    )
}

/// What the page crate adds to a Browser host engine (ADRs 0022, 0096):
/// `goodfetch-page`'s full driver, guard and interception running beside its
/// browser; when `single_session` is true (`browser-host --listen`), it
/// serves at most one Session.
pub fn browser_host_contribution(
    pins: Vec<PinnedArtifact>,
    blocks: Arc<dyn BlockClassifier>,
    single_session: bool,
    allow_raw_cdp: bool,
) -> Contribution {
    let mut contribution = contribution_with((pins, Launcher::Executable), ProgramPages, blocks);
    if !allow_raw_cdp {
        contribution = contribution.guarded(&browser_host::raw_cdp_disabled_guard());
    }
    if single_session {
        contribution.guarded(&browser_host::single_session_guard())
    } else {
        contribution
    }
}

/// Adapts a live `PageDriver` raw CDP subscription for [`crate::turns::TurnWatch`].
struct DriverNavigationEvents(crate::cdp::driver::RawCdpSubscription);

impl crate::turns::NavigationEvents for DriverNavigationEvents {
    fn try_next(&mut self) -> Option<(String, Value)> {
        use futures_util::FutureExt as _;
        match self.0.next().now_or_never() {
            Some(Some(event)) => Some((event.method.clone(), event.raw_params())),
            _ => None,
        }
    }
}

/// Ensures `page` runs on a Chromium-family browser before exposing CDP
/// (`page.new_cdp_session` and `page.lend`; ADRs 0085 and 0089).
pub(super) fn check_chromium_family(
    page: &OpenPage,
    operation: &str,
    message: &str,
    fix: &str,
) -> Result<(), CallError> {
    let product_non_chromium = page.driver.browser_product().is_some_and(|product| {
        let lower = product.to_ascii_lowercase();
        lower.contains("firefox") || lower.contains("webkit") || lower.contains("safari")
    });
    if page.browser_family != crate::access_mode::BrowserFamily::Chromium || product_non_chromium {
        let kind = match page.browser_family {
            crate::access_mode::BrowserFamily::Chromium => "non_chromium",
            family => family.as_str(),
        };
        return Err(CallError::new(
            &goodfetch_protocol::settings::CAPABILITY_UNAVAILABLE,
            message,
            &goodfetch_protocol::settings::CapabilityUnavailableDetails {
                key: operation.to_owned(),
                layer: SettingsLayer::Run,
                kind: kind.to_owned(),
                fix: fix.to_owned(),
            },
        ));
    }
    Ok(())
}

/// Ensures the work item lease of `page`, if any, still holds before running
/// `method` (ADRs 0003 and 0089).
pub(super) fn check_lease(page: &OpenPage, method: &str) -> Result<(), CallError> {
    if let Some(lease) = page.lease()
        && let Err(ended) = lease.check()
    {
        return Err(page.life.withheld(lease.withheld(ended, method)));
    }
    Ok(())
}

/// Finds the Run of a local or Browser-host page/Session for `RunOfCall`.
struct PageRuns {
    sessions: Sessions,
    remote: Arc<RemoteSessions>,
}

/// Captures an active browser page's visual frame and DOM snapshot on declared
/// Effects (`effect.open` / `effect.close`, ADRs 0031 and 0145).
struct PageTraceCapturer {
    sessions: Sessions,
}

impl goodfetch_engine::TracePageCapturer for PageTraceCapturer {
    fn capture_for_run(
        &self,
        run_id: RunId,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Option<goodfetch_engine::CapturedTracePage>> + Send>,
    > {
        let sessions = self.sessions.clone();
        Box::pin(async move {
            let (page_id, page) = sessions.active_page_for_run(&run_id)?;
            let url = page.owner.current_url();
            let not_before = page.clock.now();
            Some(
                crate::cdp::TraceCaptureStage::capture_for_effect(
                    &page.driver,
                    &page.latest_frame,
                    not_before,
                    &page_id,
                    url,
                )
                .await,
            )
        })
    }
}

impl RunOfCall for PageRuns {
    fn page_run<'a>(
        &'a self,
        page_id: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<RunId>> + Send + 'a>> {
        Box::pin(async move {
            if let Some(run_id) = self.sessions.page_run(page_id).await {
                return Some(run_id);
            }
            self.remote.page_run(&PageId(page_id.to_owned()))
        })
    }

    fn session_run(&self, session_id: &str) -> Option<RunId> {
        self.sessions.session_run(session_id)
    }

    fn session_settings<'a>(
        &'a self,
        session_id: &'a str,
        context: &'a CallContext,
    ) -> SessionSettingsAnswer<'a> {
        self.sessions.session_settings(session_id, context)
    }
}

/// What the page crate adds to the engine, as [`contribution`], each page
/// it opens taking its value and its response observer from
/// `handler_pages` (ADR 0087): the seam through which Foxhound sets them
/// on the pages it hands to handlers; `blocks` tells a page's Block cause,
/// from the Product's rules (ADR 0035); `launcher` starts each Run's
/// browsers (ADR 0059), the Browser cache's build but in a benchmark or a
/// test.
pub fn contribution_with(
    (pins, launcher): (Vec<PinnedArtifact>, Launcher),
    handler_pages: impl HandlerPages + 'static,
    blocks: Arc<dyn BlockClassifier>,
) -> Contribution {
    build_contribution_and_pages((pins, launcher), handler_pages, blocks).0
}

pub(crate) fn build_contribution_and_pages(
    (pins, launcher): (Vec<PinnedArtifact>, Launcher),
    handler_pages: impl HandlerPages + 'static,
    blocks: Arc<dyn BlockClassifier>,
) -> (Contribution, Pages) {
    let handler_pages: Arc<dyn HandlerPages> = Arc::new(handler_pages);
    let interception = Interception::with_blocks(Arc::clone(&blocks));
    let dialogs = Dialogs::default();
    let approvals = Approvals::default();
    let remote_handler_pages = Arc::clone(&handler_pages);
    let remote = Arc::new(RemoteSessions::new(Arc::new(
        move |run_id, session_id, opening| {
            remote_handler_pages
                .value(run_id, session_id, opening)
                .lease()
                .cloned()
        },
    )));
    let identity_pins = pins.clone();
    let pages = Pages {
        sessions: Sessions::new(
            (pins, launcher),
            interception.clone(),
            dialogs.clone(),
            approvals.clone(),
            Arc::clone(&handler_pages),
        ),
        interception,
        dialogs,
        pauses: pause::ActivePauses::default(),
        recovery: recovery_ladder::RecoveryLadder::default(),
        approvals: approvals.clone(),
        cdp_sessions: cdp_session::CdpSessions::default(),
        lends: lend::ActiveLends::default(),
        code_sources: CodeSources::default(),
        product: handler_pages,
        blocks,
        remote: Arc::clone(&remote),
        in_flight_gestures: InFlightGestures::default(),
    };
    let watched = pages.sessions.watched();
    watched.set_pause_answering(Arc::new(pages.pauses.clone()));
    let contribution = register_handlers(
        Contribution::new("page")
            .with_run_of_call(Arc::new(PageRuns {
                sessions: pages.sessions.clone(),
                remote: Arc::clone(&remote),
            }))
            .with_watched_sessions(Arc::new(watched))
            .with_trace_page_capturer(Arc::new(PageTraceCapturer {
                sessions: pages.sessions.clone(),
            }))
            .with_needs_you_source(approvals.needs_you_source())
            .with_needs_you_source(pages.pauses.needs_you_source())
            .with_run_state_tables(sessions::TABLES)
            .with_politeness_tables(proxy::TABLES)
            .with_politeness_tables(crate::cdp::provider_limits::TABLES)
            .with_clean_up_versions(pages.interception.versions())
            .with_recorded_weakening(
                &goodfetch_protocol::page::BROWSER_BLOCK_CLASSIFICATION,
                &goodfetch_protocol::audit::FEATURE_SWITCHED_OFF,
                goodfetch_protocol::page::BROWSER_BLOCK_CLASSIFICATION.default,
            )
            .with_report_part(Arc::new(blocked::ReportPart))
            .with_report_part(Arc::new(pages.sessions.recovery_report_part())),
        &pages,
        identity_pins,
        &remote,
    );
    pages.product.opened(Arc::new(Opener {
        pages: pages.clone(),
    }));
    // Route calls on Sessions driven through a Browser host over their link,
    // settling remote `$/cancel` replies before answering the Client.
    let contribution = contribution.guarded_settling_cancellation(&remote.guard());
    // A call on a page a fetch tier serves from a document is the
    // Product's to answer, serve or refuse (ADR 0093).
    let product = Arc::clone(&pages.product);
    let guard: Guard = Arc::new(move |operation, params, read, context| {
        let page_id = PageId(params.page()?.into_owned());
        product.call(&page_id, operation.name, read, context)
    });
    let contribution = contribution.guarded(&guard);
    let contribution = if pages.product.encloses_calls() {
        contribution.enclosed(&enclosing_handler(&pages))
    } else {
        contribution
    };
    (contribution, pages)
}

fn register_handlers(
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
fn enclosing_handler(pages: &Pages) -> Enclose {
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
                    let prepared = page_functions::prepare_for_evaluate(
                        &params.function,
                        params.arg.as_ref(),
                        world,
                    );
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
                    let prepared = page_functions::prepare_on_locator_for_evaluate(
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

/// The count of redirects `page.request` follows, `max_redirects` or its
/// default; `setting_invalid` above the browser-fetch tier's count, its
/// parameter spelled in its Client's form (ADRs 0099 and 0118).
fn redirect_count(max_redirects: Option<u32>) -> Result<u32, CallError> {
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
const MAX_REDIRECTS_PARAMETER: &str = "max_redirects";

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

/// Performs `action`, the call `operation`'s, on the element `locator`
/// matches on `page`, through the guard: a gesture under the Run's
/// `timeout.action`, of which `spent` is gone already. A dialog handler
/// that failed on a dialog the action opened fails it, which the dialog
/// blocked.
async fn gesture(
    page: &OpenPage,
    operation: &'static str,
    locator: &Locator,
    action: Action,
    force: bool,
    spent: Duration,
    form: Form,
) -> Result<guard::Acted, CallError> {
    let (limit, duration) = page.action_timeout.clone();
    let request = Request {
        operation,
        locator: crate::locator::LocatorRef::of(locator),
        handle: None,
        action,
        force,
        window: Window {
            limit,
            duration,
            spent,
            progress: Some(page.run.progress.clone()),
        },
        form,
        hiding: page
            .owner
            .hidden(&page.run.trace, (&locator.page_id, &page.session)),
        owner: &page.owner,
        sent: SentMark {
            window: &page.run.send_window,
            lease: page.lease(),
        },
        human_input: page.human_input.clone(),
        test_id_attribute: &page.test_id_attribute,
        trace: page
            .trace_capture
            .as_ref()
            .map(|stage| crate::guard::TraceAction {
                stage,
                page_id: &locator.page_id,
                latest_frame: &page.latest_frame,
            }),
    };
    let acted = page
        .life
        .call(
            PageEvent::Gesture,
            guard::act(&page.driver, request, &page.clock),
        )
        .await;
    if let Some(failure) = page.owner.take_dialog_failure() {
        return Err(failure);
    }
    acted
}

/// Records a completed navigation (`page.goto`, `page.reload`, `page.go_back`,
/// `page.go_forward`) in the Run trace Timeline when capture is active.
async fn record_navigation_timeline(
    page_id: &PageId,
    page: &OpenPage,
    operation: &'static str,
    started: tokio::time::Instant,
    navigated: &Navigated,
) {
    let Some(stage) = &page.trace_capture else {
        return;
    };
    let completed_at = page.clock.now();
    let duration_ms = u64::try_from(completed_at.saturating_duration_since(started).as_millis())
        .unwrap_or(u64::MAX);
    let url = navigated
        .response
        .as_ref()
        .map(|resp| resp.url.clone())
        .or_else(|| page.owner.current_url());
    stage
        .record_action(
            &page.driver,
            &page.latest_frame,
            completed_at,
            crate::cdp::trace_capture::ActionTrace {
                page_id,
                operation,
                url,
                duration_ms,
                outcome: Some("ok".to_owned()),
                capture: crate::cdp::trace_capture::ActionCapture::WithCdp,
            },
        )
        .await;
}

/// Maps a passage validation failure into a `PASSAGE_INVALID` call error.
fn passage_invalid_error(details: &goodfetch_protocol::page::PassageInvalidDetails) -> CallError {
    CallError::new(
        &goodfetch_protocol::page::PASSAGE_INVALID,
        details.message.clone(),
        details,
    )
}

/// Records a `page.formats` Provenance entry, marking it unguarded while
/// external code (raw CDP session or Lent page) may read the page (ADR 0085).
async fn record_formats_provenance(page: &OpenPage, mut entry: Value) {
    if page.driver.access_info().other_code_may_read
        && let Some(object) = entry.as_object_mut()
    {
        object.insert("unguarded".to_owned(), serde_json::json!(true));
    }
    trace::provenance(&page.run.trace, entry).await;
}

/// The engine's matcher for `matcher`.
fn pattern_of(matcher: &UrlMatcher) -> Result<UrlPattern, CallError> {
    Ok(match matcher {
        UrlMatcher::Glob { pattern } => UrlPattern::glob(pattern)?,
        UrlMatcher::Regex { pattern } => UrlPattern::regex(pattern)?,
    })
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

/// Refuses `headers`, which a call would have the browser send, when a
/// value holds a CR, an LF or a NUL: `header_value_invalid`, before
/// anything reaches CDP (ADR 0067).
fn headers_sent(headers: Option<&BTreeMap<String, String>>) -> Result<(), CallError> {
    check_headers(
        headers
            .into_iter()
            .flatten()
            .map(|(name, value)| (name.as_str(), value.as_str())),
    )
    .map_err(|refused| refused.error())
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
                            NavigateTarget {
                                destination: Destination::Url(&params.url),
                                navigating: Navigating::Program,
                            },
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
                            NavigateTarget {
                                destination: Destination::Reload,
                                navigating: Navigating::Program,
                            },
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
                            NavigateTarget {
                                destination: Destination::Back,
                                navigating: Navigating::Program,
                            },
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
                            NavigateTarget {
                                destination: Destination::Forward,
                                navigating: Navigating::Program,
                            },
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

/// Destination and caller role passed to [`Pages::navigate`].
struct NavigateTarget<'a> {
    destination: Destination<'a>,
    navigating: Navigating,
}

/// Original action deadline anchored when a navigation's consent check begins
/// (ADR 0048, 2026-12-12; #4924), preserved across `wait_started`, Page
/// recovery, cosmetic fallback, and duplicate detection notifications.
#[derive(Clone, Debug)]
struct ConsentDeadline {
    deadline: Deadline,
    started: tokio::time::Instant,
    spent_before_start: Duration,
    end: tokio::time::Instant,
}

impl ConsentDeadline {
    fn start_action(page: &OpenPage) -> Self {
        Self::from_action_deadline(page.driver.action_deadline(), page.clock.now())
    }

    fn from_action_deadline(action: &Deadline, now: tokio::time::Instant) -> Self {
        Self {
            deadline: action.clone(),
            started: now,
            spent_before_start: Duration::ZERO,
            end: now + action.duration(),
        }
    }

    fn start_navigation(
        page: &OpenPage,
        nav_deadline: Option<&Deadline>,
        nav_started: tokio::time::Instant,
        spent_before_nav: Duration,
    ) -> Self {
        Self::from_navigation_deadlines(
            page.driver.action_deadline(),
            nav_deadline,
            nav_started,
            spent_before_nav,
            page.clock.now(),
        )
    }

    fn from_navigation_deadlines(
        action_deadline: &Deadline,
        nav_deadline: Option<&Deadline>,
        nav_started: tokio::time::Instant,
        spent_before_nav: Duration,
        now: tokio::time::Instant,
    ) -> Self {
        let action = Self::from_action_deadline(action_deadline, now);
        let Some(nav) = nav_deadline else {
            return action;
        };
        let nav_end = nav_started + nav.duration().saturating_sub(spent_before_nav);
        if nav_end <= action.end {
            Self {
                deadline: nav.clone(),
                started: nav_started,
                spent_before_start: spent_before_nav,
                end: nav_end,
            }
        } else {
            action
        }
    }

    fn remaining(&self, clock: goodfetch_engine::clock::Clock) -> Duration {
        self.end.saturating_duration_since(clock.now())
    }

    fn end(&self) -> tokio::time::Instant {
        self.end
    }

    fn exceeded(&self, clock: goodfetch_engine::clock::Clock) -> CallError {
        let elapsed = clock.now().saturating_duration_since(self.started) + self.spent_before_start;
        self.deadline
            .exceeded_seeing(
                WaitedFor::named("consent_verdict"),
                elapsed,
                Some("consent prompt detected; wall verdict still pending".to_owned()),
            )
            .non_retryable()
    }
}

/// Destination, wait condition, and timeout passed to [`Pages::finish_navigation`].
struct FinishNavTarget<'a> {
    destination: Destination<'a>,
    navigating: Navigating,
    wait_until: WaitUntil,
    #[expect(
        clippy::option_option,
        reason = "the param's three states as the protocol carries them (ADR 0080): absent, `null` or a duration"
    )]
    timeout: Option<Option<u64>>,
    /// Original action deadline (tightened by any explicit per-call
    /// `timeout` argument on `page.goto`/`reload`/`go_back`/`go_forward`,
    /// ADR 0080) preserved across detection, recovery, and consent verdict.
    consent_deadline: ConsentDeadline,
    nav_started: tokio::time::Instant,
}

/// Arrived document and navigation state passed to [`Pages::finish_navigation`].
struct FinishNavOutcome {
    arrived: crate::cdp::driver::ArrivedDocument,
    read_encoding: bool,
    blocked_before: u64,
    run_hooks: bool,
    applied_scriptlets: Option<crate::interception::AppliedScriptlets>,
}

/// Navigation target and call context passed to [`Pages::finish_blocked_navigation`].
struct BlockedNavContext<'a> {
    destination: Destination<'a>,
    wait_until: WaitUntil,
    events: &'a goodfetch_engine::events::Events,
    context: &'a CallContext,
}

/// Classified blocked response passed to [`Pages::finish_blocked_navigation`].
struct BlockedNavDocument {
    response: PageResponse,
    block: Block,
    touched: bool,
    received: std::time::SystemTime,
}

/// Filter-list and scriptlet provenance captured across navigation settlement.
struct NavProvenance {
    blocked_before: u64,
    applied_scriptlets: Option<crate::interception::AppliedScriptlets>,
}

/// Settled navigation outcome passed to [`Pages::complete_settled_navigation`].
struct SettledNav {
    operation: &'static str,
    navigated: Navigated,
    consent_observed: ConsentObserved,
    consent_deadline: ConsentDeadline,
    wait_until: WaitUntil,
    pool_state: recovery::PoolStateRead,
    program_navigation: bool,
}

/// Outcome of [`Pages::consent_verdict`] used to transition a navigation's
/// [`crate::sessions::PoolNavigationObservation`] (#1615).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConsentVerdictOutcome {
    Unchanged,
    RunnerSettled,
    PausePersisted,
}

/// Outcome of [`Pages::wall_ask_verdict`] used to transition a navigation's
/// [`crate::sessions::PoolNavigationObservation`] (#1615).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WallAskOutcome {
    NoPause,
    PausePersisted,
    PauseDeclinedOrTimedOut,
}

/// Whether a `consent.on_wall: ask` Human pause ended with a person's approval
/// or ended unapproved (declined, timed out, or errored) (#1615).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConsentPauseEnd {
    Approved,
    Unapproved,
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

/// Answers `call`, a call of the operation named first, from a Client
/// writing names in the form named second: its failure headed by the
/// operation in that form, with `operation` its canonical name (ADRs 0079
/// and 0099).
async fn in_call<T>(
    (operation, form): (&'static str, Form),
    call: impl Future<Output = Result<T, CallError>>,
) -> Result<T, CallError> {
    call.await.map_err(|error| error.in_call(operation, form))
}

/// The browser pages the Product opens for its handlers itself: each in the
/// Session of its Session pool that serves the handler, navigated as
/// `page.goto` navigates.
struct Opener {
    pages: Pages,
}

/// Whose navigation [`Pages::navigate`] sends, which says whether it opens
/// ADR 0106's send window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Navigating {
    /// A program's command, which may change a site: it marks the window's
    /// bodies sent before it goes out.
    Program,
    /// A crawl request's own document, a read whatever its method (ADR
    /// 0104's amendment): it marks nothing.
    OwnDocument,
}

/// A page [`Opener`] opened whose navigation has not answered yet: dropped
/// so, as when its opening is cancelled, it closes on a task of its Session's
/// owner (ADR 0143, ADR 0146), its navigation with it.
struct ClosingOnDrop {
    sessions: Sessions,
    page_id: Option<PageId>,
}

impl ClosingOnDrop {
    /// Keeps the page open: its navigation answered.
    fn disarm(mut self) {
        self.page_id = None;
    }
}

impl Drop for ClosingOnDrop {
    fn drop(&mut self) {
        let Some(page_id) = self.page_id.take() else {
            return;
        };
        self.sessions.close_page_detached(&page_id);
    }
}

fn has_set_cookie_header(headers: &BTreeMap<String, String>) -> bool {
    headers
        .keys()
        .any(|name| name.eq_ignore_ascii_case("set-cookie"))
}

/// Converts a completed or paused browser-fetch hop into [`EngineFetched`],
/// releasing or deferring its [`EnginePage`] and persisting cookies when the
/// response carried `Set-Cookie`.
async fn finish_opened_hop(
    sessions: &crate::sessions::Sessions,
    session: SessionId,
    engine_page: crate::sessions::EnginePage,
    reuse: crate::page_value::ReleaseOptions,
    opened: browser_fetch::Opened,
) -> EngineFetched {
    let (response, body, forwarded, observation) = match opened {
        browser_fetch::Opened::Ready { fetched, forwarded } => {
            let has_set_cookie =
                fetched.has_set_cookie || has_set_cookie_header(&fetched.response.headers);
            let body = finish_hop_body(
                sessions,
                &session,
                engine_page,
                reuse,
                fetched.body,
                has_set_cookie,
            )
            .await;
            (fetched.response, body, forwarded, fetched.observation)
        }
        browser_fetch::Opened::Paused {
            response,
            forwarded,
            has_set_cookie,
            pending,
        } => {
            let has_set_cookie = has_set_cookie || has_set_cookie_header(&response.headers);
            (
                response,
                FetchedBody::Pending(crate::page_value::PendingBody::new(Box::new(
                    EnginePendingBody {
                        sessions: sessions.clone(),
                        session,
                        reuse,
                        has_set_cookie,
                        unread: Some(UnreadPage {
                            engine_page,
                            pending: *pending,
                        }),
                    },
                ))),
                forwarded,
                crate::page_value::FetchObservation::Live,
            )
        }
    };
    let headers = response
        .headers
        .iter()
        .flat_map(|(name, values)| {
            values
                .split('\n')
                .map(move |value| (name.clone(), value.to_owned()))
        })
        .collect();
    EngineFetched {
        url: response.url,
        status: response.status,
        headers,
        body,
        forwarded,
        observation,
    }
}

/// Completes a browser-fetch hop's [`EnginePage`] after its body finishes:
/// records retained bytes and releases healthy whole-body hops back to the
/// Session, or closes cut hops immediately. When `has_set_cookie` is true,
/// persists updated cookies from the Session's browser context to
/// `pool_session_state` outside `counted_as_hop` (#1615).
async fn finish_hop_body(
    sessions: &crate::sessions::Sessions,
    session: &SessionId,
    mut engine_page: crate::sessions::EnginePage,
    reuse: crate::page_value::ReleaseOptions,
    body: browser_fetch::Body,
    has_set_cookie: bool,
) -> FetchedBody {
    let fetched = match body {
        browser_fetch::Body::Whole(bytes) => {
            engine_page.record_retained_body(bytes.len());
            sessions.release_hop_page(session, engine_page, reuse);
            FetchedBody::Whole(bytes)
        }
        browser_fetch::Body::Cut { received, expected } => {
            engine_page.close().await;
            FetchedBody::Cut { received, expected }
        }
    };
    if has_set_cookie {
        sessions.persist_pool_session_cookies(session).await;
    }
    fetched
}

/// Owns the [`crate::sessions::EnginePage`] and paused [`browser_fetch::PendingBody`]
/// handed out by `BrowserPages::fetch` until the caller reads or aborts it
/// (issue 1632).
struct EnginePendingBody {
    sessions: crate::sessions::Sessions,
    session: SessionId,
    reuse: crate::page_value::ReleaseOptions,
    has_set_cookie: bool,
    unread: Option<UnreadPage>,
}

/// The paused response and its page are always claimed together.
struct UnreadPage {
    engine_page: crate::sessions::EnginePage,
    pending: browser_fetch::PendingBody,
}

impl crate::page_value::PendingBodyDriver for EnginePendingBody {
    fn read(mut self: Box<Self>) -> Opening<'static, Result<FetchedBody, CallError>> {
        Box::pin(async move {
            let Some(UnreadPage {
                mut engine_page,
                pending,
            }) = self.unread.take()
            else {
                return Err(crate::errors::network_error(
                    "",
                    "the browser closed the request's page",
                ));
            };
            let (result, late_set_cookie) = crate::cdp::driver::counted_as_hop(async {
                let (driver, document_continued) = engine_page.fetch_parts();
                pending.read(driver, document_continued).await
            })
            .await;
            let has_set_cookie = self.has_set_cookie || late_set_cookie;
            match result {
                Ok(body) => Ok(finish_hop_body(
                    &self.sessions,
                    &self.session,
                    engine_page,
                    self.reuse,
                    body,
                    has_set_cookie,
                )
                .await),
                Err(error) => {
                    engine_page.close().await;
                    if has_set_cookie {
                        self.sessions
                            .persist_pool_session_cookies(&self.session)
                            .await;
                    }
                    Err(error)
                }
            }
        })
    }

    fn abort(mut self: Box<Self>) -> Opening<'static, ()> {
        Box::pin(async move {
            if let Some(UnreadPage {
                engine_page,
                pending,
            }) = self.unread.take()
            {
                pending.abort(engine_page.driver()).await;
                engine_page.close().await;
                if self.has_set_cookie {
                    self.sessions
                        .persist_pool_session_cookies(&self.session)
                        .await;
                }
            }
        })
    }
}

impl Drop for EnginePendingBody {
    fn drop(&mut self) {
        if let Some(UnreadPage {
            engine_page,
            pending,
        }) = self.unread.take()
        {
            engine_page.close_failing(pending.paused_id().clone());
        }
    }
}

/// Runs settings-named `before_navigation` Hooks (when `run_hooks` is true)
/// followed by the optional code-Hook callback `before_navigate`, refreshing
/// interception before navigation proceeds (ADR 0104).
async fn run_before_navigation_hooks(
    page_id: &PageId,
    page: &OpenPage,
    destination: Destination<'_>,
    run_hooks: bool,
    before_navigate: Option<BeforeNavigate<'_>>,
) -> Result<(), CallError> {
    if run_hooks {
        let target = match destination {
            Destination::Url(url) => Some(url),
            Destination::Reload | Destination::Back | Destination::Forward => None,
        };
        hooks::dispatch(
            page_id,
            page,
            goodfetch_protocol::plugin::HookStageName::BEFORE_NAVIGATION,
            target,
        )
        .await?;
        page.owner.ensure_fetch_if_wanted().await?;
    }
    if let Some(before_navigate) = before_navigate {
        before_navigate(page_id.clone()).await?;
        page.owner.ensure_fetch_if_wanted().await?;
    }
    Ok(())
}

/// The Block cause of `error` when it is one that would retire a non-exempt
/// Session pool Session (`challenge`, `captcha`, `rate_limit`, or `ip_block`;
/// ADRs 0021, 0035, 0045, 0048, and 0056). `payment_required` and
/// `consent_required` never retire a Session.
fn retiring_block_cause(error: &CallError) -> Option<goodfetch_protocol::block::BlockCause> {
    if error.code() != goodfetch_protocol::page::BLOCKED.name {
        return None;
    }
    let cause: goodfetch_protocol::block::BlockCause =
        serde_json::from_value(error.details()?.get("cause")?.clone()).ok()?;
    cause.retires_session().then_some(cause)
}

impl Opener {
    /// Raises a Human pause on the live page `page_id` when a crawl's exempt
    /// pool Session (a Profile directory used in place or a Borrowed browser,
    /// ADR 0056) hits a Block cause that would otherwise retire a pool Session.
    async fn pause_exempt_block(
        &self,
        page_id: PageId,
        page: &OpenPage,
        url: &str,
        cause: goodfetch_protocol::block::BlockCause,
        context: &CallContext,
    ) -> Result<(PageId, Navigated), CallError> {
        let pause_params = goodfetch_protocol::page::pause::PagePauseParams {
            page_id: page_id.clone(),
            reason: Some(format!(
                "Blocked (`{}`) on `{url}` in a user's own browser; resolve the block and answer Done to continue.",
                cause.as_str(),
            )),
            until: None,
            timeout: None,
        };
        Box::pin(self.pages.pause_with_origin(
            pause_params,
            context.form(),
            goodfetch_protocol::run::PauseOrigin::Engine {
                step: goodfetch_protocol::run::EngineStep::ChallengeLadder,
            },
        ))
        .await?;
        let response = page
            .owner
            .current_document()
            .map(|(_, response, _)| response);
        Ok((page_id, Navigated { response }))
    }

    fn open_inner<'a, 'b: 'a>(
        &'a self,
        run_id: &'a RunId,
        pooled: &'a PooledSession,
        own: OwnFetch<'a>,
        before_navigate: Option<BeforeNavigate<'b>>,
        context: &'a CallContext,
    ) -> Opening<'a, Result<(PageId, Navigated), CallError>> {
        Box::pin(async move {
            // Boxed: opening holds a live Run's lookup and a browser
            // context's opening (clippy's `large_futures`, reached on
            // Windows too).
            let opening = PageOpening::own(own.attempt);
            let opened = Box::pin(self.pages.sessions.new_pool_page(
                run_id,
                pooled,
                own.page_reuse,
                opening,
                context,
            ))
            .await?;
            let page_id = opened.page_id;
            let page = self.pages.sessions.page(&page_id).await?;
            // Dropped before its navigation answered (or on setup error), the
            // page closes and releases its governor permit.
            let closing = ClosingOnDrop {
                sessions: self.pages.sessions.clone(),
                page_id: Some(page_id.clone()),
            };
            // The document its navigation reaches is its crawl request's
            // own, which its document reader reads as such (ADR 0119).
            if let Some(reader) = page.driver.reader() {
                reader.expect_own();
            }
            let own_secret_headers =
                self.pages
                    .product
                    .own_secret_headers(run_id, &page.session, opening);
            let own_placeholders = if own_secret_headers.is_empty() {
                None
            } else {
                let (_, own_session) = self.pages.sessions.own_settings(&page.session)?;
                let effective = page.run.identity.settings().map(|settings| {
                    settings
                        .resolved()
                        .beneath(&own_session)
                        .expect("invariant: the Session's own settings opened beneath its Run's")
                });
                HeaderPlaceholders::bind(
                    (&page.run.identity, &page.run.keys),
                    effective.as_ref(),
                    &own_secret_headers,
                )?
            };
            // Its document is fetched with the crawl request's method and
            // body for as long as the navigation goes on, its request charged
            // at its admission already.
            if own.filter_lists_off {
                page.owner.disable_filter_lists();
            }
            let sent = page.owner.send_own_document(own, own_placeholders);
            if own.bypass_cache {
                CdpPage::of(&page.driver).set_cache_disabled(true).await?;
            }
            let navigated = self
                .pages
                .navigate_with_before(
                    &page_id,
                    (Destination::Url(own.url), Navigating::OwnDocument),
                    WaitUntil::Load,
                    None,
                    Charge::Nothing,
                    before_navigate,
                    context,
                )
                .await;
            if own.bypass_cache {
                let _ = CdpPage::of(&page.driver).set_cache_disabled(false).await;
            }
            drop(sent);
            match navigated {
                Ok(navigated) => {
                    closing.disarm();
                    Ok((page_id, navigated))
                }
                Err(error) => {
                    if self
                        .pages
                        .sessions
                        .is_exempt_from_pool_rotation(&page.session)
                        && let Some(cause) = retiring_block_cause(&error)
                    {
                        let outcome = self
                            .pause_exempt_block(page_id.clone(), &page, own.url, cause, context)
                            .await;
                        closing.disarm();
                        if outcome.is_err() {
                            self.close(&page_id).await;
                        }
                        return outcome;
                    }
                    closing.disarm();
                    self.close(&page_id).await;
                    Err(error)
                }
            }
        })
    }
}

impl BrowserPages for Opener {
    fn open<'a>(
        &'a self,
        run_id: &'a RunId,
        pooled: &'a PooledSession,
        own: OwnFetch<'a>,
        context: &'a CallContext,
    ) -> Opening<'a, Result<(PageId, Navigated), CallError>> {
        self.open_inner(run_id, pooled, own, None, context)
    }

    fn open_with_before_navigation<'a, 'b: 'a>(
        &'a self,
        run_id: &'a RunId,
        pooled: &'a PooledSession,
        own: OwnFetch<'a>,
        before_navigate: Option<BeforeNavigate<'b>>,
        context: &'a CallContext,
    ) -> Opening<'a, Result<(PageId, Navigated), CallError>> {
        self.open_inner(run_id, pooled, own, before_navigate, context)
    }

    fn is_session_open<'a>(
        &'a self,
        run_id: &'a RunId,
        pooled: &'a PooledSession,
    ) -> Opening<'a, bool> {
        Box::pin(std::future::ready(
            self.pages.sessions.is_pool_session_open(run_id, pooled),
        ))
    }

    fn open_session<'a>(
        &'a self,
        run_id: &'a RunId,
        pooled: &'a PooledSession,
        attempt: Option<&'a goodfetch_protocol::page::PageAttempt>,
        context: &'a CallContext,
    ) -> Opening<'a, Result<(), CallError>> {
        Box::pin(async move {
            Box::pin(self.pages.sessions.pool_session(
                run_id,
                pooled,
                PageOpening::own(attempt),
                context,
            ))
            .await
            .map(|_| ())
        })
    }

    fn close<'a>(&'a self, page_id: &'a PageId) -> Opening<'a, ()> {
        Box::pin(async move {
            let mut set_cookie_observed = false;
            let mut consent_intervened = false;
            if let Some(owner) = self.pages.sessions.page_owner(page_id) {
                owner.flush_observer().await;
                set_cookie_observed = owner.take_set_cookie_observed();
                consent_intervened = owner.take_consent_intervened();
            }
            let persisted = if consent_intervened {
                self.pages.sessions.persist_pool_page_state(page_id).await
            } else {
                false
            };
            if !persisted && (consent_intervened || set_cookie_observed) {
                self.pages
                    .sessions
                    .persist_pool_session_cookies_for_page(page_id)
                    .await;
            }
            self.pages.sessions.close_page_detached(page_id);
        })
    }

    fn release<'a>(
        &'a self,
        page_id: &'a PageId,
        options: crate::page_value::ReleaseOptions,
    ) -> Opening<'a, ()> {
        Box::pin(async move {
            let mut set_cookie_observed = false;
            let mut consent_intervened = false;
            if let Some(owner) = self.pages.sessions.page_owner(page_id) {
                owner.flush_observer().await;
                set_cookie_observed = owner.take_set_cookie_observed();
                consent_intervened = owner.take_consent_intervened();
            }
            if consent_intervened || set_cookie_observed {
                crate::cdp::driver::counted_as_releasing(async {
                    let persisted = if consent_intervened {
                        self.pages.sessions.persist_pool_page_state(page_id).await
                    } else {
                        false
                    };
                    if !persisted {
                        self.pages
                            .sessions
                            .persist_pool_session_cookies_for_page(page_id)
                            .await;
                    }
                })
                .await;
            }
            self.pages
                .sessions
                .release_pool_page(page_id, options)
                .await;
        })
    }

    fn document_request<'a>(
        &'a self,
        run: &'a RunIdentity,
    ) -> Opening<'a, Result<Option<DocumentRequest>, Unread>> {
        Box::pin(self.pages.sessions.document_request(run))
    }

    fn start_turn_watch<'a>(
        &'a self,
        page_id: &'a PageId,
        initial_url: &'a str,
    ) -> Opening<'a, Result<crate::turns::TurnWatch, CallError>> {
        let initial_url = initial_url.to_owned();
        Box::pin(async move {
            let page = self.pages.sessions.page(page_id).await?;
            let active = page.driver.access_info().other_code_may_read;
            let subscription: Option<Box<dyn crate::turns::NavigationEvents>> = active.then(|| {
                Box::new(DriverNavigationEvents(
                    page.driver
                        .subscribe_raw_cdp(crate::cdp::driver::RawCdpTarget::Page),
                )) as Box<dyn crate::turns::NavigationEvents>
            });
            Ok(crate::turns::TurnWatch::start(
                initial_url,
                page.driver.main_frame().clone(),
                active,
                subscription,
            ))
        })
    }

    fn retire<'a>(
        &'a self,
        run_id: &'a RunId,
        pooled: &'a SessionId,
        context: &'a CallContext,
    ) -> Opening<'a, Result<(), CallError>> {
        Box::pin(async move { self.pages.sessions.retire(run_id, pooled, context).await })
    }

    fn certificate_exception<'a>(
        &'a self,
        page_id: &'a PageId,
        host: &'a str,
    ) -> Opening<'a, Option<goodfetch_engine::tls::ExceptionUsed>> {
        Box::pin(async move {
            let page = self.pages.sessions.page(page_id).await.ok()?;
            page.driver.relay()?.exception(host)
        })
    }

    fn forwarded<'a>(&'a self, page_id: &'a PageId, url: &'a str) -> Opening<'a, bool> {
        Box::pin(async move {
            let Ok(page) = self.pages.sessions.page(page_id).await else {
                return false;
            };
            page.driver
                .proxy()
                .is_some_and(|proxy| proxy.forwarded(url))
        })
    }

    fn sample_facts<'a>(&'a self, page_id: &'a PageId) -> Opening<'a, BrowserSampleFacts> {
        Box::pin(async move {
            let Ok(page) = self.pages.sessions.page(page_id).await else {
                return BrowserSampleFacts::default();
            };
            page.owner.sample_facts()
        })
    }

    fn browser_available<'a>(
        &'a self,
        run: &'a BrowserRun,
        context: &'a CallContext,
    ) -> Opening<'a, bool> {
        Box::pin(self.pages.sessions.browser_available(run, context))
    }

    fn fetch<'a>(
        &'a self,
        run_id: &'a RunId,
        pooled: &'a PooledSession,
        value: PageValue,
        request: &'a EngineFetch,
        context: &'a CallContext,
    ) -> Opening<'a, Result<EngineFetched, CallError>> {
        Box::pin(async move {
            let session = self
                .pages
                .sessions
                .pool_session(run_id, pooled, PageOpening::Program, context)
                .await?;
            let (run, own) = self.pages.sessions.own_settings(&session)?;
            let side = self.pages.sessions.interception_of(&session)?;
            let steps = self
                .pages
                .interception
                .engine_requests_of(&side, &interception_run(&run), &own)
                .await?;
            let headers: BTreeMap<String, String> = request.headers.iter().cloned().collect();
            let post_data = request
                .body
                .as_deref()
                .map(|b| data_encoding::BASE64.encode(b));
            let hop_set_cookie = crate::sync::AtomicBool::new(false);
            let sent = browser_fetch::Request {
                url: &request.url,
                method: (request.method != "GET").then_some(request.method.as_str()),
                headers: (!headers.is_empty()).then_some(&headers),
                post_data: post_data.as_deref(),
                max_redirects: 0,
                option: "fetch.redirect.max",
                limits: Limits::of_run(run.identity.settings()),
                read: browser_fetch::BodyRead::Whole,
                placeholders: None,
                observer: None,
                set_cookie_observed: Some(&hop_set_cookie),
            };
            // A cancelled fetch closes the engine's page as it drops; a clean
            // hop returns it to the Session's kept hop pages under `page_reuse`
            // (ADR 0143; #3266).
            let mut engine_page = self
                .pages
                .sessions
                .hop_engine_page(&session, &value, request.reuse.reuse)
                .await?;
            let opened = crate::cdp::driver::counted_as_hop(async {
                let (driver, document_continued, isolated) = engine_page.hop_fetch_parts();
                browser_fetch::open(driver, document_continued, isolated, &steps, &sent).await
            })
            .await;
            let opened = match opened {
                Ok(opened) => opened,
                Err(error) => {
                    engine_page.close().await;
                    if hop_set_cookie.load(crate::sync::Ordering::Acquire) {
                        self.pages
                            .sessions
                            .persist_pool_session_cookies(&session)
                            .await;
                    }
                    return Err(error);
                }
            };
            Ok(finish_opened_hop(
                &self.pages.sessions,
                session,
                engine_page,
                request.reuse,
                opened,
            )
            .await)
        })
    }

    fn read<'a>(
        &'a self,
        page_id: &'a PageId,
        function: &'static str,
        argument: Value,
        cosmetic: CosmeticSelectors,
        operation: &'static str,
    ) -> Opening<'a, Result<Option<Value>, CallError>> {
        /// Borrows the read's object fields, the page's applied cosmetic
        /// selectors, and any non-default `locator.test_id_attribute` directly
        /// into CDP serialization with zero selector clones (C2-2).
        #[derive(Serialize)]
        struct WithCosmetic<'a> {
            #[serde(flatten)]
            argument: &'a Map<String, Value>,
            cosmetic: &'a [String],
            #[serde(skip_serializing_if = "Option::is_none")]
            test_id_attribute: Option<&'a str>,
        }

        Box::pin(async move {
            let page = self.pages.sessions.page(page_id).await?;
            match (cosmetic, argument) {
                (CosmeticSelectors::Include, Value::Object(mut fields)) => {
                    fields.remove("cosmetic");
                    let test_id_attribute = (!fields.contains_key("test_id_attribute")
                        && page.test_id_attribute.as_ref() != DEFAULT_TEST_ID_ATTRIBUTE)
                        .then_some(page.test_id_attribute.as_ref());
                    page.life
                        .call(PageEvent::Read, async {
                            let applied = page.owner.applied_cosmetic_selectors().await;
                            let argument = WithCosmetic {
                                argument: &fields,
                                cosmetic: &applied,
                                test_id_attribute,
                            };
                            page.owner
                                .reads()
                                .await?
                                .in_page(function, &argument, operation)
                                .await
                        })
                        .await
                }
                (_, argument) => {
                    page.life
                        .call(PageEvent::Read, async {
                            page.owner
                                .reads()
                                .await?
                                .in_page(function, argument, operation)
                                .await
                        })
                        .await
                }
            }
        })
    }

    fn observed_at<'a>(
        &'a self,
        page_id: &'a PageId,
    ) -> Opening<'a, Option<std::time::SystemTime>> {
        Box::pin(async move {
            self.pages
                .sessions
                .page(page_id)
                .await
                .ok()
                .and_then(|page| page.observed_at())
        })
    }

    fn formats<'a>(
        &'a self,
        page_id: &'a PageId,
        request: FormatsRequest,
    ) -> Opening<'a, Result<PageFormats, CallError>> {
        Box::pin(self.pages.formats(
            FormatsParams {
                page_id: page_id.clone(),
                formats: request,
                resolve: None,
                selection: None,
            },
            None,
        ))
    }

    fn served_formats<'a>(
        &'a self,
        run: &'a BrowserRun,
        request: FormatsRequest,
        label: Option<BuiltIn>,
    ) -> Opening<'a, Option<Arc<dyn ServedFormatsAhead>>> {
        Box::pin(async move {
            let cosmetic = self
                .pages
                .interception
                .served_cosmetic(&interception_run(run))
                .await;
            let reader = served_formats::ServedFormatsReader::of(
                &run.identity,
                run.trace.logs_provenance(),
                request,
                label,
                cosmetic,
            );
            Some(Arc::new(reader) as Arc<dyn ServedFormatsAhead>)
        })
    }

    fn prepare_served_formats(&self, run: &BrowserRun) {
        let (pages, preparing) = (self.pages.clone(), interception_run(run));
        run.identity.spawn(async move {
            drop(pages.interception.served_cosmetic(&preparing).await);
        });
    }

    fn classify(&self, response: &PageResponse, markup: &str) -> Option<Block> {
        // A tier's transport ends a hop its proxy answered with the proxy's
        // own error before a document is served, so a served one is the
        // site's.
        self.pages
            .blocks
            .classify(response, proxy::Party::Site, markup)
    }

    fn discover_links_by_clicking<'a>(
        &'a self,
        locator: &'a Locator,
        context: &'a CallContext,
    ) -> Opening<'a, Result<DiscoveredByClicking, CallError>> {
        Box::pin(async move {
            let (page, _) = self
                .pages
                .open(
                    &locator.page_id,
                    |page| Ok(Some(page.driver.action_deadline().clone())),
                    Some(context),
                )
                .await?;
            Box::pin(discovery::run(
                &self.pages.sessions,
                &page,
                locator,
                context,
            ))
            .await
        })
    }
}

/// What a navigation charges its page's Run before it is sent (issue 3416).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Charge {
    /// One `requests` Usage for a URL the network serves: a program's
    /// `page.goto`, charged as a crawl's request is.
    OneRequest,
    /// Nothing: a crawl's navigation, whose request its admission charged,
    /// or a reload or a move in the page's history.
    Nothing,
}

/// Reserves one `requests` Usage before a navigation: a Limit with too little
/// left refuses it `limit_reached` and stops the Run at its next safe point,
/// while a navigation answered from the Response cache settles at 0 so cache
/// hits count apart from fetches (ADR 0046, issue 803).
async fn reserve_request(
    run: &BrowserRun,
    context: &CallContext,
) -> Result<goodfetch_engine::ledger::Reservation, CallError> {
    run.charging
        .reserve(REQUESTS, None, 1)
        .await
        .map_err(|error| match error {
            ChargeError::Refused(LedgerRefusal::Reached(reached)) => limit_reached(&reached),
            ChargeError::Refused(LedgerRefusal::NotUnderstood(limit)) => {
                limit_not_understood(*limit)
            }
            ChargeError::Refused(
                refusal @ (LedgerRefusal::LeadUnreachable(_) | LedgerRefusal::Ledger(_)),
            ) => sessions::unavailable(run, &refusal, context),
            ChargeError::State(error) => sessions::unavailable_state(run, &error, context),
        })
}

async fn admit_navigation(
    page: &OpenPage,
    url: &str,
    navigator: Navigator,
    charge: Charge,
    context: &CallContext,
) -> Result<Option<goodfetch_engine::ledger::Reservation>, CallError> {
    match egress::navigation(url, navigator).map_err(|refused| refused.error())? {
        egress::Destination::JavaScript => {
            let document = page_reads::document_url(&CdpPage::of(&page.driver)).await?;
            page.owner.judge_javascript_navigation(url, &document)?;
            Ok(None)
        }
        egress::Destination::Network if charge == Charge::OneRequest => {
            reserve_request(&page.run, context).await.map(Some)
        }
        egress::Destination::Network | egress::Destination::Blank | egress::Destination::Local => {
            Ok(None)
        }
    }
}

struct AdmittedDestination {
    reservation: Option<goodfetch_engine::ledger::Reservation>,
    going: Option<crate::cdp::Going>,
}

async fn admit_destination(
    page: &OpenPage,
    destination: Destination<'_>,
    navigator: Navigator,
    charge: Charge,
    context: &CallContext,
    span: &tracing::Span,
) -> Result<Option<AdmittedDestination>, CallError> {
    let offset = match destination {
        Destination::Url(url) => {
            let reservation = admit_navigation(page, url, navigator, charge, context).await?;
            return Ok(Some(AdmittedDestination {
                reservation,
                going: None,
            }));
        }
        Destination::Reload => 0,
        Destination::Back => -1,
        Destination::Forward => 1,
    };
    let Some(going) = CdpPage::of(&page.driver).history_entry(offset).await? else {
        return Ok(None);
    };
    span.record("url.origin", goodfetch_engine::log::origin(going.url()));
    let reservation = admit_navigation(page, going.url(), navigator, charge, context).await?;
    Ok(Some(AdmittedDestination {
        reservation,
        going: Some(going),
    }))
}

async fn run_navigation(
    page: &OpenPage,
    spent: Duration,
    destination: Destination<'_>,
    resolved_going: Option<crate::cdp::Going>,
    wait_until: WaitUntil,
    deadline: Option<Deadline>,
) -> Result<page_navigation::NavigationArrived, CallError> {
    let driver = page.driver.having_spent(spent).into_owned();
    match resolved_going {
        Some(going) => {
            page.life
                .call(
                    PageEvent::Goto,
                    page_navigation::navigate_going(
                        &page.owner,
                        driver,
                        going,
                        wait_until,
                        deadline,
                    ),
                )
                .await
        }
        None => {
            page.life
                .call(
                    PageEvent::Goto,
                    page_navigation::navigate(
                        &page.owner,
                        driver,
                        destination,
                        wait_until,
                        deadline,
                    ),
                )
                .await
        }
    }
}

fn record_navigation_observation(page: &OpenPage, loader: Option<&str>) {
    page.owner
        .record_navigation_observation(&page.clock, loader);
}

fn record_arrived_observation(page: &OpenPage, arrived: &crate::cdp::driver::ArrivedDocument) {
    let loader = arrived
        .loader
        .as_deref()
        .or(Some(PageEvents::loader_of(&arrived.response.request_id)));
    record_navigation_observation(page, loader);
}

async fn settle_request(
    page: &OpenPage,
    reservation: Option<goodfetch_engine::ledger::Reservation>,
    cache_hit: bool,
) {
    if let Some(reservation) = reservation {
        let _ = page
            .run
            .charging
            .settle(reservation, u64::from(!cache_hit))
            .await;
    }
}

/// Tracks per-page in-flight locator gestures so a concurrent superseding
/// navigation skips pre-goto renderer `localStorage` capture while Chromium
/// may be holding renderer commands for the gesture's uncommitted load
/// (#4783, #4784).
#[derive(Clone, Default)]
struct InFlightGestures {
    counts: Arc<crate::sync::Mutex<BTreeMap<PageId, usize>>>,
}

impl InFlightGestures {
    fn enter(&self, page_id: PageId) -> InFlightGestureGuard {
        let key = page_id.clone();
        *self.counts.lock().entry(key).or_insert(0) += 1;
        InFlightGestureGuard {
            counts: Arc::clone(&self.counts),
            page_id,
        }
    }

    fn is_active(&self, page_id: &PageId) -> bool {
        self.counts
            .lock()
            .get(page_id)
            .is_some_and(|count| *count > 0)
    }
}

struct InFlightGestureGuard {
    counts: Arc<crate::sync::Mutex<BTreeMap<PageId, usize>>>,
    page_id: PageId,
}

impl Drop for InFlightGestureGuard {
    fn drop(&mut self) {
        if let Some(mut counts) = self.counts.lock_on_drop()
            && let Some(count) = counts.get_mut(&self.page_id)
        {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.remove(&self.page_id);
            }
        }
    }
}

/// The engine's pages, which every call of every Connection shares.
#[derive(Clone)]
pub(crate) struct Pages {
    pub(crate) sessions: Sessions,
    interception: Interception,
    /// The open dialogs' slots, which the answers to them reach.
    dialogs: Dialogs,
    /// The waiting Human pauses' slots, which `page.pause_answer` reaches.
    pauses: pause::ActivePauses,
    /// Lost-login recovery ladder state and scripted `login` handlers (#747).
    recovery: recovery_ladder::RecoveryLadder,
    /// Pending Human pause approvals for model / Recipe runs (ADR 0056; #745).
    approvals: Approvals,
    /// The open raw CDP sessions (`page.new_cdp_session`).
    cdp_sessions: cdp_session::CdpSessions,
    /// The open lending endpoints (`page.lend`).
    lends: lend::ActiveLends,
    /// Two-factor authentication `code_sources` state (one-time use & webhooks).
    code_sources: CodeSources,
    /// The Product's seam that sets what its handlers' pages carry, which
    /// also serves the pages its fetch tiers opened from a document.
    product: Arc<dyn HandlerPages>,
    /// The Product's Block classification.
    blocks: Arc<dyn BlockClassifier>,
    /// Routing table of Sessions driven through remote Browser hosts.
    remote: Arc<RemoteSessions>,
    /// Per-page count of in-flight locator gestures (incl. `settle_gesture`).
    in_flight_gestures: InFlightGestures,
}

impl Pages {
    /// The owner of the open page `page_id`, or `closed`.
    fn owner(&self, page_id: &PageId) -> Result<crate::page_owner::PageOwner, CallError> {
        self.sessions
            .page_owner(page_id)
            .ok_or_else(|| sessions::page_closed(page_id))
    }

    /// Navigates the page `page_id` to `destination` for the call
    /// `context`, answering once its document reached the state
    /// `wait_until` names; a download it turns into is published on the
    /// call's events. A URL is judged by its scheme first (ADRs 0017, 0056
    /// and 0089): a `file:` URL, or any other scheme but HTTP's and
    /// `about:blank`, is loaded only for the program's own code or the CLI
    /// on an engine without accounts, refused with `egress_refused`
    /// otherwise, and a `javascript:` URL runs only in a main frame whose
    /// document's origin the domain policy allows. The navigation waits
    /// under the call's own `timeout` when it gives one, else under the
    /// Run's `timeout.navigation` (ADR 0080). Under `charge`, a URL the
    /// network serves is charged as one `requests` Usage to the page's Run
    /// before the navigation is sent (issue 3416). A program's navigation
    /// marks the page's send window before it goes out (ADR 0106).
    #[tracing::instrument(name = "page", level = "debug", skip_all, fields(page_id = %page_id.0, operation = target.destination.operation(), run_id = tracing::field::Empty, url.origin = tracing::field::Empty))]
    #[expect(
        clippy::option_option,
        reason = "the param's three states as the protocol carries them (ADR 0080)"
    )]
    async fn navigate(
        &self,
        page_id: &PageId,
        target: NavigateTarget<'_>,
        wait_until: WaitUntil,
        timeout: Option<Option<u64>>,
        charge: Charge,
        context: &CallContext,
    ) -> Result<Navigated, CallError> {
        let NavigateTarget {
            destination,
            navigating,
        } = target;
        self.navigate_with_before(
            page_id,
            (destination, navigating),
            wait_until,
            timeout,
            charge,
            None,
            context,
        )
        .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal helper adding optional before_navigation code-Hook callback to navigate"
    )]
    #[expect(
        clippy::option_option,
        reason = "the param's three states as the protocol carries them (ADR 0080)"
    )]
    async fn navigate_with_before(
        &self,
        page_id: &PageId,
        (destination, navigating): (Destination<'_>, Navigating),
        wait_until: WaitUntil,
        timeout: Option<Option<u64>>,
        charge: Charge,
        before_navigate: Option<BeforeNavigate<'_>>,
        context: &CallContext,
    ) -> Result<Navigated, CallError> {
        let span = tracing::Span::current();
        if let Destination::Url(url) = destination {
            span.record("url.origin", goodfetch_engine::log::origin(url));
        }
        let (page, spent) = self
            .open(
                page_id,
                |page| page.driver.navigation_deadline(timeout),
                Some(context),
            )
            .await?;
        span.record("run_id", page.run.identity.id().as_str());
        let navigator = context.navigator(&page.run.identity);
        let Some(AdmittedDestination {
            reservation: request_reservation,
            going: resolved_going,
        }) = admit_destination(&page, destination, navigator, charge, context, &span).await?
        else {
            return Ok(Navigated { response: None });
        };
        let _files = navigator
            .reads_files()
            .then(|| page.owner.allow_file_navigation(navigator));
        let events = context.events();
        let deadline = page.driver.navigation_deadline(timeout)?;
        let blocked_before = page.owner.filter_lists_blocked();
        let applied_scriptlets = prepare_navigation_scriptlets(&page, destination).await;
        page.owner.clear_navigation_cache_hit();
        let run_hooks = match self
            .prepare_before_goto(page_id, &page, destination, navigating, before_navigate)
            .await
        {
            Ok(run_hooks) => run_hooks,
            Err(error) => {
                settle_request(&page, request_reservation, true).await;
                return Err(error);
            }
        };
        let nav_deadline = deadline.clone();
        let nav_started = page.clock.now();
        let navigated = run_navigation(
            &page,
            spent,
            destination,
            resolved_going,
            wait_until,
            deadline,
        )
        .await;
        settle_request(
            &page,
            request_reservation,
            page.owner.take_navigation_cache_hit(),
        )
        .await;
        // A failure the interception left while the navigation ran, such
        // as a route's handler failing on its document, is the
        // navigation's.
        if let Some(failure) = Self::left_failure(&page) {
            return Err(failure);
        }
        let page_navigation::NavigationArrived {
            arrived,
            read_encoding,
        } = navigated?;
        let Some(arrived) = arrival::arrived(page_id, arrived, events).await else {
            return Ok(Navigated { response: None });
        };
        record_arrived_observation(&page, &arrived);
        let consent_deadline =
            ConsentDeadline::start_navigation(&page, nav_deadline.as_ref(), nav_started, spent);
        Box::pin(self.finish_navigation(
            page_id,
            &page,
            FinishNavTarget {
                destination,
                navigating,
                wait_until,
                timeout,
                consent_deadline,
                nav_started,
            },
            FinishNavOutcome {
                arrived,
                read_encoding,
                blocked_before,
                run_hooks,
                applied_scriptlets,
            },
            events,
            context,
        ))
        .await
    }

    async fn dispatch_nav_hook(
        run_hooks: bool,
        page_id: &PageId,
        page: &OpenPage,
        stage: goodfetch_protocol::plugin::HookStageName,
        url: Option<&str>,
    ) -> Result<(), CallError> {
        if run_hooks {
            hooks::dispatch(page_id, page, stage, url).await?;
        }
        Ok(())
    }

    async fn finish_navigation(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        target: FinishNavTarget<'_>,
        outcome: FinishNavOutcome,
        events: &goodfetch_engine::events::Events,
        context: &CallContext,
    ) -> Result<Navigated, CallError> {
        use goodfetch_protocol::plugin::HookStageName;

        let mut response = outcome.arrived.response;
        Self::dispatch_nav_hook(
            outcome.run_hooks,
            page_id,
            page,
            HookStageName::AFTER_NAVIGATION,
            Some(response.url.as_str()),
        )
        .await?;
        // Every document a Session's navigation reached is judged in one
        // composed detection read (ADR 0140's C4, #3239): Block markers,
        // Page check / built-in detector / Wall detection, Consent prompt
        // runner first-pass state, and `document.characterSet`. Its Block
        // cause is classified first (ADRs 0088 and 0092), unless it checks
        // the browser and the Filter lists touched its navigation, which
        // loads it once more with blocking off (ADR 0047); then its Page
        // check (ADRs 0006 and 0092).
        page.owner.mark_document_judged(&response.request_id);
        let mut received = page
            .owner
            .response_answered_at(&response.request_id)
            .unwrap_or_else(|| page.clock.wall());
        let judging = arrival::judging(page, page_id, target.destination, self.blocks.as_ref());
        let DetectedNavigation {
            mut block,
            mut consent_observed,
            mut read,
        } = self
            .detect_navigation_with_deadline(
                page,
                &judging,
                &mut response,
                outcome.arrived.loader.as_deref(),
                outcome.read_encoding,
                &target.consent_deadline,
            )
            .await?;
        if block.is_none() {
            block = self
                .reclassify_replaced_navigation(
                    page,
                    &mut response,
                    &mut received,
                    &mut read,
                    &mut consent_observed,
                )
                .await;
        }
        let touched = page.owner.filter_lists_blocked() > outcome.blocked_before;
        let provenance = NavProvenance {
            blocked_before: outcome.blocked_before,
            applied_scriptlets: outcome.applied_scriptlets,
        };
        let operation = target.destination.operation();
        let navigated = if let Some(block) = block {
            let nav = BlockedNavContext {
                destination: target.destination,
                wait_until: target.wait_until,
                events,
                context,
            };
            let doc = BlockedNavDocument {
                response,
                block,
                touched,
                received,
            };
            self.finish_blocked_navigation(page_id, page, nav, doc, provenance)
                .await?
        } else {
            let first = Self::build_unblocked_first_load(
                &target,
                &judging,
                response,
                read,
                touched,
                consent_observed,
            )
            .await;
            Box::pin(self.settle_navigation(
                page_id,
                page,
                first,
                target.navigating == Navigating::Program,
                target.consent_deadline,
                provenance,
                events,
                context,
            ))
            .await?
        };
        Self::dispatch_nav_hook(
            outcome.run_hooks,
            page_id,
            page,
            HookStageName::PAGE_READY,
            navigated.response.as_ref().map(|resp| resp.url.as_str()),
        )
        .await?;
        record_navigation_timeline(page_id, page, operation, target.nav_started, &navigated).await;
        Ok(navigated)
    }

    async fn build_unblocked_first_load<'a>(
        target: &FinishNavTarget<'a>,
        judging: &recovery::Judging<'_>,
        response: PageResponse,
        mut read: recovery::NavigationRead,
        touched: bool,
        consent_observed: ConsentObserved,
    ) -> blocking_off::FirstLoad<'a> {
        let pool_state = read.take_pool_state();
        let judged = recovery::judge_with_read(judging, &response, read).await;
        blocking_off::FirstLoad {
            destination: target.destination,
            wait_until: target.wait_until,
            timeout: target.timeout,
            response,
            judged,
            block: None,
            touched,
            consent_observed,
            pool_state,
        }
    }

    async fn finish_blocked_navigation(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        nav: BlockedNavContext<'_>,
        doc: BlockedNavDocument,
        provenance: NavProvenance,
    ) -> Result<Navigated, CallError> {
        let BlockedNavContext {
            destination,
            wait_until,
            events,
            context,
        } = nav;
        let BlockedNavDocument {
            response,
            block,
            touched,
            received,
        } = doc;
        stop_wall_refetch_on_block(page, page_id, &response.url, block.cause.as_str()).await;
        if !block.checks_the_browser() {
            page.owner.discard_cached_navigation();
            return Err(blocked::blocked(block, &response, received));
        }
        let initial = challenge_ladder::ChallengeInitial {
            response,
            block,
            touched,
        };
        let (navigated, consent_observed) = Box::pin(self.run_challenge_ladder(
            page_id,
            page,
            destination,
            wait_until,
            initial,
            Some(events),
            context.form(),
        ))
        .await?;
        self.complete_settled_navigation(
            page_id,
            page,
            SettledNav {
                operation: destination.operation(),
                navigated,
                consent_observed,
                consent_deadline: ConsentDeadline::start_action(page),
                wait_until,
                pool_state: recovery::PoolStateRead::UnknownNeedsCapture,
                program_navigation: true,
            },
            provenance,
            context,
        )
        .await
    }

    /// Reclassifies a replaced document and updates `read` / `consent_observed`
    /// loaders when `response` advanced to a replacement document.
    async fn reclassify_replaced_navigation(
        &self,
        page: &OpenPage,
        response: &mut PageResponse,
        received: &mut std::time::SystemTime,
        read: &mut recovery::NavigationRead,
        consent_observed: &mut ConsentObserved,
    ) -> Option<Block> {
        let initial_request_id = response.request_id.clone();
        let block = self
            .reclassify_replaced_document(page, response, received, read.markers())
            .await;
        if response.request_id != initial_request_id {
            let replacement_loader = PageEvents::loader_of(&response.request_id).to_owned();
            record_navigation_observation(page, Some(&replacement_loader));
            read.set_loader(replacement_loader.clone());
            read.invalidate_pool_state();
            consent_observed.set_loader(replacement_loader);
        }
        block
    }

    /// When a fast inline JS redirect or challenge clearance script commits a
    /// replacement document before `detect_navigation` reads the initial DOM,
    /// fetches the initial response body via CDP and classifies it through the
    /// `BlockClassifier` seam instead of hardcoding rules in `goodfetch-page`.
    /// If the initial document was not a block, advances `response`/`received`
    /// to the replacement document and classifies it instead.
    async fn reclassify_replaced_document(
        &self,
        page: &OpenPage,
        response: &mut PageResponse,
        received: &mut std::time::SystemTime,
        markers: &[String],
    ) -> Option<Block> {
        if !crate::blocks::enabled(&page.run.identity)
            || self.blocks.markers(response.status).is_empty()
        {
            return None;
        }
        let (current_loader, current_response, current_received) = page.owner.current_document()?;
        if current_loader == PageEvents::loader_of(&response.request_id) {
            return None;
        }
        let block_plan = BlockPlan::new(&page.run, &page.driver, self.blocks.as_ref(), response);
        if !block_plan.markers.is_empty() {
            if let Some(body) = page.owner.response_body_text(&response.request_id).await {
                if let Some(found) = self.blocks.classify(response, block_plan.party, &body) {
                    return Some(found);
                }
            } else if current_response.url == response.url
                && current_response.status < 400
                && let Some(found) = self
                    .blocks
                    .classify_self_reloaded(response, block_plan.party)
            {
                return Some(found);
            }
        }
        page.owner
            .mark_document_judged(&current_response.request_id);
        *response = current_response;
        *received = current_received;
        let current_plan = BlockPlan::new(&page.run, &page.driver, self.blocks.as_ref(), response);
        current_plan.classify(response, markers)
    }

    /// Runs the shared post-settlement checks (consent verdict, wall ask
    /// verdict, Response cache commit, navigation Provenance, and page state
    /// persistence) once a navigation or its Challenge/recovery ladder passed.
    async fn complete_settled_navigation(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        settled: SettledNav,
        provenance: NavProvenance,
        context: &CallContext,
    ) -> Result<Navigated, CallError> {
        let SettledNav {
            operation,
            navigated,
            consent_observed,
            consent_deadline,
            wait_until,
            pool_state,
            program_navigation,
        } = settled;
        let NavProvenance {
            blocked_before,
            applied_scriptlets,
        } = provenance;
        // A consent wall the runner found on the navigation's document is
        // the navigation's, once the runner judged it (ADR 0048).
        let consent = match self
            .consent_verdict(
                page_id,
                page,
                consent_observed,
                consent_deadline,
                Some(context),
            )
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                page.owner.discard_cached_navigation();
                return Err(error);
            }
        };
        let wall = self.wall_ask_verdict(page_id, page, Some(context)).await?;
        if wait_until == WaitUntil::Commit {
            // `WaitUntil::Commit` returns before the document body finishes
            // transferring; discard any held cache entry so an unfinished or
            // cut document cannot enter the Response cache (ADR 0118, #4912).
            page.owner.discard_cached_navigation();
        } else {
            page.owner.commit_cached_navigation().await;
        }
        record_navigation_provenance(
            page_id,
            page,
            &navigated,
            blocked_before,
            applied_scriptlets,
        )
        .await;
        let header_sc = navigated
            .response
            .as_ref()
            .is_some_and(|response| has_set_cookie_header(&response.headers));
        let post_sc = page.owner.take_set_cookie_observed();
        let mut observation = match pool_state {
            recovery::PoolStateRead::Observed(state) => {
                crate::sessions::PoolNavigationObservation::Observed {
                    state,
                    saw_set_cookie: header_sc || post_sc,
                }
            }
            recovery::PoolStateRead::NotObserved | recovery::PoolStateRead::UnknownNeedsCapture => {
                crate::sessions::PoolNavigationObservation::UnknownNeedsCapture
            }
        };
        match consent {
            ConsentVerdictOutcome::Unchanged => {}
            ConsentVerdictOutcome::RunnerSettled => {
                observation = crate::sessions::PoolNavigationObservation::UnknownNeedsCapture;
            }
            ConsentVerdictOutcome::PausePersisted => {
                observation = crate::sessions::PoolNavigationObservation::AlreadyPersisted;
            }
        }
        match wall {
            WallAskOutcome::NoPause => {}
            WallAskOutcome::PauseDeclinedOrTimedOut => {
                observation = crate::sessions::PoolNavigationObservation::UnknownNeedsCapture;
            }
            WallAskOutcome::PausePersisted => {
                observation = crate::sessions::PoolNavigationObservation::AlreadyPersisted;
            }
        }
        if matches!(
            observation,
            crate::sessions::PoolNavigationObservation::AlreadyPersisted
        ) && post_sc
        {
            observation = crate::sessions::PoolNavigationObservation::UnknownNeedsCapture;
        }
        self.sessions
            .persist_pool_navigation_state(page_id, program_navigation, observation)
            .await;
        self.sessions
            .persist_page_state(
                page,
                crate::sessions::PersistContext::after_input(operation),
            )
            .await?;
        Ok(navigated)
    }

    /// Runs pre-send lease and lifecycle checks, send-window marking,
    /// `before_navigation` hooks, and departed-origin storage capture before
    /// launching the navigation request, returning whether hooks are configured.
    async fn prepare_before_goto(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        destination: Destination<'_>,
        navigating: Navigating,
        before_navigate: Option<BeforeNavigate<'_>>,
    ) -> Result<bool, CallError> {
        page.life
            .call(PageEvent::Read, async {
                check_lease(page, destination.operation())
            })
            .await?;
        if navigating == Navigating::Program {
            page.sending(destination.operation()).await?;
        }
        let run_hooks = hooks::has_any(page.run.identity.settings().map(RunSettings::resolved));
        run_before_navigation_hooks(page_id, page, destination, run_hooks, before_navigate).await?;
        // Capture cookies and localStorage for the departed origin before
        // navigating away so updates or removals made on the current origin
        // survive cross-origin navigation and recovery (#4784).
        self.persist_departed_before_goto(page_id, page, navigating, destination.operation())
            .await?;
        Ok(run_hooks)
    }

    /// Persists the departed origin's cookies and `localStorage` before
    /// navigating away, when `page_id` already holds a committed document
    /// (#4784, #4785).
    async fn persist_departed_before_goto(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        navigating: Navigating,
        operation: &'static str,
    ) -> Result<(), CallError> {
        if self.in_flight_gestures.is_active(page_id) {
            return Ok(());
        }
        if page.owner.current_document().is_some() {
            if navigating == Navigating::Program {
                let _ = page.owner.take_consent_intervened();
                self.sessions.persist_pool_page_state(page_id).await;
            }
            self.sessions
                .persist_page_state(
                    page,
                    crate::sessions::PersistContext::without_input(operation),
                )
                .await?;
        }
        Ok(())
    }

    /// Finishes the post-load checks of a navigation (blocking-off retry,
    /// Page check, consent wall verdict and wall ask verdict), committing or
    /// discarding any held main-frame Response cache entry accordingly
    /// (ADR 0046).
    #[expect(
        clippy::too_many_arguments,
        reason = "navigation settlement threads the original action deadline alongside provenance and call context"
    )]
    async fn settle_navigation(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        first: blocking_off::FirstLoad<'_>,
        program_navigation: bool,
        consent_deadline: ConsentDeadline,
        provenance: NavProvenance,
        events: &goodfetch_engine::events::Events,
        context: &CallContext,
    ) -> Result<Navigated, CallError> {
        let destination = first.destination;
        let wait_until = first.wait_until;
        let timeout = first.timeout;
        let (navigated, consent_observed, consent_deadline, pool_state, force_capture) =
            match Box::pin(self.unless_blocking_broke_it(
                page_id,
                page,
                first,
                &consent_deadline,
                events,
            ))
            .await
            {
                Ok((navigated, consent_observed, pool_state)) => (
                    navigated,
                    consent_observed,
                    consent_deadline,
                    pool_state,
                    program_navigation,
                ),
                Err(error) => {
                    page.owner.discard_cached_navigation();
                    let recovered = Box::pin(self.recover_logged_out(
                        page_id,
                        page,
                        destination,
                        wait_until,
                        page.driver.navigation_deadline(timeout)?,
                        error,
                        Some(events),
                        Some(context),
                    ))
                    .await?;
                    (
                        recovered,
                        ConsentObserved::None,
                        ConsentDeadline::start_action(page),
                        recovery::PoolStateRead::UnknownNeedsCapture,
                        true,
                    )
                }
            };
        self.complete_settled_navigation(
            page_id,
            page,
            SettledNav {
                operation: destination.operation(),
                navigated,
                consent_observed,
                consent_deadline,
                wait_until,
                pool_state,
                program_navigation: force_capture,
            },
            provenance,
            context,
        )
        .await
    }

    /// Returns the page's snapshotted `locator.test_id_attribute` (zero settings
    /// lookup per call; ADR 0140).
    pub(super) fn test_id_attribute(&self, page_id: &PageId) -> Arc<str> {
        self.sessions.test_id_attribute(page_id)
    }

    /// Answers a non-waiting strict question (`locator.is_visible`,
    /// `locator.is_hidden`) in one page read, never taking a Gesture turn and
    /// raising `target_not_unique` immediately on more than one match (ADR 0085).
    #[tracing::instrument(name = "page", level = "debug", skip_all, fields(page_id = %locator.page_id.0, operation = operation, run_id = tracing::field::Empty))]
    async fn ask(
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
    async fn count(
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
    async fn fill(&self, params: FillParams, context: &CallContext) -> Result<Acted, CallError> {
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
    fn bound_secret(
        &self,
        page: &OpenPage,
        placeholder: &str,
    ) -> Result<crate::placeholders::BoundSecret, CallError> {
        let (_, own) = self.sessions.own_settings(&page.session)?;
        let settings = page.run.identity.settings().map(|settings| {
            settings
                .resolved()
                .beneath(&own)
                .expect("invariant: the Session's own settings opened beneath its Run's")
        });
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
    async fn act(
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
    async fn act_outcome(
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
        let in_flight_gesture = self.in_flight_gestures.enter(locator.page_id.clone());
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
            self.pause_for_pending_code_source(locator.page_id.clone(), pending, context.form())
                .await?;
        }
        if outcome.password_filled {
            page.page_check.login.note_password_filled();
        }
        self.persist_pool_state_after_action(&locator.page_id, &page, &outcome.pool_state)
            .await;
        self.sessions
            .persist_page_state(
                &page,
                crate::sessions::PersistContext::after_input(operation),
            )
            .await?;
        Ok(outcome)
    }

    async fn pause_for_pending_code_source(
        &self,
        page_id: PageId,
        pending: crate::placeholders::PendingCodePause,
        form: Form,
    ) -> Result<(), CallError> {
        let pause_params = goodfetch_protocol::page::pause::PagePauseParams {
            page_id,
            reason: Some(pending.reason),
            until: None,
            timeout: None,
        };
        if let Err(error) = Box::pin(self.pause_with_origin(
            pause_params,
            form,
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
        Ok(())
    }

    async fn persist_pool_state_after_action(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        effect: &guard::PoolStateEffect,
    ) {
        if !self.sessions.should_persist_pool_session(&page.session) {
            return;
        }
        let needs_persist = match effect {
            guard::PoolStateEffect::Changed => {
                let _ = page.owner.take_set_cookie_observed();
                true
            }
            guard::PoolStateEffect::Unchanged => page.owner.take_set_cookie_observed(),
            guard::PoolStateEffect::Unchecked(target) => {
                page.owner.take_set_cookie_observed()
                    || page
                        .owner
                        .pool_state_changed(
                            target.as_deref(),
                            guard::CALL_SETTLED,
                            &guard::check::STANDALONE_SETTLED,
                        )
                        .await
                    || page.owner.take_set_cookie_observed()
            }
        };
        if needs_persist {
            self.sessions.persist_pool_page_state(page_id).await;
        }
    }

    /// Sends the request `params` names from its page's Session, through
    /// the browser-fetch tier, from a page of the Session the engine opens
    /// for it and closes after it, and answers its response, whose body the
    /// page's events keep, whole or as cut, for `response.body`.
    #[tracing::instrument(name = "page", level = "debug", skip_all, fields(page_id = %params.page_id.0, operation = PAGE_REQUEST.name, run_id = tracing::field::Empty, url.origin = goodfetch_engine::log::origin(&params.url)))]
    async fn request(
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
        let hop_set_cookie = crate::sync::AtomicBool::new(false);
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
            set_cookie_observed: Some(&hop_set_cookie),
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
        let fetched = match fetched {
            Ok(fetched) => fetched,
            Err(error) => {
                if hop_set_cookie.load(crate::sync::Ordering::Acquire) {
                    self.sessions
                        .persist_pool_session_cookies(&page.session)
                        .await;
                }
                return Err(page.life.withheld(error));
            }
        };
        // A page a program opened records what the response's robots.txt
        // says, beside the call, never before it (ADR 0086).
        self.sessions
            .read_robots_txt_for_response(&page, steps, &fetched.response.url);
        let kept = Self::store_requested_body(&page, fetched.body, &fetched.response).await?;
        page.owner
            .keep_requested_body(fetched.response.request_id.clone(), kept);
        if hop_set_cookie.load(crate::sync::Ordering::Acquire)
            || fetched.has_set_cookie
            || has_set_cookie_header(&fetched.response.headers)
        {
            self.sessions
                .persist_pool_session_cookies(&page.session)
                .await;
        }
        self.sessions
            .persist_page_state(
                &page,
                crate::sessions::PersistContext::after_input(PAGE_REQUEST.name),
            )
            .await?;
        Ok(fetched.response)
    }

    async fn store_requested_body(
        page: &OpenPage,
        body: browser_fetch::Body,
        response: &PageResponse,
    ) -> Result<Requested, CallError> {
        match body {
            browser_fetch::Body::Whole(bytes) => {
                let content_type = response.headers.get("content-type").map(String::as_str);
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
                Ok(Requested::Whole(handle))
            }
            browser_fetch::Body::Cut { received, expected } => Ok(Requested::Cut {
                url: response.url.clone(),
                received,
                expected,
            }),
        }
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
        let (_, own) = self.sessions.own_settings(&page.session)?;
        let settings = page.run.identity.settings().map(|settings| {
            settings
                .resolved()
                .beneath(&own)
                .expect("invariant: the Session's own settings opened beneath its Run's")
        });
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
    async fn evaluate_locator(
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
        if self.sessions.should_persist_pool_session(&page.session) {
            let _ = page.owner.take_set_cookie_observed();
            self.sessions
                .persist_pool_page_state(&locator.page_id)
                .await;
        }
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
    async fn evaluate(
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
        if self.sessions.should_persist_pool_session(&page.session)
            && (page_functions::state_changed(&returns) || page.owner.take_set_cookie_observed())
        {
            self.sessions.persist_pool_page_state(page_id).await;
        }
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
    async fn add_init_script(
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

    /// The open page `page_id` once no init script of its is on its way in
    /// or out, so that a call sent after `page.add_init_script`, a gesture
    /// or a navigation, meets the script registered, and one sent after its
    /// call was cancelled meets it removed, and once `Runtime` a `page.on` sent
    /// before the call asked for is on, so that what the call makes the page
    /// log is read live (ADR 0019); as [`Self::opened`] says. That wait counts
    /// inside the call's own limit, the deadline `limit` reads off the page,
    /// if it has one: past it the call raises `deadline_exceeded`, and what it
    /// spent is answered beside the page, for the call's work to take off
    /// what it allows.
    async fn open(
        &self,
        page_id: &PageId,
        limit: impl FnOnce(&OpenPage) -> Result<Option<Deadline>, CallError>,
        context: Option<&CallContext>,
    ) -> Result<(OpenPage, Duration), CallError> {
        if let Some(settling) = self.sessions.page_settling(page_id) {
            settling.await;
        }
        let mut spent = Duration::ZERO;
        if let Some(arming) = self.sessions.page_arming(page_id) {
            let page = self.sessions.page(page_id).await?;
            let started = page.clock.now();
            match limit(&page)? {
                Some(limit) => {
                    tokio::select! {
                        biased;
                        () = arming => {}
                        () = page.run.progress.sleep_unpaused(&page.clock, limit.duration()) => {
                            return Err(limit.exceeded(WaitedFor::BROWSER_ANSWER, limit.duration()));
                        }
                    }
                }
                None => arming.await,
            }
            spent = page.clock.now() - started;
        }
        Ok((self.opened(page_id, context).await?, spent))
    }

    /// The open page `page_id`, or `closed`; a failure a route's or a
    /// dialog handler left on it is raised here, by the page's next call,
    /// and so is the Block cause of a document a navigation no call waited
    /// for reached (ADR 0092).
    async fn opened(
        &self,
        page_id: &PageId,
        context: Option<&CallContext>,
    ) -> Result<OpenPage, CallError> {
        let mut page = self.sessions.page(page_id).await?;
        if page.owner.is_challenge_active() {
            if let Some(context) = context {
                page.life
                    .call(PageEvent::Read, async {
                        check_lease(&page, context.operation().name)
                    })
                    .await?;
            }
            tokio::select! {
                biased;
                () = page.owner.wait_until_challenge_idle() => {}
                () = page.life.terminal() => {}
            }
            page = self.sessions.page(page_id).await?;
        }
        if let Some(failure) = Self::left_failure(&page) {
            return Err(failure);
        }
        if let Some(context) = context {
            page.life
                .call(PageEvent::Read, async {
                    check_lease(&page, context.operation().name)
                })
                .await?;
        }
        let consent = self
            .consent_verdict(
                page_id,
                &page,
                ConsentObserved::None,
                ConsentDeadline::start_action(&page),
                context,
            )
            .await?;
        self.judge_unjudged(&page, page_id, None, context).await?;
        let wall = self.wall_ask_verdict(page_id, &page, context).await?;
        if (consent == ConsentVerdictOutcome::RunnerSettled
            || wall == WallAskOutcome::PauseDeclinedOrTimedOut)
            && self.sessions.should_persist_pool_session(&page.session)
        {
            let _ = page.owner.take_set_cookie_observed();
            self.sessions.persist_pool_page_state(page_id).await;
        }
        page.owner.ensure_fetch_if_wanted().await?;
        Ok(page)
    }

    /// Raises a Human pause when `wall.on_wall: ask` detected a Wall on a
    /// domain outside `wall.domains` (ADR 0052; ticket #757).
    async fn wall_ask_verdict(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        context: Option<&CallContext>,
    ) -> Result<WallAskOutcome, CallError> {
        let Some(ask) = page.owner.take_wall_ask() else {
            return Ok(WallAskOutcome::NoPause);
        };
        let form = context.map_or(Form::Catalog, CallContext::form);
        match Box::pin(self.pause_with_origin(
            goodfetch_protocol::page::pause::PagePauseParams {
                page_id: page_id.clone(),
                reason: Some(format!(
                    "wall ({:?}) on {}: approve reading past or decline",
                    ask.kind, ask.domain
                )),
                until: None,
                timeout: None,
            },
            form,
            goodfetch_protocol::run::PauseOrigin::Engine {
                step: goodfetch_protocol::run::EngineStep::Approval,
            },
        ))
        .await
        {
            Ok(_) => Ok(WallAskOutcome::PausePersisted),
            Err(error)
                if error.code() == goodfetch_protocol::connection::DEADLINE_EXCEEDED.name
                    || error.code()
                        == goodfetch_protocol::page::pause::HUMAN_PAUSE_DECLINED.name =>
            {
                trace::provenance_with(&page.run.trace, || {
                    serde_json::json!({
                        "action": "wall_ask_declined",
                        "page_id": page_id,
                        "session_id": &page.session,
                        "url": ask.url,
                        "domain": ask.domain,
                        "wall": goodfetch_protocol::wall::WallMarker {
                            kind: ask.kind,
                            vendor: None,
                        },
                    })
                })
                .await;
                Ok(WallAskOutcome::PauseDeclinedOrTimedOut)
            }
            Err(error) => Err(error),
        }
    }

    /// Runs a navigation's one composed detection read on `response`,
    /// populating `response.encoding` when `read_encoding` is true and
    /// classifying its Block cause from the markers found (ADR 0140's C4,
    /// #3239).
    async fn detect_navigation(
        &self,
        page: &OpenPage,
        judging: &recovery::Judging<'_>,
        response: &mut PageResponse,
        loader: Option<&str>,
        read_encoding: bool,
    ) -> Result<DetectedNavigation, CallError> {
        let deadline = ConsentDeadline::start_action(page);
        self.detect_navigation_with_deadline(
            page,
            judging,
            response,
            loader,
            read_encoding,
            &deadline,
        )
        .await
    }

    async fn detect_navigation_with_deadline(
        &self,
        page: &OpenPage,
        judging: &recovery::Judging<'_>,
        response: &mut PageResponse,
        loader: Option<&str>,
        read_encoding: bool,
        consent_deadline: &ConsentDeadline,
    ) -> Result<DetectedNavigation, CallError> {
        let block_plan = BlockPlan::new(&page.run, &page.driver, self.blocks.as_ref(), response);
        let resolved_loader = loader.or_else(|| Some(PageEvents::loader_of(&response.request_id)));
        let consent = if ConsentHandling::of(&page.run.identity) == ConsentHandling::Off {
            recovery::ConsentCheck::Off
        } else {
            let wait_limit = consent_deadline.remaining(page.clock);
            recovery::ConsentCheck::On {
                loader: resolved_loader,
                wait_limit,
            }
        };
        let pool_state = if self.sessions.should_persist_pool_session(&page.session) {
            recovery::PoolStateWatch::Observe
        } else {
            recovery::PoolStateWatch::Off
        };
        let mut read = recovery::detect(
            judging,
            response,
            recovery::DetectionPlan {
                markers: block_plan.markers,
                consent,
                read_encoding,
                loader: resolved_loader,
                pool_state,
            },
        )
        .await?;
        if read_encoding {
            response.encoding = read.take_encoding();
            if let Some(encoding) = response.encoding.as_deref() {
                page.owner
                    .record_document_encoding(&response.request_id, encoding);
            }
        }
        let consent_observed = if read.consent_actively_detecting() {
            ConsentObserved::Detected {
                loader: resolved_loader.map(str::to_owned),
            }
        } else if read.consent_detected() {
            ConsentObserved::Settled {
                loader: resolved_loader.map(str::to_owned),
            }
        } else {
            ConsentObserved::None
        };
        let block = block_plan.classify(response, read.markers());
        Ok(DetectedNavigation {
            block,
            consent_observed,
            read,
        })
    }

    /// Formats a `blocked` error for `block` on `response`, recording the
    /// response's wall-clock arrival time from `page`'s owner (#4784).
    fn blocked_error(page: &OpenPage, block: Block, response: &PageResponse) -> CallError {
        let received = page
            .owner
            .response_answered_at(&response.request_id)
            .unwrap_or_else(|| page.clock.wall());
        blocked::blocked(block, response, received)
    }

    /// Raises the consent wall the Consent prompt runner left in the main
    /// document of `page`, the page `page_id`, once, after waiting, within
    /// `deadline` (the original action deadline), for the verdict on a prompt
    /// the runner's first pass there found (ADR 0048, 2026-12-12; #4924):
    /// `consent_observed` is what `recovery`'s composed detection read saw on
    /// this navigation. On deadline expiry returns non-retryable
    /// `deadline_exceeded`, inferring neither clearance nor a Wall and leaving
    /// the pending check alive for a late verdict on the same document.
    async fn consent_verdict(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        consent_observed: ConsentObserved,
        deadline: ConsentDeadline,
        context: Option<&CallContext>,
    ) -> Result<ConsentVerdictOutcome, CallError> {
        let form = context.map_or(Form::Catalog, CallContext::form);
        let had_active_pending =
            consent_observed.is_active_detection() || page.owner.has_pending_consent();
        let detected_loader = if consent_observed.is_observed() {
            let loader = consent_observed.into_loader();
            page.owner
                .note_consent_detected_in_frame(page.driver.main_frame(), loader.as_deref());
            loader
        } else {
            None
        };
        let waited = tokio::select! {
            biased;
            waited = page.owner.await_consent_verdict_until(
                detected_loader.as_deref(),
                deadline.end(),
                page.clock,
            ) => waited,
            () = page.life.terminal() => VerdictWait::Retired,
        };
        match waited {
            VerdictWait::TimedOut => {
                tracing::debug!(
                    page_id = %page_id.0,
                    "the Consent prompt runner gave no verdict on a prompt it found within the action deadline"
                );
                return Err(deadline.exceeded(page.clock));
            }
            VerdictWait::Retired => {
                page.life.call(PageEvent::Read, async { Ok(()) }).await?;
                recovery::flush_deferred_provenance(&page.run, page_id, detected_loader.as_deref())
                    .await;
                let intervened = page.owner.take_consent_intervened();
                return Ok(if had_active_pending || intervened {
                    ConsentVerdictOutcome::RunnerSettled
                } else {
                    ConsentVerdictOutcome::Unchanged
                });
            }
            VerdictWait::Settled => {}
        }
        recovery::flush_deferred_provenance(&page.run, page_id, detected_loader.as_deref()).await;
        if let Some(outcome) =
            Box::pin(self.resolve_consent_ask(page_id, page, form, context)).await?
        {
            let _ = page.owner.take_consent_intervened();
            return Ok(outcome);
        }
        self.consent_wall(page_id)?;
        let intervened = page.owner.take_consent_intervened();
        Ok(if had_active_pending || intervened {
            ConsentVerdictOutcome::RunnerSettled
        } else {
            ConsentVerdictOutcome::Unchanged
        })
    }

    /// Runs a `consent.on_wall: ask` Human pause when one is pending on `page`,
    /// always recording observed consent acceptance/unconfirmed scope before
    /// `judge_after_pause` (on approval) or before restoring the wall/returning
    /// the error (on decline, timeout, or error) (#1615).
    async fn resolve_consent_ask(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        form: Form,
        context: Option<&CallContext>,
    ) -> Result<Option<ConsentVerdictOutcome>, CallError> {
        let Some((domain, wall)) = page.owner.take_consent_ask() else {
            return Ok(None);
        };
        let before = crate::consent::snapshot_consent_state(&page.driver).await;
        let paused = match Box::pin(self.pause_consent_wall(
            goodfetch_protocol::page::pause::PagePauseParams {
                page_id: page_id.clone(),
                reason: Some(format!(
                    "consent wall on {domain}: approve accepting consent or decline"
                )),
                until: None,
                timeout: None,
            },
            form,
            domain.clone(),
        ))
        .await
        {
            Ok(paused) => paused,
            Err(error) => {
                let loader_id = page.owner.current_document().map(|(loader, _, _)| loader);
                let target = ConsentPauseTarget {
                    page_id,
                    session_id: &page.session,
                    run: &page.run,
                    driver: &page.driver,
                    accepted_consent: &page.accepted_consent,
                    domain: &domain,
                    loader_id: loader_id.as_deref(),
                    person: None,
                    surface: context.map(CallContext::surface),
                };
                let state_changed = record_consent_pause_outcome(
                    &target,
                    before.as_ref(),
                    ConsentPauseEnd::Unapproved,
                )
                .await;
                if state_changed {
                    let _ = self
                        .sessions
                        .persist_recorded_source(
                            &page.session,
                            crate::sessions::PersistContext::after_input(
                                context.map_or("consent.on_wall", |c| c.operation().name),
                            ),
                        )
                        .await;
                }
                if error.code() == goodfetch_protocol::connection::DEADLINE_EXCEEDED.name
                    || error.code() == goodfetch_protocol::page::pause::HUMAN_PAUSE_DECLINED.name
                {
                    if let Some(wall) = wall {
                        page.owner.put_consent_wall(wall);
                    }
                    self.consent_wall(page_id)?;
                }
                return Err(error);
            }
        };
        let loader_id = page.owner.current_document().map(|(loader, _, _)| loader);
        let target = ConsentPauseTarget {
            page_id,
            session_id: &page.session,
            run: &page.run,
            driver: &page.driver,
            accepted_consent: &page.accepted_consent,
            domain: &domain,
            loader_id: loader_id.as_deref(),
            person: paused.person.as_deref(),
            surface: context.map(CallContext::surface),
        };
        let state_changed =
            record_consent_pause_outcome(&target, before.as_ref(), ConsentPauseEnd::Approved).await;
        if state_changed {
            self.sessions
                .persist_recorded_source(
                    &page.session,
                    crate::sessions::PersistContext::after_input(
                        context.map_or("consent.on_wall", |c| c.operation().name),
                    ),
                )
                .await?;
        }
        // Judge after recording `accepted_consent` so both `judge_unjudged_once`'s
        // non-pool `persist_page_state` and subsequent pool persistence see the
        // recorded consent scope (#1615).
        self.judge_after_pause(page, page_id).await?;
        // Persist crawl pool Session state ONLY after
        // `record_consent_pause_outcome` has recorded any accepted consent
        // items or marked unconfirmed scope so `finish_pool_state_write`
        // strips unapproved domains and withholds unconfirmed saves (#1615).
        if self.sessions.should_persist_pool_session(&page.session) {
            let _ = page.owner.take_set_cookie_observed();
            self.sessions.persist_pool_page_state(page_id).await;
        }
        Ok(Some(ConsentVerdictOutcome::PausePersisted))
    }

    /// Raises the consent wall the Consent prompt runner left in the
    /// document the page `page_id` holds, once (ADR 0048).
    fn consent_wall(&self, page_id: &PageId) -> Result<(), CallError> {
        let walled = self
            .sessions
            .page_owner(page_id)
            .and_then(|owner| blocked::consent_wall(&owner));
        walled.map_or(Ok(()), Err)
    }

    /// Judges the document the main frame of `page`, the page `page_id`,
    /// committed last, unless a call judged it already, without running the
    /// lost-login recovery ladder or Challenge ladder (used after a Human pause
    /// ends so pause and ladders never recurse).
    async fn judge_unjudged_once(
        &self,
        page: &OpenPage,
        page_id: &PageId,
        waiting: Option<&'static str>,
        pool_persist: PoolPersist,
    ) -> Result<(), UnjudgedOutcome> {
        let Some((response, received, requested)) = page.owner.take_unjudged_document() else {
            return Ok(());
        };
        record_navigation_observation(page, Some(PageEvents::loader_of(&response.request_id)));
        record_scriptlets_for_url(page_id, page, &response.url, None).await;
        let block_plan = BlockPlan::new(&page.run, &page.driver, self.blocks.as_ref(), &response);
        let judging =
            arrival::judging_unsent(page, page_id, &requested, waiting, self.blocks.as_ref());
        let detected = recovery::detect(
            &judging,
            &response,
            recovery::DetectionPlan {
                markers: block_plan.markers,
                consent: recovery::ConsentCheck::Off,
                read_encoding: false,
                loader: Some(PageEvents::loader_of(&response.request_id)),
                pool_state: recovery::PoolStateWatch::Off,
            },
        )
        .await
        .map_err(UnjudgedOutcome::Error)?;
        if let Some(block) = block_plan.classify(&response, detected.markers()) {
            stop_wall_refetch_on_block(page, page_id, &response.url, block.cause.as_str()).await;
            page.owner.discard_cached_navigation();
            if block.checks_the_browser() {
                return Err(UnjudgedOutcome::Challenge {
                    initial: Box::new(challenge_ladder::ChallengeInitial {
                        response,
                        block,
                        touched: false,
                    }),
                    requested,
                });
            }
            return Err(UnjudgedOutcome::Error(blocked::blocked(
                block, &response, received,
            )));
        }
        match recovery::judge_with_read(&judging, &response, detected).await {
            Ok(()) => {
                page.life
                    .call(PageEvent::Read, async {
                        check_lease(page, waiting.unwrap_or(PAGE_GOTO.name))
                    })
                    .await
                    .map_err(UnjudgedOutcome::Error)?;
                page.owner.commit_cached_navigation().await;
                if pool_persist == PoolPersist::Persist
                    && self.sessions.should_persist_pool_session(&page.session)
                {
                    let _ = page.owner.take_set_cookie_observed();
                    self.sessions.persist_pool_page_state(page_id).await;
                }
                self.sessions
                    .persist_page_state(
                        page,
                        crate::sessions::PersistContext::after_input(
                            waiting.unwrap_or(PAGE_GOTO.name),
                        ),
                    )
                    .await
                    .map_err(UnjudgedOutcome::Error)?;
                Ok(())
            }
            Err(error) => {
                page.owner.discard_cached_navigation();
                Err(UnjudgedOutcome::Recoverable { error, requested })
            }
        }
    }

    /// Judges the document the main frame of `page`, the page `page_id`,
    /// committed last, unless a call judged it already, as every page of a
    /// Session is judged (ADRs 0006 and 0092): its Block cause first (running
    /// the Challenge ladder on a Challenge or Captcha), then its Page check
    /// (with lost-login recovery ladder on `logged_out`).
    fn judge_unjudged<'a>(
        &'a self,
        page: &'a OpenPage,
        page_id: &'a PageId,
        waiting: Option<&'static str>,
        context: Option<&'a CallContext>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), CallError>> + Send + 'a>>
    {
        Box::pin(async move {
            match self
                .judge_unjudged_once(page, page_id, waiting, PoolPersist::Persist)
                .await
            {
                Ok(()) => Ok(()),
                Err(UnjudgedOutcome::Challenge { initial, requested }) => {
                    let events = context.map(CallContext::events);
                    let form = context.map_or(Form::Catalog, CallContext::form);
                    let (_, consent_observed) = Box::pin(self.run_challenge_ladder(
                        page_id,
                        page,
                        Destination::Url(&requested),
                        WaitUntil::Load,
                        *initial,
                        events,
                        form,
                    ))
                    .await?;
                    self.finish_unjudged_recovery(page_id, page, consent_observed, context)
                        .await
                }
                Err(UnjudgedOutcome::Recoverable { error, requested }) => {
                    let events = context.map(CallContext::events);
                    let deadline = page.driver.navigation_deadline(None)?;
                    Box::pin(self.recover_logged_out(
                        page_id,
                        page,
                        Destination::Url(&requested),
                        WaitUntil::Load,
                        deadline,
                        error,
                        events,
                        context,
                    ))
                    .await?;
                    self.finish_unjudged_recovery(page_id, page, ConsentObserved::None, context)
                        .await
                }
                Err(UnjudgedOutcome::Error(error)) => Err(error),
            }
        })
    }

    /// Runs `consent_verdict`, commits any held response cache entry, and
    /// persists pool Session state after `judge_unjudged`'s Challenge or
    /// Recoverable ladder succeeds (#1615).
    async fn finish_unjudged_recovery(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        consent_observed: ConsentObserved,
        context: Option<&CallContext>,
    ) -> Result<(), CallError> {
        let consent = match self
            .consent_verdict(
                page_id,
                page,
                consent_observed,
                ConsentDeadline::start_action(page),
                context,
            )
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                page.owner.discard_cached_navigation();
                return Err(error);
            }
        };
        page.owner.commit_cached_navigation().await;
        if self.sessions.should_persist_pool_session(&page.session)
            && (consent != ConsentVerdictOutcome::PausePersisted
                || page.owner.take_set_cookie_observed())
        {
            let _ = page.owner.take_set_cookie_observed();
            self.sessions.persist_pool_page_state(page_id).await;
        }
        Ok(())
    }

    /// Judges, for a wait such as `page.wait_for_url` that waited for the
    /// navigation of the page `page_id`, the document it reached: its
    /// Block cause and its Page check (ADRs 0006 and 0092).
    async fn judge_waited(
        &self,
        page_id: &PageId,
        operation: &'static str,
        context: &CallContext,
    ) -> Result<(), CallError> {
        let page = self.sessions.page(page_id).await?;
        self.judge_unjudged(&page, page_id, Some(operation), Some(context))
            .await
    }

    /// The failure a route's handler, or else a dialog handler, left on
    /// `page` for the call it blocked or its next call.
    fn left_failure(page: &OpenPage) -> Option<CallError> {
        page.owner.take_left_failure()
    }

    /// The formats the request names, read from one serialization of the
    /// page's document, its shadow roots included, on a blocking thread of
    /// its Run's, the Clean-up rules of its Session applied before the main
    /// content (ADR 0047), on a document a fetch tier served those of its
    /// Reads the page's current HTML document: on a document tier, returns the
    /// already-decoded HTML directly with zero parses or CPU hand-offs; on a
    /// browser tier, serializes the live DOM via [`page_reads::document`].
    #[tracing::instrument(name = "page", level = "debug", skip_all, fields(page_id = %params.page_id.0, operation = PAGE_CONTENT.name, run_id = tracing::field::Empty))]
    async fn content(
        &self,
        params: PageContentParams,
        context: Option<&CallContext>,
    ) -> Result<PageContent, CallError> {
        if let Some(served) = self.product.document(&params.page_id) {
            tracing::Span::current().record("run_id", served.run.identity.id().as_str());
            return Ok(PageContent {
                content: served.html.to_string(),
            });
        }
        let deadline = |page: &OpenPage| page.driver.navigation_deadline(None);
        let (page, _) = self.open(&params.page_id, deadline, context).await?;
        tracing::Span::current().record("run_id", page.run.identity.id().as_str());
        let cdp = CdpPage::of(&page.driver);
        let for_model = context.is_some_and(CallContext::acts_for_model);
        let document = page
            .life
            .call(
                PageEvent::read(for_model),
                page_reads::document(&cdp, page.run.identity.settings()),
            )
            .await?;
        Ok(PageContent {
            content: Serialization::Dom.as_content(&document.html),
        })
    }

    /// Run, as in every tier; Provenance records each call with the rules'
    /// version and what they removed (G6).
    #[tracing::instrument(name = "page", level = "debug", skip_all, fields(page_id = %params.page_id.0, operation = PAGE_FORMATS.name, run_id = tracing::field::Empty))]
    async fn formats(
        &self,
        params: FormatsParams,
        context: Option<&CallContext>,
    ) -> Result<PageFormats, CallError> {
        if let Some(served) = self.product.document(&params.page_id) {
            validate_html_page_formats(&params.formats)?;
            return self
                .served_formats(
                    &params.page_id,
                    params.formats,
                    params.resolve.as_ref(),
                    params.selection.as_ref(),
                    &served,
                )
                .await;
        }
        let deadline = |page: &OpenPage| page.driver.navigation_deadline(None);
        let (page, _) = self.open(&params.page_id, deadline, context).await?;
        tracing::Span::current().record("run_id", page.run.identity.id().as_str());
        validate_html_page_formats(&params.formats)?;
        let cdp = CdpPage::of(&page.driver);
        let for_model = context.is_some_and(CallContext::acts_for_model);
        let document = page
            .life
            .call(
                PageEvent::read(for_model),
                page_reads::document(&cdp, page.run.identity.settings()),
            )
            .await?;
        self.read_browser_formats(&page, params, document).await
    }

    /// Reads requested formats from an already-serialized browser `document`,
    /// running the built-in analysis pass and finishing through any configured
    /// Extractor Plugin.
    async fn read_browser_formats(
        &self,
        page: &OpenPage,
        params: FormatsParams,
        document: SerializedDocument,
    ) -> Result<PageFormats, CallError> {
        let (request, resolve, selection) = (params.formats, params.resolve, params.selection);
        let (_, session) = self.sessions.own_settings(&page.session)?;
        let resolved = page.run.identity.settings().map(RunSettings::resolved);
        let label = page.driver.value().extractor();
        let (plugin, read_request, raw) = plugin_extractor::chosen_for_html(
            &page.run,
            plugin_extractor::HtmlPluginChoice {
                asked: request,
                resolve: resolve.as_ref(),
                selection: selection.as_ref(),
                resolved,
                session: &session,
                label,
                page: &page.settings,
            },
        )
        .await?;
        let extractor = extractor::chosen(resolved, (&session, label), &page.settings);
        let measure = page
            .run
            .trace
            .logs_provenance()
            .then(|| clean_up::ShareMeasure::of(resolved));
        let cosmetic = page.owner.cosmetic_rules();
        let clean_up_version = cosmetic.as_ref().map(|c| c.version.clone());
        let hidden = page.owner.runner_hidden();
        let work = page.run.identity.metrics().counted_work().clone();
        let resolve_needs_plugin =
            plugin.is_some() && plugin_extractor::resolve_needs_main(resolve.as_ref());
        let resolve_for_built_in = (!resolve_needs_plugin).then(|| resolve.clone()).flatten();
        let selection_for_built_in = (plugin.is_none()
            || request.passages_content() == goodfetch_protocol::page::MarkdownContent::Full)
            .then(|| selection.clone())
            .flatten();
        let needs_plugin_digest = plugin.is_some()
            && (((request.passages.is_some() || selection.is_some())
                && request.passages_content() != goodfetch_protocol::page::MarkdownContent::Full)
                || resolve_needs_plugin);
        let (read_result, raw, source_digest) = page
            .run
            .identity
            .owner()
            .analysis(page.run.identity.metrics().counted_work(), move || {
                let raw = raw.then(|| Serialization::Dom.as_content(&document.html));
                let source_digest = needs_plugin_digest
                    .then(|| goodfetch_extractor::source_sha256(document.html.as_bytes()));
                let read = clean_up::read_with_options(
                    clean_up::ReadRequest {
                        document: &document,
                        kept: None,
                        serialization: Serialization::Dom,
                        request: read_request,
                        extractor: extractor.extractor(),
                        measure,
                        cosmetic: cosmetic.as_ref(),
                        hidden: &hidden,
                        work: &work,
                    },
                    resolve_for_built_in.as_ref(),
                    selection_for_built_in.as_ref(),
                );
                (read, raw, source_digest)
            })
            .await;
        let (formats, read) = read_result.map_err(|details| passage_invalid_error(&details))?;
        if let Some(read) = read {
            page.owner.record_removed_fields(read.removed_fields());
            if let Some(entry) = read.entry(&params.page_id, Some(&page.session)) {
                record_formats_provenance(page, entry).await;
            }
        }
        plugin_extractor::answered(plugin_extractor::AnsweredInput {
            run: &page.run,
            plugin: plugin.as_deref(),
            asked: request,
            resolve,
            selection,
            read: formats,
            raw,
            source_digest,
            clean_up_version,
        })
        .await
    }

    /// Reads `request` from a fetch-tier `served` document, using any
    /// pre-computed formats ahead and recording removed fields and Provenance.
    async fn served_formats(
        &self,
        page_id: &PageId,
        request: FormatsRequest,
        resolve: Option<&goodfetch_protocol::page::PassageRef>,
        selection: Option<&goodfetch_protocol::page::PassageSelection>,
        served: &crate::page_value::ServedDocument,
    ) -> Result<PageFormats, CallError> {
        let identity = &served.run.identity;
        tracing::Span::current().record("run_id", identity.id().as_str());
        // Formats read ahead in the document's hand-off answer a call
        // asking for them (issue 2189).
        if resolve.is_none()
            && selection.is_none()
            && let Some(ahead) = &served.formats
            && let Some(formats) = ahead.answers(request)
        {
            served.removed_fields.record(ahead.removed_fields());
            if served.run.trace.logs_provenance()
                && let Some(entry) = ahead.entry(page_id)
            {
                trace::provenance(&served.run.trace, entry).await;
            }
            return Ok(formats.clone());
        }
        let document = SerializedDocument {
            html: served.html.clone(),
            url: served.url.as_str().to_owned(),
            base_url: served.base_url.as_str().to_owned(),
        };
        let resolved = identity.settings().map(RunSettings::resolved);
        let extractor = extractor::served(resolved, served.extractor);
        let measure = served
            .run
            .trace
            .logs_provenance()
            .then(|| clean_up::ShareMeasure::of(resolved));
        let reads_nothing =
            clean_up::reads_nothing(&request) && resolve.is_none() && selection.is_none();
        // A request that reads nothing takes no cosmetic rule, so it
        // loads no Filter list (#2573).
        let cosmetic = if reads_nothing {
            None
        } else {
            self.interception
                .served_cosmetic(&interception_run(&served.run))
                .await
        };
        let work = identity.metrics().counted_work().clone();
        let resolve_owned = resolve.cloned();
        let selection_owned = selection.cloned();
        let read = move |kept: Option<&ParsedHtml>| {
            clean_up::read_with_options(
                clean_up::ReadRequest {
                    document: &document,
                    kept,
                    serialization: Serialization::Served,
                    request,
                    extractor: extractor.extractor(),
                    measure,
                    cosmetic: cosmetic.as_ref(),
                    hidden: &[],
                    work: &work,
                },
                resolve_owned.as_ref(),
                selection_owned.as_ref(),
            )
        };
        // A page whose handler's reads keep its untouched tree reads a
        // copy of it, on its owner (ADR 0138); any other parses it.
        let read_result = match &served.tree {
            // A request that reads nothing of the page needs no tree
            // and no blocking thread (issue 2189).
            _ if reads_nothing => read(None),
            // Its tree is gone only as its Run stops, or after a read
            // of it panicked.
            Some(tree) => tree
                .read(move |kept| read(Some(kept)))
                .await
                .ok_or_else(|| sessions::page_closed(page_id))?,
            None => {
                let counted = identity.metrics().counted_work();
                identity.owner().analysis(counted, move || read(None)).await
            }
        };
        let (formats, read) = read_result.map_err(|details| passage_invalid_error(&details))?;
        if let Some(read) = read {
            served.removed_fields.record(read.removed_fields());
            if let Some(entry) = read.entry(page_id, None) {
                trace::provenance(&served.run.trace, entry).await;
            }
        }
        Ok(formats)
    }

    /// The fields `params` declares, read from the browser page's document
    /// in one engine read (ADR 0147): each locator found by the page itself,
    /// as a served document's tree finds it, and each value read by the
    /// extractor's `fields` module. A field the page's Run refuses, or a
    /// locator the page does not read, is `invalid_params`. A page a fetch
    /// tier served answers `page.read` itself, never reaching here.
    #[tracing::instrument(name = "page", level = "debug", skip_all, fields(page_id = %params.page_id.0, operation = PAGE_READ.name, run_id = tracing::field::Empty))]
    async fn read_fields(
        &self,
        params: PageReadParams,
        context: &CallContext,
    ) -> Result<PageRead, CallError> {
        let (page, _) = self
            .open(
                &params.page_id,
                |page| page.driver.navigation_deadline(None),
                Some(context),
            )
            .await?;
        tracing::Span::current().record("run_id", page.run.identity.id().as_str());
        let work = page.run.identity.metrics().counted_work();
        for (name, field) in &params.fields {
            goodfetch_extractor::fields::check(name, field, work).map_err(|sentence| {
                CallError::protocol(ProtocolFailure::InvalidParams, sentence)
            })?;
        }
        let declared = goodfetch_extractor::fields::Fields::of(&params.fields, work);
        let read_event = PageEvent::read(context.acts_for_model());
        let reading = page
            .life
            .call(read_event, page.owner.reads())
            .await?
            .counting(Row::PageFieldReadCommands);
        // A document replaced under the read is read once more in the next
        // one, as `page.evaluate`'s is.
        let mut answer = None;
        for _ in 0..2 {
            answer = page
                .life
                .call(
                    read_event,
                    reading.in_page(
                        fields::READ,
                        fields::argument(&params.fields),
                        PAGE_READ.name,
                    ),
                )
                .await?;
            if answer.is_some() {
                break;
            }
        }
        let answer = answer.ok_or_else(|| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                format!(
                    "The page's document went, or its fields' read threw, twice in a row as `{}` read it.",
                    PAGE_READ.name
                ),
            )
        })?;
        let answered = fields::answered(&answer, &params.fields, PAGE_READ.name)?;
        let read = declared.read_at(answered.found, &answered.base_url, page.observed_at());
        Ok(PageRead {
            values: read.values,
            value_transforms: read.transforms,
            unread: read.unread,
        })
    }
}

/// Ends Wall refetching for `url`'s domain when this Session previously
/// cleared site data for that domain and later hit any Block cause or
/// Challenge (ADR 0052:91-94).
async fn stop_wall_refetch_on_block(page: &OpenPage, page_id: &PageId, url: &str, cause: &str) {
    let Some(domain) = crate::interception::domain_key(url) else {
        return;
    };
    if page.run.walls.session_cleared(&page.session, &domain) && !page.run.walls.is_stopped(&domain)
    {
        crate::walls::record_refetch_stop(&page.run, &page.session, page_id, url, &domain, cause)
            .await;
    }
}

/// Installs matching Filter-list scriptlets for `destination` when
/// `filter_lists.page_scriptlets` is enabled on `page`.
async fn prepare_navigation_scriptlets(
    page: &OpenPage,
    destination: Destination<'_>,
) -> Option<crate::interception::AppliedScriptlets> {
    match destination {
        Destination::Url(url) => page.owner.prepare_page_scriptlets(url).await,
        _ => None,
    }
}

/// Records Filter-list blocking and scriptlet Provenance for `navigated`.
async fn record_navigation_provenance(
    page_id: &PageId,
    page: &OpenPage,
    navigated: &Navigated,
    blocked_before: u64,
    applied_scriptlets: Option<crate::interception::AppliedScriptlets>,
) {
    record_page_blocking(page_id, page, navigated, blocked_before).await;
    record_page_scriptlets(page_id, page, navigated, applied_scriptlets).await;
}

/// Records in Provenance whether Filter-list blocking was on for `navigated`'s
/// document, which Clean-up rules version applied, and how many requests the
/// Filter lists blocked during its load (ADR 0047).
async fn record_page_blocking(
    page_id: &PageId,
    page: &OpenPage,
    navigated: &Navigated,
    blocked_before: u64,
) {
    let Some(response) = &navigated.response else {
        return;
    };
    let blocking = page.owner.filter_lists_for(&response.url) == crate::interception::Lists::On;
    let blocked_requests = if blocking {
        page.owner
            .filter_lists_blocked()
            .saturating_sub(blocked_before)
    } else {
        0
    };
    let loader_id = PageEvents::loader_of(&response.request_id);
    trace::provenance_with(&page.run.trace, || {
        serde_json::json!({
            "action": "page_blocking",
            "page_id": page_id,
            "loader_id": loader_id,
            "session_id": &page.session,
            "url": &response.url,
            "actor": crate::navigation_provenance::ProvenanceActor::OrdinaryFiltering,
            "blocking": blocking,
            "clean_up_rules": blocking.then(|| page.owner.filter_lists_version()).flatten(),
            "blocked_requests": blocked_requests,
        })
    })
    .await;
}

/// Records in Provenance (and the Audit log for extra-list scriptlets) the
/// Filter-list scriptlets installed for `navigated`'s document, attributing
/// extra-list scriptlets to the configuration layer that set
/// `filter_lists.extra` (ADR 0047).
async fn record_page_scriptlets(
    page_id: &PageId,
    page: &OpenPage,
    navigated: &Navigated,
    applied: Option<crate::interception::AppliedScriptlets>,
) {
    let Some(response) = &navigated.response else {
        return;
    };
    record_scriptlets_for_url(page_id, page, &response.url, applied).await;
}

/// Records Provenance and Audit entries for the scriptlets that applied to
/// `url`, preferring any scriptlets prepared during intercepted navigation
/// (redirects, reloads, history, link clicks) over `fallback`.
async fn record_scriptlets_for_url(
    page_id: &PageId,
    page: &OpenPage,
    url: &str,
    fallback: Option<crate::interception::AppliedScriptlets>,
) {
    let applied = page
        .owner
        .take_pending_scriptlets()
        .map(|(_, applied)| applied)
        .or(fallback);
    let Some(applied) = applied else {
        return;
    };
    if !applied.built_in.is_empty() {
        trace::provenance_with(&page.run.trace, || {
            serde_json::json!({
                "action": "page_scriptlets",
                "page_id": page_id,
                "session_id": &applied.session_id,
                "url": url,
                "source": "filter_lists",
                "invocations": applied.built_in,
            })
        })
        .await;
    }
    if !applied.extra.is_empty()
        && let Some(layer) = applied.extra_layer
    {
        trace::provenance_with(&page.run.trace, || {
            serde_json::json!({
                "action": "page_scriptlets",
                "page_id": page_id,
                "session_id": &applied.session_id,
                "url": url,
                "source": "extra",
                "configured_by": layer.as_str(),
                "layer": layer,
                "invocations": &applied.extra,
            })
        })
        .await;
        let origin = goodfetch_engine::audit::Origin {
            actor: goodfetch_protocol::audit::Actor::Engine,
            surface: None,
            layer: Some(layer),
            run_id: Some(page.run.identity.id().clone()),
        };
        let _ = page
            .run
            .engine
            .audit()
            .record(
                &origin,
                &goodfetch_protocol::audit::FILTER_LIST_EXTRA_SCRIPTLETS,
                serde_json::json!({
                    "page_id": page_id,
                    "session_id": &applied.session_id,
                    "url": url,
                    "layer": layer,
                    "invocations": applied.extra,
                }),
                page.run.identity.clock().timestamp(),
            )
            .await;
    }
}

/// Observed outcome after a person finishes a `consent.on_wall: ask` Human
/// pause (#4926, ADR 0048).
///
/// Ending a Human pause alone never proves the site accepted consent: only a
/// non-empty cookie/storage diff between pre- and post-pause snapshots proves
/// an observed site response.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ConsentPauseOutcome {
    /// Both pre- and post-pause snapshots succeeded and captured a non-empty
    /// consent cookie/storage diff on the site.
    ConfirmedAccepted(crate::cdp::carried::ConsentAcceptedItems),
    /// Both pre- and post-pause snapshots succeeded and observed no consent
    /// cookie/storage change on the site.
    EndedNoChange,
    /// Pre-pause or post-pause snapshot was unavailable or timed out, so site
    /// consent state changes cannot be confirmed.
    EndedUnknown,
}

impl ConsentPauseOutcome {
    fn classify(
        before: Option<&crate::cdp::carried::Carried>,
        after: Option<&crate::cdp::carried::Carried>,
    ) -> Self {
        match (before, after) {
            (Some(before), Some(after)) => {
                let diff = crate::cdp::carried::Carried::diff_consent_items(before, after);
                if diff.is_empty() {
                    Self::EndedNoChange
                } else {
                    Self::ConfirmedAccepted(diff)
                }
            }
            _ => Self::EndedUnknown,
        }
    }

    const fn answer(&self) -> &'static str {
        match self {
            Self::ConfirmedAccepted(_) => "accepted_by_person",
            Self::EndedNoChange => "pause_ended_no_change",
            Self::EndedUnknown => "pause_ended_unknown",
        }
    }

    const fn verification(&self) -> crate::navigation_provenance::ConsentVerification {
        match self {
            Self::ConfirmedAccepted(_) => {
                crate::navigation_provenance::ConsentVerification::Verified
            }
            Self::EndedNoChange => crate::navigation_provenance::ConsentVerification::Unverified,
            Self::EndedUnknown => crate::navigation_provenance::ConsentVerification::Unknown,
        }
    }

    const fn site_response(&self) -> &'static str {
        match self {
            Self::ConfirmedAccepted(_) => "confirmed",
            Self::EndedNoChange => "none_observed",
            Self::EndedUnknown => "unknown",
        }
    }
}

/// Target page and run state for recording the observed outcome of a
/// `consent.on_wall: ask` Human pause (#4926, ADR 0048).
struct ConsentPauseTarget<'a> {
    page_id: &'a PageId,
    session_id: &'a SessionId,
    run: &'a BrowserRun,
    driver: &'a crate::cdp::driver::PageDriver,
    accepted_consent: &'a crate::sync::AsyncMutex<crate::sessions::ConsentAcceptedState>,
    domain: &'a str,
    loader_id: Option<&'a str>,
    person: Option<&'a str>,
    surface: Option<goodfetch_protocol::connection::Surface>,
}

/// Records observed consent-set cookies/storage, Provenance, and (only when
/// an observed diff confirms acceptance) `CONSENT_WALL_ACCEPTED` Audit log
/// after a person finishes a `consent.on_wall: ask` Human pause (#4926,
/// ADR 0048).
async fn record_consent_pause_outcome(
    target: &ConsentPauseTarget<'_>,
    before: Option<&crate::cdp::carried::Carried>,
    end: ConsentPauseEnd,
) -> bool {
    let after = match before {
        Some(_) if !target.driver.is_lost() => tokio::time::timeout(
            crate::consent::SNAPSHOT_TIMEOUT,
            crate::consent::snapshot_consent_state(target.driver),
        )
        .await
        .ok()
        .flatten(),
        _ => None,
    };
    let outcome = ConsentPauseOutcome::classify(before, after.as_ref());
    let answer = outcome.answer();
    let verification = outcome.verification();
    let site_response = outcome.site_response();
    let (confirmed_accepted, state_changed) = match outcome {
        ConsentPauseOutcome::ConfirmedAccepted(diff) => {
            target
                .accepted_consent
                .lock()
                .await
                .record(target.domain, diff);
            (true, true)
        }
        ConsentPauseOutcome::EndedNoChange => (false, false),
        ConsentPauseOutcome::EndedUnknown => {
            target
                .accepted_consent
                .lock()
                .await
                .mark_scope_unconfirmed(target.domain);
            (false, true)
        }
    };
    if end == ConsentPauseEnd::Unapproved {
        return state_changed;
    }
    let url = CdpPage::of(target.driver)
        .document_url(&crate::errors::Call::Document)
        .await
        .unwrap_or_else(|_| format!("https://{}/", target.domain));
    if let Some(loader) = target.loader_id {
        target.run.navigation_provenance.record_non_runner(
            &crate::navigation_provenance::NavigationKey::new(
                target.page_id.clone(),
                loader.to_owned(),
            ),
            crate::navigation_provenance::NonRunnerEvent {
                actor: crate::navigation_provenance::ProvenanceActor::Person,
                kind: answer.to_owned(),
                detail: Some(target.domain.to_owned()),
            },
        );
    }
    trace::provenance_with(&target.run.trace, || {
        let mut entry = serde_json::json!({
            "action": "consent",
            "page_id": target.page_id,
            "url": url,
            "actor": crate::navigation_provenance::ProvenanceActor::Person,
            "answer": answer,
            "verification": verification,
            "site_response": site_response,
            "domain": target.domain,
        });
        if let Some(name) = target.person {
            entry["person"] = serde_json::json!(name);
        }
        if let Some(loader) = target.loader_id {
            entry["loader_id"] = serde_json::json!(loader);
        }
        entry
    })
    .await;
    if confirmed_accepted {
        record_confirmed_consent_pause_audit(target, &url).await;
    }
    state_changed
}

/// Writes the `CONSENT_WALL_ACCEPTED` Audit log entry once pre- and post-pause
/// snapshots have observed a concrete consent state change (#4926, ADR 0048).
async fn record_confirmed_consent_pause_audit(target: &ConsentPauseTarget<'_>, url: &str) {
    let origin = goodfetch_engine::audit::Origin {
        actor: target
            .person
            .map_or(goodfetch_protocol::audit::Actor::Engine, |name| {
                goodfetch_protocol::audit::Actor::Person {
                    name: name.to_owned(),
                }
            }),
        surface: target.surface,
        layer: Some(goodfetch_protocol::settings::SettingsLayer::Run),
        run_id: Some(target.run.identity.id().clone()),
    };
    let mut details = serde_json::json!({
        "domain": target.domain,
        "session_id": target.session_id,
        "key": goodfetch_protocol::settings::CONSENT_ON_WALL.name,
        "layer": goodfetch_protocol::settings::SettingsLayer::Run,
        "by": "person",
        "verification": "confirmed",
        "url": url,
    });
    if let Some(name) = target.person {
        details["person"] = serde_json::json!(name);
    }
    let _ = target
        .run
        .engine
        .audit()
        .record(
            &origin,
            &goodfetch_protocol::audit::CONSENT_WALL_ACCEPTED,
            details,
            target.run.identity.clock().timestamp(),
        )
        .await;
}

/// Resolves whether a locator action runs under `force` (`action.force`, ADRs
/// 0023, 0083 and 0085), enforcing any lower-layer lock and preventing a Client
/// acting for a model from weakening `action.force` to `true` via a per-call
/// override when the page's resolved layers keep it `false`.
fn check_call_force(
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

fn resolve_call_force(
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

fn validate_html_page_formats(formats: &FormatsRequest) -> Result<(), CallError> {
    goodfetch_extractor::validate_html_page_formats(formats)
        .map_err(|err| CallError::from_wire(err.into_error_object(None)))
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

#[cfg(test)]
mod force_tests {
    use goodfetch_engine::settings::{Effective, Layers, Policy, Values, resolve};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::page::ACTION_FORCE;
    use goodfetch_protocol::settings::SettingsLayer;
    use serde_json::{Value, json};

    use super::check_call_force;
    use crate::guard::Action;

    fn effective_with_policy(policy_force: bool, locked: bool) -> Effective {
        let mut policy = Policy::default();
        let Value::Object(table) = json!({ "action": { "force": policy_force } }) else {
            unreachable!();
        };
        let values = Values::read(SettingsLayer::OperatorPolicy, &table, Product::Collie)
            .expect("valid operator policy");
        if locked {
            policy.lock = values;
        } else {
            policy.settings = values;
        }
        let layers = Layers {
            operator_policy: policy,
            ..Layers::default()
        };
        let resolved = resolve(&layers, Product::Collie, Product::Collie).expect("resolve");
        resolved
            .effective(&ACTION_FORCE)
            .expect("action.force effective")
            .clone()
    }

    #[test]
    fn per_call_force_respects_operator_lock_and_model_weakening_guard() {
        let locked_false = effective_with_policy(false, true);
        let err = check_call_force(Some(&locked_false), false, Some(true), false).unwrap_err();
        assert_eq!(err.code(), "setting_locked");
        assert!(!check_call_force(Some(&locked_false), false, Some(false), false).unwrap());

        let unlocked_false = effective_with_policy(false, false);
        assert!(check_call_force(Some(&unlocked_false), false, Some(true), false).unwrap());
        let model_err =
            check_call_force(Some(&unlocked_false), false, Some(true), true).unwrap_err();
        assert_eq!(model_err.code(), "setting_locked");
        assert!(check_call_force(Some(&unlocked_false), true, Some(true), true).unwrap());
    }

    #[test]
    fn focus_and_blur_do_not_support_force() {
        assert!(!Action::Focus.supports_force());
        assert!(!Action::Blur.supports_force());
        assert!(Action::ScrollIntoViewIfNeeded.supports_force());
        assert!(Action::Hover.supports_force());
    }

    #[test]
    fn html_page_formats_validation_uses_none_content_type_for_ocr_and_rejects_pdf_only_views() {
        use goodfetch_protocol::page::{Asked, FormatsRequest};

        let ocr_req = FormatsRequest {
            ocr: Some(Asked),
            ..FormatsRequest::default()
        };
        let ocr_err = super::validate_html_page_formats(&ocr_req)
            .expect_err("ocr must fail with OcrAssetsUnavailable");
        assert_eq!(ocr_err.code(), "convert_format_unsupported");
        let ocr_details = ocr_err.details().expect("details present");
        assert_eq!(ocr_details["reason"], "ocr_assets_unavailable");
        assert!(
            ocr_details.get("content_type").is_none() || ocr_details["content_type"].is_null(),
            "OcrAssetsUnavailable must use content_type: None, got {ocr_details:?}"
        );

        let layout_req = FormatsRequest {
            layout: Some(Asked),
            ..FormatsRequest::default()
        };
        let layout_err = super::validate_html_page_formats(&layout_req)
            .expect_err("layout on HTML must fail with IncompatibleFormats");
        assert_eq!(layout_err.code(), "convert_format_unsupported");
        let layout_details = layout_err.details().expect("details present");
        assert_eq!(layout_details["reason"], "incompatible_formats");
    }

    /// `ConsentDeadline::exceeded` returns a non-retryable `deadline_exceeded`
    /// carrying `waited_for: "consent_verdict"`, the governing timeout setting
    /// (`limit`), elapsed milliseconds, and a pending-verdict `observed` note
    /// so callers infer neither clearance nor a Wall and never resend input
    /// (#4924, ADR 0048, ADR 0080).
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the deadline test uses the Clock's test version (ADR 0059)"
    )]
    fn consent_deadline_exceeded_is_non_retryable_with_consent_verdict_details() {
        use std::time::{Duration, SystemTime};

        use goodfetch_engine::clock::Clock;
        use goodfetch_engine::deadline::Deadline;
        use goodfetch_protocol::settings::TIMEOUT_ACTION;

        goodfetch_test_support::runtime().block_on(async {
            let clock = Clock::paused(SystemTime::UNIX_EPOCH);
            let started = clock.now();
            let deadline = super::ConsentDeadline {
                deadline: Deadline::given(&TIMEOUT_ACTION, 4_000, SettingsLayer::Run),
                started,
                spent_before_start: Duration::ZERO,
                end: started + Duration::from_secs(4),
            };
            clock.sleep(Duration::from_secs(4)).await;
            let err = deadline.exceeded(clock);
            assert_eq!(err.code(), "deadline_exceeded");
            assert!(
                !err.retryable(),
                "unresolved consent verdict timeout must be non-retryable (#4747/#4924)"
            );
            let details = err.details().expect("deadline_exceeded details");
            assert_eq!(details["waited_for"], json!("consent_verdict"));
            assert_eq!(details["elapsed"], json!(4_000));
            assert_eq!(details["limit"]["key"], json!("timeout.action"));
            assert_eq!(details["limit"]["value"], json!(4_000));
            assert_eq!(details["limit"]["layer"], json!("run"));
            assert!(
                details["observed"].as_str().is_some_and(|s| !s.is_empty()),
                "observed must describe pending consent verdict: {details:?}"
            );
        });
    }

    /// `ConsentDeadline::from_navigation_deadlines` enforces Run-configured
    /// `timeout.navigation` when per-call `timeout` is omitted (`None`),
    /// accounts for time already `spent` in `open(...)`, enforces per-call
    /// `timeout`, picks shorter `timeout.action` when it expires first, and
    /// falls back to `timeout.action` when `timeout: null` (`None` deadline)
    /// (#4924, ADR 0080).
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the deadline test uses the Clock's test version (ADR 0059)"
    )]
    fn consent_deadline_navigation_enforces_run_navigation_timeout_and_action_fallback() {
        use std::time::{Duration, SystemTime};

        use goodfetch_engine::clock::Clock;
        use goodfetch_engine::deadline::Deadline;
        use goodfetch_protocol::settings::{TIMEOUT_ACTION, TIMEOUT_NAVIGATION};

        goodfetch_test_support::runtime().block_on(async {
            let clock = Clock::paused(SystemTime::UNIX_EPOCH);
            let action_30s = Deadline::given(&TIMEOUT_ACTION, 30_000, SettingsLayer::Default);

            // 1. Run-configured shorter `timeout.navigation` (4 s) with omitted per-call
            //    `timeout` (`None`), 500 ms already spent in `open(...)`, 1 s navigation.
            let nav_4s = Deadline::given(&TIMEOUT_NAVIGATION, 4_000, SettingsLayer::Run);
            let nav_started = clock.now();
            clock.sleep(Duration::from_secs(1)).await;
            let resolved_run_nav = super::ConsentDeadline::from_navigation_deadlines(
                &action_30s,
                Some(&nav_4s),
                nav_started,
                Duration::from_millis(500),
                clock.now(),
            );
            assert_eq!(
                resolved_run_nav.remaining(clock),
                Duration::from_millis(2_500),
                "4 s navigation timeout minus 500 ms open-wait and 1 s nav leaves 2.5 s"
            );
            clock.sleep(Duration::from_millis(2_500)).await;
            let err = resolved_run_nav.exceeded(clock);
            let details = err.details().expect("details");
            assert_eq!(details["limit"]["key"], json!("timeout.navigation"));
            assert_eq!(details["limit"]["value"], json!(4_000));
            assert_eq!(details["limit"]["layer"], json!("run"));
            assert_eq!(details["elapsed"], json!(4_000));
            assert!(!err.retryable());

            // 2. Per-call `timeout: Some(Some(2000))` enforces argument origin.
            let nav_arg = Deadline::argument(&TIMEOUT_NAVIGATION, 2_000).expect("valid");
            let arg_started = clock.now();
            let resolved_arg = super::ConsentDeadline::from_navigation_deadlines(
                &action_30s,
                Some(&nav_arg),
                arg_started,
                Duration::ZERO,
                clock.now(),
            );
            assert_eq!(resolved_arg.remaining(clock), Duration::from_secs(2));
            clock.sleep(Duration::from_secs(2)).await;
            let arg_err = resolved_arg.exceeded(clock);
            let arg_details = arg_err.details().expect("details");
            assert_eq!(arg_details["limit"]["key"], json!("timeout.navigation"));
            assert_eq!(arg_details["limit"]["value"], json!(2_000));
            assert_eq!(arg_details["limit"]["origin"], json!("argument"));

            // 3. Shorter `timeout.action` (3 s) beats longer `timeout.navigation` (30 s).
            let short_action = Deadline::given(&TIMEOUT_ACTION, 3_000, SettingsLayer::Run);
            let nav_30s = Deadline::given(&TIMEOUT_NAVIGATION, 30_000, SettingsLayer::Default);
            let act_started = clock.now();
            let resolved_action = super::ConsentDeadline::from_navigation_deadlines(
                &short_action,
                Some(&nav_30s),
                act_started,
                Duration::ZERO,
                clock.now(),
            );
            assert_eq!(resolved_action.remaining(clock), Duration::from_secs(3));
            let act_err = resolved_action.exceeded(clock);
            let act_details = act_err.details().expect("details");
            assert_eq!(act_details["limit"]["key"], json!("timeout.action"));
            assert_eq!(act_details["limit"]["value"], json!(3_000));

            // 4. `timeout: null` (`None` navigation deadline) falls back to `timeout.action`.
            let fallback = super::ConsentDeadline::from_navigation_deadlines(
                &short_action,
                None,
                clock.now(),
                Duration::from_secs(1),
                clock.now(),
            );
            assert_eq!(fallback.remaining(clock), Duration::from_secs(3));
            let fb_err = fallback.exceeded(clock);
            let fb_details = fb_err.details().expect("details");
            assert_eq!(fb_details["limit"]["key"], json!("timeout.action"));
        });
    }

    /// Regression for R6 B4a (#1615): child-frame `locator.evaluate_all` must
    /// always persist pooled Session state even when the child frame's
    /// `walk.js` returns no `state_changed: true` flag (e.g. when the child
    /// frame mutates main-origin/shared cookies or cannot diff the top frame).
    ///
    /// Covers: `story:6-255`
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "in-process Engine test reads run state on test thread"
    )]
    fn child_frame_evaluate_locator_always_persists_pool_state() {
        use std::collections::BTreeMap;
        use std::ffi::OsString;
        use std::sync::Arc;
        use std::time::Duration;

        use goodfetch_engine::clock::Clock;
        use goodfetch_engine::entropy::Entropy;
        use goodfetch_engine::home::{Home, RunStateLocation};
        use goodfetch_engine::metrics::Metrics;
        use goodfetch_engine::politeness::PolitenessOptions;
        use goodfetch_engine::run_key::Sealed;
        use goodfetch_engine::run_state::{RunStateOptions, SecretColumn};
        use goodfetch_engine::secrets::Keychain;
        use goodfetch_engine::tasks::BlockingPolicy;
        use goodfetch_engine::transport::{self, Network};
        use goodfetch_engine::{
            CallContext, CallError, Channel, Composition, Contribution, Dependencies, Engine,
            Handler, Identity,
        };
        use goodfetch_protocol::catalog::{
            Operation, OperationClass, OperationKind, Product, Reach, Stability, schema_of,
        };
        use goodfetch_protocol::connection::ProductVersion;
        use goodfetch_protocol::page::{FrameLocator, SessionId};
        use goodfetch_protocol::run::RunId;
        use goodfetch_test_support::{
            CdpPipeAction, CertifiedFakeCdp, CertifiedFakeCdpWs, RecordedCdpCommand,
        };
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

        const POOL_COL: SecretColumn = SecretColumn {
            table: "pool_session_state",
            column: "state",
        };
        const TEST_B4A_OP: Operation = Operation {
            name: "test.b4a_child_eval",
            description: "Drives child-frame locator.evaluate_all on a pooled page.",
            class: OperationClass::Effect,
            kind: OperationKind::RoundTrip,
            reach: Reach::AllSurfaces,
            params: schema_of::<Value>,
            result: schema_of::<Value>,
            events: &[],
            cancellable: false,
            input: None,
            bound: None,
            stability: Stability::Experimental,
            deprecated: None,
            arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
        };

        let home = tempfile::tempdir().unwrap();
        let fake = CertifiedFakeCdpWs::start_with_hook(
            CertifiedFakeCdp::new(),
            Box::new(
                move |cmd: &RecordedCdpCommand, _fake: &mut CertifiedFakeCdp| {
                    let Some(id) = cmd.id else {
                        return CdpPipeAction::Forward;
                    };
                    let sid = cmd.session_id.as_deref();
                    match cmd.method.as_str() {
                        "Page.createIsolatedWorld" => {
                            let ctx = if cmd.params.get("frameId").and_then(Value::as_str)
                                == Some("child-1")
                            {
                                2
                            } else {
                                1
                            };
                            CdpPipeAction::Respond {
                                messages: vec![json!({
                                    "id": id,
                                    "sessionId": sid,
                                    "result": { "executionContextId": ctx }
                                })],
                                close_transport: false,
                            }
                        }
                        "Storage.getCookies" => CdpPipeAction::Respond {
                            messages: vec![json!({
                                "id": id,
                                "result": {
                                    "cookies": [{
                                        "name": "child_mutated",
                                        "value": "yes",
                                        "domain": "app.test",
                                        "path": "/",
                                        "expires": -1.0,
                                        "size": 16,
                                        "httpOnly": false,
                                        "secure": true,
                                        "session": true,
                                        "priority": "Medium",
                                        "sourceScheme": "Secure",
                                        "sourcePort": 443,
                                    }]
                                }
                            })],
                            close_transport: false,
                        },
                        "DOM.describeNode" => CdpPipeAction::Respond {
                            messages: vec![json!({
                                "id": id,
                                "sessionId": sid,
                                "result": {
                                    "node": {
                                        "nodeId": 2,
                                        "backendNodeId": 20,
                                        "nodeType": 1,
                                        "nodeName": "IFRAME",
                                        "localName": "iframe",
                                        "nodeValue": "",
                                        "frameId": "child-1",
                                        "contentDocument": {
                                            "nodeId": 3,
                                            "backendNodeId": 21,
                                            "nodeType": 9,
                                            "nodeName": "#document",
                                            "localName": "",
                                            "nodeValue": "",
                                            "frameId": "child-1",
                                        }
                                    }
                                }
                            })],
                            close_transport: false,
                        },
                        "Runtime.callFunctionOn" => {
                            let decl = cmd
                                .params
                                .get("functionDeclaration")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if decl.contains("this.resolve(") {
                                return CdpPipeAction::Respond {
                                    messages: vec![json!({
                                        "id": id,
                                        "sessionId": sid,
                                        "result": { "result": { "type": "object", "objectId": "iframe-el" } }
                                    })],
                                    close_transport: false,
                                };
                            }
                            if cmd.params.get("returnByValue") == Some(&json!(false)) {
                                return CdpPipeAction::Respond {
                                    messages: vec![json!({
                                        "id": id,
                                        "sessionId": sid,
                                        "result": { "result": { "type": "object", "objectId": "walker-1" } }
                                    })],
                                    close_transport: false,
                                };
                            }
                            if decl.contains("Object.entries(localStorage)") {
                                return CdpPipeAction::Respond {
                                    messages: vec![json!({
                                        "id": id,
                                        "sessionId": sid,
                                        "result": {
                                            "result": {
                                                "type": "object",
                                                "value": { "origin": "https://app.test", "items": [] }
                                            }
                                        }
                                    })],
                                    close_transport: false,
                                };
                            }
                            // Child-frame `walk.js` returns `{ value: "ok" }` with NO `state_changed` flag.
                            CdpPipeAction::Respond {
                                messages: vec![json!({
                                    "id": id,
                                    "sessionId": sid,
                                    "result": {
                                        "result": {
                                            "type": "object",
                                            "value": { "value": "child-ok" }
                                        }
                                    }
                                })],
                                close_transport: false,
                            }
                        }
                        "Runtime.evaluate" => {
                            let expr = cmd
                                .params
                                .get("expression")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if expr.contains("walk") || expr.contains("resolveLocator") {
                                return CdpPipeAction::Respond {
                                    messages: vec![json!({
                                        "id": id,
                                        "sessionId": sid,
                                        "result": {
                                            "result": { "type": "object", "objectId": "handle-1" }
                                        }
                                    })],
                                    close_transport: false,
                                };
                            }
                            CdpPipeAction::Forward
                        }
                        _ => CdpPipeAction::Forward,
                    }
                },
            ),
        )
        .expect("fake CDP starts");

        let rt = goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let clock = Clock::system();
            let launcher = crate::cdp::launch::Launcher::cdp_endpoint(fake.url(), None);
            let (page_contrib, pages) = super::build_contribution_and_pages(
                (Vec::new(), launcher),
                crate::page_value::ProgramPages,
                Arc::new(crate::blocks::NoBlocks),
            );
            let pages_for_handler = pages.clone();
            let test_contrib = Contribution::new("test-b4a").with_handler(Handler::new(
                &TEST_B4A_OP,
                move |params: Value, context: CallContext| {
                    let pages = pages_for_handler.clone();
                    async move {
                        let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                        let pool_id = SessionId("b4a-child-eval.session-1".to_owned());
                        let opened = pages
                            .sessions
                            .new_pool_page(
                                &run_id,
                                &crate::page_value::PooledSession {
                                    id: pool_id.clone(),
                                    source: Some(None),
                                    source_origin: None,
                                    address_ordinal: None,
                                    proxy_kind: None,
                                    place: crate::page_value::HeldPlace::default(),
                                    local_cdp: None,
                                },
                                false,
                                crate::page_value::PageOpening::own(None),
                                &context,
                            )
                            .await?;
                        let locator = FrameLocator::new(opened.page_id.clone(), Some("#slot"))
                            .locator("#btn");
                        let prepared = crate::page_functions::prepare_on_locator(
                            "() => 'child-ok'",
                            None,
                            (
                                crate::locator::LocatorRef::of(&locator),
                                crate::page_functions::Matches::All,
                            ),
                            goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
                            goodfetch_protocol::page::functions::World::Isolated,
                        )?;
                        let _ = pages
                            .evaluate_locator(
                                &locator,
                                "() => 'child-ok'",
                                None,
                                &prepared,
                                &context,
                            )
                            .await?;
                        let page = pages.sessions.page(&opened.page_id).await?;
                        page.run.state.write(|_| Ok(())).await.unwrap();
                        let key = pool_id.0.clone();
                        let sealed: Option<Sealed> = page
                            .run
                            .state
                            .read(move |conn| {
                                use rusqlite::OptionalExtension as _;
                                conn.prepare_cached(
                                    "SELECT state FROM pool_session_state WHERE pool_id = ?1",
                                )?
                                .query_row(rusqlite::params![key], |row| row.get(0))
                                .optional()
                            })
                            .await
                            .unwrap();
                        let persisted = match sealed {
                            Some(blob) => {
                                let bytes = page
                                    .run
                                    .keys
                                    .open(&POOL_COL, &pool_id.0, &blob)
                                    .await
                                    .unwrap();
                                serde_json::from_slice::<Value>(&bytes).unwrap()
                            }
                            None => Value::Null,
                        };
                        Ok::<Value, CallError>(json!({ "persisted": persisted }))
                    }
                },
            ));
            let identity = Identity {
                product: Product::Collie,
                product_version: ProductVersion::parse("0.0.0").unwrap(),
                channel: Channel::CratesIo,
            };
            let composition = Composition::default()
                .with(goodfetch_engine::contribution())
                .with(page_contrib)
                .with(test_contrib);
            let engine = Engine::new(identity, &composition)
                .unwrap()
                .with_metrics(Metrics::none());
            let (network, dialer) = transport::in_memory();

            let driver = async {
                let (reader, mut writer) = dialer.connect().await.unwrap().split();
                let mut lines = BufReader::new(reader).lines();
                let mut send_call = async |id: u64, method: &str, params: Value| -> Value {
                    let msg = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "method": method,
                        "params": params,
                    });
                    writer
                        .write_all(format!("{msg}\n").as_bytes())
                        .await
                        .unwrap();
                    writer.flush().await.unwrap();
                    loop {
                        let line = lines.next_line().await.unwrap().expect("reply");
                        let val: Value = serde_json::from_str(&line).unwrap();
                        if val.get("id") == Some(&json!(id)) {
                            return val;
                        }
                    }
                };
                let _ = send_call(
                    1,
                    "hello",
                    json!({
                        "protocol_version": "0.1",
                        "surface": "cli",
                        "needs": "collie",
                        "product_version": "0.0.0",
                        "token": "b4a-token",
                    }),
                )
                .await;
                let started = send_call(
                    2,
                    "run.start",
                    json!({
                        "run_id": "r6-b4a-child-eval",
                        "settings": { "browser": { "headless": false } },
                    }),
                )
                .await;
                assert!(started.get("result").is_some(), "{started}");
                let res = send_call(
                    3,
                    "test.b4a_child_eval",
                    json!({ "run_id": "r6-b4a-child-eval" }),
                )
                .await;
                assert!(res.get("error").is_none(), "{res}");
                let cookies = res["result"]["persisted"]["cookies"]
                    .as_array()
                    .expect("B4a: child-frame locator.evaluate_all must always persist pool state");
                assert!(
                    cookies.iter().any(|c| c["name"] == json!("child_mutated")),
                    "B4a: expected child_mutated cookie in persisted pool state: {cookies:?}"
                );
                let _ = send_call(4, "run.finish", json!({ "run_id": "r6-b4a-child-eval" })).await;
                drop(writer);
                drop(lines);
                tokio::time::sleep(Duration::from_millis(10)).await;
            };

            let mut env: BTreeMap<OsString, OsString> = BTreeMap::new();
            env.insert(OsString::from("USER"), OsString::from("tester"));
            let dependencies = Dependencies {
                environment: env,
                keychain: Keychain::absent(),
                home: Home::new(home.path().to_path_buf()),
                clock,
                entropy: Entropy::seeded(45),
                blocking: BlockingPolicy::Inline,
                run_state_location: RunStateLocation::PerMajor,
                run_state: RunStateOptions::default(),
                politeness: PolitenessOptions::default(),
            };
            let (ended, ()) = tokio::join!(
                engine.run_attached(Network::InMemory(network), dependencies),
                driver,
            );
            ended.expect("engine ended cleanly");
        });
        fake.shutdown();
    }
}

#[cfg(test)]
mod consent_pause_tests {
    use goodfetch_protocol::audit::{Actor, CONSENT_WALL_ACCEPTED};
    use goodfetch_protocol::connection::{ProductVersion, Surface};
    use goodfetch_protocol::page::{PageId, SessionId};
    use goodfetch_protocol::run::RunId;
    use goodfetch_test_support::{TestEnv, runtime};
    use serde_json::{Value, json};

    use super::{ConsentPauseEnd, ConsentPauseTarget, record_consent_pause_outcome};
    use crate::cdp::carried::Carried;
    use crate::cdp::driver::replay::{self, FRAME, Played};
    use crate::consent::snapshot_consent_state;
    use crate::consent_walls::ConsentAcceptedState;
    use crate::live_run::{LiveRun, Served, played_page};
    use crate::navigation_provenance::{
        ConsentOutcomeKind, ConsentVerification, NavigationKey, NonRunnerEvent, ProvenanceActor,
        ProvenanceSlot, RunnerInterventionWitness, parse_provenance_entries,
    };
    use crate::sync::AsyncMutex;

    const WALL_DOMAIN: &str = "consent.test";
    const WALL_URL: &str = "https://consent.test/wall";

    fn cookie(name: &str, value: &str, domain: &str) -> Value {
        json!({
            "name": name,
            "value": value,
            "domain": domain,
            "path": "/",
            "expires": -1.0,
            "size": name.len() + value.len(),
            "httpOnly": false,
            "secure": false,
            "session": true,
            "priority": "Medium",
            "sourceScheme": "Secure",
            "sourcePort": 443,
        })
    }

    fn frame_tree_reply(loader_id: &str, url: &str) -> Value {
        json!({
            "frameTree": {
                "frame": {
                    "id": FRAME,
                    "loaderId": loader_id,
                    "url": url,
                    "domainAndRegistry": WALL_DOMAIN,
                    "securityOrigin": "https://consent.test",
                    "mimeType": "text/html",
                    "secureContextType": "Secure",
                    "crossOriginIsolatedContextType": "NotIsolated",
                    "gatedAPIFeatures": [],
                }
            }
        })
    }

    #[derive(Clone)]
    enum SnapshotBehavior {
        State {
            cookies: Vec<Value>,
            storage: Vec<(&'static str, &'static str)>,
        },
        Error,
        Timeout,
    }

    async fn drive_cdp<T>(
        played: &mut Played,
        engine: &mut Served,
        connection: &mut Served,
        behavior: &SnapshotBehavior,
        loader_id: &str,
        fut: impl std::future::Future<Output = T>,
    ) -> (T, usize) {
        tokio::pin!(fut);
        let mut cookie_reads = 0usize;
        loop {
            tokio::select! {
                biased;
                output = &mut fut => return (output, cookie_reads),
                cmd = played.command() => {
                    match cmd["method"].as_str() {
                        Some("Storage.getCookies") => {
                            cookie_reads += 1;
                            match behavior {
                                SnapshotBehavior::State { cookies, .. } => {
                                    played.send(&[replay::answer(&cmd, json!({ "cookies": cookies }))]).await;
                                }
                                SnapshotBehavior::Error => {
                                    played.send(&[json!({
                                        "id": cmd["id"],
                                        "error": { "code": -32000, "message": "cookies unavailable" },
                                    })]).await;
                                }
                                SnapshotBehavior::Timeout => {
                                    played.send(&[replay::answer(&cmd, json!({ "cookies": [] }))]).await;
                                }
                            }
                        }
                        Some("Page.createIsolatedWorld") => {
                            played.send(&[replay::answer(&cmd, json!({ "executionContextId": 41 }))]).await;
                        }
                        Some("Runtime.callFunctionOn") => {
                            match behavior {
                                SnapshotBehavior::State { storage, .. } => {
                                    let items: Vec<Value> = storage
                                        .iter()
                                        .map(|(k, v)| json!([k, v]))
                                        .collect();
                                    played.send(&[replay::answer(&cmd, json!({
                                        "result": {
                                            "type": "object",
                                            "value": {
                                                "origin": "https://consent.test",
                                                "items": items,
                                            }
                                        }
                                    }))]).await;
                                }
                                SnapshotBehavior::Error => {
                                    played.send(&[json!({
                                        "id": cmd["id"],
                                        "error": { "code": -32000, "message": "storage unavailable" },
                                    })]).await;
                                }
                                SnapshotBehavior::Timeout => {
                                    // Leave unanswered so SNAPSHOT_TIMEOUT fires on the paused clock.
                                }
                            }
                        }
                        Some("Page.getFrameTree") => {
                            played.send(&[replay::answer(&cmd, frame_tree_reply(loader_id, WALL_URL))]).await;
                        }
                        other => panic!("unexpected CDP command during consent pause test: {other:?} ({cmd})"),
                    }
                }
                () = &mut *engine => panic!("engine ended unexpectedly"),
                () = &mut *connection => panic!("CDP connection ended unexpectedly"),
            }
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "unit test reads provenance.jsonl after the engine stops"
    )]
    fn read_provenance(env: &TestEnv, run_id: &RunId) -> Vec<Value> {
        let version = ProductVersion::parse(env!("CARGO_PKG_VERSION"))
            .expect("invariant: package version parses");
        let prov_path = goodfetch_engine::home::Home::new(env.home().to_owned())
            .runs(&version)
            .join(run_id.as_str())
            .join(goodfetch_protocol::home::RUN_TRACE_PROVENANCE);
        let text = std::fs::read_to_string(&prov_path).unwrap_or_else(|err| {
            panic!("provenance.jsonl missing at {}: {err}", prov_path.display())
        });
        text.lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect()
    }

    fn consent_audit_entries(live: &LiveRun) -> Vec<goodfetch_protocol::audit::ExportedAuditEntry> {
        live.run
            .engine
            .audit()
            .export()
            .expect("audit export succeeds")
            .into_iter()
            .filter(|entry| entry.entry.kind == CONSENT_WALL_ACCEPTED.name)
            .collect()
    }

    async fn capture_snapshot(
        driver: &crate::cdp::driver::PageDriver,
        played: &mut Played,
        engine: &mut Served,
        connection: &mut Served,
        behavior: &SnapshotBehavior,
        loader_id: &str,
    ) -> Option<Carried> {
        let (snap, _) = drive_cdp(
            played,
            engine,
            connection,
            behavior,
            loader_id,
            snapshot_consent_state(driver),
        )
        .await;
        snap
    }

    fn accepted_consent_snapshots() -> (SnapshotBehavior, SnapshotBehavior) {
        (
            SnapshotBehavior::State {
                cookies: vec![cookie("session_login", "keep_login", WALL_DOMAIN)],
                storage: vec![("auth_token", "keep_token")],
            },
            SnapshotBehavior::State {
                cookies: vec![
                    cookie("session_login", "keep_login", WALL_DOMAIN),
                    cookie("consent_choice", "accepted_all", WALL_DOMAIN),
                ],
                storage: vec![("auth_token", "keep_token"), ("consent_pref", "all")],
            },
        )
    }

    #[test]
    fn consent_pause_confirmed_accepted_records_diff_person_provenance_and_single_audit() {
        let env = TestEnv::new();
        runtime().block_on(async {
            let (live, mut engine) = LiveRun::start(&env).await;
            let run_id = live.run.identity.id().clone();
            let (driver, mut played, mut connection) = played_page();
            let accepted_consent = AsyncMutex::new(ConsentAcceptedState::default());
            let page_id = PageId("page-confirm".to_owned());
            let session_id = SessionId("session-confirm".to_owned());
            let (before_state, after_state) = accepted_consent_snapshots();

            let before = capture_snapshot(
                &driver,
                &mut played,
                &mut engine,
                &mut connection,
                &before_state,
                "loader-confirmed",
            )
            .await;
            assert!(before.is_some());

            let target = ConsentPauseTarget {
                page_id: &page_id,
                session_id: &session_id,
                run: &live.run,
                driver: &driver,
                accepted_consent: &accepted_consent,
                domain: WALL_DOMAIN,
                loader_id: Some("loader-confirmed"),
                person: Some("alice"),
                surface: Some(Surface::Cli),
            };
            let (state_changed, cookie_reads) = drive_cdp(
                &mut played,
                &mut engine,
                &mut connection,
                &after_state,
                "loader-confirmed",
                record_consent_pause_outcome(&target, before.as_ref(), ConsentPauseEnd::Approved),
            )
            .await;
            assert!(state_changed);
            assert_eq!(cookie_reads, 1);

            // Confirmed acceptance records only the consent diff and marks domain verified.
            let state = accepted_consent.lock().await;
            assert!(!state.is_empty());
            assert!(state.is_verified(WALL_DOMAIN));
            assert!(!state.has_unconfirmed_scope());
            let (_, recorded_items) = state.iter().next().expect("recorded domain items");
            assert!(recorded_items.cookies.contains(&(
                WALL_DOMAIN.to_owned(),
                "/".to_owned(),
                "consent_choice".to_owned(),
            )));
            assert!(
                !recorded_items
                    .cookies
                    .iter()
                    .any(|(_, _, n)| n == "session_login")
            );
            assert!(
                recorded_items
                    .storage
                    .contains(&("https://consent.test".to_owned(), "consent_pref".to_owned()))
            );
            assert!(
                !recorded_items
                    .storage
                    .iter()
                    .any(|(_, k)| k == "auth_token")
            );
            drop(state);

            // NavigationProvenance records a non-runner Person event without granting C4 runner credit.
            let nav_key = NavigationKey::new(page_id.clone(), "loader-confirmed");
            let nav_snap = live.run.navigation_provenance.snapshot();
            let nav = &nav_snap[&nav_key];
            assert!(!nav.consent_acted());
            assert_eq!(nav.total_c4_entries(), 0);
            assert_eq!(
                nav.non_runner_events,
                vec![NonRunnerEvent {
                    actor: ProvenanceActor::Person,
                    kind: "accepted_by_person".to_owned(),
                    detail: Some(WALL_DOMAIN.to_owned()),
                }]
            );

            // Audit log has exactly one CONSENT_WALL_ACCEPTED entry naming the actual person.
            let audits = consent_audit_entries(&live);
            assert_eq!(audits.len(), 1, "expected 1 audit entry: {audits:?}");
            let audit = &audits[0].entry;
            assert_eq!(
                audit.actor,
                Actor::Person {
                    name: "alice".to_owned()
                }
            );
            assert_eq!(audit.surface, Some(Surface::Cli));
            assert_eq!(audit.details["domain"], json!(WALL_DOMAIN));
            assert_eq!(audit.details["session_id"], json!(session_id.0));
            assert_eq!(audit.details["by"], json!("person"));
            assert_eq!(audit.details["verification"], json!("confirmed"));
            assert_eq!(audit.details["person"], json!("alice"));
            assert_eq!(audit.details["url"], json!(WALL_URL));

            // Also verify omitted `person` leaves `person` out of Provenance and Audit details.
            let anon_target = ConsentPauseTarget {
                page_id: &page_id,
                session_id: &session_id,
                run: &live.run,
                driver: &driver,
                accepted_consent: &accepted_consent,
                domain: WALL_DOMAIN,
                loader_id: Some("loader-confirmed-anon"),
                person: None,
                surface: None,
            };
            drive_cdp(
                &mut played,
                &mut engine,
                &mut connection,
                &after_state,
                "loader-confirmed-anon",
                record_consent_pause_outcome(
                    &anon_target,
                    before.as_ref(),
                    ConsentPauseEnd::Approved,
                ),
            )
            .await;
            let audits_after = consent_audit_entries(&live);
            assert_eq!(audits_after.len(), 2);
            assert_eq!(audits_after[1].entry.actor, Actor::Engine);
            assert!(audits_after[1].entry.details.get("person").is_none());

            drop(live);
            drop((driver, played));
            tokio::join!(engine, connection);

            let prov = read_provenance(&env, &run_id);
            let consent_entries: Vec<&Value> = prov
                .iter()
                .filter(|e| e.get("action") == Some(&json!("consent")))
                .collect();
            assert_eq!(consent_entries.len(), 2, "provenance: {prov:?}");
            assert_eq!(consent_entries[0]["actor"], json!("person"));
            assert_eq!(consent_entries[0]["person"], json!("alice"));
            assert_eq!(consent_entries[0]["answer"], json!("accepted_by_person"));
            assert_eq!(consent_entries[0]["verification"], json!("verified"));
            assert_eq!(consent_entries[0]["site_response"], json!("confirmed"));
            assert_eq!(consent_entries[0]["domain"], json!(WALL_DOMAIN));
            assert_eq!(consent_entries[0]["url"], json!(WALL_URL));
            assert_eq!(consent_entries[0]["loader_id"], json!("loader-confirmed"));
            assert!(consent_entries[1].get("person").is_none());
        });
    }

    #[test]
    fn consent_pause_ended_no_change_records_no_acceptance_no_audit_and_no_identity_change() {
        let env = TestEnv::new();
        runtime().block_on(async {
            let (live, mut engine) = LiveRun::start(&env).await;
            let run_id = live.run.identity.id().clone();
            let (driver, mut played, mut connection) = played_page();
            let accepted_consent = AsyncMutex::new(ConsentAcceptedState::default());
            let page_id = PageId("page-no-change".to_owned());
            let session_id = SessionId("session-no-change".to_owned());

            let unchanged_state = SnapshotBehavior::State {
                cookies: vec![cookie("session_login", "keep_login", WALL_DOMAIN)],
                storage: vec![("auth_token", "keep_token")],
            };
            let before = capture_snapshot(
                &driver,
                &mut played,
                &mut engine,
                &mut connection,
                &unchanged_state,
                "loader-no-change",
            )
            .await;
            assert!(before.is_some());

            let target = ConsentPauseTarget {
                page_id: &page_id,
                session_id: &session_id,
                run: &live.run,
                driver: &driver,
                accepted_consent: &accepted_consent,
                domain: WALL_DOMAIN,
                loader_id: Some("loader-no-change"),
                person: Some("alice"),
                surface: Some(Surface::Cli),
            };
            let (state_changed, _) = drive_cdp(
                &mut played,
                &mut engine,
                &mut connection,
                &unchanged_state,
                "loader-no-change",
                record_consent_pause_outcome(&target, before.as_ref(), ConsentPauseEnd::Approved),
            )
            .await;
            assert!(
                !state_changed,
                "EndedNoChange must not trigger persist_recorded_source"
            );

            // Neither `record` nor `mark_scope_unconfirmed` was called: no persistent consent,
            // no Saved identity change, and no spurious unconfirmed-scope block.
            let state = accepted_consent.lock().await;
            assert!(state.is_empty());
            assert!(!state.is_verified(WALL_DOMAIN));
            assert!(!state.has_unconfirmed_scope());
            assert!(state.verified_domains().is_empty());
            assert!(state.unconfirmed_domains().is_empty());
            drop(state);

            // Zero CONSENT_WALL_ACCEPTED Audit entries when nothing changed on the site.
            let audits = consent_audit_entries(&live);
            assert!(
                audits.is_empty(),
                "EndedNoChange must emit ZERO CONSENT_WALL_ACCEPTED audit entries: {audits:?}"
            );

            let nav_key = NavigationKey::new(page_id.clone(), "loader-no-change");
            let nav_snap = live.run.navigation_provenance.snapshot();
            let nav = &nav_snap[&nav_key];
            assert!(!nav.consent_acted());
            assert_eq!(
                nav.non_runner_events,
                vec![NonRunnerEvent {
                    actor: ProvenanceActor::Person,
                    kind: "pause_ended_no_change".to_owned(),
                    detail: Some(WALL_DOMAIN.to_owned()),
                }]
            );

            drop(live);
            drop((driver, played));
            tokio::join!(engine, connection);

            let prov = read_provenance(&env, &run_id);
            let parsed = parse_provenance_entries(&prov);
            assert_eq!(parsed.total_c4_entries, 0);
            assert_eq!(parsed.total_non_runner_entries, 1);
            let consent = prov
                .iter()
                .find(|e| e.get("action") == Some(&json!("consent")))
                .expect("consent provenance entry present");
            assert_eq!(consent["actor"], json!("person"));
            assert_eq!(consent["person"], json!("alice"));
            assert_eq!(consent["answer"], json!("pause_ended_no_change"));
            assert_eq!(consent["verification"], json!("unverified"));
            assert_eq!(consent["site_response"], json!("none_observed"));
            assert_eq!(consent["domain"], json!(WALL_DOMAIN));
            assert_eq!(consent["url"], json!(WALL_URL));
            assert_eq!(consent["loader_id"], json!("loader-no-change"));
        });
    }

    fn assert_consent_pause_ended_unknown(
        case_name: &str,
        has_before: bool,
        post_behavior: &SnapshotBehavior,
    ) {
        let env = TestEnv::new();
        runtime().block_on(async {
            let (live, mut engine) = LiveRun::start(&env).await;
            let run_id = live.run.identity.id().clone();
            let (driver, mut played, mut connection) = played_page();
            let accepted_consent = AsyncMutex::new(ConsentAcceptedState::default());
            let page_id = PageId(format!("page-{case_name}"));
            let session_id = SessionId(format!("session-{case_name}"));
            let loader = format!("loader-{case_name}");

            let before = if has_before {
                let pre_state = SnapshotBehavior::State {
                    cookies: vec![cookie("session_login", "keep_login", WALL_DOMAIN)],
                    storage: vec![("auth_token", "keep_token")],
                };
                capture_snapshot(
                    &driver,
                    &mut played,
                    &mut engine,
                    &mut connection,
                    &pre_state,
                    &loader,
                )
                .await
            } else {
                None
            };

            let target = ConsentPauseTarget {
                page_id: &page_id,
                session_id: &session_id,
                run: &live.run,
                driver: &driver,
                accepted_consent: &accepted_consent,
                domain: WALL_DOMAIN,
                loader_id: Some(&loader),
                person: Some("bob"),
                surface: Some(Surface::Cli),
            };
            let (state_changed, cookie_reads) = drive_cdp(
                &mut played,
                &mut engine,
                &mut connection,
                post_behavior,
                &loader,
                record_consent_pause_outcome(&target, before.as_ref(), ConsentPauseEnd::Approved),
            )
            .await;
            assert!(
                state_changed,
                "{case_name}: EndedUnknown marks scope unconfirmed and requires persisting source"
            );
            if !has_before {
                assert_eq!(
                    cookie_reads, 0,
                    "{case_name}: missing pre-snapshot skips redundant post-snapshot read"
                );
            }

            // Retains #4748/#4785 fail-closed save checks without inventing an acceptance.
            let state = accepted_consent.lock().await;
            assert!(state.is_empty(), "{case_name}: no fabricated consent items");
            assert!(!state.is_verified(WALL_DOMAIN), "{case_name}: not verified");
            assert!(
                state.has_unconfirmed_scope(),
                "{case_name}: unknown outcome must mark scope unconfirmed"
            );
            assert!(state.unconfirmed_domains().contains(WALL_DOMAIN));
            drop(state);

            let audits = consent_audit_entries(&live);
            assert!(
                audits.is_empty(),
                "{case_name}: EndedUnknown must emit ZERO CONSENT_WALL_ACCEPTED audit entries: {audits:?}"
            );

            let nav_key = NavigationKey::new(page_id.clone(), loader.clone());
            let nav_snap = live.run.navigation_provenance.snapshot();
            let nav = &nav_snap[&nav_key];
            assert!(!nav.consent_acted());
            assert_eq!(
                nav.non_runner_events,
                vec![NonRunnerEvent {
                    actor: ProvenanceActor::Person,
                    kind: "pause_ended_unknown".to_owned(),
                    detail: Some(WALL_DOMAIN.to_owned()),
                }]
            );

            drop(live);
            drop((driver, played));
            tokio::join!(engine, connection);

            let prov = read_provenance(&env, &run_id);
            let consent = prov
                .iter()
                .find(|e| e.get("action") == Some(&json!("consent")))
                .expect("consent provenance entry present");
            assert_eq!(consent["actor"], json!("person"), "{case_name}");
            assert_eq!(consent["person"], json!("bob"), "{case_name}");
            assert_eq!(
                consent["answer"],
                json!("pause_ended_unknown"),
                "{case_name}"
            );
            assert_eq!(consent["verification"], json!("unknown"), "{case_name}");
            assert_eq!(consent["site_response"], json!("unknown"), "{case_name}");
            assert_eq!(consent["domain"], json!(WALL_DOMAIN), "{case_name}");
        });
    }

    #[test]
    fn consent_pause_ended_unknown_when_both_snapshots_unavailable_keeps_fail_closed_save_check() {
        assert_consent_pause_ended_unknown(
            "both_snapshots_unavailable",
            false,
            &SnapshotBehavior::Error,
        );
    }

    #[test]
    fn consent_pause_ended_unknown_when_post_snapshot_errors_keeps_fail_closed_save_check() {
        assert_consent_pause_ended_unknown("post_snapshot_error", true, &SnapshotBehavior::Error);
    }

    #[test]
    fn consent_pause_ended_unknown_when_post_snapshot_times_out_keeps_fail_closed_save_check() {
        assert_consent_pause_ended_unknown(
            "post_snapshot_timeout",
            true,
            &SnapshotBehavior::Timeout,
        );
    }

    #[test]
    fn consent_pause_outcomes_stay_distinct_from_runner_accepted_and_failed_outcomes() {
        let env = TestEnv::new();
        runtime().block_on(async {
            let (live, mut engine) = LiveRun::start(&env).await;
            let (driver, mut played, mut connection) = played_page();
            let accepted_consent = AsyncMutex::new(ConsentAcceptedState::default());
            let page_id = PageId("page-contrast".to_owned());
            let session_id = SessionId("session-contrast".to_owned());

            // 1. Runner `Accepted` with independent VendorStateChange witness proves visitor choice.
            let nav_accepted = NavigationKey::new(page_id.clone(), "loader-runner-accepted");
            live.run.navigation_provenance.record_witness(
                &nav_accepted,
                RunnerInterventionWitness::VendorStateChange {
                    frame_id: FRAME.to_owned(),
                    detail: "storage_diff:consent.test".to_owned(),
                },
            );
            let runner_accepted = live.run.navigation_provenance.record_consent_outcome(
                &nav_accepted,
                FRAME.to_owned(),
                WALL_URL.to_owned(),
                ConsentOutcomeKind::Accepted,
                "Onetrust".to_owned(),
                ConsentVerification::Verified,
            );
            assert_eq!(runner_accepted.slot, Some(ProvenanceSlot::ConsentExtra));
            assert!(runner_accepted.witnessed_intervention);
            assert!(runner_accepted.proves_visitor_choice);

            // 2. Runner `Failed` with delivered input proves NO visitor choice.
            let nav_failed = NavigationKey::new(page_id.clone(), "loader-runner-failed");
            assert!(
                live.run
                    .navigation_provenance
                    .claim_ordinary(&nav_failed)
                    .is_some()
            );
            live.run.navigation_provenance.record_witness(
                &nav_failed,
                RunnerInterventionWitness::DeliveredInput {
                    frame_id: FRAME.to_owned(),
                },
            );
            let runner_failed = live.run.navigation_provenance.record_consent_outcome(
                &nav_failed,
                FRAME.to_owned(),
                WALL_URL.to_owned(),
                ConsentOutcomeKind::Failed,
                "Onetrust".to_owned(),
                ConsentVerification::Unverified,
            );
            assert!(!runner_failed.proves_visitor_choice);
            let flushed_failed = live
                .run
                .navigation_provenance
                .flush_pending_failed_for_frame(&nav_failed, FRAME)
                .expect("witnessed runner failure flushes");
            assert_eq!(
                flushed_failed.failed.verification,
                ConsentVerification::Unverified
            );
            assert_eq!(
                flushed_failed.ordered_outcomes[0].outcome,
                ConsentOutcomeKind::Failed
            );
            assert!(!flushed_failed.ordered_outcomes[0].proves_visitor_choice);

            // 3. Person pause ended without change on a third navigation records neither runner
            //    intervention nor site acceptance nor audit entry.
            let unchanged = SnapshotBehavior::State {
                cookies: vec![cookie("session_login", "keep_login", WALL_DOMAIN)],
                storage: vec![],
            };
            let before = capture_snapshot(
                &driver,
                &mut played,
                &mut engine,
                &mut connection,
                &unchanged,
                "loader-person-no-change",
            )
            .await;
            let target = ConsentPauseTarget {
                page_id: &page_id,
                session_id: &session_id,
                run: &live.run,
                driver: &driver,
                accepted_consent: &accepted_consent,
                domain: WALL_DOMAIN,
                loader_id: Some("loader-person-no-change"),
                person: Some("carol"),
                surface: Some(Surface::Cli),
            };
            drive_cdp(
                &mut played,
                &mut engine,
                &mut connection,
                &unchanged,
                "loader-person-no-change",
                record_consent_pause_outcome(&target, before.as_ref(), ConsentPauseEnd::Approved),
            )
            .await;

            let snap = live.run.navigation_provenance.snapshot();
            assert!(snap[&nav_accepted].consent_acted());
            assert_eq!(
                snap[&nav_accepted].outcomes[0].actor,
                ProvenanceActor::Runner
            );
            assert!(snap[&nav_accepted].outcomes[0].proves_visitor_choice);

            assert!(snap[&nav_failed].consent_acted());
            assert_eq!(snap[&nav_failed].outcomes[0].actor, ProvenanceActor::Runner);
            assert!(!snap[&nav_failed].outcomes[0].proves_visitor_choice);

            let nav_person = NavigationKey::new(page_id.clone(), "loader-person-no-change");
            assert!(!snap[&nav_person].consent_acted());
            assert_eq!(snap[&nav_person].outcomes, []);
            assert_eq!(
                snap[&nav_person].non_runner_events,
                vec![NonRunnerEvent {
                    actor: ProvenanceActor::Person,
                    kind: "pause_ended_no_change".to_owned(),
                    detail: Some(WALL_DOMAIN.to_owned()),
                }]
            );
            assert_eq!(consent_audit_entries(&live), []);

            drop(live);
            drop((driver, played));
            tokio::join!(engine, connection);
        });
    }

    /// Regression for R6 B3 (#1615): `ConsentPauseEnd::Unapproved` (decline,
    /// timeout, or error) still diffs and updates `accepted_consent` (both
    /// `ConfirmedAccepted` and `EndedUnknown`), while suppressing Provenance
    /// and `CONSENT_WALL_ACCEPTED` Audit entries so decline/timeout traces
    /// remain exact.
    ///
    /// Covers: `story:6-255`
    #[test]
    fn consent_pause_unapproved_records_accepted_consent_without_provenance_or_audit() {
        let env = TestEnv::new();
        runtime().block_on(async {
            let (live, mut engine) = LiveRun::start(&env).await;
            let run_id = live.run.identity.id().clone();
            let (driver, mut played, mut connection) = played_page();
            let accepted_consent = AsyncMutex::new(ConsentAcceptedState::default());
            let page_id = PageId("page-unapproved".to_owned());
            let session_id = SessionId("session-unapproved".to_owned());

            let (before_state, after_state) = accepted_consent_snapshots();
            let before = capture_snapshot(
                &driver,
                &mut played,
                &mut engine,
                &mut connection,
                &before_state,
                "loader-unapproved",
            )
            .await;
            assert!(before.is_some());

            let target = ConsentPauseTarget {
                page_id: &page_id,
                session_id: &session_id,
                run: &live.run,
                driver: &driver,
                accepted_consent: &accepted_consent,
                domain: WALL_DOMAIN,
                loader_id: Some("loader-unapproved"),
                person: None,
                surface: Some(Surface::Cli),
            };
            let (state_changed, _) = drive_cdp(
                &mut played,
                &mut engine,
                &mut connection,
                &after_state,
                "loader-unapproved",
                record_consent_pause_outcome(&target, before.as_ref(), ConsentPauseEnd::Unapproved),
            )
            .await;
            assert!(state_changed);

            let state = accepted_consent.lock().await;
            assert!(state.is_verified(WALL_DOMAIN));
            assert!(!state.has_unconfirmed_scope());
            let (_, recorded) = state.iter().next().expect("recorded consent items");
            assert!(recorded.cookies.contains(&(
                WALL_DOMAIN.to_owned(),
                "/".to_owned(),
                "consent_choice".to_owned(),
            )));
            drop(state);

            // Zero NavigationProvenance non-runner events, zero Audit entries, zero consent Provenance.
            let nav_snap = live.run.navigation_provenance.snapshot();
            assert!(
                !nav_snap.contains_key(&NavigationKey::new(page_id.clone(), "loader-unapproved")),
                "Unapproved consent end must not emit non-runner NavigationProvenance"
            );
            assert!(
                consent_audit_entries(&live).is_empty(),
                "Unapproved consent end must emit zero CONSENT_WALL_ACCEPTED audit entries"
            );

            drop(live);
            drop((driver, played));
            tokio::join!(engine, connection);

            let version = ProductVersion::parse(env!("CARGO_PKG_VERSION"))
                .expect("invariant: package version parses");
            let prov_path = goodfetch_engine::home::Home::new(env.home().to_owned())
                .runs(&version)
                .join(run_id.as_str())
                .join(goodfetch_protocol::home::RUN_TRACE_PROVENANCE);
            if prov_path.exists() {
                let prov = read_provenance(&env, &run_id);
                assert!(
                    !prov
                        .iter()
                        .any(|e| e.get("action") == Some(&json!("consent"))),
                    "Unapproved consent end must emit zero consent Provenance entries: {prov:?}"
                );
            }
        });
    }
}
