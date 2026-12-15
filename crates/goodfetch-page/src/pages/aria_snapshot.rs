//! Handlers for `page.aria_snapshot` and `locator.aria_snapshot` (ADRs 0091,
//! 0121 and 0140, #2464).
//!
//! Each snapshot runs as one synchronous engine read in the guard's isolated
//! world through [`crate::page_reads::Reads::in_page_typed`], never scrolling
//! the page and returning raw strings that Rust masks through the Run's
//! [`goodfetch_engine::mask::Masks`] (`Scope::Returned`) before whitespace
//! normalization and YAML 1.2 rendering. On `locator.aria_snapshot`, closed
//! author shadow roots in the main frame are synced into the guard's isolated
//! world so both closed-root subtrees and cross-boundary strictness
//! (`target_not_unique`) work accurately, waiting up to `timeout.action` for a
//! unique match (raising `target_not_unique` on persistent ambiguity or
//! `deadline_exceeded` when absent).

use std::time::Duration;

use goodfetch_engine::mask::Masks;
use goodfetch_engine::{CallContext, CallError, Contribution, Handler};
use goodfetch_protocol::connection::{DEADLINE_EXCEEDED, DeadlineExceededDetails, Form, WaitedFor};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::aria_snapshot::{
    AriaSnapshot, AriaSnapshotMode, LOCATOR_ARIA_SNAPSHOT, LocatorAriaSnapshotParams,
    PAGE_ARIA_SNAPSHOT, PageAriaSnapshotParams,
};

use super::{Pages, in_call};
use crate::aria_snapshot::{self, AmbiguousMatch, LocatorAnswer, PageAnswer};
use crate::cdp::CdpPage;
use crate::locator::{self, LocatorRef};
use crate::sessions::PageEvent;

/// Polling interval while `locator.aria_snapshot` waits for its target to
/// attach or become unique.
const RECHECK: Duration = Duration::from_millis(50);

/// Registers the `page.aria_snapshot` and `locator.aria_snapshot` handlers.
pub(super) fn with_aria_snapshot_handlers(
    contribution: Contribution,
    pages: &Pages,
) -> Contribution {
    let (page_snap, locator_snap) = (pages.clone(), pages.clone());
    contribution
        .with_handler(Handler::new(
            &PAGE_ARIA_SNAPSHOT,
            move |params: PageAriaSnapshotParams, context: CallContext| {
                let pages = page_snap.clone();
                in_call((PAGE_ARIA_SNAPSHOT.name, context.form()), async move {
                    pages.page_aria_snapshot(params, &context).await
                })
            },
        ))
        .with_handler(Handler::new(
            &LOCATOR_ARIA_SNAPSHOT,
            move |params: LocatorAriaSnapshotParams, context: CallContext| {
                let pages = locator_snap.clone();
                in_call((LOCATOR_ARIA_SNAPSHOT.name, context.form()), async move {
                    pages.locator_aria_snapshot(params, &context).await
                })
            },
        ))
}

/// Last unresolved locator observation kept for the deadline error.
enum Pending {
    Missing,
    Ambiguous(Vec<AmbiguousMatch>),
}

