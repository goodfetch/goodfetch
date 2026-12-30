//! A page's events and the bodies of its responses (spec #577's `network`;
//! ADRs 0081, 0085, 0118 and 0121). Each open page has one reader of its
//! target's events, and one of each out-of-process frame's and dedicated
//! worker's, which follow every request through its hops, response, bytes and
//! end, and send an event of the page to each `page.on` call that listens to
//! it: on that
//! call alone, so only the Connection that armed it gets the page's
//! traffic, under the credits its Client grants it (ADR 0024), lossless
//! (`LISTENER_LIMIT` unsent at most, past which the call raises
//! `page_events_lost`). A listener is armed when its call arrives and
//! removed when the call goes. The page's console and uncaught exceptions,
//! its out-of-process frames' too, come from the `Runtime` domain, a known
//! automation signal (ADR 0019): the engine enables it only once a call
//! listens to `console` or `page_error`, and passes over what the browser
//! replays from before that call. A call on the page sent after such a
//! `page.on` waits until the browser answered it, so what that call makes the
//! page log is read live, never from the 1,000 messages V8 keeps while
//! `Runtime` is off; the wait is on the browser, never on a Client, and its
//! `opening` limit bounds it.
//!
//! Each hop of a redirect chain is its own request, Playwright's
//! `redirectedFrom()`: the browser's ID names a request's first hop, and
//! [`hop_id`] each later one. A hop that a redirect ended finished with the
//! redirect as its response, which has no body.
//!
//! A request's body, in `post_data`, carries the Run's Masks as its bytes
//! do, before it is encoded, so a Secret a form sent stands as its
//! `%name%` (ADR 0092).
//! The reader ends when the page leaves the engine or its target goes, and
//! so do the page's waiters and body reads. A reader that fell too far
//! behind the browser's events has lost some: the page's listeners,
//! waiters and body reads then raise `page_events_lost`, rather than
//! reading the live page as gone, and the engine closes the page, whose
//! every call raises it too (ADR 0146).
//!
//! What the page's events keep is bounded: every request in flight, and of
//! those that ended the latest `ENDED_LIMIT`, the main frame's document's
//! always; and the latest `KEPT_LIMIT` bodies its waiters kept.
//!
//! A body is read on demand, on the session of the frame that loaded it,
//! within its call's own `timeout`, else the Run's `timeout.wait`: kept for
//! a response a
//! `page.wait_for_request_finished` waiter answered, read and kept as the
//! request finishes; otherwise read from the browser once the request
//! ended, `body_unavailable` when the browser no longer holds it, and
//! `response_truncated` when it broke off after its response arrived, as
//! the navigation's own rule reads the pinned Chromium's signals (a network
//! error after the response, other than the browser's own cancel or a
//! coding that failed to decode).
//!
//! A response `page.request` answered from the page's Session keeps its
//! body too, whole or as cut, under its request's ID: the latest
//! `REQUESTED_LIMIT` such bodies, an older one then `body_unavailable`.
//!
//! The page's response observer, when its Session registered one (ADRs
//! 0110 and 0121), receives each response the page's events report whose
//! URL its patterns match, with its body once it finished, cut at its byte
//! cap: one a service worker answered too, marked as the browser marks it.
//! A body the browser no longer holds, or one past the Run's limits, is
//! passed as unavailable.
//!
//! A request the interception refused carries the refusal's Error code in
//! its `failure`, and one no call waited on is recorded in the Run trace as
//! `page.request_failed`, so a refusal is never a timeout.
//!
//! The app-state waits on a page's requests, its URL and its load states
//! are armed here when their call arrives (ADR 0080): a request waiter is
//! answered by the next matching request sent, a response waiter by the
//! next matching response, a redirect's included, and the page's document
//! (`document`) answers the URL and load state waits. Each waits at most
//! its call's own `timeout`, else the Run's `timeout.wait`.
//!
//! Size: one page's event reader and the state its calls read, kept whole
//! so each event changes that state in one place, under one lock.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use data_encoding::BASE64;

use crate::sync::{AsyncMutex, Mutex, MutexGuard};

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::events::Events;
use goodfetch_engine::events::{Envelope, EventData};
use goodfetch_engine::net_error::NetError;
use goodfetch_engine::response_limits::{LimitExceeded, Limits};
use goodfetch_engine::rpc::send_events;
use goodfetch_engine::run_files::{BodyEncodingHint, RunFiles, canonical_encoding};
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_trace::{NetworkTraceDetail, RequestLog, RunTrace, TimelineRecord};
use goodfetch_engine::runs::Progress;
use goodfetch_engine::runs::outcome::record_outcome;
use goodfetch_engine::secrets::RunSecrets;
use goodfetch_engine::tasks;
use goodfetch_engine::{CallError, CallStream, named};
use goodfetch_protocol::catalog::Event;
use goodfetch_protocol::connection::{Form, WaitedFor};
use goodfetch_protocol::events::Position;
use goodfetch_protocol::jsonrpc::ErrorData;
use goodfetch_protocol::naming;
use goodfetch_protocol::page::events::{
    BODY_UNAVAILABLE, BodyUnavailableDetails, PAGE_CONSOLE, PAGE_DOM_CONTENT_LOADED,
    PAGE_EVENTS_LOST, PAGE_LOAD, PAGE_ON, PAGE_PAGE_ERROR, PAGE_REQUEST, PAGE_REQUEST_FAILED,
    PAGE_REQUEST_FINISHED, PAGE_RESPONSE, PAGE_WAIT_FOR_REQUEST_FINISHED, PAGE_WEB_SOCKET,
    PageEventName, PageExchange, PageFired, PageRequest, PageWebSocket, RequestFailure,
    WEB_SOCKET_CLOSE, WEB_SOCKET_FRAME_RECEIVED, WEB_SOCKET_FRAME_SENT, WebSocketClosed,
    WebSocketFrame,
};
use goodfetch_protocol::page::files::{FileChooserId, PAGE_FILE_CHOOSER, PageFileChooser};
use goodfetch_protocol::page::{
    BodyHandle, PageId, PageResponse, RESPONSE_TRUNCATED, ResponseRedirect,
    ResponseTruncatedDetails,
};
use goodfetch_protocol::run_trace::TimelineKind;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

mod document;
mod latest;
mod requests;
mod waiters;

pub(crate) use self::document::WaitDeadline;
use self::document::{Document, InFlight, UrlWaiter};
use self::latest::{BoundedBytes, Latest};
use self::requests::Requests;
use self::waiters::{Armed, answer_armed};
use crate::cdp::driver::cdp_response::{
    PastAMessage, coded, cut_by, cut_though_finished, declared_length, short_of_declared,
};
use crate::cdp::driver::{PageDriver, browser_id, hop_id};
use crate::cdp::{
    CdpPage, FollowedEvent, FollowedEvents, LatestFrame, LoadingFailed, RequestSent, ResponseBody,
    SocketFrame, TargetSession, TraceCaptureStage,
};
use crate::errors::{Closed, closed, events_lost};
use crate::page_children::{Child, ChildKind, OnChild};
use crate::page_value::{Kept, ObservedResponse, Observer};
use crate::url_pattern::UrlPattern;

/// The refusals the interception made, by the browser's ID of the request,
/// which the request's failure then carries: the refusal's Error code, and
/// whether the Run trace records it, as it does when no call waits on the
/// request.
/// It also hands each main-frame navigation the navigation gate refused,
/// with no navigation call waiting on it, to the waiters armed for it.
#[derive(Clone, Default)]
pub(crate) struct Refusals(Arc<RefusalsShared>);

#[derive(Default)]
struct RefusalsShared {
    requests: Mutex<BTreeMap<String, (ErrorData, bool)>>,
    /// The latest main-frame navigation refused that no call waited on.
    navigations: watch::Sender<Option<Arc<RefusedNavigation>>>,
    /// Whether Interception enabled Fetch gating on this page (persists for
    /// the life of the Fetch-enabled target).
    fetch_enabled: crate::sync::AtomicBool,
    /// Active external-code attachments (`page.lend` / `page.new_cdp_session`)
    /// expecting requests to be checked for ungated bypass, refcounted via
    /// [`FetchExpectedGuard`] so closing detaches cleanly without leaking
    /// `ungated: true` onto subsequent Collie requests (ADR 0089).
    external_attachments: crate::sync::AtomicU64,
    /// Bounded set of CDP `network_id`s seen on `Fetch.requestPaused` so
    /// `Network` events detect ungated requests with zero `Fetch` messages
    /// added (ADR 0089, ADR 0140 C5).
    gated: Mutex<GatedIds>,
}

/// RAII guard incrementing [`RefusalsShared::external_attachments`] while a
/// `page.lend` or `cdp_session` attachment is open, and decrementing on drop.
pub(crate) struct FetchExpectedGuard(Arc<RefusalsShared>);

impl Drop for FetchExpectedGuard {
    fn drop(&mut self) {
        self.0
            .external_attachments
            .fetch_sub(1, crate::sync::Ordering::AcqRel);
    }
}

#[derive(Default)]
struct GatedIds {
    next_seq: u64,
    order: VecDeque<(u64, String)>,
    counts: BTreeMap<String, (usize, u64)>,
}

/// A main-frame navigation refused with no navigation call waiting on it:
/// its URL, and the error it raises from the waiters armed for it.
pub(crate) struct RefusedNavigation {
    url: String,
    error: CallError,
}

impl Refusals {
    /// Marks that Interception enabled Fetch gating on this page.
    pub(crate) fn expect_fetch(&self) {
        self.0
            .fetch_enabled
            .store(true, crate::sync::Ordering::Release);
    }

    /// Refcounts an external attachment (`page.lend` or `page.new_cdp_session`)
    /// expecting ungated-request detection until the returned guard drops.
    pub(crate) fn expect_fetch_guard(&self) -> FetchExpectedGuard {
        self.0
            .external_attachments
            .fetch_add(1, crate::sync::Ordering::AcqRel);
        FetchExpectedGuard(Arc::clone(&self.0))
    }

    /// Whether ungated-request detection is active on this page.
    pub(crate) fn is_fetch_expected(&self) -> bool {
        self.0.fetch_enabled.load(crate::sync::Ordering::Acquire)
            || self
                .0
                .external_attachments
                .load(crate::sync::Ordering::Acquire)
                > 0
    }

    /// Notes that `network_id` passed through request-stage
    /// `Fetch.requestPaused`.
    pub(crate) fn mark_gated(&self, network_id: &str) {
        let mut gated = lock(&self.0.gated);
        let GatedIds {
            next_seq,
            order,
            counts,
        } = &mut *gated;
        if let Some((count, _)) = counts.get_mut(network_id) {
            *count = count.saturating_add(1);
            return;
        }
        let seq = next_seq.wrapping_add(1);
        *next_seq = seq;
        counts.insert(network_id.to_owned(), (1, seq));
        order.push_back((seq, network_id.to_owned()));
        if order.len() > ENDED_LIMIT * 2 {
            order.retain(|(s, id)| counts.get(id).is_some_and(|(_, cur)| *cur == *s));
        }
        while counts.len() > ENDED_LIMIT {
            let Some((evicted_seq, evicted)) = order.pop_front() else {
                break;
            };
            if counts
                .get(&evicted)
                .is_some_and(|(_, cur)| *cur == evicted_seq)
            {
                counts.remove(&evicted);
            }
        }
    }

    /// Consumes one request-stage `Fetch.requestPaused` observation for
    /// `network_id`, returning `true` if a gated hop was recorded.
    fn take_gated(&self, network_id: &str) -> bool {
        let mut gated = lock(&self.0.gated);
        let Some((count, _)) = gated.counts.get_mut(network_id) else {
            return false;
        };
        if *count <= 1 {
            gated.counts.remove(network_id);
        } else {
            *count -= 1;
        }
        true
    }

    /// Leaves `refusal` for the request `request_id`, before the browser
    /// fails it; `recorded` when no call waits on it.
    pub(crate) fn leave(&self, request_id: &str, refusal: ErrorData, recorded: bool) {
        lock(&self.0.requests).insert(request_id.to_owned(), (refusal, recorded));
    }

    fn take(&self, request_id: &str) -> Option<(ErrorData, bool)> {
        lock(&self.0.requests).remove(request_id)
    }

    /// The main-frame navigation to `url` was refused with `error`, and no
    /// navigation call waits on it: each waiter armed for it raises it.
    pub(crate) fn refuse_navigation(&self, url: &str, error: CallError) {
        self.0
            .navigations
            .send_replace(Some(Arc::new(RefusedNavigation {
                url: url.to_owned(),
                error,
            })));
    }

    /// The error of the first main-frame navigation refused from now on
    /// whose URL `matches`; never, while none is.
    fn refused<F: Fn(&str) -> bool>(&self, matches: F) -> impl Future<Output = CallError> + use<F> {
        let mut navigations = self.0.navigations.subscribe();
        async move {
            loop {
                if navigations.changed().await.is_err() {
                    return std::future::pending().await;
                }
                let refused = navigations.borrow_and_update().clone();
                if let Some(refused) = refused
                    && matches(&refused.url)
                {
                    return refused.error.clone();
                }
            }
        }
    }
}

/// A response body read at the browser's response stage (after content
/// coding, before the renderer's charset decoding) and staged for
/// [`PageEvents`] until its request ends or the page navigates away
/// (ADRs 0118 and 0119, issue #2919).
#[derive(Clone)]
pub(crate) enum StagedBody {
    /// The whole content-decoded body bytes, verified within the Run's
    /// response limits.
    Whole(Bytes),
    /// The body broke off before its declared length at the response stage,
    /// carrying the decoded bytes observed there: `response_truncated`.
    Cut(u64),
    /// The body passed the Run's response limits (or one CDP message's
    /// size), so its bytes were not kept: `response_limit_exceeded`.
    PastLimit(CallError),
}

impl StagedBody {
    /// The byte weight this entry holds in memory.
    fn byte_weight(&self) -> usize {
        match self {
            Self::Whole(bytes) => bytes.len(),
            Self::Cut(_) | Self::PastLimit(_) => 0,
        }
    }
}

/// The interception's handle into a page's events for response-stage wire
/// bodies: tells whether a non-document request's response should be paused
/// at the response stage (because a waiter, observer or listener matches its
/// URL), and stages a response-stage body under its browser `network_id`.
#[derive(Clone, Default)]
pub(crate) struct PageBodies(Weak<Shared>);

