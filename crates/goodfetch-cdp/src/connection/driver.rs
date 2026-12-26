//! The browser pipe actor ([`Driver`]), its message dispatch, panic/drop
//! clean-up, and the pipe fuzz target (ADRs 0067, 0140, 0148).

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use goodfetch_counted_work::{CountedWork, Row};
use serde_json::value::RawValue;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::sync::{mpsc, oneshot, watch};

use super::envelope::{Envelope, error_parts, range_in, text};
use super::event::{self, Event};
use super::readers::{EVENT_BYTES, Readers, Shared};
use super::{
    AuthPrimingSessions, Connection, Driver, Ended, Request, SessionId, SubscriptionEnd,
    count_interception,
};
use crate::failure::{Failure, PartyText, Refusal};
use crate::framing::{Framer, FramingError};

/// The bytes read from the pipe at once.
const READ: usize = 64 * 1024;

struct Pending {
    method: Cow<'static, str>,
    /// The target's session it was sent on, if any.
    session: Option<SessionId>,
    answer: oneshot::Sender<Result<Bytes, Failure>>,
}

/// The browser's event that a target's session ended: its target closed,
/// or its browser context was disposed under it.
const DETACHED: &str = "Target.detachedFromTarget";

/// The code of Chromium's refusal of a command on a session it no longer
/// has.
const NO_SESSION: i64 = -32001;

impl<R, W> Driver<R, W>
where
    R: AsyncRead + Unpin + Send,
    W: AsyncWrite + Unpin + Send,
{
    /// Runs the connection until the browser closes it or every handle is
    /// dropped, and says which. Every command still waiting when it ends,
    /// including one queued as it ends, fails with [`Failure::Disconnected`].
    ///
    /// # Cancel safety
    ///
    /// Dropping or unwinding the future runs its clean-up: every command in
    /// flight and every already-queued command fails with
    /// [`Failure::Disconnected`], every subscription ends with
    /// [`SubscriptionEnd::Disconnected`], and the connection marks itself
    /// closed. Use [`Self::run_until`] when a supervisor needs to stop the
    /// driver early (issue 2594).
    pub async fn run(self) -> Ended {
        self.run_until(std::future::pending::<()>()).await
    }

    /// Runs the connection as [`Self::run`] does, stopping cleanly once `stop`
    /// resolves so its requests channel is closed and drained before returning
    /// (issue 2594).
    ///
    /// # Cancel safety
    ///
    /// Dropping or unwinding the future runs the same clean-up as
    /// [`Self::run`].
    pub async fn run_until<F: Future>(mut self, stop: F) -> Ended {
        tokio::pin!(stop);
        let mut framer = Framer::with_limit(self.frame_limit);
        let mut cleanup = DriverCleanup {
            pending: BTreeMap::new(),
            readers: Readers::new(self.event_bytes),
            joining: self.joining,
            closed: self.closed,
            requests: self.requests,
            left: self.left,
            work: self.work,
            cleaned: false,
        };
        let mut buffer = vec![0; READ];
        let ended = loop {
            tokio::select! {
                _ = &mut stop => break Ended::Closed,
                request = cleanup.requests.recv() => {
                    let Some(Request { id, method, session, bytes, answer, count_fetch }) = request else {
                        break Ended::Dropped;
                    };
                    tracing::trace!(target: "goodfetch::cdp::command", method = method.as_ref(), id, "sending");
                    cleanup.work.count(Row::CdpSends);
                    if count_fetch {
                        count_interception(
                            &cleanup.work,
                            &method,
                            session.as_ref(),
                            &self.auth_priming,
                        );
                    }
                    if let Err(error) = self.writer.write_all(&bytes).await {
                        let _ = answer.send(Err(Failure::Disconnected));
                        break Ended::Broken(error.kind());
                    }
                    // A caller that left before its command was written was
                    // already looked for: its command does not wait.
                    if !answer.is_closed() {
                        cleanup.pending.insert(id, Pending { method, session, answer });
                    }
                }
                Some(()) = cleanup.left.recv() => forget(&mut cleanup.pending),
                read = self.reader.read(&mut buffer) => {
                    match read {
                        Ok(0) => break Ended::Closed,
                        Ok(count) => framer.push(&buffer[..count]),
                        Err(error) => break Ended::Broken(error.kind()),
                    }
                    loop {
                        match framer.next_frame() {
                            Ok(Some(bytes)) => {
                                dispatch(
                                    bytes,
                                    &mut cleanup.pending,
                                    &mut cleanup.readers,
                                    &cleanup.joining,
                                    &cleanup.work,
                                    &self.auth_priming,
                                );
                            }
                            Ok(None) => break,
                            Err(FramingError::TooLarge { answering }) => {
                                dropped(answering, &mut cleanup.pending);
                            }
                        }
                    }
                }
            }
        };
        cleanup.finish().await;
        ended
    }
}

/// Clean-up guard for [`Driver::run`]: runs on normal exit and on unwind or
/// drop so pending commands are answered and every subscription ends even if
/// the driver panics (ADR 0148).
struct DriverCleanup {
    pending: BTreeMap<u64, Pending>,
    readers: Readers,
    joining: Shared,
    closed: watch::Sender<bool>,
    requests: mpsc::Receiver<Request>,
    left: mpsc::Receiver<()>,
    work: CountedWork,
    cleaned: bool,
}

