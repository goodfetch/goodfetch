//! Live hiding (ADR 0047; spec #577): the elements the cosmetic rules of a
//! Session's Filter lists match are hidden on its live pages, on Chromium
//! through the page's hiding sheets ([`Sheets`]), one per document, into
//! which the Consent prompt runner writes its own rules too.
//! Each frame of a page gets its rules in every new document: when the
//! frame commits a document its sheet is reset and held until the Consent
//! prompt runner settles, and at `DOMContentLoaded` and `load` the guard's
//! isolated world reads the document's URL and the classes and IDs its
//! elements hold and writes the sheet with the rules they key
//! (`goodfetch_clean_up_rules::hiding`), skipping the rewrite when `load`
//! sees the same URL, classes, IDs and lifted set. When the guard
//! finds an action's target not visible because a rule hid it, that rule
//! is lifted for the whole Session, its pages' sheets are written again
//! without it, and Provenance records it; this is never Drift (ADR 0009).
//! In each new document the rules wait until the Consent prompt runner's
//! first detection pass and wall test there ended, so no cosmetic rule
//! hides a consent wall before it is judged (ADR 0048), or at most
//! [`RUNNER_WAIT`] for a document the runner never settles in.
//!
//! Each page's owner holds the page's hiding ([`Hiding`]), and each
//! Session the rules lifted for it and its pages under live hiding
//! ([`SessionHiding`]), so no table keyed by a Page's ID holds either (ADR
//! 0146).
//!
//! `live_view.hiding` chooses: `auto`, the default, and `always` hide (on
//! Firefox and `WebKit`, where any hiding is visible, `auto` will hide only
//! on demand, A05-45); `off` enables neither the `DOM` nor the `CSS`
//! domain, so their cost goes too. Provenance records the choice for each
//! page.

mod documents;
mod sheets;

use std::collections::{BTreeMap, BTreeSet};
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Weak};

use crate::sync::{AtomicU64, Ordering};

use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;

use crate::sync::AsyncMutex as Mutex;
use goodfetch_clean_up_rules::cosmetic::{CssRule, PageRules};
use goodfetch_clean_up_rules::hiding;
use goodfetch_engine::CallError;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_trace::RunTrace;
use goodfetch_protocol::connection::Form;
use goodfetch_protocol::page::{LocatorStep, PageId, SessionId};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::watch;

use crate::cdp::driver::PageDriver;
use crate::cdp::{CdpPage, HidingEvent, HidingEvents, NotTaken};
use crate::errors::Unanswered;
use crate::interception::{Cosmetic, PageCleanUp};
use crate::locator::{self, LocatorRef};
use crate::page_reads::{Reads, Turn};
use crate::trace::provenance;

use self::documents::FrameId;
pub(crate) use self::documents::Part;
pub(crate) use self::sheets::{ConsentSheetOutcome, Sheets};

/// The read of a frame's URL, classes and IDs.
const COLLECT: &str = include_str!("hiding/collect.js");

/// The read of which rules hide a target, with the canonical locator resolver bound.
static HIDDEN_BY_SCRIPT: LazyLock<String> =
    LazyLock::new(|| locator::wrap_call_function(include_str!("hiding/hidden_by.js")));

/// The longest live hiding waits in a new document for the Consent prompt
/// runner's first pass to end: past autoconsent's own 3 s fallback to the
/// heuristics and their wall test.
const RUNNER_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// What `live_view.hiding` chooses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Auto,
    Off,
    Always,
}

impl Mode {
    /// The mode `name` names; `auto` for any other, as the setting's
    /// validation lets no other through.
    fn of(name: &str) -> Self {
        match name {
            "off" => Self::Off,
            "always" => Self::Always,
            _ => Self::Auto,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Off => "off",
            Self::Always => "always",
        }
    }
}

/// One Session's side of live hiding: the rules the guard lifted for it,
/// and its pages under live hiding. Its Session holds it, so it goes with
/// the Session.
#[derive(Default)]
pub(crate) struct SessionHiding {
    /// `(version, lifted_selectors)`: bumped on every new lift and shared via
    /// `Arc` so reads never deep-copy the lifted set (C2-2).
    lifted: crate::sync::Mutex<(u64, Arc<BTreeSet<String>>)>,
    /// Its pages under live hiding; a page that went is dropped from it
    /// when the next one comes.
    pages: Mutex<Vec<Weak<PageHiding>>>,
}

impl SessionHiding {
    fn lifted_version(&self) -> u64 {
        self.lifted.lock().0
    }

    fn lifted_snapshot(&self) -> (u64, Arc<BTreeSet<String>>) {
        let guard = self.lifted.lock();
        (guard.0, Arc::clone(&guard.1))
    }

    fn extend_lifted(&self, selectors: &[String]) {
        let mut guard = self.lifted.lock();
        if selectors.iter().all(|selector| guard.1.contains(selector)) {
            return;
        }
        let set = Arc::make_mut(&mut guard.1);
        set.extend(selectors.iter().cloned());
        guard.0 = guard.0.wrapping_add(1);
    }
}

/// Cached unlifted rules and selectors for a page's main frame at a specific
/// `SessionHiding` lifted version, reused across reads with zero clones
/// until the main frame's sheet changes or a rule is lifted (C2-2).
struct AppliedSnapshot {
    lifted_version: u64,
    rules: Arc<[CssRule]>,
    selectors: Arc<[String]>,
}

impl AppliedSnapshot {
    fn empty(lifted_version: u64) -> Self {
        Self {
            lifted_version,
            rules: Arc::from([]),
            selectors: Arc::from([]),
        }
    }

    fn build(lifted_version: u64, rules: &[CssRule], lifted: &BTreeSet<String>) -> Self {
        let kept: Vec<CssRule> = rules
            .iter()
            .filter(|rule| !lifted.contains(&rule.selector))
            .cloned()
            .collect();
        let selectors: Vec<String> = kept.iter().map(|rule| rule.selector.clone()).collect();
        Self {
            lifted_version,
            rules: Arc::from(kept),
            selectors: Arc::from(selectors),
        }
    }
}

/// Snapshot of the document URL, classes, and IDs collected during a frame's
/// last live-hiding refresh, used to skip redundant `PageRules::of` lookups
/// and stylesheet rewrites when `load` sees an unchanged DOM (C4-4).
#[derive(Clone, Debug, PartialEq, Eq)]
struct CollectedKey {
    url: String,
    classes: Vec<String>,
    ids: Vec<String>,
}

/// Cached per-frame cosmetic rules and the refresh snapshot that produced them.
struct FrameRules {
    order: u64,
    collected: CollectedKey,
    lifted_version: u64,
    rules: Vec<CssRule>,
}

/// What [`PageHiding::write`] produced for one refresh.
enum WriteResult {
    /// Document's URL, classes, IDs, and Session lifted version matched the
    /// last refresh: no rule lookup and no sheet write were needed.
    Unchanged,
    /// A newer `FrameNavigated` superseded this refresh before its sheet was
    /// written: discard its result without touching per-frame state.
    Stale,
    /// No cosmetic rules apply to this document (e.g. non-HTTP(S) URL).
    Cleared,
    /// Sheet written with `rules` for `collected`.
    Written {
        collected: CollectedKey,
        rules: Vec<CssRule>,
    },
}

