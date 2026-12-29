//! A Run's progress (ADR 0102): what a live Run's registry and driver
//! change of it, each change a new value at a higher position that its
//! readers follow and the event stream carries as `run.progress`; the parts
//! an area reads from the Run's committed state when a value is read
//! ([`ProgressPart`]); the parts its kind of Run keeps typed, which are
//! encoded only for a value a reader takes ([`TypedPart`]); and the progress
//! a run file gives a Run no engine of this one's works, which is the last
//! that comes from here.

use std::any::Any;
use std::collections::BTreeMap;
use std::fmt::Debug;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_protocol::run::{
    HumanPause, Lifecycle, ProgressMessage, RUN_PROGRESS, RunId, RunProgress, RunReport,
    RunStorage, RunWriter, StopReason,
};
use rusqlite::{Connection, OptionalExtension as _};
use serde_json::{Map, Value};
use tokio::sync::watch;

use crate::clock::Clock;
use crate::events::Events;

/// What an area adds to a Run's progress from its committed state (ADR
/// 0102), such as a crawl's request counts: given through its composition
/// value, it reads the Run's state on `connection`, a read-only connection
/// of the reader's own, each time a value is read, and fills its part of
/// `progress`. A part it has nothing for stays absent.
pub trait ProgressPart: Send + Sync {
    /// Fills its part of `progress`, whose live Run keeps `typed` unencoded:
    /// a typed part it encodes into `progress` itself, as the committed
    /// state has it, is not encoded again.
    ///
    /// # Errors
    ///
    /// When the Run's state cannot be read: the value then goes without
    /// this part, and the failure is logged.
    fn fill(
        &self,
        connection: &Connection,
        typed: &TypedParts,
        progress: &mut RunProgress,
    ) -> rusqlite::Result<()>;
}

/// What a kind of Run keeps of one part of its progress, in types the
/// engine does not know, such as a crawl's requests in flight.
pub trait PartValue: Any + Send + Sync + Debug {
    /// Its JSON value, as it stands.
    fn encoded(&self) -> Value;
}

/// A part of a live Run's progress that its kind of Run keeps typed: it is
/// encoded when a reader takes a value, once for that value, and never
/// when it changes.
#[derive(Clone, Debug)]
pub struct TypedPart(Arc<dyn PartValue>);

impl TypedPart {
    /// The part that holds `value`.
    pub fn new(value: impl PartValue) -> Self {
        Self(Arc::new(value))
    }

    /// What it holds, when that is a `T`.
    #[must_use]
    pub fn value<T: PartValue>(&self) -> Option<&T> {
        let value: &dyn Any = self.0.as_ref();
        value.downcast_ref()
    }
}

/// The typed parts of one value of a live Run's progress, by name; none for
/// a Run no engine of this one's works.
#[derive(Clone, Debug, Default)]
pub struct TypedParts(BTreeMap<&'static str, TypedPart>);

impl TypedParts {
    /// The part `name`, when the Run keeps one.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&TypedPart> {
        self.0.get(name)
    }

    /// Stores `part` under `name`.
    fn insert(&mut self, name: &'static str, part: TypedPart) {
        self.0.insert(name, part);
    }

    /// Encodes into `progress` each part it does not hold yet: those no
    /// [`ProgressPart`] encoded from the committed state.
    pub(super) fn encode_into(&self, progress: &mut RunProgress) {
        for (name, part) in &self.0 {
            if !progress.kind_parts.contains_key(*name) {
                progress
                    .kind_parts
                    .insert((*name).to_owned(), part.0.encoded());
            }
        }
    }
}

/// What a live Run's progress holds as it is now, beside what its parts
/// read of its committed state.
#[derive(Clone, Debug)]
pub(super) struct Progressing {
    /// Its position, which each change raises.
    position: u64,
    run_instance: Option<goodfetch_protocol::run::RunInstance>,
    lifecycle: Lifecycle,
    writer: RunWriter,
    epoch: u64,
    checkpoint_at: Option<SystemTime>,
    pauses: BTreeMap<u64, HumanPause>,
    next_pause: u64,
    message: Option<ProgressMessage>,
    storage: Option<RunStorage>,
    stop_reason: Option<StopReason>,
    last: bool,
    kind_parts: Map<String, Value>,
    typed_parts: TypedParts,
}

