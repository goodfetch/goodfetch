//! Engine [`Contribution`] registering `page.observe` and `locator.observe`
//! (ADRs 0087 and 0091; issue #829).

use std::sync::Arc;

use goodfetch_engine::{CallContext, Contribution, Handler};
use goodfetch_protocol::page::observe::{
    LOCATOR_OBSERVE, LocatorObserveParams, PAGE_OBSERVE, PageObserveParams,
};

use crate::observation::{ObservationSource, UnavailableObservationSource};
use crate::observe::{handle_locator_observe, handle_page_observe};

/// What `goodfetch-plan` adds to Collie's and Foxhound's engine composition:
/// `page.observe` and `locator.observe` wired with
/// [`UnavailableObservationSource`] until live snapshot capture lands in
/// issue #824.
#[must_use]
pub fn contribution() -> Contribution {
    contribution_with(Arc::new(UnavailableObservationSource))
}

/// As [`contribution`], injecting `source` as the [`ObservationSource`] seam
/// (used by tests and Slice 4's live `aria_snapshot` integration).
#[must_use]
pub fn contribution_with(source: Arc<dyn ObservationSource>) -> Contribution {
    let page_source = Arc::clone(&source);
    let locator_source = source;
    Contribution::new("goodfetch-plan")
        .with_handler(Handler::new(
            &PAGE_OBSERVE,
            move |params: PageObserveParams, context: CallContext| {
                handle_page_observe(params, context, Arc::clone(&page_source))
            },
        ))
        .with_handler(Handler::new(
            &LOCATOR_OBSERVE,
            move |params: LocatorObserveParams, context: CallContext| {
                handle_locator_observe(params, context, Arc::clone(&locator_source))
            },
        ))
}
