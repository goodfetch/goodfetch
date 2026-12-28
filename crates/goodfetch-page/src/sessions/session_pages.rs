//! A Session's pages (ADR 0085; pitfall B15): every page as it opens, one
//! the program opened or a popup one of the Session's pages opened, taken
//! in the same way: its events and dialogs are read, the interception,
//! live hiding and the Consent prompt runner start on it, and the Session's
//! `page` event announces it, all before its first request leaves. A popup
//! takes its opener's value, so its navigations pass the opener's gate and
//! its commands its lease check (ADR 0087), and registers no response
//! observer, so nothing it loads is kept (ADR 0110); its opener emits
//! `popup`. `session.pages` lists the open pages, `session.on` listens to
//! the `page` event, and `page.close` closes a page.
//!
//! A popup waits for the governor's admission of one more browser page, as
//! a page the program opens does, paused in the browser meanwhile.
//!
//! Size: page adoption (`take_in`/`finish_adopt` and `Unadopted`/`TakenIn`
//! drop cleanup), popup hand-off, target watching, and `session.pages`/
//! `page.close` share the Session's page-table and admission invariants.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::browser_run::BrowserRun;
use goodfetch_engine::events::Events;
use goodfetch_engine::governor::Permit;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::settings::Values;
use goodfetch_engine::tasks::TaskStarter;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_protocol::connection::ClosedValue;
use goodfetch_protocol::page::events::PageEventName;
use goodfetch_protocol::page::session_pages::{
    PAGE_CLOSE, PAGE_POPUP, PagePopup, SESSION_PAGE, SessionOnEnded, SessionPages,
};
use goodfetch_protocol::page::{PageId, PageOpened, SessionId};
use goodfetch_protocol::settings::page_check::PageCheck;
use tokio::sync::watch;
use tracing::Instrument as _;

use super::charset_refetch;
use super::life::{Ending, PageLife};
use super::lifecycle::PageEffect;
use super::robots_txt;
use super::{
    OpenPage, OpenPageInner, Session, Sessions, State, action_timeout, events_run,
    interception_run, wait_deadline,
};
use crate::cdp::driver::{
    GUARD_MARKER, GUARD_WORLD, PageDriver, SessionEgress, counted_as_stealth_setup,
};
use crate::cdp::{CdpPage, TargetId};
use crate::consent;
use crate::consent_walls::Walls;
use crate::dialogs::PageDialogs;
use crate::errors::page_closed;
use crate::fingerprint_method::{self, FingerprintPlan};
use crate::gesture_order::{GestureOrder, PointerAsks};
use crate::hiding::{Hiding, PageHiding, Sheets, StartHiding};
use crate::init_scripts::InitScripts;
use crate::interception::{
    CharsetRefetch, ConsentHandling, OnDocument, PageHooks, PageInterception, PageRun,
};
use crate::page_children::{self, OnChild};
use crate::page_events::{self, PageEvents, Refusals};
use crate::page_owner::{BrowserPagePart, PageOwner, PageParts, RequestPart};
use crate::page_value::{Observer, PageValue, Reader};
use crate::pool::InBrowser;
use crate::recovery::{Checking, Declared};

/// A page being taken in by its Session. Dropping an [`Adopting`] before
/// [`Sessions::take_in`] transfers it into [`TakenIn`] — even before the
/// future is first polled — closes its target and releases its browser slot.
pub(super) struct Adopting {
    /// Its Session.
    pub(super) open: Arc<Session>,
    /// Its driver and browser slot, closed on drop until handed to [`TakenIn`].
    pub(super) page: Unadopted,
    /// Its admission of the governor's `browser_page` kind.
    pub(super) admission: Permit,
    /// The engine's event stream its events go on.
    pub(super) events: Events,
    /// Its response observer, when one is registered.
    pub(super) observer: Option<Observer>,
    /// Its own settings: none for a popup, which takes its Session's.
    pub(super) settings: Values,
    /// When adopting a popup, decrements its opener's `open_popups` count on drop.
    pub(super) popup_of: Option<Arc<super::PopupOfOpener>>,
}

/// A page that has been committed to its Session's tables and watcher and only
/// needs popup registration and `SESSION_PAGE` publication (outside any
/// cancellable opening deadline, so a committed page never returns
/// `deadline_exceeded`).
pub(super) struct Adopted {
    page: PageId,
    session: SessionId,
    open: Arc<Session>,
    driver: PageDriver,
    stream: Events,
}

/// Closes a newly opened target and releases its browser slot if dropped
/// before [`TakenIn`] is constructed (whether before first poll or while
/// awaiting `next_page_id()`).
pub(super) struct Unadopted {
    page: Option<(PageDriver, InBrowser)>,
    run: Arc<BrowserRun>,
}

impl Unadopted {
    pub(super) fn new(driver: PageDriver, in_browser: InBrowser, run: Arc<BrowserRun>) -> Self {
        Self {
            page: Some((driver, in_browser)),
            run,
        }
    }

    /// Consumes this guard, disarming its drop-close cleanup and returning the
    /// opened `(PageDriver, InBrowser)` for immediate transfer into [`TakenIn`].
    fn into_parts(mut self) -> (PageDriver, InBrowser) {
        self.page
            .take()
            .expect("invariant: unadopted page taken once")
    }
}

impl Drop for Unadopted {
    fn drop(&mut self) {
        if let Some((driver, in_browser)) = self.page.take() {
            self.run.identity.spawn(async move {
                driver.close().await;
                drop(in_browser);
            });
        }
    }
}

