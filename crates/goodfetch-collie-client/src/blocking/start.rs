//! A Run's starts for a program that does not use async (ADR 0081): the
//! twins of [`crate::Start`] and [`crate::HandlerlessStart`], whose start
//! ends in `send()`.

use std::future::IntoFuture;
use std::time::Duration;

use goodfetch_protocol::run::{Recording, RunId, Tags};

use super::Run;
use crate::connection::BlockingRuntime;
use crate::error::Error;
use crate::run::DispatchEvidence;

macro_rules! impl_blocking_start_tail {
    ($group_doc:literal, $send_err_doc:literal) => {
        #[doc = $group_doc]
        pub fn group_member(self, member: impl Into<String>) -> Self {
            Self(self.0.group_member(member), self.1)
        }

        /// Suppresses automatic transport replay on reconnect (ADR 0081).
        #[doc(hidden)]
        pub fn no_resend(self) -> Self {
            Self(self.0.no_resend(), self.1)
        }

        /// Bounds the client wait for this start RPC call (#4870).
        #[doc(hidden)]
        pub fn dispatch_timeout(self, timeout: Duration) -> Self {
            Self(self.0.dispatch_timeout(timeout), self.1)
        }

        /// Attaches authoritative Connection dispatch evidence updated
        /// synchronously when RPC admission transitions this start to sent.
        #[doc(hidden)]
        pub fn dispatch_evidence(self, evidence: DispatchEvidence) -> Self {
            Self(self.0.dispatch_evidence(evidence), self.1)
        }

        /// Starts the Run and blocks the calling thread until it is started.
        ///
        /// # Errors
        ///
        #[doc = $send_err_doc]
        pub fn send(self) -> Result<Run, Error> {
            let Self(start, runtime) = self;
            let inner = runtime.wait(start.into_future())?;
            Ok(Run { inner })
        }
    };
}

/// The start of a Run (`run.start`). Nothing is sent until
/// [`Start::send`].
#[must_use = "a start is sent only by send()"]
#[derive(Debug)]
pub struct Start(pub(super) crate::Start, pub(super) BlockingRuntime);

impl Start {
    /// Splits this blocking start into its async builder and driving runtime.
    pub(super) fn into_parts(self) -> (crate::Start, BlockingRuntime) {
        (self.0, self.1)
    }
    /// Names the Run for good: a start with an existing Run ID resumes the
    /// Run if it was interrupted, or returns it as it ended (ADR 0102), as
    /// [`crate::Start::run_id`] says.
    pub fn run_id(self, run_id: &RunId) -> Self {
        Self(self.0.run_id(run_id), self.1)
    }

    /// Sets the Run's own Limits, as [`crate::Start::limits`] does.
    pub fn limits(self, limits: crate::Limits) -> Self {
        Self(self.0.limits(limits), self.1)
    }

    /// Tags the Run, as [`crate::Start::tags`] does.
    pub fn tags(self, tags: Tags) -> Self {
        Self(self.0.tags(tags), self.1)
    }

    /// Sets the Run's own settings, as [`crate::Start::settings`] does.
    pub fn settings(self, settings: crate::settings::Settings) -> Self {
        Self(self.0.settings(settings), self.1)
    }

