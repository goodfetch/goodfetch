//! Streaming client-to-engine input values (`Input`, `Values`, `ReadValues`)
//! fed into a CLI [`super::CommandCall`] as the engine grants `$/credit`
//! (ADR 0024).

use goodfetch_engine::tasks::TaskOwner;
use serde_json::Value;
use tokio::sync::mpsc;

/// The stream of values a call takes from the Client (ADR 0024): the
/// credits the engine grants the call with `$/credit` are spent on
/// notifications `method`, each listing in `field` the values ready, never
/// more than the credits left, `end` set with the last. The command keeps
/// listening for an interrupt and for the engine while it waits for one.
pub struct Input<'a> {
    /// The notification that carries the values, such as `$/seeds`.
    pub method: &'a str,
    /// The field of it that lists them.
    pub field: &'a str,
    /// Where they come from.
    pub values: Values<'a>,
}

/// Where the values of a call that takes a stream come from.
pub enum Values<'a> {
    /// Values the command holds already, sent in order.
    Held(&'a mut dyn Iterator<Item = Value>),
    /// Values read as they come, such as stdin's lines.
    Read(&'a mut ReadValues),
}

/// Values a reader that blocks, such as one of stdin, sends as it reads
/// them, on a tracked blocking thread the call starts (STYLE.md), into a
/// bounded channel: they end once the reader returns.
pub struct ReadValues {
    reader: Option<Reader>,
    receiver: Option<mpsc::Receiver<Value>>,
}

/// A reader of values: it sends each into the channel it is given, and
/// returns at their end, or once the channel's receiver is gone.
type Reader = Box<dyn FnOnce(mpsc::Sender<Value>) + Send>;

/// How many values read ahead a [`ReadValues`] holds before its reader
/// waits: a `$/seeds` batch's worth (`run.add_seeds`' credits).
const READ_AHEAD: usize = 256;

impl ReadValues {
    /// The values `reader` sends, read once the call starts.
    pub fn new(reader: impl FnOnce(mpsc::Sender<Value>) + Send + 'static) -> Self {
        Self {
            reader: Some(Box::new(reader)),
            receiver: None,
        }
    }

    /// The next value, once it comes; none at their end, or before the
    /// reader started.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses no value.
    pub(in crate::executable) async fn next(&mut self) -> Option<Value> {
        self.receiver.as_mut()?.recv().await
    }

    /// Starts the reader on a blocking thread of `owner`, once.
    pub(in crate::executable) fn start(&mut self, owner: &TaskOwner) {
        let Some(reader) = self.reader.take() else {
            return;
        };
        let (sender, receiver) = mpsc::channel(READ_AHEAD);
        self.receiver = Some(receiver);
        let reading = owner.child();
        owner.spawn(async move { reading.blocking(move || reader(sender)).await });
    }

    /// Reads at least one and at most `most` values from the background reader,
    /// returning whether the reader ended.
    async fn ready(&mut self, most: usize) -> (Vec<Value>, bool) {
        let Some(receiver) = self.receiver.as_mut() else {
            return (Vec::new(), true);
        };
        let Some(first) = receiver.recv().await else {
            return (Vec::new(), true);
        };
        let mut taken = vec![first];
        while taken.len() < most {
            match receiver.try_recv() {
                Ok(value) => taken.push(value),
                Err(mpsc::error::TryRecvError::Empty) => return (taken, false),
                Err(mpsc::error::TryRecvError::Disconnected) => return (taken, true),
            }
        }
        (taken, false)
    }
}

impl Values<'_> {
    /// The values ready, at least one and at most `most`, waiting for the
    /// first; and whether they are the last.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses no value.
    async fn ready(&mut self, most: usize) -> (Vec<Value>, bool) {
        match self {
            Self::Held(values) => {
                let taken: Vec<Value> = (&mut **values).take(most).collect();
                let end = taken.len() < most;
                (taken, end)
            }
            Self::Read(read) => read.ready(most).await,
        }
    }
}

/// The values of `input` ready to send, at most `most`, and whether they
/// are the last; never for a call that takes none.
pub(super) async fn ready_values(input: Option<&mut Input<'_>>, most: usize) -> (Vec<Value>, bool) {
    match input {
        Some(input) => input.values.ready(most).await,
        None => std::future::pending().await,
    }
}