/// The per-frame cosmetic rules and cached main-frame applied snapshot.
#[derive(Default)]
struct FramesState {
    by_frame: BTreeMap<FrameId, FrameRules>,
    /// Order number of the latest `FrameNavigated` per frame; refreshes begun
    /// before that navigation (`order < floor`) belong to the prior document
    /// and must neither write into the new document's sheet nor populate
    /// `by_frame`.
    navigated_order: BTreeMap<FrameId, u64>,
    main_applied: Option<AppliedSnapshot>,
}

/// One page's hiding, which its owner holds: its live hiding, when it
/// hides anything, and its documents' sheets, which the Consent prompt
/// runner writes into too. Clones share them.
#[derive(Clone)]
pub(crate) struct Hiding {
    live: Option<Arc<PageHiding>>,
    sheets: Arc<Sheets>,
}

/// One page under live hiding.
pub(crate) struct PageHiding {
    /// The Page ID of the request the page serves now (ADR 0146; #2182): read
    /// from the request part's one watch cell so Provenance rows after reuse
    /// name the current request's Page ID.
    page_id: watch::Receiver<PageId>,
    session_id: SessionId,
    driver: PageDriver,
    identity: RunIdentity,
    trace: RunTrace,
    cosmetic: Cosmetic,
    sheets: Arc<Sheets>,
    session: Arc<SessionHiding>,
    /// The rules each frame's sheet holds now, with the order of the
    /// refresh that wrote them, plus the cached main-frame applied snapshot.
    frames: Mutex<FramesState>,
    /// The order of the next refresh of a frame's sheet.
    refreshes: AtomicU64,
}

/// What [`COLLECT`] answers.
#[derive(Deserialize)]
struct Collected {
    url: String,
    classes: Vec<String>,
    ids: Vec<String>,
}

impl Hiding {
    /// The hiding of a page: `live`, its live hiding when it hides
    /// anything, and `sheets`, its documents' sheets.
    pub(crate) fn new(live: Option<Arc<PageHiding>>, sheets: Arc<Sheets>) -> Self {
        Self { live, sheets }
    }

    /// The selectors of the cosmetic rules the sheet of the page's main
    /// frame applies now, but for those lifted for its Session; empty when
    /// live hiding hides nothing on it. Shared across reads via `Arc` with
    /// no per-read copy of the Session's lifted set or frame rules (C2-2).
    pub(crate) async fn applied(&self) -> Arc<[String]> {
        match &self.live {
            Some(live) => live.applied().await,
            None => Arc::from([]),
        }
    }

    /// The selectors of the rules the Consent prompt runner hides prompts
    /// with in the page's main document, which extraction removes too
    /// (ADR 0048).
    pub(crate) fn runner_hidden(&self) -> Vec<String> {
        self.sheets.runner_hidden()
    }

    /// Records a detected Consent prompt on `frame`'s document (without
    /// rewinding past a newer loader) so the 5 s cosmetic fallback keeps the
    /// prompt visible until its Wall test settles (ADR 0048, 2026-12-12;
    /// #4924).
    pub(crate) fn consent_detected(&self, frame: &FrameId, loader: Option<&str>) {
        self.sheets.consent_detected_in_page(frame, loader);
    }

    /// What hides elements on the page `page_id` of the Session
    /// `session_id`, whose lifts `trace`, its Run's, records.
    pub(crate) fn hidden<'a>(
        &'a self,
        trace: &'a RunTrace,
        (page_id, session_id): (&'a PageId, &'a SessionId),
    ) -> Hidden<'a> {
        Hidden {
            live: self.live.as_deref(),
            sheets: &self.sheets,
            trace,
            page_id,
            session_id,
        }
    }
}

/// Arguments to start live cosmetic hiding for a page via [`PageHiding::start`].
pub(crate) struct StartHiding<'a> {
    pub(crate) page_id: watch::Receiver<PageId>,
    pub(crate) session_id: &'a SessionId,
    pub(crate) driver: &'a PageDriver,
    pub(crate) identity: &'a RunIdentity,
    pub(crate) trace: &'a RunTrace,
    pub(crate) clean_up: &'a PageCleanUp,
    pub(crate) sheets: &'a Arc<Sheets>,
    pub(crate) session: &'a Arc<SessionHiding>,
}

impl PageHiding {
    /// Puts the page `args.page_id` of the Session `args.session_id`, which
    /// `args.driver` drives for the Run of `args.identity`, whose Run trace is
    /// `args.trace`, under live hiding as `args.clean_up` chose, writing into
    /// the page's `args.sheets`, listing it among `args.session`'s pages and
    /// recording the choice in Provenance; none under `off` or with no Filter
    /// list on.
    ///
    /// # Errors
    ///
    /// The code of opening a page when the browser refuses the `DOM` or
    /// the `CSS` domain.
    pub(crate) async fn start(args: StartHiding<'_>) -> Result<Option<Arc<Self>>, CallError> {
        let StartHiding {
            page_id,
            session_id,
            driver,
            identity,
            trace,
            clean_up,
            sheets,
            session,
        } = args;
        let mode = Mode::of(&clean_up.live_hiding);
        let cosmetic = clean_up.cosmetic.clone().filter(|_| mode != Mode::Off);
        let current_page_id = page_id.borrow().clone();
        provenance(
            trace,
            json!({
                "action": "live_hiding",
                "page_id": current_page_id,
                "session_id": session_id,
                "mode": mode.name(),
                "applied": cosmetic.is_some(),
            }),
        )
        .await;
        let Some(cosmetic) = cosmetic else {
            return Ok(None);
        };
        let page = Arc::new(Self {
            page_id,
            session_id: session_id.clone(),
            driver: driver.clone(),
            identity: identity.clone(),
            trace: trace.clone(),
            cosmetic,
            sheets: Arc::clone(sheets),
            session: Arc::clone(session),
            frames: Mutex::owned(FramesState::default(), identity.owner().state_owner()),
            refreshes: AtomicU64::new(0),
        });
        let mut pages = session.pages.lock().await;
        pages.retain(|page| page.strong_count() > 0);
        pages.push(Arc::downgrade(&page));
        drop(pages);
        let cdp = CdpPage::of(driver);
        let events = cdp.hiding_events();
        cdp.take_styles_opening().await?;
        sheets.styled_main();
        identity.spawn(follow(events, Arc::clone(&page)));
        Ok(Some(page))
    }
}

