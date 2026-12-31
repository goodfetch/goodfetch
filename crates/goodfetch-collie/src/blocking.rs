//! Collie for a program that does not use async (ADR 0081), under the same
//! names: a call ends in `send()`. The connection owns the runtime it and
//! its linked engine, if any, run on; each call is handed to it, and the calling thread
//! waits for its end on a channel. Nothing here enters a runtime, so it
//! works inside one too, where it blocks only the thread that calls it.

use goodfetch_collie_client::blocking;

pub use goodfetch_collie_client::blocking::{
    BlockingStartRunOutcome, Call, Checkpoint, Connection, CreatedSchedule, DeclareEffect,
    EventIter, Exchange, HandlerlessStart, Identities, KeyValueStore, KeyValueStoreView, Locator,
    Page, Query, RawCall, Response, Run, RunTrace, RunView, SaveFile, Schedule, Schedules, Session,
    Start, events, inspect_runs, start_selection, stop_runs,
};

use crate::linked::{Composed, ConnectOptions, ProductConnection};
use crate::{EngineInfo, Error};

/// A connection to Collie whose calls block: `collie.start().send()`
/// starts a Run. Cloning it is cheap and every clone is the same
/// connection; `close()` on any clone closes it for all.
///
/// ```
/// use goodfetch_collie::ConnectOptions;
/// use goodfetch_collie::blocking::Collie;
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// # let home = tempfile::tempdir()?;
/// # let options = ConnectOptions::default()
/// #     .environment([("GOODFETCH_HOME".into(), home.path().into())].into());
/// let collie = Collie::connect(options)?;
/// let run = collie.start().send()?;
/// let report = run.finish().send()?;
/// println!("{} ended {:?}", report.run_id, report.lifecycle);
/// collie.close()?;
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Debug)]
pub struct Collie {
    linked: ProductConnection,
    connection: blocking::ClientConnection,
}

impl Collie {
    /// Opens a connection to the engine `options` choose, as
    /// [`crate::Collie::connect`] does, and blocks the calling thread until
    /// it is open.
    ///
    /// # Errors
    ///
    /// As [`crate::Collie::connect`].
    pub fn connect(options: ConnectOptions) -> Result<Self, Error> {
        let linked = ProductConnection::connect_blocking(Composed::COLLIE, options)?;
        Ok(Self {
            connection: blocking::ClientConnection::from(linked.connection().clone()),
            linked,
        })
    }

    /// The engine the connection reached, as [`crate::Collie::engine`]
    /// reports it.
    pub fn engine(&self) -> &EngineInfo {
        self.linked.engine()
    }

    /// The raw call of `operation`, as [`crate::Collie::call`]'s, which
    /// `send()` sends.
    pub fn call(&self, operation: &str) -> RawCall {
        self.connection.raw_call(operation)
    }

    // ADR 0099: `xtask sdk-exports` verifies manifest-listed methods via static
    // AST inspection without expanding `macro_rules!`, so these five inherent
    // forwarders remain explicit on both `blocking::Collie` and `blocking::Foxhound`.
    // jscpd:ignore-start
    /// Leaving the scope or `close()` stops the Run with a Checkpoint.
    /// `finish()` ends it.
    ///
    /// In a service, close the Run on `SIGINT` and `SIGTERM`: the SDK installs
    /// no signal handler, and a signal the program does not handle ends it as a
    /// crash would (ADRs 0078, 0093).
    ///
    /// Starts a Run its program drives, and answers once it is started. A Run
    /// ID names the Run for good, and a start under one acts on what the Run
    /// index holds (ADR 0102): no such Run begins it, `new`; an interrupted
    /// Run, stopped, failed, or running with no live writer, resumes from its
    /// committed state at the next run epoch, `resumed`, as `run.resume` does;
    /// a finished Run is answered as it ended with no handler called, `ended`.
    /// A Run live with a writer, in this engine or another, fails with
    /// `run_in_use`; a Run started with other inputs or by another caller with
    /// `run_conflict` listing each difference; a Run the Run index lists whose
    /// state is missing or unreadable with `run_state_unavailable`, never
    /// starting afresh.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// The start of a Run the program drives (`run.start`), which `send()`
    /// sends.
    pub fn start(&self) -> Start {
        self.connection.start()
    }

    /// Starts a Recipe's run, a Run with no handler in the program, and answers
    /// once it is started. Its Run ID works as `run.start`'s. With `detached`,
    /// the Run outlives the program that started it: closing its value frees
    /// only the value, `run.finish` waits for its end and `run.stop` stops it.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// The start of a Recipe's run, which `send()` sends.
    pub fn start_recipe(&self, recipe: &str) -> HandlerlessStart {
        self.connection.start_recipe(recipe)
    }

    /// Starts a code-free catalog run, a Run with no handler in the program
    /// whose verbs come from the catalog (ADR 0036): an Extraction of a page by
    /// a schema, `extract`, an Agent task, `agent`, or a Plan replayed with no
    /// model call, `plan_replay`; and answers once it is started. Its Run ID
    /// works as `run.start`'s. With `detached`, the Run outlives the program
    /// that started it: closing its value frees only the value, `run.finish`
    /// waits for its end and `run.stop` stops it.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// The start of a code-free catalog run, which `send()` sends.
    pub fn start_catalog_run(
        &self,
        target: goodfetch_protocol::run::CatalogTarget,
    ) -> HandlerlessStart {
        self.connection.start_catalog_run(target)
    }

    /// Shows each setting's effective value, the layer that set it and the
    /// layer that locked it, from the built-in defaults, the Operator policy,
    /// user configuration, the project configuration given and the run layer:
    /// the Connection's own settings with the run values given over them, a
    /// live Run's as it opened when `run_id` names one, or an open Session's
    /// over its Run's and Connection's when `session_id` names one; and lists
    /// the keys only the other Product honours as that Product's.
    ///
    /// What the connection runs with, which `send()` asks.
    pub fn explain_settings(
        &self,
    ) -> Query<
        goodfetch_protocol::settings::SettingsExplanation,
        goodfetch_protocol::settings::ConfigExplainParams,
    > {
        self.connection.explain_settings()
    }

    /// Converts caller-supplied Base64 bytes (HTML or PDF) offline into text,
    /// Markdown, fields, or per-page/layout views with zero network, browser,
    /// Run, or persistence.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn convert(
        &self,
        params: &goodfetch_protocol::convert::ConvertParams,
    ) -> Call<goodfetch_protocol::convert::ConvertResult> {
        self.connection.convert(params)
    }
    // jscpd:ignore-end

    /// Closes the connection for every clone, as [`crate::Collie::close`]
    /// does, and returns once its linked engine, if any, has stopped.
    ///
    /// # Errors
    ///
    /// As [`crate::Collie::close`].
    pub fn close(&self) -> Result<(), Error> {
        self.linked.close_blocking()
    }
}

crate::__impl_blocking_product_connection_methods!(Collie);
goodfetch_collie_client::impl_blocking_collie_plugin_streams!(Collie, EventIter);

/// C-SEND-SYNC: a blocking connection moves between threads, is shared
/// between them and outlives the borrow that made it (ADR 0081).
const _: () = {
    const fn send_sync_static<T: Send + Sync + 'static>() {}
    send_sync_static::<Collie>();
};
