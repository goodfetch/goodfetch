//! Declared Effects (ADR 0106): the Run's Effect journal, a table of run
//! state, keeps each Effect key's entry, and [`Effects`] carries the
//! bodies that run. `effect.open` writes an entry before its body starts
//! and answers `perform`, or the journal's answer when the body must not
//! run; `effect.close` judges the body by whether something was sent for
//! it, which [`Effects`], the Runs' send window, marks, synced, before
//! the first command the window attributes to it goes out. An entry left
//! `open` or `sent` by a body whose attempt, Connection or engine is gone
//! is judged as cut short at its key's next declaration, so a crash after
//! the sent mark leaves the Effect uncertain, never run again until a
//! person reconciles it ([`Effects::reconcile`]). A Run that stops at a
//! safe point first waits, at most its `timeout.close`, for each body
//! whose owner still holds to be judged, and every body still running at
//! a Run's end is judged then as cut short. Every change of an
//! entry's state goes through [`lifecycle::apply`].
//!
//! The idempotency key a body sends is derived from a per-Run secret kept
//! in the journal's own table, so it is the same on every attempt and
//! resume, and a Checkpoint carries it.
//!
//! Size: `Effects`, `effect.open`, `effect.close`, `SendWindow` and
//! `reconcile` are one concern sharing the private `Shelf`/`Book` lock and
//! the in-memory `ActiveEffects` counter.

mod journal;
pub mod lifecycle;
#[cfg(test)]
mod tests;

pub use journal::{Report, TABLES};

use std::collections::HashMap;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

use goodfetch_protocol::audit::Actor;
use goodfetch_protocol::connection::{CALL_CANCELLED, CallCancelledDetails, CancelledBy};
use goodfetch_protocol::effect::{
    EFFECT_KEY_INVALID, EFFECT_KEY_REUSED, EFFECT_OUTPUT_INVALID, EFFECT_OUTPUT_MAX_SIZE,
    EFFECT_RECONCILED, EFFECT_UNCERTAIN, EffectAttempt, EffectCloseParams, EffectClosed,
    EffectOpenParams, EffectOpened, EffectOutcome, KEY_MAX_CODE_POINTS, UncertainReason,
};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::{CrawlRequestRef, RUN_NOT_FOUND, RunDetails, RunId, UncertainEffect};
use goodfetch_protocol::settings::TIMEOUT_CLOSE;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio::time::Instant;

use self::journal::{
    Answering, Declared, SECRET_BYTES, answer_about, declare, done, drop_entry, entry_for_key,
    idempotency_key, interrupted, mark_sent, row, turn_uncertain,
};
use self::lifecycle::{EffectEvent, EffectState, InvalidEffectTransition, Next, apply};
use crate::audit::{AuditError, Origin};
use crate::call_error::CallError;
use crate::client::Client;
use crate::composition::{CallContext, Handler};
use crate::lease::LeaseCheck;
use crate::mask::Scope;
use crate::run::{run_error, state_unavailable, unwritten};
use crate::run_identity::RunIdentity;
use crate::run_state::{RunState, RunStateError, Syncing};
use crate::runs::{
    ActiveEffects, ExternalDriverGuard, ExternalDrivers, ObservedEffect, ObservedEffectState,
    RunError, RunParts, SendWindow,
};
use crate::settings::{RunSettings, get_or_default};
use crate::staging::{AttemptWrites, Unstaged};
use crate::sync::{
    AsyncMutex as Mutex, AsyncMutexGuard as MutexGuard, AtomicU64, Mutex as SyncMutex,
};

/// The bodies of declared Effects that run, by Run, and the answers each
/// attempt or Connection got: one per engine, shared by the operations
/// and the window that marks what is sent.
#[derive(Clone)]
pub struct Effects {
    owner: crate::sync::OwnerSlot,
    shelves: Arc<Mutex<HashMap<RunId, Arc<Shelf>>>>,
    active: Arc<SyncMutex<HashMap<RunId, Weak<AtomicU64>>>>,
}

impl Default for Effects {
    fn default() -> Self {
        let owner = crate::sync::OwnerSlot::new();
        let state_owner = owner.state_owner();
        Self {
            shelves: Arc::new(Mutex::owned(HashMap::new(), state_owner.clone())),
            active: Arc::new(SyncMutex::owned(HashMap::new(), state_owner)),
            owner,
        }
    }
}

/// One Run's bodies and answers, and the signal that a body was judged.
struct Shelf {
    book: Mutex<Book>,
    judged: Notify,
    external_drivers: ExternalDrivers,
}

impl Shelf {
    fn new(active: ActiveEffects, owner: crate::sync::StateOwner) -> Self {
        Self {
            book: Mutex::owned(Book::new(active), owner),
            judged: Notify::new(),
            external_drivers: ExternalDrivers::default(),
        }
    }
}

struct Book {
    bodies: Vec<Body>,
    answered: Vec<Answered>,
    /// Live count of `bodies.len()`, read in memory by the Response cache
    /// stage without locking `book` or touching run state (ADR 0140).
    active: ActiveEffects,
    /// Optional per-declaration log enabled by `crawl.run_handler` (ADRs 0105
    /// and 0106). `None` on normal Runs so they allocate nothing.
    recorded: Option<Vec<ObservedEffect>>,
}

impl Book {
    fn new(active: ActiveEffects) -> Self {
        Self {
            bodies: Vec::new(),
            answered: Vec::new(),
            active,
            recorded: None,
        }
    }

    fn record_observed(&mut self, effect: ObservedEffect) {
        if let Some(recorded) = &mut self.recorded {
            recorded.push(effect);
        }
    }

    fn push_body(&mut self, body: Body) {
        self.bodies.push(body);
        self.active.set(self.bodies.len());
    }

