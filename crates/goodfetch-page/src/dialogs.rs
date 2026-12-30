//! A page's JavaScript dialogs (spec #577's `dialogs`; ADRs 0081 and 0085),
//! which its owner holds (ADR 0146): each open page has one reader of its
//! dialogs, which asks the page's dialog handlers about each one, the latest
//! armed first, through `dialog.handle`, and answers the browser with the
//! first `dialog.accept` or `dialog.dismiss` it gets. A handler that ends
//! without answering falls
//! through to the one armed before; past the last one, or with none, the
//! dialog gets Playwright's default: an `alert`, `confirm` or `prompt` is
//! dismissed, and a `beforeunload` dialog accepted, so a page never stalls
//! on a dialog no handler answers (pitfall B16). A handler whose reply is a
//! failure gives the dialog its default unless it answered already, is
//! removed, ends its subscription with `page_handler_failed`, and leaves
//! that failure for the call the dialog blocked, or else the page's next
//! call ([`PageDialogs::take_failure`]). Each dialog is named `dialog-<n>`,
//! numbered from 1 by the engine; once it is answered or closed, any later
//! answer raises `dialog_already_handled`.
//!
//! An open dialog blocks its page's input, and the gesture that opened it
//! waits for it to close: the reader answers dialogs beside every call, in
//! no page's turn (ADR 0085). A dialog of an out-of-process frame is its
//! frame target's, which no reader follows yet.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use crate::sync::{AtomicU64, Mutex, MutexGuard, Ordering, StaticAtomicU32 as AtomicU32};

use goodfetch_engine::CallError;
use goodfetch_engine::client::{Client, ClientRequestError, Sent};
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_trace::{HandlerFailureEntry, RunTrace, handler_exception};
use goodfetch_protocol::jsonrpc::RequestId;
use goodfetch_protocol::page::PageId;
use goodfetch_protocol::page::dialog::{
    DIALOG_ALREADY_HANDLED, DIALOG_HANDLE, Dialog, DialogAlreadyHandledDetails, DialogHandleParams,
    DialogHandled, DialogId, DialogType, DialogsEnded,
};
use goodfetch_protocol::page::route::{PAGE_HANDLER_FAILED, PageHandler, PageHandlerFailedDetails};
use goodfetch_protocol::run::RunId;
use tokio::sync::{mpsc, oneshot, watch};

/// Maximum number of recent dialog ID -> `(RunId, PageId)` mappings retained so
/// `dialog.accept`/`dialog.dismiss` resolve their Run even if the dialog slot
/// already settled before dispatch finishes building its Timeline tracker.
const MAX_RECENT_DIALOGS: usize = 4096;

use crate::cdp::{CdpPage, DialogEvent, DialogEvents, OpenedDialog};
use crate::errors::{Closed, closed, page_closed};

/// Locks `mutex`, panicking and ending its owner if an earlier panic
/// interrupted its state (ADR 0148).
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock()
}

/// An answer to a dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    /// Accept it, a prompt with this text, or else its default value.
    Accept(Option<String>),
    /// Dismiss it.
    Dismiss,
}

/// An answer on its way to its dialog, with where its reply goes.
type Delivered = (Answer, oneshot::Sender<Result<(), CallError>>);

/// The open dialogs' slots, by the number the engine gives each, which
/// every answer reaches as its call arrives. Clones share them.
#[derive(Clone, Default)]
pub(crate) struct Dialogs {
    shared: Arc<Shared>,
}

#[derive(Default)]
struct RecentDialogs {
    order: VecDeque<u64>,
    owners: BTreeMap<u64, (RunId, String)>,
}

impl RecentDialogs {
    fn insert(&mut self, number: u64, run_id: RunId, page_id: String) {
        if self.owners.insert(number, (run_id, page_id)).is_none() {
            self.order.push_back(number);
            while self.order.len() > MAX_RECENT_DIALOGS {
                if let Some(evicted) = self.order.pop_front() {
                    self.owners.remove(&evicted);
                }
            }
        }
    }
}

#[derive(Default)]
struct Shared {
    /// The last dialog number given.
    given: AtomicU64,
    /// Each open dialog's slot, by its number.
    slots: Mutex<BTreeMap<u64, mpsc::Sender<Delivered>>>,
    /// Bounded recent `(RunId, PageId)` ownership table for `dialog_id`s.
    recent: Mutex<RecentDialogs>,
}

