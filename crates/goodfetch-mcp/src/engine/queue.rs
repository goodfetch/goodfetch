//! Unsent MCP calls in commit order. A cancellation arrives by request ID,
//! a timer fires by ticket, and dispatch takes the oldest live ticket.

use std::collections::BTreeMap;

use goodfetch_protocol::connection::WaitedFor;
use goodfetch_protocol::settings::SettingLimit;
use goodfetch_rpc_client::deadline::{ActiveDeadline, Deadlines, now};
use goodfetch_rpc_client::in_flight::InFlightCap;
use tokio::time::Instant;
use tokio_util::time::delay_queue;

use super::TimeoutMap;
use super::admission::{
    CancelReply, PendingCall, QueueTicket, SubmittedCall, connection_closed_error,
};

#[derive(Default)]
pub(super) struct CallQueue {
    waiting: BTreeMap<QueueTicket, WaitingCall>,
    by_id: BTreeMap<i64, QueueTicket>,
    deadlines: Deadlines<QueueTicket>,
}

struct WaitingCall {
    call: PendingCall,
    deadline: Option<ActiveDeadline>,
    timer: Option<delay_queue::Key>,
}

pub(super) struct ReadyCall {
    pub(super) id: i64,
    pub(super) call: PendingCall,
    pub(super) first_dispatched_timeout_ms: Option<u64>,
}

impl WaitingCall {
    fn prepare(mut self, id: i64, current: Instant) -> Option<ReadyCall> {
        if self.call.reply.is_closed() {
            return None;
        }
        let first_dispatched_timeout_ms = match self.deadline {
            Some(deadline) => match deadline.prepare_first_dispatch(
                &mut self.call.frame,
                current,
                WaitedFor::CALLS_IN_FLIGHT,
            ) {
                Ok(rewritten) => rewritten,
                Err(error) => {
                    self.call.fail(error.to_error_object());
                    return None;
                }
            },
            None => None,
        };
        Some(ReadyCall {
            id,
            call: self.call,
            first_dispatched_timeout_ms,
        })
    }

    fn expire(self, current: Instant) {
        if let Some(deadline) = self.deadline {
            self.call.fail(
                deadline
                    .expired_error(current, WaitedFor::CALLS_IN_FLIGHT)
                    .to_error_object(),
            );
        }
    }
}

impl CallQueue {
    pub(super) fn set_timeouts(&mut self, timeouts: Vec<SettingLimit>) -> TimeoutMap {
        self.deadlines.set_timeouts(timeouts);
        self.deadlines.timeouts()
    }

    /// The common case needs neither a timer nor a place in either index.
    pub(super) fn submit(
        &mut self,
        submitted: SubmittedCall,
        cap: &InFlightCap,
    ) -> Option<ReadyCall> {
        let ticket = submitted.ticket;
        let mut waiting = WaitingCall {
            call: submitted.call,
            deadline: submitted
                .deadline
                .and_then(|deadline| self.deadlines.resolve_submitted(deadline)),
            timer: None,
        };
        let current = now();
        if self.waiting.is_empty() && cap.has_place() {
            return waiting.prepare(ticket.id, current);
        }
        if let Some(deadline) = &waiting.deadline {
            if deadline.is_expired(current) {
                waiting.expire(current);
                return None;
            }
            waiting.timer = self.deadlines.arm_resolved(ticket, deadline);
        }
        self.by_id.insert(ticket.id, ticket);
        self.waiting.insert(ticket, waiting);
        self.next_ready(cap)
    }

    pub(super) fn next_ready(&mut self, cap: &InFlightCap) -> Option<ReadyCall> {
        while let Some((&ticket, front)) = self.waiting.first_key_value() {
            let current = now();
            if front.call.reply.is_closed() {
                self.remove(ticket);
                continue;
            }
            if !cap.has_place() {
                if front
                    .deadline
                    .as_ref()
                    .is_some_and(|d| d.is_expired(current))
                {
                    self.remove(ticket)?.expire(current);
                    continue;
                }
                return None;
            }
            if let Some(ready) = self.remove(ticket)?.prepare(ticket.id, current) {
                return Some(ready);
            }
        }
        None
    }

    fn remove(&mut self, ticket: QueueTicket) -> Option<WaitingCall> {
        let waiting = self.waiting.remove(&ticket)?;
        self.by_id.remove(&ticket.id);
        self.deadlines.stop(waiting.timer);
        Some(waiting)
    }

    pub(super) fn cancel(&mut self, id: i64, reply: CancelReply) -> bool {
        let Some(&ticket) = self.by_id.get(&id) else {
            return false;
        };
        if let Some(waiting) = self.remove(ticket) {
            waiting.call.cancel(reply);
        }
        true
    }

    pub(super) async fn expire_next(&mut self) -> Option<()> {
        let ticket = self.deadlines.next_expired().await?;
        if let Some(waiting) = self.remove(ticket) {
            waiting.expire(now());
        }
        Some(())
    }

    pub(super) fn fail_all(&mut self, message: &str) {
        self.deadlines.clear();
        self.by_id.clear();
        for (_, waiting) in std::mem::take(&mut self.waiting) {
            waiting.call.fail(connection_closed_error(message));
        }
    }
}
