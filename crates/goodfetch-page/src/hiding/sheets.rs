//! A page's hiding sheets on Chromium (ADRs 0047 and 0048): one style
//! sheet per document, made with `CSS.createStyleSheet`, which no element of
//! the document owns, so the site's `document.styleSheets` never holds it.
//! Live hiding and the Consent prompt runner each write their part of it
//! here, in any frame of the page, out-of-process iframes' targets included;
//! [`Documents`] decides what each change sends, and the page's sender, a
//! task of its Run's, sends the changes one at a time in the order they were
//! made, so no lock is held while their commands go out.

use std::sync::Arc;

use crate::sync::{Mutex, MutexGuard};

use goodfetch_engine::run_identity::RunIdentity;
use tokio::sync::{mpsc, oneshot};

use super::documents::{Documents, FrameId, Key, Part, Write};
use crate::cdp::driver::PageDriver;
use crate::cdp::{CdpPage, NotTaken, TargetSession};

/// How many changes wait for the page's sender, at most, before the next
/// waits for room.
const QUEUED: usize = 16;

/// One page's hiding sheets.
pub(crate) struct Sheets {
    /// The page's own document.
    page: Key,
    documents: Arc<Mutex<Documents>>,
    /// The changes the page's sender sends, in the order they were made, so
    /// the browser gets each document's texts in the order they were set.
    changes: mpsc::Sender<Queued>,
}

/// One change of a page's sheets, and where its outcome goes once sent.
struct Queued {
    change: Change,
    sent: oneshot::Sender<Result<Option<String>, NotTaken>>,
}

/// What a change of a page's sheets does.
enum Change {
    /// Sets a part of a document's sheet; with an order, only when no
    /// change of the same part of the same document with a later order was
    /// sent before it.
    Set {
        key: Key,
        part: Part,
        text: String,
        order: Option<u64>,
    },
    /// Starts live hiding in a document; with a loader, only in that load's
    /// document.
    Release { key: Key, loader: Option<String> },
    /// Empties every document's sheet but those of the frame a click goes
    /// in and of the page itself.
    Lift { key: Key },
    /// Gives every lifted document its whole sheet again.
    Restore,
    /// Lifts the runner's rules of the selectors from a document's sheet
    /// until its next load.
    LiftConsent { key: Key, selectors: Vec<String> },
}

/// The page's sender: it sends each change's commands, one change at a
/// time.
struct Sender {
    cdp: CdpPage,
    /// The page's own document.
    page: Key,
    documents: Arc<Mutex<Documents>>,
}

impl Sheets {
    /// The hiding sheets of the page `driver` drives for the Run of
    /// `identity`, whose sender runs as a task of the Run's until the
    /// sheets go.
    pub(crate) fn new(driver: &PageDriver, identity: &RunIdentity) -> Self {
        let page = driver.main_document_key();
        let documents = Arc::new(Mutex::new(Documents::default()));
        let (changes, mut queued) = mpsc::channel::<Queued>(QUEUED);
        let mut sender = Sender {
            cdp: CdpPage::of(driver),
            page: page.clone(),
            documents: Arc::clone(&documents),
        };
        let live = identity.owner().child_token();
        identity.spawn(async move {
            loop {
                let Queued { change, sent } = tokio::select! {
                    () = live.cancelled() => break,
                    queued = queued.recv() => match queued {
                        Some(queued) => queued,
                        None => break,
                    },
                };
                let outcome = tokio::select! {
                    biased;
                    () = live.cancelled() => break,
                    outcome = sender.apply(change) => outcome,
                };
                // A caller that went waits for no outcome.
                let _ = sent.send(outcome);
            }
            queued.close();
            while queued.recv().await.is_some() {}
        });
        Self {
            page,
            documents,
            changes,
        }
    }

    /// The page's own target's `DOM` and `CSS` domains are on already.
    pub(crate) fn styled_main(&self) {
        self.documents().styled(&self.page.0);
    }

    /// `frame` of the page's own target committed the document of `loader`,
    /// which starts with an empty sheet.
    pub(crate) fn navigated_in_page(&self, frame: &FrameId, loader: &str) {
        self.documents().navigated(&self.page.0, frame, loader);
    }

    /// `frame` of `session` committed the document of `loader`, which starts
    /// with an empty sheet.
    pub(crate) fn navigated(&self, session: &TargetSession, frame: &FrameId, loader: &str) {
        self.documents().navigated(session, frame, loader);
    }

    /// The iframe target `session` detached.
    pub(crate) fn forget_session(&self, session: &TargetSession) {
        self.documents().forget_session(session);
    }

    /// `frame` of `session` detached.
    pub(crate) fn forget_frame(&self, session: &TargetSession, frame: &FrameId) {
        self.documents().forget_frame(session, frame);
    }

