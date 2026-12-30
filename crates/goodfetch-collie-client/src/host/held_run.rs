//! A Run a program holds, shared by every handle opened inside it: lifecycle
//! state (`Running` / `Ended` / `Closed`), Connection dispatch, Daemon
//! recording save on end, and abort-on-drop cleanup (ADRs 0078, 0105, 0116).

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use goodfetch_protocol::page::BodyHandle;
use goodfetch_protocol::run::{
    Checkpoint as WireCheckpoint, Lifecycle, RUN_ABORT, RunAbortParams, RunId, RunReport,
};
use goodfetch_protocol::run_trace::RunTrace as WireRunTrace;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::{Dropped, settlement};
use crate::call::{Call, Query};
use crate::connection::{BlockingRuntime, Closes, Core, SaveFile, close_timeout};
use crate::error::Error;
use crate::event_stream::{EventStream, Opens};
use crate::logging;
use crate::published::Interest;
use crate::raw_call::{RawCall, RawValue};
use crate::run_copies::{Checkpoint, RunTrace};
use crate::sync::{Mutex, MutexGuard};
use crate::waiter::Waiter;

/// A Run a program holds, which every handle of it shares.
#[derive(Debug)]
pub(crate) struct HeldRun {
    connection: Core,
    run_id: RunId,
    state: Mutex<State>,
    /// Whether the Run outlives the program (ADR 0102): closing or
    /// dropping its value then sends no `run.abort`.
    detached: bool,
    /// When the Run records responses against a Daemon (`mode: "record"`),
    /// the path on the program's machine to stream and save atomically when
    /// the Run ends (`finish`, `stop`, `abort`, or `close`). Cleared once run
    /// so a second end call never re-runs it (ADRs 0105 and 0116).
    record_path: Mutex<Option<PathBuf>>,
}

/// Where a Run's value is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// The Run runs.
    Running,
    /// The Run ended; the value is open.
    Ended,
    /// The value is closed.
    Closed,
}

impl HeldRun {
    /// The Run its opener answered, on `connection`, `detached` when it
    /// outlives the program, with `record_path` set for Daemon `mode: "record"`
    /// Runs that stream their WARC on end.
    pub(crate) fn new(
        connection: Core,
        run_id: RunId,
        lifecycle: Lifecycle,
        detached: bool,
        record_path: Option<PathBuf>,
    ) -> Self {
        let state = if lifecycle == Lifecycle::Running {
            State::Running
        } else {
            State::Ended
        };
        Self {
            connection,
            run_id,
            state: Mutex::new(state),
            detached,
            record_path: Mutex::new(record_path),
        }
    }

    /// The ID of this Run.
    pub(super) fn run_id(&self) -> &RunId {
        &self.run_id
    }

    /// Whether this Run's value is closed.
    pub(super) fn is_closed(&self) -> bool {
        self.state() == State::Closed
    }

    /// Registers this Run with its Connection so closing the Connection closes
    /// the Run first.
    pub(super) fn register(self: &Arc<Self>) {
        self.connection.register(self);
    }

    /// The narrow runtime handle blocking twins use to wait on futures.
    pub(super) fn runtime(&self) -> BlockingRuntime {
        self.connection.runtime()
    }

