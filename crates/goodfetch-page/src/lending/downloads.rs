//! Run-owned download capture for a Lent page (`page.lend()`, ADR 0089; #806).
//!
//! Configures Chromium's `Browser.setDownloadBehavior(allowAndName)` into a
//! per-lend staging folder inside the Run's folder (`<run>/downloads/<id>`),
//! watches browser-level `Browser.downloadWillBegin`,
//! `Browser.downloadProgress`, and `Target.*` events on a task owned by the Run
//! (`page.run.identity`), keeps each completed download in `run.files`
//! (`FileKind::Download`), removes its staging copy, restores
//! `Browser.setDownloadBehavior` on teardown, and publishes `page.download`
//! carrying its `download_id`.

mod behavior;
mod ownership;
mod staging;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::Duration;

use futures_util::FutureExt as _;
use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::events::Events;
use goodfetch_engine::run_files::RunFiles;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_protocol::download::DownloadId;
use goodfetch_protocol::page::{PAGE_DOWNLOAD, PageDownload, PageId};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use self::behavior::FollowUpRestore;
pub(crate) use self::behavior::{
    DownloadBehaviorClaim, DownloadBehaviorLease, DownloadBehaviorRegistry,
};
use self::ownership::FrameResolver;
use self::staging::{
    cleanup_staged_download, cleanup_staging_dir, create_staging_dir, is_safe_staging_filename,
    open_contained_staging_file, remove_contained_regular_file, remove_if_present,
    sanitize_dir_segment,
};
use crate::cdp::driver::PageDriver;
use crate::cdp::{
    LentDownloadEvent, LentDownloadEvents, LentDownloadProgressState, LentTargetInfo,
};
use crate::sessions::{LendTeardownGuard, OpenPage, Sessions};

/// Maximum time lend teardown (`Browser.close` / `cdp_endpoint.close`) waits
/// for already-begun downloads to complete and commit before returning; any
/// download still streaming past this window continues on the Run-owned
/// watcher task until it completes, cancels, or the Run ends.
const LEND_CLOSE_IN_FLIGHT_WAIT: Duration = Duration::from_secs(2);

/// Post-close grace window during which a watcher with no in-flight downloads
/// still accepts a late `Browser.downloadWillBegin` triggered right before the
/// lent WebSocket closed, unless superseded by a newer lend of the same Page
/// or cancelled by the Run ending.
const LATE_DOWNLOAD_GRACE: Duration = Duration::from_secs(2);

/// Upper bound on restoring `Browser.setDownloadBehavior` during normal lend
/// teardown or in-flight completion.
const LEND_RESTORE_TIMEOUT: Duration = Duration::from_secs(5);

/// Shorter upper bound on restoring `Browser.setDownloadBehavior` when the Run
/// itself is stopping (`run.finish` / `run.discard`), so Borrowed browsers
/// restore cleanly before disconnecting without stalling shutdown on a hung
/// browser.
const RUN_STOP_RESTORE_TIMEOUT: Duration = Duration::from_secs(2);

/// Cap on unowned download GUIDs tracked for staging-dir leak cleanup.
const MAX_UNOWNED_STAGED_GUIDS: usize = 256;

/// Strips the host filesystem `filePath` from a `Browser.downloadProgress` or
/// `Page.downloadProgress` event before forwarding it to a lent CDP client
/// (ADRs 0085, 0089, 0116).
pub(crate) fn strip_download_progress_file_path(params: &Value) -> Value {
    let mut sanitized = params.clone();
    if let Some(obj) = sanitized.as_object_mut() {
        obj.remove("filePath");
    }
    sanitized
}

/// Handle held by an active lending endpoint to coordinate visible frames,
/// attached sessions, and teardown draining with the Run-scoped download
/// watcher.
#[derive(Clone)]
pub(crate) struct LentDownloads {
    resolver: FrameResolver,
    commands: mpsc::Sender<WatcherCommand>,
    superseded: CancellationToken,
}

