//! The Consent prompt runner's engine side on Chromium (ADR 0048; spec
//! #577's `consent`): autoconsent's vendor rules, then its `reject`
//! heuristics, in every frame, out-of-process iframes included, then hiding
//! a prompt with no refusal that leaves the content readable. The runner's
//! bundle (the Clean-up crate's [`Runner`]) runs in the guard's isolated
//! world of every frame from each new document; the engine starts it there
//! once it added the world's binding, `Runtime.addBinding` named by the
//! world's name, again for every new document since with `Runtime` off V8
//! carries no binding to a new context, and reads its reports from
//! `Runtime.bindingCalled`, so nothing polls and `Runtime` is never
//! enabled. For each report the engine:
//!
//! - clicks the element the runner handed the guard, with the guard's
//!   check and arm, trusted input at the point in the page's viewport, and
//!   its disarm, holding the page's pointer so no locator action's gesture
//!   comes between; for a frame's element, every other frame's hiding is
//!   lifted for the click, so a hidden owner never swallows it, and the
//!   press waits until the pointer, moved there, reaches the element in its
//!   frame, since the browser sends another process's frame its input by
//!   where the page last drew it, which the lifting changes only once the
//!   page drew again;
//! - runs a snippet the snippet table classes in the main world there,
//!   through `DOM.resolveNode`, which resolves into the frame's main world,
//!   and `Runtime.callFunctionOn`;
//! - sets its part of the document's hiding sheet, the one live hiding
//!   writes too ([`Sheets`]), which no `document.styleSheets` lists;
//! - answers whether a consent wall is accepted: only on a domain a person
//!   approved in `consent.domains`, and never while it only detects;
//! - records what it did with each prompt in the Run trace's Provenance,
//!   an acceptance with its domain and the approval it came from, and
//!   keeps a wall left in the page's main frame for the page's next call,
//!   which raises it as `blocked` with `consent_required` ([`Walls`], which
//!   the page's owner holds, ADR 0146), and records its domain in the Run
//!   index, which "Needs you" offers for `consent.domains`.
//!
//! The browser's protocol is behind the page's [`CdpPage`]: the runner
//! names none of its types.
//!
//! With `consent.handling: detect` the runner still starts, to run the wall
//! test, but only looks: it clicks nothing, hides nothing and runs nothing
//! in the main world. With `consent.handling: off` nothing of the runner is
//! registered or started, and no wall is reported (#2434). A prompt with no refusal that leaves the content
//! readable and asks for no payment is hidden while the runner answers;
//! any other in the top frame is a consent wall. The Decision
//! provider (area 9's) is not here yet, nor `consent.on_wall: ask`, which
//! needs the Human pause to take a person's answer (A05-38) and opens no
//! page meanwhile. Firefox and `WebKit`'s route is A05-45's.

mod frames;
pub(crate) mod gpc;
mod messages;

use std::sync::Arc;
use std::time::Duration;

use goodfetch_clean_up_rules::consent::{self as bundle, Runner, World};
use goodfetch_counted_work::Row;
use goodfetch_engine::audit::{AuditLog, Origin};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_trace::RunTrace;
use goodfetch_engine::settings::RunSettings;
use goodfetch_engine::{CallError, RunIndex};
use goodfetch_protocol::audit::{Actor, CONSENT_WALL_ACCEPTED};
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::settings::{CONSENT_DOMAINS, CONSENT_ON_WALL};
use jiff::Timestamp;
use serde_json::{Value, json};
use tokio::sync::{OnceCell, watch};

use crate::sync::AsyncMutex as Mutex;

use self::frames::{Frame, Frames};
use self::messages::{
    ANSWER, Action, BINDING, Message, Outcome, PersonConsentAnswer, RESTART, SET_CONTROL, START,
};
use crate::cdp::driver::{GUARD_WORLD, PageDriver};
use crate::cdp::{CdpPage, ConsentEvent, ConsentEvents, NotTaken, TargetSession};
use crate::consent_walls::{Approval, Wall, Walls};
use crate::gesture_order::PointerAsks;
use crate::guard::{self, Element, Readiness};
use crate::hiding::{Part, Sheets};
use crate::interception::{ConsentHandling, domain_key};
use crate::page_children::{Child, ChildKind, OnChild};
use crate::trace::provenance;

/// How long the runner's click may wait for its target to be ready.
const CLICK_WINDOW: Duration = Duration::from_secs(3);

/// The longest one check of a click's target waits in the page.
const SLICE: Duration = Duration::from_millis(500);

/// How long past its own wait a frame's guard world may take to answer
/// before the frame counts as gone.
const GRACE: Duration = Duration::from_secs(2);

