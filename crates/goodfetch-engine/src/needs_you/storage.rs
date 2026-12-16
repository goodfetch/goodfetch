//! The storage entries of "Needs you" (ADR 0122; pitfall O03), the
//! engine's own sources, which its contribution passes in: each filesystem
//! the Runs write to at the `low` or `critical` storage level, with a
//! folder on it, from the Resource governor's last storage sample; and each
//! Run a storage stop left stopped, from the Run index, which a person may
//! dismiss. An item names no free space, which changes with every write:
//! only its level does. Both read again at each storage sample, when a level changes
//! and when a Run stops at its next safe point, or runs again.

use futures_util::StreamExt as _;
use goodfetch_protocol::needs_you::{NeedsYouItem, RUN_STOPPED_BY_STORAGE, STORAGE_LEVEL};
use goodfetch_protocol::run::{Resource, RunIndexRow, StopReason};
use goodfetch_protocol::storage::StorageLevel;
use serde_json::{Map, Value, json};

use super::{Answering, Changes, NeedsYouSource, Primitives, SourceContext, SourceError};
use crate::clock;

/// Each filesystem at `low` or `critical`, with its folder.
pub fn levels() -> NeedsYouSource {
    NeedsYouSource::new(Levels)
}

/// Each Run a storage stop left stopped.
pub fn runs_stopped() -> NeedsYouSource {
    NeedsYouSource::new(RunsStopped)
}

/// At each storage sample.
fn each_sample(context: &SourceContext) -> Changes {
    Changes::of(context.storage())
}

struct Levels;

impl Primitives for Levels {
    fn dismissable(&self) -> bool {
        false
    }

    fn items<'a>(
        &'a self,
        context: &'a SourceContext,
    ) -> Answering<'a, Result<Vec<NeedsYouItem>, SourceError>> {
        let sample = std::sync::Arc::clone(&context.storage().borrow());
        let since = context.now();
        Box::pin(async move {
            Ok(sample
                .filesystems
                .iter()
                .filter(|filesystem| filesystem.level >= StorageLevel::Low)
                .filter_map(|filesystem| {
                    let folder = filesystem.folders.first()?.display().to_string();
                    let level = filesystem.level.as_str();
                    let summary = match filesystem.level {
                        StorageLevel::Critical => format!(
                            "The filesystem holding {folder} is at the critical storage level. Free space on it; check each Run's status separately for any recorded stop."
                        ),
                        StorageLevel::Low | StorageLevel::Normal => format!(
                            "The filesystem holding {folder} is at the low storage level: its Runs go on but shed what they can. Free space on it."
                        ),
                    };
                    Some(NeedsYouItem {
                        id: format!("{STORAGE_LEVEL}:{folder}"),
                        kind: STORAGE_LEVEL.to_owned(),
                        since,
                        run: None,
                        schedule: None,
                        summary,
                        actions: Vec::new(),
                        details: details(json!({ "level": level, "folder": folder })),
                    })
                })
                .collect())
        })
    }

    fn changes(&self, context: &SourceContext) -> Changes {
        each_sample(context)
    }
}

struct RunsStopped;

impl Primitives for RunsStopped {
    fn dismissable(&self) -> bool {
        true
    }

    fn items<'a>(
        &'a self,
        context: &'a SourceContext,
    ) -> Answering<'a, Result<Vec<NeedsYouItem>, SourceError>> {
        Box::pin(async move {
            let rows = context
                .run_index
                .stopped_by_storage()
                .await
                .map_err(SourceError::new)?;
            Ok(rows.iter().map(stopped).collect())
        })
    }

    fn changes(&self, context: &SourceContext) -> Changes {
        let storage = Some(context.storage());
        let run_index_writes = context.run_index.subscribe_writes();
        Changes(
            futures_util::stream::unfold(
                (storage, run_index_writes),
                |(mut storage, mut run_index_writes)| async move {
                    loop {
                        tokio::select! {
                            changed = async {
                                storage
                                    .as_mut()
                                    .expect("invariant: guarded by `if storage.is_some()`")
                                    .changed()
                                    .await
                            }, if storage.is_some() => {
                                if changed.is_ok() {
                                    return Some(((), (storage, run_index_writes)));
                                }
                                storage = None;
                            }
                            changed = run_index_writes.recv() => {
                                match changed {
                                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                        return Some(((), (storage, run_index_writes)));
                                    }
                                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                        return None;
                                    }
                                }
                            }
                        }
                    }
                },
            )
            .boxed(),
        )
    }
}

/// The item of the Run `row` names, stopped by storage.
fn stopped(row: &RunIndexRow) -> NeedsYouItem {
    let folder = match &row.stop_reason {
        Some(StopReason::Resources {
            resource: Resource::Storage,
            folder,
        }) => folder.clone(),
        _ => None,
    };
    let since = row.ended_at.unwrap_or(row.started_at);
    let run_id = row.run_id.as_str();
    let summary = match &folder {
        Some(folder) => format!(
            "The Run {run_id} stopped: the filesystem holding {folder} filled. Free space on it, then start the Run again with its Run ID to resume it."
        ),
        None => format!(
            "The Run {run_id} stopped: a filesystem it writes to filled. Free space, then start the Run again with its Run ID to resume it."
        ),
    };
    NeedsYouItem {
        id: format!(
            "{RUN_STOPPED_BY_STORAGE}:{run_id}:{}",
            clock::rfc3339(since)
        ),
        kind: RUN_STOPPED_BY_STORAGE.to_owned(),
        since,
        run: Some(row.run_id.clone()),
        schedule: None,
        summary,
        actions: Vec::new(),
        details: details(folder.map_or_else(|| json!({}), |folder| json!({ "folder": folder }))),
    }
}

fn details(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}
