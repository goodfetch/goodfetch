//! Blocking direct read (`crawl.read`, ADR 0081; spec #4753, #4816): the
//! blocking twin of [`crate::ReadUrl`].

use std::future::IntoFuture as _;
use std::time::Duration;

use goodfetch_collie_client::blocking;
use goodfetch_collie_client::{Error, Limits};
use goodfetch_protocol::foxhound::crawl::ExtractionFields;
use goodfetch_protocol::foxhound::read::CrawlReadResult;
use goodfetch_protocol::page::FormatsRequest;
use goodfetch_protocol::run::{Recording, RunId, Tags};

use crate::settings::Settings;

/// Direct read of one URL (`crawl.read`), which [`Self::send`] sends and
/// blocks until answered.
#[must_use = "a direct read is sent only when `send()` is called"]
#[derive(Debug)]
pub struct ReadUrl {
    inner: crate::ReadUrl,
    connection: blocking::ClientConnection,
}

impl ReadUrl {
    pub(super) fn new(inner: crate::ReadUrl, connection: blocking::ClientConnection) -> Self {
        Self { inner, connection }
    }

    /// Sets the formats to read from the page.
    pub fn formats(mut self, formats: FormatsRequest) -> Self {
        self.inner = self.inner.formats(formats);
        self
    }

    /// Sets the named CSS/XPath fields to extract from the page.
    pub fn fields(mut self, fields: ExtractionFields) -> Self {
        self.inner = self.inner.fields(fields);
        self
    }

    /// Names the Run for good (ADR 0102).
    pub fn run_id(mut self, run_id: &RunId) -> Self {
        self.inner = self.inner.run_id(run_id);
        self
    }

    /// Tags the Run.
    pub fn tags(mut self, tags: Tags) -> Self {
        self.inner = self.inner.tags(tags);
        self
    }

    /// Sets the Run's own `limits`.
    pub fn limits(mut self, limits: Limits) -> Self {
        self.inner = self.inner.limits(limits);
        self
    }

    /// Bounds how long the Run may last (`timeout.run`).
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.inner = self.inner.timeout(timeout);
        self
    }

    /// Lets the Run last as long as it takes, whatever `timeout.run` says.
    pub fn no_timeout(mut self) -> Self {
        self.inner = self.inner.no_timeout();
        self
    }

    /// Sets the Run's own settings.
    pub fn settings(mut self, settings: Settings) -> Self {
        self.inner = self.inner.settings(settings);
        self
    }

    /// Sets the Response recording the read replays or records (ADR 0105).
    pub fn recording(mut self, recording: Recording) -> Self {
        self.inner = self.inner.recording(recording);
        self
    }

    /// Sends `crawl.read` and blocks until it answers.
    ///
    /// # Errors
    ///
    /// As [`crate::ReadUrl`].
    pub fn send(self) -> Result<CrawlReadResult, Error> {
        self.connection.wait(self.inner.into_future())
    }
}
