//! A call's ways to and from its Client (ADR 0024): the notifications that
//! name the call, a streaming call's sends under the credits its Client
//! grants, and the input a call takes, bounded by the room its handler
//! declares.

use std::io::{Read as _, Write as _};
use std::sync::Arc;

use crate::sync::Mutex;

use goodfetch_protocol::jsonrpc::{ProtocolFailure, RequestId};
use goodfetch_protocol::page::{CHUNK, CHUNK_BYTES, Chunk};
use serde::Serialize;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::call_error::CallError;
use crate::events::Credits;
use crate::tasks::TaskOwner;
use crate::wire::{Line, Received, notification_line};

/// Buffers a single HTTP `GET /v1/runs/<run>/datasets/<dataset>/records`
/// response straight into JSON bytes as `run.records` emits each Record once
/// (ADR 0140's E1: one encode per Record, zero intermediate `Value` copies).
#[derive(Clone)]
pub(crate) struct RecordsCollector {
    inner: Arc<Mutex<RecordsBuffer>>,
}

struct RecordsBuffer {
    bytes: Vec<u8>,
    from: u64,
    count: u64,
    last: u64,
    max_records: u64,
    next: Option<u64>,
    error: Option<String>,
}

impl RecordsCollector {
    /// Starts a JSON object `{"dataset":…,"from":…,"records":[` ready for up to
    /// `max_records` Records.
    pub(crate) fn new(dataset: &str, from: u64, max_records: u64) -> Self {
        let mut bytes = Vec::with_capacity(256);
        bytes.extend_from_slice(b"{\"dataset\":");
        let _ = serde_json::to_writer(&mut bytes, dataset);
        let _ = write!(bytes, ",\"from\":{from},\"records\":[");
        Self {
            inner: Arc::new(Mutex::new(RecordsBuffer {
                bytes,
                from,
                count: 0,
                last: 0,
                max_records,
                next: None,
                error: None,
            })),
        }
    }

    /// Encodes `record` (numbered `number`) once straight into the JSON array
    /// bytes; once `max_records` have been written, records `number` as `next`
    /// without encoding it and returns `false` so `run.records` stops reading.
    fn push(&self, number: u64, record: &impl Serialize) -> bool {
        let mut guard = self.inner.lock();
        if guard.count >= guard.max_records {
            guard.next = Some(number);
            return false;
        }
        if guard.count > 0 {
            guard.bytes.push(b',');
        }
        if let Err(error) = serde_json::to_writer(&mut guard.bytes, record) {
            guard.error = Some(error.to_string());
            return false;
        }
        guard.count += 1;
        guard.last = number;
        true
    }

    /// Closes the JSON response object with `"to"` and `"next"`, returning the
    /// encoded bytes.
    pub(crate) fn finish(self, requested_to: Option<u64>) -> Result<Vec<u8>, String> {
        let mut guard = self.inner.lock();
        if let Some(error) = guard.error.take() {
            return Err(error);
        }
        let to = if guard.count > 0 {
            guard.last
        } else {
            requested_to.unwrap_or_else(|| guard.from.saturating_sub(1))
        };
        let next = guard.next;
        let _ = write!(guard.bytes, "],\"to\":{to},\"next\":");
        match next {
            Some(next) => {
                let _ = write!(guard.bytes, "{next}}}");
            }
            None => guard.bytes.extend_from_slice(b"null}"),
        }
        Ok(std::mem::take(&mut guard.bytes))
    }
}

#[derive(Clone)]
enum NotifierSink {
    Lines(mpsc::Sender<Line>),
    Records(RecordsCollector),
}

/// The way back to a call's Client: the notifications that name the call,
/// written as lines on its Connection's writer, each encoded once.
#[derive(Clone)]
pub(crate) struct CallNotifier {
    id: RequestId,
    sink: NotifierSink,
}

impl CallNotifier {
    /// The notifier of the call `id`, on the Connection's writer
    /// `outgoing`.
    pub(crate) fn new(id: RequestId, outgoing: mpsc::Sender<Line>) -> Self {
        Self {
            id,
            sink: NotifierSink::Lines(outgoing),
        }
    }

    /// A notifier that encodes streamed Records directly into an HTTP Records
    /// response buffer (ADR 0027; ADR 0140's E1).
    pub(crate) fn for_records(id: RequestId, collector: RecordsCollector) -> Self {
        Self {
            id,
            sink: NotifierSink::Records(collector),
        }
    }

    /// The notification `method` with `params` to the Client; `false` once
    /// the Connection's writer is gone. Dropping the future sends nothing
    /// unless the writer took the line.
    async fn notify(&self, method: &str, params: &impl Serialize) -> bool {
        self.send(Line::from(notification_line(method, params)))
            .await
    }

