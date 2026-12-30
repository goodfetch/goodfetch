//! The correlation's side of reaching the engine again once the link
//! dropped (spec 606): what each call is sent again with, counted as its
//! stream is read, how the calls are held meanwhile, and the attempts
//! themselves, each a new link greeted with `hello` ahead of every call
//! held.

use std::future::Future;
use std::io;
use std::pin::pin;

use goodfetch_protocol::connection::{EngineExitedDetails, EngineInstance, HELLO, HelloResult};
use goodfetch_protocol::jsonrpc::{ErrorObject, Message, Request, RequestId, Version};
use goodfetch_protocol::log::LOG;
use goodfetch_rpc_client::in_flight::InFlightCap;
use goodfetch_rpc_client::wire::{credit_notification, encode_line};
use goodfetch_rpc_client::write_queue::{self, WriteQueue, run_writer};
use serde_json::Value;

use super::{Admission, Calls, Held, Inbox, Input, Pending, encode_notification};
use crate::error::Error;
use crate::logging;
use crate::relink::{self, Relinking};

/// How a Connection ended, which fails each call left waiting and every
/// later one alike.
#[derive(Debug)]
pub(super) enum Ended {
    /// The Client closed it.
    Closed,
    /// The engine's side ended it, with nothing to tell how its engine
    /// ended.
    Dropped,
    /// Its engine ended, as `details` tell.
    Exited(EngineExitedDetails),
    /// The engine, reached again, refused its greeting with this error.
    Refused(ErrorObject),
    /// The engine, reached again, answered its greeting unreadably so.
    Unreadable(String),
    /// Reaching the engine again failed within `timeout.connect`, the last
    /// attempt for this cause.
    GaveUp(String),
}

impl Ended {
    pub(super) fn error(&self) -> Error {
        match self {
            Self::Closed => Error::closed(),
            Self::Dropped => Error::dropped(),
            Self::Exited(details) => Error::engine_exited(details),
            Self::Refused(error) => Error::answered(error.clone()),
            Self::Unreadable(cause) => Error::shape(serde::de::Error::custom(cause)),
            Self::GaveUp(cause) => Error::gave_up(io::Error::other(cause.clone())),
        }
    }

    /// The error a call still in flight or queued when the Connection
    /// ended fails with: the Client's close cancelled it (ADR 0078), and
    /// any other end fails it as it fails a later call.
    pub(super) fn in_flight_error(&self) -> Error {
        match self {
            Self::Closed => Error::cancelled_by_close(),
            ended => ended.error(),
        }
    }
}

/// What a call is sent again with on a new link, once its link dropped.
pub(super) struct Again {
    /// Its line as first sent.
    line: Vec<u8>,
    /// What a stream resumes after; none for a call sent again as it was.
    resumed: Option<Resumed>,
}

/// What a stream is sent again with: after the last item read, granted
/// the credits it still had.
struct Resumed {
    stream: relink::Stream,
    /// The credits granted on the current link.
    granted: u64,
    /// The items received on it, each of which used one.
    received: u64,
    /// Where the last item read stands: an event's position or a Record's
    /// number.
    last: Option<u64>,
}

/// The request and any remaining credits to transfer together when the link drops.
pub(super) struct Retry {
    pub(super) id: i64,
    pub(super) line: Vec<u8>,
    pub(super) notes: Vec<Vec<u8>>,
    pub(super) again: Again,
}

impl Again {
    /// What a call of `method`, first sent as `line`, is sent again with;
    /// none when `resend` is false, when it never is (see [`relink::resend`]),
    /// nor when it `streams_itself` items no new link resumes after, as a
    /// page's listener does.
    pub(super) fn of(
        method: &str,
        line: &[u8],
        streams_itself: bool,
        resend: bool,
    ) -> Option<Self> {
        if !resend {
            return None;
        }
        let resumed = match relink::resend(method) {
            relink::Resend::Never => return None,
            relink::Resend::AsItWas if streams_itself => return None,
            relink::Resend::AsItWas => None,
            relink::Resend::Resumed(stream) => Some(Resumed {
                stream,
                granted: 0,
                received: 0,
                last: None,
            }),
        };
        Some(Self {
            line: line.to_vec(),
            resumed,
        })
    }

    /// Counts `credits` more granted to its stream, if it resumes one.
    pub(super) fn granted(&mut self, credits: u64) {
        if let Some(resumed) = &mut self.resumed {
            resumed.granted = resumed.granted.saturating_add(credits);
        }
    }