impl LentDownloads {
    /// Creates a per-lend staging folder inside the Run's folder, subscribes
    /// to browser-level CDP events before download behavior is enabled, seeds
    /// pre-existing OOPIF targets, and spawns the Run-owned watcher task on
    /// `page.run.identity`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before it returns leaves no spawned watcher task
    /// and drops `behavior_lease` so registry entries are pruned immediately;
    /// an already-created empty staging directory may remain until Run cleanup.
    pub(crate) async fn start(
        page_id: PageId,
        endpoint_id: &str,
        page: &OpenPage,
        sessions: Sessions,
        events: Events,
        superseded: CancellationToken,
        behavior_lease: DownloadBehaviorLease,
    ) -> Result<(Self, PathBuf), CallError> {
        let staging_dir = page
            .run
            .identity
            .folder()
            .join("downloads")
            .join(sanitize_dir_segment(endpoint_id));
        let to_create = staging_dir.clone();
        page.run
            .identity
            .owner()
            .blocking(move || create_staging_dir(&to_create))
            .await
            .map_err(|error| {
                CallError::new(
                    &goodfetch_protocol::connection::INTERNAL,
                    format!("could not create lent download staging directory: {error}"),
                    &json!({ "kind": "lent_download_staging_failed" }),
                )
            })?;

        let browser_events = page.driver.lent_download_events();
        let mut initial_frames = BTreeSet::new();
        initial_frames.insert(page.driver.main_frame().clone());
        for oopif in page.driver.worlds().oopifs() {
            if !oopif.target.is_empty() {
                initial_frames.insert(oopif.target);
            }
        }
        let ctx_id = page.driver.access_info().browser_context_id.to_owned();
        let resolver = FrameResolver::new(ctx_id, initial_frames, sessions, page.session.clone());
        let run_stop = page.run.identity.owner().child_token();
        let browser_disconnect = page.browser_disconnect.clone();
        let watcher_guard = page.download_watchers.begin();
        let own_watcher_guard = page.own_download_watchers.begin();
        let (cmd_tx, cmd_rx) = mpsc::channel(8);

        let watcher = DownloadWatcher {
            page_id,
            run_identity: page.run.identity.clone(),
            run_files: page.run.files.clone(),
            events,
            driver: page.driver.clone(),
            clock: page.clock,
            staging_dir: staging_dir.clone(),
            resolver: resolver.clone(),
            behavior_lease,
            _watcher_guard: watcher_guard,
            _own_watcher_guard: own_watcher_guard,
            browser_events,
            commands: cmd_rx,
            run_stop,
            browser_disconnect,
            superseded: superseded.clone(),
            in_flight: BTreeMap::new(),
            finished_guids: BTreeSet::new(),
            unowned_staged_guids: BTreeSet::new(),
            lend_ended: false,
            drain_waiter: None,
            late_grace_deadline: None,
        };
        page.run.identity.spawn(watcher.run());

        Ok((
            Self {
                resolver,
                commands: cmd_tx,
                superseded,
            },
            staging_dir,
        ))
    }

    /// Records a frame or target ID as belonging to this Lent page's visible
    /// target tree and promotes any pending descendants linked to it.
    pub(crate) fn add_frame(&self, frame_id: &str) {
        self.resolver.add_frame(frame_id);
    }

    /// Records a flat CDP session ID attached to an owned target or OOPIF so
    /// bounded frame-tree probes can inspect its subframes.
    pub(crate) fn add_session(&self, session_id: &str) {
        self.resolver.add_session(session_id);
    }

    /// Removes a detached flat CDP session ID from the probe set.
    pub(crate) fn remove_session(&self, session_id: &str) {
        self.resolver.remove_session(session_id);
    }

    /// Records a browser-level `Target.targetCreated` or
    /// `Target.attachedToTarget` event in the shared frame resolver so
    /// synchronous WS download forwarding sees target links even if it runs
    /// ahead of the `DownloadWatcher` task.
    pub(crate) fn record_target_event(&self, info: &LentTargetInfo, session_id: Option<&str>) {
        self.resolver.record_target_event(info, session_id);
    }

    /// Records a browser-level `Target.targetDestroyed` event in the shared
    /// frame resolver.
    pub(crate) fn record_target_destroyed(&self, target_id: &str) {
        self.resolver.record_target_destroyed(target_id);
    }

    /// Whether `frame_id` is already known to belong to this Lent page's
    /// visible target tree (fast-path synchronous check).
    pub(crate) fn owns_frame(&self, frame_id: &str) -> bool {
        self.resolver.owns_frame(frame_id)
    }