    /// `line` to the Client; `false` once the Connection's writer is gone.
    async fn send(&self, line: Line) -> bool {
        match &self.sink {
            NotifierSink::Lines(outgoing) => outgoing.send(line).await.is_ok(),
            NotifierSink::Records(_) => false,
        }
    }
}

#[derive(Serialize)]
struct RecordEnvelope<'a, R: Serialize + ?Sized> {
    id: &'a RequestId,
    record: &'a R,
}

/// What a streaming call sends its notifications with: the credits its
/// Client grants it, and the way back to its Client.
pub struct CallStream {
    notifier: CallNotifier,
    credits: Credits,
}

impl CallStream {
    /// The stream of the call `notifier` answers, under `credits`.
    pub(crate) fn new(notifier: CallNotifier, credits: Credits) -> Self {
        Self { notifier, credits }
    }

    /// The call's id, which its notifications name.
    pub fn id(&self) -> &RequestId {
        &self.notifier.id
    }

    /// Waits for at least one credit its Client grants, and spends at most
    /// `most`: how many notifications it may send now.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future spends nothing.
    pub async fn spend(&self, most: usize) -> usize {
        self.credits.spend(most).await
    }

    /// Spends at most `most` available credits without waiting; returns `0`
    /// when no credit is available.
    #[must_use]
    pub fn try_spend(&self, most: usize) -> usize {
        self.credits.try_spend(most)
    }

    /// Gives back `credits` it spent on nothing.
    pub fn refund(&self, credits: usize) {
        self.credits.refund(credits);
    }

    /// Sends the Client the notification `method` with `params`; `false`
    /// once the Connection's writer is gone.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future sends nothing, unless the writer already took
    /// the line.
    pub async fn notify(&self, method: &str, params: &impl Serialize) -> bool {
        self.notifier.notify(method, params).await
    }

    /// Sends one committed Record numbered `number` over `method` (such as
    /// `$/record`), either as a JSON-RPC notification on a streaming Connection
    /// or encoded once straight into an HTTP Records response buffer (ADR 0027;
    /// ADR 0140's E1). Returns `false` once the consumer stops taking Records.
    ///
    /// # Cancel safety
    ///
    /// As [`CallStream::notify`]'s.
    pub async fn notify_record<R: Serialize>(&self, method: &str, number: u64, record: &R) -> bool {
        match &self.notifier.sink {
            NotifierSink::Lines(outgoing) => outgoing
                .send(Line::from(notification_line(
                    method,
                    &RecordEnvelope {
                        id: &self.notifier.id,
                        record,
                    },
                )))
                .await
                .is_ok(),
            NotifierSink::Records(collector) => collector.push(number, record),
        }
    }

    /// Whether this stream answers a single-shot HTTP snapshot rather than
    /// following a live Run for future commits.
    #[must_use]
    pub fn is_snapshot(&self) -> bool {
        matches!(self.notifier.sink, NotifierSink::Records(_))
    }

    /// As [`CallStream::notify`], for `params` that carry events, each
    /// encoded once as it was published: the line copies them.
    ///
    /// # Cancel safety
    ///
    /// As [`CallStream::notify`]'s.
    pub(crate) async fn notify_events(&self, method: &str, params: &impl Serialize) -> bool {
        self.notifier
            .send(Line::copying(notification_line(method, params)))
            .await
    }

    /// Sends `file`, from where it is to its end, in `$/chunk`
    /// notifications of at most [`CHUNK_BYTES`], one per credit, each with
    /// its offset, each chunk read on `owner`'s blocking work (issue 2106);
    /// answers how many bytes it sent, fewer than the file's rest once the
    /// Connection's writer is gone.
    ///
    /// # Errors
    ///
    /// When the file cannot be read.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops the chunks; those sent stay sent.
    pub async fn send_file(&self, file: std::fs::File, owner: &TaskOwner) -> std::io::Result<u64> {
        match self
            .send_file_checked(file, owner, || Ok::<(), std::convert::Infallible>(()))
            .await
        {
            Ok(result) => result,
            Err(never) => match never {},
        }
    }

    /// Like [`CallStream::send_file`], rechecking `check` after each credit
    /// grant before emitting the next `$/chunk` so revoked callers stop
    /// immediately without receiving further bytes (ADR 0103).
    ///
    /// # Errors
    ///
    /// Returns `Err(error)` when `check` rejects the call, or `Ok(Err(io))`
    /// when reading the file fails.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops the chunks; those sent stay sent.
    pub async fn send_file_checked<E>(
        &self,
        file: std::fs::File,
        owner: &TaskOwner,
        check: impl Fn() -> Result<(), E>,
    ) -> Result<std::io::Result<u64>, E> {
        match self.send_file_inner(file, owner, false, check).await {
            Ok(Ok((sent, _))) => Ok(Ok(sent)),
            Ok(Err(error)) => Ok(Err(error)),
            Err(error) => Err(error),
        }
    }

