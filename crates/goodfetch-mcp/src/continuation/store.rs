//! Bounded in-memory [`ContinuationStore`] state machine (ADRs 0038, 0060,
//! 0148; spec #4770, issue 4834).

use std::collections::btree_map::Entry;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::catalog::OperationClass;
use goodfetch_protocol::jsonrpc::ErrorObject;
use goodfetch_protocol::mcp::{ContinuationCapacityLimit, ContinuationUnsupportedReason};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::errors::{
    capacity_exceeded_error, expired_error, format_rfc3339_utc_ms, generate_continuation_id,
    invalid_params_error, not_found_error, owner_lost_error, read_cancelled_error,
    resolve_execution_bound, unsupported_error,
};
use super::state::{
    INVOCATION_BASE_BYTES, OwnerBinding, PROGRESS_ENTRY_OVERHEAD_BYTES, RetainedEntry, StoreInner,
    TerminalState, TrackedInvocation, build_page, screenshot_payload_bytes,
};
use super::types::{
    AdmissionRequest, AdmittedContinuation, CallerIdentity, CancellationStateKind,
    ContinuationCancelParams, ContinuationClock, ContinuationConfig, ContinuationItem,
    ContinuationLimits, ContinuationPage, ContinuationPolicy, ContinuationReadParams,
    InitialWaitOutcome, OutcomeReference,
};
use crate::engine::{ProgressUpdate, SupervisedCancelHandle};
use crate::projection::extract_and_strip_screenshot;
use crate::sync::Mutex;

/// Bounded in-memory store for continued MCP calls (ADRs 0038, 0060, 0148).
///
/// Uses [`crate::sync::Mutex`] for short synchronous state transitions and
/// always drops the lock before any `.await`.
pub(crate) struct ContinuationStore {
    limits: ContinuationLimits,
    clock: ContinuationClock,
    inner: Mutex<StoreInner>,
}

impl fmt::Debug for ContinuationStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ContinuationStore")
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

impl ContinuationStore {
    /// Creates a new continuation store with the configured limits and clock.
    #[must_use]
    pub(crate) fn new(config: ContinuationConfig) -> Self {
        Self {
            limits: config.limits,
            clock: config.clock,
            inner: Mutex::new(StoreInner::new()),
        }
    }

    /// Returns the configured limits.
    #[must_use]
    pub(crate) const fn limits(&self) -> ContinuationLimits {
        self.limits
    }

    /// Returns the injected continuation clock.
    #[must_use]
    pub(crate) fn clock(&self) -> &ContinuationClock {
        &self.clock
    }

    /// Runs every pre-invocation admission check and reserves capacity
    /// atomically BEFORE any engine message is sent (AC 4).
    ///
    /// # Errors
    ///
    /// Returns `continuation_unsupported` or `continuation_capacity_exceeded`
    /// without starting any engine work.
    pub(crate) fn admit(
        &self,
        req: &AdmissionRequest<'_>,
    ) -> Result<AdmittedContinuation, ErrorObject> {
        let limits = self.limits.validate()?;
        let execution_bound = validate_admission_bounds(req, limits)?;

        let now_ms = self.clock.now_ms();
        let execution_deadline_ms = now_ms.saturating_add(execution_bound.duration_ms());
        let expires_at_ms = now_ms.saturating_add(limits.retention_ms);
        let execution_deadline_rfc3339 = format_rfc3339_utc_ms(execution_deadline_ms);
        let expires_at_rfc3339 = format_rfc3339_utc_ms(expires_at_ms);

        let continuation_id = generate_continuation_id()?;
        let outcome_reference = req
            .arguments
            .get("run_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|run_id| OutcomeReference::RunId {
                run_id: run_id.to_owned(),
            });

        let mut inner = self.inner.lock();
        inner.evict_expired(now_ms);
        reserve_capacity(&inner, limits)?;