impl PageBodies {
    /// Whether this handle is attached to a live [`PageEvents`].
    pub(crate) fn is_attached(&self) -> bool {
        self.0.strong_count() > 0
    }

    /// Whether a response observer is attached at page open (so CDP `Fetch`
    /// must stay enabled upfront to stage pre-renderer wire bytes; ADRs 0118,
    /// 0119, #1895).
    pub(crate) fn has_response_observers(&self) -> bool {
        self.0
            .upgrade()
            .is_some_and(|shared| lock(&shared.state).observing.is_some())
    }

    /// Whether any armed waiter, response observer or response/finished
    /// listener on the page wants the response body of `url`.
    pub(crate) fn wants_response_body(&self, url: &str) -> bool {
        let Some(shared) = self.0.upgrade() else {
            return false;
        };
        let state = lock(&shared.state);
        if state.observing.as_ref().is_some_and(|observing| {
            observing
                .kept
                .urls
                .iter()
                .any(|pattern| pattern.matches(url))
        }) {
            return true;
        }
        state.listeners.contains_key(&PageEventName::Response)
            || state
                .listeners
                .contains_key(&PageEventName::RequestFinished)
            || state.waiters.iter().any(|waiter| {
                !waiter.answer.is_closed()
                    && waiter
                        .pattern
                        .as_ref()
                        .is_none_or(|pattern| pattern.matches(url))
            })
            || state
                .response_waiters
                .iter()
                .any(|waiter| waiter.matches_open(url))
    }

    /// Stages `body` for the request hop identified by `network_id`.
    pub(crate) fn stage(&self, network_id: String, body: StagedBody) {
        let Some(shared) = self.0.upgrade() else {
            return;
        };
        let weight = body.byte_weight();
        lock(&shared.state).staged.keep(network_id, body, weight);
    }
}

/// Locks `mutex`, panicking and ending its owner if an earlier panic
/// interrupted its state (ADR 0148).
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock()
}

/// What a page's events use of a live Run (ADR 0145): its identity, whose
/// tasks they start, whose clock dates them and whose settings bound the
/// bodies they read, and whose outcome a lost event or a refused request
/// records; its files, which store those bodies; its Secrets, which a
/// request's posted data is masked by; and its trace, which logs refused
/// requests. Cloning it is four reference counts.
#[derive(Clone)]
pub(crate) struct RunPowers {
    pub(crate) identity: RunIdentity,
    pub(crate) files: RunFiles,
    pub(crate) secrets: RunSecrets,
    pub(crate) trace: RunTrace,
    pub(crate) progress: Option<Progress>,
}

/// Optional Session-owned hooks handed to [`PageEvents::start`]: a response
/// observer and the Session's [`TraceCaptureStage`] (`None` when
/// `trace.keep: never`, keeping `Console.enable` and periodic frame capture
/// off with zero commands or allocations; ADR 0140).
#[derive(Default)]
pub(crate) struct PageEventsOptions {
    pub(crate) observer: Option<Observer>,
    pub(crate) trace_capture: Option<TraceCaptureStage>,
}

/// One open page's events and bodies, which its owner holds (ADR 0146);
/// clones share them.
#[derive(Clone)]
pub(crate) struct PageEvents {
    shared: Arc<Shared>,
}

struct Shared {
    /// The Page ID of the request the page serves now, which its events
    /// and errors name (ADR 0146): its request part's one cell, which
    /// [`PageEvents::replace_request`] writes under `state`.
    page_id: watch::Receiver<PageId>,
    driver: PageDriver,
    /// The primitives its events turn on and read bodies by.
    cdp: CdpPage,
    run: RunPowers,
    /// The engine's event stream the page's Session publishes on, which
    /// the page's own events never take.
    events: Events,
    refusals: Refusals,
    /// The Run's `timeout.wait`, on its clock.
    wait: Deadline,
    clock: Clock,
    log: Arc<RequestLog>,
    state: Mutex<State>,
    /// Woken whenever a request ends or the page goes.
    changed: Notify,
    /// Whether its target's events ended: the page left, or its browser's
    /// connection did; its waiters and body reads answer then.
    gone: watch::Sender<bool>,
    /// Whether the page left the engine, closed or with its Run: its
    /// listeners' calls answer then, and a crash leaves them listening.
    closed: watch::Sender<bool>,
    /// Whether a `page.on` asked for `Runtime` and the browser has not
    /// answered yet: the page's calls wait while it is.
    arming: watch::Sender<bool>,
    /// What a `page.on` that needs `Runtime` raises in its place, on a
    /// `stealth` Session's page (#599's Q2).
    runtime_refused: std::sync::OnceLock<CallError>,
    /// Whether its reader fell too far behind its target's events and
    /// stopped while the page was open: its calls on events then raise
    /// `page_events_lost`.
    lost: watch::Sender<bool>,
    /// The main frame's document and the load states it reached.
    document: watch::Sender<Document>,
    /// Whether a Human pause currently holds the page (ADR 0092): model waits
    /// on document load states wait for this to clear before resolving.
    human_paused: watch::Sender<bool>,
    /// Maximum staged wire bytes budget for each request's response observer.
    observer_staged_limit: usize,
    /// Serializes `Page.setInterceptFileChooserDialog` enable/disable toggles
    /// so listener cancel/re-arm races never leave interception in the wrong
    /// browser state.
    file_chooser_ops: AsyncMutex<()>,
    /// Shared Live view screencast frame slot reused by Timeline capture when
    /// a viewer is watching this tab.
    latest_frame: LatestFrame,
}

/// Bounded hand-off from the page's event readers to its single observer task:
/// caps both queued jobs ([`OBSERVER_LIMIT`]) and total staged wire bytes held
/// in flight (`staged_budget`, bounded by `staged_limit`).
struct Observing {
    observer: Observer,
    kept: Kept,
    document_urls: Vec<UrlPattern>,
    sender: mpsc::Sender<ObserveJob>,
    staged_budget: Arc<Semaphore>,
    staged_limit: usize,
    done: watch::Receiver<bool>,
}

/// Task inputs returned alongside [`Observing`] so [`PageEvents::start`] and
/// [`PageEvents::replace_observer`] share one construction path.
struct ObserverTask {
    observer: Observer,
    byte_cap: usize,
    rx: mpsc::Receiver<ObserveJob>,
    done: watch::Sender<bool>,
}

fn build_observing(
    observer: Option<Observer>,
    staged_limit: usize,
) -> (Option<Arc<Observing>>, Option<ObserverTask>) {
    let Some(observer) = observer else {
        return (None, None);
    };
    let kept = observer.kept();
    let document_urls = observer.kept_documents();
    let byte_cap = kept.byte_cap;
    let (tx, rx) = mpsc::channel(OBSERVER_LIMIT);
    let (done_tx, done_rx) = watch::channel(false);
    (
        Some(Arc::new(Observing {
            observer: observer.clone(),
            kept,
            document_urls,
            sender: tx,
            staged_budget: Arc::new(Semaphore::new(staged_limit)),
            staged_limit,
            done: done_rx,
        })),
        Some(ObserverTask {
            observer,
            byte_cap,
            rx,
            done: done_tx,
        }),
    )
}

/// One matching response queued for the page's single observer reader task.
struct ObserveJob {
    request: PageRequest,
    response: PageResponse,
    is_main_frame_document: bool,
    from_the_network: bool,
    received: Option<u64>,
    staged: Option<StagedBody>,
    staged_permit: Option<OwnedSemaphorePermit>,
}

impl Shared {
    /// The Page ID of the request the page serves now.
    fn page_id(&self) -> PageId {
        self.page_id.borrow().clone()
    }

    /// Starts `future` as one of the Run's tasks, in its span.
    fn spawn(&self, future: impl Future<Output = ()> + Send + 'static) {
        self.run.identity.spawn(future);
    }

    /// Records that the Run's driver recorded `error_code`, which no reply
    /// carries.
    fn record_outcome(&self, error_code: &str) {
        record_outcome(&self.run.identity, error_code);
    }
}

/// How many `page.request` bodies a page keeps for `response.body`: the
/// latest, each a handle to its file in the Run's folder; an older one
/// answers `body_unavailable`.
const REQUESTED_LIMIT: usize = 256;

/// How many requests that ended a page keeps, besides its main frame's
/// document's: the latest; an older one's body answers `body_unavailable`.
const ENDED_LIMIT: usize = 1_024;

/// How many bodies its `page.wait_for_request_finished` waiters kept a
/// page keeps for `response.body`: the latest, each a handle to its file in
/// the Run's folder; an older one answers `body_unavailable`.
const KEPT_LIMIT: usize = 256;

/// How many matching responses wait queued for the page's single observer
/// reader task before the event reader applies backpressure (STYLE.md).
const OBSERVER_LIMIT: usize = 256;

/// How many events wait unsent for one `page.on` call, its Client granting
/// too few credits, before the call raises `page_events_lost`.
const LISTENER_LIMIT: usize = 1_024;

/// The most events one `$/events` batch of a `page.on` call carries.
const BATCH_LIMIT: usize = 256;

/// The `tracing` target of the event a body read logs at `debug` once it
/// waits for its response to end (ADR 0132: Experimental): a Client's
/// `$/log` then shows the read in flight, as a page function's console
/// line shows its call.
const BODY_READ_TARGET: &str = "goodfetch::page::body_read";

/// How many open file choosers a page remembers at most for
/// `file_chooser.set_files`.
const FILE_CHOOSER_LIMIT: usize = 64;

/// One file chooser dialog opened by the page (`Page.fileChooserOpened`) and
/// answered by `file_chooser.set_files` (ADR 0085).
#[derive(Clone, Debug)]
pub(crate) struct PendingFileChooser {
    /// Out-of-process frame session that emitted the event, or `None` for the
    /// page's main session.
    pub(crate) session: Option<TargetSession>,
    /// CDP `backendNodeId` of the `<input type="file">` element.
    pub(crate) backend_node_id: Option<i64>,
    /// Whether the file chooser accepts multiple files.
    pub(crate) is_multiple: bool,
}

#[derive(Default)]
struct State {
    /// The calls that listen to each event.
    listeners: BTreeMap<PageEventName, Vec<Listener>>,
    /// Where each event's one encode counts (ADR 0140's E1).
    work: CountedWork,
    /// The number the next listener takes.
    next_listener: u64,
    /// How many lazy domain-arming tasks (`Runtime.enable` or
    /// `Page.setInterceptFileChooserDialog`) are currently in flight.
    arming_count: usize,
    /// When the `Runtime` domain was asked for, in milliseconds since the
    /// epoch: what the browser replays from before is passed over.
    runtime_since: Option<f64>,
    /// Whether `Page.setInterceptFileChooserDialog(enabled: true)` has been
    /// requested for this page while a `file_chooser` listener is active.
    file_chooser_intercepting: bool,
    /// Whether `Page.setInterceptFileChooserDialog(enabled: true)` actually
    /// succeeded on the browser and still needs disabling.
    file_chooser_armed: bool,
    /// Monotonic generation incremented on every file-chooser interception
    /// state toggle so superseded arm/disarm tasks become no-ops.
    file_chooser_generation: u64,
    /// The sequence number for the next `FileChooserId`.
    next_file_chooser: u64,
    /// The latest file choosers opened on this page, keyed by `FileChooserId`.
    file_choosers: Latest<PendingFileChooser, FILE_CHOOSER_LIMIT>,
    /// Whether the page started a download during the current request
    /// (ADR 0143: a page that started a download closes instead of becoming
    /// a Spare page).
    download_started: bool,
    /// The requests, by the browser's ID, each at its latest hop.
    requests: Requests<Tracked, ENDED_LIMIT>,
    /// The URLs of the latest hops a redirect ended, by the engine's ID
    /// for each.
    redirected: Latest<String, ENDED_LIMIT>,
    /// The sessions of the page's out-of-process frames while they live,
    /// with what cancels once each goes.
    frames: Vec<(TargetSession, CancellationToken)>,
    /// The bodies kept for the latest responses a waiter answered, or the
    /// `response_limit_exceeded` a body past the Run's limits raises.
    kept: Latest<Result<BodyHandle, CallError>, KEPT_LIMIT>,
    /// The bodies kept for the latest responses `page.request` answered
    /// from the page's Session, whole or cut.
    requested: Latest<Requested, REQUESTED_LIMIT>,
    /// Wire-byte bodies read at the browser's response stage by interception,
    /// keyed by the browser's `network_id`, bounded by both entry count and
    /// the Run's `network.max_body_size` total byte budget, kept until the
    /// page navigates away, its request is replaced, or the request
    /// fails/persists/evicts (ADRs 0118 and 0119, issue #2919).
    staged: BoundedBytes<StagedBody, ENDED_LIMIT>,
    waiters: Vec<Waiter>,
    /// The `page.wait_for_request` waiters.
    request_waiters: Vec<Armed<PageRequest>>,
    /// The `page.wait_for_response` waiters.
    response_waiters: Vec<Armed<PageExchange>>,
    /// The `page.wait_for_url` waiters.
    url_waiters: Vec<UrlWaiter>,
    /// The main frame's URL.
    url: String,
    /// The requests `networkidle` counts while they are in flight.
    in_flight: InFlight,
    /// The sockets the page opened, by the browser's ID.
    sockets: BTreeMap<String, String>,
    /// The browser's ID of the request of the main frame's document last
    /// judged for its Block cause: by the call that waited for its
    /// navigation, or else by the page's next call.
    judged: Option<String>,
    /// Active Human pauses holding this page: while non-zero, page events and
    /// waiters are withheld from Clients acting for a model (ADR 0092).
    human_pause_depth: usize,
    /// Events withheld from model Clients during the current Human pause.
    withheld_from_models: u64,
    /// The response observer registered for the current request, if any;
    /// cleared on release and replaced on Spare-page reuse (ADR 0143).
    observing: Option<Arc<Observing>>,
}

