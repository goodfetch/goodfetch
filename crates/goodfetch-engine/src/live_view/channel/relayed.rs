//! Peer-link and private-endpoint relayed Live view channels (ADRs 0031 and 0055).

use std::future::Future;
use std::sync::Arc;

use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{Sink, SinkExt as _, Stream, StreamExt as _};
use goodfetch_protocol::live_view::{LiveViewEnd, LiveViewEngineMessage, LiveViewScreen};
use goodfetch_protocol::page::SessionId;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::{Error, Message};

use super::super::{Frame, LiveView, VideoOutput, ViewerRole, WatchFailure, Watching};
use super::{Admission, Channel, end_channel, error_message, received, refusal, wait_grant_close};
use crate::engine_context::LiveViewRelay;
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

/// Bridges a viewer WebSocket with a relayed [`LiveViewRelay`] (Group member
/// peer link or local Attached engine private endpoint, ADRs 0031 and 0055).
///
/// Races the bidirectional pump against `closing` and `grant_close_rx` so
/// Daemon shutdown, grant revocation, and TTL expiry preempt immediately even
/// when `relay.to_owner` is full or the viewer is stalled.
pub(super) async fn relay_websocket<S>(
    channel: &Channel,
    mut relay: LiveViewRelay,
    sink: &mut SplitSink<S, Message>,
    stream: &mut SplitStream<S>,
    closing: impl Future<Output = ()>,
    grant_close_rx: Option<oneshot::Receiver<LiveViewEnd>>,
) where
    S: Stream<Item = Result<Message, Error>> + Sink<Message, Error = Error> + Unpin,
{
    let ending = {
        let bridged = bridge_relay(&mut relay, sink, stream);
        tokio::select! {
            biased;
            () = closing => Some(LiveViewEnd::DaemonStopping),
            reason = wait_grant_close(grant_close_rx) => Some(reason),
            () = bridged => None,
        }
    };
    drop(relay);
    match ending {
        Some(reason) => {
            let last = LiveViewEngineMessage::Ended { reason };
            end_channel(channel, sink, stream, Some(last)).await;
        }
        None => {
            let _ = sink.close().await;
        }
    }
}

/// Pumps messages between `relay` and the viewer WebSocket without starving
/// `relay.from_owner` when `relay.to_owner` is full (cancel-safe `reserve`).
async fn bridge_relay<S>(
    relay: &mut LiveViewRelay,
    sink: &mut SplitSink<S, Message>,
    stream: &mut SplitStream<S>,
) where
    S: Stream<Item = Result<Message, Error>> + Sink<Message, Error = Error> + Unpin,
{
    let mut pending_to_owner: Option<String> = None;
    loop {
        tokio::select! {
            biased;
            from_owner = relay.from_owner.recv() => match from_owner {
                Some(text) => {
                    if sink.send(Message::text(text)).await.is_err() {
                        return;
                    }
                }
                None => return,
            },
            permit = relay.to_owner.reserve(), if pending_to_owner.is_some() => {
                let Ok(permit) = permit else {
                    return;
                };
                if let Some(text) = pending_to_owner.take() {
                    permit.send(text);
                }
            }
            from_viewer = stream.next(), if pending_to_owner.is_none() => match from_viewer {
                Some(Ok(Message::Text(text))) => {
                    match relay.to_owner.try_send(text.to_string()) {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Full(text)) => {
                            pending_to_owner = Some(text);
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => return,
                    }
                }
                Some(Ok(Message::Binary(bytes))) => {
                    let Ok(text) = String::from_utf8(bytes.to_vec()) else {
                        return;
                    };
                    match relay.to_owner.try_send(text) {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Full(text)) => {
                            pending_to_owner = Some(text);
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => return,
                    }
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
                Some(Ok(Message::Close(_)) | Err(_)) | None => return,
            }
        }
    }
}