        let initial_bytes = INVOCATION_BASE_BYTES.min(limits.max_retained_bytes);
        inner.total_retained_bytes = inner.total_retained_bytes.saturating_add(initial_bytes);
        inner.entries.insert(
            continuation_id.clone(),
            TrackedInvocation {
                owner: OwnerBinding {
                    caller: req.caller.clone(),
                    profile: req.profile.to_owned(),
                },
                operation: req.operation.to_owned(),
                class: req.class,
                outcome_reference,
                expires_at_ms,
                expires_at_rfc3339: expires_at_rfc3339.clone(),
                execution_deadline_rfc3339,
                entries: Vec::new(),
                next_position: 0,
                retained_bytes: initial_bytes,
                truncated: false,
                terminal: None,
                cancel_state: CancellationStateKind::None,
                cancel_handle: None,
                notify: Arc::new(Notify::new()),
            },
        );
        drop(inner);

        Ok(AdmittedContinuation {
            continuation_id,
            expires_at: expires_at_rfc3339,
            expires_at_ms,
            wait_ms: req.request.wait_ms,
            max_bytes: req.request.max_bytes,
        })
    }

    /// Removes a reserved continuation when engine dispatch failed synchronously
    /// before starting work (e.g. `connection_overloaded`).
    pub(crate) fn release_undispatched(&self, continuation_id: &str) {
        let mut inner = self.inner.lock();
        if let Some(entry) = inner.entries.remove(continuation_id) {
            inner.total_retained_bytes = inner
                .total_retained_bytes
                .saturating_sub(entry.retained_bytes);
            entry.notify.notify_waiters();
        }
    }

    /// Attaches the engine invocation's cancellation handle right after
    /// `EngineLink::start_supervised_call` succeeds.
    pub(crate) fn attach_cancel_handle(
        &self,
        continuation_id: &str,
        handle: SupervisedCancelHandle,
    ) {
        let mut inner = self.inner.lock();
        if let Some(entry) = inner.entries.get_mut(continuation_id) {
            entry.cancel_handle = Some(handle);
        }
    }

    /// Appends one progress update to a running continuation, setting
    /// `truncated: true` if `mcp.continuation.max_retained_bytes` is reached.
    pub(crate) fn record_progress(&self, continuation_id: &str, update: ProgressUpdate) {
        let Ok(limits) = self.limits.validate() else {
            return;
        };
        let notify = {
            let mut guard = self.inner.lock();
            let inner = &mut *guard;
            let Some(entry) = inner.entries.get_mut(continuation_id) else {
                return;
            };
            if entry.terminal.is_some() {
                return;
            }
            let entry_bytes = update
                .message
                .len()
                .saturating_add(PROGRESS_ENTRY_OVERHEAD_BYTES);
            if inner.total_retained_bytes.saturating_add(entry_bytes) <= limits.max_retained_bytes {
                let position = entry.next_position;
                entry.next_position = entry.next_position.saturating_add(1);
                entry.retained_bytes = entry.retained_bytes.saturating_add(entry_bytes);
                inner.total_retained_bytes = inner.total_retained_bytes.saturating_add(entry_bytes);
                entry.entries.push(RetainedEntry {
                    item: ContinuationItem {
                        position,
                        kind: "progress",
                        progress: update.progress,
                        total: update.total,
                        message: update.message,
                    },
                    bytes: entry_bytes,
                });
            } else {
                entry.truncated = true;
            }
            Arc::clone(&entry.notify)
        };
        notify.notify_waiters();
    }

    /// Records successful completion for a tracked continuation.
    ///
    /// Strips any raw base64 screenshot payload into an out-of-band tuple for
    /// `ContentBlock::image`, enforces `max_retained_bytes` with explicit
    /// `truncated: true`, and resolves cancel-vs-delivery races accurately.
    pub(crate) fn finish_success(&self, continuation_id: &str, mut value: Value) {
        let max_retained_bytes = self
            .limits
            .validate()
            .map_or(usize::MAX, |l| l.max_retained_bytes);
        let extracted_screenshot = extract_and_strip_screenshot(&mut value);
        let payload_bytes = serde_json::to_vec(&value).map_or(0, |v| v.len());
        let screenshot_bytes = screenshot_payload_bytes(extracted_screenshot.as_ref());
        let total_bytes = payload_bytes.saturating_add(screenshot_bytes);

        let notify = {
            let mut guard = self.inner.lock();
            let inner = &mut *guard;
            let Some(entry) = inner.entries.get_mut(continuation_id) else {
                return;
            };
            if entry.terminal.is_some() {
                return;
            }
            let (
                stored_value,
                stored_result_bytes,
                stored_screenshot,
                stored_screenshot_bytes,
                charged_bytes,
            ) = if inner.total_retained_bytes.saturating_add(total_bytes) <= max_retained_bytes {
                (
                    value,
                    payload_bytes,
                    extracted_screenshot,
                    screenshot_bytes,
                    total_bytes,
                )
            } else {
                entry.truncated = true;
                if extracted_screenshot.is_some()
                    && inner.total_retained_bytes.saturating_add(payload_bytes)
                        <= max_retained_bytes
                {
                    (value, payload_bytes, None, 0, payload_bytes)
                } else {
                    let summary = json!({
                        "truncated": true,
                        "omitted_bytes": total_bytes,
                    });
                    let summary_bytes = serde_json::to_vec(&summary).map_or(0, |v| v.len());
                    (
                        summary,
                        summary_bytes,
                        None,
                        0,
                        summary_bytes
                            .min(max_retained_bytes.saturating_sub(inner.total_retained_bytes)),
                    )
                }
            };
            entry.retained_bytes = entry.retained_bytes.saturating_add(charged_bytes);
            inner.total_retained_bytes = inner.total_retained_bytes.saturating_add(charged_bytes);
            if entry.cancel_state == CancellationStateKind::CancelRequested {
                entry.cancel_state = CancellationStateKind::CompletedBeforeCancel;
            }
            entry.terminal = Some(TerminalState::Completed {
                result: stored_value,
                result_bytes: stored_result_bytes,
                extracted_screenshot: stored_screenshot,
                screenshot_bytes: stored_screenshot_bytes,
            });
            Arc::clone(&entry.notify)
        };
        notify.notify_waiters();
    }

    /// Records a terminal engine error (`call_cancelled`, `engine_panicked`,
    /// `deadline_exceeded`, `connection_lost`, or operation failure).
    ///
    /// Terminal errors are ALWAYS recorded in their dedicated slot even when
    /// buffered progress was truncated (`truncated == true`).
    pub(crate) fn finish_error(&self, continuation_id: &str, error: ErrorObject) {
        let notify = {
            let mut guard = self.inner.lock();
            let inner = &mut *guard;
            let Some(entry) = inner.entries.get_mut(continuation_id) else {
                return;
            };
            if entry.terminal.is_some() {
                return;
            }
            if error.data.code == "call_cancelled" {
                entry.cancel_state = CancellationStateKind::ConfirmedCancelled;
                entry.terminal = Some(TerminalState::Cancelled(error));
            } else if error.data.code == "connection_lost" {
                let lost = owner_lost_error(
                    entry.class == OperationClass::Effect,
                    "The engine connection closed before confirming the continued call's outcome.",
                );
                entry.terminal = Some(TerminalState::Lost(lost));
            } else {
                entry.terminal = Some(TerminalState::Failed(error));
            }
            Arc::clone(&entry.notify)
        };
        notify.notify_waiters();
    }

    /// Marks a tracked invocation as `lost` when its supervising task panics
    /// or its owner disappears before completion was confirmed (never replays!).
    pub(crate) fn finish_owner_lost(&self, continuation_id: &str, reason: &str) {
        let notify = {
            let Some(mut guard) = self.inner.lock_on_drop() else {
                return;
            };
            let inner = &mut *guard;
            let Some(entry) = inner.entries.get_mut(continuation_id) else {
                return;
            };
            if entry.terminal.is_some() {
                return;
            }
            let lost = owner_lost_error(entry.class == OperationClass::Effect, reason);
            entry.terminal = Some(TerminalState::Lost(lost));
            Arc::clone(&entry.notify)
        };
        notify.notify_waiters();
    }

    /// Marks every still-running continuation in this store as `lost` (used on
    /// session disconnect or shutdown without replaying or restarting calls).
    pub(crate) fn mark_all_running_lost(&self, reason: &str) {
        let waiters: Vec<Arc<Notify>> = {
            let Some(mut inner) = self.inner.lock_on_drop() else {
                return;
            };
            let mut to_wake = Vec::new();
            for entry in inner.entries.values_mut() {
                if entry.terminal.is_none() {
                    let lost = owner_lost_error(entry.class == OperationClass::Effect, reason);
                    entry.terminal = Some(TerminalState::Lost(lost));
                    to_wake.push(Arc::clone(&entry.notify));
                }
            }
            to_wake
        };
        for notify in waiters {
            notify.notify_waiters();
        }
    }

    /// Waits up to `admitted.wait_ms` for the initial call to finish or emit
    /// progress, returning either the finished result (removing the entry so
    /// fast calls retain nothing unless needed) or a bounded partial
    /// [`ContinuationPage`].
    ///
    /// Cancelling `wait_ct` stops the initial wait without cancelling the
    /// underlying invocation.
    ///
    /// # Errors
    ///
    /// Returns `continuation_read_cancelled`, `continuation_expired`,
    /// `continuation_not_found`, or `continuation_unsupported`.
    ///
    /// # Cancel safety
    ///
    /// Safe to cancel. Dropping this future stops waiting for initial
    /// completion without cancelling the underlying engine invocation or
    /// removing the tracked continuation; no lock is held across `.await`.
    pub(crate) async fn wait_initial(
        &self,
        caller: &CallerIdentity,
        profile: &str,
        admitted: &AdmittedContinuation,
        wait_ct: CancellationToken,
    ) -> Result<InitialWaitOutcome, ErrorObject> {
        let initial_wait_ms = {
            let inner = self.inner.lock();
            let now_ms = self.clock.now_ms();
            inner
                .entries
                .get(&admitted.continuation_id)
                .filter(|entry| entry.terminal.is_none())
                .map_or(0, |entry| {
                    admitted
                        .wait_ms
                        .min(entry.expires_at_ms.saturating_sub(now_ms))
                })
        };
        if initial_wait_ms > 0 {
            let start_ms = self.clock.now_ms();
            let sleep = tokio::time::sleep(Duration::from_millis(initial_wait_ms));
            tokio::pin!(sleep);
            loop {
                let notify = {
                    let inner = self.inner.lock();
                    let Some(entry) = inner.entries.get(&admitted.continuation_id) else {
                        break;
                    };
                    if entry.terminal.is_some() {
                        break;
                    }
                    Arc::clone(&entry.notify)
                };
                let notified = notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                // Re-check terminal after enabling notification to avoid lost wakeup.
                {
                    let inner = self.inner.lock();
                    if inner
                        .entries
                        .get(&admitted.continuation_id)
                        .is_none_or(|e| e.terminal.is_some())
                    {
                        break;
                    }
                }
                tokio::select! {
                    biased;
                    () = wait_ct.cancelled() => {
                        return Err(read_cancelled_error(
                            &admitted.continuation_id,
                            &admitted.expires_at,
                        ));
                    }
                    () = &mut notified => {
                        if self.clock.now_ms().saturating_sub(start_ms) >= initial_wait_ms {
                            break;
                        }
                    }
                    () = &mut sleep => {
                        break;
                    }
                }
            }
        }

        if let Some(outcome) = self.take_completed_immediately(admitted) {
            return Ok(outcome);
        }

        let page = self
            .read(
                caller,
                profile,
                &ContinuationReadParams {
                    continuation_id: admitted.continuation_id.clone(),
                    cursor: 0,
                    wait_ms: 0,
                    max_bytes: admitted.max_bytes,
                },
                wait_ct,
            )
            .await?;
        Ok(InitialWaitOutcome::Continued(Box::new(page)))
    }

    /// Removes and returns a synchronously completed call if it has no
    /// progress items, no truncation, and fits within `effective_max_bytes`.
    fn take_completed_immediately(
        &self,
        admitted: &AdmittedContinuation,
    ) -> Option<InitialWaitOutcome> {
        let effective_max_bytes = self.limits.validate().ok().map(|limits| {
            admitted
                .max_bytes
                .unwrap_or(limits.max_read_bytes)
                .min(limits.max_read_bytes)
        })?;
        let mut inner = self.inner.lock();
        let Entry::Occupied(occupied) = inner.entries.entry(admitted.continuation_id.clone())
        else {
            return None;
        };
        let entry = occupied.get();
        let fits_read_budget = matches!(
            &entry.terminal,
            Some(TerminalState::Completed {
                result_bytes,
                screenshot_bytes,
                ..
            }) if result_bytes.saturating_add(*screenshot_bytes) <= effective_max_bytes
        );
        if entry.truncated || !entry.entries.is_empty() || !fits_read_budget {
            return None;
        }
        let removed = occupied.remove();
        inner.total_retained_bytes = inner
            .total_retained_bytes
            .saturating_sub(removed.retained_bytes);
        if let Some(TerminalState::Completed {
            result,
            extracted_screenshot,
            ..
        }) = removed.terminal
        {
            return Some(InitialWaitOutcome::CompletedImmediately {
                result,
                extracted_screenshot,
            });
        }
        None
    }

    /// Reads progress and/or terminal output starting at `params.cursor`
    /// (idempotent on cursor repeat; never extends `expires_at` or cancels the
    /// underlying call when `read_ct` cancels).
    ///
    /// # Errors
    ///
    /// Returns `continuation_not_found`, `continuation_expired`,
    /// `continuation_read_cancelled`, `continuation_unsupported`, or
    /// `invalid_params` when `params.cursor` is beyond the current position.
    ///
    /// # Cancel safety
    ///
    /// Safe to cancel. Dropping this future stops waiting for new progress or
    /// completion without mutating cursor state, extending `expires_at`, or
    /// cancelling the underlying engine invocation; a subsequent `read` with
    /// the same `cursor` is idempotent.
    pub(crate) async fn read(
        &self,
        caller: &CallerIdentity,
        profile: &str,
        params: &ContinuationReadParams,
        read_ct: CancellationToken,
    ) -> Result<ContinuationPage, ErrorObject> {
        let limits = self.limits.validate()?;
        let effective_max_bytes = validate_read_request(caller, params, limits)?;
        let owner = OwnerBinding {
            caller: caller.clone(),
            profile: profile.to_owned(),
        };

        let mut already_waited = false;
        loop {
            let wait_plan = {
                let mut inner = self.inner.lock();
                let now_ms = self.clock.now_ms();
                let entry = owned_entry_mut(&mut inner, &params.continuation_id, &owner, now_ms)?;
                if params.cursor > entry.next_position {
                    return Err(invalid_params_error(
                        format!(
                            "`cursor` ({}) exceeds the current continuation position ({}).",
                            params.cursor, entry.next_position
                        ),
                        format!(
                            "Pass `cursor` <= {} (for example `0` or the previous `next_cursor`).",
                            entry.next_position
                        ),
                    ));
                }

                let has_items = entry
                    .entries
                    .iter()
                    .any(|e| e.item.position >= params.cursor);
                if has_items || entry.terminal.is_some() || params.wait_ms == 0 || already_waited {
                    return Ok(build_page(
                        &params.continuation_id,
                        entry,
                        params.cursor,
                        effective_max_bytes,
                    ));
                }

                let capped_wait = params
                    .wait_ms
                    .min(entry.expires_at_ms.saturating_sub(now_ms));
                (
                    Arc::clone(&entry.notify),
                    capped_wait,
                    entry.expires_at_rfc3339.clone(),
                )
            };

            let (notify, capped_wait_ms, expires_at_rfc3339) = wait_plan;
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if self.read_has_update(&params.continuation_id, params.cursor) {
                already_waited = true;
                continue;
            }
            if read_ct.is_cancelled() {
                return Err(read_cancelled_error(
                    &params.continuation_id,
                    &expires_at_rfc3339,
                ));
            }

            tokio::select! {
                biased;
                () = read_ct.cancelled() => {
                    return Err(read_cancelled_error(
                        &params.continuation_id,
                        &expires_at_rfc3339,
                    ));
                }
                () = &mut notified => already_waited = true,
                () = tokio::time::sleep(Duration::from_millis(capped_wait_ms)) => {
                    already_waited = true;
                }
            }
        }
    }

    fn read_has_update(&self, continuation_id: &str, cursor: u64) -> bool {
        let inner = self.inner.lock();
        inner.entries.get(continuation_id).is_none_or(|entry| {
            entry.terminal.is_some() || entry.entries.iter().any(|e| e.item.position >= cursor)
        })
    }

    /// Explicitly cancels the underlying engine invocation bound to
    /// `params.continuation_id`, distinguishing confirmed `call_cancelled`,
    /// `completed_before_cancel`, and unconfirmed `cancel_requested` (with
    /// `uncertain_effect: true` for `Effect` operations).
    ///
    /// # Errors
    ///
    /// Returns `continuation_not_found`, `continuation_expired`, or
    /// `continuation_unsupported`.
    ///
    /// # Cancel safety
    ///
    /// Partially cancel-safe: once `cancel` transitions the entry to
    /// `cancel_requested` and dispatches `$/cancel`, dropping this future stops
    /// waiting for engine confirmation without undoing the cancel request; a
    /// subsequent `read` or `cancel` observes the resulting confirmed
    /// cancellation or `completed_before_cancel` state.
    pub(crate) async fn cancel(
        &self,
        caller: &CallerIdentity,
        profile: &str,
        params: &ContinuationCancelParams,
        wait_ct: CancellationToken,
    ) -> Result<ContinuationPage, ErrorObject> {
        let limits = self.limits.validate()?;
        validate_cancel_request(caller, params, limits)?;

        let owner = OwnerBinding {
            caller: caller.clone(),
            profile: profile.to_owned(),
        };

        let (cancel_handle, notify, capped_wait_ms) = {
            let mut inner = self.inner.lock();
            let now_ms = self.clock.now_ms();
            let entry = owned_entry_mut(&mut inner, &params.continuation_id, &owner, now_ms)?;
            if entry.terminal.is_some() {
                if matches!(entry.terminal, Some(TerminalState::Completed { .. }))
                    && entry.cancel_state == CancellationStateKind::None
                {
                    entry.cancel_state = CancellationStateKind::CompletedBeforeCancel;
                }
                return Ok(build_page(
                    &params.continuation_id,
                    entry,
                    entry.next_position,
                    limits.max_read_bytes,
                ));
            }

            entry.cancel_state = CancellationStateKind::CancelRequested;
            let capped_wait = params
                .wait_ms
                .min(entry.expires_at_ms.saturating_sub(now_ms));
            (
                entry.cancel_handle.clone(),
                Arc::clone(&entry.notify),
                capped_wait,
            )
        };

        if let Some(handle) = cancel_handle {
            handle.request_cancel();
        }
        if capped_wait_ms > 0 {
            self.wait_for_terminal(&params.continuation_id, &notify, capped_wait_ms, wait_ct)
                .await;
        }

        let mut inner = self.inner.lock();
        let now_ms = self.clock.now_ms();
        let entry = owned_entry_mut(&mut inner, &params.continuation_id, &owner, now_ms)?;
        Ok(build_page(
            &params.continuation_id,
            entry,
            entry.next_position,
            limits.max_read_bytes,
        ))
    }

    async fn wait_for_terminal(
        &self,
        continuation_id: &str,
        notify: &Notify,
        capped_wait_ms: u64,
        wait_ct: CancellationToken,
    ) {
        let start_ms = self.clock.now_ms();
        let sleep = tokio::time::sleep(Duration::from_millis(capped_wait_ms));
        tokio::pin!(sleep);
        loop {
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let inner = self.inner.lock();
                if inner
                    .entries
                    .get(continuation_id)
                    .is_none_or(|e| e.terminal.is_some())
                {
                    break;
                }
            }
            tokio::select! {
                biased;
                () = wait_ct.cancelled() => break,
                () = &mut notified => {
                    if self.clock.now_ms().saturating_sub(start_ms) >= capped_wait_ms {
                        break;
                    }
                }
                () = &mut sleep => break,
            }
        }
    }
}