/// One request, at its latest hop.
struct Tracked {
    request: PageRequest,
    /// Whether this request is a navigation on the page's main frame (not a
    /// subresource or subframe).
    is_main_frame_document: bool,
    /// HTTP redirect hops that led to this request, copied onto its final
    /// `PageResponse::redirect_chain` when its response arrives (ADR 0118).
    redirect_hops: Vec<ResponseRedirect>,
    /// The session its events came on: an out-of-process frame's, where
    /// the browser holds its body; none for the page's own.
    session: Option<TargetSession>,
    response: Option<PageResponse>,
    /// When the request was sent, on the Run's monotonic clock (for Timeline
    /// and HAR duration accounting).
    started_at: tokio::time::Instant,
    /// When its response arrived, on the Run's clock.
    answered_at: Option<SystemTime>,
    /// The bytes of its body that arrived, decoded.
    received: u64,
    /// Whether the response came from the network rather than a cache or
    /// service worker.
    from_the_network: bool,
    /// Whether Fetch gating was expected when this hop started, snapshotted so
    /// in-flight requests are neither missed on detach nor falsely flagged on
    /// later attach.
    fetch_expected: bool,
    ended: Option<Ended>,
}

/// The body of a response `page.request` answered, as it kept it.
#[derive(Clone)]
pub(crate) enum Requested {
    /// Whole, in the Run's folder.
    Whole(BodyHandle),
    /// Broken off after `received` bytes of the `expected`, from `url`.
    Cut {
        url: String,
        received: u64,
        expected: Option<u64>,
    },
}

/// How a request ended.
#[derive(Clone)]
enum Ended {
    Finished,
    Cut,
    Failed(NetError),
}

/// A `page.wait_for_request_finished` call's waiter.
struct Waiter {
    pattern: Option<UrlPattern>,
    /// The form of the waiting call's Client, whose spelling its errors
    /// take.
    form: Form,
    /// Whether the waiting Client acts for a model (ADR 0092).
    for_model: bool,
    answer: oneshot::Sender<Result<PageExchange, CallError>>,
}

/// One `page.on` call's listener, as the page's state holds it: the queue
/// its events wait in for the call to send them.
struct Listener {
    id: u64,
    /// Whether the listening Client acts for a model (ADR 0092).
    for_model: bool,
    queue: mpsc::Sender<Published>,
    /// Told when its queue was full and it was removed: its call raises
    /// `page_events_lost`.
    overflowed: Option<oneshot::Sender<()>>,
}

/// Keeps a page's events withheld from Clients acting for a model while a
/// Human pause holds that page (ADR 0092). Dropping it releases the hold.
pub(crate) struct HumanPauseEventHold {
    shared: Arc<Shared>,
    released: bool,
}

impl HumanPauseEventHold {
    /// Releases the hold and returns how many page events were withheld from
    /// model Clients during the pause.
    pub(crate) fn finish(mut self) -> u64 {
        self.released = true;
        release_human_pause_hold(&self.shared)
    }
}

impl Drop for HumanPauseEventHold {
    fn drop(&mut self) {
        if !self.released {
            let _ = release_human_pause_hold(&self.shared);
        }
    }
}

fn release_human_pause_hold(shared: &Shared) -> u64 {
    let Some(mut state) = shared.state.lock_on_drop() else {
        return 0;
    };
    state.human_pause_depth = state.human_pause_depth.saturating_sub(1);
    let withheld = state.withheld_from_models;
    if state.human_pause_depth == 0 {
        state.withheld_from_models = 0;
        shared.human_paused.send_replace(false);
        document::answer_url_waiters(
            &mut state,
            document::UrlReached::Committed(shared.document.borrow().generation()),
        );
    }
    withheld
}

/// A listener, which listens until dropped.
pub(crate) struct Listening {
    shared: Arc<Shared>,
    event: PageEventName,
    id: u64,
    /// Its events, until the page goes or its queue overflowed.
    events: mpsc::Receiver<Published>,
    overflowed: oneshot::Receiver<()>,
    /// The browser's answer to `Runtime.enable`, when this listener asked
    /// for it.
    armed: Option<oneshot::Receiver<Result<(), CallError>>>,
}

impl Drop for Listening {
    fn drop(&mut self) {
        let disarm = {
            let Some(mut state) = self.shared.state.lock_on_drop() else {
                return;
            };
            let mut became_empty = false;
            if let Some(listeners) = state.listeners.get_mut(&self.event) {
                listeners.retain(|listener| listener.id != self.id);
                if listeners.is_empty() {
                    state.listeners.remove(&self.event);
                    became_empty = true;
                }
            }
            if self.event == PageEventName::FileChooser
                && became_empty
                && state.file_chooser_intercepting
                && !*self.shared.closed.borrow()
            {
                state.file_chooser_intercepting = false;
                state.file_chooser_generation += 1;
                state.arming_count += 1;
                self.shared.arming.send_replace(true);
                Some(state.file_chooser_generation)
            } else {
                None
            }
        };
        if let Some(generation) = disarm {
            disarm_file_chooser(&self.shared, generation);
        }
    }
}

impl Listening {
    /// Sends its events on `stream`, its call's, until the page goes, once
    /// the `Runtime` it asked for, if any, is on.
    ///
    /// # Errors
    ///
    /// The code of the page's failure when the browser refused `Runtime`,
    /// and `page_events_lost` once the page's reader lost its events or the
    /// call's Client took too few of them.
    pub(crate) async fn serve(mut self, stream: &CallStream) -> Result<(), CallError> {
        if let Some(armed) = self.armed.take() {
            // None only as the Run stops, which stops this call too.
            armed.await.unwrap_or(Ok(()))?;
        }
        let mut position = 0;
        while let Some(first) = self.events.recv().await {
            let credits = stream.spend(BATCH_LIMIT).await;
            let mut batch = vec![first];
            while batch.len() < credits
                && let Ok(next) = self.events.try_recv()
            {
                batch.push(next);
            }
            stream.refund(credits - batch.len());
            let events = batch
                .into_iter()
                .map(|(event, data)| {
                    position += 1;
                    Envelope {
                        position: Position(position),
                        event: event.name,
                        data,
                        dropped: 0,
                    }
                })
                .collect();
            if !send_events(stream, events).await {
                return Ok(());
            }
        }
        if self.overflowed.try_recv().is_ok() {
            return Err(listener_fell_behind(&self.shared.page_id(), self.event));
        }
        if *self.shared.lost.borrow() {
            return Err(events_lost(&self.shared.page_id()));
        }
        Ok(())
    }
}

/// Turns `Runtime` on, on the page and then its out-of-process frames, as a
/// task of the Run's, so a `page.on` cancelled meanwhile neither leaves it off
/// nor keeps the page's calls waiting: the answer goes to the call that asked,
/// if it is still there, and the page's calls wait no more.
/// Ends one in-flight lazy arming task, clearing `shared.arming` only when no
/// other arming task remains active.
struct ArmingEnds(Arc<Shared>);

impl Drop for ArmingEnds {
    fn drop(&mut self) {
        let Some(mut state) = self.0.state.lock_on_drop() else {
            return;
        };
        state.arming_count = state.arming_count.saturating_sub(1);
        if state.arming_count == 0 {
            self.0.arming.send_replace(false);
        }
    }
}

fn arm_runtime(shared: &Arc<Shared>) -> oneshot::Receiver<Result<(), CallError>> {
    let (answer, answered) = oneshot::channel();
    let ending = ArmingEnds(Arc::clone(shared));
    let stopping = shared.run.identity.owner().child_token();
    shared.spawn(async move {
        let enabled = tokio::select! {
            biased;
            () = stopping.cancelled() => {
                drop(ending);
                return;
            }
            enabled = async {
                let shared = &ending.0;
                let enabled = shared.cdp.follow_console_opening().await;
                if enabled.is_ok() {
                    enable_runtime_on_frames(shared).await;
                }
                enabled
            } => enabled,
        };
        drop(ending);
        let _ = answer.send(enabled);
    });
    answered
}

/// Turns `Page.setInterceptFileChooserDialog` on, on the page and every
/// attached out-of-process frame, as a task of the Run's so a subsequent click
/// waits behind `shared.arming` until Chromium intercepts the chooser dialog
/// (ADR 0085).
fn arm_file_chooser(
    shared: &Arc<Shared>,
    generation: u64,
) -> oneshot::Receiver<Result<(), CallError>> {
    let (answer, answered) = oneshot::channel();
    let ending = ArmingEnds(Arc::clone(shared));
    let stopping = shared.run.identity.owner().child_token();
    shared.spawn(async move {
        let enabled = tokio::select! {
            biased;
            () = stopping.cancelled() => {
                drop(ending);
                return;
            }
            enabled = async {
                let shared = &ending.0;
                let _op = shared.file_chooser_ops.lock().await;
                let still_wanted = {
                    let state = lock(&shared.state);
                    state.file_chooser_generation == generation && state.file_chooser_intercepting
                };
                if !still_wanted {
                    return Ok(());
                }
                let enabled = shared.cdp.intercept_file_chooser_opening(true).await;
                if enabled.is_ok() {
                    if let Some(mut state) = shared.state.lock_if_live() {
                        state.file_chooser_armed = true;
                    }
                    enable_file_chooser_on_frames(shared).await;
                } else if let Some(mut state) = shared.state.lock_if_live()
                    && state.file_chooser_generation == generation
                {
                    state.file_chooser_intercepting = false;
                }
                enabled
            } => enabled,
        };
        drop(ending);
        let _ = answer.send(enabled);
    });
    answered
}

/// Turns `Page.setInterceptFileChooserDialog` off on the page and every
/// attached out-of-process frame once the last `page.on("file_chooser")`
/// listener drops (ADR 0085).
fn disarm_file_chooser(shared: &Arc<Shared>, generation: u64) {
    let ending = ArmingEnds(Arc::clone(shared));
    let stopping = shared.run.identity.owner().child_token();
    shared.spawn(async move {
        tokio::select! {
            biased;
            () = stopping.cancelled() => {}
            () = async {
                let shared = &ending.0;
                let _op = shared.file_chooser_ops.lock().await;
                let frames: Vec<TargetSession> = {
                    let Some(mut state) = shared.state.lock_if_live() else {
                        return;
                    };
                    if state.file_chooser_generation != generation
                        || state.file_chooser_intercepting
                        || !state.file_chooser_armed
                    {
                        return;
                    }
                    state.file_chooser_armed = false;
                    state.frames.retain(|(_, gone)| !gone.is_cancelled());
                    state
                        .frames
                        .iter()
                        .map(|(session, _)| session.clone())
                        .collect()
                };
                let _ = shared.cdp.stop_file_chooser().await;
                for session in &frames {
                    let _ = shared.cdp.intercept_frame_file_chooser(session, false).await;
                }
            } => {}
        }
        drop(ending);
    });
}

async fn enable_file_chooser_on_frames(shared: &Shared) {
    let frames: Vec<TargetSession> = {
        let mut state = lock(&shared.state);
        state.frames.retain(|(_, gone)| !gone.is_cancelled());
        state
            .frames
            .iter()
            .map(|(session, _)| session.clone())
            .collect()
    };
    for session in frames {
        if let Err(error) = shared
            .cdp
            .intercept_frame_file_chooser_opening(&session, true)
            .await
        {
            tracing::debug!(%error, "an out-of-process frame went before file chooser interception enabled");
        }
    }
}

/// Turns `Runtime` on in each of the page's out-of-process frames, once a
/// call listens to `console` or `page_error`; a frame gone meanwhile has
/// nothing more to report, and one that does not answer holds the page's
/// calls no longer than a command of the page's opening.
async fn enable_runtime_on_frames(shared: &Shared) {
    let frames: Vec<TargetSession> = {
        let mut state = lock(&shared.state);
        state.frames.retain(|(_, gone)| !gone.is_cancelled());
        state
            .frames
            .iter()
            .map(|(session, _)| session.clone())
            .collect()
    };
    for session in frames {
        if let Err(error) = shared.cdp.follow_frame_console_opening(&session).await {
            tracing::debug!(%error, "an out-of-process frame went before its console was read");
        }
    }
}

impl PageEvents {
    /// Shared latest-frame slot fed by Live view screencast frames for this
    /// page so Timeline capture reuses them when watched.
    pub(crate) fn latest_frame(&self) -> LatestFrame {
        self.shared.latest_frame.clone()
    }

    /// Last known URL of the page's main frame, read purely from in-memory
    /// state with zero CDP commands.
    pub(crate) fn current_url(&self) -> Option<String> {
        let url = lock(&self.shared.state).url.clone();
        (!url.is_empty()).then_some(url)
    }

    /// Returns a weak handle for the page's interception to check whether a
    /// request's response body is wanted and to stage wire bytes read at the
    /// response stage.
    pub(crate) fn bodies(&self) -> PageBodies {
        PageBodies(Arc::downgrade(&self.shared))
    }

    /// Starts reading the events of the page whose request's Page ID
    /// `page_id` holds, which `driver` drives for `run`, from now,
    /// publishing on `events`; its waiters wait at most `wait`, and each
    /// response `observer` keeps is passed to it.
    pub(crate) fn start(
        page_id: watch::Receiver<PageId>,
        driver: PageDriver,
        run: RunPowers,
        events: Events,
        refusals: Refusals,
        wait: Deadline,
        options: PageEventsOptions,
    ) -> Self {
        let PageEventsOptions {
            observer,
            trace_capture,
        } = options;
        let cdp = CdpPage::of(&driver);
        let followed = cdp.followed_events();
        let state_owner = run.identity.owner().state_owner();
        let staged_byte_limit =
            usize::try_from(Limits::of_run(run.identity.settings()).max_body_size)
                .unwrap_or(usize::MAX);
        let observer_staged_limit = staged_byte_limit.min(u32::MAX as usize);
        let (observing, observer_task) = build_observing(observer, observer_staged_limit);
        let latest_frame = if trace_capture.is_some() {
            LatestFrame::new(run.identity.clock(), run.trace.clone())
        } else {
            LatestFrame::disabled()
        };
        let shared = Arc::new(Shared {
            page_id,
            cdp,
            driver,
            events,
            refusals,
            wait,
            clock: run.identity.clock(),
            log: Arc::new(RequestLog::new(&run.trace)),
            state: Mutex::owned(
                State {
                    url: "about:blank".to_owned(),
                    work: run.identity.metrics().counted_work().clone(),
                    staged: BoundedBytes::new(staged_byte_limit),
                    observing,
                    ..State::default()
                },
                state_owner,
            ),
            changed: Notify::new(),
            gone: watch::Sender::new(false),
            closed: watch::Sender::new(false),
            arming: watch::Sender::new(false),
            runtime_refused: std::sync::OnceLock::new(),
            lost: watch::Sender::new(false),
            document: watch::Sender::new(Document::blank()),
            human_paused: watch::Sender::new(false),
            observer_staged_limit,
            file_chooser_ops: AsyncMutex::owned((), run.identity.owner().state_owner()),
            latest_frame,
            run,
        });
        if let Some(task) = observer_task {
            shared.spawn(run_observer(Arc::clone(&shared), task));
        }
        shared.spawn(read(followed, Arc::clone(&shared), trace_capture));
        shared.spawn(document::watch_idle(Arc::clone(&shared)));
        Self { shared }
    }