    /// Like [`CallStream::send_file_checked`], also computing the single-pass
    /// lowercase hex SHA-256 of the streamed bytes so callers can verify
    /// retained integrity before answering success (#3288).
    ///
    /// # Errors
    ///
    /// Returns `Err(error)` when `check` rejects the call, or `Ok(Err(io))`
    /// when reading the file fails.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops the chunks; those sent stay sent.
    pub async fn send_file_hashed_checked<E>(
        &self,
        file: std::fs::File,
        owner: &TaskOwner,
        check: impl Fn() -> Result<(), E>,
    ) -> Result<std::io::Result<(u64, String)>, E> {
        self.send_file_inner(file, owner, true, check).await
    }

    async fn send_file_inner<E>(
        &self,
        mut file: std::fs::File,
        owner: &TaskOwner,
        hash: bool,
        check: impl Fn() -> Result<(), E>,
    ) -> Result<std::io::Result<(u64, String)>, E> {
        use sha2::{Digest as _, Sha256};

        let mut offset: u64 = 0;
        let mut chunk = vec![0; CHUNK_BYTES];
        let mut hasher = hash.then(Sha256::new);
        loop {
            check()?;
            let read;
            (file, chunk, read) = owner
                .blocking(move || {
                    let read = read_chunk(&mut file, &mut chunk);
                    (file, chunk, read)
                })
                .await;
            let read = match read {
                Ok(read) => read,
                Err(error) => return Ok(Err(error)),
            };
            if read == 0 {
                let digest = hasher
                    .map(|h| data_encoding::HEXLOWER.encode(&h.finalize()))
                    .unwrap_or_default();
                return Ok(Ok((offset, digest)));
            }
            let _ = self.spend(1).await;
            check()?;
            let slice = &chunk[..read];
            if let Some(h) = &mut hasher {
                h.update(slice);
            }
            let sent = self
                .notify(
                    CHUNK,
                    &Chunk {
                        id: self.id().clone(),
                        offset,
                        data: data_encoding::BASE64.encode(slice),
                    },
                )
                .await;
            if !sent {
                let digest = hasher
                    .map(|h| data_encoding::HEXLOWER.encode(&h.finalize()))
                    .unwrap_or_default();
                return Ok(Ok((offset, digest)));
            }
            offset += u64::try_from(read).unwrap_or(u64::MAX);
        }
    }

    /// Sends `bytes` in `$/chunk` notifications of at most [`CHUNK_BYTES`] bytes
    /// each, one per credit granted by `$/credit`, returning the total sent.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops sending further chunks; chunks already sent
    /// stay sent.
    pub async fn send_bytes(&self, bytes: &[u8]) -> u64 {
        match self
            .send_bytes_checked(bytes, || Ok::<(), std::convert::Infallible>(()))
            .await
        {
            Ok(sent) => sent,
            Err(never) => match never {},
        }
    }

    /// Like [`CallStream::send_bytes`], rechecking `check` before each chunk
    /// and after each credit grant so revoked callers stop immediately without
    /// receiving further bytes (ADR 0103).
    ///
    /// # Errors
    ///
    /// Returns `Err(error)` when `check` rejects the call.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops sending further chunks; chunks already sent
    /// stay sent.
    pub async fn send_bytes_checked<E>(
        &self,
        bytes: &[u8],
        check: impl Fn() -> Result<(), E>,
    ) -> Result<u64, E> {
        let mut offset: u64 = 0;
        for slice in bytes.chunks(CHUNK_BYTES) {
            check()?;
            let _ = self.spend(1).await;
            check()?;
            let sent = self
                .notify(
                    CHUNK,
                    &Chunk {
                        id: self.id().clone(),
                        offset,
                        data: data_encoding::BASE64.encode(slice),
                    },
                )
                .await;
            if !sent {
                return Ok(offset);
            }
            offset += u64::try_from(slice.len()).unwrap_or(u64::MAX);
        }
        Ok(offset)
    }
}

/// Fills `chunk` from `file` as far as it goes, and answers how many bytes
/// it read: fewer than its length only at the file's end.
fn read_chunk(file: &mut std::fs::File, chunk: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < chunk.len() {
        let read = file.read(&mut chunk[filled..])?;
        if read == 0 {
            break;
        }
        filled += read;
    }
    Ok(filled)
}