/// A page its Session is taking in, until it is kept: if its taking in
/// fails, or its future is dropped (a tier race's navigation that lost
/// while its page opened), its events, dialogs and interception are taken
/// out and its target closes, as an [`EnginePage`](super::EnginePage)'s
/// does. Each of those parts holds the page's driver, and so its browser
/// and its Run: one left behind would keep them past the Run's end, though
/// the end no longer waits for it (#1763).
struct TakenIn {
    page: PageId,
    /// The Page ID of the request it serves, which its request part's
    /// parts read: one cell, `page` until a replacement writes it.
    served: Arc<watch::Sender<PageId>>,
    driver: PageDriver,
    run: Arc<BrowserRun>,
    /// Its Run's identity that starts its parts' tasks on its owner.
    tasks: RunIdentity,
    /// Its place in its browser, until it is kept.
    in_browser: Option<InBrowser>,
    /// Its events, once they are read.
    events: Option<PageEvents>,
    /// Its dialogs, once they are read.
    dialogs: Option<PageDialogs>,
    /// Its init scripts, once its frames take them.
    init_scripts: Option<InitScripts>,
    /// Its side of the interception, once the interception holds it.
    interception: Option<PageInterception>,
    /// The consent walls its Consent prompt runner leaves.
    walls: Walls,
    /// Its hiding, once live hiding and the Consent prompt runner started.
    hiding: Option<Hiding>,
    /// Shared Live view screencast frame slot reused by Timeline capture.
    latest_frame: crate::cdp::LatestFrame,
}

impl TakenIn {
    /// The page goes into its Session's table with nothing awaited first,
    /// where its close, its Session's end or its Run's takes it out:
    /// answers its place in its browser, and its parts its owner holds.
    fn kept(mut self) -> (InBrowser, PageParts, crate::cdp::LatestFrame) {
        let in_browser = self
            .in_browser
            .take()
            .expect("invariant: a page being taken in holds its place until it is kept");
        let events = self
            .events
            .take()
            .expect("invariant: a page's events are read before it is held");
        let dialogs = self
            .dialogs
            .take()
            .expect("invariant: a page's dialogs are read before it is held");
        let init_scripts = self
            .init_scripts
            .take()
            .expect("invariant: a page's frames take its init scripts before it is held");
        let interception = self
            .interception
            .take()
            .expect("invariant: a page is kept once the interception holds it");
        let hiding = self
            .hiding
            .take()
            .expect("invariant: a page is kept once its hiding started");
        (
            in_browser,
            PageParts {
                browser: BrowserPagePart {
                    walls: self.walls.clone(),
                    hiding,
                    worlds: self.driver.worlds().clone(),
                },
                request: RequestPart {
                    page_id: Arc::clone(&self.served),
                    events,
                    dialogs,
                    init_scripts,
                    interception,
                    recovery: crate::page_owner::PageRecovery::default(),
                    challenge: crate::page_owner::PageChallenge::default(),
                    wall_ask: crate::wall_state::WallAskSlot::default(),
                    observed_document: crate::page_owner::ObservedDocument::default(),
                },
                tasks: self.tasks.clone(),
            },
            self.latest_frame.clone(),
        )
    }
}

impl Drop for TakenIn {
    fn drop(&mut self) {
        let Some(in_browser) = self.in_browser.take() else {
            return;
        };
        if let Some(events) = &self.events {
            events.close();
        }
        if let Some(dialogs) = &self.dialogs {
            dialogs.close();
        }
        if let Some(interception) = &self.interception {
            interception.close();
        }
        let driver = self.driver.clone();
        self.run.identity.spawn(async move {
            driver.close().await;
            drop(in_browser);
        });
    }
}

/// How many calls listen to one Session's `page` event, which the Session
/// holds, so the count goes with it (ADR 0146). A call is counted when it
/// arrives if its Session is open then, so a page published while the
/// call waits is not missed. Clones share it.
#[derive(Clone, Default)]
pub(super) struct PageListeners(
    #[expect(
        clippy::disallowed_types,
        reason = "one count, added to and read alone, never with another lock or value it must agree with, so there is no interleaving to test under loom (ADR 0060)"
    )]
    Arc<std::sync::atomic::AtomicUsize>,
);

impl PageListeners {
    /// Whether any call listens to the Session's `page` event.
    fn any(&self) -> bool {
        self.0.load(Ordering::Acquire) > 0
    }

    /// Counts one listener of the Session's `page` event while the answer
    /// lives.
    fn listen(&self) -> Listening {
        self.0.fetch_add(1, Ordering::AcqRel);
        Listening(Some(self.clone()))
    }
}

/// One listener of a Session's `page` event, counted while it lives; not
/// yet counted when its Session was not open as its call arrived.
pub(crate) struct Listening(Option<PageListeners>);

