//! Engine storage-folder metric folding and extra sampled-folder resolution
//! (ADR 0122).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::EngineFolders;
use crate::governor::{Filesystem, StorageSample};
use crate::metrics::{FolderStorage, StorageHolds};
use crate::settings::Resolved;

/// A folder a Product crate contributes to the storage metrics under its own
/// `holds` label (ADR 0122), resolved from the engine's settings (such as
/// Foxhound's `warc.folder` under `holds: warc`).
pub type SampledFolderResolver = Arc<dyn Fn(&Resolved) -> Option<PathBuf> + Send + Sync>;

/// Resolves extra sampled folders from `resolved` and returns `Some(folders)`
/// whenever the result differs from `last_configured` (including when cleared
/// to empty), updating `last_configured`.
pub(super) fn resolve_configured_folders(
    resolved: &Resolved,
    resolvers: &[(StorageHolds, SampledFolderResolver)],
    last_configured: &mut Vec<(StorageHolds, PathBuf)>,
) -> Option<Vec<(StorageHolds, PathBuf)>> {
    let configured: Vec<(StorageHolds, PathBuf)> = resolvers
        .iter()
        .filter_map(|(holds, resolve)| Some((*holds, resolve(resolved)?)))
        .collect();
    if configured == *last_configured {
        return None;
    }
    last_configured.clone_from(&configured);
    Some(configured)
}

/// Folds the engine's own folders and any configured or live-Run extra folders
/// into one [`FolderStorage`] series per `holds` label, choosing the worst
/// [`StorageLevel`](goodfetch_protocol::storage::StorageLevel) (and lowest free
/// bytes on a tie) so duplicate `holds` series are never emitted (ADR 0122).
pub(super) fn collect_storage_metrics<'a>(
    folders: &'a EngineFolders,
    extra: impl IntoIterator<Item = (StorageHolds, &'a Path)>,
    sample: &StorageSample,
) -> Vec<FolderStorage> {
    let mut by_holds: BTreeMap<StorageHolds, &Filesystem> = BTreeMap::new();
    let all = folders
        .labelled()
        .into_iter()
        .map(|(holds, folder)| (StorageHolds::from(holds), folder.as_path()))
        .chain(extra);
    for (holds, folder) in all {
        let Some(filesystem) = sample.of(folder) else {
            continue;
        };
        by_holds
            .entry(holds)
            .and_modify(|kept| {
                if filesystem.level > kept.level
                    || (filesystem.level == kept.level && filesystem.free < kept.free)
                {
                    *kept = filesystem;
                }
            })
            .or_insert(filesystem);
    }
    by_holds
        .into_iter()
        .map(|(holds, filesystem)| FolderStorage {
            holds,
            level: filesystem.level,
            free: filesystem.free,
            free_inodes: filesystem.free_inodes,
        })
        .collect()
}