    /// Refcounts an external attachment (`page.lend` or `page.new_cdp_session`)
    /// so requests bypassing Fetch gating while attached appear on the
    /// Timeline as `ungated` (ADR 0089, zero `Fetch` messages) and clear on
    /// detach.
    pub(crate) fn expect_fetch_guard(&self) -> FetchExpectedGuard {
        self.shared.refusals.expect_fetch_guard()
    }

    /// What the page's events do with each of its out-of-process frames and
    /// dedicated workers, which `page_children::follow` hands over: each
    /// child's network is read from before it runs, so its requests count in
    /// the page's `networkidle`, reach its waiters and events, and carry
    /// interception refusals into the Run trace (`page.request_failed`),
    /// their bodies read on the child's session, and a document request the
    /// page started ends when the frame finishes it, on the frame's own
    /// session; an out-of-process frame's console and uncaught exceptions
    /// too, once a call listens to them.
    pub(crate) fn frames(&self) -> OnChild {
        let shared = Arc::clone(&self.shared);
        Arc::new(move |child: &Child| {
            let shared = Arc::clone(&shared);
            let (kind, session, gone) = (child.kind, child.session.clone(), child.gone.clone());
            Box::pin(async move {
                let events = shared.cdp.frame_events(&session);
                // Listed before its console is asked for, so a call that
                // listens from now turns it on here, or finds it on.
                let (console, file_chooser) = if kind == ChildKind::Frame {
                    let mut state = lock(&shared.state);
                    state.frames.retain(|(_, gone)| !gone.is_cancelled());
                    state.frames.push((session.clone(), gone.clone()));
                    (
                        state.runtime_since.is_some(),
                        state.file_chooser_intercepting,
                    )
                } else {
                    (false, false)
                };
                match shared.cdp.follow_frame_network(&session).await {
                    Ok(()) => {
                        if console
                            && let Err(failure) = shared.cdp.follow_frame_console(&session).await
                        {
                            tracing::debug!(%failure, "an out-of-process frame went before its console was read");
                        }
                        if file_chooser
                            && let Err(failure) = shared
                                .cdp
                                .intercept_frame_file_chooser(&session, true)
                                .await
                        {
                            tracing::debug!(%failure, "an out-of-process frame went before file chooser interception enabled");
                        }
                        shared.spawn(read_frame(events, gone, session, Arc::clone(&shared)));
                    }
                    Err(failure) => {
                        tracing::debug!(%failure, ?kind, "a page child went before its network was read");
                    }
                }
                true
            })
        })
    }

    /// Marks the document whose request's hop the engine names
    /// `request_id` as judged, by the call that waited for its navigation.
    pub(crate) fn judged(&self, request_id: &str) {
        lock(&self.shared.state).judged = Some(browser_id(request_id).to_owned());
    }

    /// When the response to the request's hop `request_id` arrived, on the
    /// Run's clock, once it did.
    pub(crate) fn answered_at(&self, request_id: &str) -> Option<SystemTime> {
        lock(&self.shared.state)
            .requests
            .get(browser_id(request_id))
            .and_then(|tracked| tracked.answered_at)
    }

    /// The loader ID of the document the main frame committed last, if any
    /// (zero locks or CDP calls via the document watch channel).
    pub(crate) fn document_loader(&self) -> Option<String> {
        self.shared.document.borrow().loader().cloned()
    }

    /// The load of the document the main frame committed last, its
    /// response and when it arrived, judged or not; none for the page's
    /// first, blank document, or before its response arrived.
    pub(crate) fn document(&self) -> Option<(String, PageResponse, SystemTime)> {
        let loader = self.shared.document.borrow().loader()?.clone();
        let state = lock(&self.shared.state);
        let tracked = state.requests.get(&loader)?;
        let (response, received) = tracked.response.clone().zip(tracked.answered_at)?;
        drop(state);
        Some((loader, response, received))
    }

    /// The response of the document the main frame committed last, when it
    /// arrived, and the URL its navigation was first sent to, before any
    /// redirect, unless it was judged already, as a navigation no call
    /// waited for leaves it: it is judged from now. None for the page's
    /// first, blank document.
    pub(crate) fn take_unjudged(&self) -> Option<(PageResponse, SystemTime, String)> {
        let loader = self.shared.document.borrow().loader()?.clone();
        let mut state = lock(&self.shared.state);
        if state.judged.as_ref() == Some(&loader) {
            return None;
        }
        let tracked = state.requests.get(&loader)?;
        let (response, received) = tracked.response.clone().zip(tracked.answered_at)?;
        let requested = tracked
            .request
            .redirect_chain
            .first()
            .unwrap_or(&tracked.request.url)
            .clone();
        state.judged = Some(loader);
        Some((response, received, requested))
    }

    /// Has each later `page.on` that needs `Runtime` raise `refused` in
    /// place of turning it on; a page's first refusal stands.
    pub(crate) fn refuse_runtime(&self, refused: CallError) {
        let _ = self.shared.runtime_refused.set(refused);
    }

    /// Arms a listener for `event` now: the event is published while it
    /// listens, unless `for_model` and a Human pause holds the page (ADR 0092).
    /// When the event needs `Runtime` and no listener asked for it yet, it is
    /// asked for now, which the Run's clock dates, unless the page refuses it:
    /// the listener then raises its refusal.
    pub(crate) fn listen(&self, event: PageEventName, for_model: bool) -> Listening {
        let (queue, events) = mpsc::channel(LISTENER_LIMIT);
        let (overflowed, overflow) = oneshot::channel();
        let needs_runtime = matches!(event, PageEventName::Console | PageEventName::PageError);
        if let Some(refused) = self.shared.runtime_refused.get().filter(|_| needs_runtime) {
            // Nothing listens, and `Runtime` stays off: the call raises it.
            let (answer, armed) = oneshot::channel();
            let _ = answer.send(Err(refused.clone()));
            return Listening {
                shared: Arc::clone(&self.shared),
                event,
                id: u64::MAX,
                events,
                overflowed: overflow,
                armed: Some(armed),
            };
        }
        let mut state = lock(&self.shared.state);
        let id = state.next_listener;
        state.next_listener += 1;
        // A page that went arms nothing: the call answers at once.
        let open = !*self.shared.closed.borrow();
        if open {
            state.listeners.entry(event).or_default().push(Listener {
                id,
                for_model,
                queue,
                overflowed: Some(overflowed),
            });
        }
        let runtime = open && needs_runtime && state.runtime_since.is_none();
        if runtime {
            state.runtime_since = Some(millis_since_epoch(self.shared.clock.wall()));
            state.arming_count += 1;
            self.shared.arming.send_replace(true);
        }
        let file_chooser_gen =
            if open && event == PageEventName::FileChooser && !state.file_chooser_intercepting {
                state.file_chooser_intercepting = true;
                state.file_chooser_generation += 1;
                state.arming_count += 1;
                self.shared.arming.send_replace(true);
                Some(state.file_chooser_generation)
            } else {
                None
            };
        drop(state);
        let armed = if runtime {
            Some(arm_runtime(&self.shared))
        } else {
            file_chooser_gen.map(|generation| arm_file_chooser(&self.shared, generation))
        };
        Listening {
            shared: Arc::clone(&self.shared),
            event,
            id,
            events,
            overflowed: overflow,
            armed,
        }
    }

    /// Marks the page as held in a Human pause so its events are withheld from
    /// Clients acting for a model until the returned hold finishes or drops
    /// (ADR 0092).
    pub(crate) fn hold_for_human_pause(&self) -> HumanPauseEventHold {
        let mut state = lock(&self.shared.state);
        if state.human_pause_depth == 0 {
            state.withheld_from_models = 0;
            self.shared.human_paused.send_replace(true);
        }
        state.human_pause_depth += 1;
        drop(state);
        HumanPauseEventHold {
            shared: Arc::clone(&self.shared),
            released: false,
        }
    }

    /// Sends `event`, the page's `page.crash` or `page.close`, to each call
    /// that listens to `name`.
    pub(crate) fn publish_end(&self, name: PageEventName, event: &'static Event) {
        let mut state = lock(&self.shared.state);
        emit_with(&mut state, name, event, || PageFired {
            page_id: self.shared.page_id(),
        });
    }

    /// Builds and sends `event` with `build`, an event of the page the engine
    /// itself sees, such as `page.popup`, to each call that listens to `name`;
    /// skips building when no listener is armed (ADR 0140's
    /// `C1.page_events_no_listener`).
    pub(crate) fn publish<T: serde::Serialize>(
        &self,
        name: PageEventName,
        event: &'static Event,
        build: impl FnOnce() -> T,
    ) {
        emit_with(&mut lock(&self.shared.state), name, event, build);
    }

    /// The engine's event stream the page publishes on.
    pub(crate) fn stream(&self) -> &Events {
        &self.shared.events
    }

    /// The page went: every listener's call answers once it sent the
    /// events it holds, and every waiter's call answers.
    pub(crate) fn close(&self) {
        // Closed first, so a listener armed from now arms nothing.
        self.shared.closed.send_replace(true);
        answer_every_waiter(&self.shared);
    }

    /// The page's request part was replaced: it serves the request `next`
    /// now (ADR 0146), which `page_id`, the part's one cell, takes under
    /// the page's state, so no listener of the earlier request's calls
    /// hears an event naming `next`. Its events name `next` from now; each
    /// listener of the earlier request's calls answers once it sent the
    /// events it holds; each of its waits raises `closed`, as at a close,
    /// and the bodies it kept go; and the mark that `Runtime` was asked for
    /// goes with them, so a console call or exception from before the next
    /// `page.on` that asks for it again is not passed on. `Runtime` stays
    /// on in the browser until #2182's release turns it off.
    pub(crate) fn replace_request(&self, page_id: &watch::Sender<PageId>, next: PageId) {
        let mut state = lock(&self.shared.state);
        state.listeners.clear();
        state.waiters.clear();
        state.request_waiters.clear();
        state.response_waiters.clear();
        state.url_waiters.clear();
        state.file_choosers = Latest::default();
        state.kept = Latest::default();
        state.requested = Latest::default();
        state.staged.clear();
        state.runtime_since = None;
        state.download_started = false;
        page_id.send_replace(next);
    }

    /// Clears the earlier request's listeners, waiters, kept/staged bodies,
    /// response observer, and download flag on release into `Spare`, leaving
    /// `runtime_since` intact for [`Self::disable_runtime_for_release`]
    /// (ADR 0143).
    pub(crate) fn clear_for_release(&self) {
        let mut state = lock(&self.shared.state);
        state.listeners.clear();
        state.waiters.clear();
        state.request_waiters.clear();
        state.response_waiters.clear();
        state.url_waiters.clear();
        state.file_choosers = Latest::default();
        state.kept = Latest::default();
        state.requested = Latest::default();
        state.staged.clear();
        state.download_started = false;
        let _ = state.observing.take();
    }

    /// Detaches the active response observer (if any) and waits for its task to
    /// finish delivering every already-queued response before the page closes
    /// or releases into `Spare`. Zero cost when no observer is attached.
    pub(crate) async fn flush_observer(&self) {
        let Some(observing) = lock(&self.shared.state).observing.take() else {
            return;
        };
        let mut done = observing.done.clone();
        drop(observing);
        let _ = done.wait_for(|finished| *finished).await;
    }

    /// Returns a clone of the active response observer, if any.
    pub(crate) fn observer(&self) -> Option<Observer> {
        lock(&self.shared.state)
            .observing
            .as_ref()
            .map(|observing| observing.observer.clone())
    }

    /// Replaces the page's response observer for a reused Spare page's next
    /// request (ADR 0143).
    pub(crate) fn replace_observer(&self, observer: Option<Observer>) {
        let (next, task) = build_observing(observer, self.shared.observer_staged_limit);
        let _ = std::mem::replace(&mut lock(&self.shared.state).observing, next);
        if let Some(task) = task {
            self.shared
                .spawn(run_observer(Arc::clone(&self.shared), task));
        }
    }

    /// The browser's ID of `request_id` (matching the main frame document's
    /// loader ID).
    pub(crate) fn loader_of(request_id: &str) -> &str {
        browser_id(request_id)
    }

    /// Waits until the main frame commits a document whose loader differs from
    /// `after_loader` and reaches `state`, answering `(loader, response,
    /// received)`. Returns `None` if the page's event stream closes first.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting with no side effects.
    pub(crate) async fn wait_for_new_document(
        &self,
        after_loader: &str,
        state: goodfetch_protocol::page::waits::LoadState,
    ) -> Option<(String, PageResponse, SystemTime)> {
        let mut doc = self.shared.document.subscribe();
        loop {
            let reached = {
                let current = doc.borrow_and_update();
                current
                    .loader()
                    .filter(|loader| loader.as_str() != after_loader)
                    .filter(|_| current.reached(state))
                    .cloned()
            };
            if let Some(loader) = reached {
                let response = {
                    let guard = lock(&self.shared.state);
                    guard
                        .requests
                        .get(&loader)
                        .and_then(|tracked| tracked.response.clone().zip(tracked.answered_at))
                };
                if let Some((response, received)) = response {
                    return Some((loader, response, received));
                }
            }
            if doc.changed().await.is_err() {
                return None;
            }
        }
    }

    /// Snapshots the current main-frame document generation so a later
    /// [`Self::wait_for_document_change_since`] catches any commit that
    /// occurred in between (ADR 0143).
    pub(crate) fn document_generation(&self) -> u64 {
        self.shared.document.borrow().generation()
    }

    /// Waits until the main frame commits a new document past `baseline`
    /// (used by a live Spare page watcher to catch non-Fetch
    /// self-navigations, ADR 0143).
    pub(crate) async fn wait_for_document_change_since(&self, baseline: u64) {
        let mut doc = self.shared.document.subscribe();
        let _ = doc.wait_for(|d| d.generation() > baseline).await;
    }

    /// Whether a download began during the current request (ADR 0143).
    pub(crate) fn started_download(&self) -> bool {
        lock(&self.shared.state).download_started
    }