impl Drop for Listening {
    fn drop(&mut self) {
        if let Some(listeners) = &self.0 {
            listeners.0.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

impl Sessions {
    /// The ID of the next page the engine opens.
    async fn next_page_id(&self) -> PageId {
        next_page_id(&mut *self.state.lock().await)
    }

    /// The page `page`, which `driver` drives for `run` in its place
    /// `in_browser`, as it starts being taken in, its events going on
    /// `stream` and to `observer`: its events, read from before its requests
    /// pause so every request of the page is followed, its init scripts and
    /// its dialogs, each starting its tasks on `tasks`, the Run's identity
    /// that starts them on the page's owner; with the page's refusals and
    /// what each of its out-of-process frames takes before it runs: the
    /// page's events read the frame's network and the frame takes the
    /// page's init scripts (H7, M20).
    fn taking_in(
        &self,
        page_ctx: TakingInPage<'_>,
        in_browser: InBrowser,
        event_ctx: TakingInEvents<'_>,
    ) -> (TakenIn, Refusals, Vec<OnChild>) {
        let TakingInPage {
            page,
            driver,
            run,
            tasks,
        } = page_ctx;
        let TakingInEvents {
            stream,
            observer,
            trace_capture,
        } = event_ctx;
        let refusals = Refusals::default();
        let served = Arc::new(watch::Sender::new(page.clone()));
        let events = PageEvents::start(
            served.subscribe(),
            driver.clone(),
            page_events::RunPowers {
                identity: tasks.clone(),
                ..events_run(run)
            },
            stream.clone(),
            refusals.clone(),
            wait_deadline(&run.identity),
            page_events::PageEventsOptions {
                observer,
                trace_capture,
            },
        );
        let latest_frame = events.latest_frame();
        let cdp = CdpPage::of(driver);
        let init_scripts = InitScripts::new(cdp.clone(), tasks.clone(), served.subscribe());
        let in_frames = vec![events.frames(), init_scripts.frames()];
        let dialogs = self.dialogs.start(served.subscribe(), cdp, tasks);
        let taken_in = TakenIn {
            page: page.clone(),
            served,
            driver: driver.clone(),
            run: Arc::clone(run),
            tasks: tasks.clone(),
            in_browser: Some(in_browser),
            events: Some(events),
            dialogs: Some(dialogs),
            init_scripts: Some(init_scripts),
            interception: None,
            walls: Walls::default(),
            hiding: None,
            latest_frame,
        };
        (taken_in, refusals, in_frames)
    }

    /// Takes in the page `adopting` describes as one of its Session's: it is
    /// named, followed and announced, and its Session's popups handed back
    /// to it; `closed` when its Session closed meanwhile.
    pub(super) async fn adopt(&self, adopting: Adopting) -> Result<PageId, CallError> {
        let adopted = self.take_in(adopting).await?;
        Ok(self.finish_adopt(adopted).await)
    }

    /// Takes in the page `adopting` describes and commits it to its Session's
    /// tables and watcher, returning an [`Adopted`] handle for
    /// [`Self::finish_adopt`]; `closed` when its Session closed meanwhile.
    ///
    /// # Cancel safety
    ///
    /// Fully cancel-safe: dropping the future at any `.await` leaves no
    /// `OpenPage`, governor `Permit`, `InBrowser`, or unwatched tab behind,
    /// and closes the target. Once the page commits to its Session's tables,
    /// nothing awaits before returning `Ok(Adopted)`.
    #[expect(
        clippy::too_many_lines,
        reason = "commits a page atomically into its Session and index with snapshotted settings and no await after disarming `unkept`"
    )]
    pub(super) async fn take_in(&self, adopting: Adopting) -> Result<Adopted, CallError> {
        let Adopting {
            open,
            page: unadopted,
            admission,
            events: stream,
            observer,
            settings,
            popup_of,
        } = adopting;
        let run = Arc::clone(&open.run);
        let session = super::session_id(run.identity.id(), open.position);
        let action_timeout = action_timeout(&run.identity);
        let page = self.next_page_id().await;
        let (driver, in_browser) = unadopted.into_parts();
        let browser = in_browser.browser();
        // The owner's tasks, which start before it does, its parts' among
        // them: their following ends with the page if the page is never
        // kept.
        let tasks = open.owner.child();
        let unkept = tasks.token().clone().drop_guard();
        let starting = run.identity.starting_on(&tasks);
        let (mut taken_in, refusals, in_frames) = self.taking_in(
            TakingInPage {
                page: &page,
                driver: &driver,
                run: &run,
                tasks: &starting,
            },
            in_browser,
            TakingInEvents {
                stream: &stream,
                observer,
                trace_capture: open.trace_capture.clone(),
            },
        );
        if let (Some(refused), Some(events)) = (
            open.fingerprint
                .as_ref()
                .and_then(FingerprintPlan::runtime_refusal),
            &taken_in.events,
        ) {
            events.refuse_runtime(refused);
        }
        // The runner clicks on the page while it is taken in, before its
        // owner starts and lends it the pointer.
        let (order, pointer) = GestureOrder::new();
        let (routed, fingerprint_script) = self
            .hold(
                HoldPage {
                    taken_in: &mut taken_in,
                    session: &session,
                    tasks: &tasks,
                    starting: &starting,
                    driver: &driver,
                    open: &open,
                },
                HoldParts {
                    refusals,
                    in_frames,
                    pointer,
                },
            )
            .await?;
        if !open.pages.open() {
            return Err(self.closed_session(&session));
        }
        let life = PageLife::new(page.clone(), driver.value().lease().cloned(), routed);
        let page_check = open.checking(driver.value().page_check())?;
        let human_input = match &open.human_input {
            Some(plan) => {
                let locale = open.effective_locale.as_deref().or_else(|| {
                    open.fingerprint
                        .as_ref()
                        .and_then(FingerprintPlan::language)
                });
                let scroll = if open.fingerprint.as_ref().and_then(FingerprintPlan::os)
                    == Some(goodfetch_identity_profile::Os::Macos)
                {
                    crate::human_input::ScrollStyle::TrackpadInertial
                } else {
                    crate::human_input::ScrollStyle::MouseWheel
                };
                let mobile_touch = open
                    .fingerprint
                    .as_ref()
                    .is_some_and(FingerprintPlan::is_android_mobile);
                let style = crate::human_input::InputStyle {
                    keyboard: crate::human_input::KeyboardLayout::from_locale(locale),
                    scroll,
                    mobile_touch,
                };
                Some(plan.for_page(run.entropy.fork().await, style))
            }
            None => None,
        };
        // Nothing awaits from here until `Ok(Adopted)` returns, so a
        // committed page can never be dropped by a timeout wrapper.
        let (in_browser, parts, latest_frame) = taken_in.kept();
        let owner = PageOwner::start(
            (&open.owner, tasks),
            run.identity.span(),
            (parts, order),
            page_closed(&page),
            run.identity.metrics(),
        );
        unkept.disarm();
        self.keep_page_owner(page.clone(), owner.clone());
        let test_id_attribute =
            super::resolve_test_id_attribute(&settings, &open.settings, &run.identity);
        let action_force = super::resolve_action_force(&settings, &open.settings, &run.identity);
        let popup_driver = driver.clone();
        let visibility = if session_is_headful(&open, &run) {
            super::PageVisibility::Visible
        } else {
            super::PageVisibility::Headless
        };
        let opened = OpenPage::new(OpenPageInner {
            clock: run.identity.clock(),
            page_check,
            action_timeout,
            run,
            session: session.clone(),
            settings,
            test_id_attribute,
            action_force,
            driver,
            owner,
            life,
            injections: open.injections.clone(),
            human_input,
            browser_family: open.browser_family,
            accepted_consent: Arc::clone(&open.accepted_consent),
            proxy: open.proxy.clone(),
            identified: open.access_mode == crate::access_mode::AccessMode::Identified,
            always_logged_in: open.is_profile_directory || open.borrowed_source.is_some(),
            visibility,
            admission: Arc::new(admission),
            in_browser: Arc::new(in_browser),
            open_popups: super::new_popup_counter(),
            _popup_of: popup_of,
            fingerprint_script: Arc::new(crate::sync::Mutex::new(fingerprint_script)),
            lend_teardown: open.lend_teardown.clone(),
            session_quarantine: Arc::clone(&open.lend_quarantine),
            page_quarantine: Arc::new(crate::sync::Mutex::new(None)),
            last_origin: Arc::new(crate::sync::Mutex::new(None)),
            trace_capture: open.trace_capture.clone(),
            latest_frame,
        });
        // Its Session holds it before the index names it: a Session that
        // ended meanwhile, or ends now, takes it with its own pages.
        if !open.pages.hold(page.clone(), opened.clone()) {
            self.close_page_owners(std::slice::from_ref(&page));
            return Err(self.closed_session(&session));
        }
        if !self.index.kept(&page, (&session, &open)) {
            return Err(self.closed_session(&session));
        }
        self.watch(&opened, Arc::clone(&open), browser);
        Ok(Adopted {
            page,
            session,
            open,
            driver: popup_driver,
            stream,
        })
    }

    /// Completes popup registration and `SESSION_PAGE` announcement for a page
    /// already committed by [`Self::take_in`].
    pub(super) async fn finish_adopt(&self, adopted: Adopted) -> PageId {
        let Adopted {
            page,
            session,
            open,
            driver,
            stream,
        } = adopted;
        // Its popups are followed once it is in its Session, so no lock of
        // the Sessions is held across the Session's frames' lock
        // (STYLE.md); a popup it opens finds its opener there.
        self.follow_popups(&session, &open, &driver).await;
        if open.page_listeners.any() {
            let ev = PageOpened {
                page_id: page.clone(),
                session_id: session.clone(),
            };
            stream.publish(&SESSION_PAGE, Some(&session.0), &ev).await;
        }
        page
    }

    /// Puts the page `taken_in` takes in, of the Session `session`, `open`,
    /// which `driver` drives with the Session's own settings, under the
    /// interception, live hiding and the Consent prompt runner, each of its
    /// out-of-process frames and dedicated workers held by them, and then
    /// by `in_frames`, before it runs, followed on its owner's `tasks`, on
    /// which `starting`, the Run's identity its parts are given, starts
    /// theirs; `taken_in` then holds its side of
    /// the interception and its hiding, the documents' hiding sheets live
    /// hiding shares with the runner. Answers how many of its requests wait
    /// on a route handler now.
    fn source_persist_hook(
        &self,
        open: &Arc<Session>,
        operation: &'static str,
    ) -> Arc<
        dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync,
    > {
        let weak_open = Arc::downgrade(open);
        let recovery_ledger = self.recovery_ledger.clone();
        Arc::new(move || {
            let weak_open = std::sync::Weak::clone(&weak_open);
            let recovery_ledger = recovery_ledger.clone();
            Box::pin(async move {
                if let Some(open) = weak_open.upgrade() {
                    super::persist_recorded_source_background(&open, &recovery_ledger, operation)
                        .await;
                }
            })
        })
    }

    fn oopif_child_tracker(driver: &PageDriver) -> page_children::OnChild {
        let oopif_worlds = driver.worlds().clone();
        Arc::new(move |child| {
            if child.kind == page_children::ChildKind::Frame {
                oopif_worlds.register_oopif(
                    child.session.0.clone(),
                    child.parent.0.clone(),
                    child.target.clone(),
                );
            }
            Box::pin(async { true })
        })
    }

    fn page_hooks(
        &self,
        taken_in: &TakenIn,
        session: &SessionId,
        starting: &RunIdentity,
        (driver, open): (&PageDriver, &Arc<Session>),
        refusals: Refusals,
    ) -> PageHooks {
        let run = &open.run;
        // A page a program opened reads robots.txt for each document its
        // main frame receives, beside its navigation, never before it (ADR
        // 0086).
        let on_document = robots_txt::Reader::of(
            Arc::downgrade(open),
            taken_in.served.subscribe(),
            session,
            &driver.value(),
            (run, starting),
        )
        .map(|reader| Arc::new(reader) as Arc<dyn OnDocument>);
        // A page with a document reader verifies chunked or coded documents on
        // the charset path with a single second GET (ADR 0118, D13, #1783).
        let charset_refetch = driver.reader().is_some().then(|| {
            Arc::new(charset_refetch::Refetcher::of(
                Arc::downgrade(open),
                taken_in.served.subscribe(),
                session,
                driver,
                run,
            )) as Arc<dyn CharsetRefetch>
        });
        let bodies = taken_in
            .events
            .as_ref()
            .map(PageEvents::bodies)
            .unwrap_or_default();
        PageHooks {
            refusals,
            bodies,
            on_document,
            charset_refetch,
            on_source_changed: Some(
                self.source_persist_hook(open, goodfetch_protocol::settings::SESSION_SOURCE.name),
            ),
        }
    }

    async fn hold(
        &self,
        page_ctx: HoldPage<'_>,
        parts: HoldParts,
    ) -> Result<(watch::Receiver<usize>, Option<String>), CallError> {
        let HoldPage {
            taken_in,
            session,
            tasks,
            starting,
            driver,
            open,
        } = page_ctx;
        let HoldParts {
            refusals,
            in_frames,
            pointer,
        } = parts;
        let (run, settings) = (&open.run, &open.settings);
        let fingerprint_script =
            apply_opening_scripts(driver, open, session, &taken_in.page).await?;
        let hooks = self.page_hooks(taken_in, session, starting, (driver, open), refusals);
        let held = self
            .interception
            .start(
                &taken_in.served.subscribe(),
                &open.interception,
                driver,
                PageRun {
                    run: &interception_run(run),
                    page_tasks: starting,
                },
                settings,
                hooks,
            )
            .await?;
        let interception_for_consent = held.page.clone();
        taken_in.interception = Some(held.page);
        // Live hiding and the Consent prompt runner share each document's
        // one hiding sheet.
        let sheets = Arc::new(Sheets::new(driver, starting));
        let live = PageHiding::start(StartHiding {
            page_id: taken_in.served.subscribe(),
            session_id: session,
            driver,
            identity: starting,
            trace: &run.trace,
            clean_up: &held.clean_up,
            sheets: &sheets,
            session: &open.hiding,
        })
        .await?;
        taken_in.hiding = Some(Hiding::new(live, Arc::clone(&sheets)));
        let consent = self
            .consent
            .start(
                taken_in.served.subscribe(),
                (driver, pointer),
                consent::RunPowers {
                    identity: starting.clone(),
                    trace: run.trace.clone(),
                    run_index: open.run_index.clone(),
                    audit: run.engine.audit().clone(),
                    session_id: session.clone(),
                    accepted_consent: Arc::clone(&open.accepted_consent),
                    on_source_changed: Some(self.source_persist_hook(
                        open,
                        goodfetch_protocol::settings::CONSENT_DOMAINS.name,
                    )),
                    navigation_provenance: run.navigation_provenance.clone(),
                    run_walls: run.walls.clone(),
                    on_wall_cache_tag: Some(Arc::new(move |domain: &str| {
                        interception_for_consent.tag_pending_cache_wall(domain);
                    })),
                },
                &sheets,
                &taken_in.walls,
            )
            .await?;
        // When the Consent prompt runner is off it did not register the
        // combined guard-world script, so install the guard marker alone
        // (#4054).
        if ConsentHandling::of(starting) == ConsentHandling::Off {
            CdpPage::of(driver)
                .add_world_script_opening(GUARD_MARKER.to_owned(), GUARD_WORLD)
                .await?;
        }
        // Each out-of-process frame and dedicated worker waits until the
        // interception holds it, it shows the page's identity, the runner
        // prepared it and the page's other parts took it in. Its identity
        // comes after the interception, which must hold its first request.
        let identity =
            fingerprint_method::children(open.fingerprint.as_ref(), &CdpPage::of(driver));
        let mut handlers = vec![
            held.children,
            identity,
            consent,
            Self::oopif_child_tracker(driver),
        ];
        handlers.extend(in_frames);
        page_children::follow(&CdpPage::of(driver), (tasks, run.identity.span()), handlers).await?;
        Ok((held.routed, fingerprint_script))
    }

    /// Takes in `attached`, a popup (or library-created tab on a Lent page when
    /// `announce_popup` is false) which the page whose target is `opener`
    /// opened in the Session `session`, as a page of the Session, and
    /// announces it on its opener when `announce_popup` is true: whether it
    /// did. A popup of a page the engine no longer holds, or of a Session
    /// gone, is not taken in.
    pub(super) async fn popup(
        &self,
        session: &SessionId,
        attached: crate::cdp::driver::AttachedTarget,
        opener: &TargetId,
        announce_popup: bool,
    ) -> bool {
        let Some(open) = self.index.session(session) else {
            return false;
        };
        let Some((opener_id, opener)) = open.pages.find(|page| page.driver.target() == *opener)
        else {
            return false;
        };
        let driver = opener.driver.attach_popup(attached);
        let Ok(opener_events) = self.page_events(&opener_id) else {
            return false;
        };
        let discovery = self
            .page_owner(&opener_id)
            .and_then(|owner| owner.interception().discovery());
        let run = Arc::clone(&open.run);
        // The popup target is already open in the browser; record it without
        // blocking so adopting it cannot self-deadlock when pressure clamps
        // `BrowserPage` to `floor = 1` while the opener holds permit #1. Over
        // the share, the Run's oldest Spare page gives its place, as for a
        // page a Session waits for (ADR 0143).
        let admission = self.admit_open_page(&run, &open.evicting_spares);
        let popup_of = Some(opener.track_popup());
        let in_browser = open.seat.popup_in(opener.in_browser.browser(), &driver);
        let driver = driver
            .with_egress(SessionEgress {
                proxy: open.proxy.clone(),
                relay: open.relay.clone(),
                http_credentials: open.http_credentials.clone(),
            })
            .with_value(
                PageValue::clone(&opener.driver.value()),
                run.identity.clock(),
            )
            .with_progress(run.progress.clone(), run.identity.clock())
            .with_reader(opener.driver.reader().as_ref().map(Reader::for_page));
        let adopted = self
            .adopt(Adopting {
                open,
                page: Unadopted::new(driver, in_browser, run),
                admission,
                events: opener_events.stream().clone(),
                observer: None,
                settings: Values::default(),
                popup_of,
            })
            .await;
        match adopted {
            Ok(popup) => {
                if let Some(discovery) = discovery {
                    discovery.popup_opened(popup.clone());
                    if let Some(popup_owner) = self.page_owner(&popup) {
                        popup_owner.interception().set_popup_discovery(discovery);
                        if let Err(error) = popup_owner.interception().ensure_fetch().await {
                            tracing::warn!(%error, "popup discovery could not enable Fetch; closing popup");
                            let _ = self.close_page(&popup, false).await;
                            return false;
                        }
                    }
                    return true;
                }
                if announce_popup {
                    opener_events.publish(PageEventName::Popup, &PAGE_POPUP, || PagePopup {
                        page_id: opener_id,
                        popup: PageOpened {
                            page_id: popup,
                            session_id: session.clone(),
                        },
                    });
                }
                true
            }
            Err(error) => {
                tracing::warn!(%error, "a popup was not taken in");
                false
            }
        }
    }

    /// The open pages of the Session `session`, in the order they opened;
    /// `closed` when it is closed.
    pub(crate) async fn pages(
        &self,
        session: &SessionId,
        context: &CallContext,
    ) -> Result<SessionPages, CallError> {
        // A crashed Session raises `page_crashed` again, and a closing one
        // `closed` (S21, R). Wait for any in-flight lend restoration first.
        let open = self.session(session, context).await?;
        open.lend_teardown.wait().await;
        open.life.call().await?;
        let mut pages = open.pages.ids();
        pages.sort_by_key(opening_number);
        Ok(SessionPages { pages })
    }

    /// Counts a listener of the Session `session`'s `page` event from now,
    /// when its call arrives, until the answer drops, if the Session is
    /// open now; else [`Self::listen_to_pages`] counts it once it finds the
    /// Session.
    pub(crate) fn listen_for_pages(&self, session: &SessionId) -> Listening {
        self.index
            .session(session)
            .map_or(Listening(None), |open| open.page_listeners.listen())
    }

    /// Listens to the Session `session`'s `page` event, as `listening`
    /// counts, until it closes or its Run ends; `closed` when it is closed.
    pub(crate) async fn listen_to_pages(
        &self,
        session: &SessionId,
        mut listening: Listening,
        context: &CallContext,
    ) -> Result<SessionOnEnded, CallError> {
        let open = self.session(session, context).await?;
        if listening.0.is_none() {
            listening = open.page_listeners.listen();
        }
        tokio::select! {
            () = open.life.ended() => {}
            () = open.run.identity.owner().cancelled() => {}
        }
        drop(listening);
        Ok(SessionOnEnded {})
    }

    /// Closes the page `page_id`, a popup as any other: its calls in flight
    /// end, it emits `close` and leaves; one closed already stays as it is.
    /// With `run_before_unload`, the page is asked to close as a person
    /// closing its window does, its `beforeunload` handlers running first, and
    /// it leaves once its target is destroyed.
    pub(crate) async fn close_page(
        &self,
        page_id: &PageId,
        run_before_unload: bool,
    ) -> Result<(), CallError> {
        let page = match self.page_for_close(page_id).await {
            Ok(page) => page,
            Err(error) => {
                return if self.opened(page_id).await {
                    Ok(())
                } else {
                    Err(error)
                };
            }
        };
        if run_before_unload {
            // Its target's end is then the program's close (P8, P29).
            page.life.ask_to_close();
            return page
                .driver
                .close_running_before_unload(PAGE_CLOSE.name)
                .await;
        }
        match page.life.end(&Ending::Closed(ClosedValue::Page))? {
            PageEffect::Close => {
                page.owner.events().flush_observer().await;
                page.driver.close().await;
                // The close the engine sent is confirmed (P29).
                let effect = page.life.end(&Ending::Destroyed)?;
                self.page_ended(&page.run, &page.life, effect).await;
            }
            effect => self.page_ended(&page.run, &page.life, effect).await,
        }
        Ok(())
    }

    /// Closes the page `page_id` off the caller's path, on a task of its
    /// Session's owner (ADR 0143, ADR 0146; #2181). Calls in flight end and
    /// later calls raise `closed` before this returns, while `Target.closeTarget`
    /// and the unified teardown finish on the Session's owner, which the
    /// Session's retirement and its Run's end wait for.
    pub(crate) fn close_page_detached(&self, page_id: &PageId) {
        self.close_page_detached_inner(page_id, None);
    }

    /// Canonical detached-close implementation shared by [`Self::close_page_detached`]
    /// and Spare-eviction release paths that hold an [`EvictingGuard`](super::EvictingGuard)
    /// until the page's governor permit drops.
    pub(super) fn close_page_detached_inner(
        &self,
        page_id: &PageId,
        evicting: Option<super::EvictingGuard>,
    ) {
        let Some(page) = self.index.page(page_id) else {
            drop(evicting);
            return;
        };
        let Some(open) = self.index.session(&page.session) else {
            drop(evicting);
            return;
        };
        let effect = match page.life.end(&Ending::Closed(ClosedValue::Page)) {
            Ok(effect) => effect,
            Err(error) => {
                tracing::debug!(
                    %error,
                    page_id = %page_id.0,
                    "a handler's browser page was closed already"
                );
                drop(evicting);
                return;
            }
        };
        // Evict `page_id` from both open-page tables synchronously before
        // returning so `page.on`, `page.route`, `page.on_dialog`, and every
        // other page call immediately raise `closed` while `Target.closeTarget`
        // runs in the background.
        if effect != PageEffect::Quit
            && let Some(owner) = self.page_owner(page_id)
        {
            owner.events().publish_end(
                PageEventName::Close,
                &goodfetch_protocol::page::events::PAGE_CLOSE,
            );
        }
        let _ = self.index.remove_page(page_id);
        self.close_page_owners(std::slice::from_ref(page_id));
        let pruned = page.run.navigation_provenance.drain_and_prune_page(page_id);
        let sessions = self.clone();
        let span = page.run.identity.span().clone();
        let page_id_owned = page_id.clone();
        open.owner.spawn(
            async move {
                if !pruned.is_empty() {
                    crate::recovery::emit_pruned_page_provenance(&page.run, pruned).await;
                }
                match effect {
                    PageEffect::Close => {
                        page.driver.close().await;
                        match page.life.end(&Ending::Destroyed) {
                            Ok(destroyed) => {
                                sessions.page_ended(&page.run, &page.life, destroyed).await;
                            }
                            Err(error) => {
                                tracing::debug!(
                                    %error,
                                    page_id = %page_id_owned.0,
                                    "detached page close confirmation skipped"
                                );
                            }
                        }
                    }
                    other => sessions.page_ended(&page.run, &page.life, other).await,
                }
                // Drop `page` (releasing its governor `Permit` and `InBrowser`)
                // BEFORE `evicting` so the governor observes the returned
                // permit before `evicting_spares` decrements.
                drop(page);
                drop(evicting);
            }
            .instrument(span),
        );
    }

    /// Marks a borrowed page closed without sending `Target.closeTarget`,
    /// after its CDP session detached or its `run.borrow()` relay ended
    /// (ADRs 0056 and 0089).
    pub(crate) async fn mark_borrowed_page_closed(&self, page_id: &PageId) {
        let Ok(page) = self.page_for_close(page_id).await else {
            return;
        };
        if let Ok(effect) = page.life.end(&Ending::Closed(ClosedValue::Page)) {
            if let Ok(destroyed) = page.life.end(&Ending::Destroyed) {
                self.page_ended(&page.run, &page.life, destroyed).await;
            } else {
                self.page_ended(&page.run, &page.life, effect).await;
            }
        }
    }

    /// Marks a Lent page closed immediately after the lent library closed its
    /// target via `Target.closeTarget`, without waiting for `ending::QUIT_WINDOW`
    /// so subsequent calls raise `closed` promptly (ADR 0089, spec #594 P9).
    pub(crate) async fn mark_lent_page_closed(&self, page_id: &PageId) {
        let Ok(page) = self.page_for_close(page_id).await else {
            return;
        };
        if let Ok(effect) = page.life.destroyed() {
            self.page_ended(&page.run, &page.life, effect).await;
        }
    }

    /// Replaces the request part of the open page `page_id` (ADR 0146's "A
    /// released Page"): the page serves its next request under a Page ID
    /// of its own, which this answers, and under `value`, that request's
    /// gate, lease check and Page check, and a call on `page_id` raises
    /// `closed` from then on. It sends the browser only the removal of the
    /// earlier request's init scripts. `closed` when the page is not
    /// `Open`: gone, ending, navigating or paused.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "#2182's release replaces a Page's request part with it"
        )
    )]
    pub(crate) async fn replace_request(
        &self,
        page_id: &PageId,
        value: PageValue,
    ) -> Result<PageId, CallError> {
        // Under the table's lock, under which a page's end reads its ID, so
        // that end finds the page by one ID or the other, never by neither.
        let mut state = self.state.lock().await;
        let Some(page) = self.index.page(page_id).filter(|page| page.life.open()) else {
            return Err(page_closed(page_id));
        };
        let Some(session) = self.index.session(&page.session) else {
            return Err(page_closed(page_id));
        };
        let page_check = session.checking(value.page_check())?;
        let next = next_page_id(&mut state);
        let owner = page.owner.for_request(&next);
        let renamed = page.for_next_request(owner.clone(), page_check);
        if !self.index.renamed(page_id, next.clone(), renamed) {
            return Err(page_closed(page_id));
        }
        self.rename_page_owner(page_id, next.clone(), owner);
        page.life.renamed(next.clone(), value.lease().cloned());
        // Every clone of the page's driver, its frames' and workers'
        // included, serves the next request under its value.
        session.interception.replace_worker_value(value.clone());
        page.driver.replace_value(value);
        drop(state);
        crate::recovery::flush_and_prune_page_provenance(&page.run, page_id).await;
        Ok(next)
    }

    /// Whether `page_id` is a Page ID this engine gave, to a page it opened
    /// or to a request one of its pages serves next.
    async fn opened(&self, page_id: &PageId) -> bool {
        let given = self.state.lock().await.page_ids_given;
        opening_number(page_id).is_some_and(|number| (1..=given).contains(&number))
    }
}

