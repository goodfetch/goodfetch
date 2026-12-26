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

/// Outcome of [`Sheets::set_consent`], distinguishing stale out-of-order
/// updates, writes deferred while another frame's click holds a lift, no-ops,
/// and real CDP stylesheet writes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ConsentSheetOutcome {
    /// Discarded because a higher monotonic `order` already ran for this frame.
    Stale,
    /// Stored in `Documents`, but CDP write was deferred while another frame's
    /// click holds a lift; carries the frame's effective consent CSS.
    DeferredWhileLifted(String),
    /// No CDP write was needed (sheet already held this effective text);
    /// carries the frame's effective consent CSS.
    Unchanged(String),
    /// A real CDP stylesheet write succeeded; carries the effective consent CSS
    /// actually written to the browser.
    Written(String),
}

/// One frame's consent stylesheet restored over CDP by [`Sheets::restore`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RestoredConsent {
    /// Target session of the restored frame.
    pub(crate) session: TargetSession,
    /// Frame ID of the restored frame.
    pub(crate) frame_id: FrameId,
    /// Document loader when the restored write was planned.
    pub(crate) loader: Option<String>,
    /// Effective consent CSS now live in the browser for this frame.
    pub(crate) effective_consent: String,
    /// Monotonic consent sheet order of the restored consent text, if ordered.
    pub(crate) order: Option<u64>,
}

/// Internal result of one queued sheet change from [`Sender::apply`].
#[derive(Debug)]
enum Outcome {
    Consent(ConsentSheetOutcome),
    Restored(Vec<RestoredConsent>),
    Unit,
}

/// One change of a page's sheets, and where its outcome goes once sent.
struct Queued {
    change: Change,
    sent: oneshot::Sender<Result<Outcome, NotTaken>>,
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
    /// Appends a single consent-part hiding rule (Wall allowance, ADR 0052)
    /// without discarding existing consent rules.
    AppendConsent { key: Key, rule: String },
    /// Starts live hiding in a document once the runner's first pass settled;
    /// with a loader, only in that load's document.
    Release { key: Key, loader: Option<String> },
    /// Starts live hiding in a document when the 5 s cosmetic fallback timer
    /// expires, unless a Consent prompt was detected on that load (#4924).
    ReleaseFallback { key: Key, loader: String },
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

    /// Records that the Consent prompt runner detected a prompt on `frame` of
    /// `session` (optionally pinned to `loader`), blocking the 5 s cosmetic
    /// fallback timer from hiding the prompt before its Wall test settles
    /// (ADR 0048, 2026-12-12; #4924).
    pub(crate) fn consent_detected(
        &self,
        session: &TargetSession,
        frame: &FrameId,
        loader: Option<&str>,
    ) {
        self.documents()
            .consent_detected(&(session.clone(), frame.clone()), loader);
    }

