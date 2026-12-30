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
use crate::aria_snapshot::{self, AmbiguousMatch, LocatorAnswer, LocatorReply, PageAnswer};
use crate::cdp::{CdpPage, SyncMode, SyncResult};
use crate::errors::Call;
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

/// Synchronizes closed author shadow roots for `page.aria_snapshot`,
/// optionally resetting the guard world's singleton shadow observer right
/// before `DOM.getDocument(pierce: true)` so subsequent static snapshots do
/// not re-probe, retrying once on `ContextGone`, and failing closed on any
/// remaining guard-world or sync error.
async fn sync_page_aria_closed_roots(
    cdp: &CdpPage,
    mode: SyncMode,
    reset_observer: bool,
) -> Result<bool, CallError> {
    let call = Call::Action {
        operation: PAGE_ARIA_SNAPSHOT.name,
    };
    for attempt in 0..2 {
        let ctx = match cdp.main_guard_world().await {
            Ok(ctx) => ctx,
            Err(not_taken) if not_taken.context_gone() && attempt == 0 => continue,
            Err(not_taken) => return Err(cdp.raised(&call, &not_taken).await),
        };
        let synced = if reset_observer {
            cdp.sync_main_closed_shadow_roots_reset_observer(ctx, mode)
                .await
        } else {
            cdp.sync_main_closed_shadow_roots(ctx, mode).await
        };
        if synced.failed_sync() {
            if synced.context_gone() && attempt == 0 {
                cdp.worlds().forget_main_guard(cdp.main_frame(), ctx);
                continue;
            }
            return Err(CallError::protocol(
                ProtocolFailure::InternalError,
                format!(
                    "closed shadow-root synchronization failed during `{}`",
                    PAGE_ARIA_SNAPSHOT.name
                ),
            ));
        }
        return Ok(synced.present() || attempt > 0);
    }
    unreachable!("invariant: loop always returns within two attempts")
}

/// Resyncs closed author shadow roots after `page.aria_snapshot` observes
/// `dom_mutated` on a closed-shadow or dirtied document, draining the guard
/// world's shadow observer right before `AfterMiss` `DOM.getDocument(pierce: true)`
/// and failing closed if the refreshed snapshot returns `Ok(None)`.
async fn refresh_page_aria_closed_roots(
    cdp: &CdpPage,
    reading: &crate::page_reads::Reads,
    argument: &aria_snapshot::PageArgument,
    tree: aria_snapshot::AriaNode,
) -> Result<aria_snapshot::AriaNode, CallError> {
    cdp.note_dom_mutation(None);
    let needs_refresh = sync_page_aria_closed_roots(cdp, SyncMode::AfterMiss, true).await?;
    if !needs_refresh {
        return Ok(tree);
    }
    let PageAnswer::Ok {
        tree: refreshed, ..
    } = reading
        .in_page_typed::<_, PageAnswer>(
            aria_snapshot::PAGE_SCRIPT,
            argument,
            PAGE_ARIA_SNAPSHOT.name,
        )
        .await?
        .ok_or_else(|| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                format!(
                    "The page's document went, or `{}` threw, while refreshing closed shadow roots.",
                    PAGE_ARIA_SNAPSHOT.name
                ),
            )
        })?;
    Ok(refreshed)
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
        let cdp = CdpPage::of(&page.driver);
        let reading = page.life.call(read_event, page.owner.reads()).await?;
        // Spec #4662: keep unprobed normal documents at zero closed-shadow CDP
        // overhead (`C2.commands == 1`, `examples/counts.rs` `(0, 0, 0)`), while
        // syncing closed author shadow roots into the guard world whenever they
        // are known on this document or dirtied by a main-world script /
        // `DOM.shadowRootPushed`.
        if cdp.main_closed_roots_cached_present() || cdp.main_closed_roots_dirty() {
            page.life
                .call(
                    read_event,
                    sync_page_aria_closed_roots(&cdp, SyncMode::Cached, false),
                )
                .await?;
        }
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
        let PageAnswer::Ok {
            mut tree,
            dom_mutated,
        } = answer.ok_or_else(|| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                format!(
                    "The page's document went, or `{}` threw, twice in a row.",
                    PAGE_ARIA_SNAPSHOT.name
                ),
            )
        })?;
        if dom_mutated && (cdp.main_closed_roots_cached_present() || cdp.main_closed_roots_dirty())
        {
            tree = page
                .life
                .call(
                    read_event,
                    refresh_page_aria_closed_roots(&cdp, &reading, &argument, tree),
                )
                .await?;
        }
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