    fn remove_body(&mut self, at: usize) -> Body {
        let body = self.bodies.swap_remove(at);
        self.active.set(self.bodies.len());
        body
    }

    /// Whether it holds nothing a live caller needs.
    fn idle(&self) -> bool {
        self.bodies.is_empty()
            && self.recorded.is_none()
            && self
                .answered
                .iter()
                .all(|answered| !answered.owner.is_alive())
    }

    /// Marks every body as being judged by its Run's end, which then
    /// writes their judgement with the book unlocked, and gives their
    /// entries. A body already marked is marked again: an end whose write
    /// was dropped left it for the next end to judge. Also clears `answered`
    /// for this ending Run so a later start/resume of the same Run ID on the
    /// same Connection reads `journal` or `reconciled` instead of
    /// `effect_key_reused` (ADR 0106).
    fn judging(&mut self) -> Vec<i64> {
        self.answered.clear();
        self.bodies
            .iter_mut()
            .map(|body| {
                body.judging = true;
                body.entry
            })
            .collect()
    }

    /// Where the body of `entry` runs, unless its Run's end is judging it,
    /// which leaves its row to that judgement.
    fn running(&self, entry: i64) -> Option<usize> {
        self.bodies
            .iter()
            .position(|body| body.entry == entry && !body.judging)
    }

    /// Takes out the bodies of `entries`, whose judgement was written, and
    /// clears `answered` for this ending Run.
    fn judged(&mut self, entries: &[i64]) -> Vec<Body> {
        self.answered.clear();
        let (judged, kept) = std::mem::take(&mut self.bodies)
            .into_iter()
            .partition(|body| entries.contains(&body.entry));
        self.bodies = kept;
        self.active.set(self.bodies.len());
        judged
    }

    fn record_answered(&mut self, namespace: String, key: String, owner: Owner) {
        self.answered.push(Answered {
            namespace,
            key,
            owner,
        });
    }

    fn unsent_for(&self, attempt: Option<&EffectAttempt>) -> Vec<(usize, i64)> {
        self.bodies
            .iter()
            .enumerate()
            .filter(|(_, body)| {
                body.owner.declares_through(attempt)
                    && matches!(apply(body.state(), EffectEvent::Send), Ok(Next::To(_)))
            })
            .map(|(at, body)| (at, body.entry))
            .collect()
    }

    fn unsent_all(&self) -> Vec<(usize, i64)> {
        self.bodies
            .iter()
            .enumerate()
            .filter(|(_, body)| matches!(apply(body.state(), EffectEvent::Send), Ok(Next::To(_))))
            .map(|(at, body)| (at, body.entry))
            .collect()
    }

    fn mark_sent_at(&mut self, indices: &[usize], command: &str, since: SystemTime) {
        for &at in indices {
            self.bodies[at].sent = Some((command.to_owned(), since));
        }
    }

    fn has_live_body(&self) -> bool {
        self.bodies.iter().any(|body| body.owner.is_alive())
    }

    fn has_entry(&self, entry: i64) -> bool {
        self.bodies.iter().any(|body| body.entry == entry)
    }

    fn check_key(&mut self, namespace: &str, key: &str, owner: &Owner) -> KeyCheck {
        self.answered.retain(|answered| answered.owner.is_alive());
        if self.answered.iter().any(|answered| {
            answered.namespace == namespace && answered.key == key && answered.owner.is(owner)
        }) {
            return KeyCheck::Reused;
        }
        let Some(at) = self
            .bodies
            .iter()
            .position(|body| body.namespace() == namespace && body.key == key)
        else {
            return KeyCheck::Free;
        };
        if self.bodies[at].owner.is(owner) {
            return KeyCheck::Reused;
        }
        if !self.bodies[at].owner.is_alive() {
            let gone = self.remove_body(at);
            return KeyCheck::DroppedDead(gone.owner);
        }
        KeyCheck::Running(self.bodies[at].owner.client.clone())
    }
}

enum KeyCheck {
    Free,
    Reused,
    DroppedDead(Owner),
    Running(Client),
}

/// A body that runs.
struct Body {
    entry: i64,
    request: Option<CrawlRequestRef>,
    key: String,
    repeatable: bool,
    /// The first command sent for it, and when, once one was.
    sent: Option<(String, SystemTime)>,
    owner: Owner,
    /// Whether its Run's end is judging it, cut short.
    judging: bool,
}

impl Body {
    /// Its Effect namespace: the crawl request's ID in a crawl, or `""` on a
    /// Collie Run, derived from `request` so in-memory keys and the journal's
    /// `namespace` column share one invariant.
    fn namespace(&self) -> &str {
        self.request
            .as_ref()
            .map_or("", |request| request.id.as_str())
    }

    /// Its state in the transition table.
    fn state(&self) -> EffectState {
        match (self.sent.is_some(), self.repeatable) {
            (false, false) => EffectState::Open,
            (false, true) => EffectState::OpenRepeatable,
            (true, false) => EffectState::Sent,
            (true, true) => EffectState::SentRepeatable,
        }
    }
}

/// A key whose owner got its answer: a done body, or the journal's.
struct Answered {
    namespace: String,
    key: String,
    owner: Owner,
}

/// Who declares an Effect: a handler's attempt, or a Connection outside
/// any attempt.
#[derive(Clone)]
struct Owner {
    client: Client,
    attempt: Option<Attempt>,
}

#[derive(Clone)]
struct Attempt {
    writes: Arc<dyn AttemptWrites>,
    id: EffectAttempt,
}

impl Owner {
    /// Whether its Connection and its attempt, if any, still hold.
    fn is_alive(&self) -> bool {
        !self.client.is_gone()
            && self.attempt.as_ref().is_none_or(|attempt| {
                attempt
                    .writes
                    .holds(&attempt.id.crawl_request_id, attempt.id.lease_epoch)
            })
    }