impl Progressing {
    /// The progress of a Run that went live at run epoch `epoch`, in
    /// `lifecycle`, with the program's status line `message`. Its positions
    /// start in the epoch's own range, so they keep going up across a
    /// resume.
    pub(super) fn live(
        epoch: u64,
        lifecycle: Lifecycle,
        message: Option<ProgressMessage>,
        run_instance: Option<goodfetch_protocol::run::RunInstance>,
    ) -> Self {
        Self {
            position: epoch_floor(epoch),
            run_instance,
            lifecycle,
            writer: RunWriter::Live,
            epoch,
            checkpoint_at: None,
            pauses: BTreeMap::new(),
            next_pause: 0,
            message,
            storage: None,
            stop_reason: None,
            last: false,
            kind_parts: Map::new(),
            typed_parts: TypedParts::default(),
        }
    }

    fn advance(&mut self) {
        self.position = self.position.saturating_add(1);
    }

    /// Whether this progress answers a reader waiting past `after` (or is the
    /// final progress value, which wakes every waiter).
    pub(super) fn ready_after(&self, after: Option<u64>) -> bool {
        self.last || after.is_none_or(|after| self.position > after)
    }

    /// Whether any Human pause is active.
    fn is_paused(&self) -> bool {
        !self.pauses.is_empty()
    }

    /// Takes up a resumed Run's `lifecycle` and status line `message`.
    fn resume(&mut self, lifecycle: Lifecycle, message: Option<ProgressMessage>) {
        self.lifecycle = lifecycle;
        self.message = message;
        self.advance();
    }

    /// Records the time of the Run's latest Checkpoint.
    fn record_checkpoint(&mut self, at: SystemTime) {
        self.checkpoint_at = Some(at);
        self.advance();
    }

    /// Updates the Run's observed storage state.
    fn set_storage(&mut self, storage: RunStorage) {
        self.storage = Some(storage);
        self.advance();
    }

    /// Updates the program's status line `message`.
    fn set_message(&mut self, message: ProgressMessage) {
        self.message = Some(message);
        self.advance();
    }

    /// Records the Run's final state once its writer has gone.
    fn mark_ended(&mut self, report: Option<&RunReport>) {
        if let Some(report) = report {
            self.lifecycle = report.lifecycle;
            self.stop_reason.clone_from(&report.stop_reason);
        }
        self.writer = RunWriter::Absent;
        self.last = true;
        self.advance();
    }

    /// Sets the JSON kind part `name` to `part`, returning `true` when it
    /// changed.
    fn set_part(&mut self, name: &str, part: Value) -> bool {
        if self.kind_parts.get(name) == Some(&part) {
            return false;
        }
        self.kind_parts.insert(name.to_owned(), part);
        self.advance();
        true
    }

    /// Removes the JSON kind part `name`, returning `true` when it was
    /// present.
    fn clear_part(&mut self, name: &str) -> bool {
        if self.kind_parts.remove(name).is_none() {
            return false;
        }
        self.advance();
        true
    }

    /// Sets the typed kind part `name` to `part`.
    fn set_typed_part(&mut self, name: &'static str, part: TypedPart) {
        self.typed_parts.insert(name, part);
        self.advance();
    }

    /// Adds a Human pause and returns its removal key.
    fn add_pause(&mut self, pause: HumanPause) -> u64 {
        let id = self.next_pause;
        self.next_pause += 1;
        self.pauses.insert(id, pause);
        self.advance();
        id
    }

    /// Removes the Human pause with key `id`.
    fn remove_pause(&mut self, id: u64) {
        self.pauses.remove(&id);
        self.advance();
    }

    /// What [`publish`] emits for `run_id` at `clock`'s time when `subscribed`,
    /// paired with whether this is the final progress value.
    fn publish_snapshot(
        &self,
        run_id: &RunId,
        subscribed: bool,
        clock: &Clock,
    ) -> (Option<RunProgress>, bool) {
        let value = subscribed.then(|| self.value(run_id, clock.point_in_time()));
        (value, self.last)
    }

    /// The value of `run_id` it gives, read at `at`, before its parts fill
    /// theirs: its typed parts encoded as they stand.
    pub(super) fn value(&self, run_id: &RunId, at: SystemTime) -> RunProgress {
        self.unencoded(run_id, at).encoded()
    }