/// The stream of input a call takes from its Client (ADR 0024): each
/// notification of its handler's input method that names the call's id, in
/// the order they came, at most its handler's room of them unread, and the
/// way back to its Client for what it answers, such as the credits that
/// let the Client send more.
pub struct CallInput {
    notifier: CallNotifier,
    incoming: Mutex<mpsc::Receiver<Received>>,
    /// Cancelled once the Client sent more than `room` notifications the
    /// call had not read.
    overflowed: CancellationToken,
    room: usize,
}

/// The Connection's end of a call's input, which hands each input
/// notification over until the call's room is full.
pub(crate) struct InputSender {
    sender: Option<mpsc::Sender<Received>>,
    overflowed: CancellationToken,
}

impl InputSender {
    /// Hands `params` to the call; when the call has `room` notifications
    /// unread already, refuses its input instead (the call's next read
    /// fails with `invalid_params`) and ignores what comes after.
    pub(crate) fn hand_over(&mut self, params: Received) {
        let Some(sender) = &self.sender else {
            return;
        };
        if let Err(mpsc::error::TrySendError::Full(_)) = sender.try_send(params) {
            self.overflowed.cancel();
            self.sender = None;
        }
    }
}

impl CallInput {
    /// The input of the call `notifier` answers, which leaves at most
    /// `room` of its notifications unread, and the Connection's end that
    /// hands them over.
    pub(crate) fn new(notifier: CallNotifier, room: usize) -> (InputSender, Self) {
        let (sender, incoming) = mpsc::channel(room.max(1));
        let overflowed = CancellationToken::new();
        (
            InputSender {
                sender: Some(sender),
                overflowed: overflowed.clone(),
            },
            Self {
                notifier,
                incoming: Mutex::new(incoming),
                overflowed,
                room,
            },
        )
    }

    /// The call's id, which its notifications name.
    pub fn id(&self) -> &RequestId {
        &self.notifier.id
    }

    /// The params of the next input notification, as they came; `None`
    /// once the Connection ended. Read by the call's handler alone, one read at a
    /// time.
    ///
    /// # Errors
    ///
    /// `invalid_params` once the Client sent more notifications than the
    /// call's room while the call had not read them, which a Client
    /// honouring the call's credits never does.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses no notification.
    pub async fn next(&self) -> Result<Option<Received>, CallError> {
        if self.overflowed.is_cancelled() {
            return Err(self.overflow());
        }
        let next = std::future::poll_fn(|context| self.incoming.lock().poll_recv(context)).await;
        match next {
            Some(params) => Ok(Some(params)),
            None if self.overflowed.is_cancelled() => Err(self.overflow()),
            None => Ok(None),
        }
    }

    /// `invalid_params` for a Client that sent more input than the call's
    /// room.
    fn overflow(&self) -> CallError {
        CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!(
                "The Client sent more than {} input notifications the call had not read: a Client sends no more input than the call's credits allow.",
                self.room
            ),
        )
    }

    /// Sends the Client the notification `method` with `params`; `false`
    /// once the Connection's writer is gone.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future sends nothing, unless the writer already took
    /// the line.
    pub async fn notify(&self, method: &str, params: &impl Serialize) -> bool {
        self.notifier.notify(method, params).await
    }
}

#[cfg(test)]
mod tests {
    use crate::sync::{AtomicBool, Ordering};

    use super::*;

    #[test]
    fn send_bytes_checked_stops_before_next_chunk_when_authority_revokes_while_paused() {
        goodfetch_test_support::runtime().block_on(async {
            let (tx, mut rx) = mpsc::channel(8);
            let credits = Credits::new();
            credits.grant(1);
            let stream =
                CallStream::new(CallNotifier::new(RequestId::Number(1), tx), credits.clone());
            let revoked = Arc::new(AtomicBool::new(false));
            let revoked_check = Arc::clone(&revoked);
            let payload = vec![b'a'; CHUNK_BYTES + 128];

            let send_fut = stream.send_bytes_checked(&payload, move || {
                if revoked_check.load(Ordering::Acquire) {
                    Err("revoked")
                } else {
                    Ok(())
                }
            });
            let drive_fut = async {
                // First chunk arrives immediately under initial credit.
                let first = rx.recv().await.expect("first chunk must arrive");
                assert_ne!(first.bytes.len(), 0);

                // Revoke authority while paused awaiting credit for chunk 2, then grant credit.
                revoked.store(true, Ordering::Release);
                credits.grant(1);
            };

            let (result, ()) = tokio::join!(send_fut, drive_fut);
            assert_eq!(result, Err("revoked"));
            assert!(
                rx.try_recv().is_err(),
                "revoked stream must not emit a second chunk"
            );
        });
    }
}