    /// Whether `other` is the same owner: the same attempt, or the same
    /// Connection when neither declares through one.
    fn is(&self, other: &Self) -> bool {
        match (&self.attempt, &other.attempt) {
            (Some(mine), Some(theirs)) => mine.id == theirs.id,
            (None, None) => self.client.same_connection(&other.client),
            (Some(_), None) | (None, Some(_)) => false,
        }
    }

    /// Whether it declares through `attempt`, or outside any attempt when
    /// `attempt` is `None`.
    fn declares_through(&self, attempt: Option<&EffectAttempt>) -> bool {
        self.attempt.as_ref().map(|mine| &mine.id) == attempt
    }

    /// Notes that its body ended in its attempt.
    fn end_effect(&self) {
        if let Some(attempt) = &self.attempt {
            attempt
                .writes
                .end_effect(&attempt.id.crawl_request_id, attempt.id.lease_epoch);
        }
    }
}

/// A person's answer about an uncertain Effect (ADR 0029).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reconciliation {
    /// "It happened": the Effect is kept as performed, with no output.
    Happened,
    /// "It did not happen": the entry is dropped, and the next declaration
    /// runs the body.
    DidNotHappen,
    /// "Leave uncertain": nothing changes.
    LeaveUncertain,
}

impl Reconciliation {
    fn event(self) -> EffectEvent {
        match self {
            Self::Happened => EffectEvent::Happened,
            Self::DidNotHappen => EffectEvent::DidNotHappen,
            Self::LeaveUncertain => EffectEvent::LeaveUncertain,
        }
    }

    /// Its name in the Audit log.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Happened => "happened",
            Self::DidNotHappen => "did_not_happen",
            Self::LeaveUncertain => "leave_uncertain",
        }
    }
}

/// What a person's answer did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reconciled {
    /// The answer was about this uncertain Effect, and the Audit log
    /// records it.
    Answered(Box<UncertainEffect>),
    /// The entry is not uncertain: absent, running, done or reconciled
    /// already. Nothing changed and nothing was recorded.
    NotUncertain,
}

impl Effects {
    /// The in-memory active-body counter for `run_id`, created on first ask
    /// and shared between the Run's [`RunSendWindow`] and its [`Shelf`].
    fn active_counter(&self, run_id: &RunId) -> ActiveEffects {
        let mut active = self.active.lock();
        active.retain(|kept, weak| kept == run_id || weak.strong_count() > 0);
        if let Some(counter) = active.get(run_id).and_then(ActiveEffects::upgrade) {
            return counter;
        }
        let counter = ActiveEffects::default();
        active.insert(run_id.clone(), counter.downgrade());
        counter
    }

    /// The shelf of the Run `run_id`, made when it has none; shelves no
    /// live caller needs are dropped.
    async fn shelf(
        &self,
        run_id: &RunId,
        run_owner: Option<crate::sync::StateOwner>,
    ) -> Arc<Shelf> {
        let mut shelves = self.shelves.lock().await;
        shelves.retain(|kept, shelf| {
            kept == run_id
                || shelf.external_drivers.active_command().is_some()
                || !shelf.book.try_lock().is_some_and(|book| book.idle())
        });
        let owner = run_owner.unwrap_or_else(|| self.owner.state_owner());
        Arc::clone(
            shelves
                .entry(run_id.clone())
                .or_insert_with(|| Arc::new(Shelf::new(self.active_counter(run_id), owner))),
        )
    }

    /// The shelf of the Run `run_id`, if it has one.
    async fn shelf_of(&self, run_id: &RunId) -> Option<Arc<Shelf>> {
        self.shelves.lock().await.get(run_id).map(Arc::clone)
    }

    /// `effect.open`: writes the Effect's entry and answers `perform`, or
    /// the journal's answer.
    ///
    /// # Errors
    ///
    /// `effect_key_invalid`, `effect_key_reused`, `effect_uncertain`, an
    /// attempt's refusal, a Run that is not live here, or run state that
    /// cannot be written.
    pub async fn open(
        &self,
        params: EffectOpenParams,
        context: &CallContext,
    ) -> Result<EffectOpened, CallError> {
        let EffectOpenParams {
            run_id,
            key,
            repeatable,
            attempt,
        } = params;
        checked_key(&key)?;
        let run = live(&run_id, context).await?;
        let owner = Owner {
            client: context.client().clone(),
            attempt: match attempt {
                Some(id) => Some(Attempt {
                    writes: attempt_writes_of(&run_id, context).await?,
                    id,
                }),
                None => None,
            },
        };
        let requested_namespace = owner
            .attempt
            .as_ref()
            .map_or("", |attempt| attempt.id.crawl_request_id.as_str());
        self.owner.bind(context.engine().owner().state_owner());
        let run_shelf = self
            .shelf(&run_id, Some(run.identity.owner().state_owner()))
            .await;
        let identity = &run.identity;
        let mut book = run_shelf
            .free_key(identity, requested_namespace, &key, &owner, context)
            .await?;
        let request = begin_attempt_effect(&owner)?;
        let namespace = request
            .as_ref()
            .map_or("", |request| request.id.as_str())
            .to_owned();
        let declaring = (identity, &run.state);
        let answer = match declared(declaring, request.as_ref(), &key, repeatable, context).await {
            Ok(Declared::Perform { entry, secret }) => {
                let idempotency_key = idempotency_key(&secret, &namespace, &key);
                let sent = if let Some(command) = run_shelf.external_drivers.active_command() {
                    let since = identity.point_in_time();
                    let first_command = command.to_owned();
                    let entries = vec![entry];
                    if let Err(error) = run
                        .state
                        .write_with(Syncing::Sent, move |connection| {
                            mark_sent(connection, &entries, &first_command, since)
                        })
                        .await
                    {
                        owner.end_effect();
                        return Err(unwritten(identity, &error, context));
                    }
                    Some((command.to_owned(), since))
                } else {
                    None
                };
                book.push_body(Body {
                    entry,
                    request,
                    key,
                    repeatable,
                    sent,
                    owner,
                    judging: false,
                });
                return Ok(EffectOpened::Perform {
                    entry: entry.to_string(),
                    idempotency_key,
                });
            }
            Ok(other) => {
                record_declared_observed(&mut book, &key, &other);
                journal_answer(other, &key)
            }
            Err(error) => Err(error),
        };
        owner.end_effect();
        if answer.is_ok() {
            book.record_answered(namespace, key, owner);
        }
        answer
    }