    /// Counts the items its stream's notification `method` carries, and
    /// where the last stands.
    pub(super) fn read(&mut self, method: &str, params: &Value) {
        let Some(resumed) = &mut self.resumed else {
            return;
        };
        if let Some((items, last)) = resumed.stream.read(method, params) {
            resumed.received = resumed.received.saturating_add(items);
            if last.is_some() {
                resumed.last = last;
            }
        }
    }

    /// The call `id`'s request on a new link and the notifications naming
    /// it, and what it is sent again with on the link after; none when its
    /// line no longer reads as a request. A stream of events resumes after
    /// the last as `instance`, the dropped link's engine, published it.
    fn resent(mut self, id: i64, instance: Option<&EngineInstance>) -> Option<Retry> {
        let Some(resumed) = &mut self.resumed else {
            return Some(Retry {
                id,
                line: self.line.clone(),
                notes: Vec::new(),
                again: self,
            });
        };
        let mut request: Request = serde_json::from_slice(&self.line).ok()?;
        if let (Some(params), Some(last)) = (&mut request.params, resumed.last) {
            resumed.stream.resume(params, last, instance);
        }
        let line = encode_line(&request).ok()?;
        let credits = resumed.granted.saturating_sub(resumed.received);
        resumed.granted = credits;
        resumed.received = 0;
        let notes = u32::try_from(credits)
            .ok()
            .filter(|credits| *credits > 0)
            .and_then(|credits| encode_notification(&credit_notification(id, credits)))
            .into_iter()
            .collect();
        Some(Retry {
            id,
            line,
            notes,
            again: self,
        })
    }
}

impl Calls {
    /// Holds every call from now on, once the link dropped: queues again,
    /// in admission order, each call it may send again, ahead of those
    /// queued before, which keep their timers, and fails every other one
    /// with `connection_lost`. A call whose engine kept its deadline is
    /// timed by the Client again, from when it was taken. The dropped
    /// link's output closes, so an answer to one of its engine's requests
    /// fails as closed.
    pub(super) fn hold(&mut self) {
        // An unanswered call holds no place on the next link.
        self.in_flight = InFlightCap::Holding;
        let (closed, _unwritten) = write_queue::write_queue();
        let mut retries = Vec::new();
        let mut lost = Vec::new();
        let instance = self.instance.take();
        let held_at = super::now();
        for (id, call) in std::mem::take(&mut self.pending) {
            let Pending {
                mut waiting,
                engine_keeps,
                first_dispatched_timeout_ms,
                again,
            } = call;
            let ticket = waiting.permit.ticket;
            let resent = again.and_then(|again| again.resent(id, instance.as_ref()));
            let Some(retry) = resent else {
                self.deadlines.stop(waiting.timer_key());
                lost.push(waiting);
                continue;
            };
            if waiting.deadline.is_none()
                && let Some(kept) = engine_keeps
                && let Some((key, rearmed)) = self.deadlines.rearm_for_hold(ticket, kept, held_at)
            {
                waiting.deadline = Some(rearmed);
                waiting.timer_key = Some(key);
            }
            retries.push(retry);
            self.queued.insert(
                ticket,
                Held {
                    waiting,
                    on_sent: None,
                    credits: None,
                    first_dispatched_timeout_ms,
                    streams_itself: false,
                    resend: true,
                },
            );
        }
        // An awakened caller can submit a new request immediately.
        // Transfer every retry before releasing any lost caller.
        self.admission.writer(&closed, retries);
        self.writes = closed;
        for waiting in lost {
            let error = if waiting.notified.is_some() {
                Error::lost_stream()
            } else {
                Error::lost_call()
            };
            waiting.fail(error);
        }
    }

    /// Sends the calls held over `writes`, a new link's output, whose
    /// engine's `hello` answered `said`.
    pub(super) fn relinked(&mut self, writes: WriteQueue, said: HelloResult) {
        self.writes = writes;
        self.instance = Some(said.engine_instance);
        *self.shared_timeouts.lock() = said
            .timeouts
            .iter()
            .map(|limit| (limit.key.clone(), limit.clone()))
            .collect();
        self.deadlines.set_timeouts(said.timeouts);
        self.expire_late_held();
        self.cap(said.max_calls_in_flight);
    }
}

/// Runs `work` while taking calls and passing their deadlines: what it
/// gave, or `None` once the Client closed the Connection meanwhile.
async fn meanwhile<T>(
    work: impl Future<Output = T>,
    commands: &mut Inbox,
    calls: &mut Calls,
) -> Option<T> {
    let mut work = pin!(work);
    loop {
        tokio::select! {
            done = &mut work => return Some(done),
            command = commands.recv() => if !calls.command(command) {
                return None;
            },
            Some(id) = calls.deadlines.next_expired() => {
                calls.expire(id);
            }
        }
    }
}