/// Reads the page's events until its target goes or the owner its tasks
/// start on, the page's, is cancelled (ADR 0146):
/// - `FrameNavigated` resets the frame's document sheet (held until Consent's
///   first pass settles) and schedules the `RUNNER_WAIT` release fallback
///   inside this task (zero spawned tasks, no premature `collect.js` read
///   before the DOM is parsed; C4-4).
/// - `DOMContentLoaded` and `load` refresh the frame's sheet inside this task
///   (zero per-event spawned tasks), coalescing back-to-back events per frame.
async fn follow(mut events: HidingEvents, page: Arc<PageHiding>) {
    let owner = page.identity.owner().clone();
    let mut in_flight: BTreeSet<FrameId> = BTreeSet::new();
    let mut pending: BTreeSet<FrameId> = BTreeSet::new();
    let mut refreshes: FuturesUnordered<Pin<Box<dyn Future<Output = FrameId> + Send>>> =
        FuturesUnordered::new();
    let mut timers: FuturesUnordered<Pin<Box<dyn Future<Output = ()> + Send>>> =
        FuturesUnordered::new();
    loop {
        tokio::select! {
            () = owner.cancelled() => return,
            event = events.next() => {
                let Some(event) = event else {
                    return;
                };
                match event {
                    HidingEvent::Navigated(navigated) => {
                        tokio::select! {
                            biased;
                            () = owner.cancelled() => return,
                            () = page.navigated(&navigated.frame, &navigated.loader) => {}
                        }
                        let waited = Arc::clone(&page);
                        let (frame, loader) = (navigated.frame, navigated.loader);
                        timers.push(Box::pin(async move {
                            waited.identity.clock().sleep(RUNNER_WAIT).await;
                            let released = waited
                                .sheets
                                .release_fallback_in_page(&frame, &loader)
                                .await;
                            if let Err(failure) = released {
                                tracing::debug!(%failure, "a document's live hiding did not start: its document went");
                            }
                        }));
                    }
                    HidingEvent::Lifecycle { frame, name }
                        if matches!(name.as_str(), "DOMContentLoaded" | "load") =>
                    {
                        if in_flight.insert(frame.clone()) {
                            let p = Arc::clone(&page);
                            refreshes.push(Box::pin(async move {
                                p.refresh(&frame).await;
                                frame
                            }));
                        } else {
                            pending.insert(frame);
                        }
                    }
                    HidingEvent::Lifecycle { .. } => {}
                }
            }
            Some(frame) = refreshes.next(), if !refreshes.is_empty() => {
                if pending.remove(&frame) {
                    let p = Arc::clone(&page);
                    refreshes.push(Box::pin(async move {
                        p.refresh(&frame).await;
                        frame
                    }));
                } else {
                    in_flight.remove(&frame);
                }
            }
            Some(()) = timers.next(), if !timers.is_empty() => {}
        }
    }
}

impl PageHiding {
    /// Resets per-document hiding state when `frame` commits a new document.
    async fn navigated(&self, frame: &FrameId, loader: &str) {
        self.sheets.navigated_in_page(frame, loader);
        let order = self.refreshes.fetch_add(1, Ordering::AcqRel);
        let mut frames = self.frames.lock().await;
        frames.navigated_order.insert(frame.clone(), order);
        frames.by_frame.remove(frame);
        if frame == self.driver.main_frame() {
            frames.main_applied = None;
        }
    }

    /// Writes the sheet of `frame`'s document as the document stands, but
    /// for the rules lifted for the Session. Refreshes of one frame may run
    /// at once: the sheets send the last one begun, and the frame keeps its
    /// rules, never an earlier one's.
    async fn refresh(&self, frame: &FrameId) {
        let order = self.refreshes.fetch_add(1, Ordering::AcqRel);
        let (lifted_version, lifted) = self.session.lifted_snapshot();
        let written = self.write(frame, &lifted, lifted_version, order).await;
        let mut frames = self.frames.lock().await;
        if frames
            .navigated_order
            .get(frame)
            .is_some_and(|&floor| order < floor)
            || frames
                .by_frame
                .get(frame)
                .is_some_and(|existing| existing.order > order)
        {
            return;
        }
        match written {
            Ok(WriteResult::Unchanged | WriteResult::Stale) => return,
            Ok(WriteResult::Written { collected, rules }) => {
                frames.by_frame.insert(
                    frame.clone(),
                    FrameRules {
                        order,
                        collected,
                        lifted_version,
                        rules,
                    },
                );
            }
            Ok(WriteResult::Cleared) => {
                frames.by_frame.remove(frame);
            }
            Err(failure) => {
                tracing::debug!(%failure, "a frame's live-hiding sheet was not written: its document went");
                frames.by_frame.remove(frame);
            }
        }
        if frame == self.driver.main_frame() {
            frames.main_applied = match frames.by_frame.get(frame) {
                Some(entry) if self.session.lifted_version() == lifted_version => Some(
                    AppliedSnapshot::build(lifted_version, &entry.rules, &lifted),
                ),
                Some(_) => None,
                None => Some(AppliedSnapshot::empty(self.session.lifted_version())),
            };
        }
    }

    /// Writes `frame`'s sheet as the refresh of `order` read it, and
    /// answers the rules it holds; skips `PageRules::of` and `sheets.set`
    /// when the document's URL, classes, IDs, and Session lifted version are
    /// unchanged from the previous refresh (C4-4).
    async fn write(
        &self,
        frame: &FrameId,
        lifted: &BTreeSet<String>,
        lifted_version: u64,
        order: u64,
    ) -> Result<WriteResult, NotTaken> {
        // Live hiding's own work: no call's read.
        let read = match Reads::of(CdpPage::of(&self.driver))
            .in_frame_typed::<_, Collected>(frame, COLLECT, ())
            .await
        {
            Ok(Some(read)) => read,
            Ok(None) => return Ok(WriteResult::Cleared),
            Err(not_taken) if not_taken.is_unreadable() => return Ok(WriteResult::Cleared),
            Err(not_taken) => return Err(not_taken),
        };
        if !(read.url.starts_with("http://") || read.url.starts_with("https://")) {
            return Ok(WriteResult::Cleared);
        }
        let collected = CollectedKey {
            url: read.url,
            classes: read.classes,
            ids: read.ids,
        };
        let cached_rules = {
            let frames = self.frames.lock().await;
            if frames
                .navigated_order
                .get(frame)
                .is_some_and(|&floor| order < floor)
            {
                return Ok(WriteResult::Stale);
            }
            match frames.by_frame.get(frame) {
                Some(existing) if existing.collected == collected => {
                    if existing.lifted_version == lifted_version {
                        return Ok(WriteResult::Unchanged);
                    }
                    Some(existing.rules.clone())
                }
                _ => None,
            }
        };
        let rules = if let Some(rules) = cached_rules {
            rules
        } else {
            let classes: Vec<&str> = collected.classes.iter().map(String::as_str).collect();
            let ids: Vec<&str> = collected.ids.iter().map(String::as_str).collect();
            PageRules::of(&self.cosmetic.lists, &self.cosmetic.choices, &collected.url)
                .css_rules(&classes, &ids)
        };
        self.sheets
            .set_in_page(
                frame,
                Part::Hiding,
                hiding::sheet(&rules, lifted),
                Some(order),
            )
            .await?;
        Ok(WriteResult::Written { collected, rules })
    }