    /// The same with its typed parts not encoded yet, for a reader whose
    /// parts fill theirs first.
    pub(super) fn unencoded(&self, run_id: &RunId, at: SystemTime) -> Unencoded {
        let value = RunProgress {
            run_id: run_id.clone(),
            run_instance: self.run_instance.clone(),
            position: self.position,
            at,
            lifecycle: self.lifecycle,
            writer: self.writer,
            epoch: self.epoch,
            checkpoint_at: self.checkpoint_at,
            pauses: self.pauses.values().cloned().collect(),
            message: self.message.clone(),
            storage: self.storage.clone(),
            warning: None,
            stop_reason: self.stop_reason.clone(),
            last: self.last,
            raw_cdp_attaches: Vec::new(),
            kind_parts: self.kind_parts.clone(),
        };
        Unencoded {
            value,
            typed: self.typed_parts.clone(),
        }
    }
}

/// A value of a live Run's progress whose typed parts are not encoded yet.
#[derive(Clone, Debug)]
pub(super) struct Unencoded {
    value: RunProgress,
    typed: TypedParts,
}

impl Unencoded {
    /// Says the value is the last that comes from here.
    pub(super) fn last(mut self) -> Self {
        self.value.last = true;
        self
    }

    /// The value, its typed parts encoded as they stand.
    pub(super) fn encoded(mut self) -> RunProgress {
        self.typed.encode_into(&mut self.value);
        self.value
    }

    /// The value once each of `parts` filled its own from the committed
    /// state `connection` reads, as [`fill`] does, and each typed part none
    /// of them encoded is encoded as it stands.
    pub(super) fn filled(
        mut self,
        parts: &[Arc<dyn ProgressPart>],
        connection: &Connection,
    ) -> RunProgress {
        fill(parts, connection, &self.typed, &mut self.value);
        self.value
    }
}

/// The lowest position of run epoch `epoch`'s values.
fn epoch_floor(epoch: u64) -> u64 {
    epoch.saturating_mul(1 << 32)
}

/// JSON-RPC notification method carrying a newly raised Human pause from a
/// Browser host back to its driving engine's Run progress (ticket #753).
pub const HUMAN_PAUSE_STARTED_NOTIFICATION: &str = "$/human_pause_started";

/// JSON-RPC notification method clearing a mirrored Human pause when it ends
/// on a Browser host (ticket #753).
pub const HUMAN_PAUSE_ENDED_NOTIFICATION: &str = "$/human_pause_ended";

/// A live Run's progress, which its registry and its driver change and its
/// readers follow: a value a function takes in place of the Run's handle
/// to set a part of it or hold a Human pause in it (ADR 0145). Clones
/// share it.
#[derive(Clone, Debug)]
pub struct Progress {
    changes: Arc<watch::Sender<Progressing>>,
    mirror: Option<crate::run_trace::TraceMirror>,
}

impl Progress {
    /// A Run's progress, as `start` is, optionally mirroring Human pauses over
    /// a Browser host's connection.
    pub(super) fn new(start: Progressing, mirror: Option<crate::run_trace::TraceMirror>) -> Self {
        Self {
            changes: Arc::new(watch::Sender::new(start)),
            mirror,
        }
    }

    /// Takes up a resumed Run's `lifecycle` and the program's status line
    /// `message` its run state kept; a change.
    pub(super) fn resumed(&self, lifecycle: Lifecycle, message: Option<ProgressMessage>) {
        self.changes
            .send_modify(|progressing| progressing.resume(lifecycle, message));
    }

    /// Records the time of the Run's latest Checkpoint; a change.
    pub(super) fn record_checkpoint(&self, at: SystemTime) {
        self.changes
            .send_modify(|progressing| progressing.record_checkpoint(at));
    }

    /// Updates the Run's observed storage state; a change.
    pub(super) fn set_storage(&self, storage: RunStorage) {
        self.changes
            .send_modify(|progressing| progressing.set_storage(storage));
    }

    /// Updates the program's status line `message`; a change.
    pub(super) fn set_message(&self, message: ProgressMessage) {
        self.changes
            .send_modify(|progressing| progressing.set_message(message));
    }

    /// Records the Run's final state once its writer has gone; a change.
    pub(super) fn mark_ended(&self, report: Option<&RunReport>) {
        self.changes
            .send_modify(|progressing| progressing.mark_ended(report));
    }