    /// `effect.close`: judges how the body of `entry` ended by whether
    /// something was sent for it.
    ///
    /// # Errors
    ///
    /// `effect_output_invalid` for a value larger than
    /// `effect.output.max_size` with nothing sent, `invalid_params` for an
    /// entry with no body running, a Run that is not live here, or run
    /// state that cannot be written.
    pub async fn close(
        &self,
        params: EffectCloseParams,
        context: &CallContext,
    ) -> Result<EffectClosed, CallError> {
        let EffectCloseParams {
            run_id,
            entry,
            outcome,
        } = params;
        let Ok(number) = entry.parse::<i64>() else {
            return Err(not_running(&entry));
        };
        let run = live(&run_id, context).await?;
        let (identity, state) = (&run.identity, &run.state);
        self.owner.bind(context.engine().owner().state_owner());
        let run_shelf = self
            .shelf(&run_id, Some(run.identity.owner().state_owner()))
            .await;
        let mut book = run_shelf.book.lock().await;
        let Some(at) = book.running(number) else {
            drop(book);
            return closed_before((identity, state), &entry, number, context).await;
        };
        let limit: u64 = get_or_default(
            identity.settings().map(RunSettings::resolved),
            &EFFECT_OUTPUT_MAX_SIZE,
        );
        let (event, output, oversized) = ended(outcome, limit);
        let body = book.remove_body(at);
        let (judged, observed_on_close) = judge_close(
            &run, &entry, number, &body, event, output, oversized, limit, context,
        )
        .await;
        if let Some(observed) = observed_on_close {
            book.record_observed(observed);
        }
        body.owner.end_effect();
        if matches!(judged, Ok(EffectClosed::Done { .. })) {
            let namespace = body.namespace().to_owned();
            book.record_answered(namespace, body.key, body.owner);
        }
        run_shelf.judged.notify_waiters();
        judged
    }

    /// Marks sent, synced, every body of `run` declared through the attempt
    /// `lease` names, or outside any attempt when it names none or is
    /// `None`, that nothing was sent for yet, before `command`, which may
    /// change a page or a site, goes out (ADR 0106's window), through `state`, its run file's writer. Writes
    /// nothing, and reads no attempt, when no body of `run` runs.
    ///
    /// # Errors
    ///
    /// The mark could not be written: the command must not go out.
    async fn marked_sent(
        &self,
        (run, state): (&RunIdentity, &RunState),
        lease: Option<&dyn LeaseCheck>,
        command: &str,
    ) -> Result<(), RunStateError> {
        let Some(run_shelf) = self.shelf_of(run.id()).await else {
            return Ok(());
        };
        let attempt = lease.and_then(LeaseCheck::effect_attempt);
        let mut book = run_shelf.book.lock().await;
        let unsent = book.unsent_for(attempt.as_ref());
        if unsent.is_empty() {
            return Ok(());
        }
        let since = run.point_in_time();
        let indices: Vec<usize> = unsent.iter().map(|&(at, _)| at).collect();
        let entries: Vec<i64> = unsent.iter().map(|&(_, entry)| entry).collect();
        let first_command = command.to_owned();
        state
            .write_with(Syncing::Sent, move |connection| {
                mark_sent(connection, &entries, &first_command, since)
            })
            .await?;
        book.mark_sent_at(&indices, command, since);
        Ok(())
    }

    /// The safe point's wait (ADR 0106): waits, on `run`'s clock, for each
    /// body of `run` whose owner still holds to be judged, at most its
    /// `timeout.close` and never past `by`, so not at all when `by` is now,
    /// or until `run` stops at once; then judges each body still running
    /// as cut short, through `state`, its run file's writer: one that sent
    /// something is left uncertain, any other dropped.
    async fn settle_run(&self, (run, state): (&RunIdentity, &RunState), by: Option<Instant>) {
        let Some(run_shelf) = self.shelf_of(run.id()).await else {
            return;
        };
        let close: Duration =
            get_or_default(run.settings().map(RunSettings::resolved), &TIMEOUT_CLOSE);
        let clock = run.clock();
        let closed_by = clock.now() + close;
        let until = by.map_or(closed_by, |by| by.min(closed_by));
        let deadline = clock.sleep_until(until);
        tokio::pin!(deadline);
        let hold_check = run.settings().map_or_else(
            || crate::waits::Waits::catalog_defaults().effect_hold_check,
            |settings| settings.resolved().waits().effect_hold_check,
        );
        loop {
            let judged = run_shelf.judged.notified();
            tokio::pin!(judged);
            judged.as_mut().enable();
            if !run_shelf.book.lock().await.has_live_body() {
                break;
            }
            tokio::select! {
                () = judged => {}
                () = clock.sleep(hold_check) => {}
                () = run.owner().cancelled() => break,
                () = &mut deadline => break,
            }
        }
        // Marked under the lock, judged with it released: a late
        // `effect.close` leaves a marked body to this judgement, and a wait
        // dropped during the write leaves them in the book for the Run's
        // end to judge again. Also clear `answered` for this ending Run so a
        // later start/resume of the same Run ID on the same Connection (such
        // as on a TestEngine, ADR 0106) reads `journal` or `reconciled`
        // instead of `effect_key_reused`.
        let entries = run_shelf.book.lock().await.judging();
        if entries.is_empty() {
            return;
        }
        let written = entries.clone();
        if let Err(error) = state
            .write(move |connection| interrupted(connection, &written))
            .await
        {
            tracing::warn!(%error, run_id = %run.id(), "the Effects still running at the Run's end were not judged: their next declaration judges them");
        }
        let mut book = run_shelf.book.lock().await;
        let cut = book.judged(&entries);
        for body in &cut {
            if body.sent.is_some() && !body.repeatable {
                book.record_observed(ObservedEffect {
                    key: body.key.clone(),
                    state: ObservedEffectState::Uncertain,
                    sent: true,
                    output: None,
                    reason: Some(UncertainReason::Interrupted.as_str().to_owned()),
                });
            } else {
                book.record_observed(ObservedEffect {
                    key: body.key.clone(),
                    state: ObservedEffectState::NotPerformed,
                    sent: body.sent.is_some(),
                    output: None,
                    reason: None,
                });
            }
            body.owner.end_effect();
        }
        drop(book);
        run_shelf.judged.notify_waiters();
    }

