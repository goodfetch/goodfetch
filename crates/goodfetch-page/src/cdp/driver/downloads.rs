//! Browser-level download capture for a browser's contexts (ADRs 0085, 0116
//! and 0140): routes `Browser.downloadWillBegin` and `Browser.downloadProgress`
//! from the browser's root event loop to the owning Run's [`RunFiles`] ledger
//! and owning page's `page.on("download")` listeners, staging bytes under
//! `<run_folder>/downloads/staging/<guid>` before verifying and moving them
//! into content-addressed `files/<sha256>`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Duration;

use goodfetch_cdp::generated::browser;
use goodfetch_engine::run_files::RunFiles;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_protocol::download::DownloadId;
use goodfetch_protocol::page::PageId;
use goodfetch_protocol::run::RunId;
use tokio::sync::{mpsc, watch};

use crate::sync::Mutex;

/// Maximum resolved `guid -> DownloadId` entries retained in memory for
/// correlating `Page.downloadWillBegin` (`Arrived::Download`) with
/// `Browser.downloadWillBegin`.
const RESOLVED_GUID_CAP: usize = 128;

/// Maximum subframe -> main-frame routing entries retained in memory per
/// browser (`STYLE.md` bounded collection rule).
const SUBFRAME_CAP: usize = 4096;

/// Bounded wait when correlating `Arrived::Download` (`Page.downloadWillBegin`)
/// with `Browser.downloadWillBegin` on the root connection.
const RESOLVE_WAIT: Duration = Duration::from_secs(5);

/// Per-Session download retention handle passed into [`super::SessionDriver`]
/// and registered per browser context while the Session is open.
#[derive(Clone)]
pub(crate) struct SessionDownloads {
    /// The owning Run's files ledger and staging/retention store.
    pub(crate) run_files: RunFiles,
    /// The owning Run's ID.
    pub(crate) run_id: RunId,
    /// The owning Run's task identity (spawns per-download tasks on the Run's
    /// owner rather than a page's child token so downloads survive page close).
    pub(crate) tasks: RunIdentity,
    /// `<run_folder>/downloads/staging`, where Chromium writes `<guid>`.
    pub(crate) staging_dir: PathBuf,
}

/// Callback invoked when a download begins on a registered page frame so the
/// page records `download_started` and emits `page.download` to armed
/// `page.on("download")` listeners (0 encodes when no listener is armed).
pub(crate) type DownloadEmit = Arc<dyn Fn(DownloadId, String, String) + Send + Sync>;

/// Per-page registration for routing `Browser.downloadWillBegin` by `frameId`.
#[derive(Clone)]
pub(crate) struct PageDownloadBinding {
    /// Live `PageId` cell (tracks Spare-page reuse).
    pub(crate) page_id: watch::Receiver<PageId>,
    /// The browser context owning this page.
    pub(crate) context: browser::BrowserContextID,
    /// Emits `page.download` to armed listeners and marks `download_started`.
    pub(crate) emit: DownloadEmit,
}

/// Terminal progress event forwarded to one download's Run-owned task.
pub(super) enum DownloadTerminal {
    Completed { file_path: Option<String> },
    Canceled,
}

/// Browser-wide download router held on [`super::BrowserState`].
#[derive(Default)]
pub(super) struct BrowserDownloads {
    inner: Mutex<Inner>,
}

impl std::fmt::Debug for BrowserDownloads {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserDownloads").finish_non_exhaustive()
    }
}

#[derive(Default)]
struct Inner {
    contexts: BTreeMap<browser::BrowserContextID, SessionDownloads>,
    /// Contexts whose `Browser.setDownloadBehavior` is temporarily overridden
    /// by an active Lent page (`page.lend()`, #806), so `LentDownloads` owns
    /// their `Browser.downloadWillBegin` events until restoration completes.
    suppressed_contexts: BTreeSet<browser::BrowserContextID>,
    pages: BTreeMap<String, PageDownloadBinding>,
    subframes: BTreeMap<String, String>,
    subframe_order: VecDeque<String>,
    in_flight: BTreeMap<String, mpsc::Sender<DownloadTerminal>>,
    guid_waiters: BTreeMap<String, watch::Sender<Option<DownloadId>>>,
    guid_order: VecDeque<String>,
}

impl Inner {
    fn guid_sender(&mut self, guid: &str) -> watch::Sender<Option<DownloadId>> {
        if let Some(existing) = self.guid_waiters.get(guid) {
            return existing.clone();
        }
        let (tx, _) = watch::channel(None);
        self.guid_waiters.insert(guid.to_owned(), tx.clone());
        self.guid_order.push_back(guid.to_owned());
        self.evict_settled_guids();
        tx
    }