/// The next Page ID `state` gives, a page's the engine opens or a request's
/// a page serves next, in one order.
pub(super) fn next_page_id(state: &mut State) -> PageId {
    state.page_ids_given += 1;
    PageId(format!("page-{}", state.page_ids_given))
}

/// Page identity and run context passed to [`Sessions::taking_in`].
#[derive(Clone, Copy)]
struct TakingInPage<'a> {
    page: &'a PageId,
    driver: &'a PageDriver,
    run: &'a Arc<BrowserRun>,
    tasks: &'a RunIdentity,
}

/// Event stream and optional observer passed to [`Sessions::taking_in`].
struct TakingInEvents<'a> {
    stream: &'a Events,
    observer: Option<Observer>,
    trace_capture: Option<crate::cdp::TraceCaptureStage>,
}

/// Page adoption context passed to [`Sessions::hold`].
struct HoldPage<'a> {
    taken_in: &'a mut TakenIn,
    session: &'a SessionId,
    tasks: &'a TaskStarter,
    starting: &'a RunIdentity,
    driver: &'a PageDriver,
    open: &'a Arc<Session>,
}

/// Owned adoption parts passed to [`Sessions::hold`].
struct HoldParts {
    refusals: Refusals,
    in_frames: Vec<OnChild>,
    pointer: PointerAsks,
}