    /// Resolves whether `frame_id` belongs to this Lent page's target/frame
    /// tree (including OOPIFs, nested iframes, created tabs, and popups),
    /// using bounded unleased probes raced against `cancel`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future aborts any in-flight ownership probe and leaves
    /// already-cached frame ownership entries intact.
    pub(crate) async fn resolve_owned_frame(
        &self,
        driver: &PageDriver,
        frame_id: &str,
        cancel: &CancellationToken,
    ) -> bool {
        self.resolver
            .resolve_owned_frame(driver, frame_id, cancel)
            .await
    }

    /// Flushes already-queued browser download events, restores
    /// `Browser.setDownloadBehavior`, and waits briefly for already-begun
    /// downloads to finish committing before lend teardown returns. Any
    /// download still in progress stays tracked by the Run-owned watcher until
    /// completion.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting for the watcher's reply; once the
    /// `Drain` command has been sent, the Run-owned watcher still completes
    /// restoration and draining in the background.
    pub(crate) async fn drain_on_close(&self) {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .commands
            .send(WatcherCommand::Drain { reply: reply_tx })
            .await
            .is_err()
        {
            return;
        }
        let _ = reply_rx.await;
    }

    /// Stops the watcher and waits until `Browser.setDownloadBehavior` has
    /// been restored, staging files have been cleaned up, and registry entries
    /// have been pruned.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting for completion; once sent, the
    /// Run-owned watcher still finishes restoration, cleanup, and exit.
    pub(crate) async fn abort_and_wait(&self) {
        self.superseded.cancel();
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .commands
            .send(WatcherCommand::Abort {
                reply: Some(reply_tx),
            })
            .await
            .is_err()
        {
            return;
        }
        let _ = reply_rx.await;
    }

    /// Synchronously requests watcher stop when `page.lend` fails or is
    /// cancelled before publishing.
    pub(crate) fn abort(&self) {
        self.superseded.cancel();
        let _ = self
            .commands
            .try_send(WatcherCommand::Abort { reply: None });
    }
}

enum WatcherCommand {
    Drain { reply: oneshot::Sender<()> },
    Abort { reply: Option<oneshot::Sender<()>> },
}

struct PendingDownload {
    url: String,
    suggested_filename: String,
    last_file_path: Option<String>,
}

struct DrainWaiter {
    reply: oneshot::Sender<()>,
    deadline: tokio::time::Instant,
}

struct DownloadWatcher {
    page_id: PageId,
    run_identity: RunIdentity,
    run_files: RunFiles,
    events: Events,
    driver: PageDriver,
    clock: Clock,
    staging_dir: PathBuf,
    resolver: FrameResolver,
    behavior_lease: DownloadBehaviorLease,
    _watcher_guard: LendTeardownGuard,
    _own_watcher_guard: LendTeardownGuard,
    browser_events: LentDownloadEvents,
    commands: mpsc::Receiver<WatcherCommand>,
    run_stop: CancellationToken,
    browser_disconnect: CancellationToken,
    superseded: CancellationToken,
    in_flight: BTreeMap<String, PendingDownload>,
    finished_guids: BTreeSet<String>,
    unowned_staged_guids: BTreeSet<String>,
    lend_ended: bool,
    drain_waiter: Option<DrainWaiter>,
    late_grace_deadline: Option<tokio::time::Instant>,
}