    /// Evicts settled (non-in-flight) `guid_waiters` in FIFO order until the
    /// settled set is within [`RESOLVED_GUID_CAP`], keeping in-flight GUIDs in
    /// `guid_order` so they are evicted promptly once they complete.
    fn evict_settled_guids(&mut self) {
        let mut deferred = 0;
        while self.guid_waiters.len() > RESOLVED_GUID_CAP && deferred < self.guid_order.len() {
            let Some(oldest) = self.guid_order.pop_front() else {
                break;
            };
            if self.in_flight.contains_key(&oldest) {
                self.guid_order.push_back(oldest);
                deferred += 1;
            } else {
                self.guid_waiters.remove(&oldest);
            }
        }
    }
}

impl BrowserDownloads {
    /// Registers download capture for `context`.
    pub(super) fn register_context(
        &self,
        context: &browser::BrowserContextID,
        downloads: SessionDownloads,
    ) {
        self.inner
            .lock()
            .contexts
            .insert(context.clone(), downloads);
    }

    /// Removes download capture for `context` on Session close. Already
    /// in-flight downloads keep their cloned `SessionDownloads` until they
    /// settle or the browser cancels them.
    pub(super) fn unregister_context(&self, context: &browser::BrowserContextID) {
        let mut inner = self.inner.lock();
        inner.contexts.remove(context);
        inner.suppressed_contexts.remove(context);
    }

    /// Returns the Run-scoped staging directory registered for `context`, if
    /// Run download capture is active on this browser context (#3288).
    pub(super) fn session_staging_dir(
        &self,
        context: &browser::BrowserContextID,
    ) -> Option<PathBuf> {
        self.inner
            .lock()
            .contexts
            .get(context)
            .map(|downloads| downloads.staging_dir.clone())
    }

    /// Suspends Run-level `BrowserDownloads` routing for `context` while a
    /// Lent page redirects `Browser.setDownloadBehavior` to its own staging
    /// directory (#806 + #3288).
    pub(super) fn suppress_context(&self, context: &browser::BrowserContextID) {
        self.inner
            .lock()
            .suppressed_contexts
            .insert(context.clone());
    }

    /// Resumes Run-level `BrowserDownloads` routing for `context` once a Lent
    /// page has restored `Browser.setDownloadBehavior` back to the Run's
    /// staging directory (#806 + #3288).
    pub(super) fn unsuppress_context(&self, context: &browser::BrowserContextID) {
        self.inner.lock().suppressed_contexts.remove(context);
    }

    /// Registers a page's main frame for routing `Browser.downloadWillBegin`.
    pub(super) fn register_page(&self, main_frame_id: String, binding: PageDownloadBinding) {
        self.inner.lock().pages.insert(main_frame_id, binding);
    }

    /// Associates a subframe ID with its page's main frame ID so downloads
    /// triggered inside iframes route to the owning page and Run, bounded at
    /// [`SUBFRAME_CAP`] entries with FIFO eviction.
    pub(super) fn register_subframe(&self, subframe_id: String, main_frame_id: String) {
        let mut inner = self.inner.lock();
        if !inner.pages.contains_key(&main_frame_id) {
            return;
        }
        if inner
            .subframes
            .insert(subframe_id.clone(), main_frame_id)
            .is_none()
        {
            inner.subframe_order.push_back(subframe_id);
            while inner.subframes.len() > SUBFRAME_CAP {
                let Some(oldest) = inner.subframe_order.pop_front() else {
                    break;
                };
                inner.subframes.remove(&oldest);
            }
        }
    }

    /// Removes a detached subframe mapping (`Page.frameDetached`).
    pub(super) fn unregister_subframe(&self, subframe_id: &str) {
        let mut inner = self.inner.lock();
        if inner.subframes.remove(subframe_id).is_some() {
            inner.subframe_order.retain(|id| id != subframe_id);
        }
    }

    /// Removes a closed or released page and its subframe mappings.
    pub(super) fn unregister_page(&self, main_frame_id: &str) {
        let mut guard = self.inner.lock();
        let inner = &mut *guard;
        inner.pages.remove(main_frame_id);
        let subframes = &mut inner.subframes;
        subframes.retain(|_, owner| owner.as_str() != main_frame_id);
        inner.subframe_order.retain(|id| subframes.contains_key(id));
    }