    /// Bounds how long the Run may last, as [`crate::Start::timeout`]
    /// does.
    ///
    /// ```no_run
    /// # fn start(connection: &goodfetch_collie_client::blocking::ClientConnection) -> Result<(), goodfetch_collie_client::Error> {
    /// let run = connection.start().timeout(std::time::Duration::from_secs(600)).send()?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn timeout(self, timeout: Duration) -> Self {
        Self(self.0.timeout(timeout), self.1)
    }

    /// Lets the Run last as long as it takes, as
    /// [`crate::Start::no_timeout`] does.
    ///
    /// ```no_run
    /// # fn start(connection: &goodfetch_collie_client::blocking::ClientConnection) -> Result<(), goodfetch_collie_client::Error> {
    /// let run = connection.start().no_timeout().send()?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn no_timeout(self) -> Self {
        Self(self.0.no_timeout(), self.1)
    }

    /// Names the Plan file the Run follows, as [`crate::Start::plan`]
    /// does.
    ///
    /// ```no_run
    /// # fn start(connection: &goodfetch_collie_client::blocking::ClientConnection) -> Result<(), goodfetch_collie_client::Error> {
    /// let run = connection.start().plan("site.plan.json").send()?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn plan(self, path: impl Into<String>) -> Self {
        Self(self.0.plan(path), self.1)
    }

    /// Sets the Response recording the Run replays or records, as
    /// [`crate::Start::recording`] does.
    ///
    /// ```no_run
    /// # fn start(connection: &goodfetch_collie_client::blocking::ClientConnection) -> Result<(), goodfetch_collie_client::Error> {
    /// use goodfetch_protocol::run::Recording;
    ///
    /// let recording = Recording::replay("site.warc");
    /// let run = connection.start().recording(recording).send()?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn recording(self, recording: Recording) -> Self {
        Self(self.0.recording(recording), self.1)
    }

    /// Accepts a change of the Plugin `name`, as
    /// [`crate::Start::accept_plugin_change`] does.
    ///
    /// ```no_run
    /// # fn start(connection: &goodfetch_collie_client::blocking::ClientConnection) -> Result<(), goodfetch_collie_client::Error> {
    /// let run = connection.start().accept_plugin_change("shop-login").send()?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn accept_plugin_change(self, name: impl Into<String>) -> Self {
        Self(self.0.accept_plugin_change(name), self.1)
    }

    impl_blocking_start_tail!(
        "Pins the Run to the named Group member in a Daemon group, as [`crate::Start::group_member`] does.",
        "What `run.start` fails with, and `setting_invalid` for a zero `timeout`, before anything is sent."
    );
}

/// The start of a Run with no handler in the program, a Recipe's run or a
/// code-free catalog run. Nothing is sent until
/// [`HandlerlessStart::send`].
#[must_use = "a start is sent only by send()"]
#[derive(Debug)]
pub struct HandlerlessStart(
    pub(super) crate::HandlerlessStart,
    pub(super) BlockingRuntime,
);

impl HandlerlessStart {
    /// Splits this blocking handlerless start into its async builder and driving runtime.
    pub(super) fn into_parts(self) -> (crate::HandlerlessStart, BlockingRuntime) {
        (self.0, self.1)
    }
    /// Names the Run for good, as [`crate::HandlerlessStart::run_id`] does.
    pub fn run_id(self, run_id: &RunId) -> Self {
        Self(self.0.run_id(run_id), self.1)
    }

    /// Tags the Run, as [`crate::HandlerlessStart::tags`] does.
    pub fn tags(self, tags: Tags) -> Self {
        Self(self.0.tags(tags), self.1)
    }

    /// Sets the Run's own Limits, as [`crate::HandlerlessStart::limits`]
    /// does.
    pub fn limits(self, limits: crate::Limits) -> Self {
        Self(self.0.limits(limits), self.1)
    }

    /// Sets the Run's own settings, as
    /// [`crate::HandlerlessStart::settings`] does.
    pub fn settings(self, settings: crate::settings::Settings) -> Self {
        Self(self.0.settings(settings), self.1)
    }

    /// Sets the Response recording the Run replays or records, as
    /// [`crate::HandlerlessStart::recording`] does.
    pub fn recording(self, recording: Recording) -> Self {
        Self(self.0.recording(recording), self.1)
    }

    /// Bounds how long the Run may last, as
    /// [`crate::HandlerlessStart::timeout`] does.
    pub fn timeout(self, timeout: Duration) -> Self {
        Self(self.0.timeout(timeout), self.1)
    }

    /// Lets the Run last as long as it takes, as
    /// [`crate::HandlerlessStart::no_timeout`] does.
    pub fn no_timeout(self) -> Self {
        Self(self.0.no_timeout(), self.1)
    }

    /// Lets the Run outlive the program that started it, as
    /// [`crate::HandlerlessStart::detached`] does.
    pub fn detached(self) -> Self {
        Self(self.0.detached(), self.1)
    }

    impl_blocking_start_tail!(
        "Pins the Run to the named Group member in a Daemon group, as [`crate::HandlerlessStart::group_member`] does.",
        "What its opener fails with, and `setting_invalid` for a zero `timeout`, before anything is sent."
    );
}
