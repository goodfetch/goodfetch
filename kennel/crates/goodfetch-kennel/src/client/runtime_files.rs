//! The watch on the Daemons' runtime files (ADR 0141): the platform's file
//! notifications, never a poll, report each change that can change which
//! Daemon runs. A Daemon writes its runtime file into its per-major folder
//! by rename when it starts, and removes it when it stops, so the watch
//! covers the folders, not the files: the home, where per-major folders
//! appear, and each per-major folder, without their subfolders.
//!
//! Exception (ADR 0141, #2080): when the Goodfetch home does not exist
//! (before any Product has made it, or after it is removed), no watch can be
//! set on it, so the Client checks whether the folder exists on a slow timer
//! every 30 s until it does. Once the home exists, the watch is set, the
//! Client looks for a Daemon at once, and the timer stops: from then on only
//! file notifications make it look. If the home exists but the platform
//! cannot watch it, it is watched once it can be, at the Client's next look.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use notify::event::ModifyKind;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::mpsc;

use crate::home::{
    FolderIdentity, Home, canonical, folder_exists, folder_identity, major_folders,
    names_a_daemons_file,
};
use crate::tasks::Tasks;

/// The watch, and the changes it reported that the Client has not looked
/// at yet.
#[derive(Debug)]
pub(super) struct RuntimeFiles {
    state: WatchState,
    changed: mpsc::Sender<()>,
    /// One pending change is enough: the look that follows sees them all.
    pending: mpsc::Receiver<()>,
}

/// Whether the platform watches the Goodfetch home, and why not when it
/// does not.
#[derive(Debug)]
enum WatchState {
    /// No watch yet, or the home existed and the platform could not watch
    /// it.
    Unwatched,
    /// The home folder does not exist yet, so the Client checks whether it
    /// exists on the slow timer until it does.
    Missing,
    /// The platform watches the home and its per-major folders.
    Watching(Watch),
}

impl RuntimeFiles {
    /// No watch yet: [`RuntimeFiles::rewatch`] starts it.
    pub(super) fn new() -> Self {
        let (changed, pending) = mpsc::channel(1);
        Self {
            state: WatchState::Unwatched,
            changed,
            pending,
        }
    }

    /// Whether the last [`RuntimeFiles::rewatch`] found the Goodfetch home
    /// folder missing.
    pub(super) fn is_missing(&self) -> bool {
        matches!(self.state, WatchState::Missing)
    }

    /// Forgets the changes reported so far and watches every per-major
    /// folder of `home`, before the Client looks: the look sees every
    /// change made before it, and the watch reports every change after.
    ///
    /// # Cancel safety
    /// Not cancel safe: dropping the future loses the watch, which the
    /// next call starts again.
    pub(super) async fn rewatch(&mut self, tasks: &Tasks, home: &Home) {
        while self.pending.try_recv().is_ok() {}
        let watch = match std::mem::replace(&mut self.state, WatchState::Unwatched) {
            WatchState::Watching(watch) => Some(watch),
            WatchState::Unwatched | WatchState::Missing => None,
        };
        let home = home.path().to_owned();
        let changed = self.changed.clone();
        self.state = tasks
            .blocking(move || Watch::of_every_major(watch, &home, changed))
            .await;
    }

    /// Waits for the next change.
    ///
    /// # Cancel safety
    /// Cancel safe: a change is kept until a call takes it.
    pub(super) async fn changed(&mut self) {
        // This holds a sender, so the channel never closes.
        let _ = self.pending.recv().await;
    }
}

/// The platform's watch and the folders it covers.
#[derive(Debug)]
struct Watch {
    watcher: RecommendedWatcher,
    /// The watched home folder's canonical path.
    home: PathBuf,
    /// The watched home folder's identity when the watch was set.
    home_identity: FolderIdentity,
    /// Signaled when the watch reports that the home folder itself was
    /// removed or renamed (or on a watch error), so the next rewatch builds
    /// a fresh watch even if a folder reappears with the same identity.
    home_gone: mpsc::Receiver<()>,
    /// The per-major folders watched, by their canonical paths and folder
    /// identities.
    folders: BTreeMap<PathBuf, FolderIdentity>,
}

