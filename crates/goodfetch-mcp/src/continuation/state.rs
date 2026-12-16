//! Internal tracked invocation state, lazy expiry tombstones, and bounded
//! cursor page builder for [`super::ContinuationStore`] (spec #4770, #4834).

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use goodfetch_protocol::catalog::OperationClass;
use goodfetch_protocol::cli::CommandError;
use goodfetch_protocol::jsonrpc::ErrorObject;
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::types::{
    CallerIdentity, CancellationDisclosure, CancellationStateKind, ContinuationItem,
    ContinuationPage, ContinuationStatus, OutcomeReference,
};
use crate::engine::SupervisedCancelHandle;

/// Maximum number of recently-expired owner tombstones retained so the
/// rightful owner receives `continuation_expired` (while other callers still
/// receive `continuation_not_found`).
pub(super) const MAX_EXPIRED_TOMBSTONES: usize = 256;

/// Base per-progress-entry memory overhead accounted against
/// `mcp.continuation.max_retained_bytes`.
pub(super) const PROGRESS_ENTRY_OVERHEAD_BYTES: usize = 48;

/// Base per-invocation memory overhead accounted against
/// `mcp.continuation.max_retained_bytes`.
pub(super) const INVOCATION_BASE_BYTES: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct OwnerBinding {
    pub(super) caller: CallerIdentity,
    pub(super) profile: String,
}

#[derive(Clone, Debug)]
pub(super) struct RetainedEntry {
    pub(super) item: ContinuationItem,
    pub(super) bytes: usize,
}

pub(super) fn screenshot_payload_bytes(screenshot: Option<&(String, String)>) -> usize {
    screenshot.map_or(0, |(data, mime)| data.len().saturating_add(mime.len()))
}

#[derive(Clone, Debug)]
pub(super) enum TerminalState {
    Completed {
        result: Value,
        result_bytes: usize,
        extracted_screenshot: Option<(String, String)>,
        screenshot_bytes: usize,
    },
    Failed(ErrorObject),
    Cancelled(ErrorObject),
    Lost(ErrorObject),
}

pub(super) struct TrackedInvocation {
    pub(super) owner: OwnerBinding,
    pub(super) operation: String,
    pub(super) class: OperationClass,
    pub(super) outcome_reference: Option<OutcomeReference>,
    pub(super) expires_at_ms: u64,
    pub(super) expires_at_rfc3339: String,
    pub(super) execution_deadline_rfc3339: String,
    pub(super) entries: Vec<RetainedEntry>,
    pub(super) next_position: u64,
    pub(super) retained_bytes: usize,
    pub(super) truncated: bool,
    pub(super) terminal: Option<TerminalState>,
    pub(super) cancel_state: CancellationStateKind,
    pub(super) cancel_handle: Option<SupervisedCancelHandle>,
    pub(super) notify: Arc<Notify>,
}

pub(super) struct ExpiredTombstone {
    id: String,
    owner: OwnerBinding,
    expires_at_rfc3339: String,
}

pub(super) struct StoreInner {
    pub(super) entries: BTreeMap<String, TrackedInvocation>,
    pub(super) total_retained_bytes: usize,
    expired_tombstones: VecDeque<ExpiredTombstone>,
}

impl StoreInner {
    pub(super) fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            total_retained_bytes: 0,
            expired_tombstones: VecDeque::new(),
        }
    }

    pub(super) fn evict_expired(&mut self, now_ms: u64) {
        let expired_ids: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, entry)| now_ms >= entry.expires_at_ms)
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired_ids {
            self.evict_one(&id);
        }
    }

    pub(super) fn evict_one(&mut self, id: &str) -> Option<String> {
        let entry = self.entries.remove(id)?;
        self.total_retained_bytes = self
            .total_retained_bytes
            .saturating_sub(entry.retained_bytes);
        entry.notify.notify_waiters();
        let expires_at = entry.expires_at_rfc3339;
        if self.expired_tombstones.len() >= MAX_EXPIRED_TOMBSTONES {
            self.expired_tombstones.pop_front();
        }
        self.expired_tombstones.push_back(ExpiredTombstone {
            id: id.to_owned(),
            owner: entry.owner,
            expires_at_rfc3339: expires_at.clone(),
        });
        Some(expires_at)
    }

    pub(super) fn find_expired_for_owner(&self, id: &str, owner: &OwnerBinding) -> Option<&str> {
        self.expired_tombstones
            .iter()
            .rev()
            .find(|tomb| tomb.id == id && &tomb.owner == owner)
            .map(|tomb| tomb.expires_at_rfc3339.as_str())
    }
}