/// The longest a frame's guard world waits for one move of the pointer to
/// reach a click's target before the engine moves it again.
const MOVE_WAIT: Duration = Duration::from_millis(100);

/// The watch, in a frame's guard world, of whether the pointer reaches a
/// click's target there.
const POINTER: &str = include_str!("consent/pointer.js");

/// The engine's runner bundle, decompressed on the first page that needs
/// it, through a blocking task of that page's Run (ADR 0060), then shared.
#[derive(Clone, Default)]
pub(crate) struct Consent {
    runner: Arc<OnceCell<Arc<Runner>>>,
}

/// The identity and the powers of a Run its pages' Consent prompt runner
/// takes (ADR 0145): its Run trace, whose Provenance records what the
/// runner did with each prompt, and the Run index, where a wall's domain
/// is recorded for "Needs you".
pub(crate) struct RunPowers {
    pub(crate) identity: RunIdentity,
    pub(crate) session_id: SessionId,
    pub(crate) trace: RunTrace,
    pub(crate) run_index: RunIndex,
    pub(crate) audit: AuditLog,
    pub(crate) accepted_consent: Arc<Mutex<crate::consent_walls::ConsentAcceptedState>>,
    /// Live view control holder for this Session (`Some(person)` while a
    /// person holds control, `None` otherwise; ADR 0048).
    pub(crate) control_holder: watch::Receiver<Option<String>>,
}

/// Captures the page's current cookies and main-frame `localStorage` so a
/// consent-wall acceptance can diff and record only the items it set
/// (ADR 0048; ticket #2380).
pub(crate) async fn snapshot_consent_state(
    driver: &PageDriver,
) -> Option<crate::cdp::carried::Carried> {
    let mut storage = std::collections::BTreeMap::new();
    driver.capture_page_state(&mut storage).await.ok()
}

impl Consent {
    /// Starts the Consent prompt runner on the page `page_id`, which
    /// `driver` drives for the Run of `run`: the bundle in the guard's
    /// world of every frame from the next document on, out-of-process
    /// iframes attached as they appear, hiding through the page's `sheets`
    /// and leaving its walls in the page's `walls`; with the Run's
    /// `consent.handling: detect`, only looking; with `off`, not at all
    /// (#2434). It answers what the runner does with each of the page's
    /// children before it runs: an out-of-process iframe is prepared as the
    /// page is, and with `off` none is.
    ///
    /// # Errors
    ///
    /// The code of opening a page when the browser refuses a command.
    pub(crate) async fn start(
        &self,
        page_id: watch::Receiver<PageId>,
        (driver, pointer): (&PageDriver, PointerAsks),
        run: RunPowers,
        sheets: &Arc<Sheets>,
        walls: &Walls,
    ) -> Result<OnChild, CallError> {
        let answering = match ConsentHandling::of(&run.identity) {
            ConsentHandling::Answer => true,
            ConsentHandling::Detect => false,
            // Nothing judges a wall, so `consent.on_wall` asks nothing either.
            ConsentHandling::Off => return Ok(Arc::new(|_: &Child| Box::pin(async { true }))),
        };
        let resolved = run.identity.settings().map(RunSettings::resolved);
        let ask_on_wall = resolved
            .and_then(|resolved| resolved.effective(&CONSENT_ON_WALL))
            .is_some_and(|effective| effective.value == json!("ask"));
        let approval = resolved
            .and_then(|resolved| resolved.effective(&CONSENT_DOMAINS))
            .and_then(|effective| Approval::of(&effective.value, effective.layer));
        let runner = self
            .runner
            .get_or_init(|| async {
                let loaded = run.identity.owner().blocking(Runner::embedded).await.expect(
                    "invariant: the build wrote the Consent prompt runner's bundle with this binary",
                );
                Arc::new(loaded)
            })
            .await;
        let cdp = CdpPage::of(driver);
        let (session, events) = cdp.main_consent_events();
        let state_owner = run.identity.owner().state_owner();
        let shared = Arc::new(Shared {
            driver: driver.clone(),
            cdp,
            pointer,
            clock: run.identity.clock(),
            identity: run.identity,
            session_id: run.session_id,
            trace: run.trace,
            run_index: run.run_index,
            audit: run.audit,
            accepted_consent: run.accepted_consent,
            pending_accept_snapshot: Mutex::new(None),
            control_snapshot: Mutex::new(None),
            control_holder: run.control_holder,
            runner: Arc::clone(runner),
            frames: Mutex::owned(
                Frames::new(session.clone(), driver.main_frame().clone()),
                state_owner,
            ),
            sheets: Arc::clone(sheets),
            page_id,
            answering,
            ask_on_wall,
            approval,
            walls: walls.clone(),
        });
        shared
            .identity
            .metrics()
            .counted_work()
            .count(Row::RunnerRegistrations);
        prepare(&shared, &shared.cdp).await?;
        shared
            .identity
            .spawn(listen(Arc::clone(&shared), session, events));
        Ok(Arc::new(move |child: &Child| {
            let frame = (child.kind == ChildKind::Frame).then(|| {
                (
                    Arc::clone(&shared),
                    child.parent.clone(),
                    child.session.clone(),
                    child.target.clone(),
                )
            });
            Box::pin(async move {
                if let Some((shared, parent, session, target)) = frame {
                    attach(shared, parent, session, target).await;
                }
                // Prepared or not, the frame runs, as the runner only looks.
                true
            })
        }))
    }
}