    /// Records a detected Consent prompt on `frame` of the page's own target
    /// (#4924).
    pub(crate) fn consent_detected_in_page(&self, frame: &FrameId, loader: Option<&str>) {
        self.consent_detected(&self.page.0, frame, loader);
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
    /// to `text`, distinguishing stale out-of-order updates, writes deferred
    /// while lifted, no-ops, and real CDP stylesheet writes.
    ///
    /// # Errors
    ///
    /// As [`Self::set`].
    pub(crate) async fn set_consent(
        &self,
        (session, frame): (&TargetSession, &FrameId),
        text: String,
        order: Option<u64>,
    ) -> Result<ConsentSheetOutcome, NotTaken> {
        self.queue(Change::Set {
            key: (session.clone(), frame.clone()),
            part: Part::Consent,
            text,
            order,
        })
        .await
        .map(|outcome| match outcome {
            Outcome::Consent(consent) => consent,
            Outcome::Restored(_) | Outcome::Unit => ConsentSheetOutcome::Stale,
        })
    }

    /// Appends a single consent-part hiding rule to `frame`'s document on
    /// `session` (used when reading past a Consent wall under `wall.domains`,
    /// ADR 0052) without discarding existing consent rules.
    ///
    /// # Errors
    ///
    /// As [`Self::set`].
    pub(crate) async fn append_consent(
        &self,
        (session, frame): (&TargetSession, &FrameId),
        rule: String,
    ) -> Result<(), NotTaken> {
        self.queue(Change::AppendConsent {
            key: (session.clone(), frame.clone()),
            rule,
        })
        .await
        .map(|_| ())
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
    #[cfg(test)]
    pub(crate) async fn release_in_page(
        &self,
        frame: &FrameId,
        loader: Option<&str>,
    ) -> Result<(), NotTaken> {
        self.release(&self.page.0, frame, loader).await
    }

    /// Starts live hiding in the sheet of `frame`'s document on the page's own
    /// target after the 5 s cosmetic fallback timer expires, skipping release
    /// if a Consent prompt was detected on `loader` (#4924).
    ///
    /// # Errors
    ///
    /// As [`Self::set`].
    pub(crate) async fn release_fallback_in_page(
        &self,
        frame: &FrameId,
        loader: &str,
    ) -> Result<(), NotTaken> {
        self.queue(Change::ReleaseFallback {
            key: (self.page.0.clone(), frame.clone()),
            loader: loader.to_owned(),
        })
        .await
        .map(|_| ())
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

    /// Gives every document lifted for a click its whole sheet again, returning
    /// every frame whose restored stylesheet write succeeded over CDP along
    /// with its effective consent CSS and monotonic consent order.
    pub(crate) async fn restore(&self) -> Vec<RestoredConsent> {
        match self.queue(Change::Restore).await {
            Ok(Outcome::Restored(restored)) => restored,
            _ => Vec::new(),
        }
    }

    /// Hands `change` to the page's sender and waits until it was sent.
    async fn queue(&self, change: Change) -> Result<Outcome, NotTaken> {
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
    async fn apply(&mut self, change: Change) -> Result<Outcome, NotTaken> {
        match change {
            Change::Set {
                key,
                part,
                text,
                order,
            } => {
                let (write, deferred_while_lifted, effective_consent) = {
                    let mut documents = self.documents();
                    if order.is_some_and(|order| !documents.ordered(&key, part, order)) {
                        return Ok(if part == Part::Consent {
                            Outcome::Consent(ConsentSheetOutcome::Stale)
                        } else {
                            Outcome::Unit
                        });
                    }
                    let deferred_while_lifted = documents.is_lifted_for_other(&key);
                    let write = documents.set(&key, part, text);
                    let effective_consent =
                        (part == Part::Consent).then(|| documents.effective_consent_text(&key));
                    (write, deferred_while_lifted, effective_consent)
                };
                match write {
                    Some(write) => {
                        self.send(write).await?;
                        Ok(match effective_consent {
                            Some(css) => Outcome::Consent(ConsentSheetOutcome::Written(css)),
                            None => Outcome::Unit,
                        })
                    }
                    None => Ok(match effective_consent {
                        Some(css) if deferred_while_lifted => {
                            Outcome::Consent(ConsentSheetOutcome::DeferredWhileLifted(css))
                        }
                        Some(css) => Outcome::Consent(ConsentSheetOutcome::Unchanged(css)),
                        None => Outcome::Unit,
                    }),
                }
            }
            Change::AppendConsent { key, rule } => {
                let write = self.documents().append_consent(&key, rule);
                if let Some(write) = write {
                    self.send(write).await?;
                }
                Ok(Outcome::Unit)
            }
            Change::Release { key, loader } => {
                let write = self.documents().release(&key, loader.as_deref());
                if let Some(write) = write {
                    self.send(write).await?;
                }
                Ok(Outcome::Unit)
            }
            Change::ReleaseFallback { key, loader } => {
                let write = self.documents().release_fallback(&key, &loader);
                if let Some(write) = write {
                    self.send(write).await?;
                }
                Ok(Outcome::Unit)
            }
            Change::LiftConsent { key, selectors } => {
                let write = self.documents().lift_consent(&key, &selectors);
                if let Some(write) = write {
                    self.send(write).await?;
                }
                Ok(Outcome::Unit)
            }
            Change::Lift { key } => {
                let writes = self.documents().lift(&key, &self.page);
                self.send_each(writes).await?;
                Ok(Outcome::Unit)
            }
            Change::Restore => Ok(Outcome::Restored(self.apply_restore().await)),
        }
    }

    /// Restores every sheet lifted during a cross-frame click over CDP.
    async fn apply_restore(&self) -> Vec<RestoredConsent> {
        let planned: Vec<(Write, String, Option<u64>)> = {
            let mut documents = self.documents();
            let writes = documents.restore();
            writes
                .into_iter()
                .map(|write| {
                    let effective = documents.effective_consent_text(&write.key);
                    let order = documents.consent_order(&write.key);
                    (write, effective, order)
                })
                .collect()
        };
        let mut restored = Vec::new();
        for (write, effective_consent, order) in planned {
            let (session, frame_id) = write.key.clone();
            let loader = write.loader.clone();
            if self.send(write).await.is_ok() {
                restored.push(RestoredConsent {
                    session,
                    frame_id,
                    loader,
                    effective_consent,
                    order,
                });
            }
        }
        restored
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

    /// `Sheets::set_consent` distinguishes `Stale` (out-of-order lower sequence)
    /// and `DeferredWhileLifted` from `Written`, and `Sheets::restore` returns
    /// every frame whose deferred hiding sheet was subsequently written over CDP.
    #[expect(
        clippy::too_many_lines,
        reason = "drives ordered set_consent, stale rejection, lift deferral, and restore CDP round trips sequentially"
    )]
    #[test]
    fn set_consent_distinguishes_stale_and_deferred_while_lifted_and_restore_reports_written() {
        use serde_json::json;

        use super::{ConsentSheetOutcome, RestoredConsent};
        use crate::cdp::TargetSession;
        use crate::cdp::driver::replay::{self, FRAME};

        let env = TestEnv::new();
        runtime().block_on(async {
            let (live, mut served) = LiveRun::start(&env).await;
            let (driver, mut played, mut page_served) = played_page();
            let sheets = Sheets::new(&driver, &live.run.identity);
            sheets.styled_main();
            let main_session = driver.main_document_key().0;
            let main_frame = FRAME.to_owned();
            let child_session = TargetSession("child-session".to_owned());
            let child_frame = "child-frame".to_owned();
            sheets.navigated(&main_session, &main_frame, "loader-1");

            // 1. Order 2 writes final-hide CSS over CDP.
            let outcome_2 = {
                let write_fut = sheets.set_consent(
                    (&main_session, &main_frame),
                    "#banner { display: none !important; }".to_owned(),
                    Some(2),
                );
                tokio::pin!(write_fut);
                loop {
                    tokio::select! {
                        biased;
                        res = &mut write_fut => break res.expect("order 2 write succeeds"),
                        cmd = played.command() => {
                            match cmd["method"].as_str() {
                                Some("CSS.createStyleSheet") => {
                                    played
                                        .send(&[replay::answer(&cmd, json!({ "styleSheetId": "s1" }))])
                                        .await;
                                }
                                Some("CSS.setStyleSheetText") => {
                                    played.send(&[replay::answer(&cmd, json!({}))]).await;
                                }
                                other => panic!("unexpected CDP command: {other:?} ({cmd})"),
                            }
                        }
                        () = &mut served => panic!("engine ended"),
                        () = &mut page_served => panic!("page ended"),
                    }
                }
            };
            assert_eq!(
                outcome_2,
                ConsentSheetOutcome::Written("#banner { display: none !important; }".to_owned())
            );

            // 2. Stale order 1 is discarded without touching CDP and returns `Stale`.
            let outcome_1 = sheets
                .set_consent(
                    (&main_session, &main_frame),
                    "#banner { opacity: 0 !important; }".to_owned(),
                    Some(1),
                )
                .await
                .expect("stale check succeeds");
            assert_eq!(outcome_1, ConsentSheetOutcome::Stale);

            // 3. Another frame lifts main frame's sheet, main sets new final hide while
            //    lifted (`DeferredWhileLifted`), then `restore()` writes it over CDP and
            //    returns `RestoredConsent` with the effective CSS and order.
            {
                let lift_fut = sheets.lift(&child_session, &child_frame);
                tokio::pin!(lift_fut);
                loop {
                    tokio::select! {
                        biased;
                        () = &mut lift_fut => break,
                        cmd = played.command() => {
                            assert_eq!(cmd["method"], "CSS.setStyleSheetText");
                            assert_eq!(cmd["params"]["text"], "");
                            played.send(&[replay::answer(&cmd, json!({}))]).await;
                        }
                        () = &mut served => panic!("engine ended"),
                        () = &mut page_served => panic!("page ended"),
                    }
                }
            }
            let outcome_3 = sheets
                .set_consent(
                    (&main_session, &main_frame),
                    "#notice { display: none !important; }".to_owned(),
                    Some(3),
                )
                .await
                .expect("deferred write succeeds");
            assert_eq!(
                outcome_3,
                ConsentSheetOutcome::DeferredWhileLifted(
                    "#notice { display: none !important; }".to_owned()
                )
            );

            let restored = {
                let restore_fut = sheets.restore();
                tokio::pin!(restore_fut);
                loop {
                    tokio::select! {
                        biased;
                        res = &mut restore_fut => break res,
                        cmd = played.command() => {
                            assert_eq!(cmd["method"], "CSS.setStyleSheetText");
                            assert_eq!(cmd["params"]["text"], "#notice { display: none !important; }");
                            played.send(&[replay::answer(&cmd, json!({}))]).await;
                        }
                        () = &mut served => panic!("engine ended"),
                        () = &mut page_served => panic!("page ended"),
                    }
                }
            };
            assert_eq!(
                restored,
                vec![RestoredConsent {
                    session: main_session,
                    frame_id: main_frame,
                    loader: Some("loader-1".to_owned()),
                    effective_consent: "#notice { display: none !important; }".to_owned(),
                    order: Some(3),
                }]
            );

            drop(live);
            drop((sheets, driver, played));
            tokio::join!(served, page_served);
        });
    }
}