    /// A person's `answer` about the uncertain Effect `entry` of `run`,
    /// written through `state`, its run file's writer, and recorded in the
    /// Audit log as `context`'s person's.
    ///
    /// # Errors
    ///
    /// Run state that cannot be written, or an Audit log that cannot
    /// record the answer, which is then made.
    pub async fn reconcile(
        &self,
        (run, state): (&RunIdentity, &RunState),
        entry: &str,
        answer: Reconciliation,
        context: &CallContext,
    ) -> Result<Reconciled, CallError> {
        let Ok(number) = entry.parse::<i64>() else {
            return Ok(Reconciled::NotUncertain);
        };
        self.owner.bind(context.engine().owner().state_owner());
        let run_shelf = self.shelf(run.id(), Some(run.owner().state_owner())).await;
        let book = run_shelf.book.lock().await;
        if book.has_entry(number) {
            return Ok(Reconciled::NotUncertain);
        }
        let by = context.person();
        let at = run.point_in_time();
        let answered = {
            let by = by.clone();
            state
                .write(move |connection| answer_about(connection, number, answer, &by, at))
                .await
                .map_err(|error| unwritten(run, &error, context))?
        };
        drop(book);
        let effect = match answered {
            Answering::Answered(effect) => effect,
            Answering::NotUncertain => return Ok(Reconciled::NotUncertain),
            Answering::Refused(refused) => return Err(refusal(refused)),
        };
        let engine = context.engine();
        let origin = Origin {
            actor: Actor::Person { name: by },
            surface: Some(context.surface()),
            layer: None,
            run_id: Some(run.id().clone()),
        };
        engine
            .audit()
            .record(
                &origin,
                &EFFECT_RECONCILED,
                json!({
                    "run_id": run.id(),
                    "entry": effect.entry,
                    "key": effect.key,
                    "crawl_request": effect.request.as_ref().map(|request| &request.id),
                    "answer": answer.as_str(),
                }),
                engine.now(),
            )
            .await
            .map_err(|error| unrecorded(&error))?;
        Ok(Reconciled::Answered(Box::new(effect)))
    }
}

/// Applies a person's `answer` to an uncertain Effect keyed by `key` in a
/// Run's SQLite file on disk, standing for a person's reconciliation in a
/// Product's testing kit (ADR 0106).
///
/// Returns `Ok(true)` when an uncertain entry matched and was reconciled, or
/// `Ok(false)` when no uncertain entry matched `key`.
///
/// # Errors
///
/// The SQLite file could not be opened or written.
pub fn reconcile_run_file(
    run_file: &Path,
    key: &str,
    answer: Reconciliation,
    by: &str,
    at: SystemTime,
) -> Result<bool, rusqlite::Error> {
    let connection = rusqlite::Connection::open(run_file)?;
    connection.busy_timeout(crate::waits::Waits::catalog_defaults().store_busy_short)?;
    let Some(entry) = entry_for_key(&connection, key)? else {
        return Ok(false);
    };
    Ok(matches!(
        answer_about(&connection, entry, answer, by, at)?,
        Answering::Answered(_)
    ))
}