/// One page's runner: its driver, its frames, its hiding sheets, whether
/// it answers, who approved accepting a wall, and the walls it leaves.
struct Shared {
    driver: PageDriver,
    /// The browser's primitives it drives the page with.
    cdp: CdpPage,
    /// Where it asks for the page's pointer, which each click holds.
    pointer: PointerAsks,
    /// Its Run, whose tasks its own are and whose work it counts.
    identity: RunIdentity,
    /// Its Session ID, attached to person consent answers (ADR 0048).
    session_id: SessionId,
    /// Its Run's Run trace.
    trace: RunTrace,
    /// Where a wall's domain is recorded for "Needs you".
    run_index: RunIndex,
    /// Audit log recording each accepted consent wall (ADR 0048; #2380).
    audit: AuditLog,
    /// Consent-set cookies and `localStorage` entries recorded per registrable
    /// domain in this Session (#2380).
    accepted_consent: Arc<Mutex<crate::consent_walls::ConsentAcceptedState>>,
    /// Pre-acceptance cookies and `localStorage` snapshot captured right before
    /// answering `"accept"` to a consent wall, diffed once `Action::Accepted`
    /// arrives (#2380).
    pending_accept_snapshot: Mutex<Option<crate::cdp::carried::Carried>>,
    /// Cookies and `localStorage` snapshot captured when a person takes Live
    /// view control, diffed if they accept a consent prompt during control so
    /// those items stay scoped to this Session (ADR 0048).
    control_snapshot: Mutex<Option<crate::cdp::carried::Carried>>,
    /// Current Live view control holder for this Session (`Some(person)` while
    /// held, `None` otherwise; ADR 0048).
    control_holder: watch::Receiver<Option<String>>,
    clock: Clock,
    runner: Arc<Runner>,
    frames: Mutex<Frames>,
    sheets: Arc<Sheets>,
    page_id: watch::Receiver<PageId>,
    answering: bool,
    ask_on_wall: bool,
    approval: Option<Approval>,
    /// The page's walls, which its owner holds.
    walls: Walls,
}

/// Puts the bundle on every new document of the target `cdp` sends its
/// commands to, the page's or an out-of-process iframe's, a failure
/// translated as opening a page's (`errors`); the page's owner attaches the
/// iframes, each paused until it is prepared too (`page_children::follow`).
async fn prepare(shared: &Shared, cdp: &CdpPage) -> Result<(), CallError> {
    cdp.add_world_script_opening(shared.runner.source().to_owned(), GUARD_WORLD)
        .await
}

/// Reads `session`'s events until its connection ends or the owner its
/// tasks start on, the page's, is cancelled, which takes every wall with it
/// (ADR 0146), handing each one that asks something to a task of its own, so
/// the connection never waits on this page.
async fn listen(shared: Arc<Shared>, session: TargetSession, mut events: ConsentEvents) {
    let owner = shared.identity.owner().clone();
    let is_main = shared.driver.is_main_session(&session);
    if is_main {
        let control_shared = Arc::clone(&shared);
        let control_owner = owner.clone();
        shared.identity.clone().spawn(async move {
            drive_control_watch(
                control_shared.control_holder.clone(),
                control_owner.cancelled(),
                |held| {
                    let shared = Arc::clone(&control_shared);
                    async move { apply_control_change(&shared, held).await }
                },
            )
            .await;
        });
    }
    loop {
        tokio::select! {
            () = owner.cancelled() => return,
            event = events.next() => {
                let Some(event) = event else {
                    break;
                };
                react(&shared, &session, event).await;
            }
        }
    }
    // The page's own target is gone: so is any wall it left.
    if is_main {
        shared.walls.new_document();
    }
}

/// Applies Live view control transitions sequentially on one task per page,
/// coalescing intermediate flaps through `watch::Receiver` so a quick
/// take-then-release can never race and leave the Consent prompt runner paused
/// (ADR 0048; F-07).
async fn drive_control_watch<F, Fut>(
    mut rx: watch::Receiver<Option<String>>,
    cancelled: impl std::future::Future<Output = ()>,
    mut apply: F,
) where
    F: FnMut(bool) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    tokio::pin!(cancelled);
    loop {
        tokio::select! {
            () = &mut cancelled => return,
            changed = rx.changed() => {
                if changed.is_err() {
                    return;
                }
            }
        }
        let held = rx.borrow_and_update().is_some();
        apply(held).await;
    }
}