impl DownloadWatcher {
    async fn run(mut self) {
        let mut commands_closed = false;
        let mut superseded_seen = false;
        let mut browser_closed = false;
        let mut abort_reply: Option<oneshot::Sender<()>> = None;
        loop {
            if self.should_exit() {
                break;
            }
            let drain_deadline = self.drain_waiter.as_ref().map(|waiter| waiter.deadline);
            let grace_deadline = self.late_grace_deadline;
            let clock = self.clock;
            tokio::select! {
                biased;
                () = self.run_stop.cancelled() => {
                    break;
                }
                () = self.browser_disconnect.cancelled() => {
                    break;
                }
                cmd = self.commands.recv(), if !commands_closed => {
                    match cmd {
                        Some(WatcherCommand::Abort { reply }) => {
                            abort_reply = reply;
                            break;
                        }
                        Some(WatcherCommand::Drain { reply }) => {
                            self.handle_drain(reply).await;
                        }
                        None => {
                            commands_closed = true;
                            // Preserve `late_grace_deadline` after a normal `Drain`
                            // (`lending::start` drops its sole `LentDownloads` sender
                            // right after `drain_on_close`); only tear down early on
                            // an abnormal drop before `Drain` ran.
                            if !self.lend_ended {
                                self.finish_drain(false);
                                self.restore_active_behavior(LEND_RESTORE_TIMEOUT).await;
                            }
                        }
                    }
                }
                () = self.superseded.cancelled(), if !superseded_seen => {
                    superseded_seen = true;
                    self.late_grace_deadline = None;
                }
                () = sleep_optional(clock, drain_deadline), if drain_deadline.is_some() => {
                    self.finish_drain(false);
                }
                () = sleep_optional(clock, grace_deadline), if grace_deadline.is_some() => {
                    self.late_grace_deadline = None;
                }
                next = self.browser_events.next() => {
                    let Some(event) = next else {
                        browser_closed = true;
                        break;
                    };
                    self.handle_event(event).await;
                }
            }
        }
        // Clear this watcher's in-flight bit first so only other still-running
        // watchers on the same context keep `eventsEnabled: true`.
        self.behavior_lease.set_in_flight(false);
        if !browser_closed {
            let max_wait = if self.run_stop.is_cancelled() || self.browser_disconnect.is_cancelled()
            {
                RUN_STOP_RESTORE_TIMEOUT
            } else {
                LEND_RESTORE_TIMEOUT
            };
            self.restore_behavior_on_exit(max_wait).await;
        }
        let remaining: Vec<(String, Option<String>)> = self
            .in_flight
            .into_iter()
            .map(|(guid, pending)| (guid, pending.last_file_path))
            .collect();
        let dir = self.staging_dir;
        self.run_identity
            .owner()
            .blocking(move || cleanup_staging_dir(&dir, &remaining))
            .await;
        drop(self.behavior_lease);
        if let Some(waiter) = self.drain_waiter.take() {
            let _ = waiter.reply.send(());
        }
        if let Some(reply) = abort_reply {
            let _ = reply.send(());
        }
    }

    fn accepting_new(&self) -> bool {
        if self.superseded.is_cancelled() {
            return false;
        }
        !self.lend_ended || self.late_grace_deadline.is_some()
    }

    fn should_exit(&self) -> bool {
        self.lend_ended
            && self.drain_waiter.is_none()
            && self.in_flight.is_empty()
            && (self.superseded.is_cancelled() || self.late_grace_deadline.is_none())
    }

    fn always_keeps_download_events(&self) -> bool {
        self.driver.is_headless_shell() || self.driver.has_session_downloads()
    }

    async fn restore_active_behavior(&self, max_wait: Duration) {
        let always_keeps_events = self.always_keeps_download_events();
        let Some((generation, keep_events)) =
            self.behavior_lease.begin_allow_restore(always_keeps_events)
        else {
            return;
        };
        self.driver
            .restore_lent_downloads(keep_events, max_wait)
            .await;
        match self
            .behavior_lease
            .finish_allow_restore(generation, keep_events, always_keeps_events)
        {
            FollowUpRestore::None => {}
            FollowUpRestore::DisableEvents => {
                self.driver.restore_lent_downloads(false, max_wait).await;
            }
            FollowUpRestore::EnableEvents => {
                self.driver.restore_lent_downloads(true, max_wait).await;
            }
        }
    }

    async fn restore_behavior_on_exit(&self, max_wait: Duration) {
        self.restore_active_behavior(max_wait).await;
        if self
            .behavior_lease
            .take_disable_events_after_in_flight(self.always_keeps_download_events())
        {
            self.driver.restore_lent_downloads(false, max_wait).await;
        }
    }

    async fn handle_drain(&mut self, reply: oneshot::Sender<()>) {
        while let Some(Some(event)) = self.browser_events.next().now_or_never() {
            self.handle_event(event).await;
        }
        self.restore_active_behavior(LEND_RESTORE_TIMEOUT).await;
        while let Some(Some(event)) = self.browser_events.next().now_or_never() {
            self.handle_event(event).await;
        }
        if self.in_flight.is_empty() {
            let _ = reply.send(());
            self.lend_ended = true;
            if !self.superseded.is_cancelled() && !self.driver.has_session_downloads() {
                self.late_grace_deadline = Some(self.clock.now() + LATE_DOWNLOAD_GRACE);
            }
        } else {
            if self
                .behavior_lease
                .begin_late_in_flight_events(self.always_keeps_download_events())
            {
                self.driver
                    .restore_lent_downloads(true, LEND_RESTORE_TIMEOUT)
                    .await;
            }
            self.drain_waiter = Some(DrainWaiter {
                reply,
                deadline: self.clock.now() + LEND_CLOSE_IN_FLIGHT_WAIT,
            });
        }
    }