    pub(super) fn wait<T: Send + 'static>(
        &self,
        future: impl Future<Output = Result<T, Error>> + Send + 'static,
    ) -> Result<T, Error> {
        self.connection.wait(future)
    }

    pub(super) fn send_and_forget(&self, method: &'static str, params: &impl Serialize) {
        self.connection.send_and_forget(method, params);
    }

    pub(super) fn open_call<T, P>(
        &self,
        method: &'static str,
        params: Result<P, Error>,
    ) -> Call<T, P>
    where
        T: DeserializeOwned + Send + 'static,
        P: Serialize + Send + 'static,
    {
        Call::new(
            self.connection.sender(),
            self.connection.redirect_slot(),
            method,
            params,
        )
    }

    pub(super) fn open_raw(&self, operation: &str, value: Option<RawValue>) -> RawCall {
        RawCall::new(
            self.connection.sender(),
            self.connection.redirect_slot(),
            operation,
            value,
        )
    }

    pub(super) fn open_query<T, P>(
        &self,
        method: &'static str,
        params: Result<P, Error>,
    ) -> Query<T, P>
    where
        T: DeserializeOwned + Send + 'static,
        P: Serialize + Send + 'static,
    {
        Query::new(
            self.connection.sender(),
            self.connection.redirect_slot(),
            method,
            params,
        )
    }

    pub(super) fn open_waiter<T, P>(
        &self,
        method: &'static str,
        params: Result<P, Error>,
    ) -> Waiter<T, P>
    where
        T: DeserializeOwned + Send + 'static,
        P: Serialize + Send + 'static,
    {
        Waiter::call(
            self.connection.sender(),
            self.connection.redirect_slot(),
            self.connection.handle(),
            method,
            params,
        )
    }

    pub(super) fn open_event_waiter<T: Send + 'static>(
        &self,
        event_name: &'static str,
        open: impl FnOnce(Option<tokio::sync::oneshot::Sender<()>>) -> EventStream<T> + Send + 'static,
    ) -> Waiter<T> {
        Waiter::event(
            self.connection.sender(),
            self.connection.handle(),
            event_name,
            open,
        )
    }

    pub(super) fn open_listen_with_sent<T>(
        &self,
        method: &str,
        params: Result<Value, Error>,
        event: &'static str,
        on_sent: Option<tokio::sync::oneshot::Sender<()>>,
        decode: Box<dyn Fn(Value) -> Result<T, Error> + Send + Sync>,
    ) -> EventStream<T> {
        EventStream::open_with_sent(
            self.connection.sender(),
            self.connection.redirect_slot(),
            method,
            params,
            event,
            on_sent,
            decode,
        )
    }

    pub(super) fn open_listen_opening_with_sent<T>(
        &self,
        method: &str,
        params: Result<Value, Error>,
        opens: Opens,
        on_sent: Option<tokio::sync::oneshot::Sender<()>>,
        build: Box<dyn Fn(Value, EventStream<Value>) -> Result<T, Error> + Send + Sync>,
    ) -> EventStream<T> {
        EventStream::opening_with_sent(
            self.connection.sender(),
            self.connection.redirect_slot(),
            method,
            params,
            opens,
            on_sent,
            build,
        )
    }

    pub(super) fn open_listen_published<T>(
        &self,
        method: &str,
        params: Result<Value, Error>,
        interest: Interest,
        build: Box<dyn Fn(Value) -> Result<T, Error> + Send + Sync>,
    ) -> EventStream<T> {
        EventStream::published(
            self.connection.published(),
            Some(self.run_id.clone()),
            method,
            params,
            interest,
            build,
        )
    }

    pub(super) fn open_close<P: Serialize + Send + 'static>(
        &self,
        method: &'static str,
        params: P,
    ) -> Call<Value, P> {
        Call::new(
            self.connection.sender(),
            self.connection.redirect_slot(),
            method,
            Ok(params),
        )
    }

    pub(super) fn save_file<T>(
        &self,
        method: &str,
        params: &impl Serialize,
        path: &Path,
        call: &str,
    ) -> SaveFile<T> {
        self.connection.save_file(method, params, path, call)
    }

    pub(super) fn stream<T: DeserializeOwned>(
        &self,
        method: &str,
        params: &impl Serialize,
        event: &'static str,
    ) -> EventStream<T> {
        self.connection.stream(method, params, event)
    }

    pub(super) async fn read_body(&self, handle: BodyHandle) -> Result<Vec<u8>, Error> {
        self.connection.read_body(handle).await
    }

    pub(super) fn checkpoint(&self, descriptor: WireCheckpoint) -> Checkpoint {
        Checkpoint::new(self.connection.clone(), descriptor)
    }

    pub(super) fn run_trace(&self, descriptor: WireRunTrace) -> RunTrace {
        RunTrace::new(self.connection.clone(), descriptor)
    }

    /// Warns and sends a fire-and-forget close when a child handle is dropped
    /// while the Run is still running in the opening process.
    pub(super) fn drop_unclosed(&self, dropped: &Dropped) {
        // In another process, such as the child of a `fork`, nothing
        // reaches the engine: the opener closes the value.
        if self.state() != State::Running || !self.connection.in_opener() {
            return;
        }
        tracing::warn!(
            target: logging::CLIENT,
            id = %dropped.id,
            "a {} was dropped without close(): it closes without waiting",
            dropped.value
        );
        self.connection
            .send_and_forget(dropped.method, &dropped.params);
    }

    /// Takes and clears the Daemon recording path so it runs at most once.
    fn take_record_path(&self) -> Option<PathBuf> {
        self.record_path.lock().take()
    }

    /// Streams and atomically writes the Daemon Run's recorded WARC when
    /// `record_path` is armed, clearing it so no later end call re-runs it.
    /// On a write failure, records a `RunWarning` on the ended Run best-effort
    /// (ADR 0116). On a failed Run (`outcome` is `Err`), attempts the write and
    /// logs any write error while keeping the Run's own error (ADR 0105).
    pub(super) async fn save_recording_on_end<T>(
        &self,
        outcome: Result<T, Error>,
    ) -> Result<T, Error> {
        let Some(path) = self.take_record_path() else {
            return outcome;
        };
        let saved =
            crate::run_copies::save_recording_and_report(&self.connection, &self.run_id, &path)
                .await;
        match outcome {
            Ok(reply) => {
                saved?;
                Ok(reply)
            }
            Err(run_error) => {
                if let Err(write_error) = saved {
                    tracing::warn!(
                        target: logging::CLIENT,
                        run_id = %self.run_id,
                        %write_error,
                        "could not write Response recording after Run failure"
                    );
                }
                Err(run_error)
            }
        }
    }

    /// Closes the Run for every handle, as [`crate::Run::close`] says: it
    /// is closed at once; a non-detached Run that already ended publishes any
    /// still-armed Daemon recording once without sending `run.abort`, while a
    /// non-detached running Run sends `run.abort` and publishes only when
    /// `run.abort` confirms termination (ADR 0102).
    pub(crate) fn close(
        self: &Arc<Self>,
    ) -> impl Future<Output = Result<(), Error>> + Send + 'static {
        let was = std::mem::replace(&mut *self.lock(), State::Closed);
        let run = Arc::clone(self);
        async move {
            if run.detached {
                return Ok(());
            }
            match was {
                State::Closed => Ok(()),
                State::Ended => {
                    if run.connection.is_closed() {
                        Ok(())
                    } else {
                        match run.save_recording_on_end(Ok(())).await {
                            Err(error) if error.is_ended_by_close() => Ok(()),
                            other => other,
                        }
                    }
                }
                State::Running => {
                    let params = RunAbortParams {
                        run_id: run.run_id.clone(),
                        forwarded: false,
                    };
                    let abort_outcome = run
                        .connection
                        .call::<RunReport>(RUN_ABORT.name, &params)
                        .timeout(close_timeout())
                        .await;
                    match abort_outcome {
                        // The Connection's close ends the Run's work with it.
                        Err(error) if error.is_ended_by_close() => Ok(()),
                        Ok(report) => {
                            if settlement::is_ended_lifecycle(report.lifecycle) {
                                run.save_recording_on_end(Ok(())).await
                            } else {
                                Ok(())
                            }
                        }
                        Err(error) => {
                            if settlement::confirms_run_ended_error(&error) {
                                run.save_recording_on_end(Err(error)).await
                            } else {
                                Err(error)
                            }
                        }
                    }
                }
            }
        }
    }

    /// Notes that the Run ended when `reply` says so: a Run report or a
    /// progress whose `lifecycle` is no longer `running`.
    pub(super) fn note(&self, reply: &Value) {
        if settlement::says_ended(reply) {
            let mut state = self.lock();
            if *state == State::Running {
                *state = State::Ended;
            }
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock()
    }

    fn state(&self) -> State {
        *self.lock()
    }
}

impl Closes for HeldRun {
    fn close(self: Arc<Self>) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send>> {
        Box::pin(HeldRun::close(&self))
    }
}

impl Drop for HeldRun {
    fn drop(&mut self) {
        let Some(state) = self.state.lock_on_drop().map(|guard| *guard) else {
            return;
        };
        // In another process, such as the child of a `fork`, nothing
        // reaches the engine: the opener closes the Run.
        // A detached Run outlives its value.
        if state == State::Running && !self.detached && self.connection.in_opener() {
            tracing::warn!(
                target: logging::CLIENT,
                run_id = %self.run_id,
                "a running Run was dropped without close(): it is aborted without waiting"
            );
            self.connection.send_and_forget(
                RUN_ABORT.name,
                &RunAbortParams {
                    run_id: self.run_id.clone(),
                    forwarded: false,
                },
            );
        }
    }
}