impl SendWindow for Effects {
    fn sending<'a>(
        &'a self,
        run: &'a RunIdentity,
        state: &'a RunState,
        lease: Option<&'a dyn LeaseCheck>,
        command: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), CallError>> + Send + 'a>> {
        Box::pin(async move {
            self.marked_sent((run, state), lease, command).await.map_err(|error| {
                tracing::warn!(%error, run_id = %run.id(), command, "a declared Effect's sent mark was not written: the command is not sent");
                state_unavailable(run.id().clone(), run.folder(), &error.to_string())
            })
        })
    }

    fn settle<'a>(
        &'a self,
        run: &'a RunIdentity,
        state: &'a RunState,
        by: Option<Instant>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(self.settle_run((run, state), by))
    }

    fn active_bodies(&self, run: &RunId) -> ActiveEffects {
        self.active_counter(run)
    }

    fn begin_external_driver<'a>(
        &'a self,
        run: &'a RunIdentity,
        state: &'a RunState,
        command: &'static str,
    ) -> Pin<Box<dyn Future<Output = Result<ExternalDriverGuard, CallError>> + Send + 'a>> {
        Box::pin(async move {
            let run_shelf = self.shelf(run.id(), Some(run.owner().state_owner())).await;
            let guard = run_shelf.external_drivers.push(command);
            let mut book = run_shelf.book.lock().await;
            let unsent = book.unsent_all();
            if !unsent.is_empty() {
                let since = run.point_in_time();
                let indices: Vec<usize> = unsent.iter().map(|&(at, _)| at).collect();
                let entries: Vec<i64> = unsent.iter().map(|&(_, entry)| entry).collect();
                let first_command = command.to_owned();
                state
                    .write_with(Syncing::Sent, move |connection| {
                        mark_sent(connection, &entries, &first_command, since)
                    })
                    .await
                    .map_err(|error| {
                        tracing::warn!(%error, run_id = %run.id(), command, "a declared Effect's sent mark was not written: external driver refused");
                        state_unavailable(run.id().clone(), run.folder(), &error.to_string())
                    })?;
                book.mark_sent_at(&indices, command, since);
            }
            Ok(guard)
        })
    }

    fn record_effects<'a>(
        &'a self,
        run: &'a RunIdentity,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let run_shelf = self.shelf(run.id(), Some(run.owner().state_owner())).await;
            let mut book = run_shelf.book.lock().await;
            book.recorded = Some(Vec::new());
        })
    }

    fn take_recorded_effects<'a>(
        &'a self,
        run: &'a RunIdentity,
        state: &'a RunState,
    ) -> Pin<Box<dyn Future<Output = Vec<ObservedEffect>> + Send + 'a>> {
        Box::pin(async move {
            self.settle_run((run, state), Some(run.clock().now())).await;
            let Some(run_shelf) = self.shelf_of(run.id()).await else {
                return Vec::new();
            };
            run_shelf
                .book
                .lock()
                .await
                .recorded
                .take()
                .unwrap_or_default()
        })
    }

    fn clear_recorded_effects<'a>(
        &'a self,
        run: &'a RunId,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            if let Some(run_shelf) = self.shelf_of(run).await {
                run_shelf.book.lock().await.recorded = None;
            }
        })
    }
}

/// The operations `effect.open` and `effect.close`, on `effects`.
pub(crate) fn handlers(effects: &Effects) -> [Handler; 2] {
    let opening = effects.clone();
    let closing = effects.clone();
    [
        Handler::new(
            &goodfetch_protocol::effect::EFFECT_OPEN,
            move |params: EffectOpenParams, context: CallContext| {
                let effects = opening.clone();
                async move { effects.open(params, &context).await }
            },
        ),
        Handler::new(
            &goodfetch_protocol::effect::EFFECT_CLOSE,
            move |params: EffectCloseParams, context: CallContext| {
                let effects = closing.clone();
                async move { effects.close(params, &context).await }
            },
        ),
    ]
}

impl Shelf {
    /// Its book once no other body of `key` in `namespace` runs: waits for
    /// a live owner's body to be judged, and takes out a body whose owner
    /// is gone, whose row the declaration then judges as cut short.
    ///
    /// # Errors
    ///
    /// `effect_key_reused` when `owner` declared the key already, and the
    /// call's cancellation.
    async fn free_key(
        &self,
        run: &RunIdentity,
        namespace: &str,
        key: &str,
        owner: &Owner,
        context: &CallContext,
    ) -> Result<MutexGuard<'_, Book>, CallError> {
        let reused = || {
            CallError::new(
                &EFFECT_KEY_REUSED,
                format!(
                    "The Effect key {key:?} was declared again while its body runs or after its answer: put what varies in the key."
                ),
                &json!({ "key": key }),
            )
        };
        loop {
            let mut book = self.book.lock().await;
            let other = match book.check_key(namespace, key, owner) {
                KeyCheck::Free => return Ok(book),
                KeyCheck::Reused => return Err(reused()),
                KeyCheck::DroppedDead(gone) => {
                    gone.end_effect();
                    self.judged.notify_waiters();
                    return Ok(book);
                }
                KeyCheck::Running(other) => other,
            };
            let judged = self.judged.notified();
            tokio::pin!(judged);
            judged.as_mut().enable();
            drop(book);
            let clock = run.clock();
            let hold_check = run.settings().map_or_else(
                || crate::waits::Waits::catalog_defaults().effect_hold_check,
                |settings| settings.resolved().waits().effect_hold_check,
            );
            tokio::select! {
                () = judged => {}
                () = other.gone() => {}
                () = clock.sleep(hold_check) => {}
                () = context.cancelled() => return Err(cancelled()),
                () = context.client().gone() => return Err(cancelled()),
            }
        }
    }
}

impl Body {
    /// The uncertain Effect it leaves as `entry` when `event` ends it
    /// after something was sent, and why.
    fn uncertain(&self, entry: &str, event: EffectEvent) -> (UncertainEffect, UncertainReason) {
        let reason = if event == EffectEvent::Interrupt {
            UncertainReason::Interrupted
        } else {
            UncertainReason::FailedAfterSend
        };
        let (first_command, since) = self
            .sent
            .clone()
            .expect("invariant: only a body something was sent for turns uncertain");
        let effect = UncertainEffect {
            entry: entry.to_owned(),
            key: Some(self.key.clone()),
            instruction: None,
            request: self.request.clone(),
            reason: reason.as_str().to_owned(),
            first_command: Some(first_command),
            since,
        };
        (effect, reason)
    }
}

/// `effect_key_invalid` unless `key` holds 1 to 255 Unicode code points.
fn checked_key(key: &str) -> Result<(), CallError> {
    let length = key.chars().count();
    if length == 0 || length > KEY_MAX_CODE_POINTS {
        return Err(CallError::new(
            &EFFECT_KEY_INVALID,
            format!(
                "The Effect key {key:?} holds {length} Unicode code points: a key holds 1 to {KEY_MAX_CODE_POINTS}."
            ),
            &json!({ "key": key }),
        ));
    }
    Ok(())
}