/// The number a Page ID gives it in the order Page IDs are given.
fn opening_number(page: &PageId) -> Option<u64> {
    page.0.strip_prefix("page-")?.parse().ok()
}

/// Applies the `stealth` Session's Fingerprint method mask (counted on
/// `C7.stealth_setup_commands` apart from `C7.opening_commands`) and any
/// replaying Run's time-and-randomness init script before document scripts run.
async fn apply_opening_scripts(
    driver: &PageDriver,
    open: &Session,
    session: &SessionId,
    page: &PageId,
) -> Result<Option<String>, CallError> {
    // A `stealth` Session's page shows its Fingerprint method's values
    // before anything else reaches it (ADR 0035), counted on
    // `C7.stealth_setup_commands` apart from `C7.opening_commands` (#4621).
    let fingerprint_script = if let Some(fingerprint) = &open.fingerprint {
        counted_as_stealth_setup(fingerprint.mask(
            &CdpPage::of(driver),
            (&open.run, session, page),
            &open.injections,
        ))
        .await?
    } else {
        None
    };
    // A replaying Run's page gets its time-and-randomness init script
    // once, before any document script runs (ADRs 0105 and 0140, issue 801).
    if let Some(script) = open.interception.replay_script() {
        CdpPage::of(driver)
            .add_init_script_opening(script.to_owned())
            .await?;
    }
    Ok(fingerprint_script)
}

