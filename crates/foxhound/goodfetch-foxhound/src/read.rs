//! Direct read (`crawl.read`, spec #4753, #4816): [`ReadUrl`] builds and sends
//! `crawl.read` on a [`Foxhound`](crate::Foxhound) connection, returning the
//! page's separate metadata, requested formats, extracted fields and outcome in
//! one round trip.

use std::future::{Future, IntoFuture};
use std::pin::Pin;
use std::time::Duration;

use goodfetch_collie_client::settings::{RunTimeout, wire_timeout};
use goodfetch_collie_client::{ClientConnection, Error, Limits};
use goodfetch_protocol::catalog::SettingScope;
use goodfetch_protocol::foxhound::crawl::ExtractionFields;
use goodfetch_protocol::foxhound::read::{CRAWL_READ, CrawlReadParams, CrawlReadResult};
use goodfetch_protocol::page::FormatsRequest;
use goodfetch_protocol::run::{Recording, RunId, Tags};
use serde_json::Map;

use crate::settings::Settings;

/// Direct read of one URL (`crawl.read`), which awaiting sends. Nothing is
/// sent until it is awaited.
#[must_use = "a direct read is sent only when it is awaited"]
#[derive(Debug)]
pub struct ReadUrl {
    connection: ClientConnection,
    params: CrawlReadParams,
    settings: Settings,
    timeout: RunTimeout,
}

impl ReadUrl {
    /// Builds a direct read of `url` on `connection`.
    pub(crate) fn new(connection: &ClientConnection, url: String) -> Self {
        Self {
            connection: connection.clone(),
            params: CrawlReadParams {
                url,
                formats: None,
                fields: ExtractionFields::default(),
                run_id: None,
                tags: Tags::default(),
                settings: Map::new(),
                project: None,
                limits: Vec::new(),
                timeout: None,
                recording: None,
                recording_bytes: None,
            },
            settings: Settings::new(),
            timeout: RunTimeout::Setting,
        }
    }

    /// Sets the formats to read from the page, in place of the default
    /// Markdown-only read.
    pub fn formats(mut self, formats: FormatsRequest) -> Self {
        self.params.formats = Some(formats);
        self
    }

    /// Sets the named CSS/XPath fields to extract from the page beside its
    /// formats.
    pub fn fields(mut self, fields: ExtractionFields) -> Self {
        self.params.fields = fields;
        self
    }

    /// Names the Run for good (ADR 0102).
    pub fn run_id(mut self, run_id: &RunId) -> Self {
        self.params.run_id = Some(run_id.as_str().to_owned());
        self
    }

    /// Tags the Run, in place of any tags given before.
    pub fn tags(mut self, tags: Tags) -> Self {
        self.params.tags = tags;
        self
    }

    /// Sets the Run's own `limits`, in place of any given before (ADR 0080).
    pub fn limits(mut self, limits: Limits) -> Self {
        self.params.limits = limits.into();
        self
    }

    /// Bounds how long the Run may last, in place of `timeout.run` (ADR 0080).
    /// A zero duration fails with `setting_invalid` before anything is sent.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = RunTimeout::After(timeout);
        self
    }

    /// Lets the Run last as long as it takes, whatever `timeout.run` says.
    pub fn no_timeout(mut self) -> Self {
        self.timeout = RunTimeout::Unbounded;
        self
    }

    /// Sets the Run's own settings, in place of any given before (ADR 0083).
    pub fn settings(mut self, settings: Settings) -> Self {
        self.settings = settings;
        self
    }

    /// Sets the Response recording the read replays or records (ADR 0105).
    pub fn recording(mut self, recording: Recording) -> Self {
        self.params.recording = Some(recording);
        self
    }
}

impl IntoFuture for ReadUrl {
    type Output = Result<CrawlReadResult, Error>;
    type IntoFuture =
        Pin<Box<dyn Future<Output = Result<CrawlReadResult, Error>> + Send + 'static>>;

    fn into_future(self) -> Self::IntoFuture {
        let Self {
            connection,
            mut params,
            settings,
            timeout,
        } = self;
        Box::pin(async move {
            params.settings = settings.within(SettingScope::Run)?;
            params.timeout = wire_timeout(timeout)?;
            params.project = connection.project().cloned();
            let recording = params.recording.take();
            let (recording, recording_bytes) = connection.prepare_recording(recording).await?;
            params.recording = recording;
            params.recording_bytes = recording_bytes;
            connection.call(CRAWL_READ.name, &params).await
        })
    }
}
