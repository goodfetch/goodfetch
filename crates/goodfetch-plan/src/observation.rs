//! Page observation seam (ADR 0091; issue #829).
//!
//! Captures the accessibility snapshot and element-reference map that AI verb
//! compilation shows to a model. Live browser snapshot capture (`aria_snapshot`
//! and `get_by_ref`) lands in issue #824; until then [`UnavailableObservationSource`]
//! is wired as the default implementation while tests inject deterministic
//! observations through [`crate::contribution_with`].

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;

use goodfetch_engine::{CallContext, CallError};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::{Locator, PageId};

/// A point-in-time observation of a page (or a scoping locator inside it)
/// handed to the AI verb compiler (ADR 0091).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Observation {
    /// The observed page's ID.
    pub page_id: PageId,
    /// The page's current URL when the snapshot was captured.
    pub url: String,
    /// Present for `locator.observe`: the scoping locator whose matched element
    /// bounds what the model sees and may target.
    pub scope: Option<Locator>,
    /// Accessibility tree snapshot carrying `[ref=<id>]` markers for each
    /// addressable element.
    pub snapshot: String,
    /// Map from snapshot reference ID (for example `"e15"`) to the plain
    /// [`Locator`] reaching that element on `page_id`.
    pub elements: BTreeMap<String, Locator>,
}

/// Boxed future returned by [`ObservationSource::observe`].
pub type ObservationAnswer<'a> =
    Pin<Box<dyn Future<Output = Result<Observation, CallError>> + Send + 'a>>;

/// Seam that captures an [`Observation`] for `page_id` (optionally bounded to
/// `scope`) without scrolling (ADR 0121).
pub trait ObservationSource: Send + Sync {
    /// Captures the current accessibility snapshot and element map for
    /// `page_id` (scoped to `scope` when `Some`).
    fn observe<'a>(
        &'a self,
        page_id: &'a PageId,
        scope: Option<&'a Locator>,
        context: &'a CallContext,
    ) -> ObservationAnswer<'a>;
}

/// Default [`ObservationSource`] wired until live `aria_snapshot` and
/// `get_by_ref` land in issue #824.
#[derive(Clone, Copy, Debug, Default)]
pub struct UnavailableObservationSource;

impl UnavailableObservationSource {
    fn unavailable_error() -> CallError {
        CallError::protocol(
            ProtocolFailure::InternalError,
            "live page observation for `page.observe` / `locator.observe` is not yet wired: awaiting issue #824 (`aria_snapshot` + `get_by_ref`)",
        )
    }
}

impl ObservationSource for UnavailableObservationSource {
    fn observe<'a>(
        &'a self,
        _page_id: &'a PageId,
        _scope: Option<&'a Locator>,
        _context: &'a CallContext,
    ) -> ObservationAnswer<'a> {
        Box::pin(std::future::ready(Err(Self::unavailable_error())))
    }
}

#[cfg(test)]
mod tests {
    use super::UnavailableObservationSource;

    #[test]
    fn unavailable_observation_source_names_issue_824() {
        fn assert_source<T: crate::observation::ObservationSource + Send + Sync>(_: &T) {}
        let source = UnavailableObservationSource;
        assert_source(&source);
        let error = UnavailableObservationSource::unavailable_error();
        assert!(
            error.message().contains("#824"),
            "UnavailableObservationSource must name #824: {}",
            error.message()
        );
    }
}
