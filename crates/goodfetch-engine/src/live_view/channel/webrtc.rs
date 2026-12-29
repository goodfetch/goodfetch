//! Per-viewer Live view WebRTC state machine and silent JPEG fallback
//! adapter for a Live view channel (ADRs 0031, 0127 and 0130).

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::live_view::{LiveViewIceServer, LiveViewSignal};

use super::super::{
    Diagnosis, VideoOutput, Viewing, WatchFailure, WebRtcEvent, WebRtcFailure, WebRtcPeer,
    WebRtcPeerFactory, WebRtcSessionConfig,
};
use crate::clock::Clock;
use crate::tasks::TaskStarter;

/// Channel-scoped WebRTC settings and handles passed to the watch loop.
pub(super) struct WebRtcContext<'a> {
    pub(super) factory: Option<Arc<dyn WebRtcPeerFactory>>,
    pub(super) ice_servers: &'a [LiveViewIceServer],
    pub(super) local_ip: Option<IpAddr>,
    pub(super) connect_timeout: Duration,
    pub(super) clock: Clock,
    pub(super) tasks: TaskStarter,
}

/// Per-viewer WebRTC state inside the watch loop.
pub(super) enum WebRtcState {
    /// Viewer has not negotiated WebRTC; frames travel as JPEG over the
    /// channel with zero WebRTC overhead.
    Inactive,
    /// Viewer initiated WebRTC; ICE + DTLS negotiation is underway and JPEG
    /// frames wait for connection or fallback.
    Connecting(Box<dyn WebRtcPeer>),
    /// WebRTC is connected; frames are encoded to VP8 and transmitted over
    /// RTP/SRTP rather than JPEG over WebSocket.
    Connected {
        peer: Box<dyn WebRtcPeer>,
        last_sent_frame: u64,
    },
    /// WebRTC failed or is unavailable in this composition; frames travel as
    /// JPEG over the channel and any trailing viewer signals are ignored.
    Fallback,
}

impl WebRtcState {
    pub(super) fn is_active(&self) -> bool {
        matches!(self, Self::Connecting(_) | Self::Connected { .. })
    }

    pub(super) async fn poll_event(&mut self) -> Result<WebRtcEvent, WebRtcFailure> {
        match self {
            Self::Connecting(peer) | Self::Connected { peer, .. } => peer.poll_event().await,
            Self::Inactive | Self::Fallback => std::future::pending().await,
        }
    }

    pub(super) fn mark_connected(&mut self) {
        let current = std::mem::replace(self, Self::Inactive);
        if let Self::Connecting(peer) = current {
            *self = Self::Connected {
                peer,
                last_sent_frame: 0,
            };
        } else {
            *self = current;
        }
    }

    /// Drops the WebRTC peer on any [`WebRtcFailure`], logs `Unrecognized` at
    /// `warn` (ADR 0127), and resumes JPEG delivery without sending an error
    /// to the viewer.
    pub(super) fn fall_back_to_jpeg(&mut self, viewing: &mut Viewing, failure: &WebRtcFailure) {
        match failure {
            WebRtcFailure::Unrecognized(_) => {
                tracing::warn!(
                    %failure,
                    "Live view WebRTC peer failed with an unrecognized error; falling back to JPEG"
                );
            }
            _ => {
                tracing::debug!(%failure, "Live view WebRTC peer failed; falling back to JPEG");
            }
        }
        *self = Self::Fallback;
        viewing.resume_jpeg_fallback();
    }

    /// Sends the next due frame either as JPEG over `output` or as VP8 over
    /// the active WebRTC peer, falling back silently to JPEG on encoder or
    /// transport failure.
    pub(super) async fn send_due_frame(
        &mut self,
        viewing: &mut Viewing,
        output: &mut impl VideoOutput,
    ) -> Result<(), WatchFailure> {
        match self {
            Self::Inactive | Self::Fallback => viewing.send_due(output).await,
            Self::Connecting(_) => Ok(()),
            Self::Connected {
                peer,
                last_sent_frame,
            } => {
                let Some(frame) = viewing.newest_frame_after(*last_sent_frame) else {
                    return Ok(());
                };
                *last_sent_frame = frame.number;
                let result = match frame.jpeg_bytes() {
                    Some(jpeg) => peer.send_frame(jpeg).await,
                    None => Err(WebRtcFailure::EncoderFailed(Diagnosis::new(
                        "Live view screencast frame is not valid base64",
                    ))),
                };
                if let Err(failure) = result {
                    self.fall_back_to_jpeg(viewing, &failure);
                    return viewing.send_due(output).await;
                }
                Ok(())
            }
        }
    }

    /// Handles a viewer's `signal` message, starting a WebRTC peer on the
    /// first signal or falling back silently to JPEG on any peer failure.
    pub(super) async fn handle_signal(
        &mut self,
        viewing: &mut Viewing,
        signal: LiveViewSignal,
        ctx: &WebRtcContext<'_>,
    ) {
        match self {
            Self::Inactive => {
                let Some(factory) = &ctx.factory else {
                    tracing::debug!(
                        "Live view WebRTC peer factory is not composed; staying on JPEG"
                    );
                    *self = Self::Fallback;
                    viewing.resume_jpeg_fallback();
                    return;
                };
                let config = WebRtcSessionConfig {
                    ice_servers: ctx.ice_servers.to_vec(),
                    local_ip: ctx.local_ip,
                    connect_timeout: ctx.connect_timeout,
                    clock: ctx.clock,
                    tasks: ctx.tasks.clone(),
                };
                match factory.open(config).await {
                    Ok(mut peer) => match peer.accept_signal(signal).await {
                        Ok(()) => *self = Self::Connecting(peer),
                        Err(failure) => self.fall_back_to_jpeg(viewing, &failure),
                    },
                    Err(failure) => self.fall_back_to_jpeg(viewing, &failure),
                }
            }
            Self::Connecting(peer) | Self::Connected { peer, .. } => {
                if let Err(failure) = peer.accept_signal(signal).await {
                    self.fall_back_to_jpeg(viewing, &failure);
                }
            }
            Self::Fallback => {}
        }
    }
}
