//! Discovery map (`crawl.map`, spec #4753, #4822): [`MapSite`] builds and
//! sends `crawl.map` on a [`Foxhound`](crate::Foxhound) connection, mapping
//! allowed sitemaps and seed HTTP HTML without visiting discovered candidates.

use std::future::{Future, IntoFuture};
use std::pin::Pin;
use std::time::Duration;

use goodfetch_collie_client::settings::{RunTimeout, wire_timeout};
use goodfetch_collie_client::{ClientConnection, Error};
use goodfetch_protocol::catalog::SettingScope;
use goodfetch_protocol::foxhound::map::{
    CRAWL_MAP, CrawlMapParams, CrawlMapResult, MapLimits, MapPriority, MapSources,
};
use serde_json::Map;

use crate::settings::Settings;

/// Discovery map of a site (`crawl.map`), which awaiting sends. Nothing is sent
/// until it is awaited.
#[must_use = "a discovery map is sent only when it is awaited"]
#[derive(Debug)]
pub struct MapSite {
    connection: ClientConnection,
    params: CrawlMapParams,
    settings: Settings,
    timeout: RunTimeout,
}

impl MapSite {
    /// Builds a discovery map starting from `url` on `connection`.
    pub(crate) fn new(connection: &ClientConnection, url: String) -> Self {
        Self {
            connection: connection.clone(),
            params: CrawlMapParams {
                url,
                sources: MapSources::default(),
                map_limits: MapLimits::default(),
                priority: None,
                after: None,
                limit: None,
                max_bytes: None,
                settings: Map::new(),
                project: None,
                timeout: None,
            },
            settings: Settings::new(),
            timeout: RunTimeout::Setting,
        }
    }

    /// Selects which discovery sources to read (`sitemaps_and_seed` or
    /// `sitemaps_only`).
    pub fn sources(mut self, sources: MapSources) -> Self {
        self.params.sources = sources;
        self
    }

    /// Sets independent discovery bounds (sitemap depth, requests, bytes, and
    /// distinct candidates).
    pub fn map_limits(mut self, limits: MapLimits) -> Self {
        self.params.map_limits = limits;
        self
    }

    /// Sets optional deterministic presentation-priority rules (zero cost when
    /// omitted).
    pub fn priority(mut self, priority: MapPriority) -> Self {
        self.params.priority = Some(priority);
        self
    }

    /// Continues pagination from the `next` cursor returned by an earlier page.
    pub fn after(mut self, cursor: impl Into<String>) -> Self {
        self.params.after = Some(cursor.into());
        self
    }

    /// Bounds the number of candidates returned on one page.
    pub fn limit(mut self, limit: u32) -> Self {
        self.params.limit = Some(limit);
        self
    }

    /// Bounds the serialized candidate bytes returned on one page.
    pub fn max_bytes(mut self, max_bytes: u64) -> Self {
        self.params.max_bytes = Some(max_bytes);
        self
    }

    /// Bounds how long discovery may last, in place of `timeout.run` (ADR 0080).
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = RunTimeout::After(timeout);
        self
    }

    /// Lets discovery last as long as it takes, whatever `timeout.run` says.
    pub fn no_timeout(mut self) -> Self {
        self.timeout = RunTimeout::Unbounded;
        self
    }

    /// Sets the map call's Run-scoped settings (e.g. egress, scope, bounds,
    /// `site_preferences`).
    pub fn settings(mut self, settings: Settings) -> Self {
        self.settings = settings;
        self
    }
}

impl IntoFuture for MapSite {
    type Output = Result<CrawlMapResult, Error>;
    type IntoFuture = Pin<Box<dyn Future<Output = Result<CrawlMapResult, Error>> + Send + 'static>>;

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
            connection.call(CRAWL_MAP.name, &params).await
        })
    }
}
