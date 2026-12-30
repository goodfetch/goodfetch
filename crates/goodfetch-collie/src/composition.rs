//! Collie's composition (ADR 0087): the contribution of each crate Collie's
//! executable links, a list, in order. Foxhound's composition starts from it.

use std::sync::Arc;

use goodfetch_engine::Composition;
use goodfetch_page::Launcher;
use goodfetch_page::page_value::{HandlerPages, ProgramPages};

use crate::block_detection::Detector;
use crate::{convert, pins, sample};

/// What Collie's engine is composed of: the engine's own operations, then
/// the contribution of each Collie crate. Linked SDK engines use this
/// composition and omit `goodfetch-live-view` (ADRs 0031, 0087 and 0130).
///
/// # Examples
///
/// ```
/// let composition = goodfetch_collie::composition();
///
/// assert!(composition.operations().any(|operation| operation == "engine.info"));
/// ```
pub fn composition() -> Composition {
    composition_with(ProgramPages)
}

/// What Collie's standalone executable is composed of: [`composition`] plus
/// `goodfetch-live-view` for WebRTC VP8 Live view streaming (ADRs 0031, 0087
/// and 0130).
///
/// # Examples
///
/// ```
/// let composition = goodfetch_collie::executable_composition();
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

/// What Collie's engine is composed of, as [`composition`], each page it
/// hands a handler set by `handler_pages` (ADR 0087): the seam through which
/// Foxhound's composition sets the pages of its crawl's handlers.
pub fn composition_with(handler_pages: impl HandlerPages + 'static) -> Composition {
    Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_engine::group::contribution())
        .with(goodfetch_notification::contribution())
        .with(sample::contribution())
        .with(convert::contribution())
        .with(goodfetch_secret_providers::contribution())
        .with(goodfetch_schedule::contribution())
        .with(goodfetch_page::contribution_with(
            (pins::pinned_artifacts(), Launcher::Executable),
            handler_pages,
            Arc::new(Detector),
        ))
}

/// What a Browser host's engine is composed of (ADRs 0022, 0096): only the
/// engine's minimal Browser-host core, secret providers, and `goodfetch-page`'s
/// driver, guard and interception — no Daemon, HTTP listener, Schedule, Audit,
/// Usage, Needs-you or KV store.
#[cfg(feature = "executable")]
pub(crate) fn browser_host_composition(single_session: bool, allow_raw_cdp: bool) -> Composition {
    Composition::default()
        .with(goodfetch_engine::browser_host_contribution())
        .with(goodfetch_secret_providers::contribution())
        .with(goodfetch_page::browser_host_contribution(
            pins::pinned_artifacts(),
            Arc::new(Detector),
            single_session,
            allow_raw_cdp,
        ))
}

#[cfg(test)]
mod tests;