    /// Resolves `Browser.downloadWillBegin` synchronously on the root event
    /// loop, registering its in-flight progress channel before spawning its
    /// Run-owned lifecycle task so a fast `Browser.downloadProgress` can never
    /// race ahead of `begin_download`.
    pub(super) fn handle_will_begin(self: &Arc<Self>, begin: browser::DownloadWillBeginEvent) {
        let (context_downloads, page_binding, id_tx, progress_rx) = {
            let mut inner = self.inner.lock();
            let main_frame = inner
                .subframes
                .get(&begin.frame_id)
                .cloned()
                .unwrap_or_else(|| begin.frame_id.clone());
            let page_binding = inner.pages.get(&main_frame).cloned();
            let resolved_context = page_binding
                .as_ref()
                .map(|binding| binding.context.clone())
                .or_else(|| {
                    (inner.contexts.len() == 1)
                        .then(|| inner.contexts.keys().next().cloned())
                        .flatten()
                });
            let Some(context_id) = resolved_context else {
                return;
            };
            if inner.suppressed_contexts.contains(&context_id) {
                return;
            }
            let Some(context_downloads) = inner.contexts.get(&context_id).cloned() else {
                return;
            };
            let id_tx = inner.guid_sender(&begin.guid);
            let (progress_tx, progress_rx) = mpsc::channel(4);
            inner.in_flight.insert(begin.guid.clone(), progress_tx);
            (context_downloads, page_binding, id_tx, progress_rx)
        };

        let run_tasks = context_downloads.tasks.clone();
        run_tasks.spawn(run_download_lifecycle(
            Arc::downgrade(self),
            context_downloads,
            page_binding,
            begin,
            id_tx,
            progress_rx,
        ));
    }

    /// Routes `Browser.downloadProgress` synchronously on the root event loop.
    /// `inProgress` updates do zero work (zero allocations, zero SQLite writes).
    pub(super) fn handle_progress(&self, progress: browser::DownloadProgressEvent) {
        let terminal = match progress.state {
            browser::DownloadProgressState::InProgress => return,
            browser::DownloadProgressState::Completed => DownloadTerminal::Completed {
                file_path: progress.file_path,
            },
            browser::DownloadProgressState::Canceled | browser::DownloadProgressState::Unlisted => {
                DownloadTerminal::Canceled
            }
        };
        let tx = {
            let mut inner = self.inner.lock();
            let tx = inner.in_flight.remove(&progress.guid);
            inner.evict_settled_guids();
            tx
        };
        if let Some(tx) = tx {
            let _ = tx.try_send(terminal);
        }
    }

    /// Removes `guid` from `in_flight` (e.g. when `begin_download` fails) and
    /// evicts any settled `guid_waiters` past [`RESOLVED_GUID_CAP`].
    fn remove_in_flight(&self, guid: &str) {
        let mut inner = self.inner.lock();
        inner.in_flight.remove(guid);
        inner.evict_settled_guids();
    }

    /// Drops every in-flight progress sender when the browser disconnects so
    /// each Run-owned download task cleanly fails and removes its staging file.
    pub(super) fn browser_closed(&self) {
        let mut inner = self.inner.lock();
        inner.in_flight.clear();
        inner.evict_settled_guids();
    }

    /// Waits for `Browser.downloadWillBegin` to allocate the Run-scoped
    /// [`DownloadId`] for `guid`. Returns `None` immediately when no browser
    /// context has download capture enabled (e.g. played unit tests).
    pub(super) async fn resolve_download_id(&self, guid: &str) -> Option<DownloadId> {
        let mut rx = {
            let mut inner = self.inner.lock();
            if let Some(tx) = inner.guid_waiters.get(guid) {
                tx.subscribe()
            } else if inner.contexts.is_empty() {
                return None;
            } else {
                inner.guid_sender(guid).subscribe()
            }
        };
        if let Some(existing) = rx.borrow().clone() {
            return Some(existing);
        }
        tokio::time::timeout(RESOLVE_WAIT, rx.wait_for(Option::is_some))
            .await
            .ok()?
            .ok()
            .and_then(|guard| guard.clone())
    }
}