fn owned_entry_mut<'a>(
    inner: &'a mut StoreInner,
    continuation_id: &str,
    owner: &OwnerBinding,
    now_ms: u64,
) -> Result<&'a mut TrackedInvocation, ErrorObject> {
    inner.evict_expired(now_ms);
    if !inner.entries.contains_key(continuation_id) {
        if let Some(expires_at) = inner.find_expired_for_owner(continuation_id, owner) {
            return Err(expired_error(expires_at));
        }
        return Err(not_found_error());
    }
    let expires_at_if_expired = {
        let entry = &inner.entries[continuation_id];
        if entry.owner != *owner {
            return Err(not_found_error());
        }
        (now_ms >= entry.expires_at_ms).then(|| entry.expires_at_rfc3339.clone())
    };
    if let Some(expires_at) = expires_at_if_expired {
        inner.evict_one(continuation_id);
        return Err(expired_error(&expires_at));
    }
    Ok(inner
        .entries
        .get_mut(continuation_id)
        .expect("invariant: checked entry exists"))
}

fn validate_admission_bounds(
    req: &AdmissionRequest<'_>,
    limits: super::types::ValidatedContinuationLimits,
) -> Result<super::types::ExecutionBound, ErrorObject> {
    let timeout_setting = match req.policy {
        ContinuationPolicy::BoundedOperation { timeout_setting } => timeout_setting,
        ContinuationPolicy::SuppressUseRunId => {
            return Err(unsupported_error(
                ContinuationUnsupportedReason::UseRunId,
                format!(
                    "`{}` already yields or operates on a usable Run ID, so MCP call continuation is suppressed.",
                    req.operation
                ),
                "Call this tool without `continuation` and track progress or results with its `run_id` (or Recipe/Preset retrieval)."
                    .to_owned(),
            ));
        }
        ContinuationPolicy::Ineligible => {
            return Err(unsupported_error(
                ContinuationUnsupportedReason::OperationNotEligible,
                format!(
                    "`{}` is not opted in to MCP call continuation.",
                    req.operation
                ),
                "Call this tool without `continuation` for an ordinary invocation.".to_owned(),
            ));
        }
    };

    if !req.caller.is_isolated() {
        return Err(unsupported_error(
            ContinuationUnsupportedReason::TransportNotIsolated,
            "MCP call continuation is refused on transports or authentication modes that cannot isolate independent callers."
                .to_owned(),
            "Use stdio, stateful Streamable HTTP (`Mcp-Session-Id`), or `2026-07-28` stateless Streamable HTTP with an OAuth 2.1 bearer token carrying a non-empty `sub` claim."
                .to_owned(),
        ));
    }

    if req.request.wait_ms > limits.max_wait_ms {
        return Err(unsupported_error(
            ContinuationUnsupportedReason::InvalidBound,
            format!(
                "Requested `continuation.wait_ms` ({}) exceeds `mcp.continuation.max_wait_ms` ({}).",
                req.request.wait_ms, limits.max_wait_ms
            ),
            format!("Pass `wait_ms` <= {}.", limits.max_wait_ms),
        ));
    }
    if let Some(max_bytes) = req.request.max_bytes
        && max_bytes > limits.max_read_bytes
    {
        return Err(unsupported_error(
            ContinuationUnsupportedReason::InvalidBound,
            format!(
                "Requested `continuation.max_bytes` ({max_bytes}) exceeds `mcp.continuation.max_read_bytes` ({}).",
                limits.max_read_bytes
            ),
            format!("Pass `max_bytes` <= {}.", limits.max_read_bytes),
        ));
    }

    let execution_bound = resolve_execution_bound(
        req.arguments,
        timeout_setting,
        req.resolved_engine_timeout_ms,
    )?;

    // Must leave positive retrieval time AFTER the latest permitted completion!
    if limits.retention_ms <= execution_bound.duration_ms() {
        return Err(unsupported_error(
            ContinuationUnsupportedReason::InsufficientRetentionWindow,
            format!(
                "`mcp.continuation.retention_ms` ({} ms) leaves no retrieval margin after the call's execution bound ({} ms).",
                limits.retention_ms,
                execution_bound.duration_ms()
            ),
            "Give the call a shorter finite `timeout` or raise `mcp.continuation.retention_ms` above the execution bound."
                .to_owned(),
        ));
    }
    Ok(execution_bound)
}

