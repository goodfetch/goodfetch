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
use crate::sync::{AtomicU64, Mutex};

/// The bodies of declared Effects that run, by Run, and the answers each
/// attempt or Connection got: one per engine, shared by the operations
/// and the window that marks what is sent.
#[derive(Clone)]
pub struct Effects {
    owner: crate::sync::OwnerSlot,
    shelves: Arc<Mutex<HashMap<RunId, Arc<Shelf>>>>,
    active: Arc<Mutex<HashMap<RunId, Weak<AtomicU64>>>>,
}

impl Default for Effects {
    fn default() -> Self {
        let owner = crate::sync::OwnerSlot::new();
        let state_owner = owner.state_owner();
        Self {
            shelves: Arc::new(Mutex::owned(HashMap::new(), state_owner.clone())),
            active: Arc::new(Mutex::owned(HashMap::new(), state_owner)),
            owner,
        }
    }
}

/// One Run's bodies and answers, and the signal that an in-flight journal
/// write (declaration, send mark, close, Run-end settle or reconciliation)
/// finished.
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
    /// Keys whose `effect.open` declaration write is in flight with the book
    /// unlocked.
    declaring: Vec<Declaring>,
    /// Tickets of `reconcile` writes currently in flight with the book unlocked.
    reconciling: Vec<u64>,
    /// Monotonic token for `declaring`/`reconciling` reservations so a dropped
    /// guard releases only its own entry.
    next_ticket: u64,
    /// Live count of `bodies.len()`, read in memory by the Response cache
    /// stage without locking `book` or touching run state (ADR 0140).
    active: ActiveEffects,
    /// Optional per-declaration log enabled by `crawl.run_handler` (ADRs 0105
    /// and 0106). `None` on normal Runs so they allocate nothing.
    recorded: Option<Vec<ObservedEffect>>,
}

struct Declaring {
    ticket: u64,
    namespace: String,
    key: String,
}

impl Book {
    fn new(active: ActiveEffects) -> Self {
        Self {
            bodies: Vec::new(),
            answered: Vec::new(),
            declaring: Vec::new(),
            reconciling: Vec::new(),
            next_ticket: 0,
            active,
            recorded: None,
        }
    }