/// Applies a Live view control takeover (`held == true`) or release
/// (`held == false`) to every frame of this page without polling (ADR 0048).
async fn apply_control_change(shared: &Shared, held: bool) {
    if held {
        let before = snapshot_consent_state(&shared.driver).await;
        *shared.control_snapshot.lock().await = before;
    } else {
        *shared.control_snapshot.lock().await = None;
    }
    let contexts = shared.frames.lock().await.all_contexts();
    for (target_session, context) in contexts {
        let _ = shared
            .driver
            .call_in(
                &target_session,
                context,
                SET_CONTROL,
                json!({ "held": held }),
            )
            .await;
    }
}

/// What `event` of `session` asks of the runner.
async fn react(shared: &Arc<Shared>, session: &TargetSession, event: ConsentEvent) {
    match event {
        ConsentEvent::Detached(detached) => {
            shared.frames.lock().await.forget_session(&detached);
            shared.sheets.forget_session(&detached);
        }
        ConsentEvent::Navigated(navigated) => {
            shared
                .sheets
                .navigated(session, &navigated.frame, &navigated.loader);
            // A new document in the page's main frame leaves the last one's
            // wall behind.
            if shared.driver.is_main_session(session) && navigated.main {
                shared.walls.new_document();
            }
            let shared = Arc::clone(shared);
            let session = session.clone();
            shared.identity.clone().spawn(async move {
                begin(&shared, &session, navigated.frame, navigated.loader).await;
            });
        }
        ConsentEvent::WithinDocument { frame } => {
            let context = shared.frames.lock().await.context(session, &frame);
            if let Some(context) = context {
                let shared = Arc::clone(shared);
                let session = session.clone();
                shared.identity.clone().spawn(async move {
                    let _ = shared
                        .driver
                        .call_in(&session, context, RESTART, Value::Null)
                        .await;
                });
            }
        }
        ConsentEvent::FrameDetached { frame } => {
            shared.frames.lock().await.forget_frame(session, &frame);
            shared.sheets.forget_frame(session, &frame);
        }
        ConsentEvent::BindingCalled {
            name,
            context,
            payload,
        } if name == BINDING => called(shared, session, context, &payload).await,
        ConsentEvent::BindingCalled { .. } => {}
    }
}

/// Takes the message `payload` the runner sent from the world whose
/// context is `context` on `session`.
async fn called(shared: &Arc<Shared>, session: &TargetSession, context: i64, payload: &str) {
    let frame = shared.frames.lock().await.frame_of(session, context);
    let Some(frame) = frame else { return };
    let Some(message) = Message::read(payload) else {
        tracing::debug!("the Consent prompt runner sent a message the engine does not read");
        return;
    };
    // What the first pass found, and a wall left, are taken in the order
    // the runner reported them, before the page's next event, so a call
    // waiting on the pass's end finds its wall.
    match &message {
        Message::Detected | Message::Settled => {
            first_pass(shared, &frame, &message).await;
            return;
        }
        Message::Outcome(outcome) if outcome.action == Action::Wall => {
            left_wall(shared, &frame, outcome).await;
        }
        _ => {}
    }
    let shared = Arc::clone(shared);
    shared.identity.clone().spawn(async move {
        answer(&shared, &frame, message).await;
    });
}

/// Prepares the out-of-process iframe on `session`, whose target is
/// `target`, a child of `parent`, before it runs.
async fn attach(
    shared: Arc<Shared>,
    parent: TargetSession,
    session: TargetSession,
    target: String,
) {
    shared.frames.lock().await.attach(&parent, &session, target);
    let events = shared.cdp.consent_events(&session);
    let iframe = CdpPage::of(&shared.driver.on_child(session.clone()));
    let prepared = async {
        iframe.follow_frames_opening().await?;
        prepare(&shared, &iframe).await
    }
    .await;
    match prepared {
        Ok(()) => shared
            .identity
            .clone()
            .spawn(listen(shared, session, events)),
        Err(failure) => {
            tracing::debug!(%failure, "an out-of-process iframe was not prepared for the Consent prompt runner");
        }
    }
}