fn reserve_capacity(
    inner: &StoreInner,
    limits: super::types::ValidatedContinuationLimits,
) -> Result<(), ErrorObject> {
    if inner.entries.len() >= limits.max_concurrent_calls {
        return Err(capacity_exceeded_error(
            ContinuationCapacityLimit::MaxConcurrentCalls,
            limits.max_concurrent_calls_u64,
            format!(
                "Active continued calls reached `mcp.continuation.max_concurrent_calls` ({}).",
                limits.max_concurrent_calls_u64
            ),
            "Wait for active continued calls to expire or cancel unused handles, or raise `mcp.continuation.max_concurrent_calls`."
                .to_owned(),
        ));
    }
    let initial_bytes = INVOCATION_BASE_BYTES.min(limits.max_retained_bytes);
    if inner.total_retained_bytes.saturating_add(initial_bytes) > limits.max_retained_bytes {
        return Err(capacity_exceeded_error(
            ContinuationCapacityLimit::MaxRetainedBytes,
            limits.max_retained_bytes_u64,
            format!(
                "Retained continuation bytes ({}) would exceed `mcp.continuation.max_retained_bytes` ({}).",
                inner.total_retained_bytes, limits.max_retained_bytes_u64
            ),
            "Wait for earlier continued calls to expire or raise `mcp.continuation.max_retained_bytes`."
                .to_owned(),
        ));
    }
    Ok(())
}