impl Watch {
    /// `watch`, or a new one of `home`, extended to its per-major folders
    /// and rid of those gone: [`WatchState::Missing`] when the home folder
    /// does not exist, or [`WatchState::Unwatched`] when the home exists
    /// and the platform cannot watch it. Blocks.
    fn of_every_major(watch: Option<Self>, home: &Path, changed: mpsc::Sender<()>) -> WatchState {
        // FSEvents names changed files by their canonical path (`/private/var`
        // for `/var` on macOS), and a non-recursive watch keeps only the
        // events of a folder as named, so every folder is watched by its
        // canonical path.
        let home = canonical(home);
        let Some(identity) = folder_identity(&home) else {
            return WatchState::Missing;
        };
        let reusable = watch.and_then(|mut watch| {
            let still_live = watch.home == home
                && watch.home_identity == identity
                && matches!(
                    watch.home_gone.try_recv(),
                    Err(mpsc::error::TryRecvError::Empty)
                );
            still_live.then_some(watch)
        });
        let mut watch = if let Some(watch) = reusable {
            watch
        } else {
            match Self::of_home(&home, identity, changed) {
                Ok(watch) => watch,
                Err(error) => {
                    if !folder_exists(&home) {
                        return WatchState::Missing;
                    }
                    tracing::warn!(%error, "the Daemon's runtime file is not watched, so a Daemon that starts is reached only after \"Start Daemon\"");
                    return WatchState::Unwatched;
                }
            }
        };
        let present: BTreeMap<PathBuf, FolderIdentity> = major_folders(&home)
            .into_iter()
            .filter_map(|(_, folder)| Some((folder.clone(), folder_identity(&folder)?)))
            .collect();
        for (gone, old_identity) in &watch.folders {
            if present.get(gone) == Some(old_identity) {
                continue;
            }
            // The platform may already have dropped the watch of a folder
            // that is gone.
            let _ = watch.watcher.unwatch(gone);
        }
        watch
            .folders
            .retain(|folder, old_identity| present.get(folder) == Some(old_identity));
        for (folder, folder_id) in present {
            if watch.folders.contains_key(&folder) {
                continue;
            }
            match watch.watcher.watch(&folder, RecursiveMode::NonRecursive) {
                Ok(()) => {
                    watch.folders.insert(folder, folder_id);
                }
                Err(error) => {
                    tracing::warn!(%error, folder = %folder.display(), "a per-major folder is not watched");
                }
            }
        }
        WatchState::Watching(watch)
    }

    /// A watch of `home` alone, which reports to `changed`.
    fn of_home(
        home: &Path,
        home_identity: FolderIdentity,
        changed: mpsc::Sender<()>,
    ) -> notify::Result<Self> {
        let watched_home = home.to_path_buf();
        let (home_gone_tx, home_gone) = mpsc::channel(1);
        let mut watcher =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                // A failed or overflowed watch may have missed a change, so it
                // counts as one.
                let (concerns_a_daemon, home_removed_or_renamed) = match event {
                    Err(_) => (true, true),
                    Ok(event) => {
                        let home_changed =
                            matches!(
                                event.kind,
                                EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
                            ) && event.paths.iter().any(|path| path == &watched_home);
                        let daemon_changed = home_changed
                            || event.need_rescan()
                            || event
                                .paths
                                .iter()
                                .any(|path| path.file_name().is_some_and(names_a_daemons_file));
                        (daemon_changed, home_changed)
                    }
                };
                if home_removed_or_renamed {
                    // Signal before waking `changed` so the following rewatch
                    // observes the dead home watch.
                    let _ = home_gone_tx.try_send(());
                }
                if concerns_a_daemon {
                    // Full: a change is already pending.
                    let _ = changed.try_send(());
                }
            })?;
        watcher.watch(home, RecursiveMode::NonRecursive)?;
        Ok(Self {
            watcher,
            home: home.to_path_buf(),
            home_identity,
            home_gone,
            folders: BTreeMap::new(),
        })
    }
}