    /// Returns the cached main-frame unlifted rules and selectors, rebuilding
    /// only if the Session's lifted set changed since the last main-frame
    /// refresh (C2-2).
    async fn applied_snapshot(&self) -> (Arc<[CssRule]>, Arc<[String]>) {
        let current_version = self.session.lifted_version();
        let mut frames = self.frames.lock().await;
        if let Some(snapshot) = &frames.main_applied
            && snapshot.lifted_version == current_version
        {
            return (Arc::clone(&snapshot.rules), Arc::clone(&snapshot.selectors));
        }
        let (version, lifted) = self.session.lifted_snapshot();
        let snapshot = match frames.by_frame.get(self.driver.main_frame()) {
            Some(entry) => AppliedSnapshot::build(version, &entry.rules, &lifted),
            None => AppliedSnapshot::empty(version),
        };
        let out = (Arc::clone(&snapshot.rules), Arc::clone(&snapshot.selectors));
        frames.main_applied = Some(snapshot);
        out
    }

    /// The cosmetic rules the sheet of the page's main frame applies now,
    /// but for those lifted for its Session.
    async fn applied_rules(&self) -> Arc<[CssRule]> {
        self.applied_snapshot().await.0
    }

    /// The selectors of the cosmetic rules the sheet of the page's main
    /// frame applies now, but for those lifted for its Session.
    async fn applied(&self) -> Arc<[String]> {
        self.applied_snapshot().await.1
    }

    /// Lifts the rules of `applied` whose selectors are in `hiding` for the
    /// page's Session, writes every sheet of the Session's pages again
    /// without them and records each in Provenance, for the action
    /// `operation` on the target `selector`.
    async fn lift_rules(
        &self,
        applied: &[CssRule],
        hiding: &[String],
        (selector, operation): (&str, &str),
    ) {
        self.session.extend_lifted(hiding);
        let pages: Vec<Arc<PageHiding>> = self
            .session
            .pages
            .lock()
            .await
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        for page in pages {
            let frames: Vec<FrameId> = page.frames.lock().await.by_frame.keys().cloned().collect();
            for frame in frames {
                page.refresh(&frame).await;
            }
        }
        let current_page_id = self.page_id.borrow().clone();
        for rule in applied
            .iter()
            .filter(|rule| hiding.contains(&rule.selector))
        {
            provenance(
                &self.trace,
                json!({
                    "action": "live_hiding_lifted",
                    "page_id": current_page_id,
                    "session_id": self.session_id,
                    "rule": rule.selector,
                    "list": rule.list.name(),
                    "operation": operation,
                    "target": selector,
                }),
            )
            .await;
        }
    }
}

/// What hides elements on one page, which the guard lifts from an action's
/// target (ADRs 0047 and 0048): its live hiding, when it hides anything,
/// and the Consent prompt runner's rules in its documents' sheets.
#[derive(Clone, Copy)]
pub(crate) struct Hidden<'a> {
    /// The page's live hiding, when it hides anything.
    live: Option<&'a PageHiding>,
    /// Its documents' sheets, which the runner writes into.
    sheets: &'a Sheets,
    /// Its Run's Run trace, whose Provenance records each lift.
    trace: &'a RunTrace,
    /// The page.
    page_id: &'a PageId,
    /// Its Session.
    session_id: &'a SessionId,
}

/// Streams both live-hiding and consent-runner selectors directly into CDP
/// JSON serialization with zero `Vec` or `String` clones (case C3-3).
struct RuleSelectors<'a> {
    live: &'a [CssRule],
    runner: &'a [String],
}

impl Serialize for RuleSelectors<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(
            self.live
                .iter()
                .map(|rule| rule.selector.as_str())
                .chain(self.runner.iter().map(String::as_str)),
        )
    }
}

#[derive(Serialize)]
struct HiddenByArg<'a> {
    selector: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    by: Option<&'a goodfetch_protocol::page::LocatorBy>,
    #[serde(skip_serializing_if = "<[LocatorStep]>::is_empty")]
    steps: &'a [LocatorStep],
    rules: RuleSelectors<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    test_id_attribute: Option<&'a str>,
}