/// The journal's answer to a declaration of `key` for `request` (or the Run's
/// own namespace when `None`) of `run`, its entry written through `state`,
/// its run file's writer, when the body is to run.
async fn declared(
    (run, state): (&RunIdentity, &RunState),
    request: Option<&CrawlRequestRef>,
    key: &str,
    repeatable: bool,
    context: &CallContext,
) -> Result<Declared, CallError> {
    let mut candidate = [0_u8; SECRET_BYTES];
    getrandom::fill(&mut candidate).map_err(|error| {
        CallError::protocol(
            ProtocolFailure::InternalError,
            format!("the operating system gave no randomness for the Run's Effect secret: {error}"),
        )
    })?;
    let (request, key) = (request.cloned(), key.to_owned());
    state
        .write_deferred(move |connection| {
            declare(connection, request.as_ref(), &key, repeatable, &candidate)
        })
        .await
        .map_err(|error| unwritten(run, &error, context))
}

fn begin_attempt_effect(owner: &Owner) -> Result<Option<CrawlRequestRef>, CallError> {
    let Some(attempt) = &owner.attempt else {
        return Ok(None);
    };
    let request = attempt
        .writes
        .begin_effect(&attempt.id.crawl_request_id, attempt.id.lease_epoch)
        .map_err(unstaged)?;
    if request.id.is_empty() || request.id != attempt.id.crawl_request_id {
        owner.end_effect();
        return Err(CallError::protocol(
            ProtocolFailure::InternalError,
            format!(
                "attempt staging returned crawl request `{}` for attempt `{}`",
                request.id, attempt.id.crawl_request_id
            ),
        ));
    }
    Ok(Some(request))
}

fn record_declared_observed(book: &mut Book, key: &str, declared: &Declared) {
    let observed = match declared {
        Declared::Journal { output, .. } => ObservedEffect {
            key: key.to_owned(),
            state: ObservedEffectState::Journal,
            sent: false,
            output: output
                .as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok()),
            reason: None,
        },
        Declared::Reconciled { .. } => ObservedEffect {
            key: key.to_owned(),
            state: ObservedEffectState::Reconciled,
            sent: false,
            output: None,
            reason: None,
        },
        Declared::Uncertain(uncertain) => ObservedEffect {
            key: key.to_owned(),
            state: ObservedEffectState::Uncertain,
            sent: false,
            output: None,
            reason: Some(uncertain.reason.clone()),
        },
        Declared::Perform { .. } | Declared::Refused(_) => return,
    };
    book.record_observed(observed);
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper splitting effect.close state-transition judgment"
)]
async fn judge_close(
    run: &RunParts,
    entry: &str,
    number: i64,
    body: &Body,
    event: EffectEvent,
    output: Option<Value>,
    oversized: Option<u64>,
    limit: u64,
    context: &CallContext,
) -> (Result<EffectClosed, CallError>, Option<ObservedEffect>) {
    let (identity, state) = (&run.identity, &run.state);
    match apply(body.state(), event) {
        Ok(Next::To(EffectState::Done)) => {
            let performed_at = identity.point_in_time();
            let masks = run.keys.secrets().mask().masks();
            let output = output.map(|output| masks.json(&output, Scope::Kept));
            let observed_output = output
                .as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok());
            let wrote = state
                .write(move |connection| done(connection, number, output.as_deref(), performed_at))
                .await
                .map(|()| EffectClosed::Done { performed_at })
                .map_err(|error| unwritten(identity, &error, context));
            let observed = wrote.is_ok().then(|| {
                observed_closed(
                    &body.key,
                    ObservedEffectState::Performed,
                    body.sent.is_some(),
                    observed_output,
                    None,
                )
            });
            (wrote, observed)
        }
        Ok(Next::Dropped) => {
            let sent = body.sent.is_some();
            let dropped = state
                .write_deferred(move |connection| drop_entry(connection, number))
                .await
                .map_err(|error| unwritten(identity, &error, context));
            let observed = dropped.is_ok().then(|| {
                observed_closed(
                    &body.key,
                    ObservedEffectState::NotPerformed,
                    sent,
                    None,
                    None,
                )
            });
            let judged = dropped.and_then(|()| match oversized {
                Some(size) if !sent => Err(output_invalid(&body.key, size, limit)),
                Some(_) | None => Ok(EffectClosed::Dropped { sent }),
            });
            (judged, observed)
        }
        Ok(Next::To(EffectState::Uncertain)) => {
            let (effect, reason) = body.uncertain(entry, event);
            let reason_text = effect.reason.clone();
            let wrote = state
                .write(move |connection| turn_uncertain(connection, number, reason))
                .await
                .map(|()| EffectClosed::Uncertain {
                    effect: Box::new(effect),
                    cause: oversized.map(|_| EFFECT_OUTPUT_INVALID.name.to_owned()),
                })
                .map_err(|error| unwritten(identity, &error, context));
            let observed = wrote.is_ok().then(|| {
                observed_closed(
                    &body.key,
                    ObservedEffectState::Uncertain,
                    true,
                    None,
                    Some(reason_text),
                )
            });
            (wrote, observed)
        }
        Ok(next @ (Next::To(_) | Next::Unchanged)) => (
            Err(CallError::protocol(
                ProtocolFailure::InternalError,
                format!(
                    "the Effect journal judged the body of `{entry}` as {next:?}, which no close makes"
                ),
            )),
            None,
        ),
        Err(refused) => (Err(refusal(refused)), None),
    }
}

fn observed_closed(
    key: &str,
    state: ObservedEffectState,
    sent: bool,
    output: Option<Value>,
    reason: Option<String>,
) -> ObservedEffect {
    ObservedEffect {
        key: key.to_owned(),
        state,
        sent,
        output,
        reason,
    }
}