/// One page's dialog handlers, which a call arms as it arrives and its
/// reader asks. Clones share them.
#[derive(Clone)]
pub(crate) struct PageDialogs {
    page: Arc<OfPage>,
}

struct OfPage {
    /// The Page ID of the request the page serves now, which its dialogs
    /// and errors name (ADR 0146): its request part's one cell.
    page_id: watch::Receiver<PageId>,
    /// Its handlers, in the order they were armed.
    handlers: Mutex<Vec<Arc<Handler>>>,
    /// The first failure a handler left for the page's next call.
    failure: Mutex<Option<CallError>>,
    /// Number of dialogs currently open on this page (ADR 0143 health check).
    open_dialogs: AtomicU32,
    closed: watch::Sender<bool>,
    trace: Option<RunTrace>,
}

/// One dialog handler: the Client that answers and the call whose
/// subscription it is.
struct Handler {
    client: Client,
    call: RequestId,
    /// Where its failure goes, once: its subscription's end.
    failed: Mutex<Option<oneshot::Sender<CallError>>>,
}

impl OfPage {
    /// The Page ID of the request the page serves now.
    fn page_id(&self) -> PageId {
        self.page_id.borrow().clone()
    }
}

impl Handler {
    fn fail(&self, error: CallError) {
        if let Some(failed) = lock(&self.failed).take() {
            let _ = failed.send(error);
        }
    }
}

impl PageDialogs {
    /// Arms a dialog handler on the page, answered by `client` for its call
    /// `call`, as the latest; `closed` when the page is.
    pub(crate) fn arm(&self, client: &Client, call: &RequestId) -> Result<Armed, CallError> {
        let (failed, ended) = oneshot::channel();
        let handler = Arc::new(Handler {
            client: client.clone(),
            call: call.clone(),
            failed: Mutex::new(Some(failed)),
        });
        let closed = self.page.closed.subscribe();
        {
            // A close tells `closed` first, so one this arming does not see
            // clears the handlers after it.
            let mut handlers = lock(&self.page.handlers);
            if *closed.borrow() {
                return Err(page_closed(&self.page.page_id()));
            }
            handlers.push(Arc::clone(&handler));
        }
        Ok(Armed {
            dialogs: self.clone(),
            handler,
            ended,
            closed,
        })
    }

    /// The failure a dialog handler left on the page for its next call;
    /// none once the page is closed.
    pub(crate) fn take_failure(&self) -> Option<CallError> {
        if *self.page.closed.borrow() {
            return None;
        }
        lock(&self.page.failure).take()
    }

    /// Whether this page currently has a JavaScript dialog open (ADR 0143).
    pub(crate) fn has_open_dialog(&self) -> bool {
        self.page.open_dialogs.load(Ordering::Acquire) > 0
    }

    /// The page goes: its handlers' subscriptions end.
    pub(crate) fn close(&self) {
        self.page.closed.send_replace(true);
        lock(&self.page.handlers).clear();
    }

    /// The page's request part was replaced (ADR 0146): the earlier
    /// request's handlers go, their subscriptions ending as at the page's
    /// close, and the failure one left goes with them.
    pub(crate) fn replace_request(&self) {
        let earlier = std::mem::take(&mut *lock(&self.page.handlers));
        for handler in &earlier {
            // Its subscription ends without a failure once this goes.
            drop(lock(&handler.failed).take());
        }
        lock(&self.page.failure).take();
    }

    fn latest_first(&self) -> Vec<Arc<Handler>> {
        lock(&self.page.handlers).iter().rev().cloned().collect()
    }

    fn remove(&self, handler: &Arc<Handler>) {
        lock(&self.page.handlers).retain(|armed| !Arc::ptr_eq(armed, handler));
    }

    /// Records a failed or malformed dialog handler invocation on the Run
    /// trace Timeline and awaits its write.
    async fn record_handler_failure_timeline(
        &self,
        url: &str,
        code: &str,
        message: &str,
        details: Option<&serde_json::Map<String, serde_json::Value>>,
    ) {
        if let Some(trace) = &self.page.trace
            && trace.is_timeline_active()
        {
            let exception = handler_exception(details, code, message, &[PAGE_HANDLER_FAILED.name]);
            let _ = trace
                .record_handler_failure(HandlerFailureEntry {
                    name: Some("dialog".to_owned()),
                    operation: Some(DIALOG_HANDLE.name.to_owned()),
                    page_id: Some(self.page.page_id().0),
                    url: Some(url.to_owned()),
                    outcome: PAGE_HANDLER_FAILED.name.to_owned(),
                    exception,
                    message: None,
                })
                .await;
        }
    }