    /// Sets `part` of the sheet of `frame`'s document on `session` to
    /// `text`, the sheet made on the document's first rule and its target's
    /// domains enabled first; with `order`, only when no change of that part
    /// with a later order was sent before it.
    ///
    /// # Errors
    ///
    /// The browser's failure when the document went or a domain was
    /// refused, and [`NotTaken::gone`] once the page's Run stopped its
    /// sender.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future once the change is queued leaves it to be sent
    /// all the same.
    pub(crate) async fn set(
        &self,
        (session, frame): (&TargetSession, &FrameId),
        part: Part,
        text: String,
        order: Option<u64>,
    ) -> Result<(), NotTaken> {
        self.queue(Change::Set {
            key: (session.clone(), frame.clone()),
            part,
            text,
            order,
        })
        .await
        .map(|_| ())
    }

    /// Sets [`Part::Consent`] of the sheet of `frame`'s document on `session`
    /// to `text`, returning `Ok(Some(effective_consent_text))` ONLY when a real
    /// CDP stylesheet write succeeded (carrying the post-lift consent text that
    /// actually went to the browser) and `Ok(None)` when the update was a no-op
    /// or suppressed while lifted.
    ///
    /// # Errors
    ///
    /// As [`Self::set`].
    pub(crate) async fn set_consent(
        &self,
        (session, frame): (&TargetSession, &FrameId),
        text: String,
        order: Option<u64>,
    ) -> Result<Option<String>, NotTaken> {
        self.queue(Change::Set {
            key: (session.clone(), frame.clone()),
            part: Part::Consent,
            text,
            order,
        })
        .await
    }

    /// Sets `part` of the sheet of `frame`'s document on the page's own target
    /// to `text`.
    ///
    /// # Errors
    ///
    /// As [`Self::set`].
    pub(crate) async fn set_in_page(
        &self,
        frame: &FrameId,
        part: Part,
        text: String,
        order: Option<u64>,
    ) -> Result<(), NotTaken> {
        self.set((&self.page.0, frame), part, text, order).await
    }

    /// Starts live hiding in the sheet of `frame`'s document on the page's own
    /// target; with `loader`, only in the document of that load.
    ///
    /// # Errors
    ///
    /// As [`Self::set`].
    pub(crate) async fn release_in_page(
        &self,
        frame: &FrameId,
        loader: Option<&str>,
    ) -> Result<(), NotTaken> {
        self.release(&self.page.0, frame, loader).await
    }

    /// Starts live hiding in the sheet of `frame`'s document on `session`,
    /// which waited for the Consent prompt runner's first pass there; with
    /// `loader`, only in the document of that load.
    ///
    /// # Errors
    ///
    /// As [`Self::set`].
    pub(crate) async fn release(
        &self,
        session: &TargetSession,
        frame: &FrameId,
        loader: Option<&str>,
    ) -> Result<(), NotTaken> {
        self.queue(Change::Release {
            key: (session.clone(), frame.clone()),
            loader: loader.map(ToOwned::to_owned),
        })
        .await
        .map(|_| ())
    }

    /// The selectors of the rules the Consent prompt runner hides prompts
    /// with in the page's main document, which extraction removes too
    /// (ADR 0048).
    pub(crate) fn runner_hidden(&self) -> Vec<String> {
        self.documents().consent_selectors(&self.page)
    }

    /// The selectors of [`Self::runner_hidden`] that still hide there: those
    /// the guard did not lift.
    pub(crate) fn runner_applied(&self) -> Vec<String> {
        self.documents().consent_applied(&self.page)
    }

    /// Lifts the runner's rules of `selectors` from the sheet of the page's
    /// main document until its next load, whatever the runner sets there
    /// meanwhile, as the guard found them hiding an action's target.
    ///
    /// # Errors
    ///
    /// As [`Self::set`].
    pub(crate) async fn lift_runner(&self, selectors: Vec<String>) -> Result<(), NotTaken> {
        self.queue(Change::LiftConsent {
            key: self.page.clone(),
            selectors,
        })
        .await
        .map(|_| ())
    }

    /// Empties every other document's sheet while a click in `frame` of
    /// `session` goes in, so no hidden owner swallows it, until
    /// [`Self::restore`]; nothing for a click in the page's own frame.
    pub(crate) async fn lift(&self, session: &TargetSession, frame: &FrameId) {
        let _ = self
            .queue(Change::Lift {
                key: (session.clone(), frame.clone()),
            })
            .await;
    }

    /// Gives every document lifted for a click its whole sheet again.
    pub(crate) async fn restore(&self) {
        let _ = self.queue(Change::Restore).await;
    }