impl Hidden<'_> {
    /// When a rule hid the target `selector` matches on the page's main
    /// frame, lifts it: a live-hiding rule for the page's Session, every
    /// sheet of the Session's pages written again without it, and a rule of
    /// the Consent prompt runner from the main document's sheet until its
    /// next load; Provenance records each, for the action `operation`.
    /// Answers whether it lifted any, so that the guard looks again at once.
    pub(crate) async fn lift(
        &self,
        turn: &mut Turn,
        locator: LocatorRef<'_>,
        test_id_attribute: &str,
        form: Form,
        operation: &str,
    ) -> Result<bool, Unanswered> {
        let live = match self.live {
            Some(page) => page.applied_rules().await,
            None => Arc::from([]),
        };
        let runner = self.sheets.runner_applied();
        if live.is_empty() && runner.is_empty() {
            return Ok(false);
        }
        // Only the frame's currently applied cosmetic/consent selectors are
        // tested (because inspector stylesheets created via
        // `CSS.createStyleSheet` are invisible to `document.styleSheets`), and
        // they are streamed directly from the cached `Arc` slices with zero
        // copies (case C3-3).
        let test_id_attribute = (test_id_attribute
            != goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE)
            .then_some(test_id_attribute);
        let arg = HiddenByArg {
            selector: locator.selector,
            by: locator.by,
            steps: locator.steps,
            rules: RuleSelectors {
                live: &live,
                runner: &runner,
            },
            test_id_attribute,
        };
        let hiding: Vec<String> = turn
            .call_if_readable(&HIDDEN_BY_SCRIPT, &arg)
            .await?
            .unwrap_or_default();
        if hiding.is_empty() {
            return Ok(false);
        }
        let target = if locator.by.is_none() && locator.steps.is_empty() {
            locator.selector.to_owned()
        } else {
            locator::render(form, locator, None)
        };
        if let Some(page) = self.live
            && live.iter().any(|rule| hiding.contains(&rule.selector))
        {
            page.lift_rules(&live, &hiding, (&target, operation)).await;
        }
        let runner: Vec<String> = runner
            .into_iter()
            .filter(|rule| hiding.contains(rule))
            .collect();
        if !runner.is_empty() {
            if let Err(failure) = self.sheets.lift_runner(runner.clone()).await {
                tracing::debug!(%failure, "the Consent prompt runner's lifted rules were not written: its document went");
            }
            for rule in &runner {
                provenance(
                    self.trace,
                    json!({
                        "action": "live_hiding_lifted",
                        "page_id": self.page_id,
                        "session_id": self.session_id,
                        "rule": rule,
                        // A prompt the Consent prompt runner hid names no list.
                        "list": "consent",
                        "operation": operation,
                        "target": target,
                    }),
                )
                .await;
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::sync::Arc;

    use goodfetch_clean_up_rules::matching::Choices;
    use goodfetch_clean_up_rules::removal::HostCache;
    use goodfetch_clean_up_rules::rules::{FilterLists, ListTexts};
    use goodfetch_protocol::connection::Form;
    use goodfetch_protocol::page::{PageId, SessionId};
    use goodfetch_test_support::{TestEnv, runtime};
    use serde_json::{Value, json};
    use tokio::sync::oneshot;

    use crate::cdp::CdpPage;
    use crate::cdp::driver::replay::{self, Played};
    use crate::gesture_order::{GestureOrder, TurnPriority};
    use crate::interception::{Cosmetic, PageCleanUp};
    use crate::live_run::{LiveRun, played_page};
    use crate::locator::LocatorRef;
    use crate::page_reads::Turn;

    use super::{Hiding, PageHiding, SessionHiding, Sheets, StartHiding};

    fn answer_cdp(command: &Value, sheet_writes: &mut usize) -> Value {
        match command["method"].as_str().unwrap_or_default() {
            "Page.createIsolatedWorld" => {
                replay::answer(command, json!({ "executionContextId": 1 }))
            }
            "CSS.createStyleSheet" => replay::answer(command, json!({ "styleSheetId": "sheet-1" })),
            "CSS.setStyleSheetText" => {
                *sheet_writes += 1;
                replay::answer(command, json!({}))
            }
            "Runtime.callFunctionOn" => {
                let is_collect = command["params"]["arguments"][0]["value"].is_null();
                if is_collect {
                    replay::answer(
                        command,
                        json!({
                            "result": {
                                "type": "object",
                                "value": {
                                    "url": "https://example.test/page",
                                    "classes": ["ad", "banner"],
                                    "ids": []
                                }
                            }
                        }),
                    )
                } else {
                    replay::answer(
                        command,
                        json!({
                            "result": {
                                "type": "object",
                                "value": [".ad"]
                            }
                        }),
                    )
                }
            }
            _ => replay::answer(command, json!({})),
        }
    }

    async fn drive<T>(
        played: &mut Played,
        sheet_writes: &mut usize,
        work: impl Future<Output = T>,
    ) -> T {
        tokio::pin!(work);
        loop {
            tokio::select! {
                biased;
                outcome = &mut work => return outcome,
                command = played.command() => {
                    let reply = answer_cdp(&command, sheet_writes);
                    played.send(&[reply]).await;
                }
            }
        }
    }

    async fn start_hiding_fixture(
        live: &LiveRun,
        driver: &crate::cdp::driver::PageDriver,
        played: &mut Played,
        sheet_writes: &mut usize,
    ) -> (Hiding, Arc<Sheets>, PageId, SessionId) {
        let lists = Arc::new(FilterLists::compile(&ListTexts {
            ads: "example.test##.ad\nexample.test##.banner\nother.test##.banner\n",
            trackers: "",
            annoyances: "",
            unbreak: "",
        }));
        let clean_up = PageCleanUp {
            cosmetic: Some(Cosmetic {
                lists,
                version: "test".to_owned(),
                choices: Choices {
                    ads: true,
                    ..Choices::default()
                },
                hosts: Arc::new(HostCache::new(16)),
            }),
            live_hiding: "always".to_owned(),
        };
        let sheets = Arc::new(Sheets::new(driver, &live.run.identity));
        let session = Arc::new(SessionHiding::default());
        let page_id = PageId("page-1".to_owned());
        let page_id_rx = tokio::sync::watch::Sender::new(page_id.clone()).subscribe();
        let session_id = SessionId("session-1".to_owned());
        let live_hiding = drive(
            played,
            sheet_writes,
            PageHiding::start(StartHiding {
                page_id: page_id_rx,
                session_id: &session_id,
                driver,
                identity: &live.run.identity,
                trace: &live.run.trace,
                clean_up: &clean_up,
                sheets: &sheets,
                session: &session,
            }),
        )
        .await
        .expect("PageHiding::start succeeds");
        assert!(live_hiding.is_some());
        let hiding = Hiding::new(live_hiding, Arc::clone(&sheets));
        (hiding, sheets, page_id, session_id)
    }

    /// `Hiding::applied` reuses the same `Arc<[String]>` across reads while
    /// the main frame's applied cosmetic rules are unchanged, and returns a
    /// new `Arc` excluding a lifted rule after `Hidden::lift` lifts it.
    #[test]
    fn applied_shares_arc_across_reads_until_rule_is_lifted() {
        let env = TestEnv::new();
        runtime().block_on(async {
            let (live, run_served) = LiveRun::start(&env).await;
            let (driver, mut played, page_served) = played_page();

            let ((), (), ()) = tokio::join!(run_served, page_served, async move {
                let mut sheet_writes = 0;
                let (hiding, sheets, page_id, session_id) =
                    start_hiding_fixture(&live, &driver, &mut played, &mut sheet_writes).await;

                // Drive a main-frame refresh via DOMContentLoaded lifecycle event.
                played
                    .send(&[json!({
                        "method": "Page.lifecycleEvent",
                        "sessionId": replay::SESSION,
                        "params": {
                            "frameId": replay::FRAME,
                            "loaderId": "loader-1",
                            "name": "DOMContentLoaded",
                            "timestamp": 1.0
                        }
                    })])
                    .await;

                while sheet_writes < 1 {
                    let command = played.command().await;
                    let reply = answer_cdp(&command, &mut sheet_writes);
                    played.send(&[reply]).await;
                }
                let first = loop {
                    let applied = hiding.applied().await;
                    if !applied.is_empty() {
                        break applied;
                    }
                    tokio::task::yield_now().await;
                };
                let second = hiding.applied().await;
                assert_eq!(first.as_ref(), &[".ad".to_owned(), ".banner".to_owned()]);
                assert!(Arc::ptr_eq(&first, &second));

                let (mut order, _asks) = GestureOrder::new();
                let (tx, rx) = oneshot::channel();
                order.ask(tx, TurnPriority::Normal { arrival_epoch: 0 });
                let granted = rx.await.expect("gesture turn granted");
                let mut turn = Turn::granted(
                    CdpPage::of(&driver),
                    driver.worlds().clone(),
                    "locator.click",
                    granted,
                );

                let hidden = hiding.hidden(&live.run.trace, (&page_id, &session_id));
                let target = LocatorRef::plain(".ad");
                let lifted = drive(
                    &mut played,
                    &mut sheet_writes,
                    hidden.lift(
                        &mut turn,
                        target,
                        goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
                        Form::Rust,
                        "locator.click",
                    ),
                )
                .await;
                assert!(matches!(lifted, Ok(true)));

                let third = hiding.applied().await;
                let fourth = hiding.applied().await;
                assert_eq!(third.as_ref(), &[".banner".to_owned()]);
                assert!(!Arc::ptr_eq(&first, &third));
                assert!(Arc::ptr_eq(&third, &fourth));

                drop((turn, order, hiding, sheets, driver, played, live));
            });
        });
    }

    /// `FrameNavigated` does not run a premature `collect.js` refresh before
    /// `DOMContentLoaded`, and a later `load` event with unchanged URL,
    /// classes, and IDs reuses the kept guard world and skips rewriting the
    /// sheet (ADR 0140's C4, case C4-4, #3240).
    #[test]
    fn frame_navigated_skips_premature_collect_and_unchanged_load_skips_rewrite() {
        let env = TestEnv::new();
        runtime().block_on(async {
            let (live, run_served) = LiveRun::start(&env).await;
            let (driver, mut played, page_served) = played_page();

            let ((), (), ()) = tokio::join!(run_served, page_served, async move {
                let mut sheet_writes = 0;
                let (hiding, sheets, _page_id, _session_id) =
                    start_hiding_fixture(&live, &driver, &mut played, &mut sheet_writes).await;

                // 1. FrameNavigated alone must NOT trigger collect.js.
                played
                    .send(&[json!({
                        "method": "Page.frameNavigated",
                        "sessionId": replay::SESSION,
                        "params": {
                            "frame": {
                                "id": replay::FRAME,
                                "loaderId": "loader-nav",
                                "url": "https://example.test/page",
                                "domainAndRegistry": "example.test",
                                "securityOrigin": "https://example.test",
                                "mimeType": "text/html",
                                "secureContextType": "Secure",
                                "crossOriginIsolatedContextType": "NotIsolated",
                                "gatedAPIFeatures": []
                            },
                            "type": "Navigation"
                        }
                    })])
                    .await;
                let unexpected =
                    tokio::time::timeout(std::time::Duration::from_millis(40), played.command())
                        .await;
                assert!(
                    unexpected.is_err(),
                    "FrameNavigated must not trigger premature collect.js: {unexpected:?}"
                );

                // Release the sheet (as Consent's first pass settling does).
                let (main_session, main_frame) = driver.main_document_key();
                sheets
                    .release(&main_session, &main_frame, None)
                    .await
                    .expect("sheet release");

                // 2. DOMContentLoaded creates 1 guard world, runs 1 collect.js, writes 1 sheet.
                played
                    .send(&[json!({
                        "method": "Page.lifecycleEvent",
                        "sessionId": replay::SESSION,
                        "params": {
                            "frameId": replay::FRAME,
                            "loaderId": "loader-nav",
                            "name": "DOMContentLoaded",
                            "timestamp": 1.0
                        }
                    })])
                    .await;
                let mut world_creations = 0usize;
                let mut collect_calls = 0usize;
                while sheet_writes < 1 {
                    let command = played.command().await;
                    match command["method"].as_str().unwrap_or_default() {
                        "Page.createIsolatedWorld" => world_creations += 1,
                        "Runtime.callFunctionOn" => collect_calls += 1,
                        _ => {}
                    }
                    let reply = answer_cdp(&command, &mut sheet_writes);
                    played.send(&[reply]).await;
                }
                assert_eq!((world_creations, collect_calls, sheet_writes), (1, 1, 1));

                // 3. load with identical DOM reuses the guard world and writes no sheet.
                played
                    .send(&[json!({
                        "method": "Page.lifecycleEvent",
                        "sessionId": replay::SESSION,
                        "params": {
                            "frameId": replay::FRAME,
                            "loaderId": "loader-nav",
                            "name": "load",
                            "timestamp": 2.0
                        }
                    })])
                    .await;
                let load_cmd = played.command().await;
                assert_eq!(load_cmd["method"], json!("Runtime.callFunctionOn"));
                let reply = answer_cdp(&load_cmd, &mut sheet_writes);
                played.send(&[reply]).await;
                let after_load =
                    tokio::time::timeout(std::time::Duration::from_millis(40), played.command())
                        .await;
                assert!(
                    after_load.is_err(),
                    "unchanged load must not rewrite stylesheet: {after_load:?}"
                );
                assert_eq!((world_creations, sheet_writes), (1, 1));

                drop((hiding, sheets, driver, played, live));
            });
        });
    }

    fn frame_navigated_event(loader: &str) -> Value {
        json!({
            "method": "Page.frameNavigated",
            "sessionId": replay::SESSION,
            "params": {
                "frame": {
                    "id": replay::FRAME,
                    "loaderId": loader,
                    "url": "https://example.test/page",
                    "domainAndRegistry": "example.test",
                    "securityOrigin": "https://example.test",
                    "mimeType": "text/html",
                    "secureContextType": "Secure",
                    "crossOriginIsolatedContextType": "NotIsolated",
                    "gatedAPIFeatures": []
                },
                "type": "Navigation"
            }
        })
    }

    fn lifecycle_event(loader: &str, name: &str) -> Value {
        json!({
            "method": "Page.lifecycleEvent",
            "sessionId": replay::SESSION,
            "params": {
                "frameId": replay::FRAME,
                "loaderId": loader,
                "name": name,
                "timestamp": 1.0
            }
        })
    }

    fn collect_answer(command: &Value, url: &str) -> Value {
        replay::answer(
            command,
            json!({
                "result": {
                    "type": "object",
                    "value": {
                        "url": url,
                        "classes": ["ad", "banner"],
                        "ids": []
                    }
                }
            }),
        )
    }

    async fn wait_applied(hiding: &Hiding, expected: &[&str]) {
        loop {
            let applied = hiding.applied().await;
            if applied.len() == expected.len()
                && applied
                    .iter()
                    .zip(expected)
                    .all(|(actual, want)| actual == want)
            {
                return;
            }
            tokio::task::yield_now().await;
        }
    }

    /// A `FrameNavigated` arriving while Document 1's refresh is still in
    /// flight must prevent Document 1's stale result from repopulating
    /// per-frame rules, so Document 2's `DOMContentLoaded` with identical
    /// `(url, classes, ids)` still writes Document 2's hiding stylesheet
    /// (#3240).
    #[test]
    fn in_flight_pre_navigation_refresh_does_not_suppress_reloaded_document_sheet() {
        let env = TestEnv::new();
        runtime().block_on(async {
            let (live, run_served) = LiveRun::start(&env).await;
            let (driver, mut played, page_served) = played_page();

            let ((), (), ()) = tokio::join!(run_served, page_served, async move {
                let mut sheet_writes = 0;
                let (hiding, sheets, _page_id, _session_id) =
                    start_hiding_fixture(&live, &driver, &mut played, &mut sheet_writes).await;
                let limit = std::time::Duration::from_secs(2);

                // 1. Document 1 finishes DOMContentLoaded on other.test -> applied is [".banner"].
                played
                    .send(&[lifecycle_event("loader-1", "DOMContentLoaded")])
                    .await;
                tokio::time::timeout(limit, async {
                    while sheet_writes < 1 {
                        let cmd = played.command().await;
                        let reply = if cmd["method"] == json!("Runtime.callFunctionOn") {
                            collect_answer(&cmd, "https://other.test/page")
                        } else {
                            answer_cdp(&cmd, &mut sheet_writes)
                        };
                        played.send(&[reply]).await;
                    }
                    wait_applied(&hiding, &[".banner"]).await;
                })
                .await
                .expect("step 1: doc 1 DCL completed");

                // 2. Document 1's `load` refresh reads example.test, queuing a
                //    changed CSS.setStyleSheetText which we hold in flight.
                played.send(&[lifecycle_event("loader-1", "load")]).await;
                let held_sheet_write = tokio::time::timeout(limit, async {
                    let collect_cmd = played.command().await;
                    assert_eq!(collect_cmd["method"], json!("Runtime.callFunctionOn"));
                    played
                        .send(&[collect_answer(&collect_cmd, "https://example.test/page")])
                        .await;
                    let held = played.command().await;
                    assert_eq!(held["method"], json!("CSS.setStyleSheetText"));
                    held
                })
                .await
                .expect("step 2: doc 1 load reached CSS.setStyleSheetText");

                // 3. Document 2 commits while Document 1's sheet write is still in flight.
                played.send(&[frame_navigated_event("loader-2")]).await;
                tokio::time::timeout(limit, wait_applied(&hiding, &[]))
                    .await
                    .expect("step 3: doc 2 navigated cleared applied");

                // 4. Document 1's held CSS.setStyleSheetText now completes.
                let reply = answer_cdp(&held_sheet_write, &mut sheet_writes);
                played.send(&[reply]).await;
                assert_eq!(sheet_writes, 2);

                // 5. Document 2's DOMContentLoaded with identical (url, classes, ids)
                //    must still create & write its stylesheet and report `[".ad", ".banner"]`.
                let (main_session, main_frame) = driver.main_document_key();
                tokio::time::timeout(
                    limit,
                    sheets.release(&main_session, &main_frame, Some("loader-2")),
                )
                .await
                .expect("step 5a: release doc 2 timed out")
                .expect("release doc 2");
                assert!(
                    hiding.applied().await.is_empty(),
                    "stale pre-navigation refresh must not repopulate applied rules"
                );
                played
                    .send(&[lifecycle_event("loader-2", "DOMContentLoaded")])
                    .await;
                tokio::time::timeout(limit, async {
                    while sheet_writes < 3 {
                        let cmd = played.command().await;
                        let reply = if cmd["method"] == json!("Runtime.callFunctionOn") {
                            collect_answer(&cmd, "https://example.test/page")
                        } else {
                            answer_cdp(&cmd, &mut sheet_writes)
                        };
                        played.send(&[reply]).await;
                    }
                    wait_applied(&hiding, &[".ad", ".banner"]).await;
                })
                .await
                .expect("step 5b: doc 2 DCL wrote hiding sheet");
                assert_eq!(sheet_writes, 3);

                drop((hiding, sheets, driver, played, live));
            });
        });
    }

    /// With a controlled clock, a detected Consent prompt on a newly navigated
    /// document keeps live hiding held across the 5 s `RUNNER_WAIT` fallback
    /// timer (leaving the prompt visible to its Wall test at 6 s), even after
    /// a duplicate detection notification, and writes the hiding sheet only
    /// once the runner settles at 8 s (#4924, ADR 0048).
    #[test]
    fn runner_wait_fallback_keeps_detected_prompt_visible_past_five_seconds_until_settled() {
        let env = TestEnv::new();
        runtime().block_on(async {
            let (live, run_served) = LiveRun::start(&env).await;
            let (driver, mut played, page_served) = played_page();

            let ((), (), ()) = tokio::join!(run_served, page_served, async move {
                let mut sheet_writes = 0;
                let (hiding, sheets, _page_id, _session_id) =
                    start_hiding_fixture(&live, &driver, &mut played, &mut sheet_writes).await;
                let clock = live.run.identity.clock();

                // 1. Navigate to loader-pending and detect a Consent prompt twice.
                played
                    .send(&[frame_navigated_event("loader-pending")])
                    .await;
                tokio::task::yield_now().await;
                hiding.consent_detected(driver.main_frame(), Some("loader-pending"));
                hiding.consent_detected(driver.main_frame(), Some("loader-pending"));

                // 2. DOMContentLoaded creates the guard world and collects
                //    matching rules, which MUST stay held.
                played
                    .send(&[lifecycle_event("loader-pending", "DOMContentLoaded")])
                    .await;
                let world_cmd = played.command().await;
                assert_eq!(world_cmd["method"], json!("Page.createIsolatedWorld"));
                played
                    .send(&[answer_cdp(&world_cmd, &mut sheet_writes)])
                    .await;
                let collect_cmd = played.command().await;
                assert_eq!(collect_cmd["method"], json!("Runtime.callFunctionOn"));
                played
                    .send(&[collect_answer(&collect_cmd, "https://example.test/page")])
                    .await;

                // 3. Advance past the 5 s RUNNER_WAIT fallback (to 6 s): live
                //    hiding must NOT write its stylesheet while the prompt is
                //    pending its Wall verdict.
                clock.sleep(std::time::Duration::from_secs(6)).await;
                let premature = tokio::time::timeout(
                    std::time::Duration::from_millis(20),
                    played.command(),
                )
                .await;
                assert!(
                    premature.is_err(),
                    "5 s cosmetic fallback must not hide a detected prompt before settlement: {premature:?}"
                );
                assert_eq!(sheet_writes, 0);

                // 4. Advance to 8 s and settle the runner's first pass: live
                //    hiding now writes its stylesheet once.
                clock.sleep(std::time::Duration::from_secs(2)).await;
                {
                    let (main_session, main_frame) = driver.main_document_key();
                    let release_fut =
                        sheets.release(&main_session, &main_frame, Some("loader-pending"));
                    tokio::pin!(release_fut);
                    let mut released = false;
                    while !released {
                        tokio::select! {
                            biased;
                            res = &mut release_fut => {
                                res.expect("release succeeds");
                                released = true;
                            }
                            cmd = played.command() => {
                                let reply = answer_cdp(&cmd, &mut sheet_writes);
                                played.send(&[reply]).await;
                            }
                        }
                    }
                }
                assert_eq!(sheet_writes, 1);

                drop((hiding, sheets, driver, played, live));
            });
        });
    }

    /// Guard lift on a consent-runner hiding rule affects ONLY the matching
    /// rule on the current document, resets on reload (`navigated`), retains
    /// `runner_hidden` extraction exclusion, records `live_hiding_lifted` with
    /// `list: "consent"`, and grants zero consent/Wall permissions (#4925).
    #[test]
    fn consent_guard_lift_is_per_rule_per_document_retains_extraction_and_grants_no_permission() {
        let env = TestEnv::new();
        runtime().block_on(async {
            let (live, run_served) = LiveRun::start(&env).await;
            let (driver, mut played, page_served) = played_page();
            let run_id = live.run.identity.id().clone();

            let ((), (), ()) = tokio::join!(run_served, page_served, async move {
                let sheets = Arc::new(Sheets::new(&driver, &live.run.identity));
                sheets.styled_main();
                let hiding = Hiding::new(None, Arc::clone(&sheets));
                let page_id = PageId("page-guard-lift".to_owned());
                let session_id = SessionId("session-guard-lift".to_owned());

                // 1. Navigate to loader-1 and apply two consent hiding rules.
                sheets.navigated_in_page(driver.main_frame(), "loader-1");
                let both_rules =
                    "#notice-a { display: none !important; }\n#notice-b { display: none !important; }";
                let mut written_texts = Vec::new();
                {
                    let set_fut = sheets.set_in_page(
                        driver.main_frame(),
                        super::Part::Consent,
                        both_rules.to_owned(),
                        None,
                    );
                    tokio::pin!(set_fut);
                    loop {
                        tokio::select! {
                            biased;
                            res = &mut set_fut => {
                                res.expect("initial consent sheet succeeds");
                                break;
                            }
                            cmd = played.command() => {
                                match cmd["method"].as_str() {
                                    Some("CSS.createStyleSheet") => {
                                        played
                                            .send(&[replay::answer(&cmd, json!({ "styleSheetId": "s-1" }))])
                                            .await;
                                    }
                                    Some("CSS.setStyleSheetText") => {
                                        written_texts.push(
                                            cmd["params"]["text"].as_str().unwrap_or_default().to_owned(),
                                        );
                                        played.send(&[replay::answer(&cmd, json!({}))]).await;
                                    }
                                    other => panic!("unexpected CDP command: {other:?}"),
                                }
                            }
                        }
                    }
                }
                assert_eq!(sheets.runner_applied(), vec!["#notice-a", "#notice-b"]);
                assert_eq!(hiding.runner_hidden(), vec!["#notice-a", "#notice-b"]);
                assert_eq!(written_texts, vec![both_rules]);

                // 2. Guard lifts ONLY `#notice-a` on `loader-1`.
                let (mut order, _asks) = GestureOrder::new();
                let (tx, rx) = oneshot::channel();
                order.ask(tx, TurnPriority::Normal { arrival_epoch: 0 });
                let granted = rx.await.expect("gesture turn granted");
                let mut turn = Turn::granted(
                    CdpPage::of(&driver),
                    driver.worlds().clone(),
                    "locator.click",
                    granted,
                );
                let hidden = hiding.hidden(&live.run.trace, (&page_id, &session_id));
                {
                    let lift_fut = hidden.lift(
                        &mut turn,
                        LocatorRef::plain("#notice-a"),
                        goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
                        Form::Rust,
                        "locator.click",
                    );
                    tokio::pin!(lift_fut);
                    loop {
                        tokio::select! {
                            biased;
                            res = &mut lift_fut => {
                                assert!(matches!(res, Ok(true)));
                                break;
                            }
                            cmd = played.command() => {
                                match cmd["method"].as_str() {
                                    Some("Page.createIsolatedWorld") => {
                                        played
                                            .send(&[replay::answer(&cmd, json!({ "executionContextId": 1 }))])
                                            .await;
                                    }
                                    Some("Runtime.callFunctionOn") => {
                                        played
                                            .send(&[replay::answer(
                                                &cmd,
                                                json!({ "result": { "type": "object", "value": ["#notice-a"] } }),
                                            )])
                                            .await;
                                    }
                                    Some("CSS.setStyleSheetText") => {
                                        written_texts.push(
                                            cmd["params"]["text"].as_str().unwrap_or_default().to_owned(),
                                        );
                                        played.send(&[replay::answer(&cmd, json!({}))]).await;
                                    }
                                    other => panic!("unexpected CDP command during lift: {other:?}"),
                                }
                            }
                        }
                    }
                }

                // After lift on loader-1: `#notice-a` is lifted from live sheet,
                // `#notice-b` stays hidden, extraction exclusion retains BOTH.
                assert_eq!(sheets.runner_applied(), vec!["#notice-b"]);
                assert_eq!(hiding.runner_hidden(), vec!["#notice-a", "#notice-b"]);
                assert_eq!(
                    written_texts.last().map(String::as_str),
                    Some("#notice-b { display: none !important; }")
                );

                // Re-writing the same runner rules on `loader-1` keeps `#notice-a` lifted (no CDP write).
                sheets
                    .set_in_page(
                        driver.main_frame(),
                        super::Part::Consent,
                        both_rules.to_owned(),
                        None,
                    )
                    .await
                    .expect("no-op rewrite succeeds");
                assert_eq!(sheets.runner_applied(), vec!["#notice-b"]);
                assert_eq!(written_texts.len(), 2);

                // Guard lift grants ZERO consent/Wall permission in Audit log.
                let audit_entries = live.run.engine.audit().export().unwrap();
                assert!(
                    !audit_entries.iter().any(|entry| {
                        entry.entry.kind == goodfetch_protocol::audit::CONSENT_WALL_ACCEPTED.name
                            || entry.entry.kind
                                == goodfetch_protocol::needs_you::WALL_ALLOWANCE_USED.name
                    }),
                    "Guard lift must grant no consent or wall permission: {audit_entries:?}"
                );

                // 3. Reload to `loader-2`: lift resets so `#notice-a` is hidden again.
                sheets.navigated_in_page(driver.main_frame(), "loader-2");
                {
                    let reload_fut = sheets.set_in_page(
                        driver.main_frame(),
                        super::Part::Consent,
                        both_rules.to_owned(),
                        None,
                    );
                    tokio::pin!(reload_fut);
                    loop {
                        tokio::select! {
                            biased;
                            res = &mut reload_fut => {
                                res.expect("reloaded consent sheet succeeds");
                                break;
                            }
                            cmd = played.command() => {
                                match cmd["method"].as_str() {
                                    Some("CSS.createStyleSheet") => {
                                        played
                                            .send(&[replay::answer(&cmd, json!({ "styleSheetId": "s-2" }))])
                                            .await;
                                    }
                                    Some("CSS.setStyleSheetText") => {
                                        written_texts.push(
                                            cmd["params"]["text"].as_str().unwrap_or_default().to_owned(),
                                        );
                                        played.send(&[replay::answer(&cmd, json!({}))]).await;
                                    }
                                    other => panic!("unexpected CDP command on reload: {other:?}"),
                                }
                            }
                        }
                    }
                }
                assert_eq!(sheets.runner_applied(), vec!["#notice-a", "#notice-b"]);
                assert_eq!(hiding.runner_hidden(), vec!["#notice-a", "#notice-b"]);
                assert_eq!(written_texts.last().map(String::as_str), Some(both_rules));

                drop((turn, order, hiding, sheets, driver, played, live));
            });

            // Provenance recorded `live_hiding_lifted` with `list: "consent"`.
            #[expect(
                clippy::disallowed_methods,
                reason = "test fixture reads provenance.jsonl after run finishes"
            )]
            let text = std::fs::read_to_string(
                goodfetch_test_client::HomeLayout::of(env.home())
                    .run_folder(run_id.as_str())
                    .join("trace")
                    .join("provenance.jsonl"),
            )
            .expect("provenance.jsonl written");
            let entries: Vec<Value> = text
                .lines()
                .filter(|line| !line.trim().is_empty())
                .map(|line| serde_json::from_str(line).expect("valid provenance json"))
                .collect();
            assert!(
                entries.iter().any(|entry| {
                    entry["action"] == "live_hiding_lifted"
                        && entry["list"] == "consent"
                        && entry["rule"] == "#notice-a"
                        && entry["operation"] == "locator.click"
                        && entry["target"] == "#notice-a"
                }),
                "expected consent live_hiding_lifted provenance entry: {entries:?}"
            );
        });
    }
}
