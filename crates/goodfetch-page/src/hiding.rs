//! Live hiding (ADR 0047; spec #577): the elements the cosmetic rules of a
//! Session's Filter lists match are hidden on its live pages, on Chromium
//! through the page's hiding sheets ([`Sheets`]), one per document, into
//! which the Consent prompt runner writes its own rules too.
//! Each frame of a page gets its rules in every new document: when the
//! frame commits a document, and again at its `DOMContentLoaded` and its
//! `load`, the guard's isolated world reads the document's URL and the
//! classes and IDs its elements hold, and the sheet is written with the
//! rules they key (`goodfetch_clean_up_rules::hiding`). When the guard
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
#![expect(
    clippy::disallowed_types,
    reason = "the refresh counter only numbers a page's refreshes so the newest one's rules win; it guards no data and no lock, so there is no ordering to test under loom (ADR 0060)"
)]

mod documents;
mod sheets;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Weak};

use crate::sync::AsyncMutex as Mutex;
use goodfetch_clean_up_rules::cosmetic::{CssRule, PageRules};
use goodfetch_clean_up_rules::hiding;
use goodfetch_engine::CallError;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_trace::RunTrace;
use goodfetch_protocol::connection::Form;
use goodfetch_protocol::page::{LocatorStep, PageId, SessionId};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::cdp::driver::PageDriver;
use crate::cdp::{CdpPage, HidingEvent, HidingEvents, NotTaken};
use crate::errors::Unanswered;
use crate::interception::{Cosmetic, PageCleanUp};
use crate::locator::{self, LocatorRef};
use crate::page_reads::{Reads, Turn};
use crate::trace::provenance;

use self::documents::FrameId;
pub(crate) use self::documents::Part;
pub(crate) use self::sheets::Sheets;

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