    /// `handler` failed on a dialog of the document at `url`: it goes, its
    /// subscription ends, and its failure waits for the page's next call.
    async fn handler_failed(
        &self,
        handler: &Arc<Handler>,
        url: &str,
        code: &str,
        message: &str,
        details: Option<&serde_json::Map<String, serde_json::Value>>,
    ) {
        self.record_handler_failure_timeline(url, code, message, details)
            .await;
        handler.fail(handler_failed(url, message));
        self.remove(handler);
        lock(&self.page.failure).get_or_insert(handler_failed(url, message));
    }
}

/// An armed dialog handler, as its subscription holds it: dropped, it takes
/// the handler out of its page's.
pub(crate) struct Armed {
    dialogs: PageDialogs,
    handler: Arc<Handler>,
    ended: oneshot::Receiver<CallError>,
    closed: watch::Receiver<bool>,
}

impl Armed {
    /// Waits for the subscription's end: its handler's failure, or its page
    /// closing.
    ///
    /// # Errors
    ///
    /// The handler's failure, `page_handler_failed`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future, as a `$/cancel` does, removes the handler.
    pub(crate) async fn ended(mut self) -> Result<DialogsEnded, CallError> {
        tokio::select! {
            failed = &mut self.ended => match failed {
                Ok(error) => Err(error),
                Err(_) => Ok(DialogsEnded {}),
            },
            _ = self.closed.wait_for(|closed| *closed) => Ok(DialogsEnded {}),
        }
    }
}

impl Drop for Armed {
    fn drop(&mut self) {
        if let Some(mut handlers) = self.dialogs.page.handlers.lock_on_drop() {
            handlers.retain(|armed| !Arc::ptr_eq(armed, &self.handler));
        }
    }
}

/// One open dialog's slot, which its reader takes answers from; dropped,
/// it closes.
struct Slot {
    number: u64,
    answers: mpsc::Receiver<Delivered>,
    shared: Arc<Shared>,
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(mut slots) = self.shared.slots.lock_on_drop() {
            slots.remove(&self.number);
        }
    }
}

impl Dialogs {
    /// Starts answering, on a task of `run`, the dialogs of the page
    /// whose request's Page ID `page_id` holds, which `cdp` reaches, from
    /// now.
    pub(crate) fn start(
        &self,
        page_id: watch::Receiver<PageId>,
        cdp: CdpPage,
        run: &RunIdentity,
        trace: Option<RunTrace>,
    ) -> PageDialogs {
        let state_owner = run.owner().state_owner();
        let dialogs = PageDialogs {
            page: Arc::new(OfPage {
                page_id,
                handlers: Mutex::owned(Vec::new(), state_owner.clone()),
                failure: Mutex::owned(None, state_owner),
                open_dialogs: AtomicU32::new(0),
                closed: watch::Sender::new(false),
                trace,
            }),
        };
        let events = cdp.dialog_events();
        let reader = Reader {
            shared: Arc::clone(&self.shared),
            dialogs: dialogs.clone(),
            cdp,
            run: run.clone(),
        };
        run.spawn(reader.read(events));
        dialogs
    }

    /// Resolves the owning `(RunId, Option<page_id>)` for `dialog_id`
    /// (`dialog-<n>`), if known.
    pub(crate) fn run_of(&self, dialog_id: &str) -> Option<(RunId, Option<String>)> {
        let number = dialog_id.strip_prefix("dialog-")?.parse::<u64>().ok()?;
        let recent = lock(&self.shared.recent);
        recent
            .owners
            .get(&number)
            .map(|(run_id, page_id)| (run_id.clone(), Some(page_id.clone())))
    }