    /// Looks up a previously opened file chooser by its [`FileChooserId`]
    /// without consuming it (used for upfront validation before staging files).
    pub(crate) fn file_chooser(&self, id: &FileChooserId) -> Option<PendingFileChooser> {
        lock(&self.shared.state).file_choosers.get(&id.0).cloned()
    }

    /// Consumes a pending file chooser by its [`FileChooserId`] so each handle
    /// can be answered at most once.
    pub(crate) fn take_file_chooser(&self, id: &FileChooserId) -> Option<PendingFileChooser> {
        lock(&self.shared.state).file_choosers.remove(&id.0)
    }

    /// Disables `Runtime` (and file chooser interception) on the page and
    /// every attached out-of-process frame if a `page.on` listener enabled
    /// them during this request, after waiting for any in-flight arming to
    /// finish (owner decision 2026-11-10; #2182).
    /// Returns `true` when neither was enabled or every disable succeeded,
    /// and `false` if any disable failed so the page closes.
    pub(crate) async fn disable_runtime_for_release(&self) -> bool {
        if let Some(arming) = self.arming() {
            arming.await;
        }
        let (disable_runtime, disable_chooser, frames): (bool, bool, Vec<TargetSession>) = {
            let mut state = lock(&self.shared.state);
            let runtime = state.runtime_since.take().is_some();
            let chooser = std::mem::take(&mut state.file_chooser_intercepting)
                | std::mem::take(&mut state.file_chooser_armed);
            if !runtime && !chooser {
                return true;
            }
            state.frames.retain(|(_, gone)| !gone.is_cancelled());
            let frames = state
                .frames
                .iter()
                .map(|(session, _)| session.clone())
                .collect();
            (runtime, chooser, frames)
        };
        if disable_runtime {
            if self.shared.cdp.stop_console().await.is_err() {
                return false;
            }
            for session in &frames {
                if self.shared.cdp.stop_frame_console(session).await.is_err() {
                    return false;
                }
            }
        }
        if disable_chooser {
            if self.shared.cdp.stop_file_chooser().await.is_err() {
                return false;
            }
            for session in &frames {
                if self
                    .shared
                    .cdp
                    .intercept_frame_file_chooser(session, false)
                    .await
                    .is_err()
                {
                    return false;
                }
            }
        }
        true
    }

    /// The wait until no `page.on` of the page sent before now is still
    /// turning `Runtime` on; none while none is.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future gives up the wait.
    pub(crate) fn arming(&self) -> Option<impl Future<Output = ()> + Send + use<>> {
        let mut arming = self.shared.arming.subscribe();
        let on = *arming.borrow_and_update();
        on.then_some(async move {
            let _ = arming.wait_for(|arming| !*arming).await;
        })
    }

    /// Arms a waiter for the next request whose URL `pattern` matches, any
    /// when none, to finish; it answers the request and its response,
    /// whose body it kept, unless `deadline` passes first;
    /// its errors are spelled in `form`.
    pub(crate) fn wait_for_request_finished(
        &self,
        pattern: Option<UrlPattern>,
        form: Form,
        deadline: WaitDeadline,
        for_model: bool,
    ) -> impl Future<Output = Result<PageExchange, CallError>> + use<> {
        let (answer, answered) = oneshot::channel();
        let mut state = lock(&self.shared.state);
        // Those whose call went go now, not at the next finished request.
        state.waiters.retain(|waiter| !waiter.answer.is_closed());
        state.waiters.push(Waiter {
            pattern,
            form,
            for_model,
            answer,
        });
        drop(state);
        let shared = Arc::clone(&self.shared);
        async move {
            match deadline
                .within(WaitedFor::FINISHED_REQUEST, answered)
                .await?
            {
                Ok(answer) => answer,
                Err(_) => Err(gone(&shared)),
            }
        }
    }

    /// Keeps `body`, the body of the response `page.request` answered from
    /// the page's Session to the request `request_id`, for
    /// [`body`](Self::body).
    pub(crate) fn keep_requested(&self, request_id: String, body: Requested) {
        lock(&self.shared.state).requested.keep(request_id, body);
    }

    /// Records a navigation document's `document.characterSet` on the tracked
    /// request `request_id` and updates any already-kept [`BodyHandle`] in
    /// place without re-reading disk (ADR 0119).
    pub(crate) fn record_document_encoding(&self, request_id: &str, encoding: &str) {
        let mut state = lock(&self.shared.state);
        if let Some(tracked) = state
            .requests
            .get_mut(browser_id(request_id))
            .filter(|tracked| tracked.request.request_id == request_id)
            && let Some(response) = &mut tracked.response
        {
            response.encoding = Some(encoding.to_owned());
        }
        if let Some(canonical) = canonical_encoding(encoding)
            && let Some(Ok(handle)) = state.kept.get_mut(request_id)
        {
            canonical.clone_into(&mut handle.encoding);
        }
    }

    /// The body the page keeps for the request `request_id`, a file in the
    /// Run's folder that reading needs no browser for: one a waiter or
    /// `page.request` kept, or the error it keeps instead.
    pub(crate) fn kept(&self, request_id: &str) -> Option<Result<BodyHandle, CallError>> {
        kept_in(&lock(&self.shared.state), request_id)
    }

    /// The body of the response to the request `request_id`, once it
    /// ended, as a page body's handle, unless `deadline` passes first.
    ///
    /// # Errors
    ///
    /// `body_unavailable` when the browser no longer holds it, or the page
    /// never sent the request, its fix spelled in `form`,
    /// `response_truncated` when it broke off, and `deadline_exceeded` when
    /// it had not ended by the deadline.
    pub(crate) async fn body(
        &self,
        request_id: &str,
        form: Form,
        deadline: WaitDeadline,
    ) -> Result<BodyHandle, CallError> {
        deadline
            .within(WaitedFor::RESPONSE_BODY, self.ended_body(request_id, form))
            .await?
    }

    /// The decoded response body of `request_id` as UTF-8 (lossy) from either
    /// staged wire bytes or `Network.getResponseBody`, without counting an
    /// observer read. Returns `None` when the browser no longer holds the body
    /// or the answer exceeded one CDP message.
    pub(crate) async fn response_body_text(&self, request_id: &str) -> Option<String> {
        let staged = lock(&self.shared.state)
            .staged
            .get(browser_id(request_id))
            .cloned();
        let bytes = match staged {
            Some(StagedBody::Whole(bytes)) => bytes.to_vec(),
            Some(StagedBody::PastLimit(_) | StagedBody::Cut(_)) => return None,
            None => body_bytes(&self.shared, request_id, None).await.ok()??,
        };
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// The body of the response to the request `request_id`, once it
    /// ended, as [`body`](Self::body) answers it, with no deadline.
    async fn ended_body(&self, request_id: &str, form: Form) -> Result<BodyHandle, CallError> {
        struct EndedRequest {
            url: String,
            ended: Ended,
            received: u64,
            expected: Option<u64>,
            document_encoding: Option<String>,
            content_type: Option<String>,
        }

        let shared = &self.shared;
        let mut waits = false;
        let finished = loop {
            let changed = shared.changed.notified();
            {
                let state = lock(&shared.state);
                if let Some(kept) = kept_in(&state, request_id) {
                    return kept;
                }
                if let Some(url) = state.redirected.get(request_id) {
                    return Err(redirect_has_no_body(url, request_id));
                }
                let Some(tracked) = state
                    .requests
                    .get(browser_id(request_id))
                    .filter(|tracked| tracked.request.request_id == request_id)
                else {
                    return Err(unavailable("", request_id, form));
                };
                if let Some(ended) = &tracked.ended {
                    let response = tracked.response.as_ref();
                    break EndedRequest {
                        url: tracked.request.url.clone(),
                        ended: ended.clone(),
                        received: tracked.received,
                        expected: response.and_then(|resp| declared_length(&resp.headers)),
                        document_encoding: response.and_then(|resp| resp.encoding.clone()),
                        content_type: response
                            .and_then(|resp| resp.headers.get("content-type").cloned()),
                    };
                }
            }
            if *shared.gone.borrow() {
                return Err(gone(shared));
            }
            if !waits {
                // Once the read waits, the page's end wakes it: what a
                // Client's `$/log` at `debug` shows of a read in flight.
                tracing::debug!(
                    target: BODY_READ_TARGET,
                    request_id,
                    "the body read waits for its response to end"
                );
                waits = true;
            }
            changed.await;
        };
        let responded = lock(&shared.state)
            .requests
            .get(browser_id(request_id))
            .is_some_and(|tracked| tracked.response.is_some());
        match finished.ended {
            Ended::Cut => Err(cut(&finished.url, finished.received, finished.expected)),
            Ended::Failed(error) if responded && cut_by(&error) => {
                Err(cut(&finished.url, finished.received, finished.expected))
            }
            Ended::Failed(_) => Err(unavailable(&finished.url, request_id, form)),
            Ended::Finished => {
                let hint = BodyEncodingHint::new(
                    finished.document_encoding.as_deref(),
                    finished.content_type.as_deref(),
                );
                match read_body(
                    shared,
                    request_id,
                    &finished.url,
                    (finished.received, finished.expected),
                    None,
                    hint,
                )
                .await
                {
                    Ok(mut handle) => {
                        reconcile_handle_encoding(&lock(&shared.state), request_id, &mut handle);
                        Ok(handle)
                    }
                    Err(Unread::PastLimit(exceeded)) => Err(exceeded),
                    Err(Unread::Gone) => Err(unavailable(&finished.url, request_id, form)),
                }
            }
        }
    }
}

/// Reconciles `handle.encoding` against a navigation document encoding recorded
/// on `request_id` while `read_body` was in flight (ADR 0119).
fn reconcile_handle_encoding(state: &State, request_id: &str, handle: &mut BodyHandle) {
    if let Some(canonical) = state
        .requests
        .get(browser_id(request_id))
        .filter(|tracked| tracked.request.request_id == request_id)
        .and_then(|tracked| tracked.response.as_ref())
        .and_then(|response| response.encoding.as_deref())
        .and_then(canonical_encoding)
    {
        canonical.clone_into(&mut handle.encoding);
    }
}

/// The body the page keeps for the request `request_id`, as
/// [`PageEvents::body`] answers it, when it keeps one.
fn kept_in(state: &State, request_id: &str) -> Option<Result<BodyHandle, CallError>> {
    if let Some(kept) = state.kept.get(request_id) {
        return Some(kept.clone());
    }
    match state.requested.get(request_id)? {
        Requested::Whole(kept) => Some(Ok(kept.clone())),
        Requested::Cut {
            url,
            received,
            expected,
        } => Some(Err(cut(url, *received, *expected))),
    }
}

/// Why a finished request's body was not read.
enum Unread {
    /// The browser no longer holds it, or it was not stored.
    Gone,
    /// It is past the Run's `network.max_body_size` or
    /// `network.max_decompression_ratio`: `response_limit_exceeded`.
    PastLimit(CallError),
}

/// Reads the body of the finished request `request_id` to `url` from the
/// staged wire bytes (`preloaded` or `state.staged`) or the browser, and
/// stores it in the Run's folder, once the Run's limits allow it
/// (ticket #644).
async fn read_body(
    shared: &Shared,
    request_id: &str,
    url: &str,
    counted: (u64, Option<u64>),
    preloaded: Option<StagedBody>,
    hint: BodyEncodingHint<'_>,
) -> Result<BodyHandle, Unread> {
    let bytes = judged_body(shared, request_id, url, counted, preloaded, None).await?;
    match shared.run.files.store_body(bytes, hint).await {
        Ok(handle) => Ok(handle),
        Err(error) => {
            tracing::warn!(%error, "a response's body was not stored");
            Err(Unread::Gone)
        }
    }
}

/// The body of the finished request `request_id` to `url`, from its staged
/// wire bytes (`preloaded`, captured before a later navigation can evict
/// `state.staged`, or read from `state.staged`) or from the browser once
/// the Run's limits allow it (ticket #644): `received` decoded bytes the
/// browser counted, from the `Content-Length` it declared, if any, are
/// judged before the body is read, and the bytes read after. When `count_row`
/// is given, each body read (from staged wire bytes or CDP) counts once on it
/// (ADR 0140, #2381).
async fn judged_body(
    shared: &Shared,
    request_id: &str,
    url: &str,
    (received, declared): (u64, Option<u64>),
    preloaded: Option<StagedBody>,
    count_row: Option<Row>,
) -> Result<Bytes, Unread> {
    let limits = Limits::of_run(shared.run.identity.settings());
    let past = |exceeded: LimitExceeded| Unread::PastLimit(exceeded.error());
    limits
        .judge_decoded(url, received, declared)
        .map_err(past)?;
    let staged = preloaded.or_else(|| {
        lock(&shared.state)
            .staged
            .get(browser_id(request_id))
            .cloned()
    });
    let bytes = match staged {
        Some(StagedBody::Whole(bytes)) => {
            if let Some(row) = count_row {
                lock(&shared.state).work.count(row);
            }
            bytes
        }
        Some(StagedBody::PastLimit(error)) => return Err(Unread::PastLimit(error)),
        Some(StagedBody::Cut(_)) => return Err(Unread::Gone),
        None => match body_bytes(shared, request_id, count_row).await {
            Ok(Some(bytes)) => Bytes::from(bytes),
            Ok(None) => return Err(Unread::Gone),
            Err(PastAMessage) => return Err(Unread::PastLimit(limits.past_the_size(url).error())),
        },
    };
    limits
        .judge_decoded(
            url,
            u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            declared,
        )
        .map_err(past)?;
    Ok(bytes)
}

/// The body of the finished request's hop `request_id`, after any content
/// coding, as the browser holds it, read on the session the request's
/// events came on; `Ok(None)` when it no longer does, and
/// `Err(PastAMessage)` when the browser's answer exceeded one CDP message.
async fn body_bytes(
    shared: &Shared,
    request_id: &str,
    count_row: Option<Row>,
) -> Result<Option<Vec<u8>>, PastAMessage> {
    let browser = browser_id(request_id);
    let session = {
        let state = lock(&shared.state);
        if let Some(row) = count_row {
            state.work.count(row);
        }
        state
            .requests
            .get(browser)
            .and_then(|tracked| tracked.session.clone())
    };
    match shared.cdp.response_body(browser, session.as_ref()).await {
        ResponseBody::Bytes(bytes) => Ok(Some(bytes)),
        ResponseBody::NotFound | ResponseBody::Failed => Ok(None),
        ResponseBody::PastAMessage => Err(PastAMessage),
    }
}

/// Builds a job for the page's response observer when it keeps `response`'s
/// URL (ADR 0110), carrying any `staged` wire bytes; enqueued onto the bounded
/// observer channel after the page's state lock is dropped.
fn observe_job(
    state: &State,
    request: &PageRequest,
    response: &PageResponse,
    is_main_frame_document: bool,
    from_the_network: bool,
    received: Option<u64>,
    staged: Option<StagedBody>,
) -> Option<(Arc<Observing>, ObserveJob)> {
    let observing = state.observing.as_ref()?;
    let matches_any = observing
        .kept
        .urls
        .iter()
        .any(|pattern| pattern.matches(&response.url));
    let matches_doc = is_main_frame_document
        && observing
            .document_urls
            .iter()
            .any(|pattern| pattern.matches(&response.url));
    if !matches_any && !matches_doc {
        return None;
    }
    Some((
        Arc::clone(observing),
        ObserveJob {
            request: request.clone(),
            response: response.clone(),
            is_main_frame_document,
            from_the_network,
            received,
            staged,
            staged_permit: None,
        },
    ))
}

/// Enqueues `job` onto the page's bounded observer channel, bounding both
/// queued job count and staged wire bytes in flight with backpressure until
/// the page closes.
async fn enqueue_observer(shared: &Arc<Shared>, observing: Arc<Observing>, mut job: ObserveJob) {
    let mut closed = shared.closed.subscribe();
    if *closed.borrow() {
        return;
    }
    if let Some(StagedBody::Whole(bytes)) = &job.staged {
        let weight = u32::try_from(bytes.len().min(observing.staged_limit)).unwrap_or(u32::MAX);
        if weight > 0 {
            let permit = tokio::select! {
                biased;
                _ = closed.wait_for(|closed| *closed) => return,
                acquired = Arc::clone(&observing.staged_budget).acquire_many_owned(weight) => {
                    match acquired {
                        Ok(permit) => permit,
                        Err(_) => return,
                    }
                }
            };
            job.staged_permit = Some(permit);
        }
    }
    tokio::select! {
        biased;
        _ = closed.wait_for(|closed| *closed) => {}
        _ = observing.sender.send(job) => {}
    }
}

/// Signals `done` even if [`run_observer`] is cancelled or unwinds so
/// [`PageEvents::flush_observer`] never hangs.
struct SignalObserverDone(watch::Sender<bool>);

impl Drop for SignalObserverDone {
    fn drop(&mut self) {
        self.0.send_replace(true);
    }
}

/// Reads the body of each matching response queued for `observer` in arrival
/// order, cutting at `byte_cap`, without spawning a task per response.
async fn run_observer(shared: Arc<Shared>, mut task: ObserverTask) {
    let _signal = SignalObserverDone(task.done);
    while let Some(ObserveJob {
        request,
        response,
        is_main_frame_document,
        from_the_network,
        received,
        staged,
        staged_permit: _staged_permit,
    }) = task.rx.recv().await
    {
        let body = match received {
            Some(received) => {
                let counted = (received, declared_length(&response.headers));
                judged_body(
                    &shared,
                    &response.request_id,
                    &response.url,
                    counted,
                    staged,
                    Some(Row::ObservedBodyReads),
                )
                .await
                .ok()
            }
            None => Some(Bytes::new()),
        };
        let request_headers: Vec<(String, String)> = request
            .headers
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        let request_body = request
            .post_data
            .as_deref()
            .and_then(|encoded| BASE64.decode(encoded.as_bytes()).ok());
        let headers: Vec<(String, String)> = response
            .headers
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        let page_id = shared.page_id();
        let passed = ObservedResponse {
            page_id: &page_id,
            request_id: &response.request_id,
            url: &response.url,
            method: &request.method,
            request_headers: &request_headers,
            request_body: request_body.as_deref(),
            resource_type: &request.resource_type,
            is_main_frame_document,
            from_the_network,
            body_length: body.as_ref().map_or(0, Bytes::len),
            status: response.status,
            status_text: &response.status_text,
            headers: &headers,
            from_service_worker: response.from_service_worker,
        };
        let cut = body
            .as_deref()
            .map(|body| &body[..body.len().min(task.byte_cap)]);
        task.observer.on_response(&passed, cut);
    }
}

/// `body_unavailable` for the request `request_id` to `url`, its fix
/// spelled in `form`.
fn unavailable(url: &str, request_id: &str, form: Form) -> CallError {
    let waiter = naming::operation(form, PAGE_WAIT_FOR_REQUEST_FINISHED.name);
    let fix = format!(
        "obtain the response through `{waiter}`, `route.fetch` or `page.request`, whose bodies the engine keeps"
    );
    CallError::new(
        &BODY_UNAVAILABLE,
        format!("the browser no longer holds the body of the response to {url}: {fix}"),
        &BodyUnavailableDetails {
            url: url.to_owned(),
            request_id: request_id.to_owned(),
            fix,
        },
    )
}

/// `response_truncated` for the body of the response to `url`, which broke
/// off after `received` decoded bytes, its `Content-Length` declaring
/// `expected` as sent.
fn cut(url: &str, received: u64, expected: Option<u64>) -> CallError {
    // `received` counts decoded bytes and `expected` the bytes as sent, so
    // a compressed body's count can pass its `Content-Length`: the two are
    // never read as a fraction.
    let of = expected.map_or_else(String::new, |expected| {
        format!("; its `Content-Length` declared {expected} as sent")
    });
    CallError::new(
        &RESPONSE_TRUNCATED,
        format!(
            "the body of the response to {url} broke off after {received} bytes once decoded{of}"
        ),
        &ResponseTruncatedDetails {
            url: url.to_owned(),
            received,
            expected,
        },
    )
}

/// `closed` for a call on a page that went before it answered, or
/// `page_events_lost` once its reader lost its events while it was open.
fn gone(shared: &Shared) -> CallError {
    if *shared.lost.borrow() {
        return events_lost(&shared.page_id());
    }
    closed(
        Closed::Unspecified,
        "the page closed, or its Run ended, before the call answered",
    )
}

/// `body_unavailable` for the hop `request_id` to `url`, which a redirect
/// ended: its response has no body, as Playwright's `body()` says.
fn redirect_has_no_body(url: &str, request_id: &str) -> CallError {
    let fix = "read the body of the hop the redirect led to, its `redirected_from` naming this one"
        .to_owned();
    CallError::new(
        &BODY_UNAVAILABLE,
        format!("the response to {url} is a redirect, which has no body: {fix}"),
        &BodyUnavailableDetails {
            url: url.to_owned(),
            request_id: request_id.to_owned(),
            fix,
        },
    )
}

/// `page_events_lost` for a `page.on` call listening to `event` on the page
/// `page_id` whose Client took too few of its events, the event named as
/// that Client listens to it (ADR 0099).
fn listener_fell_behind(page_id: &PageId, event: PageEventName) -> CallError {
    let event = named::event(listened(event));
    CallError::new(
        &PAGE_EVENTS_LOST,
        format!(
            "{LISTENER_LIMIT} `{event}` events of the page `{}` waited unsent for this listener, whose Client granted too few credits: listen again, and grant credits as events are read",
            page_id.0
        ),
        &serde_json::json!({ "page_id": page_id }),
    )
}

/// The catalog's event `page.on` sends for `event`.
fn listened(event: PageEventName) -> &'static Event {
    let name = goodfetch_protocol::wire_name::of(&event);
    PAGE_ON
        .events
        .iter()
        .copied()
        .find(|listened| listened.name.strip_prefix("page.") == Some(name))
        .expect("invariant: `page.on` sends each event it listens to")
}