    fn finish_drain(&mut self, allow_late_grace: bool) {
        if let Some(waiter) = self.drain_waiter.take() {
            let _ = waiter.reply.send(());
        }
        self.lend_ended = true;
        if allow_late_grace
            && !self.superseded.is_cancelled()
            && !self.driver.has_session_downloads()
        {
            self.late_grace_deadline = Some(self.clock.now() + LATE_DOWNLOAD_GRACE);
        } else {
            self.late_grace_deadline = None;
        }
    }

    async fn handle_event(&mut self, event: LentDownloadEvent) {
        match event {
            LentDownloadEvent::Target { info, session_id } => {
                self.resolver
                    .record_target_event(&info, session_id.as_deref());
            }
            LentDownloadEvent::TargetDetached { session_id } => {
                self.resolver.remove_session(&session_id);
            }
            LentDownloadEvent::TargetDestroyed { target_id } => {
                self.resolver.record_target_destroyed(&target_id);
            }
            LentDownloadEvent::WillBegin {
                guid,
                frame_id,
                url,
                suggested_filename,
            } => {
                self.handle_download_will_begin(guid, &frame_id, url, suggested_filename)
                    .await;
            }
            LentDownloadEvent::Progress {
                guid,
                state,
                file_path,
            } => {
                self.handle_download_progress(guid, state, file_path.as_deref())
                    .await;
            }
        }
    }

    async fn handle_download_will_begin(
        &mut self,
        guid: String,
        frame_id: &str,
        url: String,
        suggested_filename: String,
    ) {
        if !is_safe_staging_filename(&guid) {
            tracing::warn!(
                page_id = %self.page_id.0,
                %guid,
                "ignoring lent download with unsafe guid"
            );
            return;
        }
        if !self.accepting_new() || !self.owns_frame_or_check(frame_id).await {
            if self.unowned_staged_guids.len() < MAX_UNOWNED_STAGED_GUIDS {
                self.unowned_staged_guids.insert(guid);
            }
            return;
        }
        if self.in_flight.contains_key(&guid) || self.finished_guids.contains(&guid) {
            return;
        }
        let was_empty = self.in_flight.is_empty();
        self.in_flight.insert(
            guid,
            PendingDownload {
                url,
                suggested_filename,
                last_file_path: None,
            },
        );
        if was_empty {
            self.behavior_lease.set_in_flight(true);
            if self.lend_ended
                && self
                    .behavior_lease
                    .begin_late_in_flight_events(self.always_keeps_download_events())
            {
                self.driver
                    .restore_lent_downloads(true, LEND_RESTORE_TIMEOUT)
                    .await;
            }
        }
    }

    async fn handle_download_progress(
        &mut self,
        guid: String,
        state: LentDownloadProgressState,
        file_path: Option<&str>,
    ) {
        match state {
            LentDownloadProgressState::Completed => {
                let Some(pending) = self.in_flight.remove(&guid) else {
                    self.cleanup_unowned_if_tracked(&guid, file_path).await;
                    return;
                };
                self.finished_guids.insert(guid.clone());
                let effective_path = file_path.or(pending.last_file_path.as_deref());
                self.commit_download(&guid, &pending, effective_path).await;
                self.on_in_flight_settled().await;
            }
            LentDownloadProgressState::Canceled => {
                let Some(pending) = self.in_flight.remove(&guid) else {
                    self.cleanup_unowned_if_tracked(&guid, file_path).await;
                    return;
                };
                self.finished_guids.insert(guid.clone());
                let staging_dir = self.staging_dir.clone();
                let reported = file_path.map(str::to_owned);
                let last_path = pending.last_file_path;
                self.run_identity
                    .owner()
                    .blocking(move || {
                        cleanup_staged_download(
                            &staging_dir,
                            &guid,
                            reported.as_deref(),
                            last_path.as_deref(),
                        );
                    })
                    .await;
                self.on_in_flight_settled().await;
            }
            LentDownloadProgressState::InProgress => {
                if let Some(path) = file_path
                    && let Some(pending) = self.in_flight.get_mut(&guid)
                {
                    pending.last_file_path = Some(path.to_owned());
                }
            }
        }
    }

