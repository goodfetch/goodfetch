//! Browser-level CDP download and target events watched for a Lent page's
//! Run-owned downloads (ADRs 0089 and 0146; #806).

use std::time::Duration;

use goodfetch_cdp::generated::{browser, target};
use goodfetch_cdp::{RawEvent, Subscription};

use super::driver::{PageDriver, RawCdpTarget};

/// Progress state reported by Chromium's `Browser.downloadProgress` event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LentDownloadProgressState {
    /// Download is still streaming (or reported an unrecognized future state).
    InProgress,
    /// Download finished writing its staged file.
    Completed,
    /// Download was canceled before completion.
    Canceled,
}

/// Target metadata extracted inside the CDP boundary for a Lent page's
/// frame/target ownership graph (ADRs 0089 and 0146; #806).
#[derive(Clone, Debug, PartialEq, Eq)]
#[expect(
    clippy::struct_field_names,
    reason = "mirrors CDP Target.TargetInfo *_id field names"
)]
pub(crate) struct LentTargetInfo {
    pub(crate) target_id: String,
    pub(crate) browser_context_id: Option<String>,
    pub(crate) opener_id: Option<String>,
    pub(crate) opener_frame_id: Option<String>,
    pub(crate) parent_frame_id: Option<String>,
    pub(crate) parent_id: Option<String>,
}

impl From<target::TargetInfo> for LentTargetInfo {
    fn from(info: target::TargetInfo) -> Self {
        Self {
            target_id: info.target_id,
            browser_context_id: info.browser_context_id,
            opener_id: info.opener_id,
            opener_frame_id: info.opener_frame_id,
            parent_frame_id: info.parent_frame_id,
            parent_id: info.parent_id,
        }
    }
}

/// Browser-level events followed by a Lent page's download watcher.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LentDownloadEvent {
    /// A target was created or attached, carrying optional session, context,
    /// opener, and parent-frame links.
    Target {
        info: LentTargetInfo,
        session_id: Option<String>,
    },
    /// A flat target session detached.
    TargetDetached { session_id: String },
    /// A target was destroyed.
    TargetDestroyed { target_id: String },
    /// A browser download started from `frame_id`.
    WillBegin {
        guid: String,
        frame_id: String,
        url: String,
        suggested_filename: String,
    },
    /// Progress update for a browser download.
    Progress {
        guid: String,
        state: LentDownloadProgressState,
        file_path: Option<String>,
    },
}

/// Browser-level download and target events for a Lent page, decoded inside
/// the CDP boundary.
pub(crate) struct LentDownloadEvents(Subscription);

impl LentDownloadEvents {
    /// The next relevant download or target event; `None` once the browser
    /// connection ended.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses no event.
    pub(crate) async fn next(&mut self) -> Option<LentDownloadEvent> {
        while let Some(event) = self.0.next().await {
            if let Some(decoded) = decode_event(&event) {
                return Some(decoded);
            }
        }
        None
    }
}

fn decode_event(event: &RawEvent) -> Option<LentDownloadEvent> {
    if let Some(begin) = event.read::<browser::DownloadWillBeginEvent>() {
        return Some(LentDownloadEvent::WillBegin {
            guid: begin.guid,
            frame_id: begin.frame_id,
            url: begin.url,
            suggested_filename: begin.suggested_filename,
        });
    }
    if let Some(progress) = event.read::<browser::DownloadProgressEvent>() {
        let state = match progress.state {
            browser::DownloadProgressState::Completed => LentDownloadProgressState::Completed,
            browser::DownloadProgressState::Canceled => LentDownloadProgressState::Canceled,
            browser::DownloadProgressState::InProgress
            | browser::DownloadProgressState::Unlisted => LentDownloadProgressState::InProgress,
        };
        return Some(LentDownloadEvent::Progress {
            guid: progress.guid,
            state,
            file_path: progress.file_path,
        });
    }
    if let Some(created) = event.read::<target::TargetCreatedEvent>() {
        return Some(LentDownloadEvent::Target {
            info: created.target_info.into(),
            session_id: None,
        });
    }
    if let Some(attached) = event.read::<target::AttachedToTargetEvent>() {
        return Some(LentDownloadEvent::Target {
            info: attached.target_info.into(),
            session_id: Some(attached.session_id),
        });
    }
    if let Some(detached) = event.read::<target::DetachedFromTargetEvent>() {
        return Some(LentDownloadEvent::TargetDetached {
            session_id: detached.session_id,
        });
    }
    if let Some(destroyed) = event.read::<target::TargetDestroyedEvent>() {
        return Some(LentDownloadEvent::TargetDestroyed {
            target_id: destroyed.target_id,
        });
    }
    None
}

impl PageDriver {
    /// Subscribes to browser-level download and target events for a Lent
    /// page's Run-owned download watcher (ADR 0089; #806).
    pub(crate) fn lent_download_events(&self) -> LentDownloadEvents {
        LentDownloadEvents(self.subscribe_raw_cdp(RawCdpTarget::Browser))
    }