/// Answers every waiter of the page, which raises what [`gone`] says, every
/// body read waiting for its request to end, and every listener's call once
/// it sent the events it holds.
fn answer_every_waiter(shared: &Shared) {
    {
        let mut state = lock(&shared.state);
        state.listeners.clear();
        state.waiters.clear();
        state.request_waiters.clear();
        state.response_waiters.clear();
        state.url_waiters.clear();
        state.file_choosers = Latest::default();
    }
    shared.gone.send_replace(true);
    shared.changed.notify_waiters();
}

fn millis_since_epoch(wall: SystemTime) -> f64 {
    wall.duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs_f64()
        * 1000.0
}

/// Reads the page's events until the page leaves the engine or its target
/// goes. A subscription that fell too far behind while the page was open
/// lost events, its reader's having fallen behind: its waiters, body reads
/// and listeners raise `page_events_lost`, as the page's close, which the
/// Run trace records, makes every call on it do.
async fn read(
    mut followed: FollowedEvents,
    shared: Arc<Shared>,
    trace_capture: Option<TraceCaptureStage>,
) {
    let mut closed = shared.closed.subscribe();
    // Enable `Console` here (not during page opening -> `C7.opening_commands`
    // unchanged, `C7.release_commands == 0`, zero `Runtime.enable`) only when
    // the Session handed down an active `TraceCaptureStage`, and poll it
    // concurrently with `followed.next()`.
    let mut pending_console: Option<std::pin::Pin<Box<dyn Future<Output = ()> + Send>>> =
        if trace_capture.is_some() && shared.run.trace.is_timeline_active() {
            let cdp = shared.cdp.clone();
            Some(Box::pin(async move {
                cdp.enable_console().await;
            }))
        } else {
            None
        };
    // Periodic visual frame capture (`trace.frame_interval`) runs on this same
    // reader task via a single-flight future so `C7.page_tasks` spawns zero
    // extra tasks and `followed.next()` never stalls on a screenshot command.
    let frame_stage = trace_capture.filter(|stage| !stage.frame_interval().is_zero());
    let mut frame_ticker = frame_stage.as_ref().map(|stage| {
        let period = stage.frame_interval();
        let mut ticker = tokio::time::interval_at(shared.clock.now() + period, period);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker
    });
    let mut pending_frame: Option<std::pin::Pin<Box<dyn Future<Output = ()> + Send>>> = None;

    loop {
        let next_event = tokio::select! {
            biased;
            _ = closed.wait_for(|closed| *closed) => break,
            () = async {
                if let Some(fut) = pending_console.as_mut() {
                    fut.await;
                }
            }, if pending_console.is_some() => {
                pending_console = None;
                None
            }
            () = async {
                if let Some(fut) = pending_frame.as_mut() {
                    fut.await;
                }
            }, if pending_frame.is_some() => {
                pending_frame = None;
                None
            }
            () = async {
                if let Some(ticker) = frame_ticker.as_mut() {
                    let _ = ticker.tick().await;
                }
            }, if frame_ticker.is_some() => {
                if !shared.run.trace.is_timeline_active() {
                    frame_ticker = None;
                } else if pending_frame.is_none()
                    && let Some(stage) = frame_stage.clone()
                {
                    let driver = shared.driver.clone();
                    let latest = shared.latest_frame.clone();
                    let page_id = shared.page_id();
                    let url = {
                        let current = lock(&shared.state).url.clone();
                        (!current.is_empty()).then_some(current)
                    };
                    pending_frame = Some(Box::pin(async move {
                        stage
                            .record_periodic_frame(&driver, &latest, &page_id, url)
                            .await;
                    }));
                }
                None
            }
            event = followed.next() => {
                let Some(event) = event else {
                    break;
                };
                Some(event)
            }
        };
        if let Some(event) = next_event {
            take_in(&shared, event, None).await;
        }
    }
    let _ = lock(&shared.state).observing.take();
    let lost = followed.fell_behind() && !*closed.borrow();
    if lost {
        tracing::warn!(
            page_id = %shared.page_id().0,
            "the page's events fell too far behind and some are lost: its calls on events raise `page_events_lost`"
        );
        shared.lost.send_replace(true);
        answer_every_waiter(&shared);
    } else {
        shared.gone.send_replace(true);
        shared.changed.notify_waiters();
    }
}

/// Reads the network events (and, for out-of-process frames, console and
/// uncaught exceptions) of one of the page's out-of-process frames or
/// dedicated workers, on its `session`, until its target goes (`gone`), as
/// the page's own: a document request the page started and the frame finished
/// ends there.
async fn read_frame(
    mut followed: FollowedEvents,
    gone: CancellationToken,
    session: TargetSession,
    shared: Arc<Shared>,
) {
    while let Some(event) = gone.run_until_cancelled(followed.next()).await.flatten() {
        let _ = gone
            .run_until_cancelled(take_in(&shared, event, Some(&session)))
            .await;
    }
    lock(&shared.state)
        .frames
        .retain(|(frame, _)| *frame != session);
}

/// One event a page's events send a listener: its catalog entry and its
/// data.
type Published = (&'static Event, EventData);

/// Proof from [`will_emit`] that `self.0` has at least one active `page.on`
/// listener ready to receive an event under the current `State` lock.
struct EmitPermit(PageEventName);

/// Checks whether `name` has at least one live `page.on` listener that should
/// receive an event right now, recording any model-only Human-pause hold
/// without building or encoding a payload (ADR 0140's
/// `C1.page_events_no_listener`, #2374).
fn will_emit(state: &mut State, name: PageEventName) -> Option<EmitPermit> {
    let listeners = state.listeners.get_mut(&name)?;
    listeners.retain(|listener| !listener.queue.is_closed());
    if listeners.is_empty() {
        state.listeners.remove(&name);
        return None;
    }
    if state.human_pause_depth > 0 {
        let mut any_program = false;
        let mut any_model = false;
        for listener in listeners.iter() {
            if listener.for_model {
                any_model = true;
            } else {
                any_program = true;
            }
        }
        if any_model {
            state.withheld_from_models += 1;
        }
        if !any_program {
            // An event withheld from model Clients with no program listener is
            // never built or encoded (ADR 0140's E1).
            return None;
        }
    }
    Some(EmitPermit(name))
}

/// Encodes `data` once and queues `event` for each active listener of
/// `permit.0`, consuming the [`EmitPermit`] minted by [`will_emit`].
#[expect(
    clippy::needless_pass_by_value,
    reason = "EmitPermit is a single-use affine token minted by will_emit and consumed on send"
)]
fn send_encoded(
    state: &mut State,
    permit: EmitPermit,
    event: &'static Event,
    data: &impl serde::Serialize,
) {
    state.work.count(Row::PageEventsNoListener);
    // Encoded once, every listener sharing it (ADR 0140's E1).
    let data = EventData::encode(data, &state.work);
    let paused = state.human_pause_depth > 0;
    let Some(listeners) = state.listeners.get_mut(&permit.0) else {
        return;
    };
    listeners.retain_mut(|listener| {
        if paused && listener.for_model {
            return true;
        }
        match listener.queue.try_send((event, data.clone())) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                if let Some(overflowed) = listener.overflowed.take() {
                    let _ = overflowed.send(());
                }
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    });
    if listeners.is_empty() {
        state.listeners.remove(&permit.0);
    }
}