/// The per-frame cosmetic rules and cached main-frame applied snapshot.
#[derive(Default)]
struct FramesState {
    by_frame: BTreeMap<FrameId, (u64, Vec<CssRule>)>,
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
    page_id: PageId,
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

impl PageHiding {
    /// Puts the page `page_id` of the Session `session_id`, which `driver`
    /// drives for the Run of `identity`, whose Run trace is `trace`, under
    /// live hiding as `clean_up` chose, writing into the page's `sheets`,
    /// listing it among `session`'s pages and recording the choice in
    /// Provenance; none under `off` or with no Filter list on.
    ///
    /// # Errors
    ///
    /// The code of opening a page when the browser refuses the `DOM` or
    /// the `CSS` domain.
    pub(crate) async fn start(
        (page_id, session_id): (&PageId, &SessionId),
        driver: &PageDriver,
        (identity, trace): (&RunIdentity, &RunTrace),
        clean_up: &PageCleanUp,
        sheets: &Arc<Sheets>,
        session: &Arc<SessionHiding>,
    ) -> Result<Option<Arc<Self>>, CallError> {
        let mode = Mode::of(&clean_up.live_hiding);
        let cosmetic = clean_up.cosmetic.clone().filter(|_| mode != Mode::Off);
        provenance(
            trace,
            json!({
                "action": "live_hiding",
                "page_id": page_id,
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
            page_id: page_id.clone(),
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
        sheets.styled(driver.session());
        identity.spawn(follow(events, Arc::clone(&page)));
        Ok(Some(page))
    }
}

/// Reads the page's events until its target goes or the owner its tasks
/// start on, the page's, is cancelled (ADR 0146), writing a frame's sheet
/// again, as a task of its own, each time the frame commits a document or
/// reaches its `DOMContentLoaded` or its `load`.
async fn follow(mut events: HidingEvents, page: Arc<PageHiding>) {
    let owner = page.identity.owner().clone();
    loop {
        let event = tokio::select! {
            () = owner.cancelled() => return,
            event = events.next() => event,
        };
        let Some(event) = event else {
            return;
        };
        let frame = match event {
            HidingEvent::Navigated(navigated) => {
                page.sheets
                    .navigated(page.driver.session(), &navigated.frame, &navigated.loader);
                let waited = Arc::clone(&page);
                let (frame, loader) = (navigated.frame.clone(), navigated.loader);
                page.identity.spawn(async move {
                    // The Run's end does not wait out the runner's pass.
                    let clock = waited.identity.clock();
                    tokio::select! {
                        () = waited.identity.owner().cancelled() => return,
                        () = clock.sleep(RUNNER_WAIT) => {}
                    }
                    let released = waited
                        .sheets
                        .release(waited.driver.session(), &frame, Some(&loader))
                        .await;
                    if let Err(failure) = released {
                        tracing::debug!(%failure, "a document's live hiding did not start: its document went");
                    }
                });
                navigated.frame
            }
            HidingEvent::Lifecycle { frame, name }
                if matches!(name.as_str(), "DOMContentLoaded" | "load") =>
            {
                frame
            }
            HidingEvent::Lifecycle { .. } => continue,
        };
        let page = Arc::clone(&page);
        let identity = page.identity.clone();
        identity.spawn(async move { page.refresh(&frame).await });
    }
}

impl PageHiding {
    /// Writes the sheet of `frame`'s document as the document stands, but
    /// for the rules lifted for the Session. Refreshes of one frame may run
    /// at once: the sheets send the last one begun, and the frame keeps its
    /// rules, never an earlier one's.
    async fn refresh(&self, frame: &FrameId) {
        let order = self.refreshes.fetch_add(1, Ordering::AcqRel);
        let (lifted_version, lifted) = self.session.lifted_snapshot();
        let written = self.write(frame, &lifted, order).await;
        let mut frames = self.frames.lock().await;
        if frames
            .by_frame
            .get(frame)
            .is_some_and(|(newest, _)| *newest > order)
        {
            return;
        }
        match written {
            Ok(Some(rules)) => {
                frames.by_frame.insert(frame.clone(), (order, rules));
            }
            Ok(None) => {
                frames.by_frame.remove(frame);
            }
            Err(failure) => {
                tracing::debug!(%failure, "a frame's live-hiding sheet was not written: its document went");
                frames.by_frame.remove(frame);
            }
        }
        if frame == self.driver.main_frame() {
            frames.main_applied = match frames.by_frame.get(frame) {
                Some((_, rules)) if self.session.lifted_version() == lifted_version => {
                    Some(AppliedSnapshot::build(lifted_version, rules, &lifted))
                }
                Some(_) => None,
                None => Some(AppliedSnapshot::empty(self.session.lifted_version())),
            };
        }
    }

    /// Writes `frame`'s sheet as the refresh of `order` read it, and
    /// answers the rules it holds; none for a document no rule applies to,
    /// such as `about:blank`.
    async fn write(
        &self,
        frame: &FrameId,
        lifted: &BTreeSet<String>,
        order: u64,
    ) -> Result<Option<Vec<CssRule>>, NotTaken> {
        // Live hiding's own work: no call's read.
        let Some(read) = Reads::of(CdpPage::of(&self.driver))
            .in_frame(frame, COLLECT, Value::Null)
            .await?
        else {
            return Ok(None);
        };
        let Ok(read) = Collected::deserialize(&read) else {
            return Ok(None);
        };
        if !(read.url.starts_with("http://") || read.url.starts_with("https://")) {
            return Ok(None);
        }
        let classes: Vec<&str> = read.classes.iter().map(String::as_str).collect();
        let ids: Vec<&str> = read.ids.iter().map(String::as_str).collect();
        let rules = PageRules::of(&self.cosmetic.lists, &self.cosmetic.choices, &read.url)
            .css_rules(&classes, &ids);
        self.sheets
            .set(
                (self.driver.session(), frame),
                Part::Hiding,
                hiding::sheet(&rules, lifted),
                Some(order),
            )
            .await?;
        Ok(Some(rules))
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
            Some((_, rules)) => AppliedSnapshot::build(version, rules, &lifted),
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
        for rule in applied
            .iter()
            .filter(|rule| hiding.contains(&rule.selector))
        {
            provenance(
                &self.trace,
                json!({
                    "action": "live_hiding_lifted",
                    "page_id": self.page_id,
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
    #[serde(skip_serializing_if = "<[LocatorStep]>::is_empty")]
    steps: &'a [LocatorStep],
    rules: RuleSelectors<'a>,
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
        let arg = HiddenByArg {
            selector: locator.selector,
            steps: locator.steps,
            rules: RuleSelectors {
                live: &live,
                runner: &runner,
            },
        };
        let answered = turn.call(&HIDDEN_BY_SCRIPT, arg).await?;
        let hiding: Vec<String> = Vec::deserialize(&answered).unwrap_or_default();
        if hiding.is_empty() {
            return Ok(false);
        }
        let target = if locator.steps.is_empty() {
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
    use crate::gesture_order::GestureOrder;
    use crate::interception::{Cosmetic, PageCleanUp};
    use crate::live_run::{LiveRun, played_page};
    use crate::locator::LocatorRef;
    use crate::page_reads::Turn;

    use super::{Hiding, PageHiding, SessionHiding, Sheets};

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
                let lists = Arc::new(FilterLists::compile(&ListTexts {
                    ads: "example.test##.ad\nexample.test##.banner\n",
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
                let sheets = Arc::new(Sheets::new(&driver, &live.run.identity));
                let session = Arc::new(SessionHiding::default());
                let page_id = PageId("page-1".to_owned());
                let session_id = SessionId("session-1".to_owned());
                let mut sheet_writes = 0;

                let live_hiding = drive(
                    &mut played,
                    &mut sheet_writes,
                    PageHiding::start(
                        (&page_id, &session_id),
                        &driver,
                        (&live.run.identity, &live.run.trace),
                        &clean_up,
                        &sheets,
                        &session,
                    ),
                )
                .await
                .expect("PageHiding::start succeeds");
                assert!(live_hiding.is_some());
                let hiding = Hiding::new(live_hiding, Arc::clone(&sheets));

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
                order.ask(tx);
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
                    hidden.lift(&mut turn, target, Form::Rust, "locator.click"),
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
}