/// Outcome of one `locator.aria_snapshot` probe (main-frame or frame-scoped).
enum LocatorProbe {
    Tree(aria_snapshot::AriaNode),
    Missing,
    Ambiguous(Vec<AmbiguousMatch>),
    AmbiguousFormatted(Vec<String>),
    Retry,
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
                    probe_main_locator_once(
                        page,
                        reading,
                        script,
                        argument,
                        !locator::is_pure_xpath(locator_ref),
                        do_sync,
                        sync_mode,
                    )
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
            LocatorProbe::Retry => {
                sync_closed_roots = true;
                sync_mode = SyncMode::AfterMiss;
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
/// shadow roots first when `sync_closed` and either `do_sync` is set or the
/// main document is not cleanly cached as closed-root-free (dirty, positively
/// cached, or unprobed), and rechecking on any observed DOM/shadow mutation,
/// context replacement, or sync failure without adding extra CDP commands on
/// static documents (ADR 0121).
async fn probe_main_locator_once(
    page: &crate::sessions::OpenPage,
    reading: &crate::page_reads::Reads,
    script: &str,
    argument: &serde_json::Value,
    sync_closed: bool,
    do_sync: bool,
    sync_mode: SyncMode,
) -> Result<LocatorProbe, CallError> {
    let cdp = CdpPage::of(&page.driver);
    let need_sync = sync_closed && (do_sync || !cdp.main_closed_roots_cached_none());
    let (pre_ctx, pre_sync) = if need_sync {
        let Ok(ctx) = cdp.main_guard_world().await else {
            return Ok(LocatorProbe::Retry);
        };
        let effective_mode = if do_sync { sync_mode } else { SyncMode::Cached };
        (
            Some(ctx),
            cdp.sync_main_closed_shadow_roots_result(ctx, effective_mode)
                .await,
        )
    } else {
        (
            cdp.worlds().main_guard_bundle(cdp.main_frame()).0,
            SyncResult::unprobed(cdp.closed_shadow_epoch(None)),
        )
    };
    let Some(mut reply) = reading
        .in_page_typed::<_, LocatorReply>(script, argument, LOCATOR_ARIA_SNAPSHOT.name)
        .await?
    else {
        return Ok(LocatorProbe::Missing);
    };
    if !sync_closed || matches!(reply.answer, LocatorAnswer::Invalid { .. }) {
        if reply.dom_mutated {
            cdp.invalidate_closed_shadow_roots(None);
        }
        return decode_locator_answer(Some(reply.answer));
    }
    let ctx_changed = cdp.worlds().main_guard_bundle(cdp.main_frame()).0 != pre_ctx;
    let mutated_since = ctx_changed
        || pre_sync.failed_sync()
        || reply.dom_mutated
        || pre_sync.epoch != cdp.closed_shadow_epoch(None);
    if mutated_since {
        cdp.note_dom_mutation(None);
        let Ok(ctx) = cdp.main_guard_world().await else {
            return Ok(LocatorProbe::Retry);
        };
        let recheck = cdp
            .sync_main_closed_shadow_roots_result(ctx, SyncMode::AfterMiss)
            .await;
        if recheck.failed_sync() {
            return Ok(LocatorProbe::Retry);
        }
        if recheck.present() {
            let Some(rechecked) = reading
                .in_page_typed::<_, LocatorReply>(script, argument, LOCATOR_ARIA_SNAPSHOT.name)
                .await?
            else {
                return Ok(LocatorProbe::Retry);
            };
            if matches!(rechecked.answer, LocatorAnswer::Ok { .. })
                && (rechecked.dom_mutated || recheck.epoch != cdp.closed_shadow_epoch(None))
            {
                cdp.note_dom_mutation(None);
                return Ok(LocatorProbe::Retry);
            }
            reply = rechecked;
        }
    }
    decode_locator_answer(Some(reply.answer))
}

enum FrameResolution {
    Target(crate::cdp::ChildFrameTarget),
    Done(LocatorProbe),
}

async fn resolve_aria_locator_frame(
    cdp: &CdpPage,
    reading: &crate::page_reads::Reads,
    locator_ref: LocatorRef<'_>,
    test_id_attribute: &str,
    sync_mode: crate::cdp::SyncMode,
) -> Result<FrameResolution, CallError> {
    let frames = match crate::guard::frames::resolve(
        cdp,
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
            return Ok(FrameResolution::Done(LocatorProbe::AmbiguousFormatted(
                matches,
            )));
        }
        crate::guard::frames::FrameTargets::Empty(_) => {
            return Ok(FrameResolution::Done(LocatorProbe::Missing));
        }
        crate::guard::frames::FrameTargets::Frames(frames) => frames,
    };

    if frames.len() == 1 {
        return Ok(FrameResolution::Target(frames[0].clone()));
    }
    let matched = crate::guard::frames::matching_frames(
        cdp,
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
        return Ok(FrameResolution::Done(LocatorProbe::Missing));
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
        return Ok(FrameResolution::Done(LocatorProbe::AmbiguousFormatted(
            descriptions,
        )));
    }
    Ok(FrameResolution::Target(
        matched
            .into_iter()
            .next()
            .expect("invariant: total == 1 implies one matching frame")
            .0,
    ))
}

/// Resolves `locator_ref.frames` strictly and runs `locator_script` inside the
/// matched child frame (syncing closed author shadow roots in that frame
/// before checking and on DOM/shadow mutation or sync failure), never falling
/// back to the main frame.
async fn probe_frame_locator_once(
    page: &crate::sessions::OpenPage,
    reading: &crate::page_reads::Reads,
    script: &str,
    argument: &serde_json::Value,
    locator_ref: LocatorRef<'_>,
    sync_mode: crate::cdp::SyncMode,
) -> Result<LocatorProbe, CallError> {
    let cdp = CdpPage::of(&page.driver);
    let target = match resolve_aria_locator_frame(
        &cdp,
        reading,
        locator_ref,
        page.test_id_attribute.as_ref(),
        sync_mode,
    )
    .await?
    {
        FrameResolution::Target(target) => target,
        FrameResolution::Done(probe) => return Ok(probe),
    };

    let sync_closed = !locator::is_pure_xpath(locator_ref);
    let (pre_ctx, pre_sync) = if sync_closed {
        let Ok(ctx) = cdp
            .guard_world_on((&target.session, &target.frame_id))
            .await
        else {
            return Ok(LocatorProbe::Retry);
        };
        (
            Some(ctx),
            cdp.sync_frame_closed_shadow_roots(&target.session, &target.frame_id, ctx, sync_mode)
                .await,
        )
    } else {
        (
            None,
            SyncResult::unprobed(cdp.closed_shadow_epoch(Some(&target.session))),
        )
    };
    let Some((frame_ctx, mut reply)) = reading
        .in_target_frame_typed::<_, LocatorReply>(
            (&target.session, &target.frame_id),
            script,
            argument,
            LOCATOR_ARIA_SNAPSHOT.name,
        )
        .await?
    else {
        return Ok(LocatorProbe::Missing);
    };
    if !sync_closed || matches!(reply.answer, LocatorAnswer::Invalid { .. }) {
        if reply.dom_mutated {
            cdp.invalidate_closed_shadow_roots(Some(&target.session));
        }
        return decode_locator_answer(Some(reply.answer));
    }
    let ctx_changed = pre_ctx.is_some_and(|ctx| frame_ctx != ctx);
    let mutated_since = ctx_changed
        || pre_sync.failed_sync()
        || reply.dom_mutated
        || pre_sync.epoch != cdp.closed_shadow_epoch(Some(&target.session));
    if mutated_since {
        cdp.note_dom_mutation(Some(&target.session));
        let recheck = cdp
            .sync_frame_closed_shadow_roots(
                &target.session,
                &target.frame_id,
                frame_ctx,
                SyncMode::AfterMiss,
            )
            .await;
        if recheck.failed_sync() {
            return Ok(LocatorProbe::Retry);
        }
        if recheck.present() {
            let Some((_, rechecked)) = reading
                .in_target_frame_typed::<_, LocatorReply>(
                    (&target.session, &target.frame_id),
                    script,
                    argument,
                    LOCATOR_ARIA_SNAPSHOT.name,
                )
                .await?
            else {
                return Ok(LocatorProbe::Retry);
            };
            if matches!(rechecked.answer, LocatorAnswer::Ok { .. })
                && (rechecked.dom_mutated
                    || recheck.epoch != cdp.closed_shadow_epoch(Some(&target.session)))
            {
                cdp.note_dom_mutation(Some(&target.session));
                return Ok(LocatorProbe::Retry);
            }
            reply = rechecked;
        }
    }

    decode_locator_answer(Some(reply.answer))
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

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::cdp::driver::replay;
    use crate::live_run::played_page;
    use crate::page_reads::Reads;

    fn cdp_error(command: &Value, message: &str) -> Value {
        json!({
            "id": command["id"],
            "sessionId": replay::SESSION,
            "error": { "code": -32000, "message": message }
        })
    }

    async fn drive_with<F, T, H>(
        played: &mut replay::Played,
        connection: &mut crate::live_run::Served,
        work: F,
        mut handle: H,
    ) -> T
    where
        F: std::future::Future<Output = T>,
        H: FnMut(&Value) -> Value,
    {
        tokio::pin!(work);
        loop {
            tokio::select! {
                biased;
                out = &mut work => return out,
                () = &mut *connection => panic!("scripted page connection ended early"),
                cmd = played.command() => {
                    let reply = handle(&cmd);
                    played.send(&[reply]).await;
                }
            }
        }
    }

    /// R6-B3 regression: `sync_page_aria_closed_roots` must fail closed (never
    /// return `Ok(false)`) when `main_guard_world()` fails with a protocol
    /// error or repeated `ContextGone`.
    #[rstest::rstest]
    #[case::context_gone_twice("Cannot find context with specified id", 2)]
    #[case::protocol_error("Internal frame creation error", 1)]
    fn sync_page_aria_closed_roots_fails_closed_when_guard_world_fails(
        #[case] err_msg: &str,
        #[case] expected_attempts: usize,
    ) {
        let runtime = goodfetch_test_support::runtime();
        runtime.block_on(async {
            let (driver, mut played, mut connection) = played_page();
            let cdp = CdpPage::of(&driver);
            let mut world_attempts = 0usize;
            let res = drive_with(
                &mut played,
                &mut connection,
                sync_page_aria_closed_roots(&cdp, SyncMode::Cached, false),
                |cmd| {
                    assert_eq!(cmd["method"].as_str(), Some("Page.createIsolatedWorld"));
                    world_attempts += 1;
                    cdp_error(cmd, err_msg)
                },
            )
            .await;
            assert!(
                res.is_err(),
                "main_guard_world failure ({err_msg}) must fail closed, not Ok(false): {res:?}"
            );
            assert_eq!(world_attempts, expected_attempts);
            drop((cdp, driver, played));
            connection.await;
        });
    }

    /// R6-B3 regression: `refresh_page_aria_closed_roots` must reset the guard
    /// world's singleton `shadowObserver` right before `DOM.getDocument(pierce: true)`
    /// (working without `GUARD_BUNDLE`) and fail closed when the refreshed
    /// `PAGE_SCRIPT` read returns `Ok(None)` instead of returning stale `tree`.
    #[test]
    fn refresh_page_aria_closed_roots_resets_observer_and_fails_closed_on_none() {
        let runtime = goodfetch_test_support::runtime();
        runtime.block_on(async {
            let (driver, mut played, mut connection) = played_page();
            let cdp = CdpPage::of(&driver);
            let reading = Reads::of(cdp.clone());
            let argument = aria_snapshot::page_argument(false);
            let stale = aria_snapshot::AriaNode {
                role: "fragment".to_owned(),
                name: "stale".to_owned(),
                ..aria_snapshot::AriaNode::default()
            };
            let mut trace: Vec<&'static str> = Vec::new();
            let mut next_ctx = 10i64;
            let res = drive_with(
                &mut played,
                &mut connection,
                refresh_page_aria_closed_roots(&cdp, &reading, &argument, stale),
                |cmd| match cmd["method"].as_str().unwrap_or_default() {
                    "Page.createIsolatedWorld" => {
                        next_ctx += 1;
                        trace.push("createWorld");
                        replay::answer(cmd, json!({ "executionContextId": next_ctx }))
                    }
                    "DOM.getDocument" => {
                        trace.push("getDocument");
                        replay::answer(
                            cmd,
                            json!({
                                "root": {
                                    "nodeId": 1,
                                    "backendNodeId": 1,
                                    "nodeType": 9,
                                    "nodeName": "#document",
                                    "localName": "",
                                    "nodeValue": "",
                                    "children": [{
                                        "nodeId": 2,
                                        "backendNodeId": 10,
                                        "nodeType": 1,
                                        "nodeName": "DIV",
                                        "localName": "div",
                                        "nodeValue": "",
                                        "shadowRoots": [{
                                            "nodeId": 3,
                                            "backendNodeId": 101,
                                            "nodeType": 11,
                                            "nodeName": "#document-fragment",
                                            "localName": "",
                                            "nodeValue": "",
                                            "shadowRootType": "closed"
                                        }]
                                    }]
                                }
                            }),
                        )
                    }
                    "DOM.resolveNode" => {
                        trace.push("resolveNode");
                        replay::answer(
                            cmd,
                            json!({ "object": { "type": "object", "objectId": "closed-101" } }),
                        )
                    }
                    "Runtime.releaseObjectGroup" => replay::answer(cmd, json!({})),
                    "Runtime.callFunctionOn" => {
                        let func = cmd["params"]["functionDeclaration"]
                            .as_str()
                            .unwrap_or_default();
                        if func.contains("goodfetch.guard.shadowObserver") {
                            trace.push("resetObserver");
                            replay::answer(cmd, json!({ "result": { "type": "undefined" } }))
                        } else if cmd["params"].get("objectId").is_some()
                            && func.contains("goodfetch.guard.closedRoots")
                        {
                            trace.push("register");
                            replay::answer(cmd, json!({ "result": { "type": "undefined" } }))
                        } else {
                            // Refreshed PAGE_SCRIPT read returns `undefined` -> Ok(None).
                            trace.push("pageScript");
                            replay::answer(cmd, json!({ "result": { "type": "undefined" } }))
                        }
                    }
                    other => panic!("unexpected CDP method: {other}"),
                },
            )
            .await;

            let Err(err) = res else {
                panic!("refreshed PAGE_SCRIPT Ok(None) must fail closed, not return stale tree");
            };
            assert_eq!(err.code(), "internal_error", "{err:?}");
            let reset_pos = trace
                .iter()
                .position(|&s| s == "resetObserver")
                .expect("shadowObserver reset must run");
            let doc_pos = trace
                .iter()
                .position(|&s| s == "getDocument")
                .expect("DOM.getDocument must run");
            assert_eq!(
                reset_pos + 1,
                doc_pos,
                "shadowObserver reset must immediately precede DOM.getDocument: {trace:?}"
            );
            assert!(
                trace.contains(&"pageScript"),
                "refreshed PAGE_SCRIPT must run after resync: {trace:?}"
            );

            drop((reading, cdp, driver, played));
            connection.await;
        });
    }
}