impl Pages {
    /// Captures the page's default-mode accessibility snapshot in one engine
    /// read through `page.owner.reads` (ADR 0140's C2) and masks Secret values
    /// before YAML rendering.
    #[tracing::instrument(name = "page", level = "debug", skip_all, fields(page_id = %params.page_id.0, operation = PAGE_ARIA_SNAPSHOT.name, run_id = tracing::field::Empty))]
    async fn page_aria_snapshot(
        &self,
        params: PageAriaSnapshotParams,
        context: &CallContext,
    ) -> Result<AriaSnapshot, CallError> {
        let AriaSnapshotMode::Default = params.mode.unwrap_or_default();
        let (page, _) = self
            .open(
                &params.page_id,
                |page| page.driver.navigation_deadline(None),
                Some(context),
            )
            .await?;
        tracing::Span::current().record("run_id", page.run.identity.id().as_str());
        let read_event = PageEvent::read(context.surface().acts_for_model());
        let reading = page
            .life
            .call(read_event, page.owner.reads(CdpPage::of(&page.driver)))
            .await?;
        let argument = aria_snapshot::page_argument(params.boxes.unwrap_or(false));
        let mut answer = None;
        for _ in 0..2 {
            answer = page
                .life
                .call(
                    read_event,
                    reading.in_page_typed::<_, PageAnswer>(
                        aria_snapshot::PAGE_SCRIPT,
                        &argument,
                        PAGE_ARIA_SNAPSHOT.name,
                    ),
                )
                .await?;
            if answer.is_some() {
                break;
            }
        }
        let PageAnswer::Ok { tree } = answer.ok_or_else(|| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                format!(
                    "The page's document went, or `{}` threw, twice in a row.",
                    PAGE_ARIA_SNAPSHOT.name
                ),
            )
        })?;
        let snapshot =
            aria_snapshot::render(&tree, page.run.keys.secrets().mask().masks(), params.depth);
        Ok(AriaSnapshot { snapshot })
    }

    /// Captures the accessibility subtree of the unique element matched by
    /// `params.locator`, waiting up to `timeout.action` for a unique match and
    /// masking Secret values before YAML rendering.
    #[tracing::instrument(name = "page", level = "debug", skip_all, fields(page_id = %params.locator.page_id.0, operation = LOCATOR_ARIA_SNAPSHOT.name, run_id = tracing::field::Empty))]
    async fn locator_aria_snapshot(
        &self,
        params: LocatorAriaSnapshotParams,
        context: &CallContext,
    ) -> Result<AriaSnapshot, CallError> {
        let AriaSnapshotMode::Default = params.mode.unwrap_or_default();
        let locator_ref = LocatorRef::of(&params.locator);
        locator::validate(locator_ref)?;
        let (page, spent) = self
            .open(
                &params.locator.page_id,
                |page| Ok(Some(page.driver.action_deadline().clone())),
                Some(context),
            )
            .await?;
        tracing::Span::current().record("run_id", page.run.identity.id().as_str());
        let deadline = page.driver.action_deadline().clone();
        let remaining = deadline.duration().saturating_sub(spent);
        let form = context.form();
        let read_event = PageEvent::read(context.surface().acts_for_model());
        let cdp = CdpPage::of(&page.driver);
        let reading = page.life.call(read_event, page.owner.reads(cdp)).await?;
        let argument = aria_snapshot::locator_argument(
            locator_ref,
            &page.test_id_attribute,
            params.boxes.unwrap_or(false),
        );
        let masks = page.run.keys.secrets().mask().masks();
        let tree = poll_locator_tree(
            &page,
            &reading,
            read_event,
            &argument,
            remaining,
            LocatorErrorCtx {
                form,
                locator_ref,
                deadline: &deadline,
                masks,
            },
        )
        .await?;
        let snapshot = aria_snapshot::render(&tree, masks, params.depth);
        Ok(AriaSnapshot { snapshot })
    }
}

/// Error-formatting context passed to [`poll_locator_tree`].
struct LocatorErrorCtx<'a> {
    form: Form,
    locator_ref: LocatorRef<'a>,
    deadline: &'a goodfetch_engine::deadline::Deadline,
    masks: &'a Masks,
}