    /// Hands `change` to the page's sender and waits until it was sent.
    async fn queue(&self, change: Change) -> Result<Option<String>, NotTaken> {
        let (sent, outcome) = oneshot::channel();
        if self.changes.send(Queued { change, sent }).await.is_err() {
            return Err(NotTaken::gone());
        }
        outcome.await.unwrap_or_else(|_| Err(NotTaken::gone()))
    }

    /// The documents, for one step of bookkeeping.
    fn documents(&self) -> MutexGuard<'_, Documents> {
        locked(&self.documents)
    }
}

/// `documents`, for one step of bookkeeping.
fn locked(documents: &Mutex<Documents>) -> MutexGuard<'_, Documents> {
    documents.lock()
}

impl Sender {
    /// Sends what `change` asks the browser for.
    async fn apply(&mut self, change: Change) -> Result<Option<String>, NotTaken> {
        let (write, effective_consent) = match change {
            Change::Set {
                key,
                part,
                text,
                order,
            } => {
                let mut documents = self.documents();
                if order.is_some_and(|order| !documents.ordered(&key, part, order)) {
                    return Ok(None);
                }
                let write = documents.set(&key, part, text);
                let effective_consent = (part == Part::Consent && write.is_some())
                    .then(|| documents.effective_consent_text(&key));
                (write, effective_consent)
            }
            Change::Release { key, loader } => {
                (self.documents().release(&key, loader.as_deref()), None)
            }
            Change::LiftConsent { key, selectors } => {
                (self.documents().lift_consent(&key, &selectors), None)
            }
            Change::Lift { key } => {
                let writes = self.documents().lift(&key, &self.page);
                return self.send_each(writes).await.map(|()| None);
            }
            Change::Restore => {
                let writes = self.documents().restore();
                return self.send_each(writes).await.map(|()| None);
            }
        };
        match write {
            Some(write) => self.send(write).await.map(|()| effective_consent),
            None => Ok(None),
        }
    }

    /// Sends each of `writes`, whatever the others did.
    async fn send_each(&self, writes: Vec<Write>) -> Result<(), NotTaken> {
        for write in writes {
            let _ = self.send(write).await;
        }
        Ok(())
    }

    /// The documents, for one step of bookkeeping.
    fn documents(&self) -> MutexGuard<'_, Documents> {
        locked(&self.documents)
    }

    /// Sends `write`'s commands and records what they did; a sheet the
    /// browser no longer knows, as its document went before the page's
    /// listeners saw it go, is made again once.
    async fn send(&self, write: Write) -> Result<(), NotTaken> {
        let mut sent = self.commands(&write).await;
        if sent.is_err() && write.sheet.is_some() {
            sent = self
                .commands(&Write {
                    sheet: None,
                    ..write.clone()
                })
                .await;
        }
        match &sent {
            Ok(sheet) => self.documents().written(&write, sheet.clone()),
            Err(_) => self.documents().failed(&write),
        }
        sent.map(drop)
    }

    /// `write`'s commands; the document's sheet.
    async fn commands(&self, write: &Write) -> Result<String, NotTaken> {
        let (session, frame) = &write.key;
        if write.enable {
            self.cdp.take_styles(session).await?;
        }
        let sheet = match &write.sheet {
            Some(sheet) => sheet.clone(),
            None => self.cdp.create_style_sheet((session, frame)).await?,
        };
        self.cdp
            .set_style_sheet((session, &sheet), write.text.clone())
            .await?;
        Ok(sheet)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use goodfetch_test_support::{TestEnv, runtime};
    use tokio::sync::oneshot;

    use super::{Change, Queued, Sheets};
    use crate::live_run::{LiveRun, played_page};

    /// Issue 2594: a send permit reserved on `Sheets`'s mailbox before the Run
    /// cancels still resolves its caller's oneshot once sent while `Sheets`
    /// lives.
    #[test]
    fn a_permit_reserved_before_sheets_stops_still_resolves() {
        let env = TestEnv::new();
        let resolved = runtime().block_on(async {
            let (live, served) = LiveRun::start(&env).await;
            let (driver, played, page_served) = played_page();

            let ((), (), result) = tokio::join!(served, page_served, async move {
                let sheets = Sheets::new(&driver, &live.run.identity);
                let permit = sheets.changes.reserve().await.unwrap();
                // Dropping `live` releases the Run, cancelling its owner token.
                drop(live);
                tokio::task::yield_now().await;
                tokio::task::yield_now().await;
                tokio::task::yield_now().await;

                let (sent, outcome) = oneshot::channel();
                permit.send(Queued {
                    change: Change::Restore,
                    sent,
                });
                let result = tokio::time::timeout(Duration::from_secs(1), outcome).await;
                drop((sheets, driver, played));
                result
            });
            result
        });

        assert!(
            matches!(resolved, Ok(Err(_))),
            "reserved permit sent after Sheets stopped must resolve, got {resolved:?}"
        );
    }
}
