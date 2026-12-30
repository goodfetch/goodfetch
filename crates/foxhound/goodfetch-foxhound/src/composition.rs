//! Foxhound's composition (ADR 0087): Collie's, then the contribution of
//! each Foxhound crate its executable links, a list, in order.

use goodfetch_engine::Composition;
use goodfetch_fetch_tier::FetchTiers;
use goodfetch_sink::Sinks;

use crate::sample;

/// What Foxhound's engine is composed of: everything Collie's is, its pages
/// set by the fetch tiers' value (ADR 0087), then Foxhound's own
/// contributions, its crawl fetching on those tiers and delivering to the
/// Sinks this engine has (ADR 0026).
///
/// # Examples
///
/// ```
/// let composition = goodfetch_foxhound::composition();
///
/// assert!(composition.operations().any(|operation| operation == "sample.crawl"));
/// ```
pub fn composition() -> Composition {
    composition_with(FetchTiers::new())
}

/// What Foxhound's standalone executable is composed of: [`composition`] plus
/// `goodfetch-live-view` for WebRTC VP8 Live view streaming (ADRs 0031, 0087
/// and 0130). Linked SDK engines use [`composition`] and omit it.
///
/// # Examples
///
/// ```
/// let composition = goodfetch_foxhound::executable_composition();
///
/// assert!(
///     composition
///         .contributions()
///         .any(|name| name == "goodfetch-live-view")
/// );
/// ```
#[cfg(feature = "executable")]
pub fn executable_composition() -> Composition {
    composition().with(goodfetch_live_view::contribution())
}

/// Foxhound's composition on the fetch tiers `tiers`, such as a test's or
/// a benchmark's that serve their pages from memory: what [`composition`]
/// is, on the tiers it is given.
///
/// # Examples
///
/// ```
/// use goodfetch_fetch_tier::FetchTiers;
///
/// let composition = goodfetch_foxhound::composition_with(FetchTiers::new());
///
/// assert!(composition.operations().any(|operation| operation == "crawl.start"));
/// ```
pub fn composition_with(tiers: FetchTiers) -> Composition {
    let crawl_runtime = goodfetch_crawl::CrawlRuntime::new(tiers.clone(), Sinks::new());
    goodfetch_collie::composition_with(tiers)
        .with(sample::contribution())
        .with(goodfetch_frontier::contribution())
        .with(goodfetch_session_pool::contribution())
        .with(goodfetch_dataset::contribution(goodfetch_crawl::url_of))
        .with(goodfetch_crawl::contribution_with(&crawl_runtime))
        .with(goodfetch_partitioned_crawl::contribution(crawl_runtime))
        .with(goodfetch_sink::contribution())
        .with(goodfetch_sql_tab::contribution())
}

#[cfg(test)]
mod tests;