    /// Queries browser-level `Target.getTargets` within `limit` (unleased) and
    /// converts the returned target graph into [`LentTargetInfo`] inside the
    /// CDP boundary (ADRs 0089 and 0146; #806).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future aborts the in-flight `Target.getTargets` request
    /// without mutating page state.
    pub(crate) async fn target_infos_within(&self, limit: Duration) -> Option<Vec<LentTargetInfo>> {
        self.raw_targets_within(limit)
            .await
            .map(|infos| infos.into_iter().map(LentTargetInfo::from).collect())
    }
}

#[cfg(test)]
mod tests {
    use goodfetch_counted_work::{CountedWork, Row};
    use serde_json::json;

    use super::*;
    use crate::cdp::driver::replay;

    #[test]
    fn decode_target_events_shares_once_lock_and_extracts_all_parent_links() {
        goodfetch_test_support::runtime().block_on(async {
            let work = CountedWork::default();
            let ((connection, driver), mut played) = replay::connected_on(&work);
            let mut sub = connection.subscribe(None);

            let attached_frame = json!({
                "method": "Target.attachedToTarget",
                "params": {
                    "sessionId": "sid-oopif-1",
                    "waitingForDebugger": false,
                    "targetInfo": {
                        "targetId": "tid-oopif-1",
                        "type": "iframe",
                        "title": "",
                        "url": "https://cross.test/frame",
                        "attached": true,
                        "canAccessOpener": false,
                        "browserContextId": "ctx-1",
                        "openerId": "tid-opener",
                        "openerFrameId": "fid-opener",
                        "parentFrameId": "fid-parent",
                        "parentId": "tid-parent",
                    }
                }
            });
            let created_frame = json!({
                "method": "Target.targetCreated",
                "params": {
                    "targetInfo": {
                        "targetId": "tid-popup-1",
                        "type": "page",
                        "title": "",
                        "url": "https://files.test/export.csv",
                        "attached": false,
                        "canAccessOpener": true,
                        "browserContextId": "ctx-1",
                        "openerId": "tid-main",
                        "openerFrameId": "fid-iframe",
                        "parentFrameId": "fid-parent-2",
                        "parentId": "tid-parent-2",
                    }
                }
            });

            let (_, (), (first_raw, second_raw)) = tokio::join!(
                driver.run(),
                async {
                    assert!(played.send(&[attached_frame, created_frame]).await);
                    drop(played);
                },
                async {
                    let first = sub.next().await.expect("attachedToTarget event");
                    let second = sub.next().await.expect("targetCreated event");
                    drop(sub);
                    drop(connection);
                    (first, second)
                }
            );

            // First consumer reads Target.attachedToTarget via typed `OnceLock`.
            let typed = first_raw
                .read::<target::AttachedToTargetEvent>()
                .expect("typed AttachedToTargetEvent");
            assert_eq!(typed.session_id, "sid-oopif-1");
            assert_eq!(work.read(Row::CdpEventDecodes), 1);

            // Second consumer (`decode_event`) must reuse the shared `OnceLock`
            // decode (C1.event_decodes stays 1) and extract every parent/opener link.
            let decoded_attached = decode_event(&first_raw).expect("decoded attachedToTarget");
            assert_eq!(
                work.read(Row::CdpEventDecodes),
                1,
                "decode_event must reuse RawEvent OnceLock instead of double-decoding"
            );
            assert_eq!(
                decoded_attached,
                LentDownloadEvent::Target {
                    info: LentTargetInfo {
                        target_id: "tid-oopif-1".to_owned(),
                        browser_context_id: Some("ctx-1".to_owned()),
                        opener_id: Some("tid-opener".to_owned()),
                        opener_frame_id: Some("fid-opener".to_owned()),
                        parent_frame_id: Some("fid-parent".to_owned()),
                        parent_id: Some("tid-parent".to_owned()),
                    },
                    session_id: Some("sid-oopif-1".to_owned()),
                }
            );

            // Same `OnceLock` check for `Target.targetCreated`.
            let created_typed = second_raw
                .read::<target::TargetCreatedEvent>()
                .expect("typed TargetCreatedEvent");
            assert_eq!(created_typed.target_info.target_id, "tid-popup-1");
            assert_eq!(work.read(Row::CdpEventDecodes), 2);

            let decoded_created = decode_event(&second_raw).expect("decoded targetCreated");
            assert_eq!(work.read(Row::CdpEventDecodes), 2);
            assert_eq!(
                decoded_created,
                LentDownloadEvent::Target {
                    info: LentTargetInfo {
                        target_id: "tid-popup-1".to_owned(),
                        browser_context_id: Some("ctx-1".to_owned()),
                        opener_id: Some("tid-main".to_owned()),
                        opener_frame_id: Some("fid-iframe".to_owned()),
                        parent_frame_id: Some("fid-parent-2".to_owned()),
                        parent_id: Some("tid-parent-2".to_owned()),
                    },
                    session_id: None,
                }
            );
        });
    }
}