/// Starts the runner in the guard's world of `frame`'s new document on
/// `session`, the document of `loader`, once its binding is there.
async fn begin(shared: &Shared, session: &TargetSession, frame: String, loader: String) {
    let made = shared.cdp.guard_world_on((session, &frame)).await;
    let Ok(context) = made else { return };
    shared
        .frames
        .lock()
        .await
        .document(session, frame.clone(), context, loader);
    if shared
        .cdp
        .bind(session, BINDING, GUARD_WORLD)
        .await
        .is_err()
    {
        return;
    }
    let control_held = shared.control_holder.borrow().is_some();
    let options = json!({
        "binding": BINDING,
        "answering": shared.answering,
        "control_held": control_held,
    });
    // The runner's start detects in the document from its first script on,
    // apart from the read that judges it once its navigation ended (ADR
    // 0140, open question 3).
    shared
        .identity
        .metrics()
        .counted_work()
        .count(Row::NavigationDetectionReads);
    let driver = &shared.driver;
    match driver.call_in(session, context, START, options).await {
        Ok(Value::String(started)) if started == "absent" => {
            tracing::debug!(
                "a document's guard world never ran the Consent prompt runner's bundle"
            );
        }
        Err(unanswered) if unanswered.is_world_gone() => {
            shared.cdp.forget_guard_world_on((session, &frame), context);
        }
        _ => {}
    }
}

/// Carries out `message` of the runner in `frame`, and answers it.
async fn answer(shared: &Shared, frame: &Frame, message: Message) {
    let (id, value) = match message {
        Message::Click { id, handle } => (id, json!(click(shared, frame, handle).await)),
        Message::Eval { id, snippet, code } => {
            let ran = bundle::world(&snippet) == Some(World::Main)
                && main_world(shared, frame, &code).await.unwrap_or(false);
            (id, json!(ran))
        }
        Message::Sheet { id, text } => {
            // A sheet for a document that went is never written into the
            // frame's next one.
            if current(shared, frame).await
                && let Err(failure) = shared
                    .sheets
                    .set((&frame.session, &frame.id), Part::Consent, text, None)
                    .await
            {
                tracing::debug!(%failure, "the Consent prompt runner's hiding sheet was not set");
            }
            (id, json!(true))
        }
        Message::Wall { id, .. } => {
            let reply = wall_answer(shared, frame).await;
            if reply == "accept" {
                let before = snapshot_consent_state(&shared.driver).await;
                *shared.pending_accept_snapshot.lock().await = before;
            }
            (id, json!(reply))
        }
        Message::Outcome(outcome) => {
            tracing::debug!(action = ?outcome.action, rule = %outcome.rule, "Consent prompt");
            recorded(shared, frame, &outcome).await;
            return;
        }
        Message::PersonAnswer { url, answer, rule } => {
            record_person_consent_answer(shared, &url, answer, &rule).await;
            return;
        }
        Message::Detected | Message::Settled => return,
    };
    let _ = shared
        .driver
        .call_in(
            &frame.session,
            frame.context,
            ANSWER,
            json!({ "id": id, "value": value }),
        )
        .await;
}

/// The engine's answer to a consent wall in `frame`'s document: `accept`
/// only while the runner answers and on a domain `consent.domains`
/// approves, `block` otherwise.
async fn wall_answer(shared: &Shared, frame: &Frame) -> &'static str {
    let approved = shared.answering
        && match &shared.approval {
            Some(approval) => document_url(shared, frame)
                .await
                .is_some_and(|url| approval.covers(&url).is_some()),
            None => false,
        };
    if approved { "accept" } else { "block" }
}

/// The URL of `frame`'s current document, read in its guard world.
async fn document_url(shared: &Shared, frame: &Frame) -> Option<String> {
    match shared
        .driver
        .call_in(
            &frame.session,
            frame.context,
            "function url() { return location.href; }",
            Value::Null,
        )
        .await
    {
        Ok(Value::String(url)) => Some(url),
        _ => None,
    }
}

