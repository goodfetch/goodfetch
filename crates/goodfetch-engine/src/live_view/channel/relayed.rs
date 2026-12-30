//! Peer-link relayed Live view channel (`group.live_view.relay`, ADR 0055).

use std::sync::Arc;

use goodfetch_protocol::live_view::{LiveViewEngineMessage, LiveViewScreen};
use goodfetch_protocol::page::SessionId;
use tokio::sync::mpsc;

use super::super::{Frame, LiveView, VideoOutput, ViewerRole, WatchFailure, Watching};
use super::{Admission, error_message, received, refusal};
use crate::mask::{Masks, Scope};

/// Inputs for serving one relayed Live view channel on the owning Group member.
pub(crate) struct RelayedChannel {
    pub(crate) live_view: LiveView,
    pub(crate) session: SessionId,
    pub(crate) screen: LiveViewScreen,
    pub(crate) admission: Admission,
    pub(crate) masks: Masks,
    pub(crate) person: Arc<str>,
    pub(crate) role: ViewerRole,
}

/// Serves one Live view channel on the owning Group member for a peer-link
/// relay (`group.live_view.relay`, ADR 0055): sends `LiveViewEngineMessage`
/// JSON strings to `to_peer` and reads `LiveViewViewerMessage` JSON strings
/// from `from_peer`.
pub(crate) async fn serve_relayed(
    channel: RelayedChannel,
    to_peer: mpsc::Sender<String>,
    mut from_peer: mpsc::Receiver<String>,
) {
    let RelayedChannel {
        live_view,
        session,
        screen,
        admission,
        masks,
        person,
        role,
    } = channel;
    let mut viewing = match live_view.watch(
        &session,
        screen,
        admission.max_viewers.get(),
        admission.tiers,
        person.to_string(),
        admission.control_timings,
    ) {
        Ok(viewing) => viewing,
        Err(not_watched) => {
            let last = refusal(not_watched, &session, &admission);
            let _ = send_relayed(&to_peer, &masks, &last).await;
            return;
        }
    };
    let opened = LiveViewEngineMessage::Opened {
        session,
        tier: viewing.tier(),
    };
    if send_relayed(&to_peer, &masks, &opened).await.is_err() {
        return;
    }
    let mut output = RelayedOutput(&to_peer);
    loop {
        for news in viewing.news() {
            if matches!(news, LiveViewEngineMessage::Ended { .. }) {
                let _ = send_relayed(&to_peer, &masks, &news).await;
                return;
            }
            if send_relayed(&to_peer, &masks, &news).await.is_err() {
                return;
            }
        }
        if viewing.send_due(&mut output).await.is_err() {
            return;
        }
        let incoming = tokio::select! {
            biased;
            () = viewing.changed() => None,
            message = from_peer.recv() => match message {
                Some(text) => Some(text),
                None => return,
            }
        };
        if let Some(text) = incoming
            && let Some(answer) = received(&mut viewing, text.as_bytes(), &person, role).await
            && send_relayed(&to_peer, &masks, &error_message(&answer))
                .await
                .is_err()
        {
            return;
        }
    }
}

async fn send_relayed(
    to_peer: &mpsc::Sender<String>,
    masks: &Masks,
    message: &LiveViewEngineMessage,
) -> Result<(), ()> {
    let line = serde_json::to_vec(message).expect("invariant: an engine message encodes");
    let Some(line) = masks.apply_json_line_if_live(line, Scope::Returned) else {
        return Err(());
    };
    let text = String::from_utf8(line).expect("invariant: a masked message is JSON");
    to_peer.send(text).await.map_err(|_| ())
}

struct RelayedOutput<'a>(&'a mpsc::Sender<String>);

impl VideoOutput for RelayedOutput<'_> {
    fn send<'a>(&'a mut self, frame: &'a Frame) -> Watching<'a, Result<(), WatchFailure>> {
        Box::pin(async move {
            self.0
                .send(frame.text().to_string())
                .await
                .map_err(|_| WatchFailure::ViewerGone)
        })
    }
}