/// Builds and sends `event` to each call that listens to `name`, in the order
/// the page's state changes, skipping payload construction and encoding when
/// no listener is armed (ADR 0140's `C1.page_events_no_listener`, #2374).
fn emit_with<T: serde::Serialize>(
    state: &mut State,
    name: PageEventName,
    event: &'static Event,
    build: impl FnOnce() -> T,
) {
    if let Some(permit) = will_emit(state, name) {
        let data = build();
        send_encoded(state, permit, event, &data);
    }
}

/// Takes in one event of the page's target, or of one of its
/// out-of-process frames on `session`, as it changes the page's state and
/// sends the page's events it makes.
async fn take_in(shared: &Arc<Shared>, event: FollowedEvent, session: Option<&TargetSession>) {
    if let FollowedEvent::ConsoleAdded(added) = event {
        // Route `Console.messageAdded` directly to the Run trace Timeline
        // without `emit_with` (`C1.page_events_no_listener == 0`) and skip
        // formatting completely when Timeline recording is off.
        if shared.run.trace.is_timeline_active() {
            shared
                .run
                .trace
                .timeline_enqueue(TimelineRecord {
                    page_id: Some(shared.page_id().0),
                    name: Some("console".to_owned()),
                    url: added.url().map(str::to_owned),
                    level: Some(added.level().to_owned()),
                    message: Some(added.text().to_owned()),
                    ..TimelineRecord::new(TimelineKind::Console)
                })
                .await;
        }
        return;
    }
    let FollowedEvent::LoadingFailed(failed) = event else {
        let (job, trace_record) = {
            let mut guard = lock(&shared.state);
            take_in_locked(shared, &mut guard, event, session)
        };
        if let Some(record) = trace_record {
            shared.run.trace.timeline_enqueue(record).await;
        }
        if let Some((observing, job)) = job {
            enqueue_observer(shared, observing, job).await;
        }
        return;
    };
    // A failed request's refusal and its relay's error are taken before the
    // page's state, so its lock never holds another.
    let how = failure_of(shared, &failed);
    let trace_record = {
        let mut guard = lock(&shared.state);
        let state = &mut *guard;
        state.staged.remove(failed.network_id());
        let trace_record = failed_request(shared, state, &failed, how);
        ended(shared, state, failed.network_id());
        document::ended(shared, state, failed.network_id());
        shared.changed.notify_waiters();
        trace_record
    };
    if let Some(record) = trace_record {
        shared.run.trace.timeline_enqueue(record).await;
    }
}

/// Takes in an event other than a request's failure, under the page's
/// state's lock, returning any matching response queued for the page's
/// observer and any Timeline network record so both run after the lock drops.
fn take_in_locked(
    shared: &Arc<Shared>,
    state: &mut State,
    event: FollowedEvent,
    session: Option<&TargetSession>,
) -> (Option<(Arc<Observing>, ObserveJob)>, Option<TimelineRecord>) {
    match event {
        FollowedEvent::RequestSent(sent) => {
            return sent_request(shared, state, sent, session);
        }
        FollowedEvent::ResponseReceived(received) => {
            let Some(tracked) = state.requests.get_mut(received.network_id()) else {
                return (None, None);
            };
            let mut response = received.response().of(&tracked.request.request_id);
            response.redirect_chain.clone_from(&tracked.redirect_hops);
            tracked.from_the_network = received.response().came_from_the_network();
            tracked.response = Some(response);
            tracked.answered_at = Some(shared.clock.wall());
            let emit_response = will_emit(state, PageEventName::Response);
            if !state.response_waiters.is_empty() || emit_response.is_some() {
                let tracked = state
                    .requests
                    .get(received.network_id())
                    .expect("invariant: request just updated");
                let exchange = PageExchange {
                    request: tracked.request.clone(),
                    response: tracked
                        .response
                        .clone()
                        .expect("invariant: response just stored"),
                };
                answer_armed(
                    &mut state.response_waiters,
                    &exchange.request.url,
                    &exchange,
                    state.human_pause_depth > 0,
                );
                if let Some(permit) = emit_response {
                    send_encoded(state, permit, &PAGE_RESPONSE, &exchange);
                }
            }
        }
        FollowedEvent::DataReceived { network_id, length } => {
            if let Some(tracked) = state.requests.get_mut(&network_id) {
                tracked.received += length;
            }
        }
        FollowedEvent::LoadingFinished {
            network_id,
            encoded_length,
        } => {
            return finished_request(shared, state, &network_id, encoded_length);
        }
        FollowedEvent::DownloadWillBegin => {
            state.download_started = true;
        }
        FollowedEvent::FileChooserOpened {
            multiple,
            backend_node_id,
        } => {
            file_chooser_opened(shared, state, session, multiple, backend_node_id);
        }
        event @ (FollowedEvent::FrameNavigated(_)
        | FollowedEvent::NavigatedWithinDocument { .. }
        | FollowedEvent::Lifecycle { .. }) => {
            // An out-of-process frame's own document is no page's document.
            if session.is_none() {
                if let FollowedEvent::FrameNavigated(navigated) = &event
                    && navigated.main
                {
                    let loader = navigated.loader.clone();
                    let requests = &state.requests;
                    state.staged.retain(|id| {
                        id == loader
                            || requests
                                .get(id)
                                .is_some_and(|tracked| tracked.ended.is_none())
                    });
                    state.file_choosers = Latest::default();
                }
                document::take_in(shared, state, event);
            }
        }
        event => take_in_other(shared, state, event),
    }
    (None, None)
}

/// Records and emits one `Page.fileChooserOpened` event under `state`'s lock.
fn file_chooser_opened(
    shared: &Arc<Shared>,
    state: &mut State,
    session: Option<&TargetSession>,
    multiple: bool,
    backend_node_id: Option<i64>,
) {
    if let Some(permit) = will_emit(state, PageEventName::FileChooser) {
        state.next_file_chooser += 1;
        let page_id = shared.page_id();
        let file_chooser_id = FileChooserId::of(&page_id, state.next_file_chooser);
        state.file_choosers.keep(
            file_chooser_id.0.clone(),
            PendingFileChooser {
                session: session.cloned(),
                backend_node_id,
                is_multiple: multiple,
            },
        );
        send_encoded(
            state,
            permit,
            &PAGE_FILE_CHOOSER,
            &PageFileChooser {
                page_id,
                file_chooser_id,
                is_multiple: multiple,
            },
        );
    }
}

struct TimelineNetworkInput<'a> {
    request: &'a PageRequest,
    response: Option<&'a PageResponse>,
    started_at: tokio::time::Instant,
    received: u64,
    ungated: bool,
    outcome: Option<String>,
    message: Option<String>,
}

/// Shared builder for `TimelineKind::Network` records across finished,
/// redirected-hop, and failed browser requests.
fn build_timeline_network_record(
    shared: &Shared,
    input: TimelineNetworkInput<'_>,
) -> TimelineRecord {
    let TimelineNetworkInput {
        request,
        response,
        started_at,
        received,
        ungated,
        outcome,
        message,
    } = input;
    let status = response.map(|resp| resp.status);
    let mime_type = response.and_then(|resp| {
        resp.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
            .map(|(_, v)| v.clone())
    });
    let request_headers = request
        .headers
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let response_headers = response
        .map(|resp| {
            resp.headers
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        })
        .unwrap_or_default();
    let duration_ms = u64::try_from(
        shared
            .clock
            .now()
            .saturating_duration_since(started_at)
            .as_millis(),
    )
    .unwrap_or(u64::MAX);
    TimelineRecord {
        page_id: Some(shared.page_id().0),
        name: Some(if ungated {
            "network.ungated".to_owned()
        } else {
            "network".to_owned()
        }),
        url: Some(request.url.clone()),
        duration_ms: Some(duration_ms),
        outcome,
        ungated: ungated.then_some(true),
        status,
        method: Some(request.method.clone()),
        level: Some("browser".to_owned()),
        message,
        network: Some(NetworkTraceDetail {
            resource_type: Some(request.resource_type.clone()),
            mime_type,
            body_size: Some(received),
            tier: Some("browser".to_owned()),
            request_headers,
            response_headers,
        }),
        ..TimelineRecord::new(TimelineKind::Network)
    }
}

fn is_http_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

/// Builds a [`TimelineRecord`] for a completed browser request directly from
/// its tracked request and response metadata without touching `emit_with`.
fn timeline_network_record(shared: &Shared, network_id: &str, tracked: &Tracked) -> TimelineRecord {
    let was_gated = tracked.fetch_expected && shared.refusals.take_gated(network_id);
    let ungated = tracked.fetch_expected
        && tracked.from_the_network
        && is_http_url(&tracked.request.url)
        && !was_gated;
    let outcome = tracked
        .response
        .as_ref()
        .map(|resp| resp.status_text.clone())
        .filter(|text| !text.is_empty());
    build_timeline_network_record(
        shared,
        TimelineNetworkInput {
            request: &tracked.request,
            response: tracked.response.as_ref(),
            started_at: tracked.started_at,
            received: tracked.received,
            ungated,
            outcome,
            message: None,
        },
    )
}

/// Builds a [`TimelineRecord`] for a failed browser request (`LoadingFailed`),
/// preserving ungated detection when an HTTP request bypassed Fetch gating and
/// failed without an interception refusal.
fn timeline_failed_network_record(
    shared: &Shared,
    network_id: &str,
    tracked: &Tracked,
    refusal: Option<&(ErrorData, bool)>,
    error: &NetError,
) -> TimelineRecord {
    let was_gated = tracked.fetch_expected && shared.refusals.take_gated(network_id);
    let from_network_or_unanswered = tracked.response.is_none() || tracked.from_the_network;
    let ungated = tracked.fetch_expected
        && refusal.is_none()
        && from_network_or_unanswered
        && is_http_url(&tracked.request.url)
        && !was_gated;
    let outcome = Some(refusal.map_or_else(|| error.name().to_owned(), |(e, _)| e.code.clone()));
    build_timeline_network_record(
        shared,
        TimelineNetworkInput {
            request: &tracked.request,
            response: tracked.response.as_ref(),
            started_at: tracked.started_at,
            received: tracked.received,
            ungated,
            outcome,
            message: Some(error.name().to_owned()),
        },
    )
}

/// Records a request's completion (`Network.loadingFinished`), returning any
/// matching response job to enqueue onto the page's observer and any Timeline
/// network record to enqueue onto the Run trace after releasing `state`.
fn finished_request(
    shared: &Arc<Shared>,
    state: &mut State,
    network_id: &str,
    encoded_length: f64,
) -> (Option<(Arc<Observing>, ObserveJob)>, Option<TimelineRecord>) {
    let cut_received = state.requests.get(network_id).and_then(|tracked| {
        tracked.response.as_ref().and_then(|response| {
            let staged_cut = match state.staged.get(network_id) {
                Some(StagedBody::Cut(received)) => Some(*received),
                Some(StagedBody::Whole(bytes))
                    if short_of_declared(
                        Some(&tracked.request.method),
                        response.status,
                        &response.headers,
                        bytes.len(),
                    ) =>
                {
                    Some(u64::try_from(bytes.len()).unwrap_or(u64::MAX))
                }
                Some(StagedBody::Whole(_) | StagedBody::PastLimit(_)) | None => None,
            };
            staged_cut.or_else(|| {
                let staged_whole = match state.staged.get(network_id) {
                    Some(StagedBody::Whole(bytes)) => {
                        u64::try_from(bytes.len()).unwrap_or(u64::MAX)
                    }
                    Some(StagedBody::Cut(_) | StagedBody::PastLimit(_)) | None => 0,
                };
                let delivered = tracked.received.max(staged_whole);
                let declared_satisfied = !coded(&response.headers)
                    && declared_length(&response.headers)
                        .is_some_and(|declared| declared > 0 && delivered >= declared);
                (!declared_satisfied
                    && cut_though_finished(
                        Some(&tracked.request.method),
                        response.status,
                        tracked.from_the_network,
                        encoded_length,
                    ))
                .then_some(0)
            })
        })
    });
    let mut job = None;
    let mut trace_record = None;
    if let Some(staged_received) = cut_received {
        state.staged.remove(network_id);
        if let Some(tracked) = state.requests.get_mut(network_id) {
            tracked.received = tracked.received.max(staged_received);
            tracked.ended = Some(Ended::Cut);
        }
    } else if let Some(tracked) = state.requests.get_mut(network_id) {
        tracked.ended = Some(Ended::Finished);
        if shared.run.trace.is_timeline_active() {
            trace_record = Some(timeline_network_record(shared, network_id, tracked));
        }
        let has_response = tracked.response.is_some();
        let emit_finished = will_emit(state, PageEventName::RequestFinished);
        let needs_waiters_or_observer =
            has_response && (state.observing.is_some() || !state.waiters.is_empty());
        if emit_finished.is_some() || needs_waiters_or_observer {
            let tracked = state
                .requests
                .get(network_id)
                .expect("invariant: request just marked finished");
            let (request, response, received, is_main_frame_document, from_the_network) = (
                tracked.request.clone(),
                tracked.response.clone(),
                tracked.received,
                tracked.is_main_frame_document,
                tracked.from_the_network,
            );
            if let Some(permit) = emit_finished {
                send_encoded(state, permit, &PAGE_REQUEST_FINISHED, &request);
            }
            if needs_waiters_or_observer && let Some(response) = response {
                // Snapshot the staged wire bytes while holding `state` so a
                // main-frame `FrameNavigated` arriving before spawned tasks
                // run cannot evict them out from under `observe` / waiters.
                let staged = state.staged.get(network_id).cloned();
                job = observe_job(
                    state,
                    &request,
                    &response,
                    is_main_frame_document,
                    from_the_network,
                    Some(received),
                    staged.clone(),
                );
                answer_waiters(shared, state, request, response, Some(received), staged);
            }
        }
    }
    ended(shared, state, network_id);
    document::ended(shared, state, network_id);
    shared.changed.notify_waiters();
    (job, trace_record)
}