/// Records `outcome`, what the runner did with a prompt of `frame`'s
/// document, in the Run trace's Provenance: an acceptance with its domain
/// and the approval it came from. A wall left in the page's main frame's
/// current document is kept for the page's next call.
async fn recorded(shared: &Shared, frame: &Frame, outcome: &Outcome) {
    let mut entry = json!({
        "action": "consent",
        "page_id": shared.page_id.borrow().clone(),
        "url": outcome.url,
        "answer": outcome.action,
        "rule": outcome.rule,
    });
    if let Some(verified) = outcome.verified {
        entry["verified"] = json!(verified);
    }
    if let Some(reason) = outcome.reason {
        entry["reason"] = json!(reason);
    }
    match outcome.action {
        Action::Accepted => {
            if let Some(approval) = &shared.approval {
                let domain = approval
                    .covers(&outcome.url)
                    .or_else(|| domain_key(&outcome.url));
                entry["domain"] = json!(domain);
                entry["approval"] = json!({ "key": CONSENT_DOMAINS.name, "layer": approval.layer });
                if let Some(domain_name) = domain {
                    let before = shared.pending_accept_snapshot.lock().await.take();
                    if let Some(before) = before
                        && let Some(after) = snapshot_consent_state(&shared.driver).await
                    {
                        let diff =
                            crate::cdp::carried::Carried::diff_consent_items(&before, &after);
                        shared
                            .accepted_consent
                            .lock()
                            .await
                            .record(&domain_name, diff);
                    }
                    let origin = Origin {
                        actor: Actor::Engine,
                        surface: None,
                        layer: Some(approval.layer),
                        run_id: Some(shared.identity.id().clone()),
                    };
                    let now = Timestamp::try_from(shared.identity.point_in_time())
                        .unwrap_or(Timestamp::UNIX_EPOCH);
                    if let Err(error) = shared
                        .audit
                        .record(
                            &origin,
                            &CONSENT_WALL_ACCEPTED,
                            json!({
                                "domain": domain_name,
                                "key": CONSENT_DOMAINS.name,
                                "layer": approval.layer,
                                "url": outcome.url,
                            }),
                            now,
                        )
                        .await
                    {
                        tracing::warn!(%error, "could not record consent wall acceptance in Audit log");
                    }
                }
            }
        }
        Action::Wall => {
            let rule = outcome
                .reason
                .unwrap_or(messages::WallReason::Covers)
                .rule();
            entry["cause"] = json!(goodfetch_protocol::block::BlockCause::ConsentRequired);
            entry["block_rule"] = json!(rule);
            // "Needs you" offers the domain for `consent.domains`.
            if main(shared, frame)
                && let Some(domain) = domain_key(&outcome.url)
                && let Err(error) = shared
                    .run_index
                    .record_consent_wall(&shared.identity, domain)
                    .await
            {
                tracing::warn!(%error, "the Run index did not record the consent wall: \"Needs you\" does not offer its domain");
            }
        }
        Action::Refused | Action::Hidden | Action::Left | Action::Failed => {}
    }
    shared
        .identity
        .metrics()
        .counted_work()
        .count(Row::NavigationProvenanceEntries);
    provenance(&shared.trace, entry).await;
}

/// Whether `frame` is the page's main frame.
fn main(shared: &Shared, frame: &Frame) -> bool {
    shared.driver.is_main_frame(&frame.session, &frame.id)
}

/// Whether `frame`'s document is its frame's current one.
async fn current(shared: &Shared, frame: &Frame) -> bool {
    shared
        .frames
        .lock()
        .await
        .context(&frame.session, &frame.id)
        == Some(frame.context)
}

/// Keeps the wall `outcome` left in `frame`'s document for the page's next
/// call, when that document is the page's main frame's current one.
async fn left_wall(shared: &Shared, frame: &Frame, outcome: &Outcome) {
    let rule = outcome
        .reason
        .unwrap_or(messages::WallReason::Covers)
        .rule();
    let frames = shared.frames.lock().await;
    let current = frames.context(&frame.session, &frame.id) == Some(frame.context);
    let loader = frames.loader(&frame.session, &frame.id);
    drop(frames);
    if main(shared, frame)
        && current
        && let Some(loader) = loader
    {
        if shared.ask_on_wall
            && let Some(domain) = domain_key(&outcome.url)
        {
            shared.walls.put_ask(Wall { loader, rule }, domain);
        } else {
            shared.walls.put(Wall { loader, rule });
        }
    }
}

/// Takes what the runner's first pass on `frame`'s document reported,
/// `message`: in the page's main frame, a prompt found makes the page's
/// calls wait for the pass's end; the pass's end lets them go, and starts
/// live hiding on the document, which waited for it (ADR 0048).
async fn first_pass(shared: &Shared, frame: &Frame, message: &Message) {
    if !current(shared, frame).await {
        return;
    }
    let main = main(shared, frame);
    match message {
        Message::Detected if main => shared.walls.detected(),
        Message::Settled => {
            if main {
                shared.walls.settled();
            }
            if let Err(failure) = shared.sheets.release(&frame.session, &frame.id, None).await {
                tracing::debug!(%failure, "live hiding did not start on a document after the Consent prompt runner's first pass");
            }
        }
        _ => {}
    }
}