/// Whether `name` is a single normal filename component (no path separators,
/// no `.` or `..`, non-empty) safe to join inside `downloads/staging/`.
fn is_single_normal_component(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let mut components = Path::new(name).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

/// Runs one browser download from `Browser.downloadWillBegin` through terminal
/// completion or failure on the Run's task owner so closing the page never
/// drops an in-flight download.
async fn run_download_lifecycle(
    router: Weak<BrowserDownloads>,
    downloads: SessionDownloads,
    page_binding: Option<PageDownloadBinding>,
    begin: browser::DownloadWillBeginEvent,
    id_tx: watch::Sender<Option<DownloadId>>,
    mut progress_rx: mpsc::Receiver<DownloadTerminal>,
) {
    let page_id_str = page_binding
        .as_ref()
        .map(|binding| binding.page_id.borrow().0.clone());
    let position = match downloads
        .run_files
        .begin_download(
            page_id_str,
            begin.url.clone(),
            begin.suggested_filename.clone(),
        )
        .await
    {
        Ok(position) => position,
        Err(error) => {
            if let Some(router) = router.upgrade() {
                router.remove_in_flight(&begin.guid);
            }
            tracing::warn!(
                run_id = %downloads.run_id,
                %error,
                "could not record newly started browser download in run state"
            );
            return;
        }
    };
    let download_id = DownloadId::of(&downloads.run_id, position);
    id_tx.send_replace(Some(download_id.clone()));
    if let Some(binding) = page_binding {
        (binding.emit)(download_id, begin.url, begin.suggested_filename);
    }

    let stopping = downloads.tasks.owner().child_token();
    let terminal = tokio::select! {
        biased;
        () = stopping.cancelled() => None,
        terminal = progress_rx.recv() => terminal,
    };

    let fallback_staged =
        is_single_normal_component(&begin.guid).then(|| downloads.staging_dir.join(&begin.guid));
    settle_download_terminal(&downloads, position, fallback_staged, terminal).await;
}

async fn settle_download_terminal(
    downloads: &SessionDownloads,
    position: u64,
    fallback_staged: Option<PathBuf>,
    terminal: Option<DownloadTerminal>,
) {
    match terminal {
        Some(DownloadTerminal::Completed { file_path }) => {
            let staged = file_path
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
                .or(fallback_staged);
            let Some(staged) = staged else {
                let _ = downloads
                    .run_files
                    .fail_download_with_io(
                        position,
                        "file_write_failed",
                        "browser download GUID is not a safe staging filename".to_owned(),
                        Some("other"),
                        None,
                    )
                    .await;
                return;
            };
            if let Err(error) = downloads
                .run_files
                .complete_download_from_path(position, staged)
                .await
            {
                tracing::warn!(
                    run_id = %downloads.run_id,
                    position,
                    %error,
                    "completed browser download could not be kept in Run folder"
                );
            }
        }
        Some(DownloadTerminal::Canceled) => {
            if let Some(staged) = fallback_staged {
                remove_staging_file(&downloads.tasks, downloads.staging_dir.clone(), staged).await;
            }
            if let Err(error) = downloads
                .run_files
                .fail_download(
                    position,
                    "download_failed",
                    "the browser cancelled or failed the download".to_owned(),
                )
                .await
            {
                tracing::debug!(
                    run_id = %downloads.run_id,
                    position,
                    %error,
                    "could not mark cancelled browser download failed in run state"
                );
            }
        }
        None => {
            if let Some(staged) = fallback_staged {
                remove_staging_file(&downloads.tasks, downloads.staging_dir.clone(), staged).await;
            }
            let _ = downloads
                .run_files
                .fail_download(
                    position,
                    "download_failed",
                    "the browser closed before the download completed".to_owned(),
                )
                .await;
        }
    }
}

/// Removes a failed/cancelled download's `<guid>` and `<guid>.crdownload`
/// staging files only when strictly confined inside `staging_dir` and not
/// symlinks.
async fn remove_staging_file(tasks: &RunIdentity, staging_dir: PathBuf, path: PathBuf) {
    tasks
        .owner()
        .blocking(move || remove_confined_staging_pair(&staging_dir, &path))
        .await;
}

#[expect(
    clippy::disallowed_methods,
    reason = "cleans up confined failed/cancelled browser download staging files under the Run's blocking policy"
)]
fn remove_confined_staging_pair(staging_dir: &Path, path: &Path) {
    let Ok(canonical_dir) = std::fs::canonicalize(staging_dir) else {
        return;
    };
    let Some(parent) = path.parent() else {
        return;
    };
    let Some(file_name) = path.file_name() else {
        return;
    };
    let Ok(canonical_parent) = std::fs::canonicalize(parent) else {
        return;
    };
    if !canonical_parent.starts_with(&canonical_dir) {
        return;
    }
    let remove_regular = |target: &Path| {
        if let Ok(meta) = std::fs::symlink_metadata(target)
            && !meta.file_type().is_symlink()
            && meta.file_type().is_file()
        {
            let _ = std::fs::remove_file(target);
        }
    };
    remove_regular(&canonical_parent.join(file_name));
    let mut crdownload = file_name.to_os_string();
    crdownload.push(".crdownload");
    remove_regular(&canonical_parent.join(crdownload));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_binding() -> PageDownloadBinding {
        let (_, page_id) = watch::channel(PageId("p-1".to_owned()));
        PageDownloadBinding {
            page_id,
            context: "ctx-1".to_owned(),
            emit: Arc::new(|_, _, _| {}),
        }
    }

    #[test]
    fn subframes_are_bounded_and_cleaned_on_frame_detached() {
        let router = BrowserDownloads::default();
        router.register_page("main-1".to_owned(), dummy_binding());

        for i in 0..(SUBFRAME_CAP + 32) {
            router.register_subframe(format!("sub-{i}"), "main-1".to_owned());
        }
        {
            let inner = router.inner.lock();
            assert_eq!(inner.subframes.len(), SUBFRAME_CAP);
            assert_eq!(inner.subframe_order.len(), SUBFRAME_CAP);
            assert!(!inner.subframes.contains_key("sub-0"));
            assert!(
                inner
                    .subframes
                    .contains_key(&format!("sub-{}", SUBFRAME_CAP + 31))
            );
        }

        let victim = format!("sub-{}", SUBFRAME_CAP + 31);
        router.unregister_subframe(&victim);
        {
            let inner = router.inner.lock();
            assert!(!inner.subframes.contains_key(&victim));
            assert_eq!(inner.subframes.len(), SUBFRAME_CAP - 1);
            assert_eq!(inner.subframe_order.len(), SUBFRAME_CAP - 1);
        }

        router.unregister_page("main-1");
        let inner = router.inner.lock();
        assert!(inner.subframes.is_empty());
        assert!(inner.subframe_order.is_empty());
    }

    #[test]
    fn guid_waiters_evict_settled_without_leaking_previously_in_flight_entries() {
        let router = BrowserDownloads::default();
        {
            let mut inner = router.inner.lock();
            // Register 10 in-flight downloads, then push > RESOLVED_GUID_CAP settled entries.
            for i in 0..10 {
                let guid = format!("in-flight-{i}");
                let _ = inner.guid_sender(&guid);
                let (tx, _rx) = mpsc::channel(1);
                inner.in_flight.insert(guid, tx);
            }
            for i in 0..(RESOLVED_GUID_CAP + 20) {
                let _ = inner.guid_sender(&format!("settled-{i}"));
            }
            // In-flight entries stay retained while total waiters stays bounded by RESOLVED_GUID_CAP.
            assert_eq!(inner.guid_waiters.len(), RESOLVED_GUID_CAP);
            assert_eq!(inner.guid_order.len(), RESOLVED_GUID_CAP);
            for i in 0..10 {
                assert!(inner.guid_waiters.contains_key(&format!("in-flight-{i}")));
            }
        }

        // Removing in-flight entries (like `begin_download` error or terminal progress)
        // keeps eviction working with zero leaked entries past RESOLVED_GUID_CAP.
        for i in 0..10 {
            router.remove_in_flight(&format!("in-flight-{i}"));
        }
        {
            let mut inner = router.inner.lock();
            for i in 0..50 {
                let _ = inner.guid_sender(&format!("post-{i}"));
            }
            assert_eq!(inner.guid_waiters.len(), RESOLVED_GUID_CAP);
            assert_eq!(inner.guid_order.len(), RESOLVED_GUID_CAP);
        }
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "synchronous unit test creates temporary staging fixtures"
    )]
    fn staging_filename_component_and_confinement_reject_escapes() {
        assert!(is_single_normal_component("guid-123"));
        assert!(!is_single_normal_component(""));
        assert!(!is_single_normal_component(".."));
        assert!(!is_single_normal_component("../escape"));
        assert!(!is_single_normal_component("/etc/passwd"));
        assert!(!is_single_normal_component("a/b"));

        let root = tempfile::tempdir().unwrap();
        let staging = root.path().join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        let outside = root.path().join("outside.txt");
        std::fs::write(&outside, b"keep-me").unwrap();
        let inside = staging.join("dl-1");
        let inside_cr = staging.join("dl-1.crdownload");
        std::fs::write(&inside, b"partial").unwrap();
        std::fs::write(&inside_cr, b"crdownload").unwrap();

        // Attempting to remove outside file must NOT touch it.
        remove_confined_staging_pair(&staging, &outside);
        assert!(outside.exists());

        // Removing inside file removes both `<guid>` and `<guid>.crdownload`.
        remove_confined_staging_pair(&staging, &inside);
        assert!(!inside.exists());
        assert!(!inside_cr.exists());
    }
}
