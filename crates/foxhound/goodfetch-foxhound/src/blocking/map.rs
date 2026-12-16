//! Blocking discovery map (`crawl.map`, ADR 0081; spec #4753, #4822): the
//! blocking twin of [`crate::MapSite`].

use std::future::IntoFuture as _;
use std::time::Duration;

use goodfetch_collie_client::{Error, blocking};
use goodfetch_protocol::foxhound::map::{CrawlMapResult, MapLimits, MapPriority, MapSources};

use crate::settings::Settings;

/// Discovery map of a site (`crawl.map`), which [`Self::send`] sends and blocks
/// until answered.
#[must_use = "a discovery map is sent only when `send()` is called"]
#[derive(Debug)]
pub struct MapSite {
    inner: crate::MapSite,
    connection: blocking::ClientConnection,
}

impl MapSite {
    pub(super) fn new(inner: crate::MapSite, connection: blocking::ClientConnection) -> Self {
        Self { inner, connection }
    }

    /// Selects which discovery sources to read.
    pub fn sources(mut self, sources: MapSources) -> Self {
        self.inner = self.inner.sources(sources);
        self
    }

    /// Sets independent discovery bounds.
    pub fn map_limits(mut self, limits: MapLimits) -> Self {
        self.inner = self.inner.map_limits(limits);
        self
    }

    /// Sets optional deterministic presentation-priority rules.
    pub fn priority(mut self, priority: MapPriority) -> Self {
        self.inner = self.inner.priority(priority);
        self
    }

    /// Continues pagination from an earlier page's `next` cursor.
    pub fn after(mut self, cursor: impl Into<String>) -> Self {
        self.inner = self.inner.after(cursor);
        self
    }

    /// Bounds the number of candidates returned on one page.
    pub fn limit(mut self, limit: u32) -> Self {
        self.inner = self.inner.limit(limit);
        self
    }

    /// Bounds the serialized candidate bytes returned on one page.
    pub fn max_bytes(mut self, max_bytes: u64) -> Self {
        self.inner = self.inner.max_bytes(max_bytes);
        self
    }

    /// Bounds how long discovery may last (`timeout.run`).
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.inner = self.inner.timeout(timeout);
        self
    }

    /// Lets discovery last as long as it takes.
    pub fn no_timeout(mut self) -> Self {
        self.inner = self.inner.no_timeout();
        self
    }

    /// Sets the map call's Run-scoped settings.
    pub fn settings(mut self, settings: Settings) -> Self {
        self.inner = self.inner.settings(settings);
        self
    }

    /// Sends `crawl.map` and blocks until it answers.
    ///
    /// # Errors
    ///
    /// As [`crate::MapSite`].
    pub fn send(self) -> Result<CrawlMapResult, Error> {
        self.connection.wait(self.inner.into_future())
    }
}