/// Reaches the engine again as `relinking` says once the link dropped for
/// `cause`, holding the calls meanwhile and waiting the backoff before
/// each attempt: the new link's input, its held calls sent; how the
/// Connection ended otherwise.
pub(super) async fn relink(
    relinking: &Relinking,
    mut cause: String,
    commands: &mut Inbox,
    calls: &mut Calls,
) -> Result<Input, Ended> {
    calls.hold();
    let expiry = relinking
        .within()
        .map(|within| tokio::time::sleep(within).deadline());
    let mut attempt = 0_u32;
    loop {
        let wait = tokio::time::sleep(relink::delay(attempt));
        attempt = attempt.saturating_add(1);
        if expiry.is_some_and(|expiry| wait.deadline() >= expiry) {
            return Err(Ended::GaveUp(cause));
        }
        meanwhile(wait, commands, calls)
            .await
            .ok_or(Ended::Closed)?;
        let greeting = greet(relinking, calls.admission.clone());
        let greeted = match expiry {
            Some(expiry) => meanwhile(tokio::time::timeout_at(expiry, greeting), commands, calls)
                .await
                .ok_or(Ended::Closed)?
                .unwrap_or_else(|_| {
                    Err(Attempt::Failed(
                        "timeout.connect passed while reaching the engine again".to_owned(),
                    ))
                }),
            None => meanwhile(greeting, commands, calls)
                .await
                .ok_or(Ended::Closed)?,
        };
        match greeted {
            Ok(Greeted {
                input,
                writes,
                said,
            }) => {
                relinking.note_instance(said.engine_instance.clone());
                calls.relinked(writes, said);
                relinking.reached();
                return Ok(input);
            }
            Err(Attempt::Failed(failed)) => {
                tracing::debug!(target: logging::CLIENT, cause = %failed, "an attempt to reach the engine again failed");
                cause = failed;
            }
            Err(Attempt::Ended(ended)) => return Err(ended),
        }
    }
}

/// A new link, greeted.
struct Greeted {
    input: Input,
    writes: WriteQueue,
    said: HelloResult,
}

/// How an attempt to reach the engine again that greeted no link went.
enum Attempt {
    /// It failed for this cause; the next one may not.
    Failed(String),
    /// The engine answered the greeting, and the Connection ends so.
    Ended(Ended),
}

/// Greets a new link with `hello` before sending any held call. Until
/// the answer arrives the Connection relays only the engine's logs.
async fn greet(relinking: &Relinking, admission: Admission) -> Result<Greeted, Attempt> {
    let id = admission.next_id();
    let failed = |cause: &dyn std::fmt::Display| Attempt::Failed(cause.to_string());
    let link = relinking.reopen().await.map_err(|error| failed(&error))?;
    let (engine_output, engine_input, _exit) = link.split();
    let (writes, unwritten) = write_queue::write_queue();
    admission.writer(&writes, Vec::new());
    let writing = relinking.spawn(run_writer(unwritten, engine_input, None));
    let mut input = Input::new(engine_output, writing);
    let hello = Request {
        jsonrpc: Version,
        id: RequestId::Number(id),
        method: HELLO.to_owned(),
        params: Some(serde_json::to_value(relinking.greeting()).map_err(|error| failed(&error))?),
    };
    let greeting = encode_line(&hello).map_err(|error| failed(&error))?;
    writes
        .send_control(greeting)
        .map_err(|_frame| failed(&"the new link's output closed"))?;
    loop {
        let read = tokio::select! {
            () = writes.closed() => return Err(failed(&"the new link's output closed")),
            read = input.lines.next_line() => read,
        }
        .map_err(|error| failed(&error))?
        .ok_or_else(|| failed(&"the engine closed the new link before it answered `hello`"))?;
        match serde_json::from_str::<Message>(&read) {
            Ok(Message::Response(answer)) if answer.id == hello.id => {
                let said = serde_json::from_value(answer.result)
                    .map_err(|error| Attempt::Ended(Ended::Unreadable(error.to_string())))?;
                return Ok(Greeted {
                    input,
                    writes,
                    said,
                });
            }
            Ok(Message::Error(refused)) if refused.id.as_ref() == Some(&hello.id) => {
                return Err(Attempt::Ended(Ended::Refused(refused.error)));
            }
            Ok(Message::Notification(notification)) if notification.method == LOG => {
                logging::relay(notification.params);
            }
            _ => {
                tracing::debug!(target: logging::CLIENT, "a line before `hello`'s answer on a new link");
            }
        }
    }
}