    /// Delivers `answer` to the dialog `dialog_id`, and answers once the
    /// page closed the dialog.
    ///
    /// # Errors
    ///
    /// `dialog_already_handled` when the dialog was answered or closed, or
    /// an answer to it waits already.
    pub(crate) fn answer(
        &self,
        dialog_id: &DialogId,
        answer: Answer,
    ) -> Result<impl Future<Output = Result<(), CallError>> + use<>, CallError> {
        let number = dialog_id
            .0
            .strip_prefix("dialog-")
            .and_then(|number| number.parse::<u64>().ok())
            .ok_or_else(|| already_handled(dialog_id))?;
        let (reply, replied) = oneshot::channel();
        let delivered = lock(&self.shared.slots)
            .get(&number)
            .is_some_and(|slot| slot.try_send((answer, reply)).is_ok());
        if !delivered {
            return Err(already_handled(dialog_id));
        }
        let dialog_id = dialog_id.clone();
        Ok(async move {
            replied
                .await
                .unwrap_or_else(|_| Err(already_handled(&dialog_id)))
        })
    }
}

/// One page's reader of its dialogs.
struct Reader {
    shared: Arc<Shared>,
    dialogs: PageDialogs,
    /// The primitives the page's dialogs are read and answered by.
    cdp: CdpPage,
    run: RunIdentity,
}

/// How asking one handler about a dialog ended.
enum Asked {
    /// It fell through, to the handler before.
    Through,
    /// The dialog is settled: answered, given its default, or closed.
    Settled,
    /// The handler failed before it answered: the dialog gets its default.
    Failed,
}

impl Reader {
    /// Reads the page's dialogs until the page leaves the engine or its
    /// target goes, answering each one it opens before the next.
    async fn read(self, mut events: DialogEvents) {
        let mut closed = self.dialogs.page.closed.subscribe();
        loop {
            let event = tokio::select! {
                biased;
                _ = closed.wait_for(|closed| *closed) => return,
                event = events.next() => event,
            };
            match event {
                Some(DialogEvent::Opened(opened)) => self.answer_dialog(&opened, &mut events).await,
                Some(DialogEvent::Closed) => {}
                None => return,
            }
        }
    }

