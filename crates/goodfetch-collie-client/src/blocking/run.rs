//! Blocking methods on [`Run`] beyond its generated handle operations.

use goodfetch_protocol::run::RunProgress;
use goodfetch_protocol::settings::{ConfigExplainParams, SettingsExplanation};
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::{DeclareEffect, EventIter, Query, Run, SaveFile};
use crate::answer::Answer;
use crate::error::Error;

impl Run {
    /// Shows each setting's effective value, the layer that set it and the
    /// layer that locked it, from the built-in defaults, the Operator
    /// policy, user configuration, the project configuration given and the
    /// run layer: the Connection's own settings with the run values given
    /// over them, a live Run's as it opened when `run_id` names one, or an
    /// open Session's over its Run's and Connection's when `session_id`
    /// names one; and lists the keys only the other Product honours as that
    /// Product's.
    ///
    /// What the Run runs with, as [`crate::Run::explain_settings`] says,
    /// which `send()` asks.
    pub fn explain_settings(&self) -> Query<SettingsExplanation, ConfigExplainParams> {
        Query::new(self.inner.explain_settings(), self.inner.host.runtime())
    }

    /// Saves a Run's recorded Response recording as a WARC 1.1 file, whole or
    /// not at all (ADRs 0105 and 0116). An Attached engine given the program's
    /// path writes it through a hidden temporary file beside it, synced and
    /// renamed over it, creating missing folders and replacing a file there;
    /// any other engine writes nothing on its own machine and sends the file
    /// in `$/chunk` notifications of at most 64 KiB, one per credit granted
    /// with `$/credit`, for the SDK to write. A Run that recorded no responses
    /// raises `recording_invalid`. Before replacement, a path that cannot be
    /// written raises `path_not_writable` and full or failing storage
    /// `file_write_failed`, leaving the path as it was; if folder
    /// synchronization fails after replacement, raises `file_write_failed`
    /// with `replaced: true` and `durability: "uncertain"`.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn save_recording(
        &self,
        path: impl AsRef<std::path::Path>,
    ) -> SaveFile<goodfetch_protocol::run::RecordingSaved> {
        SaveFile::new(self.inner.save_recording(path))
    }

    /// Reads a Run's progress: what it does and why it waits. Without
    /// `after`, it answers at once; given `after`, the position of the value
    /// the reader last read, it waits for a change and answers the latest
    /// value, so values in between are coalesced. The value whose `last` is
    /// true ends the sequence: the Run ended, and its `lifecycle` and
    /// `stop_reason` say how, or no engine works it (`writer: none`) until a
    /// start with its Run ID resumes it. A Run another engine works is read
    /// through that engine, the owner the Run index names, and one no engine
    /// works from its committed state; a read never takes the Run's writer
    /// lock. A Run ID the Run index does not list fails with
    /// `run_not_found`.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// The Run's progress, as [`crate::Run::progress`] says, as an iterator
    /// that blocks the calling thread until the next value. Dropping it
    /// cancels its read in flight.
    pub fn progress(&self) -> EventIter<Answer<RunProgress>> {
        EventIter::new(self.inner.progress(), self.inner.host.runtime())
    }

    /// Undeclared calls run again whenever the code runs again (ADR 0003). Name
    /// the Run with a fixed Run ID when declaring Effects so a restart finds
    /// them in the Effect journal.
    ///
    /// Declares an Effect (ADR 0106): writes its entry in the Run's Effect
    /// journal before its body starts and answers `perform` with the entry and
    /// an `idempotency_key`, or the journal's answer, `journal` with the output
    /// an earlier attempt or start returned or `reconciled` after a person's
    /// "it happened", when the body must not run. An uncertain Effect raises
    /// `effect_uncertain`; a key declared again in one attempt while its body
    /// runs or after its answer raises `effect_key_reused`; across attempts of
    /// one namespace, the call waits until a body still running under its key
    /// is judged. Called by the SDKs' `run.effect` only.
    ///
    /// Records how an Effect's body ended (ADR 0106), judged by whether the
    /// engine sent anything for it: a body that returned a value the Effect
    /// journal keeps is `done` and never runs again; one that did not, with
    /// nothing sent or repeatable, is `dropped`, and runs at its next
    /// declaration; one that sent something and is not repeatable is
    /// `uncertain` until a person reconciles it. A returned value larger than
    /// `effect.output.max_size` with nothing sent raises
    /// `effect_output_invalid`. Called by the SDKs' `run.effect` only.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    pub fn effect<F, T, E>(&self, key: impl Into<String>, body: F) -> DeclareEffect<'_, F, T, E>
    where
        F: FnOnce(crate::Effect) -> Result<T, E>,
        T: Serialize + DeserializeOwned + Send + 'static,
        E: From<Error> + Into<crate::BoxError> + 'static,
    {
        DeclareEffect::new(&self.inner, key.into(), body)
    }

    /// Leaving the scope or `close()` stops the Run with a Checkpoint.
    /// `finish()` ends it.
    ///
    /// Closes the Run for every clone, as [`crate::Run::close`] does, and
    /// returns once it is closed.
    ///
    /// Stops a Run at its next safe point, `stopped` and `incomplete`: no
    /// attempt in flight commits, and its work items return to pending.
    /// Answers its Run report; an ended Run's report is answered as it is.
    /// A Run whose engine died is stopped by this engine, which takes its
    /// writer role at the next run epoch; a Run another engine writes is
    /// stopped by that engine, the owner the Run index names.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// # Errors
    ///
    /// As [`crate::Run::close`].
    pub fn close(&self) -> Result<(), Error> {
        let run = self.inner.clone();
        self.inner.host.wait(async move { run.close().await })
    }
}