pub(super) fn build_page(
    continuation_id: &str,
    entry: &TrackedInvocation,
    cursor: u64,
    max_bytes: usize,
) -> ContinuationPage {
    let mut page_truncated = entry.truncated;
    let (items, used_bytes, remaining_entries) =
        collect_progress_items(&entry.entries, cursor, max_bytes, &mut page_truncated);

    let next_cursor = items
        .last()
        .map_or(cursor, |last| last.position.saturating_add(1));

    let (status, result, error, extracted_screenshot, deferred_terminal) = project_terminal(
        entry,
        remaining_entries,
        items.is_empty(),
        used_bytes,
        max_bytes,
        &mut page_truncated,
    );

    let has_more = remaining_entries || deferred_terminal || entry.terminal.is_none();
    let uncertain_effect = match (&entry.terminal, entry.cancel_state) {
        (Some(TerminalState::Lost(_)), _) | (None, CancellationStateKind::CancelRequested) => {
            entry.class == OperationClass::Effect
        }
        _ => false,
    };

    ContinuationPage {
        continuation_id: continuation_id.to_owned(),
        operation: entry.operation.clone(),
        status,
        cursor,
        next_cursor,
        has_more,
        truncated: page_truncated,
        expires_at: entry.expires_at_rfc3339.clone(),
        execution_deadline: entry.execution_deadline_rfc3339.clone(),
        items,
        result,
        error,
        outcome_reference: entry.outcome_reference.clone(),
        cancellation: CancellationDisclosure {
            state: entry.cancel_state,
            uncertain_effect,
        },
        extracted_screenshot,
    }
}

fn collect_progress_items(
    entries: &[RetainedEntry],
    cursor: u64,
    max_bytes: usize,
    page_truncated: &mut bool,
) -> (Vec<ContinuationItem>, usize, bool) {
    let mut items = Vec::new();
    let mut used_bytes: usize = 0;
    let mut remaining_entries = false;

    for retained in entries {
        if retained.item.position < cursor {
            continue;
        }
        if !items.is_empty() && used_bytes.saturating_add(retained.bytes) > max_bytes {
            remaining_entries = true;
            break;
        }
        if items.is_empty() && retained.bytes > max_bytes {
            // Fit one truncated item into the page rather than stalling the cursor.
            let budget = max_bytes
                .saturating_sub(PROGRESS_ENTRY_OVERHEAD_BYTES)
                .max(16);
            let mut clipped = retained.item.clone();
            if clipped.message.len() > budget {
                let mut end = budget;
                while end > 0 && !clipped.message.is_char_boundary(end) {
                    end -= 1;
                }
                clipped.message.truncate(end);
                *page_truncated = true;
            }
            used_bytes = used_bytes.saturating_add(max_bytes);
            items.push(clipped);
            continue;
        }
        used_bytes = used_bytes.saturating_add(retained.bytes);
        items.push(retained.item.clone());
    }

    (items, used_bytes, remaining_entries)
}

type ProjectedTerminal = (
    ContinuationStatus,
    Option<Value>,
    Option<CommandError>,
    Option<(String, String)>,
    bool,
);

fn project_terminal(
    entry: &TrackedInvocation,
    remaining_entries: bool,
    items_empty: bool,
    used_bytes: usize,
    max_bytes: usize,
    page_truncated: &mut bool,
) -> ProjectedTerminal {
    match &entry.terminal {
        None => (ContinuationStatus::Running, None, None, None, false),
        Some(TerminalState::Completed {
            result,
            result_bytes,
            extracted_screenshot,
            screenshot_bytes,
        }) => {
            let terminal_bytes = result_bytes.saturating_add(*screenshot_bytes);
            if remaining_entries {
                (ContinuationStatus::Completed, None, None, None, false)
            } else if used_bytes.saturating_add(terminal_bytes) <= max_bytes {
                (
                    ContinuationStatus::Completed,
                    Some(result.clone()),
                    None,
                    extracted_screenshot.clone(),
                    false,
                )
            } else if !items_empty {
                (ContinuationStatus::Completed, None, None, None, true)
            } else {
                *page_truncated = true;
                if extracted_screenshot.is_some() && *result_bytes <= max_bytes {
                    (
                        ContinuationStatus::Completed,
                        Some(result.clone()),
                        None,
                        None,
                        false,
                    )
                } else {
                    (
                        ContinuationStatus::Completed,
                        Some(json!({
                            "truncated": true,
                            "omitted_bytes": terminal_bytes,
                        })),
                        None,
                        None,
                        false,
                    )
                }
            }
        }
        Some(TerminalState::Failed(err)) => (
            ContinuationStatus::Failed,
            None,
            Some(CommandError::from_rpc(err.clone(), Some(&entry.operation))),
            None,
            false,
        ),
        Some(TerminalState::Cancelled(err)) => (
            ContinuationStatus::Cancelled,
            None,
            Some(CommandError::from_rpc(err.clone(), Some(&entry.operation))),
            None,
            false,
        ),
        Some(TerminalState::Lost(err)) => (
            ContinuationStatus::Lost,
            None,
            Some(CommandError::from_rpc(err.clone(), Some(&entry.operation))),
            None,
            false,
        ),
    }
}
