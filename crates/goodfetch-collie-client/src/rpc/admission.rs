//! A Connection admits a call before giving it to the correlator. The
//! mailbox and the frames awaiting dispatch share a lock so dropping a
//! caller can withdraw both, even when the correlator cannot run.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock, Weak};

use goodfetch_rpc_client::call_bounds::CallBounds;
use goodfetch_rpc_client::deadline::SubmittedDeadline;
use goodfetch_rpc_client::wire::{
    BorrowedRequest, cancel_notification, credit_notification, encode_line,
};
use goodfetch_rpc_client::write_queue::{Frame, Unwritten, WriteQueue};
use tokio::runtime::Handle;
use tokio::sync::mpsc;

use super::again::Retry;
use super::{Again, CallId, Command, Ended, Held, Outgoing, Waiting, encode_notification};
use crate::error::Error;
use crate::sync::{AtomicBool, Mutex};

/// Authoritative evidence recorded synchronously by the Connection's RPC
/// admission state when a Run-opening call crosses `Admission::dispatch` from
/// queued to sent (used by multi-Run selection starts to distinguish unsent
/// withdrawal from in-flight cancellation, ADR 0081).
#[doc(hidden)]
#[derive(Clone, Debug, Default)]
pub struct DispatchEvidence(Arc<AtomicBool>);

impl DispatchEvidence {
    /// Creates an undispatched evidence handle.
    #[must_use]
    pub fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    /// Records authoritatively that the request crossed `Admission::dispatch`
    /// from queued to sent under the admission mutex.
    pub(crate) fn mark_dispatched(&self) {
        self.0.store(true, Ordering::Release);
    }

    /// Returns whether the Connection's RPC admission transitioned this call
    /// from queued to sent.
    #[must_use]
    pub fn is_dispatched(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// Concurrent callers may finish encoding out of id order. Admission
/// order is the FIFO key on every link, including after a reconnect.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct Ticket {
    order: u64,
    pub(super) id: i64,
    /// Whether a sent call's cancellation must also reach the engine.
    pub(super) cancellable: bool,
}

/// One pending place, moved from the caller to the command to the call.
/// A command in the mailbox must not keep the mailbox alive.
pub(super) struct Permit {
    pub(super) ticket: Ticket,
    owner: Weak<Mutex<State>>,
}

impl Drop for Permit {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.upgrade() {
            let removed = owner
                .lock_on_drop()
                .and_then(|mut state| state.release(self.ticket.id));
            drop(removed);
        }
    }
}

pub(super) struct Frames {
    pub(super) line: Frame,
    pub(super) notes: Vec<Frame>,
    pub(super) again: Option<Again>,
}

enum Phase {
    Encoding,
    Queued {
        frames: Frames,
        dispatched: Option<DispatchEvidence>,
    },
    Sent,
}

struct State {
    bounds: CallBounds,
    closed: bool,
    last_id: i64,
    last_order: u64,
    commands: BTreeMap<u64, Command>,
    /// Named notifications stay in FIFO order until taken. A queued
    /// call can withdraw its own without scanning the whole mailbox.
    notes: BTreeMap<i64, BTreeSet<u64>>,
    calls: BTreeMap<i64, Phase>,
    /// A reader can settle a buffered batch after its call answered.
    /// Remember only older ids dispatched on this link, bounded by the
    /// calls still admitted at the last change of writer.
    before_link: i64,
    carried: BTreeSet<i64>,
    queued: Unwritten,
    writer: Unwritten,
}

impl State {
    fn next_id(&mut self) -> i64 {
        self.last_id += 1;
        self.last_id
    }

    fn next_order(&mut self) -> u64 {
        self.last_order += 1;
        self.last_order
    }

    fn push(&mut self, command: Command) {
        let order = self.next_order();
        if let Command::Notify(_, Some(id), _) = &command {
            self.notes.entry(*id).or_default().insert(order);
        }
        self.commands.insert(order, command);
    }

    fn pop(&mut self) -> Option<Command> {
        let (order, command) = self.commands.pop_first()?;
        if let Command::Notify(_, Some(id), _) = &command
            && let Some(orders) = self.notes.get_mut(id)
        {
            orders.remove(&order);
            if orders.is_empty() {
                self.notes.remove(id);
            }
        }
        Some(command)
    }

    /// Only a call waiting to be sent takes its notes with it. For
    /// a sent call the writer still owes the notes before its cancel.
    fn release(&mut self, id: i64) -> Option<(Phase, Vec<Command>)> {
        let phase = self.calls.remove(&id)?;
        let mut withdrawn = Vec::new();
        if matches!(phase, Phase::Queued { .. })
            && let Some(orders) = self.notes.remove(&id)
        {
            withdrawn.extend(
                orders
                    .into_iter()
                    .filter_map(|order| self.commands.remove(&order)),
            );
        }
        Some((phase, withdrawn))
    }

