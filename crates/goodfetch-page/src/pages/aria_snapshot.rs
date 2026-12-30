//! Handlers for `page.aria_snapshot` and `locator.aria_snapshot` (ADRs 0091,
//! 0121 and 0140, #2464).
//!
//! Each snapshot runs as one synchronous engine read in the guard's isolated
//! world through [`crate::page_reads::Reads::in_page_typed`] (or
//! [`crate::page_reads::Reads::in_target_frame_typed`] for frame locators),
//! never scrolling the page and returning raw strings that Rust masks through
//! the Run's [`goodfetch_engine::mask::Masks`] (`Scope::Returned`) before
//! whitespace normalization and YAML 1.2 rendering. On `locator.aria_snapshot`,
//! closed author shadow roots in the target frame are synced into the guard's
//! isolated world so both closed-root subtrees and cross-boundary strictness
//! (`target_not_unique`) work accurately, waiting up to `timeout.action` for a
//! unique match (raising `target_not_unique` on persistent ambiguity or
//! `deadline_exceeded` when absent).

use std::time::Duration;

use goodfetch_engine::mask::{Masks, Scope};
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
    AmbiguousFormatted(Vec<String>),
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
        let read_event = PageEvent::read(context.acts_for_model());
        let reading = page.life.call(read_event, page.owner.reads()).await?;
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
        let masks = page.run.keys.secrets().mask().masks();
        let mut snapshot = aria_snapshot::render(&tree, masks, params.depth);
        let typed = page.driver.typed_secret_names();
        if !typed.is_empty() {
            let refs: Vec<&str> = typed.iter().map(String::as_str).collect();
            if let std::borrow::Cow::Owned(masked) = masks.apply_typed(&snapshot, &refs) {
                snapshot = masked;
            }
        }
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
        let read_event = PageEvent::read(context.acts_for_model());
        let reading = page.life.call(read_event, page.owner.reads()).await?;
        let argument = aria_snapshot::locator_argument(
            locator_ref,
            &page.test_id_attribute,
            params.boxes.unwrap_or(false),
        );
        let masks = page.run.keys.secrets().mask().masks();
        let error_ctx = LocatorErrorCtx {
            form,
            locator_ref,
            deadline: &deadline,
            masks,
        };
        let tree =
            poll_locator_tree(&page, &reading, read_event, &argument, remaining, error_ctx).await?;
        let mut snapshot = aria_snapshot::render(&tree, masks, params.depth);
        let typed = page.driver.typed_secret_names();
        if !typed.is_empty() {
            let refs: Vec<&str> = typed.iter().map(String::as_str).collect();
            if let std::borrow::Cow::Owned(masked) = masks.apply_typed(&snapshot, &refs) {
                snapshot = masked;
            }
        }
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

/// Outcome of one `locator.aria_snapshot` probe (main-frame or frame-scoped).
enum LocatorProbe {
    Tree(aria_snapshot::AriaNode),
    Missing,
    Ambiguous(Vec<AmbiguousMatch>),
    AmbiguousFormatted(Vec<String>),
}