    fn take_ticket(&mut self) -> u64 {
        let ticket = self.next_ticket;
        self.next_ticket = self.next_ticket.wrapping_add(1);
        ticket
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

    /// Whether it holds nothing a live caller or in-flight journal write needs.
    fn idle(&self) -> bool {
        self.bodies.is_empty()
            && self.declaring.is_empty()
            && self.reconciling.is_empty()
            && self.recorded.is_none()
            && self
                .answered
                .iter()
                .all(|answered| !answered.owner.is_alive())
    }

    /// Claims every body ready for Run-end judgement (not currently marking,
    /// closing, or actively settling) so the Run's end writes their judgement
    /// with the book unlocked. Also clears `answered` for this ending Run so a
    /// later start/resume of the same Run ID on the same Connection reads
    /// `journal` or `reconciled` instead of `effect_key_reused` (ADR 0106).
    fn begin_settling(&mut self) -> SettleStep {
        self.answered.clear();
        let mut entries = Vec::new();
        let mut wait = !self.declaring.is_empty();
        for body in &mut self.bodies {
            match &mut body.activity {
                BodyActivity::Open | BodyActivity::MarkingUncertain => {
                    body.activity = BodyActivity::Settling {
                        sent: None,
                        active: true,
                    };
                    entries.push(body.entry);
                }
                BodyActivity::Sent(mark) => {
                    let sent = Some(mark.clone());
                    body.activity = BodyActivity::Settling { sent, active: true };
                    entries.push(body.entry);
                }
                BodyActivity::Settling { active: false, .. } => {
                    if let BodyActivity::Settling { active, .. } = &mut body.activity {
                        *active = true;
                    }
                    entries.push(body.entry);
                }
                BodyActivity::Marking
                | BodyActivity::Closing { .. }
                | BodyActivity::Settling { active: true, .. } => {
                    wait = true;
                }
            }
        }
        if !entries.is_empty() {
            SettleStep::Judge(entries)
        } else if wait {
            SettleStep::Wait
        } else {
            SettleStep::Done
        }
    }

    /// Marks bodies whose settle future was dropped mid-write as abandoned so
    /// a late `effect.close` still leaves them alone while the next settle
    /// re-claims them.
    fn abandon_settling(&mut self, entries: &[i64]) {
        for body in &mut self.bodies {
            if entries.contains(&body.entry)
                && let BodyActivity::Settling { active, .. } = &mut body.activity
            {
                *active = false;
            }
        }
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

    /// Claims `entry` for `effect.close` so it can await its journal write with
    /// the book unlocked.
    fn begin_closing(&mut self, entry: i64) -> CloseClaim {
        let Some(body) = self.bodies.iter_mut().find(|body| body.entry == entry) else {
            return CloseClaim::Absent;
        };
        match &body.activity {
            BodyActivity::Open => {
                body.activity = BodyActivity::Closing {
                    sent: None,
                    marking_uncertain: false,
                };
                CloseClaim::Claimed(body.close_snapshot())
            }
            BodyActivity::MarkingUncertain => {
                body.activity = BodyActivity::Closing {
                    sent: None,
                    marking_uncertain: true,
                };
                CloseClaim::Claimed(body.close_snapshot())
            }
            BodyActivity::Sent(mark) => {
                let sent = Some(mark.clone());
                body.activity = BodyActivity::Closing {
                    sent,
                    marking_uncertain: false,
                };
                CloseClaim::Claimed(body.close_snapshot())
            }
            BodyActivity::Marking
            | BodyActivity::Closing { .. }
            | BodyActivity::Settling { active: true, .. } => CloseClaim::Wait,
            BodyActivity::Settling { active: false, .. } => CloseClaim::AbandonedSettle,
        }
    }

    /// Takes out `entry` after `effect.close` finishes (or is dropped mid-write).
    fn finish_closing(&mut self, entry: i64) -> Option<Body> {
        let at = self.bodies.iter().position(|body| body.entry == entry)?;
        Some(self.remove_body(at))
    }

    fn record_answered(&mut self, namespace: String, key: String, owner: Owner) {
        self.answered.push(Answered {
            namespace,
            key,
            owner,
        });
    }

    /// Claims every open body matching `scope` as `Marking` so `mark_sent` can
    /// await its synced write with the book unlocked, and reports whether any
    /// other matching body already has a `mark_sent` write in flight.
    fn begin_marking(&mut self, scope: MarkScope<'_>) -> MarkPlan {
        let mut entries = Vec::new();
        let mut wait_for_others = false;
        for body in &mut self.bodies {
            let matches_scope = match scope {
                MarkScope::Attempt(attempt) => body.owner.declares_through(attempt),
                MarkScope::All => true,
            };
            if !matches_scope {
                continue;
            }
            match body.activity {
                BodyActivity::Open | BodyActivity::MarkingUncertain
                    if matches!(apply(body.state(), EffectEvent::Send), Ok(Next::To(_))) =>
                {
                    body.activity = BodyActivity::Marking;
                    entries.push(body.entry);
                }
                BodyActivity::Marking => {
                    wait_for_others = true;
                }
                BodyActivity::Open
                | BodyActivity::MarkingUncertain
                | BodyActivity::Sent(_)
                | BodyActivity::Closing { .. }
                | BodyActivity::Settling { .. } => {}
            }
        }
        MarkPlan {
            entries,
            wait_for_others,
        }
    }

    /// Transitions `claimed` entries from [`Self::begin_marking`] to `Sent`
    /// using the `(entry, first_command, since)` persisted in SQLite (adopting
    /// any earlier committed mark if a prior write was cancelled after
    /// committing). Any claimed entry missing from `persisted` falls back to
    /// `MarkingUncertain` so it reconciles against SQLite on next touch.
    fn finish_marking(&mut self, claimed: &[i64], persisted: &[(i64, String, SystemTime)]) {
        for body in &mut self.bodies {
            if claimed.contains(&body.entry) && matches!(body.activity, BodyActivity::Marking) {
                if let Some((_, command, since)) =
                    persisted.iter().find(|(entry, _, _)| *entry == body.entry)
                {
                    body.activity = BodyActivity::Sent(SentMark {
                        command: command.clone(),
                        since: *since,
                    });
                } else {
                    body.activity = BodyActivity::MarkingUncertain;
                }
            }
        }
    }

    /// Marks `entries` claimed by [`Self::begin_marking`] as
    /// [`BodyActivity::MarkingUncertain`] when the synced journal write fails
    /// or its future is dropped, because the writer thread may have already
    /// committed `state = 'sent'`.
    fn abort_marking(&mut self, entries: &[i64]) {
        for body in &mut self.bodies {
            if entries.contains(&body.entry) && matches!(body.activity, BodyActivity::Marking) {
                body.activity = BodyActivity::MarkingUncertain;
            }
        }
    }

    fn has_live_body(&self) -> bool {
        self.bodies.iter().any(|body| {
            !matches!(body.activity, BodyActivity::Settling { .. }) && body.owner.is_alive()
        })
    }

    fn has_entry(&self, entry: i64) -> bool {
        self.bodies.iter().any(|body| body.entry == entry)
    }

    fn reserve_declaring(&mut self, namespace: &str, key: &str) -> u64 {
        let ticket = self.take_ticket();
        self.declaring.push(Declaring {
            ticket,
            namespace: namespace.to_owned(),
            key: key.to_owned(),
        });
        ticket
    }

    fn finish_declaring(&mut self, ticket: u64) {
        if let Some(at) = self
            .declaring
            .iter()
            .position(|declaring| declaring.ticket == ticket)
        {
            self.declaring.swap_remove(at);
        }
    }

    /// Checks whether `(namespace, key)` is free for `owner` to declare and, if
    /// so, reserves it in `declaring` so `effect.open` can await the journal
    /// write with the book unlocked.
    fn try_reserve_key(&mut self, namespace: &str, key: &str, owner: &Owner) -> KeyReservation {
        self.answered.retain(|answered| answered.owner.is_alive());
        if !self.reconciling.is_empty()
            || self
                .declaring
                .iter()
                .any(|declaring| declaring.namespace == namespace && declaring.key == key)
        {
            return KeyReservation::Wait;
        }
        if self.answered.iter().any(|answered| {
            answered.namespace == namespace && answered.key == key && answered.owner.is(owner)
        }) {
            return KeyReservation::Reused;
        }
        let Some(at) = self
            .bodies
            .iter()
            .position(|body| body.namespace() == namespace && body.key == key)
        else {
            let ticket = self.reserve_declaring(namespace, key);
            return KeyReservation::Reserved {
                ticket,
                dropped_dead: None,
            };
        };
        match self.bodies[at].activity {
            BodyActivity::Marking
            | BodyActivity::Closing { .. }
            | BodyActivity::Settling { active: true, .. } => KeyReservation::Wait,
            BodyActivity::Settling { active: false, .. } => {
                // A previous `settle_run` already decided to cut this body
                // short and queued `interrupted` before being dropped. Release
                // the abandoned body so `declare`'s `row.settle()` idempotently
                // settles SQLite without hanging future declarations.
                let gone = self.remove_body(at);
                let ticket = self.reserve_declaring(namespace, key);
                KeyReservation::Reserved {
                    ticket,
                    dropped_dead: Some(gone.owner),
                }
            }
            BodyActivity::Open | BodyActivity::MarkingUncertain | BodyActivity::Sent(_) => {
                if self.bodies[at].owner.is(owner) {
                    return KeyReservation::Reused;
                }
                if !self.bodies[at].owner.is_alive() {
                    let gone = self.remove_body(at);
                    let ticket = self.reserve_declaring(namespace, key);
                    return KeyReservation::Reserved {
                        ticket,
                        dropped_dead: Some(gone.owner),
                    };
                }
                KeyReservation::Running(self.bodies[at].owner.client.clone())
            }
        }
    }

    /// Claims a reconciliation slot for `entry` so `Effects::reconcile` can
    /// await `answer_about` with the book unlocked without racing an in-flight
    /// declaration or touching any running/judging body.
    fn begin_reconciling(&mut self, entry: i64) -> ReconcileClaim {
        if self.has_entry(entry) {
            return ReconcileClaim::Running;
        }
        if !self.declaring.is_empty() {
            return ReconcileClaim::Wait;
        }
        let ticket = self.take_ticket();
        self.reconciling.push(ticket);
        ReconcileClaim::Claimed(ticket)
    }

    fn finish_reconciling(&mut self, ticket: u64) {
        if let Some(at) = self.reconciling.iter().position(|&kept| kept == ticket) {
            self.reconciling.swap_remove(at);
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum SettleStep {
    Judge(Vec<i64>),
    Wait,
    Done,
}

enum CloseClaim {
    Claimed(CloseSnapshot),
    Wait,
    AbandonedSettle,
    Absent,
}

#[derive(Clone, Copy)]
enum MarkScope<'a> {
    Attempt(Option<&'a EffectAttempt>),
    All,
}

struct MarkPlan {
    entries: Vec<i64>,
    wait_for_others: bool,
}

enum KeyReservation {
    Reserved {
        ticket: u64,
        dropped_dead: Option<Owner>,
    },
    Reused,
    Running(Client),
    Wait,
}

#[derive(Debug, PartialEq, Eq)]
enum ReconcileClaim {
    Claimed(u64),
    Running,
    Wait,
}

/// The first command attributed to a running Effect body, and when.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SentMark {
    command: String,
    since: SystemTime,
}

/// The lifecycle phase of an active [`Body`] in [`Book`]: makes conflicting
/// in-flight journal writes (such as marking sent while closing or settling)
/// unrepresentable.
enum BodyActivity {
    Open,
    Marking,
    /// A `mark_sent` write was cancelled or failed after being dispatched, so
    /// SQLite may already hold `state = 'sent'` or still hold `state = 'open'`.
    /// The next operation reconciles against SQLite inside its writer
    /// transaction.
    MarkingUncertain,
    Sent(SentMark),
    Closing {
        sent: Option<SentMark>,
        marking_uncertain: bool,
    },
    Settling {
        sent: Option<SentMark>,
        active: bool,
    },
}

/// A body that runs (or whose judgement write is in flight).
struct Body {
    entry: i64,
    request: Option<CrawlRequestRef>,
    key: String,
    repeatable: bool,
    activity: BodyActivity,
    owner: Owner,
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

    /// The first command sent for it, and when, once synced.
    fn sent(&self) -> Option<&SentMark> {
        match &self.activity {
            BodyActivity::Open | BodyActivity::Marking | BodyActivity::MarkingUncertain => None,
            BodyActivity::Sent(mark) => Some(mark),
            BodyActivity::Closing { sent, .. } | BodyActivity::Settling { sent, .. } => {
                sent.as_ref()
            }
        }
    }

    /// Its state in the transition table.
    fn state(&self) -> EffectState {
        effect_state(self.sent().is_some(), self.repeatable)
    }

    fn close_snapshot(&self) -> CloseSnapshot {
        CloseSnapshot {
            request: self.request.clone(),
            key: self.key.clone(),
            repeatable: self.repeatable,
            sent: self.sent().cloned(),
            marking_uncertain: matches!(
                self.activity,
                BodyActivity::MarkingUncertain
                    | BodyActivity::Closing {
                        marking_uncertain: true,
                        ..
                    }
            ),
        }
    }
}

/// The immutable body fields [`judge_close`] needs while awaiting its journal
/// write with the book unlocked.
#[derive(Clone)]
struct CloseSnapshot {
    request: Option<CrawlRequestRef>,
    key: String,
    repeatable: bool,
    sent: Option<SentMark>,
    marking_uncertain: bool,
}

impl CloseSnapshot {
    fn state(&self) -> EffectState {
        effect_state(self.sent.is_some(), self.repeatable)
    }

    /// The uncertain Effect it leaves as `entry` when `event` ends it
    /// after something was sent, and why.
    fn uncertain(&self, entry: &str, event: EffectEvent) -> (UncertainEffect, UncertainReason) {
        let reason = if event == EffectEvent::Interrupt {
            UncertainReason::Interrupted
        } else {
            UncertainReason::FailedAfterSend
        };
        let SentMark {
            command: first_command,
            since,
        } = self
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

const fn effect_state(sent: bool, repeatable: bool) -> EffectState {
    match (sent, repeatable) {
        (false, false) => EffectState::Open,
        (false, true) => EffectState::OpenRepeatable,
        (true, false) => EffectState::Sent,
        (true, true) => EffectState::SentRepeatable,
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
    fn shelf(&self, run_id: &RunId, run_owner: Option<crate::sync::StateOwner>) -> Arc<Shelf> {
        let mut shelves = self.shelves.lock();
        shelves.retain(|kept, shelf| {
            kept == run_id
                || Arc::strong_count(shelf) > 1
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
    fn shelf_of(&self, run_id: &RunId) -> Option<Arc<Shelf>> {
        self.shelves.lock().get(run_id).map(Arc::clone)
    }

    /// `effect.open`: writes the Effect's entry and answers `perform`, or
    /// the journal's answer.
    ///
    /// # Errors
    ///
    /// `effect_key_invalid`, `effect_key_reused`, `effect_uncertain`, an
    /// attempt's refusal, a Run that is not live here, or run state that
    /// cannot be written.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future releases its in-flight declaration reservation and
    /// notifies waiters; a journal write already queued may still commit, in
    /// which case the next declaration settles or answers from that entry.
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
        let run_shelf = self.shelf(&run_id, Some(run.identity.owner().state_owner()));
        let identity = &run.identity;
        let mut guard = run_shelf
            .free_key(
                identity,
                requested_namespace,
                &key,
                &owner,
                context.cancelled(),
            )
            .await?;
        let request = begin_attempt_effect(&owner)?;
        guard.set_begun(owner.clone());
        let namespace = request
            .as_ref()
            .map_or("", |request| request.id.as_str())
            .to_owned();
        let key_for_trace = key.clone();
        let declaring = (identity, &run.state);
        let answer = match declared(declaring, request.as_ref(), &key, repeatable, context).await {
            Ok(Declared::Perform { entry, secret }) => {
                run_shelf
                    .commit_perform(
                        &run,
                        guard,
                        PerformEntry {
                            entry,
                            secret,
                            request,
                            namespace,
                            key,
                            repeatable,
                            owner,
                        },
                        context,
                    )
                    .await
            }
            Ok(other) => {
                let (ticket, begun) = guard.disarm_keep_end_effect();
                let answer = {
                    let mut book = run_shelf.book.lock();
                    book.finish_declaring(ticket);
                    record_declared_observed(&mut book, &key, &other);
                    let answer = journal_answer(other, &key);
                    if answer.is_ok() {
                        book.record_answered(namespace, key, owner);
                    }
                    answer
                };
                if let Some(begun) = begun {
                    begun.end_effect();
                }
                run_shelf.judged.notify_waiters();
                answer
            }
            Err(error) => {
                drop(guard);
                Err(error)
            }
        };
        if let Ok(ref opened) = answer {
            let outcome = match opened {
                EffectOpened::Perform { .. } => "perform",
                EffectOpened::Journal { .. } => "journal",
                EffectOpened::Reconciled { .. } => "reconciled",
            };
            record_effect_timeline(&run, "effect.open", &key_for_trace, outcome, context).await;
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
    ///
    /// # Cancel safety
    ///
    /// Dropping the future while its judgement write is in flight removes the
    /// body from memory, ends its attempt effect, and notifies waiters; a write
    /// already queued may still commit.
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
        let run_shelf = self.shelf(&run_id, Some(run.identity.owner().state_owner()));
        let (snapshot, mut guard) = loop {
            let judged = run_shelf.judged.notified();
            tokio::pin!(judged);
            judged.as_mut().enable();
            let claim = run_shelf.book.lock().begin_closing(number);
            match claim {
                CloseClaim::Claimed(snapshot) => {
                    break (snapshot, CloseGuard::new(Arc::clone(&run_shelf), number));
                }
                CloseClaim::Wait => {
                    tokio::select! {
                        () = judged => {}
                        () = context.cancelled() => return Err(cancelled()),
                        () = context.client().gone() => return Err(cancelled()),
                    }
                }
                CloseClaim::Absent | CloseClaim::AbandonedSettle => {
                    return closed_before((identity, state), &entry, number, context).await;
                }
            }
        };
        let limit: u64 = get_or_default(
            identity.settings().map(RunSettings::resolved),
            &EFFECT_OUTPUT_MAX_SIZE,
        );
        let (event, output, oversized) = ended(outcome, limit);
        let (judged, observed_on_close) = judge_close(
            &run, &entry, number, &snapshot, event, output, oversized, limit, context,
        )
        .await;
        let closed_body = {
            let mut book = run_shelf.book.lock();
            guard.disarm();
            let body = book.finish_closing(number);
            if let Some(observed) = observed_on_close {
                book.record_observed(observed);
            }
            if matches!(judged, Ok(EffectClosed::Done { .. }))
                && let Some(body) = &body
            {
                book.record_answered(
                    body.namespace().to_owned(),
                    body.key.clone(),
                    body.owner.clone(),
                );
            }
            body
        };
        if let Some(body) = closed_body {
            body.owner.end_effect();
        }
        run_shelf.judged.notify_waiters();
        if let Ok(ref closed) = judged {
            let outcome = match closed {
                EffectClosed::Done { .. } => "done",
                EffectClosed::Dropped { .. } => "dropped",
                EffectClosed::Uncertain { .. } => "uncertain",
            };
            record_effect_timeline(&run, "effect.close", &snapshot.key, outcome, context).await;
        }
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
        let Some(run_shelf) = self.shelf_of(run.id()) else {
            return Ok(());
        };
        let attempt = lease.and_then(LeaseCheck::effect_attempt);
        run_shelf
            .mark_unsent((run, state), MarkScope::Attempt(attempt.as_ref()), command)
            .await
    }

    /// The safe point's wait (ADR 0106): waits, on `run`'s clock, for each
    /// body of `run` whose owner still holds to be judged, at most its
    /// `timeout.close` and never past `by`, so not at all when `by` is now,
    /// or until `run` stops at once; then judges each body still running
    /// as cut short, through `state`, its run file's writer: one that sent
    /// something is left uncertain, any other dropped.
    async fn settle_run(&self, (run, state): (&RunIdentity, &RunState), by: Option<Instant>) {
        let Some(run_shelf) = self.shelf_of(run.id()) else {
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
            if !run_shelf.book.lock().has_live_body() {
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
        // `effect.close` leaves a marked body to this judgement, an in-flight
        // `effect.close` or `mark_sent` is never double-judged, and a settle
        // dropped during the write leaves its entries for the next end to judge
        // again. Also clears `answered` for this ending Run so a later
        // start/resume of the same Run ID on the same Connection (such as on a
        // TestEngine, ADR 0106) reads `journal` or `reconciled` instead of
        // `effect_key_reused`.
        loop {
            let judged = run_shelf.judged.notified();
            tokio::pin!(judged);
            judged.as_mut().enable();
            let step = run_shelf.book.lock().begin_settling();
            match step {
                SettleStep::Done => break,
                SettleStep::Wait => judged.await,
                SettleStep::Judge(entries) => {
                    let mut guard = SettleGuard::new(Arc::clone(&run_shelf), entries.clone());
                    let written = entries.clone();
                    let settled = match state
                        .write(move |connection| interrupted(connection, &written))
                        .await
                    {
                        Ok(settled) => Some(settled),
                        Err(error) => {
                            tracing::warn!(%error, run_id = %run.id(), "the Effects still running at the Run's end were not judged: their next declaration judges them");
                            None
                        }
                    };
                    let cut = {
                        let mut book = run_shelf.book.lock();
                        guard.disarm();
                        let cut = book.judged(&entries);
                        for body in &cut {
                            let sent = settled
                                .as_deref()
                                .and_then(|rows| {
                                    rows.iter()
                                        .find(|(entry, _)| *entry == body.entry)
                                        .map(|(_, was_sent)| *was_sent)
                                })
                                .unwrap_or_else(|| body.sent().is_some());
                            record_settled_observed(&mut book, body, sent);
                        }
                        cut
                    };
                    for body in &cut {
                        body.owner.end_effect();
                    }
                    run_shelf.judged.notify_waiters();
                }
            }
        }
    }

    /// A person's `answer` about the uncertain Effect `entry` of `run`,
    /// written through `state`, its run file's writer, and recorded in the
    /// Audit log as `context`'s person's.
    ///
    /// # Errors
    ///
    /// Run state that cannot be written, or an Audit log that cannot
    /// record the answer, which is then made.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future releases its in-flight reconciliation reservation
    /// and notifies waiters; a journal write already queued may still commit.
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
        let run_shelf = self.shelf(run.id(), Some(run.owner().state_owner()));
        let guard = loop {
            let judged = run_shelf.judged.notified();
            tokio::pin!(judged);
            judged.as_mut().enable();
            let claim = run_shelf.book.lock().begin_reconciling(number);
            match claim {
                ReconcileClaim::Running => return Ok(Reconciled::NotUncertain),
                ReconcileClaim::Wait => {
                    tokio::select! {
                        () = judged => {}
                        () = context.cancelled() => return Err(cancelled()),
                        () = context.client().gone() => return Err(cancelled()),
                    }
                }
                ReconcileClaim::Claimed(ticket) => {
                    break ReconcilingGuard::new(Arc::clone(&run_shelf), ticket);
                }
            }
        };
        let by = context.person();
        let at = run.point_in_time();
        let answered = {
            let by = by.clone();
            state
                .write(move |connection| answer_about(connection, number, answer, &by, at))
                .await
                .map_err(|error| unwritten(run, &error, context))?
        };
        drop(guard);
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
    let connection = crate::sqlite_store::File::new(run_file, None)
        .connect(crate::sqlite_store::Access::ReadWrite)?;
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
            let run_shelf = self.shelf(run.id(), Some(run.owner().state_owner()));
            let guard = run_shelf.external_drivers.push(command);
            run_shelf
                .mark_unsent((run, state), MarkScope::All, command)
                .await
                .map_err(|error| {
                    tracing::warn!(%error, run_id = %run.id(), command, "a declared Effect's sent mark was not written: external driver refused");
                    state_unavailable(run.id().clone(), run.folder(), &error.to_string())
                })?;
            Ok(guard)
        })
    }

    fn record_effects<'a>(
        &'a self,
        run: &'a RunIdentity,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let run_shelf = self.shelf(run.id(), Some(run.owner().state_owner()));
            run_shelf.book.lock().recorded = Some(Vec::new());
        })
    }

    fn take_recorded_effects<'a>(
        &'a self,
        run: &'a RunIdentity,
        state: &'a RunState,
    ) -> Pin<Box<dyn Future<Output = Vec<ObservedEffect>> + Send + 'a>> {
        Box::pin(async move {
            self.settle_run((run, state), Some(run.clock().now())).await;
            let Some(run_shelf) = self.shelf_of(run.id()) else {
                return Vec::new();
            };
            run_shelf.book.lock().recorded.take().unwrap_or_default()
        })
    }

    fn clear_recorded_effects<'a>(
        &'a self,
        run: &'a RunId,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            if let Some(run_shelf) = self.shelf_of(run) {
                run_shelf.book.lock().recorded = None;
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

struct PerformEntry {
    entry: i64,
    secret: Vec<u8>,
    request: Option<CrawlRequestRef>,
    namespace: String,
    key: String,
    repeatable: bool,
    owner: Owner,
}

impl Shelf {
    /// Reserves `(namespace, key)` for `owner` once no other body of that key
    /// runs and no conflicting journal write is in flight: waits on `judged`
    /// for any in-flight judgement, declaration or reconciliation (never holding
    /// the book lock across `.await`), and drops a body whose owner is gone so
    /// the declaration then judges its row as cut short.
    ///
    /// # Errors
    ///
    /// `effect_key_reused` when `owner` declared the key already, and the
    /// call's cancellation.
    async fn free_key(
        self: &Arc<Self>,
        run: &RunIdentity,
        namespace: &str,
        key: &str,
        owner: &Owner,
        cancel: impl Future<Output = ()> + Send,
    ) -> Result<DeclaringGuard, CallError> {
        let reused = || {
            CallError::new(
                &EFFECT_KEY_REUSED,
                format!(
                    "The Effect key {key:?} was declared again while its body runs or after its answer: put what varies in the key."
                ),
                &json!({ "key": key }),
            )
        };
        tokio::pin!(cancel);
        let client_gone = owner.client.gone();
        tokio::pin!(client_gone);
        loop {
            let judged = self.judged.notified();
            tokio::pin!(judged);
            judged.as_mut().enable();
            let reservation = self.book.lock().try_reserve_key(namespace, key, owner);
            let waiting = match reservation {
                KeyReservation::Reserved {
                    ticket,
                    dropped_dead,
                } => {
                    if let Some(gone) = dropped_dead {
                        gone.end_effect();
                        self.judged.notify_waiters();
                    }
                    return Ok(DeclaringGuard::new(Arc::clone(self), ticket));
                }
                KeyReservation::Reused => return Err(reused()),
                KeyReservation::Wait => None,
                KeyReservation::Running(other) => Some(other),
            };
            if let Some(other) = waiting {
                let clock = run.clock();
                let hold_check = run.settings().map_or_else(
                    || crate::waits::Waits::catalog_defaults().effect_hold_check,
                    |settings| settings.resolved().waits().effect_hold_check,
                );
                tokio::select! {
                    () = judged => {}
                    () = other.gone() => {}
                    () = clock.sleep(hold_check) => {}
                    () = &mut cancel => return Err(cancelled()),
                    () = &mut client_gone => return Err(cancelled()),
                }
            } else {
                tokio::select! {
                    () = judged => {}
                    () = &mut cancel => return Err(cancelled()),
                    () = &mut client_gone => return Err(cancelled()),
                }
            }
        }
    }

    /// Commits a freshly declared `Perform` body into the book, checking for an
    /// active external driver under the book lock (matching `begin_external_driver`'s
    /// push-before-lock order) and awaiting any required `Syncing::Sent` write
    /// with the book unlocked.
    async fn commit_perform(
        self: &Arc<Self>,
        run: &RunParts,
        mut guard: DeclaringGuard,
        declared: PerformEntry,
        context: &CallContext,
    ) -> Result<EffectOpened, CallError> {
        let identity = &run.identity;
        let entry = declared.entry;
        let idempotency_key = idempotency_key(&declared.secret, &declared.namespace, &declared.key);
        let pending = {
            let mut book = self.book.lock();
            if let Some(command) = self.external_drivers.active_command() {
                Some((command, declared))
            } else {
                let ticket = guard.disarm_all();
                book.finish_declaring(ticket);
                book.push_body(Body {
                    entry: declared.entry,
                    request: declared.request,
                    key: declared.key,
                    repeatable: declared.repeatable,
                    activity: BodyActivity::Open,
                    owner: declared.owner,
                });
                None
            }
        };
        let Some((command, declared)) = pending else {
            self.judged.notify_waiters();
            return Ok(EffectOpened::Perform {
                entry: entry.to_string(),
                idempotency_key,
            });
        };
        let since = identity.point_in_time();
        let first_command = command.to_owned();
        let entries = vec![declared.entry];
        let persisted = match run
            .state
            .write_with(Syncing::Sent, move |connection| {
                mark_sent(connection, &entries, &first_command, since)
            })
            .await
        {
            Ok(persisted) => persisted,
            Err(error) => {
                drop(guard);
                return Err(unwritten(identity, &error, context));
            }
        };
        let sent_mark = persisted
            .into_iter()
            .find(|(entry, _, _)| *entry == declared.entry)
            .map_or_else(
                || SentMark {
                    command: command.to_owned(),
                    since,
                },
                |(_, command, since)| SentMark { command, since },
            );
        {
            let mut book = self.book.lock();
            let ticket = guard.disarm_all();
            book.finish_declaring(ticket);
            book.push_body(Body {
                entry: declared.entry,
                request: declared.request,
                key: declared.key,
                repeatable: declared.repeatable,
                activity: BodyActivity::Sent(sent_mark),
                owner: declared.owner,
            });
        }
        self.judged.notify_waiters();
        Ok(EffectOpened::Perform {
            entry: declared.entry.to_string(),
            idempotency_key,
        })
    }

    /// Marks every open body matching `scope` sent, synced, with the book
    /// unlocked across the write, waiting on `judged` for any concurrent
    /// in-flight `mark_sent` covering the same scope.
    async fn mark_unsent(
        self: &Arc<Self>,
        (run, state): (&RunIdentity, &RunState),
        scope: MarkScope<'_>,
        command: &str,
    ) -> Result<(), RunStateError> {
        loop {
            let judged = self.judged.notified();
            tokio::pin!(judged);
            judged.as_mut().enable();
            let plan = self.book.lock().begin_marking(scope);
            if plan.entries.is_empty() {
                if !plan.wait_for_others {
                    return Ok(());
                }
                judged.await;
                continue;
            }
            let mut guard = MarkingGuard::new(Arc::clone(self), plan.entries.clone());
            let since = run.point_in_time();
            let first_command = command.to_owned();
            let written = plan.entries.clone();
            let persisted = state
                .write_with(Syncing::Sent, move |connection| {
                    mark_sent(connection, &written, &first_command, since)
                })
                .await?;
            {
                let mut book = self.book.lock();
                guard.disarm();
                book.finish_marking(&plan.entries, &persisted);
            }
            self.judged.notify_waiters();
            if !plan.wait_for_others {
                return Ok(());
            }
        }
    }
}

struct DeclaringGuard {
    shelf: Arc<Shelf>,
    ticket: Option<u64>,
    begun: Option<Owner>,
}

impl DeclaringGuard {
    fn new(shelf: Arc<Shelf>, ticket: u64) -> Self {
        Self {
            shelf,
            ticket: Some(ticket),
            begun: None,
        }
    }

    fn set_begun(&mut self, owner: Owner) {
        self.begun = Some(owner);
    }

    fn disarm_all(&mut self) -> u64 {
        self.begun = None;
        self.ticket
            .take()
            .expect("invariant: DeclaringGuard disarmed once")
    }

    fn disarm_keep_end_effect(&mut self) -> (u64, Option<Owner>) {
        let begun = self.begun.take();
        let ticket = self
            .ticket
            .take()
            .expect("invariant: DeclaringGuard disarmed once");
        (ticket, begun)
    }
}

impl Drop for DeclaringGuard {
    fn drop(&mut self) {
        if let Some(ticket) = self.ticket.take() {
            if let Some(mut book) = self.shelf.book.lock_on_drop() {
                book.finish_declaring(ticket);
            }
            if let Some(owner) = self.begun.take() {
                owner.end_effect();
            }
            self.shelf.judged.notify_waiters();
        }
    }
}

struct CloseGuard {
    shelf: Arc<Shelf>,
    entry: Option<i64>,
}

impl CloseGuard {
    fn new(shelf: Arc<Shelf>, entry: i64) -> Self {
        Self {
            shelf,
            entry: Some(entry),
        }
    }

    fn disarm(&mut self) {
        self.entry = None;
    }
}

impl Drop for CloseGuard {
    fn drop(&mut self) {
        if let Some(entry) = self.entry.take() {
            let removed = self
                .shelf
                .book
                .lock_on_drop()
                .and_then(|mut book| book.finish_closing(entry));
            if let Some(body) = removed {
                body.owner.end_effect();
            }
            self.shelf.judged.notify_waiters();
        }
    }
}

struct MarkingGuard {
    shelf: Arc<Shelf>,
    entries: Vec<i64>,
}

impl MarkingGuard {
    fn new(shelf: Arc<Shelf>, entries: Vec<i64>) -> Self {
        Self { shelf, entries }
    }

    fn disarm(&mut self) {
        self.entries.clear();
    }
}

impl Drop for MarkingGuard {
    fn drop(&mut self) {
        if !self.entries.is_empty() {
            if let Some(mut book) = self.shelf.book.lock_on_drop() {
                book.abort_marking(&self.entries);
            }
            self.shelf.judged.notify_waiters();
        }
    }
}

struct SettleGuard {
    shelf: Arc<Shelf>,
    entries: Vec<i64>,
}

impl SettleGuard {
    fn new(shelf: Arc<Shelf>, entries: Vec<i64>) -> Self {
        Self { shelf, entries }
    }

    fn disarm(&mut self) {
        self.entries.clear();
    }
}

impl Drop for SettleGuard {
    fn drop(&mut self) {
        if !self.entries.is_empty() {
            if let Some(mut book) = self.shelf.book.lock_on_drop() {
                book.abandon_settling(&self.entries);
            }
            self.shelf.judged.notify_waiters();
        }
    }
}

struct ReconcilingGuard {
    shelf: Arc<Shelf>,
    ticket: Option<u64>,
}

impl ReconcilingGuard {
    fn new(shelf: Arc<Shelf>, ticket: u64) -> Self {
        Self {
            shelf,
            ticket: Some(ticket),
        }
    }
}

impl Drop for ReconcilingGuard {
    fn drop(&mut self) {
        if let Some(ticket) = self.ticket.take() {
            if let Some(mut book) = self.shelf.book.lock_on_drop() {
                book.finish_reconciling(ticket);
            }
            self.shelf.judged.notify_waiters();
        }
    }
}

fn record_settled_observed(book: &mut Book, body: &Body, sent: bool) {
    if sent && !body.repeatable {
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
            sent,
            output: None,
            reason: None,
        });
    }
}

/// Captures the active browser page's visual frame and DOM snapshot (when a
/// [`crate::engine_context::TracePageCapturer`] is registered and Timeline
/// recording is active) and appends a `TimelineKind::Effect` step to `run`'s
/// Run trace (ADR 0031, ADR 0145).
async fn record_effect_timeline(
    run: &RunParts,
    operation: &str,
    key: &str,
    outcome: &str,
    context: &CallContext,
) {
    if !run.trace.is_timeline_active() {
        return;
    }
    context.mark_timeline_recorded();
    let form = context.form();
    let captured = context
        .engine()
        .capture_trace_page(run.identity.id().clone())
        .await;
    let (page_id, url, frame, dom_snapshot) = match captured {
        Some(page) => (
            page.page_id,
            page.url,
            page.frame_jpeg_base64
                .and_then(|b64| crate::run_trace::StoredArtifact::from_base64("image/jpeg", b64)),
            page.dom_snapshot_json.map(|bytes| {
                crate::run_trace::StoredArtifact::from_bytes("application/json", &bytes)
            }),
        ),
        None => (None, None, None, None),
    };
    if let Err(error) = run
        .trace
        .timeline_append(crate::run_trace::TimelineRecord {
            page_id,
            name: Some(goodfetch_protocol::naming::timeline_call(form, operation)),
            operation: Some(operation.to_owned()),
            client_form: Some(form),
            url,
            outcome: Some(outcome.to_owned()),
            message: Some(key.to_owned()),
            frame,
            dom_snapshot,
            ..crate::run_trace::TimelineRecord::new(
                goodfetch_protocol::run_trace::TimelineKind::Effect,
            )
        })
        .await
    {
        tracing::warn!(%error, operation, "effect Timeline record was not written");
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
    body: &CloseSnapshot,
    event: EffectEvent,
    output: Option<Value>,
    oversized: Option<u64>,
    limit: u64,
    context: &CallContext,
) -> (Result<EffectClosed, CallError>, Option<ObservedEffect>) {
    let (identity, state) = (&run.identity, &run.state);
    if body.marking_uncertain {
        let performed_at = identity.point_in_time();
        let masks = run.keys.secrets().mask().masks();
        let masked_output = output.map(|output| masks.json(&output, Scope::Kept));
        let input = CloseReconcileInput {
            number,
            entry: entry.to_owned(),
            body: body.clone(),
            event,
            masked_output,
            performed_at,
            oversized,
            limit,
        };
        return match state
            .write(move |connection| close_after_aborted_mark(connection, &input))
            .await
        {
            Ok(result) => result,
            Err(error) => (Err(unwritten(identity, &error, context)), None),
        };
    }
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
        Ok(next @ (Next::To(_) | Next::Unchanged)) => (Err(unexpected_close(entry, next)), None),
        Err(refused) => (Err(refusal(refused)), None),
    }
}

struct CloseReconcileInput {
    number: i64,
    entry: String,
    body: CloseSnapshot,
    event: EffectEvent,
    masked_output: Option<String>,
    performed_at: SystemTime,
    oversized: Option<u64>,
    limit: u64,
}

/// Applies `effect.close` inside a single SQLite writer transaction when an
/// earlier `mark_sent` write was cancelled or failed, reading the persisted
/// `sent` state from SQLite so a committed `state = 'sent'` row is never
/// dropped or misreported.
fn close_after_aborted_mark(
    connection: &rusqlite::Connection,
    input: &CloseReconcileInput,
) -> rusqlite::Result<(Result<EffectClosed, CallError>, Option<ObservedEffect>)> {
    let Some(found) = row(connection, input.number)? else {
        return Ok((Err(not_running(&input.entry)), None));
    };
    if let Some(closed) = found.closed()? {
        return Ok((Ok(closed), None));
    }
    let sent = found
        .sent_mark()?
        .map(|(command, since)| SentMark { command, since });
    let resolved = CloseSnapshot {
        request: input.body.request.clone(),
        key: input.body.key.clone(),
        repeatable: input.body.repeatable,
        sent,
        marking_uncertain: false,
    };
    match apply(resolved.state(), input.event) {
        Ok(Next::To(EffectState::Done)) => {
            done(
                connection,
                input.number,
                input.masked_output.as_deref(),
                input.performed_at,
            )?;
            let observed_output = input
                .masked_output
                .as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok());
            Ok((
                Ok(EffectClosed::Done {
                    performed_at: input.performed_at,
                }),
                Some(observed_closed(
                    &resolved.key,
                    ObservedEffectState::Performed,
                    resolved.sent.is_some(),
                    observed_output,
                    None,
                )),
            ))
        }
        Ok(Next::Dropped) => {
            drop_entry(connection, input.number)?;
            let sent = resolved.sent.is_some();
            let judged = match input.oversized {
                Some(size) if !sent => Err(output_invalid(&resolved.key, size, input.limit)),
                Some(_) | None => Ok(EffectClosed::Dropped { sent }),
            };
            Ok((
                judged,
                Some(observed_closed(
                    &resolved.key,
                    ObservedEffectState::NotPerformed,
                    sent,
                    None,
                    None,
                )),
            ))
        }
        Ok(Next::To(EffectState::Uncertain)) => {
            let (effect, reason) = resolved.uncertain(&input.entry, input.event);
            let reason_text = effect.reason.clone();
            turn_uncertain(connection, input.number, reason)?;
            Ok((
                Ok(EffectClosed::Uncertain {
                    effect: Box::new(effect),
                    cause: input
                        .oversized
                        .map(|_| EFFECT_OUTPUT_INVALID.name.to_owned()),
                }),
                Some(observed_closed(
                    &resolved.key,
                    ObservedEffectState::Uncertain,
                    true,
                    None,
                    Some(reason_text),
                )),
            ))
        }
        Ok(next @ (Next::To(_) | Next::Unchanged)) => {
            Ok((Err(unexpected_close(&input.entry, next)), None))
        }
        Err(refused) => Ok((Err(refusal(refused)), None)),
    }
}

fn unexpected_close(entry: &str, next: Next) -> CallError {
    CallError::protocol(
        ProtocolFailure::InternalError,
        format!(
            "the Effect journal judged the body of `{entry}` as {next:?}, which no close makes"
        ),
    )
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
