//! Thin RPC adapter wiring `page.lend` and `cdp_endpoint.close` into
//! [`crate::lending::LendCoordinator`] (ADRs 0003, 0017, 0067, 0089, 0099,
//! 0146; #254, #749, #5212).

use goodfetch_engine::{CallContext, CallError, Contribution, Handler};
use goodfetch_protocol::page::lend::{
    AttachCutReason, CDP_ENDPOINT_CLOSE, CdpEndpointCloseParams, CdpEndpointOpened, PAGE_LEND,
    PageLendParams,
};

use super::{Pages, check_chromium_family, in_call};

/// Adds the handlers of `page.lend` and `cdp_endpoint.close`.
pub(super) fn with_lend_handlers(contribution: Contribution, pages: &Pages) -> Contribution {
    let (lending, closing) = (pages.clone(), pages.clone());
    contribution
        .with_handler(Handler::new(
            &PAGE_LEND,
            move |params: PageLendParams, context: CallContext| {
                let pages = lending.clone();
                in_call((PAGE_LEND.name, context.form()), async move {
                    pages.lend_page(params, &context).await
                })
            },
        ))
        .with_handler(Handler::new(
            &CDP_ENDPOINT_CLOSE,
            move |params: CdpEndpointCloseParams, context: CallContext| {
                let pages = closing.clone();
                in_call((CDP_ENDPOINT_CLOSE.name, context.form()), async move {
                    pages
                        .lends
                        .close_lend(
                            &params.cdp_endpoint_id,
                            AttachCutReason::Closed,
                            Some(context.child_cancellation()),
                        )
                        .await
                })
            },
        ))
}

impl Pages {
    /// Opens a scoped WebSocket CDP endpoint for `params.page_id` (ADRs 0003, 0089).
    async fn lend_page(
        &self,
        params: PageLendParams,
        context: &CallContext,
    ) -> Result<CdpEndpointOpened, CallError> {
        let page = self.sessions.page(&params.page_id).await?;
        check_chromium_family(
            &page,
            PAGE_LEND.name,
            "lending a page (`page.lend()`) is only available on Chromium, not Firefox or WebKit (ADR 0089)",
            "use a Chromium browser to lend a page",
        )?;
        tokio::select! {
            biased;
            () = context.cancelled() => Err(crate::browser_host::cancelled_by_client()),
            ended = page.life.wait_ended() => Err(ended),
            opened = self.lends.open_lend(params, &page, context) => opened,
        }
    }
}