    /// Its values from now on.
    pub(super) fn subscribe(&self) -> watch::Receiver<Progressing> {
        self.changes.subscribe()
    }

    /// Sets the part `name` its kind of Run adds to `part`: a change only
    /// when it differs from the part it held.
    pub fn set_part(&self, name: &str, part: Value) {
        self.changes
            .send_if_modified(|progressing| progressing.set_part(name, part));
    }

    /// Removes the part `name` its kind of Run added: a change only when it
    /// was present.
    pub fn clear_part(&self, name: &str) {
        self.changes
            .send_if_modified(|progressing| progressing.clear_part(name));
    }

    /// Sets the typed part `name` its kind of Run adds to `part`; a change.
    pub fn set_typed_part(&self, name: &'static str, part: TypedPart) {
        self.changes
            .send_modify(|progressing| progressing.set_typed_part(name, part));
    }

    /// Adds `pause` to the pauses waiting; a change.
    pub fn pause(&self, pause: HumanPause) -> PauseHeld {
        let mirrored = self.mirror.is_some().then(|| pause.clone());
        let mut id = 0;
        self.changes.send_modify(|progressing| {
            id = progressing.add_pause(pause);
        });
        if let (Some(mirror), Some(pause)) = (&self.mirror, mirrored) {
            mirror.try_send_notification(
                HUMAN_PAUSE_STARTED_NOTIFICATION,
                &serde_json::json!({ "pause_id": id, "pause": pause }),
            );
        }
        PauseHeld {
            progress: self.clone(),
            id,
        }
    }

    fn end_pause(&self, id: u64) {
        self.changes
            .send_modify(|progressing| progressing.remove_pause(id));
        if let Some(mirror) = &self.mirror {
            mirror.send_notification_reliable(
                HUMAN_PAUSE_ENDED_NOTIFICATION,
                &serde_json::json!({ "pause_id": id }),
            );
        }
    }

    /// Whether any Human pause is active on this Run right now.
    pub fn is_paused(&self) -> bool {
        self.changes.borrow().is_paused()
    }

    /// Subscribes to Human-pause state changes on this Run, for enclosing
    /// clocks (`timeout.navigation`, `timeout.wait`, `timeout.action`) that
    /// suspend while a Human pause is active (ADRs 0080 and 0092).
    pub fn pause_watcher(&self) -> PauseWatcher {
        PauseWatcher {
            changes: self.changes.subscribe(),
        }
    }

    /// Sleeps `remaining` on `clock`, counting only time when no Human pause
    /// is active on this Run (ADRs 0080 and 0092): every enclosing clock
    /// stops while a Human pause waits and resumes once it ends.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops the wait.
    pub async fn sleep_unpaused(&self, clock: &Clock, mut remaining: Duration) {
        let mut changes = self.changes.subscribe();
        loop {
            if remaining.is_zero() {
                return;
            }
            if changes.borrow_and_update().is_paused() {
                if changes
                    .wait_for(|progressing| !progressing.is_paused())
                    .await
                    .is_err()
                {
                    std::future::pending::<()>().await;
                }
                continue;
            }
            let started = clock.now();
            tokio::select! {
                biased;
                () = clock.sleep(remaining) => return,
                updated = changes.changed() => {
                    remaining = remaining.saturating_sub(clock.now().saturating_duration_since(started));
                    if updated.is_err() {
                        clock.sleep(remaining).await;
                        return;
                    }
                }
            }
        }
    }
}

/// Watches whether any Human pause is active on a Run (ADRs 0080 and 0092).
pub struct PauseWatcher {
    changes: watch::Receiver<Progressing>,
}

impl PauseWatcher {
    /// Marks the current state seen and reports whether any Human pause is
    /// currently active.
    pub fn is_paused(&mut self) -> bool {
        self.changes.borrow_and_update().is_paused()
    }

    /// Waits until the Run's progress changes; returns `false` when the Run's
    /// progress channel has closed.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe; delegates to `tokio::sync::watch::Receiver::changed`.
    pub async fn changed(&mut self) -> bool {
        self.changes.changed().await.is_ok()
    }
}

/// A Human pause waiting on a live Run (ADR 0092), as its progress shows
/// it until this is ended or dropped, each a change.
#[derive(Debug)]
#[must_use = "the pause ends when this is dropped"]
pub struct PauseHeld {
    progress: Progress,
    id: u64,
}