/// Records a person's own consent answer made while holding Live view control
/// in Provenance and the Audit log, scoped strictly to this Session without
/// widening `consent.domains` (ADR 0048).
async fn record_person_consent_answer(
    shared: &Shared,
    url: &str,
    answer: PersonConsentAnswer,
    rule: &str,
) {
    // The person answered the prompt directly: clear any pending consent wall
    // on this document so automation does not raise `consent_required`.
    let _ = shared.walls.take();
    let _ = shared.walls.take_ask();
    let person = shared.control_holder.borrow().clone();
    let grant_id = person
        .as_deref()
        .and_then(|who| who.strip_prefix("grant:"))
        .map(ToOwned::to_owned);
    let domain = domain_key(url);
    let answer_str = match answer {
        PersonConsentAnswer::Accepted => "accepted_by_person",
        PersonConsentAnswer::Refused => "refused_by_person",
    };
    if answer == PersonConsentAnswer::Accepted
        && let Some(domain_name) = domain.as_deref()
    {
        let before = shared.control_snapshot.lock().await.clone();
        if let Some(before) = before
            && let Some(after) = snapshot_consent_state(&shared.driver).await
        {
            let diff = crate::cdp::carried::Carried::diff_consent_items(&before, &after);
            shared
                .accepted_consent
                .lock()
                .await
                .record(domain_name, diff);
        }
    }
    let mut entry = json!({
        "action": "consent",
        "page_id": shared.page_id.borrow().clone(),
        "session_id": shared.session_id,
        "url": url,
        "answer": answer_str,
        "rule": rule,
        "scope": "session",
    });
    if let Some(domain_name) = &domain {
        entry["domain"] = json!(domain_name);
    }
    if let Some(who) = &person {
        entry["person"] = json!(who);
    }
    if let Some(grant) = &grant_id {
        entry["grant_id"] = json!(grant);
    }
    shared
        .identity
        .metrics()
        .counted_work()
        .count(Row::NavigationProvenanceEntries);
    provenance(&shared.trace, entry).await;

    let origin = Origin {
        actor: person.map_or(Actor::Engine, |name| Actor::Person { name }),
        surface: None,
        layer: None,
        run_id: Some(shared.identity.id().clone()),
    };
    let mut audit_details = json!({
        "domain": domain,
        "session_id": shared.session_id,
        "url": url,
        "answer": answer_str,
        "scope": "session",
    });
    if let Some(grant) = &grant_id {
        audit_details["grant_id"] = json!(grant);
    }
    let now = Timestamp::try_from(shared.identity.point_in_time()).unwrap_or(Timestamp::UNIX_EPOCH);
    if let Err(error) = shared
        .audit
        .record(&origin, &CONSENT_WALL_ACCEPTED, audit_details, now)
        .await
    {
        tracing::warn!(%error, "could not record person's consent answer in Audit log");
    }
}

/// Clicks the element `handle` of `frame`'s guard world through the guard,
/// within [`CLICK_WINDOW`]; whether it landed on it. Never clicks while a
/// person holds Live view control of the Session (ADR 0048).
async fn click(shared: &Shared, frame: &Frame, handle: u64) -> bool {
    if shared.control_holder.borrow().is_some() {
        return false;
    }
    let driver = &shared.driver;
    let element = Element {
        session: &frame.session,
        frame: &frame.id,
        context: frame.context,
        handle,
    };
    let end = shared.clock.now() + CLICK_WINDOW;
    loop {
        if shared.control_holder.borrow().is_some() {
            return false;
        }
        let remaining = end.saturating_duration_since(shared.clock.now());
        if remaining.is_zero() {
            return false;
        }
        let Some(pointer) = shared.pointer.lent().await else {
            return false;
        };
        if shared.control_holder.borrow().is_some() {
            return false;
        }
        let slice = remaining.min(SLICE);
        // A frame that goes away with its document may never answer: the
        // pointer is not held past the check's own slice and some grace.
        let checked =
            tokio::time::timeout(slice + GRACE, guard::check_element(driver, &element, slice))
                .await
                .unwrap_or(Readiness::Gone);
        match checked {
            Readiness::Ready { x, y } => {
                let Some(chain) = shared.frames.lock().await.owner_chain(frame) else {
                    return false;
                };
                let Ok((dx, dy)) = offset(shared, &chain).await else {
                    return false;
                };
                shared.sheets.lift(&frame.session, &frame.id).await;
                let reached =
                    chain.is_empty() || reach(shared, &element, (x + dx, y + dy), end).await;
                let pressed = if reached {
                    shared.cdp.pointer_press(x + dx, y + dy).await
                } else {
                    Ok(())
                };
                // A frame gone with the click never answers the disarm: the
                // click landed, as when its document went away.
                let landed = reached
                    && pressed.is_ok()
                    && tokio::time::timeout(GRACE, guard::landed_on(driver, &element))
                        .await
                        .unwrap_or(true);
                shared.sheets.restore().await;
                drop(pointer);
                if landed {
                    return true;
                }
            }
            Readiness::Waiting => {}
            Readiness::Gone => return false,
        }
    }
}