    async fn cleanup_unowned_if_tracked(&mut self, guid: &str, file_path: Option<&str>) {
        if !self.unowned_staged_guids.remove(guid) {
            return;
        }
        let staging_dir = self.staging_dir.clone();
        let guid = guid.to_owned();
        let reported = file_path.map(str::to_owned);
        self.run_identity
            .owner()
            .blocking(move || {
                cleanup_staged_download(&staging_dir, &guid, reported.as_deref(), None);
            })
            .await;
    }

    async fn on_in_flight_settled(&mut self) {
        if !self.in_flight.is_empty() {
            return;
        }
        self.behavior_lease.set_in_flight(false);
        if self
            .behavior_lease
            .take_disable_events_after_in_flight(self.always_keeps_download_events())
        {
            self.driver
                .restore_lent_downloads(false, LEND_RESTORE_TIMEOUT)
                .await;
        }
        if self.drain_waiter.is_some() {
            self.finish_drain(true);
        }
    }

    async fn owns_frame_or_check(&self, frame_id: &str) -> bool {
        self.resolver
            .resolve_owned_frame(&self.driver, frame_id, &self.run_stop)
            .await
    }

    async fn commit_download(
        &self,
        guid: &str,
        pending: &PendingDownload,
        reported_file_path: Option<&str>,
    ) {
        let staging_dir = self.staging_dir.clone();
        let guid_owned = guid.to_owned();
        let reported = reported_file_path.map(str::to_owned);
        let opened = self
            .run_identity
            .owner()
            .blocking(move || {
                open_contained_staging_file(&staging_dir, &guid_owned, reported.as_deref())
            })
            .await;
        let (staged_path, file) = match opened {
            Ok(pair) => pair,
            Err(error) => {
                tracing::warn!(
                    page_id = %self.page_id.0,
                    guid,
                    %error,
                    "lent download staging file missing or outside staging directory"
                );
                return;
            }
        };

        let kept = match self
            .run_files
            .begin_download(
                Some(self.page_id.0.clone()),
                pending.url.clone(),
                pending.suggested_filename.clone(),
            )
            .await
        {
            Ok(position) => self
                .run_files
                .complete_download_from_reader(position, file)
                .await
                .map_err(|error| error.to_string()),
            Err(error) => Err(error.to_string()),
        };

        let staging_dir = self.staging_dir.clone();
        let guid_owned = guid.to_owned();
        self.run_identity
            .owner()
            .blocking(move || {
                remove_if_present(&staged_path);
                remove_contained_regular_file(
                    &staging_dir,
                    &staging_dir.join(format!("{guid_owned}.crdownload")),
                );
            })
            .await;

        match kept {
            Ok(kept) => {
                let download_id = DownloadId::of(self.run_identity.id(), kept.position);
                self.events
                    .publish(
                        &PAGE_DOWNLOAD,
                        Some(&self.page_id.0),
                        &PageDownload {
                            page_id: self.page_id.clone(),
                            download_id,
                            url: pending.url.clone(),
                            suggested_filename: pending.suggested_filename.clone(),
                        },
                    )
                    .await;
            }
            Err(error) => {
                tracing::warn!(
                    page_id = %self.page_id.0,
                    guid,
                    %error,
                    "could not keep lent page download in Run files"
                );
            }
        }
    }
}

