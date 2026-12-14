//! The correlation's side of reaching the engine again once the link
//! dropped (spec 606): what each call is sent again with, counted as its
//! stream is read, how the calls are held meanwhile, and the attempts
//! themselves, each a new link greeted with `hello` ahead of every call
//! held.

use std::future::Future;
use std::pin::pin;

use goodfetch_protocol::connection::{EngineInstance, HELLO, HelloResult};
use goodfetch_protocol::jsonrpc::{Message, Request, RequestId, Version};
use goodfetch_protocol::log::LOG;
use serde_json::Value;

use super::notification::{credited, encoded};
use super::{Admission, Calls, Ended, Held, Inbox, Input, Pending, write};
use crate::error::Error;
use crate::line;
use crate::logging;
use crate::relink::{self, Relinking};
use crate::write_queue::{self, WriteQueue};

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
    /// none when it never is (see [`relink::resend`]), nor when it
    /// `streams_itself` items no new link resumes after, as a page's
    /// listener does.
    pub(super) fn of(method: &str, line: &[u8], streams_itself: bool) -> Option<Self> {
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
        let line = line::encode(&request).ok()?;
        let credits = resumed.granted.saturating_sub(resumed.received);
        resumed.granted = credits;
        resumed.received = 0;
        let notes = u32::try_from(credits)
            .ok()
            .filter(|credits| *credits > 0)
            .and_then(|credits| encoded(&credited(id, credits)))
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
    fn hold(&mut self) {
        self.holding = true;
        let (closed, _unwritten) = write_queue::write_queue();
        let mut retries = Vec::new();
        let mut lost = Vec::new();
        // A call cancelled and not answered yet holds no place on the new
        // link.
        self.in_flight.clear();
        let instance = self.instance.take();
        for (id, call) in std::mem::take(&mut self.pending) {
            let Pending {
                mut waiting,
                engine_keeps,
                again,
            } = call;
            let ticket = waiting.permit.ticket;
            waiting.deadline = waiting.deadline.or_else(|| {
                engine_keeps.map(|(at, kept)| (self.deadlines.insert_at(ticket, at), kept))
            });
            let resent = again.and_then(|again| again.resent(id, instance.as_ref()));
            let Some(retry) = resent else {
                self.stop_timer(waiting.deadline.map(|(key, _)| key));
                lost.push(waiting);
                continue;
            };
            retries.push(retry);
            self.queued.insert(
                ticket,
                Held {
                    waiting,
                    on_sent: None,
                    credits: None,
                    streams_itself: false,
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
    fn relinked(&mut self, writes: WriteQueue, said: HelloResult) {
        self.writes = writes;
        self.cap = said
            .max_calls_in_flight
            .map(|cap| usize::try_from(cap.get()).unwrap_or(usize::MAX));
        self.instance = Some(said.engine_instance);
        self.holding = false;
        self.drain();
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
            Some(id) = calls.next_expired() => {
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
    let writing = relinking.spawn(write(engine_input, unwritten));
    let mut input = Input::new(engine_output, writing);
    let hello = Request {
        jsonrpc: Version,
        id: RequestId::Number(id),
        method: HELLO.to_owned(),
        params: Some(serde_json::to_value(relinking.greeting()).map_err(|error| failed(&error))?),
    };
    let greeting = line::encode(&hello).map_err(|error| failed(&error))?;
    writes
        .send(greeting)
        .map_err(|()| failed(&"the new link's output closed"))?;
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

#[cfg(test)]
mod tests {
    use std::sync::{Arc, OnceLock};
    use std::task::{Context, Wake, Waker};

    use goodfetch_protocol::connection::{ConnectionOverloadedDetails, OverloadedBound};
    use serde_json::{Value, json};
    use tokio::sync::oneshot;

    use super::{Admission, Again, Calls, Error, write_queue};
    use crate::call_bounds::CallBounds;
    use crate::rpc::{Commands, Outgoing, OutgoingParams};

    fn call(method: &'static str) -> (Outgoing, oneshot::Receiver<Result<Value, Error>>) {
        let (reply, replied) = oneshot::channel();
        let call = Outgoing {
            method: method.into(),
            params: OutgoingParams::Owned(Value::Null),
            timeout: None,
            reply,
            notified: None,
            on_sent: None,
            streams_itself: false,
        };
        (call, replied)
    }

    /// Submit synchronously as soon as the lost effect wakes its caller.
    struct Caller {
        commands: Commands,
        refused: OnceLock<OverloadedBound>,
    }

    impl Wake for Caller {
        fn wake(self: Arc<Self>) {
            let (request, mut reply) = call("run.list");
            let _id = self.commands.submit(request, None, false);
            if let Ok(Err(error)) = reply.try_recv()
                && let Some(details) = error.details::<ConnectionOverloadedDetails>()
            {
                self.refused.set(details.bound).unwrap();
            }
        }
    }

    #[test]
    fn a_retried_read_counts_towards_the_byte_bound_when_a_lost_call_wakes() {
        goodfetch_test_support::runtime().block_on(async {
            let (writes, mut lines) = write_queue::write_queue();
            let settings = json!({"connection": {"max_queued_write_bytes": 1}});
            let bounds = CallBounds::of(settings.as_object().unwrap()).unwrap();
            let admission = Admission::new(bounds, &writes);
            let (commands, mut inbox) = admission.mailbox(Arc::new(OnceLock::new()));
            let mut calls = Calls::new(writes, admission);

            let (effect, mut lost) = call("run.finish");
            let _id = commands.submit(effect, None, true);
            assert!(calls.command(inbox.recv().await));
            drop(lines.next().await.unwrap());
            let (read, _reply) = call("run.list");
            let read_id = commands.submit(read, None, false).0.unwrap().id;
            assert!(calls.command(inbox.recv().await));
            let partial = lines.next().await.unwrap();
            let retry = Again::of("run.list", partial.line(), false).unwrap();
            calls.pending.get_mut(&read_id).unwrap().again = Some(retry);

            let caller = Arc::new(Caller {
                commands,
                refused: OnceLock::new(),
            });
            let waker = Waker::from(Arc::clone(&caller));
            assert!(
                std::pin::Pin::new(&mut lost)
                    .poll(&mut Context::from_waker(&waker))
                    .is_pending()
            );
            calls.hold();
            assert_eq!(
                caller.refused.get(),
                Some(&OverloadedBound::QueuedWriteBytes)
            );
            assert_eq!(calls.queued.len(), 1);
        });
    }
}