/// Moves the pointer to (`x`, `y`) of the page's viewport until a move reaches
/// `element` in its frame, within `end`; whether one did. The browser routes
/// each move as it would route a press, so a press that follows one goes
/// where it went.
async fn reach(
    shared: &Shared,
    element: &Element<'_>,
    (x, y): (f64, f64),
    end: tokio::time::Instant,
) -> bool {
    let driver = &shared.driver;
    let watch = |wait: Duration| {
        let argument = json!({
            "handle": element.handle,
            "wait": u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
        });
        tokio::time::timeout(
            wait + GRACE,
            driver.call_in(element.session, element.context, POINTER, argument),
        )
    };
    if !matches!(watch(Duration::ZERO).await, Ok(Ok(Value::String(seen))) if seen != "gone") {
        return false;
    }
    loop {
        let remaining = end.saturating_duration_since(shared.clock.now());
        if remaining.is_zero() || shared.cdp.pointer_move(x, y).await.is_err() {
            return false;
        }
        match watch(remaining.min(MOVE_WAIT)).await {
            Ok(Ok(Value::String(seen))) if seen == "over" => return true,
            Ok(Ok(Value::String(seen))) if seen != "gone" => {}
            _ => return false,
        }
    }
}

/// The distance of `frame`'s viewport from the page's: the content box of
/// each owner element on the way up, `chain`, read on its parent's target,
/// each owner scrolled into its parent's view first.
async fn offset(
    shared: &Shared,
    chain: &[(TargetSession, String)],
) -> Result<(f64, f64), NotTaken> {
    let (mut x, mut y) = (0.0, 0.0);
    for (session, frame) in chain {
        let (dx, dy) = shared.cdp.frame_owner_origin((session, frame)).await?;
        x += dx;
        y += dy;
    }
    Ok((x, y))
}

/// Runs `code` in `frame`'s main world with `Runtime` off: the guard's
/// world's `document` resolved, by its node, into the main world, where
/// `Runtime.callFunctionOn` calls it; its result as a boolean.
async fn main_world(shared: &Shared, frame: &Frame, code: &str) -> Result<bool, NotTaken> {
    shared
        .cdp
        .true_in_main_world((&frame.session, frame.context), code)
        .await
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::sync::{Notify, watch};
    use tokio_util::sync::CancellationToken;

    use super::drive_control_watch;
    use crate::sync::Mutex;

    #[derive(Default)]
    struct WatchState {
        in_flight: usize,
        max_concurrent: usize,
        applied: Vec<bool>,
        snapshot: Option<String>,
    }

    /// Rapid take (`Some("alice")`) followed immediately by release (`None`)
    /// must serialize through the single per-page watcher task so the slow
    /// takeover snapshot can never race past release and leave the Consent
    /// prompt runner permanently paused (F-07).
    #[test]
    fn control_watch_serializes_rapid_take_then_release_ending_unheld() {
        goodfetch_test_support::runtime().block_on(async {
            let (tx, rx) = watch::channel::<Option<String>>(None);
            let cancel = CancellationToken::new();

            let state = Arc::new(Mutex::new(WatchState::default()));
            let entered_take = Arc::new(Notify::new());
            let finish_take = Arc::new(Notify::new());
            let done_release = Arc::new(Notify::new());

            let driver = async {
                // Take control, wait until the async snapshot is in flight, then release immediately.
                tx.send_replace(Some("alice".to_owned()));
                entered_take.notified().await;
                tx.send_replace(None);
                // Unblock the slow takeover snapshot; release must run strictly after it.
                finish_take.notify_one();
                done_release.notified().await;
                cancel.cancel();
            };

            let watcher = drive_control_watch(rx, cancel.cancelled(), |held| {
                let state = Arc::clone(&state);
                let entered_take = Arc::clone(&entered_take);
                let finish_take = Arc::clone(&finish_take);
                let done_release = Arc::clone(&done_release);
                async move {
                    {
                        let mut guard = state.lock();
                        guard.in_flight += 1;
                        guard.max_concurrent = guard.max_concurrent.max(guard.in_flight);
                    }
                    if held {
                        // Simulate slow async `snapshot_consent_state`.
                        entered_take.notify_one();
                        finish_take.notified().await;
                        state.lock().snapshot = Some("snap".to_owned());
                    } else {
                        state.lock().snapshot = None;
                    }
                    {
                        let mut guard = state.lock();
                        guard.applied.push(held);
                        guard.in_flight -= 1;
                    }
                    if !held {
                        done_release.notify_one();
                    }
                }
            });

            tokio::join!(watcher, driver);

            let guard = state.lock();
            assert_eq!(guard.max_concurrent, 1);
            assert_eq!(guard.applied, vec![true, false]);
            assert_eq!(guard.snapshot, None);
        });
    }
}