async fn sleep_optional(clock: Clock, deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(at) => clock.sleep_until(at).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;

    use super::*;

    #[test]
    fn strip_download_progress_file_path_removes_host_path_and_keeps_progress_fields() {
        let raw = json!({
            "guid": "dl-1",
            "totalBytes": 42,
            "receivedBytes": 42,
            "state": "completed",
            "filePath": "/home/user/.goodfetch/runs/r1/downloads/ep1/dl-1",
        });
        let stripped = strip_download_progress_file_path(&raw);
        assert!(stripped.get("filePath").is_none());
        assert_eq!(stripped["guid"], json!("dl-1"));
        assert_eq!(stripped["state"], json!("completed"));
        assert_eq!(stripped["receivedBytes"], json!(42));
    }

    #[test]
    fn is_safe_staging_filename_rejects_trailing_slashes_dots_and_separators() {
        let unsafe_names = [
            "",
            ".",
            "..",
            "guid/",
            "guid///",
            "guid/.",
            "sub/guid",
            "../guid",
            "/guid",
            "guid\\part",
            "guid\\",
            "a\0b",
        ];
        for unsafe_name in unsafe_names {
            assert!(
                !is_safe_staging_filename(unsafe_name),
                "expected unsafe filename to be rejected: {unsafe_name:?}"
            );
        }
        let safe_names = [
            "dl-guid-001",
            "550e8400-e29b-41d4-a716-446655440000",
            "file.bin",
        ];
        for safe_name in safe_names {
            assert!(
                is_safe_staging_filename(safe_name),
                "expected safe filename to be accepted: {safe_name:?}"
            );
        }
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "synchronous unit test creates temp staging fixtures outside any async worker"
    )]
    fn staging_containment_accepts_regular_file_and_rejects_traversal_and_escapes() {
        let root = tempfile::tempdir().unwrap();
        let staging = root.path().join("staging");
        let outside = root.path().join("outside.txt");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(&outside, b"secret").unwrap();
        std::fs::write(staging.join("good-guid"), b"payload").unwrap();

        let (path, mut file) = open_contained_staging_file(&staging, "good-guid", None).unwrap();
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"payload");
        assert!(path.ends_with("good-guid"));

        assert!(open_contained_staging_file(&staging, "../outside.txt", None).is_err());
        assert!(open_contained_staging_file(&staging, "sub/guid", None).is_err());
        assert!(
            open_contained_staging_file(
                &staging,
                "missing-guid",
                Some(&outside.display().to_string()),
            )
            .is_err()
        );

        #[cfg(unix)]
        {
            let link = staging.join("symlink-guid");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert!(open_contained_staging_file(&staging, "symlink-guid", None).is_err());
        }
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "synchronous unit test exercises staging cleanup fixtures outside any async worker"
    )]
    fn cleanup_staged_download_and_dir_removes_crdownload_reported_path_and_never_escapes() {
        let root = tempfile::tempdir().unwrap();
        let downloads_parent = root.path().join("downloads");
        let staging = downloads_parent.join("ep-1");
        let outside = root.path().join("outside.txt");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(&outside, b"keep-outside").unwrap();
        let g1_cr = staging.join("g1.crdownload");
        let unconfirmed = staging.join("Unconfirmed 123.crdownload");
        let sibling_leak = staging.join("sibling-leak.bin");
        std::fs::write(&g1_cr, b"partial-1").unwrap();
        std::fs::write(&unconfirmed, b"partial-2").unwrap();
        std::fs::write(&sibling_leak, b"stray").unwrap();

        #[cfg(unix)]
        {
            let outside_link = staging.join("link-to-outside");
            std::os::unix::fs::symlink(&outside, &outside_link).unwrap();
            let broken_link = staging.join("broken-guid");
            std::os::unix::fs::symlink(root.path().join("does-not-exist"), &broken_link).unwrap();

            // Broken symlink at primary path must fail immediately instead of
            // falling through to `reported_file_path`.
            assert!(
                open_contained_staging_file(
                    &staging,
                    "broken-guid",
                    Some(&outside.display().to_string()),
                )
                .is_err()
            );
        }

        let outside_str = outside.display().to_string();
        let unconfirmed_str = unconfirmed.display().to_string();
        cleanup_staged_download(&staging, "g1", Some(&outside_str), Some(&unconfirmed_str));
        assert!(!g1_cr.exists(), "g1.crdownload must be removed");
        assert!(
            !unconfirmed.exists(),
            "Unconfirmed 123.crdownload must be removed"
        );
        assert!(outside.exists(), "outside file must never be deleted");

        cleanup_staging_dir(&staging, &[("g2".to_owned(), Some(outside_str))]);
        assert!(!sibling_leak.exists(), "sibling leak must be swept");
        assert!(!staging.exists(), "empty staging dir must be removed");
        assert!(
            !downloads_parent.exists(),
            "empty parent downloads dir must be tidied"
        );
        assert_eq!(
            std::fs::read(&outside).unwrap(),
            b"keep-outside",
            "outside file must remain completely untouched"
        );
    }
}