/// Polls `locator_script` (main frame or resolved frame chain) until the
/// locator matches a unique element or the unpaused action deadline expires.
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
        let do_sync = sync_closed_roots;
        sync_closed_roots = false;
        let probed = tokio::select! {
            biased;
            res = page.life.call(read_event, async {
                if locator_ref.frames.is_empty() {
                    probe_main_locator_once(page, reading, script, argument, do_sync, sync_mode)
                        .await
                } else {
                    Box::pin(probe_frame_locator_once(
                        page,
                        reading,
                        script,
                        argument,
                        locator_ref,
                        sync_mode,
                    ))
                    .await
                }
            }) => res?,
            () = &mut expired => {
                return Err(locator_deadline_error(form, locator_ref, deadline, pending, masks));
            }
        };

        match probed {
            LocatorProbe::Tree(tree) => return Ok(tree),
            LocatorProbe::Missing => {
                pending = Pending::Missing;
                sync_closed_roots = true;
                sync_mode = crate::cdp::SyncMode::AfterMiss;
            }
            LocatorProbe::Ambiguous(matches) => {
                pending = Pending::Ambiguous(matches);
            }
            LocatorProbe::AmbiguousFormatted(matches) => {
                pending = Pending::AmbiguousFormatted(matches);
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

/// Runs one main-frame `locator.aria_snapshot` probe, syncing closed author
/// shadow roots first when `sync_closed_roots` is set.
async fn probe_main_locator_once(
    page: &crate::sessions::OpenPage,
    reading: &crate::page_reads::Reads,
    script: &str,
    argument: &serde_json::Value,
    sync_closed_roots: bool,
    sync_mode: crate::cdp::SyncMode,
) -> Result<LocatorProbe, CallError> {
    if sync_closed_roots {
        let cdp = CdpPage::of(&page.driver);
        if let Ok(ctx) = cdp.main_guard_world().await {
            let _ = cdp.sync_main_closed_shadow_roots(ctx, sync_mode).await;
        }
    }
    let answer = reading
        .in_page_typed::<_, LocatorAnswer>(script, argument, LOCATOR_ARIA_SNAPSHOT.name)
        .await?;
    decode_locator_answer(answer)
}

/// Resolves `locator_ref.frames` strictly and runs `locator_script` inside the
/// matched child frame (syncing closed author shadow roots in that frame on a
/// miss), never falling back to the main frame.
async fn probe_frame_locator_once(
    page: &crate::sessions::OpenPage,
    reading: &crate::page_reads::Reads,
    script: &str,
    argument: &serde_json::Value,
    locator_ref: LocatorRef<'_>,
    sync_mode: crate::cdp::SyncMode,
) -> Result<LocatorProbe, CallError> {
    let cdp = CdpPage::of(&page.driver);
    let test_id_attribute = page.test_id_attribute.as_ref();
    let frames = match crate::guard::frames::resolve(
        &cdp,
        reading,
        locator_ref.frames,
        test_id_attribute,
        LOCATOR_ARIA_SNAPSHOT.name,
        true,
        sync_mode,
    )
    .await?
    {
        crate::guard::frames::FrameTargets::Invalid { selector, message } => {
            return Err(locator::unparsed(selector.as_deref(), &message));
        }
        crate::guard::frames::FrameTargets::Ambiguous(matches) => {
            return Ok(LocatorProbe::AmbiguousFormatted(matches));
        }
        crate::guard::frames::FrameTargets::Empty(_) => return Ok(LocatorProbe::Missing),
        crate::guard::frames::FrameTargets::Frames(frames) => frames,
    };

    let target = if frames.len() == 1 {
        frames[0].clone()
    } else {
        let matched = crate::guard::frames::matching_frames(
            &cdp,
            reading,
            &frames,
            locator_ref,
            test_id_attribute,
            LOCATOR_ARIA_SNAPSHOT.name,
            sync_mode,
        )
        .await?;
        let total: u64 = matched.iter().map(|(_, count)| *count).sum();
        if total == 0 {
            return Ok(LocatorProbe::Missing);
        }
        if total > 1 {
            let matching_list: Vec<_> = matched.into_iter().map(|(frame, _)| frame).collect();
            let descriptions = crate::guard::frames::describe_across(
                reading,
                &matching_list,
                locator_ref,
                test_id_attribute,
                LOCATOR_ARIA_SNAPSHOT.name,
            )
            .await?;
            return Ok(LocatorProbe::AmbiguousFormatted(descriptions));
        }
        matched
            .into_iter()
            .next()
            .expect("invariant: total == 1 implies one matching frame")
            .0
    };

    let mut answer = reading
        .in_target_frame_typed::<_, LocatorAnswer>(
            (&target.session, &target.frame_id),
            script,
            argument,
            LOCATOR_ARIA_SNAPSHOT.name,
        )
        .await?;
    if let Some((ctx, LocatorAnswer::Missing)) = answer
        && cdp
            .sync_closed_shadow_roots(&target.session, ctx, sync_mode)
            .await
    {
        answer = reading
            .in_target_frame_typed::<_, LocatorAnswer>(
                (&target.session, &target.frame_id),
                script,
                argument,
                LOCATOR_ARIA_SNAPSHOT.name,
            )
            .await?;
    }

    decode_locator_answer(answer.map(|(_, value)| value))
}

fn decode_locator_answer(answer: Option<LocatorAnswer>) -> Result<LocatorProbe, CallError> {
    match answer {
        Some(LocatorAnswer::Ok { tree }) => Ok(LocatorProbe::Tree(tree)),
        Some(LocatorAnswer::Invalid { selector, message }) => {
            Err(locator::unparsed(selector.as_deref(), &message))
        }
        Some(LocatorAnswer::Ambiguous { matches }) => Ok(LocatorProbe::Ambiguous(matches)),
        Some(LocatorAnswer::Missing) | None => Ok(LocatorProbe::Missing),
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
        Pending::AmbiguousFormatted(matches) => {
            let masked = matches
                .into_iter()
                .map(|entry| masks.apply(&entry, Scope::Returned).into_owned())
                .collect();
            crate::guard::target_not_unique_at_deadline(
                form,
                locator,
                masked,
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