    /// Asks the page's handlers about the dialog `opened`, the latest
    /// first, and answers the browser with the first answer, or the
    /// dialog's default.
    async fn answer_dialog(&self, opened: &OpenedDialog, events: &mut DialogEvents) {
        struct OpenGuard<'a>(&'a AtomicU32);
        impl Drop for OpenGuard<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }
        self.dialogs
            .page
            .open_dialogs
            .fetch_add(1, Ordering::AcqRel);
        let _open = OpenGuard(&self.dialogs.page.open_dialogs);
        for handler in self.dialogs.latest_first() {
            match self.ask(&handler, opened, events).await {
                Asked::Through => {}
                Asked::Settled => return,
                Asked::Failed => break,
            }
        }
        let default = if opened.dialog.kind == DialogType::BeforeUnload {
            Answer::Accept(None)
        } else {
            Answer::Dismiss
        };
        let _ = self.close_dialog(&opened.dialog, default).await;
    }

    /// Asks `handler` about the dialog `opened`, and acts on its first
    /// answer.
    async fn ask(
        &self,
        handler: &Arc<Handler>,
        opened: &OpenedDialog,
        events: &mut DialogEvents,
    ) -> Asked {
        let number = self.shared.given.fetch_add(1, Ordering::Relaxed) + 1;
        let page_id = self.dialogs.page.page_id();
        lock(&self.shared.recent).insert(number, self.run.id().clone(), page_id.0.clone());
        let (sender, answers) = mpsc::channel(1);
        lock(&self.shared.slots).insert(number, sender);
        let mut slot = Slot {
            number,
            answers,
            shared: Arc::clone(&self.shared),
        };
        let params = DialogHandleParams {
            id: handler.call.clone(),
            dialog_id: DialogId(format!("dialog-{number}")),
            page_id,
            dialog: opened.dialog.clone(),
        };
        let Ok(mut sent) = handler
            .client
            .send::<DialogHandled>(&DIALOG_HANDLE, &params)
            .await
        else {
            // Its Connection ended: no handler answers there any more.
            self.dialogs.remove(handler);
            return Asked::Through;
        };
        loop {
            tokio::select! {
                biased;
                Some((answer, reply)) = slot.answers.recv() => {
                    drop(slot);
                    let _ = reply.send(self.close_dialog(&opened.dialog, answer).await);
                    self.watch(handler, &opened.url, sent);
                    return Asked::Settled;
                }
                ended = sent.answer() => {
                    return match ended {
                        Err(ClientRequestError::Failed {
                            code,
                            message,
                            details,
                            ..
                        }) => {
                            self.dialogs
                                .handler_failed(
                                    handler,
                                    &opened.url,
                                    &code,
                                    &message,
                                    Some(&details),
                                )
                                .await;
                            Asked::Failed
                        }
                        Err(ClientRequestError::Gone) => {
                            self.dialogs.remove(handler);
                            Asked::Through
                        }
                        // Ended without an answer: it falls through.
                        Ok(DialogHandled {}) => Asked::Through,
                        Err(ClientRequestError::Malformed(message)) => {
                            tracing::warn!(%message, "a dialog handler's reply was not read, so it falls through");
                            self.dialogs
                                .record_handler_failure_timeline(
                                    &opened.url,
                                    PAGE_HANDLER_FAILED.name,
                                    &message,
                                    None,
                                )
                                .await;
                            Asked::Through
                        }
                    };
                }
                event = events.next() => match event {
                    // The page closed the dialog itself, as a navigation
                    // does, or its target went: no answer is due.
                    Some(DialogEvent::Closed) | None => return Asked::Settled,
                    Some(DialogEvent::Opened(_)) => {}
                },
            }
        }
    }

    /// Watches the handler that answered until it ends: one that fails
    /// then still loses its handler and leaves its failure.
    fn watch(&self, handler: &Arc<Handler>, url: &str, mut sent: Sent<DialogHandled>) {
        let (handler, dialogs, url) = (Arc::clone(handler), self.dialogs.clone(), url.to_owned());
        self.run.spawn(async move {
            match sent.answer().await {
                Err(ClientRequestError::Failed {
                    code,
                    message,
                    details,
                    ..
                }) => {
                    dialogs
                        .handler_failed(&handler, &url, &code, &message, Some(&details))
                        .await;
                }
                Err(ClientRequestError::Malformed(message)) => {
                    tracing::warn!(%message, "a dialog handler's reply was not read");
                    dialogs
                        .record_handler_failure_timeline(
                            &url,
                            PAGE_HANDLER_FAILED.name,
                            &message,
                            None,
                        )
                        .await;
                }
                Ok(_) | Err(ClientRequestError::Gone) => {}
            }
        });
    }

    /// Closes `dialog` with `answer`.
    async fn close_dialog(&self, dialog: &Dialog, answer: Answer) -> Result<(), CallError> {
        let (accept, prompt_text) = match answer {
            Answer::Accept(text) => (
                true,
                (dialog.kind == DialogType::Prompt)
                    .then(|| text.unwrap_or_else(|| dialog.default_value.clone())),
            ),
            Answer::Dismiss => (false, None),
        };
        self.cdp
            .answer_dialog(accept, prompt_text)
            .await
            .map_err(|failure| {
                tracing::debug!(%failure, "a dialog closed before its answer reached it");
                dialog_gone(&self.dialogs.page.page_id())
            })
    }
}

/// `page_handler_failed` for a dialog handler that failed on a dialog of
/// the document at `url`.
fn handler_failed(url: &str, message: &str) -> CallError {
    CallError::new(
        &PAGE_HANDLER_FAILED,
        format!("a dialog handler failed on a dialog of {url}: {message}"),
        &PageHandlerFailedDetails {
            handler: PageHandler::Dialog,
            url: url.to_owned(),
            failure: message.to_owned(),
        },
    )
}

/// `dialog_already_handled` for `dialog_id`.
fn already_handled(dialog_id: &DialogId) -> CallError {
    CallError::new(
        &DIALOG_ALREADY_HANDLED,
        format!(
            "the dialog `{}` was answered already, or it closed",
            dialog_id.0
        ),
        &DialogAlreadyHandledDetails {
            dialog_id: dialog_id.clone(),
        },
    )
}