/// The answer to a declaration of `key` the journal answers itself.
fn journal_answer(declared: Declared, key: &str) -> Result<EffectOpened, CallError> {
    match declared {
        Declared::Journal {
            output,
            performed_at,
        } => output
            .map(|output| serde_json::from_str::<Value>(&output))
            .transpose()
            .map(|output| EffectOpened::Journal {
                output,
                performed_at,
            })
            .map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!("the Effect journal's output of {key:?} is no JSON: {error}"),
                )
            }),
        Declared::Reconciled { by, at } => Ok(EffectOpened::Reconciled {
            reconciled_by: by,
            reconciled_at: at,
        }),
        Declared::Uncertain(effect) => Err(uncertain(&effect)),
        Declared::Refused(refused) => Err(refusal(refused)),
        Declared::Perform { entry, .. } => Err(CallError::protocol(
            ProtocolFailure::InternalError,
            format!(
                "the Effect journal wrote the entry `{entry}` of {key:?} with no body to run it"
            ),
        )),
    }
}

/// The table's event for a body that ended with `outcome`, the output the
/// journal keeps, and the size of a returned value over `limit`.
fn ended(outcome: EffectOutcome, limit: u64) -> (EffectEvent, Option<Value>, Option<u64>) {
    match outcome {
        EffectOutcome::Returned { output } => {
            let size = output.as_ref().map_or(0, |output| output.to_string().len());
            let size = u64::try_from(size).unwrap_or(u64::MAX);
            if size > limit {
                (EffectEvent::Fail, None, Some(size))
            } else {
                (EffectEvent::Return, output, None)
            }
        }
        EffectOutcome::Threw => (EffectEvent::Fail, None, None),
        EffectOutcome::CutShort => (EffectEvent::Interrupt, None, None),
    }
}

/// The answer to `effect.close` of `entry`, whose body no longer runs: the
/// journal's judgment when it is done or uncertain, as for a close
/// answered again, read through `state`, the Run's run file's writer.
async fn closed_before(
    (run, state): (&RunIdentity, &RunState),
    entry: &str,
    number: i64,
    context: &CallContext,
) -> Result<EffectClosed, CallError> {
    state
        .write_deferred(move |connection| {
            row(connection, number)?
                .map(|found| found.closed())
                .transpose()
        })
        .await
        .map_err(|error| unwritten(run, &error, context))?
        .flatten()
        .ok_or_else(|| not_running(entry))
}

/// `invalid_params` for an `effect.close` of `entry`, which has no body
/// running.
fn not_running(entry: &str) -> CallError {
    CallError::protocol(
        ProtocolFailure::InvalidParams,
        format!(
            "The Effect journal entry `{entry}` has no body running: `effect.close` closes the entry `effect.open` answered with `perform`, once."
        ),
    )
}

/// `effect_output_invalid` for the body of `key`, which returned `size`
/// bytes of JSON, over `limit`, with nothing sent.
fn output_invalid(key: &str, size: u64, limit: u64) -> CallError {
    CallError::new(
        &EFFECT_OUTPUT_INVALID,
        format!(
            "The body of the Effect {key:?} returned {size} bytes of JSON, more than `effect.output.max_size`, {limit}: the entry is dropped."
        ),
        &json!({ "key": key, "size": size, "limit": limit }),
    )
}

/// The parts of the live Run `run_id`.
async fn live(run_id: &RunId, context: &CallContext) -> Result<RunParts, CallError> {
    context
        .runs()
        .live(run_id.clone())
        .await
        .map_err(|error| match error {
            RunError::NotFound(_) => CallError::new(
                &RUN_NOT_FOUND,
                format!("No live Run has the Run ID `{run_id}` here: start or resume it to declare an Effect."),
                &RunDetails {
                    run_id: run_id.clone(),
                    path: None,
                },
            ),
            other => run_error(other, context),
        })
}

/// Where the crawl attempts of the live Run `run_id` stage, asked of its
/// crawl (ADR 0145): `run_not_found` once no live Run has the ID, as when
/// its end was decided since, and `invalid_params` on a live Run with no
/// crawl, which has no attempt.
async fn attempt_writes_of(
    run_id: &RunId,
    context: &CallContext,
) -> Result<Arc<dyn AttemptWrites>, CallError> {
    if let Some(writes) = context.attempt_staging(run_id).await {
        return Ok(writes);
    }
    live(run_id, context).await?;
    Err(CallError::protocol(
        ProtocolFailure::InvalidParams,
        format!(
            "The Run `{run_id}` is no crawl, so an Effect it declares takes no `attempt`: declare it without one."
        ),
    ))
}

fn unstaged(unstaged: Unstaged) -> CallError {
    CallError::new(unstaged.code, unstaged.message, &unstaged.details)
}

/// `effect_uncertain` for `effect`.
fn uncertain(effect: &UncertainEffect) -> CallError {
    CallError::new(
        &EFFECT_UNCERTAIN,
        format!(
            "The Effect {:?} may or may not have happened ({}): it is never run again until a person reconciles it.",
            effect.key.as_deref().unwrap_or_default(),
            effect.reason
        ),
        effect,
    )
}

/// The call's failure for a transition the table refused: a bug in
/// Goodfetch, logged.
fn refusal(refused: InvalidEffectTransition) -> CallError {
    let message = refused.to_string();
    let _ = refused.logged();
    CallError::protocol(
        ProtocolFailure::InternalError,
        format!("the Effect journal refused a transition: {message}"),
    )
}

fn cancelled() -> CallError {
    CallError::new(
        &CALL_CANCELLED,
        "The call was cancelled by its Client.",
        &CallCancelledDetails {
            by: CancelledBy::Client,
            closed: None,
            person: None,
        },
    )
}

/// The failure of an answer the Audit log could not record.
fn unrecorded(error: &AuditError) -> CallError {
    CallError::protocol(
        ProtocolFailure::InternalError,
        format!("the answer was made, but the Audit log cannot record it: {error}"),
    )
}
