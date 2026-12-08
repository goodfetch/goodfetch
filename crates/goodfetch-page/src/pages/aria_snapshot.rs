//! Handlers for `page.aria_snapshot` and `locator.aria_snapshot` (ADRs 0091,
//! 0121 and 0140, #2464).
//!
//! Each snapshot runs as one synchronous engine read in the guard's isolated
//! world through [`crate::page_reads::Reads::in_page_typed`], never scrolling
//! the page and masking returned text through the Run's [`goodfetch_engine::mask::Masks`]
//! (`Scope::Returned`). On `locator.aria_snapshot`, a missing match falls back
//! once to syncing closed author shadow roots into the isolated world (zero
//! extra CDP commands on normal pages) and waits up to `timeout.action` for a
//! unique match (raising `target_not_unique` on persistent ambiguity or
//! `deadline_exceeded` when absent).

use std::time::Duration;

use goodfetch_engine::mask::Scope;
use goodfetch_engine::{CallContext, CallError, Contribution, Handler};
use goodfetch_protocol::connection::{DEADLINE_EXCEEDED, DeadlineExceededDetails, Form, WaitedFor};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::aria_snapshot::{
    AriaSnapshot, LOCATOR_ARIA_SNAPSHOT, LocatorAriaSnapshotParams, PAGE_ARIA_SNAPSHOT,
    PageAriaSnapshotParams,
};
use goodfetch_protocol::page::{TARGET_NOT_UNIQUE, TargetMatch, TargetNotUniqueDetails};

use super::{Pages, in_call};
use crate::aria_snapshot::{self, LocatorAnswer, PageAnswer};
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
    Ambiguous(Vec<String>),
}

impl Pages {
    /// Captures the page's default-mode accessibility snapshot in one engine
    /// read through `page.owner.reads` (ADR 0140's C2) and masks Secret values.
    #[tracing::instrument(name = "page", level = "debug", skip_all, fields(page_id = %params.page_id.0, operation = PAGE_ARIA_SNAPSHOT.name, run_id = tracing::field::Empty))]
    async fn page_aria_snapshot(
        &self,
        params: PageAriaSnapshotParams,
        context: &CallContext,
    ) -> Result<AriaSnapshot, CallError> {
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
        let argument = aria_snapshot::page_argument(params.depth, params.boxes.unwrap_or(false));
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
        let PageAnswer::Ok { snapshot } = answer.ok_or_else(|| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                format!(
                    "The page's document went, or `{}` threw, twice in a row.",
                    PAGE_ARIA_SNAPSHOT.name
                ),
            )
        })?;
        let masked = page
            .run
            .keys
            .secrets()
            .mask()
            .masks()
            .apply(&snapshot, Scope::Returned)
            .into_owned();
        Ok(AriaSnapshot { snapshot: masked })
    }

    /// Captures the accessibility subtree of the unique element matched by
    /// `params.locator`, waiting up to `timeout.action` for a unique match and
    /// masking Secret values.
    #[tracing::instrument(name = "page", level = "debug", skip_all, fields(page_id = %params.locator.page_id.0, operation = LOCATOR_ARIA_SNAPSHOT.name, run_id = tracing::field::Empty))]
    async fn locator_aria_snapshot(
        &self,
        params: LocatorAriaSnapshotParams,
        context: &CallContext,
    ) -> Result<AriaSnapshot, CallError> {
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
            params.depth,
            params.boxes.unwrap_or(false),
        );
        let script = aria_snapshot::locator_script();
        let mut expired = std::pin::pin!(page.run.progress.sleep_unpaused(&page.clock, remaining));
        let mut closed_roots_synced = false;
        let mut pending = Pending::Missing;

        let snapshot = loop {
            let result = tokio::select! {
                biased;
                res = page.life.call(
                    read_event,
                    reading.in_page_typed::<_, LocatorAnswer>(
                        script,
                        &argument,
                        LOCATOR_ARIA_SNAPSHOT.name,
                    ),
                ) => res?,
                () = &mut expired => {
                    return Err(locator_deadline_error(form, locator_ref, &deadline, pending));
                }
            };

            match result {
                Some(LocatorAnswer::Ok { snapshot }) => break snapshot,
                Some(LocatorAnswer::Invalid { selector, message }) => {
                    return Err(locator::unparsed(selector.as_deref(), &message));
                }
                Some(LocatorAnswer::Missing) => {
                    pending = Pending::Missing;
                    if !closed_roots_synced {
                        closed_roots_synced = true;
                        let cdp = CdpPage::of(&page.driver);
                        if let (Some(ctx), _, _) = cdp.worlds().main_guard_bundle(cdp.main_frame())
                            && cdp.sync_main_closed_shadow_roots(ctx).await
                        {
                            continue;
                        }
                    }
                }
                Some(LocatorAnswer::Ambiguous { matches }) => {
                    pending = Pending::Ambiguous(matches);
                }
                None => {
                    pending = Pending::Missing;
                }
            }

            if remaining.is_zero() {
                return Err(locator_deadline_error(
                    form,
                    locator_ref,
                    &deadline,
                    pending,
                ));
            }
            tokio::select! {
                biased;
                () = page.clock.sleep(RECHECK.min(remaining)) => {}
                () = &mut expired => {
                    return Err(locator_deadline_error(form, locator_ref, &deadline, pending));
                }
            }
        };

        let masked = page
            .run
            .keys
            .secrets()
            .mask()
            .masks()
            .apply(&snapshot, Scope::Returned)
            .into_owned();
        Ok(AriaSnapshot { snapshot: masked })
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
) -> CallError {
    let target = locator::render(form, locator, None);
    let limit = deadline.limit();
    let elapsed = u64::try_from(deadline.duration().as_millis()).unwrap_or(u64::MAX);
    match pending {
        Pending::Ambiguous(matches) => {
            let matches: Vec<TargetMatch> = matches
                .into_iter()
                .enumerate()
                .map(|(index, element)| TargetMatch {
                    element,
                    locator: locator::render(form, locator, Some(index)),
                })
                .collect();
            let listed = matches
                .iter()
                .map(|found| format!("{} ({})", found.element, found.locator))
                .collect::<Vec<_>>()
                .join(", ");
            CallError::new(
                &TARGET_NOT_UNIQUE,
                format!(
                    "{target} still matched {} elements when `{}` ({} ms, {}) passed: {listed}. Make the locator match one element, or pick one with `nth()`.",
                    matches.len(),
                    limit.key,
                    limit.value,
                    limit.layer.as_str(),
                ),
                &TargetNotUniqueDetails {
                    target,
                    matches,
                    limit: Some(limit.clone()),
                    elapsed,
                },
            )
        }
        Pending::Missing => CallError::new(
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
                waited_for: WaitedFor::TARGET_ATTACHED.to_owned(),
                ended_by: None,
                observed: None,
            },
        ),
    }
}