/// The failure of an answer the page's dialog could no longer take.
fn dialog_gone(page_id: &PageId) -> CallError {
    closed(
        Closed::Page(page_id),
        format!(
            "the dialog of the page `{}` closed before its answer reached it",
            page_id.0
        ),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use goodfetch_counted_work::CountedWork;
    use goodfetch_engine::mask::{Masks, Redaction};
    use goodfetch_engine::run_trace::{RunTrace, TimelineRead, read_timeline};
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::jsonrpc::RequestId;
    use goodfetch_protocol::page::PageId;
    use goodfetch_protocol::page::dialog::DIALOG_HANDLE;
    use goodfetch_protocol::page::route::PAGE_HANDLER_FAILED;
    use goodfetch_protocol::run::RunId;
    use goodfetch_protocol::run_trace::TimelineKind;
    use goodfetch_test_support::{TestEnv, runtime};
    use serde_json::{Map, Value};
    use tokio::sync::watch;

    use super::{Dialogs, OfPage, PageDialogs};
    use crate::sync::Mutex;

    #[test]
    fn handler_failed_awaits_timeline_record_for_exception_and_malformed_and_tracks_recent_dialogs()
    {
        let env = TestEnv::new();
        let dialogs = Dialogs::default();
        dialogs.shared.recent.lock().insert(
            42,
            RunId::parse("run-dlg").unwrap(),
            "page-dlg".to_owned(),
        );
        assert_eq!(
            dialogs.run_of("dialog-42"),
            Some((
                RunId::parse("run-dlg").unwrap(),
                Some("page-dlg".to_owned())
            ))
        );
        assert_eq!(dialogs.run_of("not-a-dialog"), None);

        runtime().block_on(async {
            let (live, engine) = crate::live_run::LiveRun::start(&env).await;
            let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
            let trace = RunTrace::new(
                Arc::clone(&owner),
                env.folder(),
                Masks::new().for_run(Redaction::On),
                CountedWork::default(),
                true,
            );
            let (_tx, page_id) = watch::channel(PageId("page-dlg".to_owned()));
            let state_owner = owner.state_owner();
            let page_dialogs = PageDialogs {
                page: Arc::new(OfPage {
                    page_id,
                    handlers: Mutex::owned(Vec::new(), state_owner.clone()),
                    failure: Mutex::owned(None, state_owner),
                    open_dialogs: std::sync::atomic::AtomicU32::new(0),
                    closed: watch::Sender::new(false),
                    trace: Some(trace.clone()),
                }),
            };
            let armed = page_dialogs
                .arm(&live.client, &RequestId::Number(1))
                .expect("arm dialog handler");
            let handler = Arc::clone(&armed.handler);

            let mut details = Map::new();
            details.insert("exception_type".to_owned(), Value::from("ReferenceError"));
            details.insert(
                "exception_message".to_owned(),
                Value::from("dialog handler blew up"),
            );
            page_dialogs
                .handler_failed(
                    &handler,
                    "https://site.test/alert",
                    PAGE_HANDLER_FAILED.name,
                    "dialog handler blew up",
                    Some(&details),
                )
                .await;

            // Malformed reply path also awaits Timeline recording.
            page_dialogs
                .record_handler_failure_timeline(
                    "https://site.test/confirm",
                    PAGE_HANDLER_FAILED.name,
                    "invalid dialog reply JSON",
                    None,
                )
                .await;

            // Read BEFORE owner.stop() to prove handler_failed awaited the write.
            let timeline = read_timeline(TimelineRead {
                run_folder: env.folder(),
                indexed_segments: &[],
                no_trace: None,
                run_ended: false,
                after: None,
                limit: Some(20),
                kinds: Some(&[TimelineKind::Handler]),
            })
            .expect("read dialog handler timeline");
            assert_eq!(timeline.steps.len(), 2, "{:?}", timeline.steps);
            assert_eq!(
                timeline.steps[0].operation.as_deref(),
                Some(DIALOG_HANDLE.name)
            );
            assert_eq!(timeline.steps[0].page_id.as_deref(), Some("page-dlg"));
            assert_eq!(
                timeline.steps[0]
                    .exception
                    .as_ref()
                    .map(|e| (e.exception_type.as_str(), e.message.as_str())),
                Some(("ReferenceError", "dialog handler blew up"))
            );
            assert_eq!(
                timeline.steps[1]
                    .exception
                    .as_ref()
                    .map(|e| (e.exception_type.as_str(), e.message.as_str())),
                Some(("MalformedAnswer", "invalid dialog reply JSON"))
            );

            assert!(page_dialogs.take_failure().is_some());
            drop(armed);
            owner.stop().await;
            drop(live);
            engine.await;
        });
    }
}
