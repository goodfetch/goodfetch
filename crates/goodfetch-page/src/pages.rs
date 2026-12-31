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

use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::browser_cache::PinnedArtifact;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::{
    CallContext, CallError, Contribution, Guard, RunOfCall, SessionSettingsAnswer,
};
use goodfetch_protocol::connection::{Form, WaitedFor};
use goodfetch_protocol::page::route::UrlMatcher;
use goodfetch_protocol::page::{Locator, Navigated, PageId, PageResponse};
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::settings::SettingsLayer;

use crate::approvals::Approvals;
use crate::blocks::{Block, BlockClassifier, NoBlocks};
use crate::browser_host::{self, RemoteSessions};
use crate::cdp::launch::Launcher;
use crate::code_sources::CodeSources;
use crate::dialogs::Dialogs;
use crate::guard::{self, Action, Request, SentMark, Window};
use crate::interception::Interception;
use crate::page_events::PageEvents;
use crate::page_navigation::Destination;
use crate::page_value::{BeforeNavigate, HandlerPages, ProgramPages};
use crate::proxy;
use crate::sessions::{self, OpenPage, PageEvent, Sessions};
use crate::trace;
use crate::url_pattern::UrlPattern;

mod actions;
mod aria_snapshot;
mod arrival;
pub(crate) mod blocked;
mod blocking_off;
mod borrow;
mod cdp_session;
mod challenge_ladder;
mod clean_up;
mod consent_pause;
mod discovery;
mod formats;
mod handlers;
mod hooks;
mod identity;
mod input;
mod lend;
mod locator_actions;
mod navigation;
mod opener;
mod pause;
mod plugin_extractor;
mod recovery_ladder;
mod scroll_collect;
mod selectors;
pub(crate) mod served_formats;
mod settlement;
mod storage;
mod uploads;
mod waits;

use handlers::{enclosing_handler, register_handlers};
use opener::Opener;

/// Whether `recovery`'s composed detection read saw a Consent prompt runner
/// first pass on the winning navigation document, paired with that document's
/// committed `loaderId` when known (#4553).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum ConsentObserved {
    #[default]
    None,
    Detected {
        loader: Option<String>,
    },
}

/// Whether composed detection includes the Consent prompt runner first pass.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ConsentDetection {
    Enabled,
    Off,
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

fn build_contribution_and_pages(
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
    let sessions = Sessions::new(
        (pins, launcher),
        interception.clone(),
        dialogs.clone(),
        approvals.clone(),
        Arc::clone(&handler_pages),
    );
    let lends = crate::lending::LendCoordinator::new(sessions.clone());
    let pages = Pages {
        sessions,
        interception,
        dialogs,
        pauses: pause::ActivePauses::default(),
        recovery: recovery_ladder::RecoveryLadder::default(),
        approvals: approvals.clone(),
        cdp_sessions: cdp_session::CdpSessions::default(),
        lends,
        code_sources: CodeSources::default(),
        product: handler_pages,
        blocks,
        remote: Arc::clone(&remote),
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

/// The engine's matcher for `matcher`.
fn pattern_of(matcher: &UrlMatcher) -> Result<UrlPattern, CallError> {
    Ok(match matcher {
        UrlMatcher::Glob { pattern } => UrlPattern::glob(pattern)?,
        UrlMatcher::Regex { pattern } => UrlPattern::regex(pattern)?,
    })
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

/// The engine's pages, which every call of every Connection shares.
#[derive(Clone)]
struct Pages {
    sessions: Sessions,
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
    lends: crate::lending::LendCoordinator,
    /// Two-factor authentication `code_sources` state (one-time use & webhooks).
    code_sources: CodeSources,
    /// The Product's seam that sets what its handlers' pages carry, which
    /// also serves the pages its fetch tiers opened from a document.
    product: Arc<dyn HandlerPages>,
    /// The Product's Block classification.
    blocks: Arc<dyn BlockClassifier>,
    /// Routing table of Sessions driven through remote Browser hosts.
    remote: Arc<RemoteSessions>,
}

impl Pages {
    /// The owner of the open page `page_id`, or `closed`.
    fn owner(&self, page_id: &PageId) -> Result<crate::page_owner::PageOwner, CallError> {
        self.sessions
            .page_owner(page_id)
            .ok_or_else(|| sessions::page_closed(page_id))
    }

    /// Resolves `page`'s Session-layered settings beneath its Run's resolved
    /// settings (ADR 0092).
    pub(super) fn session_settings(
        &self,
        page: &OpenPage,
    ) -> Result<Option<goodfetch_engine::settings::Resolved>, CallError> {
        let (_, own) = self.sessions.own_settings(&page.session)?;
        Ok(page.run.identity.settings().map(|settings| {
            settings
                .resolved()
                .beneath(&own)
                .expect("invariant: the Session's own settings opened beneath its Run's")
        }))
    }

    /// Returns the page's snapshotted `locator.test_id_attribute` (zero settings
    /// lookup per call; ADR 0140).
    pub(super) fn test_id_attribute(&self, page_id: &PageId) -> Arc<str> {
        self.sessions.test_id_attribute(page_id)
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
        let judged_pending = self.judge_unjudged(&page, page_id, None, context).await?;
        if !judged_pending {
            self.consent_verdict(
                page_id,
                &page,
                ConsentObserved::None,
                ConsentDeadline::start_action(&page),
                context,
            )
            .await?;
            self.wall_ask_verdict(page_id, &page, context).await?;
        }
        page.owner.ensure_fetch_if_wanted().await?;
        Ok(page)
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

    /// Raises the consent wall the Consent prompt runner left in the
    /// document the page `page_id` holds, once (ADR 0048).
    fn consent_wall(&self, page_id: &PageId) -> Result<(), CallError> {
        let walled = self
            .sessions
            .page_owner(page_id)
            .and_then(|owner| blocked::consent_wall(&owner));
        walled.map_or(Ok(()), Err)
    }

    /// The failure a route's handler, or else a dialog handler, left on
    /// `page` for the call it blocked or its next call.
    fn left_failure(page: &OpenPage) -> Option<CallError> {
        page.owner.take_left_failure()
    }
}

#[cfg(test)]
mod consent_pause_tests;
#[cfg(test)]
mod force_tests;