    fn stale_notification(&self, id: Option<i64>) -> bool {
        id.is_some_and(|id| {
            id > 0
                && id <= self.before_link
                && !self.carried.contains(&id)
                && !self.calls.contains_key(&id)
        })
    }
}

#[derive(Clone)]
pub(super) struct Admission(Arc<Mutex<State>>);

impl fmt::Debug for Admission {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Admission").finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub(super) struct Commands {
    admission: Admission,
    ended: Arc<OnceLock<Ended>>,
    ready: mpsc::Sender<()>,
    runtime: Handle,
}

pub(super) struct Inbox {
    admission: Admission,
    ready: mpsc::Receiver<()>,
}

impl Admission {
    pub(super) fn new_with_last_id(bounds: CallBounds, writes: &WriteQueue, last_id: i64) -> Self {
        Self(Arc::new(Mutex::new(State {
            bounds,
            closed: false,
            last_id,
            last_order: 0,
            commands: BTreeMap::new(),
            notes: BTreeMap::new(),
            calls: BTreeMap::new(),
            before_link: 0,
            carried: BTreeSet::new(),
            queued: Unwritten::default(),
            writer: writes.unwritten(),
        })))
    }

    pub(super) fn mailbox(
        &self,
        ended: Arc<OnceLock<Ended>>,
        runtime: Handle,
    ) -> (Commands, Inbox) {
        // The channel signals work only. A stalled correlator needs one
        // wakeup, however many callers submit and withdraw their calls.
        let (ready, wake) = mpsc::channel(1);
        (
            Commands {
                admission: self.clone(),
                ended,
                ready,
                runtime,
            },
            Inbox {
                admission: self.clone(),
                ready: wake,
            },
        )
    }

    pub(super) fn next_id(&self) -> i64 {
        self.0.lock().next_id()
    }

    /// Install the new writer and charge all retries in the same critical
    /// section. Admission sees either the old writer or its replacements.
    pub(super) fn writer(&self, writes: &WriteQueue, retries: Vec<Retry>) {
        let mut state = self.0.lock();
        state.writer = writes.unwritten();
        state.before_link = state.last_id;
        state.carried.clear();
        let State { calls, queued, .. } = &mut *state;
        for retry in retries {
            // Cancellation can win while the retry is being encoded.
            // Its command will remove the held call and stop its timer.
            if let Some(phase) = calls.get_mut(&retry.id) {
                *phase = Phase::Queued {
                    frames: Frames {
                        line: queued.charge(retry.line),
                        notes: retry
                            .notes
                            .into_iter()
                            .map(|note| queued.charge(note))
                            .collect(),
                        again: Some(retry.again),
                    },
                    dispatched: None,
                };
            }
        }
    }

    /// Once the writer owns a frame, abandoning its call can no longer
    /// release its bytes. If abandonment won, there is nothing to send.
    pub(super) fn dispatch(&self, id: i64) -> Option<Frames> {
        let mut state = self.0.lock();
        let phase = state.calls.get_mut(&id)?;
        let Phase::Queued {
            mut frames,
            dispatched,
        } = std::mem::replace(phase, Phase::Sent)
        else {
            return None;
        };
        if let Some(evidence) = dispatched {
            evidence.mark_dispatched();
        }
        if id <= state.before_link {
            state.carried.insert(id);
        }
        frames.line.dispatch(&state.writer);
        for note in &mut frames.notes {
            note.dispatch(&state.writer);
        }
        Some(frames)
    }

    /// Hold a notification behind its call, or hand it to the writer.
    pub(super) fn note(
        &self,
        id: Option<i64>,
        mut frame: Frame,
        credits: Option<u32>,
    ) -> Option<Frame> {
        let mut state = self.0.lock();
        if let Some(Phase::Queued { frames, .. }) = id.and_then(|id| state.calls.get_mut(&id)) {
            if let Some(again) = &mut frames.again
                && let Some(credits) = credits
            {
                again.granted(u64::from(credits));
            }
            frames.notes.push(frame);
            return None;
        }
        // A reconnect can overtake a notification already in the mailbox.
        if state.stale_notification(id) {
            return None;
        }
        frame.dispatch(&state.writer);
        Some(frame)
    }
}

impl Commands {
    pub(super) fn is_closed(&self) -> bool {
        self.admission.0.lock().closed
    }

    fn ended(&self) -> Error {
        self.ended.get().map_or_else(Error::closed, Ended::error)
    }