/// Polls `locator_script` until the locator matches a unique element or the
/// unpaused action deadline expires, syncing main-frame closed author shadow
/// roots before the first probe and whenever the target is missing.
async fn poll_locator_tree(
    page: &crate::sessions::OpenPage,
    reading: &crate::page_reads::Reads,
    read_event: PageEvent,
    argument: &serde_json::Value,
    remaining: Duration,
    error_ctx: LocatorErrorCtx<'_>,
) -> Result<aria_snapshot::AriaNode, CallError> {
    let LocatorErrorCtx {
        form,
        locator_ref,
        deadline,
        masks,
    } = error_ctx;
    let script = aria_snapshot::locator_script();
    let mut expired = std::pin::pin!(page.run.progress.sleep_unpaused(&page.clock, remaining));
    let mut sync_closed_roots = true;
    let mut sync_mode = crate::cdp::SyncMode::Cached;
    let mut pending = Pending::Missing;

    loop {
        if sync_closed_roots {
            sync_closed_roots = false;
            let cdp = CdpPage::of(&page.driver);
            tokio::select! {
                biased;
                res = page.life.call(read_event, async {
                    if let Ok(ctx) = cdp.main_guard_world().await {
                        let _ = cdp.sync_main_closed_shadow_roots(ctx, sync_mode).await;
                    }
                    Ok::<(), CallError>(())
                }) => res?,
                () = &mut expired => {
                    return Err(locator_deadline_error(form, locator_ref, deadline, pending, masks));
                }
            }
        }

        let result = tokio::select! {
            biased;
            res = page.life.call(
                read_event,
                reading.in_page_typed::<_, LocatorAnswer>(
                    script,
                    argument,
                    LOCATOR_ARIA_SNAPSHOT.name,
                ),
            ) => res?,
            () = &mut expired => {
                return Err(locator_deadline_error(form, locator_ref, deadline, pending, masks));
            }
        };

        match result {
            Some(LocatorAnswer::Ok { tree }) => return Ok(tree),
            Some(LocatorAnswer::Invalid { selector, message }) => {
                return Err(locator::unparsed(selector.as_deref(), &message));
            }
            Some(LocatorAnswer::Missing) | None => {
                pending = Pending::Missing;
                sync_closed_roots = true;
                sync_mode = crate::cdp::SyncMode::AfterMiss;
            }
            Some(LocatorAnswer::Ambiguous { matches }) => {
                pending = Pending::Ambiguous(matches);
            }
        }

        if remaining.is_zero() {
            return Err(locator_deadline_error(
                form,
                locator_ref,
                deadline,
                pending,
                masks,
            ));
        }
        tokio::select! {
            biased;
            () = page.clock.sleep(RECHECK.min(remaining)) => {}
            () = &mut expired => {
                return Err(locator_deadline_error(form, locator_ref, deadline, pending, masks));
            }
        }
    }
}

/// Builds the ADR 0085 deadline error for `locator.aria_snapshot`:
/// `target_not_unique` when the last observation was ambiguous, otherwise
/// `deadline_exceeded` waiting for `target_attached`.
fn locator_deadline_error(
    form: Form,
    locator: LocatorRef<'_>,
    deadline: &goodfetch_engine::deadline::Deadline,
    pending: Pending,
    masks: &Masks,
) -> CallError {
    let limit = deadline.limit();
    let elapsed = u64::try_from(deadline.duration().as_millis()).unwrap_or(u64::MAX);
    match pending {
        Pending::Ambiguous(matches) => {
            let formatted = aria_snapshot::format_ambiguous_matches(matches, masks);
            crate::guard::target_not_unique_at_deadline(
                form,
                locator,
                formatted,
                limit.clone(),
                elapsed,
            )
        }
        Pending::Missing => {
            let target = locator::render(form, locator, None);
            CallError::new(
                &DEADLINE_EXCEEDED,
                format!(
                    "it waited for {target} to be attached until `{}` ({} ms, {}) passed: no element matched.",
                    limit.key,
                    limit.value,
                    limit.layer.as_str(),
                ),
                &DeadlineExceededDetails {
                    limit: limit.clone(),
                    elapsed,
                    waited_for: WaitedFor::TARGET_ATTACHED.clone(),
                    ended_by: None,
                    observed: None,
                },
            )
        }
    }
}