fn validate_read_request(
    caller: &CallerIdentity,
    params: &ContinuationReadParams,
    limits: super::types::ValidatedContinuationLimits,
) -> Result<usize, ErrorObject> {
    if !caller.is_isolated() {
        return Err(unsupported_error(
            ContinuationUnsupportedReason::TransportNotIsolated,
            "MCP call continuation reads are refused on transports unable to separate callers."
                .to_owned(),
            "Use an isolated transport and verified caller identity.".to_owned(),
        ));
    }
    if params.wait_ms > limits.max_wait_ms {
        return Err(unsupported_error(
            ContinuationUnsupportedReason::InvalidBound,
            format!(
                "Requested `wait_ms` ({}) exceeds `mcp.continuation.max_wait_ms` ({}).",
                params.wait_ms, limits.max_wait_ms
            ),
            format!("Pass `wait_ms` <= {}.", limits.max_wait_ms),
        ));
    }
    if let Some(max_bytes) = params.max_bytes
        && max_bytes > limits.max_read_bytes
    {
        return Err(unsupported_error(
            ContinuationUnsupportedReason::InvalidBound,
            format!(
                "Requested `max_bytes` ({max_bytes}) exceeds `mcp.continuation.max_read_bytes` ({}).",
                limits.max_read_bytes
            ),
            format!("Pass `max_bytes` <= {}.", limits.max_read_bytes),
        ));
    }
    Ok(params
        .max_bytes
        .unwrap_or(limits.max_read_bytes)
        .min(limits.max_read_bytes))
}

fn validate_cancel_request(
    caller: &CallerIdentity,
    params: &ContinuationCancelParams,
    limits: super::types::ValidatedContinuationLimits,
) -> Result<(), ErrorObject> {
    if !caller.is_isolated() {
        return Err(unsupported_error(
            ContinuationUnsupportedReason::TransportNotIsolated,
            "MCP call continuation cancellation is refused on transports unable to separate callers."
                .to_owned(),
            "Use an isolated transport and verified caller identity.".to_owned(),
        ));
    }
    if params.wait_ms > limits.max_wait_ms {
        return Err(unsupported_error(
            ContinuationUnsupportedReason::InvalidBound,
            format!(
                "Requested `wait_ms` ({}) exceeds `mcp.continuation.max_wait_ms` ({}).",
                params.wait_ms, limits.max_wait_ms
            ),
            format!("Pass `wait_ms` <= {}.", limits.max_wait_ms),
        ));
    }
    Ok(())
}
