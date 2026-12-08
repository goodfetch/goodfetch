//! Engine [`Contribution`] registering `page.observe` and `locator.observe`
//! (ADRs 0080, 0087 and 0091; issue #829).

use std::sync::Arc;

use goodfetch_engine::{CallContext, Contribution, Enclose, Handler};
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
    contribution_with(UnavailableObservationSource)
}

/// As [`contribution`], injecting `source` as the [`ObservationSource`] seam
/// (used by tests and Slice 4's live `aria_snapshot` integration).
#[must_use]
pub fn contribution_with(source: impl ObservationSource + 'static) -> Contribution {
    let source: Arc<dyn ObservationSource> = Arc::new(source);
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
        .enclosed(&enclosing_observe())
}

/// Bounds `page.observe` and `locator.observe` to any enclosing call deadline
/// on their target page (for example a Foxhound crawl handler's
/// `timeout.handler`, ADR 0080), matching `goodfetch-page`'s `enclosing_handler`.
fn enclosing_observe() -> Enclose {
    Enclose::new(|_, params, context, answer| {
        let Some(page_id) = params.page() else {
            return answer;
        };
        let page_id = page_id.into_owned();
        let context = context.clone();
        let clock = context.engine().clock();
        Box::pin(async move {
            let Ok(Some(info)) = context.page_info(&page_id).await else {
                return answer.await;
            };
            let Some(enclosing) = info.enclosing else {
                return answer.await;
            };
            let observed = info.enclosing_observed;
            enclosing.bound(&clock, answer, || observed).await
        })
    })
}