impl DriverCleanup {
    /// Answers every pending command, ends every subscription (including those
    /// still waiting to join), marks the connection closed, and closes the
    /// request queue.
    fn clean_sync(&mut self) {
        if self.cleaned {
            return;
        }
        self.cleaned = true;
        // A caller that left before the end told the driver before its
        // handle went: its word is taken first, so its command is no orphan.
        if self.left.try_recv().is_ok() {
            forget(&mut self.pending);
        }
        for (_, Pending { answer, .. }) in std::mem::take(&mut self.pending) {
            if answer.is_closed() {
                self.work.count(Row::CdpPendingOrphans);
            }
            let _ = answer.send(Err(Failure::Disconnected));
        }
        self.readers
            .end(SubscriptionEnd::Disconnected, &self.joining);
        self.closed.send_replace(true);
        self.requests.close();
    }

    /// Normal end: cleans up synchronously, then waits for any in-flight
    /// request queue permits to flush and fails each (#2525).
    async fn finish(mut self) {
        self.clean_sync();
        // A send takes its place in the queue, then queues its request: a
        // request queued after the receiver dropped is never dropped while a
        // handle lives, so its command would wait for good, and every one
        // queued behind it (#2525). After `close`, `recv` waits for each
        // place taken to be filled and then answers `None`.
        while let Some(Request { answer, .. }) = self.requests.recv().await {
            let _ = answer.send(Err(Failure::Disconnected));
        }
    }
}

impl Drop for DriverCleanup {
    fn drop(&mut self) {
        if !self.cleaned {
            self.clean_sync();
            while let Ok(Request { answer, .. }) = self.requests.try_recv() {
                let _ = answer.send(Err(Failure::Disconnected));
            }
        }
    }
}

/// Fails the command `answering` names, whose answer was past the framing's
/// limit and was dropped; a message that answers none, an event, is lost.
fn dropped(answering: Option<u64>, pending: &mut BTreeMap<u64, Pending>) {
    match answering.and_then(|id| pending.remove(&id)) {
        Some(Pending { method, answer, .. }) => {
            tracing::warn!(
                method = method.as_ref(),
                "the browser's answer was past the framing's limit and was dropped"
            );
            let _ = answer.send(Err(Failure::TooLarge { method }));
        }
        None => {
            tracing::warn!(
                "the browser sent a message past the framing's limit, which was dropped"
            );
        }
    }
}

/// Takes out of `pending` each command whose caller left its wait, by its
/// timeout or its drop. The browser may still answer one, and that answer is
/// then one no command waits for.
fn forget(pending: &mut BTreeMap<u64, Pending>) {
    pending.retain(|_, command| !command.answer.is_closed());
}

/// Hands one message to the command it answers or to the readers of its
/// session, those that joined since the last event among them, never
/// waiting for one. Only its envelope is read: an event's params are left
/// in the message for its reader to decode. An answer no command waits for,
/// as its caller left, its session was detached or it was never sent, is
/// dropped. An event's work is counted on `work`.
fn dispatch(
    bytes: Bytes,
    pending: &mut BTreeMap<u64, Pending>,
    readers: &mut Readers,
    joining: &Shared,
    work: &CountedWork,
    auth_priming: &AuthPrimingSessions,
) {
    let Ok(json) = std::str::from_utf8(&bytes) else {
        tracing::warn!("the browser sent a message that is not valid UTF-8");
        return;
    };
    let Ok(envelope) = serde_json::from_str::<Envelope<'_>>(json) else {
        tracing::warn!("the browser sent a message that is not a JSON object");
        return;
    };
    if let Some(id) = envelope
        .id
        .and_then(|id| serde_json::from_str::<u64>(id.get()).ok())
    {
        let Some(Pending { method, answer, .. }) = pending
            .remove(&id)
            .filter(|entry| !entry.answer.is_closed())
        else {
            tracing::debug!(
                id,
                "the browser answered a command no caller waits for, and the answer is dropped"
            );
            return;
        };
        let _ = answer.send(answered(method, &bytes, envelope, work));
        return;
    }
    let Some(method) = envelope.method.and_then(text) else {
        return;
    };
    let session = envelope.session.and_then(text).map(SessionId);
    count_interception(work, &method, session.as_ref(), auth_priming);
    // A target's detach comes on its parent's session: the browser's own
    // for a page, the page's for a frame it auto-attached. Its params are
    // read for the session alone, which the driver routes by.
    let gone = envelope
        .params
        .filter(|_| method == DETACHED)
        .and_then(|params| serde_json::from_str::<Envelope<'_>>(params.get()).ok())
        .and_then(|params| params.session)
        .and_then(text)
        .map(SessionId);
    let params = envelope.params.map(|params| range_in(&bytes, params.get()));
    let number = readers.take_in(joining);
    let event = Arc::new(Event::sent(
        event::EventHeader {
            method,
            session,
            number,
        },
        bytes,
        params,
        work.clone(),
    ));
    if let Some(gone) = &gone {
        detached(gone, pending);
        readers.detached(gone, joining);
    }
    readers.hand(&event, Some(work), joining);
}