/// Records the redirected prior hop's response and finished events, returning
/// any queued response-observer job and Timeline network record for that hop.
fn finish_redirected_hop(
    shared: &Arc<Shared>,
    state: &mut State,
    sent: &RequestSent,
    prior_id: &str,
) -> (Option<(Arc<Observing>, ObserveJob)>, Option<TimelineRecord>) {
    let emit_response = will_emit(state, PageEventName::Response);
    let emit_finished = will_emit(state, PageEventName::RequestFinished);
    let needs_exchange = emit_response.is_some()
        || state.observing.is_some()
        || !state.response_waiters.is_empty()
        || !state.waiters.is_empty();
    let timeline_active = shared.run.trace.is_timeline_active();
    if !needs_exchange && emit_finished.is_none() && !timeline_active {
        return (None, None);
    }
    let prior = state
        .requests
        .get(sent.network_id())
        .expect("invariant: redirected request is tracked");
    let redirect = sent
        .redirect()
        .expect("invariant: finish_redirected_hop called only for a redirect");
    let trace_record = if timeline_active {
        let was_gated = prior.fetch_expected && shared.refusals.take_gated(sent.network_id());
        let ungated = prior.fetch_expected
            && redirect.came_from_the_network()
            && is_http_url(&prior.request.url)
            && !was_gated;
        let response = redirect.of(prior_id);
        let outcome = (!response.status_text.is_empty()).then(|| response.status_text.clone());
        Some(build_timeline_network_record(
            shared,
            TimelineNetworkInput {
                request: &prior.request,
                response: Some(&response),
                started_at: prior.started_at,
                received: 0,
                ungated,
                outcome,
                message: None,
            },
        ))
    } else {
        None
    };
    if !needs_exchange && emit_finished.is_none() {
        return (None, trace_record);
    }
    let (prior_request, prior_is_main_frame_document) =
        (prior.request.clone(), prior.is_main_frame_document);
    if !needs_exchange {
        if let Some(permit) = emit_finished {
            send_encoded(state, permit, &PAGE_REQUEST_FINISHED, &prior_request);
        }
        return (None, trace_record);
    }
    let exchange = PageExchange {
        request: prior_request,
        response: redirect.of(prior_id),
    };
    let job = observe_job(
        state,
        &exchange.request,
        &exchange.response,
        prior_is_main_frame_document,
        redirect.came_from_the_network(),
        None,
        None,
    );
    answer_armed(
        &mut state.response_waiters,
        &exchange.request.url,
        &exchange,
        state.human_pause_depth > 0,
    );
    if let Some(permit) = emit_response {
        send_encoded(state, permit, &PAGE_RESPONSE, &exchange);
    }
    if let Some(permit) = emit_finished {
        send_encoded(state, permit, &PAGE_REQUEST_FINISHED, &exchange.request);
    }
    let (request, response) = (exchange.request, exchange.response);
    answer_waiters(shared, state, request, response, None, None);
    (job, trace_record)
}

/// A request sent on `session`, the page's when none, or its next hop
/// after a redirect: the hop before got the redirect as its response, and
/// finished, which its finished waiters hear.
fn sent_request(
    shared: &Arc<Shared>,
    state: &mut State,
    sent: RequestSent,
    session: Option<&TargetSession>,
) -> (Option<(Arc<Observing>, ObserveJob)>, Option<TimelineRecord>) {
    let mut chain = Vec::new();
    let mut redirect_hops = Vec::new();
    let mut from = None;
    let mut job = None;
    let mut trace_record = None;
    if let Some(redirect) = sent.redirect()
        && let Some(before) = state.requests.get(sent.network_id())
    {
        chain.clone_from(&before.request.redirect_chain);
        chain.push(before.request.url.clone());
        redirect_hops.clone_from(&before.redirect_hops);
        redirect_hops.push(redirect.redirect_hop());
        let prior_id = before.request.request_id.clone();
        let prior_url = before.request.url.clone();
        from = Some(prior_id.clone());
        (job, trace_record) = finish_redirected_hop(shared, state, &sent, &prior_id);
        state.redirected.keep(prior_id, prior_url);
    }
    let request = PageRequest {
        page_id: shared.page_id(),
        request_id: hop_id(sent.network_id(), chain.len()),
        url: sent.url().to_owned(),
        method: sent.method().to_owned(),
        headers: sent.headers(),
        post_data: sent.post_data(shared.run.secrets.mask().masks()),
        resource_type: sent.resource_type(),
        is_navigation_request: sent.is_navigation(),
        redirect_chain: chain,
        redirected_from: from,
        failure: None,
    };
    answer_armed(
        &mut state.request_waiters,
        &request.url,
        &request,
        state.human_pause_depth > 0,
    );
    document::sent(shared, state, &sent);
    if let Some(permit) = will_emit(state, PageEventName::Request) {
        send_encoded(state, permit, &PAGE_REQUEST, &request);
    }
    let is_main_frame_document = session.is_none()
        && sent.is_navigation()
        && sent.frame_id() == Some(shared.driver.main_frame().as_str());
    state.requests.insert(
        sent.into_network_id(),
        Tracked {
            request,
            is_main_frame_document,
            redirect_hops,
            session: session.cloned(),
            response: None,
            started_at: shared.clock.now(),
            answered_at: None,
            received: 0,
            from_the_network: false,
            fetch_expected: shared.refusals.is_fetch_expected(),
            ended: None,
        },
    );
    (job, trace_record)
}

/// The request `request_id` ended: the page keeps it among the latest that
/// ended, and its main frame's document's whatever ends after it.
fn ended(shared: &Shared, state: &mut State, request_id: &str) {
    let document = shared.document.borrow().loader().cloned();
    state.requests.end(request_id, document.as_deref());
}

/// What the page's other parts say of a failed request, read before its
/// state is locked.
struct HowItFailed {
    /// The interception's refusal of it, and whether the Run trace records
    /// it.
    refusal: Option<(ErrorData, bool)>,
    /// The network error: the site's own failure when the Session's egress
    /// relay met it for the browser, which sees only the relay's answer,
    /// else the browser's.
    error: NetError,
}

/// Takes the interception's refusal of the request `failed` names and the
/// failure its relay met, if any.
fn failure_of(shared: &Shared, failed: &LoadingFailed) -> HowItFailed {
    let url = lock(&shared.state)
        .requests
        .get(failed.network_id())
        .map(|tracked| tracked.request.url.clone());
    let error = failed.error();
    HowItFailed {
        refusal: shared.refusals.take(failed.network_id()),
        error: url
            .and_then(|url| {
                shared
                    .driver
                    .relay()
                    .and_then(|relay| relay.net_error(&url, &error, None))
            })
            .unwrap_or(error),
    }
}

/// A request failed: its failure carries the interception's refusal, which
/// the Run trace records when no call waited on the request, as the Run's
/// outcome record names its Error code.
fn failed_request(
    shared: &Shared,
    state: &mut State,
    failed: &LoadingFailed,
    how: HowItFailed,
) -> Option<TimelineRecord> {
    let HowItFailed { refusal, error } = how;
    state.requests.get(failed.network_id())?;
    let record_trace = matches!(&refusal, Some((_, true)));
    let emit_failed = will_emit(state, PageEventName::RequestFailed);
    let tracked = state.requests.get_mut(failed.network_id())?;
    let trace_record = shared.run.trace.is_timeline_active().then(|| {
        timeline_failed_network_record(
            shared,
            failed.network_id(),
            tracked,
            refusal.as_ref(),
            &error,
        )
    });
    if !record_trace && emit_failed.is_none() {
        tracked.ended = Some(Ended::Failed(error));
        return trace_record;
    }
    let mut request = tracked.request.clone();
    request.failure = Some(RequestFailure {
        error_text: error.name().to_owned(),
        error: refusal.as_ref().map(|(error, _)| error.clone()),
    });
    tracked.ended = Some(Ended::Failed(error));
    if let Some((refused, true)) = &refusal {
        // The Run trace holds the Error code no reply carries (ADR 0072).
        shared.record_outcome(&refused.code);
        // Its entry goes to the Run trace's writer with no task started,
        // unless it is the Run's first (`C5.spawns`).
        let counted = shared.run.identity.metrics().counted_work().clone();
        tasks::counting_starts_now(counted, Row::InterceptedSpawns, || {
            shared.log.record_now(&PAGE_REQUEST_FAILED, &request);
        });
    }
    if let Some(permit) = emit_failed {
        send_encoded(state, permit, &PAGE_REQUEST_FAILED, &request);
    }
    trace_record
}

/// The events of sockets, of the main frame's document and of the
/// `Runtime` domain.
fn take_in_other(shared: &Shared, state: &mut State, event: FollowedEvent) {
    match event {
        FollowedEvent::SocketCreated { id, url } => {
            if let Some(permit) = will_emit(state, PageEventName::WebSocket) {
                state.sockets.insert(id.clone(), url.clone());
                let socket = PageWebSocket {
                    page_id: shared.page_id(),
                    web_socket_id: id,
                    url,
                };
                send_encoded(state, permit, &PAGE_WEB_SOCKET, &socket);
            } else {
                state.sockets.insert(id, url);
            }
        }
        FollowedEvent::SocketFrameSent { id, frame } => {
            emit_with(
                state,
                PageEventName::WebSocket,
                &WEB_SOCKET_FRAME_SENT,
                || frame_of(&shared.page_id(), id, frame),
            );
        }
        FollowedEvent::SocketFrameReceived { id, frame } => {
            emit_with(
                state,
                PageEventName::WebSocket,
                &WEB_SOCKET_FRAME_RECEIVED,
                || frame_of(&shared.page_id(), id, frame),
            );
        }
        FollowedEvent::SocketClosed { id } => {
            if state.sockets.remove(&id).is_some() {
                emit_with(state, PageEventName::WebSocket, &WEB_SOCKET_CLOSE, || {
                    WebSocketClosed {
                        page_id: shared.page_id(),
                        web_socket_id: id,
                    }
                });
            }
        }
        FollowedEvent::DomContentLoaded => {
            emit_with(
                state,
                PageEventName::DomContentLoaded,
                &PAGE_DOM_CONTENT_LOADED,
                || PageFired {
                    page_id: shared.page_id(),
                },
            );
        }
        FollowedEvent::Loaded => {
            emit_with(state, PageEventName::Load, &PAGE_LOAD, || PageFired {
                page_id: shared.page_id(),
            });
        }
        FollowedEvent::ConsoleCalled(called)
            if state
                .runtime_since
                .is_some_and(|since| called.timestamp() >= since) =>
        {
            emit_with(state, PageEventName::Console, &PAGE_CONSOLE, || {
                called.message(&shared.page_id())
            });
        }
        FollowedEvent::ExceptionThrown(thrown)
            if state
                .runtime_since
                .is_some_and(|since| thrown.timestamp() >= since) =>
        {
            emit_with(state, PageEventName::PageError, &PAGE_PAGE_ERROR, || {
                thrown.error(&shared.page_id())
            });
        }
        // A request's events and its document's are taken in before, and a
        // console call or exception from before the console was followed
        // is not the page's to pass on.
        _ => {}
    }
}

/// Answers each waiter whose pattern matches the finished `request`, once
/// its body is read and kept, from `staged` or the `received` decoded bytes
/// the browser counted; at once for a hop a redirect ended (`received`
/// none), whose response has no body.
fn answer_waiters(
    shared: &Arc<Shared>,
    state: &mut State,
    request: PageRequest,
    response: PageResponse,
    received: Option<u64>,
    staged: Option<StagedBody>,
) {
    let paused = state.human_pause_depth > 0;
    let (matched, waiting): (Vec<Waiter>, Vec<Waiter>) = std::mem::take(&mut state.waiters)
        .into_iter()
        .partition(|waiter| {
            !(waiter.answer.is_closed() || (paused && waiter.for_model))
                && waiter
                    .pattern
                    .as_ref()
                    .is_none_or(|pattern| pattern.matches(&request.url))
        });
    state.waiters = waiting
        .into_iter()
        .filter(|waiter| !waiter.answer.is_closed())
        .collect();
    if matched.is_empty() {
        return;
    }
    let Some(received) = received else {
        for waiter in matched {
            let _ = waiter.answer.send(Ok(PageExchange {
                request: request.clone(),
                response: response.clone(),
            }));
        }
        return;
    };
    let declared = declared_length(&response.headers);
    let shared = Arc::clone(shared);
    let identity = shared.run.identity.clone();
    let stopping = identity.owner().child_token();
    identity.spawn(async move {
        let request_id = request.request_id.clone();
        let hint = BodyEncodingHint::new(
            response.encoding.as_deref(),
            response.headers.get("content-type").map(String::as_str),
        );
        let kept = tokio::select! {
            biased;
            () = stopping.cancelled() => return,
            kept = read_body(
                &shared,
                &request_id,
                &request.url,
                (received, declared),
                staged,
                hint,
            ) => kept,
        };
        let gone = matches!(kept, Err(Unread::Gone));
        match kept {
            Ok(mut handle) => {
                let mut state = lock(&shared.state);
                reconcile_handle_encoding(&state, &request_id, &mut handle);
                state.kept.keep(request_id.clone(), Ok(handle));
                state.staged.remove(browser_id(&request_id));
            }
            Err(Unread::PastLimit(exceeded)) => {
                let mut state = lock(&shared.state);
                state.kept.keep(request_id.clone(), Err(exceeded));
                state.staged.remove(browser_id(&request_id));
            }
            Err(Unread::Gone) => {}
        }
        for waiter in matched {
            // A body past the limits is no body the browser dropped: the
            // request finished, and `response.body` raises the limit.
            let answer = if gone {
                Err(unavailable(&request.url, &request_id, waiter.form))
            } else {
                Ok(PageExchange {
                    request: request.clone(),
                    response: response.clone(),
                })
            };
            let _ = waiter.answer.send(answer);
        }
    });
}

/// One frame of the socket `web_socket_id`: text, or bytes in Base64,
/// which the browser already gives.
fn frame_of(page_id: &PageId, web_socket_id: String, frame: SocketFrame) -> WebSocketFrame {
    WebSocketFrame {
        page_id: page_id.clone(),
        web_socket_id,
        payload: frame.payload,
        binary: frame.binary,
    }
}

#[cfg(test)]
pub(crate) mod tests;