    fn prepare(&self, call: &Outgoing, cancellable: bool) -> Result<(Permit, Vec<u8>), Error> {
        let mut state = self.admission.0.lock();
        if state.closed {
            drop(state);
            return Err(self.ended());
        }
        if let Some(error) = state.bounds.refuses_pending(state.calls.len()) {
            drop(state);
            return Err(Error::from_overloaded(&error()));
        }
        let id = state.next_id();
        state.calls.insert(id, Phase::Encoding);
        drop(state);
        let permit = Permit {
            ticket: Ticket {
                order: 0,
                id,
                cancellable,
            },
            owner: Arc::downgrade(&self.admission.0),
        };
        let line = encode_line(&BorrowedRequest::new(id, &call.method, &call.params))
            .map_err(Error::from_wire_error)?;
        Ok((permit, line))
    }

    pub(super) fn submit(&self, call: Outgoing, credits: Option<u32>, cancellable: bool) -> CallId {
        let (mut permit, line) = match self.prepare(&call, cancellable) {
            Ok(prepared) => prepared,
            Err(error) => return call.refuse(error),
        };
        let credit = credits.and_then(|credits| {
            encode_notification(&credit_notification(permit.ticket.id, credits))
        });
        let submitted_deadline = call
            .timeout
            .map(|deadline| SubmittedDeadline::stamp(deadline, &self.runtime));
        let mut state = self.admission.0.lock();
        let waiting = state.queued.bytes().saturating_add(state.writer.bytes());
        if state.closed {
            drop(state);
            drop(permit);
            return call.refuse(self.ended());
        }
        if let Some(error) = state.bounds.refuses_bytes(waiting, line.len()) {
            drop(state);
            drop(permit);
            return call.refuse(Error::from_overloaded(&error()));
        }
        // The initial credit must follow the request even at saturation.
        // Charge both before another caller can reserve bytes.
        let frames = Frames {
            line: state.queued.charge(line),
            notes: credit
                .into_iter()
                .map(|note| state.queued.charge(note))
                .collect(),
            again: None,
        };
        permit.ticket.order = state.next_order();
        let ticket = permit.ticket;
        state.calls.insert(
            ticket.id,
            Phase::Queued {
                frames,
                dispatched: call.dispatched,
            },
        );
        state.commands.insert(
            ticket.order,
            Command::Call(
                Box::new(Held {
                    waiting: Waiting {
                        permit,
                        method: call.method,
                        reply: call.reply,
                        deadline: None,
                        timer_key: None,
                        notified: call.notified,
                    },
                    on_sent: call.on_sent,
                    credits,
                    first_dispatched_timeout_ms: None,
                    streams_itself: call.streams_itself,
                    resend: call.resend,
                }),
                submitted_deadline,
            ),
        );
        drop(state);
        self.wake();
        CallId(Some(ticket))
    }

    pub(super) fn cancel(&self, ticket: Ticket) {
        // Encode outside the lock. Only a sent call owes this frame.
        let line = ticket
            .cancellable
            .then(|| encode_notification(&cancel_notification(ticket.id)))
            .flatten();
        let Some(mut state) = self.admission.0.lock_on_drop() else {
            return;
        };
        let Some((phase, notes)) = state.release(ticket.id) else {
            return;
        };
        // The correlator needs to stop a timer or cancel a sent call only
        // if it took the command. An untouched call leaves no tombstone.
        let withdrawn = state.commands.remove(&ticket.order);
        let taken = withdrawn.is_none() && !state.closed;
        if taken {
            let frame = if matches!(phase, Phase::Sent) {
                line.map(|line| state.queued.charge(line))
            } else {
                None
            };
            state.push(Command::Cancel(ticket, frame));
        }
        drop(state);
        drop((phase, notes, withdrawn));
        if taken {
            self.wake();
        }
    }

    pub(super) fn hand(&self, command: Command) {
        let Some(mut state) = self.admission.0.lock_on_drop() else {
            return;
        };
        if state.closed {
            return;
        }
        state.closed = matches!(command, Command::Close);
        state.push(command);
        drop(state);
        self.wake();
    }

    pub(super) fn notify(&self, line: Vec<u8>, id: Option<i64>, credits: Option<u32>) {
        let mut state = self.admission.0.lock();
        // A reader may first hear its sent id after its stream ended.
        if state.closed || state.stale_notification(id) {
            return;
        }
        let frame = state.queued.charge(line);
        state.push(Command::Notify(frame, id, credits));
        drop(state);
        self.wake();
    }

    fn wake(&self) {
        let _full_or_closed = self.ready.try_send(());
    }
}

impl Inbox {
    pub(super) async fn recv(&mut self) -> Option<Command> {
        tokio::task::coop::consume_budget().await;
        loop {
            if let Some(command) = self.admission.0.lock().pop() {
                return Some(command);
            }
            self.ready.recv().await?;
        }
    }

    pub(super) fn close(&mut self) -> BTreeMap<u64, Command> {
        let Some(mut state) = self.admission.0.lock_on_drop() else {
            return BTreeMap::new();
        };
        state.closed = true;
        state.notes.clear();
        std::mem::take(&mut state.commands)
    }
}

impl Drop for Inbox {
    fn drop(&mut self) {
        drop(self.close());
    }
}