/// What a command's answer says: the browser's refusal (decoded directly
/// without a `Value`), or a zero-copy slice of the frame's `result` bytes
/// for the caller to decode straight into `C::Returns` (ADR 0140's
/// `C1.decodes`).
fn answered(
    method: Cow<'static, str>,
    bytes: &Bytes,
    envelope: Envelope<'_>,
    work: &CountedWork,
) -> Result<Bytes, Failure> {
    if let Some(error) = envelope.error {
        work.count(Row::CdpDecodes);
        let (code, message) = error_parts(error);
        return Err(Failure::refused_parts(method, code, message));
    }
    Ok(envelope.result.map_or_else(
        || Bytes::from_static(b"null"),
        |result| bytes.slice(range_in(bytes, result.get())),
    ))
}

/// Fails at once each command in flight on the session `gone` the browser
/// detached, as its `Target.detachedFromTarget` names it: the browser
/// never answers one, and its target is gone.
fn detached(gone: &SessionId, pending: &mut BTreeMap<u64, Pending>) {
    let ids: Vec<u64> = pending
        .iter()
        .filter(|(_, command)| {
            command
                .session
                .as_ref()
                .is_some_and(|session| session == gone)
        })
        .map(|(id, _)| *id)
        .collect();
    for id in ids {
        if let Some(Pending { method, answer, .. }) = pending.remove(&id) {
            let _ = answer.send(Err(Failure::Refused {
                method,
                refusal: Refusal::TargetGone,
                code: NO_SESSION,
                message: PartyText::new("the browser detached the target's session"),
            }));
        }
    }
}

/// The fuzz target's body (ADR 0067): bytes as the browser writes them to
/// the pipe, read as the driver reads them. `data`'s first byte, modulo 8,
/// is how many of the next bytes cut the rest into chunks, and the framing
/// is checked as [`fuzz_frames`](crate::framing::fuzz_frames) says, under a
/// limit of 256 bytes. Each message that comes out is handed on as the
/// driver hands it, with commands 0 to 7 in flight, the odd ones on session
/// `S`, and a subscription to the browser's session and one to `S`: an
/// answer reaches its command in flight once, and an event reaches the
/// subscription of its session while it lasts. It panics only on a bug.
pub fn fuzz_pipe(data: &[u8]) {
    let (cuts, stream) = data.split_first().map_or((data, data), |(count, rest)| {
        rest.split_at(usize::from(count % 8).min(rest.len()))
    });
    let messages = crate::framing::fuzz_frames(stream, cuts, 256);
    let session = SessionId("S".to_owned());
    let (connection, driver) = Connection::new(
        tokio::io::empty(),
        tokio::io::sink(),
        CountedWork::default(),
        None,
    );
    let mut subscriptions = [None, Some(&session)].map(|on| (on, connection.subscribe(on)));
    let mut pending = BTreeMap::new();
    let mut readers = Readers::new(EVENT_BYTES);
    let mut answers = Vec::new();
    for id in 0..8 {
        let (answer, answered) = oneshot::channel();
        let on = (id % 2 == 1).then(|| session.clone());
        pending.insert(
            id,
            Pending {
                method: Cow::Borrowed("Browser.getVersion"),
                session: on,
                answer,
            },
        );
        answers.push(answered);
    }
    for bytes in messages {
        // The members as an object's map reads them, the last of each name.
        let message = serde_json::from_slice::<BTreeMap<String, Box<RawValue>>>(&bytes).ok();
        let member = |name: &str| message.as_ref()?.get(name);
        let id = member("id").and_then(|id| serde_json::from_str::<u64>(id.get()).ok());
        let answering = id.filter(|id| pending.contains_key(id));
        let event = message
            .as_ref()
            .filter(|_| id.is_none())
            .and_then(|_| member("method").and_then(|method| text(method)))
            .map(|method| (method, member("sessionId").and_then(|on| text(on))));
        dispatch(
            bytes,
            &mut pending,
            &mut readers,
            &driver.joining,
            &driver.work,
            &driver.auth_priming,
        );
        if let Some(id) = answering {
            let answered = usize::try_from(id)
                .ok()
                .and_then(|id| answers.get_mut(id))
                .expect("invariant: the commands in flight are 0 to 7")
                .try_recv();
            assert!(answered.is_ok(), "an answer reaches its command in flight");
            continue;
        }
        for (on, subscription) in &mut subscriptions {
            let received = subscription.taken();
            let Some((method, event_on)) = &event else {
                assert!(received.is_err(), "only an event reaches a subscription");
                continue;
            };
            if subscription.ended().is_some() || on.map(|on| on.0.as_str()) != event_on.as_deref() {
                assert!(
                    received.is_err(),
                    "an event reaches only the subscription of its session"
                );
                continue;
            }
            let Ok(received) = received else {
                panic!("an event reaches the subscription of its session");
            };
            assert_eq!(&received.method, method, "an event keeps its method");
        }
    }
}