/// Whether `open` runs a headful browser window visible to a person (or a
/// Borrowed browser) where they can interact with the page directly (#1067).
/// On Linux without a display (`!host_has_display`), a `Headful` browser
/// runs inside an invisible virtual Xvfb display and is not a human channel.
fn session_is_headful(open: &Session, run: &BrowserRun) -> bool {
    is_visible_headful(
        open.borrowed_source.is_some(),
        open.window,
        cfg!(target_os = "linux"),
        run.engine.host_has_display(),
    )
}

/// Pure helper for [`session_is_headful`]: a Borrowed browser is always
/// visible, while a `Window::Headful` browser is visible on non-Linux hosts
/// and on Linux only when a real display is present (not an invisible Xvfb).
pub(crate) const fn is_visible_headful(
    borrowed: bool,
    window: crate::cdp::launch::Window,
    is_linux: bool,
    host_has_display: bool,
) -> bool {
    borrowed
        || (matches!(window, crate::cdp::launch::Window::Headful)
            && (!is_linux || host_has_display))
}

impl Session {
    /// How its pages are judged: by `page_check`, the one a page's value
    /// carries from its crawl request's Label, when given (ADR 0093), else
    /// by the Session's own Page check compiled once when the Session opened
    /// (ADR 0140's C4); and its shared login state for ADR 0006's built-in
    /// detector (ticket #2447), marked held on a Borrowed browser and
    /// otherwise promoted once a filled password field reaches a document
    /// outside a login path.
    pub(super) fn checking(
        &self,
        page_check: Option<&PageCheck>,
    ) -> Result<Arc<Checking>, CallError> {
        let login = self.pages.login_for_page(self.held_frames.is_some());
        let declared = match page_check {
            Some(check) => Some(Arc::new(Declared::label(check)?)),
            None => self.page_check.clone(),
        };
        Ok(Arc::new(Checking { declared, login }))
    }
}