impl PauseHeld {
    /// Ends the pause.
    pub fn end(self) {
        drop(self);
    }
}

impl Drop for PauseHeld {
    fn drop(&mut self) {
        self.progress.end_pause(self.id);
    }
}

/// Publishes each value of the live Run `run_id`'s progress that `changes`
/// gives on `events` as `run.progress`, read at `clock`'s time, the values
/// a slow stream misses coalesced, until its last; its parts read from
/// committed state are the readers' own. While `events` holds no
/// subscription it takes no value, since none would reach a reader: a
/// change then encodes nothing.
pub(super) async fn publish(
    run_id: RunId,
    mut changes: watch::Receiver<Progressing>,
    events: Events,
    clock: Clock,
) {
    while changes.changed().await.is_ok() {
        let (value, last) =
            changes
                .borrow_and_update()
                .publish_snapshot(&run_id, events.subscribed(), &clock);
        if let Some(value) = value {
            events
                .publish(&RUN_PROGRESS, Some(run_id.as_str()), &value)
                .await;
        }
        if last {
            return;
        }
    }
}

/// The progress of the Run whose run file `connection` reads, one no
/// engine of this one's works, `writer` as a reader's test found its
/// writer lock, read at `at`; `None` when the file holds no Run. It is the
/// last value from here: nothing more comes until a start with its Run ID
/// resumes the Run, or the engine that works it answers.
pub(super) fn committed(
    connection: &Connection,
    writer: RunWriter,
    at: SystemTime,
) -> rusqlite::Result<Option<RunProgress>> {
    let found = connection
        .prepare_cached(
            "SELECT run_id, epoch, lifecycle, stop_reason, progress_message, instance_id FROM run",
        )?
        .query_row([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<Vec<u8>>>(5)?,
            ))
        })
        .optional()?;
    let Some((run_id, epoch, lifecycle, stop_reason, message, instance_id)) = found else {
        return Ok(None);
    };
    let run_instance = instance_id
        .as_deref()
        .and_then(|bytes| <[u8; 16]>::try_from(bytes).ok())
        .map(goodfetch_protocol::run::RunInstance::from_bytes);
    let decode =
        |error: serde_json::Error| rusqlite::Error::ToSqlConversionFailure(Box::new(error));
    let epoch = u64::try_from(epoch).unwrap_or_default();
    Ok(Some(RunProgress {
        run_id: serde_json::from_value(Value::String(run_id)).map_err(decode)?,
        run_instance,
        // Past every value of its epoch a live reader read.
        position: epoch_floor(epoch.saturating_add(1)).saturating_sub(1),
        at,
        lifecycle: serde_json::from_value(Value::String(lifecycle)).map_err(decode)?,
        writer,
        epoch,
        checkpoint_at: None,
        pauses: Vec::new(),
        message: message.as_deref().and_then(ProgressMessage::parse),
        storage: None,
        warning: None,
        stop_reason: stop_reason
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(decode)?,
        last: true,
        raw_cdp_attaches: crate::run_state::raw_cdp_attaches::read_views(
            connection,
            writer == RunWriter::Live,
        )?,
        kind_parts: Map::new(),
    }))
}

/// Fills `progress` with each of `parts`, read on `connection` in one read
/// transaction, so every part reads the same committed state, not one
/// that a commit changed between two of their reads; a part that fails is
/// left out and logged. Each of `typed` that no part encoded is then
/// encoded as it stands.
pub(super) fn fill(
    parts: &[Arc<dyn ProgressPart>],
    connection: &Connection,
    typed: &TypedParts,
    progress: &mut RunProgress,
) {
    // Dropped at the end, which ends the read transaction.
    let _snapshot = connection
        .unchecked_transaction()
        .inspect_err(|error| {
            tracing::warn!(%error, run_id = %progress.run_id, "the Run's committed state could not be read as one snapshot");
        })
        .ok();
    for part in parts {
        if let Err(error) = part.fill(connection, typed, progress) {
            tracing::warn!(%error, run_id = %progress.run_id, "a part of the Run's progress could not be read");
        }
    }
    if progress.raw_cdp_attaches.is_empty()
        && let Ok(attaches) = crate::run_state::raw_cdp_attaches::read_views(
            connection,
            progress.writer == RunWriter::Live,
        )
    {
        progress.raw_cdp_attaches = attaches;
    }
    typed.encode_into(progress);
}
