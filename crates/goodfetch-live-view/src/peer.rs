//! Sans-IO `str0m` WebRTC peer wired through `goodfetch_engine::transport`,
//! `goodfetch_engine::clock::Clock`, and `goodfetch_engine::tasks::TaskStarter`
//! (ADRs 0031, 0043, 0059, 0060 and 0130).

use std::collections::VecDeque;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::live_view::{
    Watching, WebRtcEvent, WebRtcFailure, WebRtcPeer, WebRtcPeerFactory, WebRtcSessionConfig,
};
use goodfetch_engine::transport::{UdpSocket, bind_udp};
use goodfetch_protocol::live_view::LiveViewSignal;
use str0m::change::SdpOffer;
use str0m::format::Codec;
use str0m::media::{MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive, Transmit};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use crate::stun;
use crate::translate::{PeerSourceError, translate_peer_error};
use crate::vp8::{EncodedVp8Frame, Vp8Encoder, Vp8Error};

/// Bounded mailbox depth for the single-threaded VP8 encoder actor (at most
/// one frame is awaited at a time per viewer).
const ENCODER_MAILBOX_CAPACITY: usize = 4;

/// Maximum UDP datagram buffer size read from the ICE socket.
const UDP_RECV_BUFFER: usize = 65_536;

/// Request sent to the per-peer single-threaded VP8 encoder actor.
struct EncodeRequest {
    jpeg: Vec<u8>,
    force_keyframe: bool,
    reply: oneshot::Sender<Result<EncodedVp8Frame, Vp8Error>>,
}

/// Factory registered in `Contribution::with_live_view_webrtc`.
pub(crate) struct Str0mPeerFactory;

impl WebRtcPeerFactory for Str0mPeerFactory {
    fn open(
        &self,
        config: WebRtcSessionConfig,
    ) -> Watching<'_, Result<Box<dyn WebRtcPeer>, WebRtcFailure>> {
        Box::pin(async move {
            let peer = Str0mPeer::open(config).await?;
            Ok(Box::new(peer) as Box<dyn WebRtcPeer>)
        })
    }
}

/// Resolves the host-candidate UDP bind IP from the accepted channel socket's
/// local address, unmapping IPv4-mapped IPv6 addresses (`::ffff:x.x.x.x`) and
/// avoiding unspecified addresses (`0.0.0.0` / `::`).
fn resolve_bind_ip(local_ip: Option<IpAddr>) -> IpAddr {
    local_ip
        .map(|ip| match ip {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
            IpAddr::V4(v4) => IpAddr::V4(v4),
        })
        .filter(|ip| !ip.is_unspecified())
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST))
}

/// Returns whether a UDP `send_to` failure reflects an unreachable or
/// unroutable remote ICE candidate (including `InvalidInput` /
/// `AddrNotAvailable` when a loopback-bound socket attempts to send to a
/// non-loopback candidate) rather than a fatal local socket failure.
fn is_ignorable_udp_send_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::HostUnreachable
            | ErrorKind::NetworkUnreachable
            | ErrorKind::ConnectionRefused
            | ErrorKind::InvalidInput
            | ErrorKind::AddrNotAvailable
    )
}

/// One viewer's active `str0m` WebRTC peer.
pub(crate) struct Str0mPeer {
    rtc: Box<Rtc>,
    socket: UdpSocket,
    local_addr: SocketAddr,
    clock: Clock,
    start_instant: Instant,
    connect_timeout: std::time::Duration,
    connect_deadline: Instant,
    next_timeout: Instant,
    connected: bool,
    notified_connected: bool,
    video_track: Option<(Mid, Pt)>,
    last_rtp_ticks: u64,
    force_keyframe: bool,
    last_jpeg: Option<Vec<u8>>,
    pending_events: VecDeque<WebRtcEvent>,
    pending_transmits: VecDeque<Transmit>,
    pending_keyframe_encode: Option<oneshot::Receiver<Result<EncodedVp8Frame, Vp8Error>>>,
    encoder_tx: mpsc::Sender<EncodeRequest>,
    recv_buf: Vec<u8>,
}

impl Str0mPeer {
    async fn open(config: WebRtcSessionConfig) -> Result<Self, WebRtcFailure> {
        let bind_ip = resolve_bind_ip(config.local_ip);
        let socket = bind_udp(SocketAddr::new(bind_ip, 0))
            .await
            .map_err(|err| translate_peer_error(&PeerSourceError::Socket(err)))?;
        let local_addr = socket
            .local_address()
            .map_err(|err| translate_peer_error(&PeerSourceError::Socket(err)))?;

        let (encoder_tx, encoder_rx) = mpsc::channel::<EncodeRequest>(ENCODER_MAILBOX_CAPACITY);
        let mut encoder = Vp8Encoder::default();
        config
            .tasks
            .actor("gf-vp8-enc", encoder_rx, move |batch| {
                for request in batch {
                    if request.reply.is_closed() {
                        continue;
                    }
                    let frame = encoder.encode_jpeg(&request.jpeg, request.force_keyframe);
                    let _ = request.reply.send(frame);
                }
            })
            .map_err(|err| {
                translate_peer_error(&PeerSourceError::Encoder(Vp8Error::Libvpx {
                    stage: "actor",
                    code: -1,
                    message: err.to_string(),
                }))
            })?;

        let start_instant = config.clock.now();
        let crypto = Arc::new(str0m::crypto::from_feature_flags());
        let mut rtc = Box::new(
            RtcConfig::new()
                .clear_codecs()
                .enable_vp8(true)
                .set_crypto_provider(crypto)
                .build(start_instant.into_std()),
        );

        let host_candidate = Candidate::host(local_addr, "udp")
            .map_err(|err| translate_peer_error(&PeerSourceError::Rtc(err.into())))?;
        rtc.add_local_candidate(host_candidate);

        if !config.ice_servers.is_empty() {
            let stun_budget = config.connect_timeout / 4;
            let srflx_addrs = stun::gather_srflx(
                &socket,
                local_addr,
                &config.ice_servers,
                config.clock,
                stun_budget,
            )
            .await;
            for srflx in srflx_addrs {
                if let Ok(candidate) = Candidate::server_reflexive(srflx, local_addr, "udp") {
                    rtc.add_local_candidate(candidate);
                }
            }
        }

        let connect_deadline = goodfetch_engine::waits::saturating_deadline(
            config.clock.now(),
            config.connect_timeout,
        );

        let mut peer = Self {
            rtc,
            socket,
            local_addr,
            clock: config.clock,
            start_instant,
            connect_timeout: config.connect_timeout,
            connect_deadline,
            next_timeout: start_instant,
            connected: false,
            notified_connected: false,
            video_track: None,
            last_rtp_ticks: 0,
            force_keyframe: true,
            last_jpeg: None,
            pending_events: VecDeque::new(),
            pending_transmits: VecDeque::new(),
            pending_keyframe_encode: None,
            encoder_tx,
            recv_buf: vec![0_u8; UDP_RECV_BUFFER],
        };
        peer.drain_and_flush().await?;
        Ok(peer)
    }

    /// Synchronously drains `str0m`'s output queue until `Output::Timeout`,
    /// buffering outgoing datagrams in `pending_transmits` so `str0m`'s
    /// single-mutation invariant is never broken across `.await` cancellation.
    fn drain_rtc_outputs(&mut self) -> Result<(), WebRtcFailure> {
        loop {
            match self
                .rtc
                .poll_output()
                .map_err(|err| translate_peer_error(&PeerSourceError::Rtc(err)))?
            {
                Output::Timeout(when) => {
                    self.next_timeout = Instant::from_std(when);
                    return Ok(());
                }
                Output::Transmit(transmit) => {
                    self.pending_transmits.push_back(transmit);
                }
                Output::Event(event) => {
                    self.handle_event(event)?;
                }
            }
        }
    }

    /// Sends buffered outgoing UDP datagrams in FIFO order.
    ///
    /// Strictly cancel-safe: peeks the head transmit before `.await` and pops
    /// it only after `send_to` completes. Per-candidate unreachable errors are
    /// logged at `debug` and ignored rather than tearing down the peer.
    async fn flush_transmits(&mut self) -> Result<(), WebRtcFailure> {
        while let Some(transmit) = self.pending_transmits.front() {
            let destination = transmit.destination;
            let result = self.socket.send_to(&transmit.contents, destination).await;
            self.pending_transmits.pop_front();
            if let Err(err) = result {
                if is_ignorable_udp_send_error(&err) {
                    tracing::debug!(
                        %err,
                        %destination,
                        "ignoring per-candidate UDP send error"
                    );
                } else {
                    return Err(translate_peer_error(&PeerSourceError::Socket(err)));
                }
            }
        }
        Ok(())
    }

    async fn drain_and_flush(&mut self) -> Result<(), WebRtcFailure> {
        self.drain_rtc_outputs()?;
        self.flush_transmits().await
    }

    fn handle_event(&mut self, event: Event) -> Result<(), WebRtcFailure> {
        match event {
            Event::Connected => {
                self.connected = true;
                self.maybe_notify_connected();
            }
            Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                return Err(translate_peer_error(&PeerSourceError::IceDisconnected));
            }
            Event::Closed => {
                return Err(translate_peer_error(&PeerSourceError::PeerClosed));
            }
            Event::MediaAdded(added) => {
                if added.kind == MediaKind::Video && added.direction.is_sending() {
                    self.select_vp8_track(added.mid);
                    self.maybe_notify_connected();
                }
            }
            Event::KeyframeRequest(_) => {
                self.force_keyframe = true;
            }
            _ => {}
        }
        Ok(())
    }

    fn maybe_notify_connected(&mut self) {
        if self.connected && !self.notified_connected && self.video_track.is_some() {
            self.notified_connected = true;
            self.pending_events.push_back(WebRtcEvent::Connected);
        }
    }

    fn select_vp8_track(&mut self, mid: Mid) {
        let Some(writer) = self.rtc.writer(mid) else {
            return;
        };
        if let Some(params) = writer
            .payload_params()
            .find(|params| params.spec().codec == Codec::Vp8)
        {
            self.video_track = Some((mid, params.pt()));
        }
    }

    async fn accept_offer(&mut self, sdp: &str) -> Result<(), WebRtcFailure> {
        let offer = SdpOffer::from_sdp_string(sdp)
            .map_err(|err| translate_peer_error(&PeerSourceError::Rtc(err.into())))?;
        let now = self.clock.now();
        self.rtc
            .handle_input(Input::Timeout(now.into_std()))
            .map_err(|err| translate_peer_error(&PeerSourceError::Rtc(err)))?;
        self.drain_rtc_outputs()?;
        let answer = self
            .rtc
            .sdp_api()
            .accept_offer(offer)
            .map_err(|err| translate_peer_error(&PeerSourceError::Rtc(err)))?;
        let answer_sdp = answer.to_sdp_string();
        self.drain_rtc_outputs()?;
        if self.video_track.is_none() {
            for mid_str in answer_sdp
                .lines()
                .filter_map(|line| line.trim().strip_prefix("a=mid:"))
            {
                let mid = Mid::from(mid_str);
                let is_sending_video = self.rtc.media(mid).is_some_and(|media| {
                    !media.disabled()
                        && !media.stopped()
                        && media.kind() == MediaKind::Video
                        && media.direction().is_sending()
                });
                if is_sending_video {
                    self.select_vp8_track(mid);
                    if self.video_track.is_some() {
                        break;
                    }
                }
            }
        }
        if self.video_track.is_none() {
            return Err(translate_peer_error(&PeerSourceError::NoVideoTrack));
        }
        self.flush_transmits().await?;
        self.connect_deadline =
            goodfetch_engine::waits::saturating_deadline(self.clock.now(), self.connect_timeout);
        self.pending_events
            .push_back(WebRtcEvent::Signal(LiveViewSignal::Answer {
                sdp: answer_sdp,
            }));
        Ok(())
    }

    async fn accept_candidate(&mut self, raw: &str) -> Result<(), WebRtcFailure> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        let line = trimmed.strip_prefix("a=").unwrap_or(trimmed);
        let candidate = match Candidate::from_sdp_string(line) {
            Ok(candidate) => candidate,
            Err(err) => {
                tracing::debug!(
                    %err,
                    "ignoring unparsable or mDNS trickled ICE candidate"
                );
                return Ok(());
            }
        };
        self.rtc.add_remote_candidate(candidate);
        self.drain_and_flush().await
    }

    fn write_encoded_frame(&mut self, encoded: EncodedVp8Frame) -> Result<(), WebRtcFailure> {
        let Some((mid, pt)) = self.video_track else {
            return Err(translate_peer_error(&PeerSourceError::NoVideoTrack));
        };
        let now = self.clock.now();
        let elapsed_ticks = u64::try_from(
            now.saturating_duration_since(self.start_instant)
                .as_micros(),
        )
        .unwrap_or(u64::MAX)
        .saturating_mul(90)
            / 1000;
        let ticks = elapsed_ticks.max(self.last_rtp_ticks.saturating_add(1));
        self.last_rtp_ticks = ticks;

        let Some(writer) = self.rtc.writer(mid) else {
            return Err(translate_peer_error(&PeerSourceError::NoVideoTrack));
        };
        writer
            .write(
                pt,
                now.into_std(),
                MediaTime::from_90khz(ticks),
                encoded.data,
            )
            .map_err(|err| translate_peer_error(&PeerSourceError::Rtc(err)))?;
        self.drain_rtc_outputs()
    }

    async fn encode_and_write(&mut self, jpeg: &[u8]) -> Result<(), WebRtcFailure> {
        if self.video_track.is_none() {
            return Err(translate_peer_error(&PeerSourceError::NoVideoTrack));
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        self.encoder_tx
            .send(EncodeRequest {
                jpeg: jpeg.to_vec(),
                force_keyframe: self.force_keyframe,
                reply: reply_tx,
            })
            .await
            .map_err(|_| {
                translate_peer_error(&PeerSourceError::Encoder(Vp8Error::Libvpx {
                    stage: "actor",
                    code: -1,
                    message: "VP8 encoder actor stopped".to_owned(),
                }))
            })?;
        let encoded = reply_rx
            .await
            .map_err(|_| {
                translate_peer_error(&PeerSourceError::Encoder(Vp8Error::Libvpx {
                    stage: "actor",
                    code: -1,
                    message: "VP8 encoder actor dropped reply".to_owned(),
                }))
            })?
            .map_err(|err| translate_peer_error(&PeerSourceError::Encoder(err)))?;
        self.force_keyframe = false;
        self.write_encoded_frame(encoded)?;
        self.flush_transmits().await
    }

    /// Reserves a slot on the VP8 actor and starts a PLI keyframe re-encode
    /// when connected with a pending keyframe request. Strictly cancel-safe:
    /// dropping `reserve().await` loses no state.
    async fn enqueue_keyframe_if_needed(&mut self) -> Result<(), WebRtcFailure> {
        if self.pending_keyframe_encode.is_some()
            || !self.notified_connected
            || !self.force_keyframe
            || self.last_jpeg.is_none()
        {
            return Ok(());
        }
        if self.video_track.is_none() {
            return Err(translate_peer_error(&PeerSourceError::NoVideoTrack));
        }
        let permit = self.encoder_tx.reserve().await.map_err(|_| {
            translate_peer_error(&PeerSourceError::Encoder(Vp8Error::Libvpx {
                stage: "actor",
                code: -1,
                message: "VP8 encoder actor stopped".to_owned(),
            }))
        })?;
        if let Some(jpeg) = self.last_jpeg.clone() {
            let (reply_tx, reply_rx) = oneshot::channel();
            permit.send(EncodeRequest {
                jpeg,
                force_keyframe: true,
                reply: reply_tx,
            });
            self.pending_keyframe_encode = Some(reply_rx);
            self.force_keyframe = false;
        }
        Ok(())
    }

    /// Applies one completed `poll_event` wake step synchronously, leaving
    /// `str0m` fully drained before any subsequent `.await`.
    fn apply_poll_step(&mut self, step: PollStep) -> Result<(), WebRtcFailure> {
        match step {
            PollStep::KeyframeEncoded(reply) => {
                let encoded = reply
                    .map_err(|_| {
                        translate_peer_error(&PeerSourceError::Encoder(Vp8Error::Libvpx {
                            stage: "actor",
                            code: -1,
                            message: "VP8 encoder actor dropped reply".to_owned(),
                        }))
                    })?
                    .map_err(|err| translate_peer_error(&PeerSourceError::Encoder(err)))?;
                self.write_encoded_frame(encoded)
            }
            PollStep::Timer => {
                let now = self.clock.now();
                if !self.notified_connected && now >= self.connect_deadline {
                    return Err(translate_peer_error(&PeerSourceError::IceTimedOut));
                }
                self.rtc
                    .handle_input(Input::Timeout(now.into_std()))
                    .map_err(|err| translate_peer_error(&PeerSourceError::Rtc(err)))?;
                self.drain_rtc_outputs()
            }
            PollStep::Datagram(Err(io_err)) => {
                Err(translate_peer_error(&PeerSourceError::Socket(io_err)))
            }
            PollStep::Datagram(Ok((len, source))) => {
                let now = self.clock.now().into_std();
                let receive = match Receive::new(
                    Protocol::Udp,
                    source,
                    self.local_addr,
                    &self.recv_buf[..len],
                ) {
                    Ok(receive) => receive,
                    Err(err) => {
                        tracing::debug!(
                            %err,
                            %source,
                            len,
                            "ignoring stray or malformed UDP datagram"
                        );
                        return Ok(());
                    }
                };
                let input = Input::Receive(now, receive);
                if !self.rtc.accepts(&input) {
                    tracing::debug!(
                        %source,
                        len,
                        "ignoring UDP datagram not accepted by WebRTC peer"
                    );
                    return Ok(());
                }
                self.rtc
                    .handle_input(input)
                    .map_err(|err| translate_peer_error(&PeerSourceError::Rtc(err)))?;
                self.drain_rtc_outputs()
            }
        }
    }
}

enum PollStep {
    KeyframeEncoded(Result<Result<EncodedVp8Frame, Vp8Error>, oneshot::error::RecvError>),
    Timer,
    Datagram(std::io::Result<(usize, SocketAddr)>),
}

impl WebRtcPeer for Str0mPeer {
    fn accept_signal(&mut self, signal: LiveViewSignal) -> Watching<'_, Result<(), WebRtcFailure>> {
        Box::pin(async move {
            match signal {
                LiveViewSignal::Offer { sdp } => self.accept_offer(&sdp).await,
                LiveViewSignal::Candidate { candidate } => self.accept_candidate(&candidate).await,
                LiveViewSignal::Answer { .. } => Err(translate_peer_error(&PeerSourceError::Rtc(
                    str0m::RtcError::RemoteSdp("unexpected answer from viewer".to_owned()),
                ))),
            }
        })
    }

    fn poll_event(&mut self) -> Watching<'_, Result<WebRtcEvent, WebRtcFailure>> {
        Box::pin(async move {
            loop {
                self.flush_transmits().await?;
                if let Some(event) = self.pending_events.pop_front() {
                    return Ok(event);
                }
                self.enqueue_keyframe_if_needed().await?;
                let wake_at = if self.notified_connected {
                    self.next_timeout
                } else {
                    self.next_timeout.min(self.connect_deadline)
                };
                let step = tokio::select! {
                    biased;
                    encoded = async {
                        match self.pending_keyframe_encode.as_mut() {
                            Some(rx) => rx.await,
                            None => std::future::pending().await,
                        }
                    }, if self.pending_keyframe_encode.is_some() => {
                        self.pending_keyframe_encode = None;
                        PollStep::KeyframeEncoded(encoded)
                    }
                    () = self.clock.sleep_until(wake_at) => PollStep::Timer,
                    recv = self.socket.recv_from(&mut self.recv_buf) => PollStep::Datagram(recv),
                };
                self.apply_poll_step(step)?;
            }
        })
    }

    fn send_frame<'a>(&'a mut self, jpeg: &'a [u8]) -> Watching<'a, Result<(), WebRtcFailure>> {
        Box::pin(async move {
            self.last_jpeg = Some(jpeg.to_vec());
            if self.pending_keyframe_encode.take().is_some() {
                self.force_keyframe = true;
            }
            self.encode_and_write(jpeg).await
        })
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, ErrorKind};
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
    use std::sync::Arc;
    use std::time::Duration;

    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::live_view::{
        WebRtcEvent, WebRtcFailure, WebRtcPeer, WebRtcPeerFactory as _, WebRtcSessionConfig,
    };
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_engine::transport::{UdpSocket, bind_udp};
    use goodfetch_protocol::live_view::LiveViewSignal;
    use str0m::change::SdpAnswer;
    use str0m::format::Codec;
    use str0m::media::{Direction, MediaKind};
    use str0m::net::{Protocol, Receive};
    use str0m::{Candidate, Event, Input, Output, Rtc, RtcConfig};

    use super::{Str0mPeer, Str0mPeerFactory, is_ignorable_udp_send_error, resolve_bind_ip};
    use crate::vp8::parse_vp8_keyframe_dimensions;
    use crate::vp8::test_helpers::solid_jpeg;

    /// Opens an independent loopback `str0m` viewer peer (optionally advertising
    /// `extra_candidates` before loopback) and completes the SDP offer/answer
    /// exchange with `server_peer`.
    async fn negotiate_loopback_viewer_with_candidates(
        server_peer: &mut dyn WebRtcPeer,
        clock: Clock,
        extra_candidates: &[SocketAddr],
    ) -> (UdpSocket, SocketAddr, Rtc) {
        let viewer_socket = bind_udp(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .await
            .unwrap();
        let viewer_addr = viewer_socket.local_address().unwrap();
        let mut viewer_rtc = RtcConfig::new()
            .clear_codecs()
            .enable_vp8(true)
            .set_crypto_provider(Arc::new(str0m::crypto::from_feature_flags()))
            .build(clock.now().into_std());
        for &candidate in extra_candidates {
            viewer_rtc.add_local_candidate(Candidate::host(candidate, "udp").unwrap());
        }
        viewer_rtc.add_local_candidate(Candidate::host(viewer_addr, "udp").unwrap());

        let mut changes = viewer_rtc.sdp_api();
        let _mid = changes.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        let (offer, pending) = changes.apply().unwrap();

        server_peer
            .accept_signal(LiveViewSignal::Offer {
                sdp: offer.to_sdp_string(),
            })
            .await
            .unwrap();

        let WebRtcEvent::Signal(LiveViewSignal::Answer { sdp: answer_sdp }) =
            server_peer.poll_event().await.unwrap()
        else {
            panic!("expected Signal::Answer after accept_signal(Offer)");
        };
        let answer = SdpAnswer::from_sdp_string(&answer_sdp).unwrap();
        viewer_rtc.sdp_api().accept_answer(pending, answer).unwrap();
        (viewer_socket, viewer_addr, viewer_rtc)
    }

    async fn negotiate_loopback_viewer(
        server_peer: &mut dyn WebRtcPeer,
        clock: Clock,
    ) -> (UdpSocket, SocketAddr, Rtc) {
        negotiate_loopback_viewer_with_candidates(server_peer, clock, &[]).await
    }

    /// Drives both peers concurrently until connected, runs `after_connected`,
    /// sends `jpeg`, and returns the decoded VP8 keyframe dimensions.
    async fn drive_single_keyframe_roundtrip<F>(
        server_peer: &mut dyn WebRtcPeer,
        viewer_socket: &UdpSocket,
        viewer_addr: SocketAddr,
        viewer_rtc: &mut Rtc,
        clock: Clock,
        jpeg: &[u8],
        after_connected: F,
    ) -> (u16, u16)
    where
        F: std::future::Future<Output = ()>,
    {
        let server_task = async {
            let connected = server_peer.poll_event().await.unwrap();
            assert_eq!(connected, WebRtcEvent::Connected);
            after_connected.await;
            server_peer.send_frame(jpeg).await.unwrap();
            // Keep servicing RTCP / pacing until the viewer finishes.
            let _ = tokio::time::timeout(Duration::from_secs(2), server_peer.poll_event()).await;
        };
        let viewer_task =
            drive_viewer_until_vp8_keyframes(viewer_socket, viewer_addr, viewer_rtc, clock, 1);
        tokio::select! {
            dims = viewer_task => dims,
            () = server_task => panic!("server task ended before viewer received VP8 keyframe"),
        }
    }

    /// Drives the remote `str0m` viewer socket until `needed_keyframes` valid
    /// RFC 6386 VP8 keyframes arrive, returning the last keyframe's dimensions.
    async fn drive_viewer_until_vp8_keyframes(
        viewer_socket: &UdpSocket,
        viewer_addr: SocketAddr,
        viewer_rtc: &mut Rtc,
        clock: Clock,
        needed_keyframes: usize,
    ) -> (u16, u16) {
        let mut buf = vec![0_u8; 65_536];
        let deadline = clock.now() + Duration::from_secs(5);
        let mut seen = 0_usize;
        loop {
            let next_timeout = loop {
                match viewer_rtc.poll_output().unwrap() {
                    Output::Timeout(t) => break tokio::time::Instant::from_std(t),
                    Output::Transmit(tx) => {
                        viewer_socket
                            .send_to(&tx.contents, tx.destination)
                            .await
                            .unwrap();
                    }
                    Output::Event(Event::MediaData(data)) => {
                        assert_eq!(data.params.spec().codec, Codec::Vp8);
                        if let Some(dims) = parse_vp8_keyframe_dimensions(&data.data) {
                            seen += 1;
                            if seen >= needed_keyframes {
                                return dims;
                            }
                        }
                    }
                    Output::Event(_) => {}
                }
            };
            assert!(
                clock.now() < deadline,
                "timed out waiting for {needed_keyframes} VP8 keyframe(s) on remote str0m peer (saw {seen})"
            );
            let wake = next_timeout.min(deadline);
            tokio::select! {
                () = clock.sleep_until(wake) => {
                    viewer_rtc.handle_input(Input::Timeout(clock.now().into_std())).unwrap();
                }
                res = viewer_socket.recv_from(&mut buf) => {
                    let (n, src) = res.unwrap();
                    let rx = Receive::new(Protocol::Udp, src, viewer_addr, &buf[..n]).unwrap();
                    viewer_rtc.handle_input(Input::Receive(clock.now().into_std(), rx)).unwrap();
                }
            }
        }
    }

    /// In-process round trip between `Str0mPeer` and an independent `str0m`
    /// remote viewer over loopback `transport::UdpSocket`, proving genuine VP8
    /// keyframe delivery with zero external ICE servers.
    ///
    /// Covers: `story:12-39`
    #[test]
    fn streams_vp8_keyframe_over_loopback_webrtc() {
        goodfetch_test_support::real_time_runtime().block_on(async {
            let owner = TaskOwner::root(BlockingPolicy::Threads);
            let clock = Clock::system();
            let mut server_peer = Str0mPeerFactory
                .open(WebRtcSessionConfig {
                    ice_servers: Vec::new(),
                    local_ip: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                    connect_timeout: Duration::from_secs(5),
                    clock,
                    tasks: (*owner).clone(),
                })
                .await
                .unwrap();

            let (viewer_socket, viewer_addr, mut viewer_rtc) =
                negotiate_loopback_viewer(server_peer.as_mut(), clock).await;

            // Drive both peers concurrently until connected and the viewer
            // receives the decoded VP8 frame carrying RFC 6386 dimensions.
            let jpeg = solid_jpeg(320, 240, 200);
            let dims = drive_single_keyframe_roundtrip(
                server_peer.as_mut(),
                &viewer_socket,
                viewer_addr,
                &mut viewer_rtc,
                clock,
                &jpeg,
                async {},
            )
            .await;
            assert_eq!(dims, (320, 240));
            owner.stop().await;
        });
    }

    /// Refused ICE exchange (viewer never answers UDP checks) times out cleanly
    /// into `WebRtcFailure::IceFailed`, which triggers JPEG fallback.
    ///
    /// Covers: `story:12-39`
    #[test]
    fn refused_ice_exchange_returns_ice_failed() {
        goodfetch_test_support::real_time_runtime().block_on(async {
            let owner = TaskOwner::root(BlockingPolicy::Threads);
            let clock = Clock::system();
            let mut server_peer = Str0mPeerFactory
                .open(WebRtcSessionConfig {
                    ice_servers: Vec::new(),
                    local_ip: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                    connect_timeout: Duration::from_millis(250),
                    clock,
                    tasks: (*owner).clone(),
                })
                .await
                .unwrap();

            // Create a valid viewer offer with an unreachable candidate and
            // drop the viewer socket so ICE connectivity checks never succeed.
            let mut viewer_rtc = RtcConfig::new()
                .clear_codecs()
                .enable_vp8(true)
                .set_crypto_provider(Arc::new(str0m::crypto::from_feature_flags()))
                .build(clock.now().into_std());
            viewer_rtc.add_local_candidate(
                Candidate::host(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9), "udp")
                    .unwrap(),
            );
            let mut changes = viewer_rtc.sdp_api();
            let _mid = changes.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
            let (offer, _pending) = changes.apply().unwrap();

            server_peer
                .accept_signal(LiveViewSignal::Offer {
                    sdp: offer.to_sdp_string(),
                })
                .await
                .unwrap();

            let first = server_peer.poll_event().await.unwrap();
            assert!(matches!(
                first,
                WebRtcEvent::Signal(LiveViewSignal::Answer { .. })
            ));

            let err = server_peer.poll_event().await.unwrap_err();
            assert!(
                matches!(err, WebRtcFailure::IceFailed(_)),
                "expected IceFailed on refused ICE exchange, got {err:?}"
            );
            owner.stop().await;
        });
    }

    #[test]
    fn unmaps_ipv4_mapped_local_ip_before_binding() {
        assert_eq!(
            resolve_bind_ip(Some(IpAddr::V6(Ipv4Addr::LOCALHOST.to_ipv6_mapped()))),
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        );
        assert_eq!(
            resolve_bind_ip(Some(IpAddr::V6(
                Ipv4Addr::new(192, 0, 2, 10).to_ipv6_mapped()
            ))),
            IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10))
        );
        assert_eq!(
            resolve_bind_ip(Some(IpAddr::V6(Ipv4Addr::UNSPECIFIED.to_ipv6_mapped()))),
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        );
        assert_eq!(
            resolve_bind_ip(Some(IpAddr::V6(Ipv6Addr::UNSPECIFIED))),
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        );
        assert_eq!(
            resolve_bind_ip(Some(IpAddr::V6(Ipv6Addr::LOCALHOST))),
            IpAddr::V6(Ipv6Addr::LOCALHOST)
        );
        assert_eq!(resolve_bind_ip(None), IpAddr::V4(Ipv4Addr::LOCALHOST));
    }

    #[test]
    fn classifies_ignorable_per_candidate_udp_send_errors() {
        assert!(is_ignorable_udp_send_error(&io::Error::from(
            ErrorKind::HostUnreachable
        )));
        assert!(is_ignorable_udp_send_error(&io::Error::from(
            ErrorKind::NetworkUnreachable
        )));
        assert!(is_ignorable_udp_send_error(&io::Error::from(
            ErrorKind::ConnectionRefused
        )));
        assert!(is_ignorable_udp_send_error(&io::Error::from(
            ErrorKind::InvalidInput
        )));
        assert!(is_ignorable_udp_send_error(&io::Error::from(
            ErrorKind::AddrNotAvailable
        )));
        assert!(!is_ignorable_udp_send_error(&io::Error::from(
            ErrorKind::PermissionDenied
        )));
        assert!(!is_ignorable_udp_send_error(&io::Error::from(
            ErrorKind::BrokenPipe
        )));
    }

    /// A loopback-bound (`127.0.0.1`) peer must survive per-candidate UDP
    /// `send_to` failures (`EINVAL`/`EADDRNOTAVAIL`/`ENETUNREACH`) toward a
    /// non-local remote candidate (`192.0.2.1`) and still connect over loopback.
    ///
    /// Covers: `story:12-39`
    #[test]
    fn connects_over_loopback_when_offer_includes_non_local_candidate() {
        goodfetch_test_support::real_time_runtime().block_on(async {
            let owner = TaskOwner::root(BlockingPolicy::Threads);
            let clock = Clock::system();
            let mut server_peer = Str0mPeer::open(WebRtcSessionConfig {
                ice_servers: Vec::new(),
                local_ip: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                connect_timeout: Duration::from_secs(5),
                clock,
                tasks: (*owner).clone(),
            })
            .await
            .unwrap();

            // Advertise a non-local RFC 5737 candidate alongside loopback so
            // the 127.0.0.1-bound server socket attempts to send ICE checks to
            // an unroutable remote candidate before/while connecting on loopback.
            let non_local = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 50_000);
            let (viewer_socket, viewer_addr, mut viewer_rtc) =
                negotiate_loopback_viewer_with_candidates(&mut server_peer, clock, &[non_local])
                    .await;

            let jpeg = solid_jpeg(320, 240, 180);
            let dims = drive_single_keyframe_roundtrip(
                &mut server_peer,
                &viewer_socket,
                viewer_addr,
                &mut viewer_rtc,
                clock,
                &jpeg,
                async {},
            )
            .await;
            assert_eq!(dims, (320, 240));
            owner.stop().await;
        });
    }

    /// Forged stray DTLS fatal alert datagrams from an unrelated UDP socket
    /// must be rejected by `Rtc::accepts` before reaching `Rtc::handle_input`,
    /// leaving the real viewer's WebRTC connection unaffected.
    ///
    /// Covers: `story:12-39`
    #[test]
    fn ignores_forged_dtls_fatal_alert_from_unrelated_udp_socket() {
        // DTLS 1.2 Alert record (type 21, version 0xfefd, epoch 0, seq 0, len 2):
        // level = fatal (2), description = handshake_failure (40).
        const FORGED_DTLS_FATAL_ALERT: &[u8] = &[
            0x15, 0xfe, 0xfd, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x02,
            0x28,
        ];

        goodfetch_test_support::real_time_runtime().block_on(async {
            let owner = TaskOwner::root(BlockingPolicy::Threads);
            let clock = Clock::system();
            let mut server_peer = Str0mPeer::open(WebRtcSessionConfig {
                ice_servers: Vec::new(),
                local_ip: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                connect_timeout: Duration::from_secs(5),
                clock,
                tasks: (*owner).clone(),
            })
            .await
            .unwrap();
            let server_addr = server_peer.local_addr;

            let (viewer_socket, viewer_addr, mut viewer_rtc) =
                negotiate_loopback_viewer(&mut server_peer, clock).await;

            // Unrelated local UDP socket sends a forged DTLS fatal alert while
            // the peer is negotiating and again once connected.
            let forged_socket = bind_udp(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
                .await
                .unwrap();
            forged_socket
                .send_to(FORGED_DTLS_FATAL_ALERT, server_addr)
                .await
                .unwrap();

            // Service incoming UDP on the server peer briefly so the forged
            // packet is guaranteed to be read before the legitimate handshake.
            if let Ok(result) =
                tokio::time::timeout(Duration::from_millis(50), server_peer.poll_event()).await
            {
                let event = result.expect("forged DTLS fatal alert must not fail peer");
                panic!("unexpected event from forged DTLS fatal alert: {event:?}");
            }

            let jpeg = solid_jpeg(320, 240, 120);
            let dims = drive_single_keyframe_roundtrip(
                &mut server_peer,
                &viewer_socket,
                viewer_addr,
                &mut viewer_rtc,
                clock,
                &jpeg,
                async {
                    forged_socket
                        .send_to(FORGED_DTLS_FATAL_ALERT, server_addr)
                        .await
                        .unwrap();
                },
            )
            .await;
            assert_eq!(dims, (320, 240));
            owner.stop().await;
        });
    }

    #[test]
    fn ignores_mdns_local_and_unparsable_trickled_candidates() {
        goodfetch_test_support::real_time_runtime().block_on(async {
            let owner = TaskOwner::root(BlockingPolicy::Threads);
            let clock = Clock::system();
            let mut server_peer = Str0mPeer::open(WebRtcSessionConfig {
                ice_servers: Vec::new(),
                local_ip: Some(IpAddr::V6(Ipv4Addr::LOCALHOST.to_ipv6_mapped())),
                connect_timeout: Duration::from_secs(5),
                clock,
                tasks: (*owner).clone(),
            })
            .await
            .unwrap();
            assert!(
                server_peer.local_addr.is_ipv4(),
                "IPv4-mapped local_ip must bind an IPv4 UDP socket, got {}",
                server_peer.local_addr
            );

            // Browser-style mDNS `.local` candidate and malformed/garbage
            // candidate lines must be ignored cleanly rather than failing the peer.
            server_peer
                .accept_signal(LiveViewSignal::Candidate {
                    candidate: "candidate:1234 1 udp 2122260223 12345678-1234-1234-1234-1234567890ab.local 54321 typ host".to_owned(),
                })
                .await
                .unwrap();
            server_peer
                .accept_signal(LiveViewSignal::Candidate {
                    candidate: "not a valid ice candidate line".to_owned(),
                })
                .await
                .unwrap();

            owner.stop().await;
        });
    }

    #[test]
    fn accept_offer_rejects_offer_without_sending_vp8_video_track() {
        goodfetch_test_support::real_time_runtime().block_on(async {
            let owner = TaskOwner::root(BlockingPolicy::Threads);
            let clock = Clock::system();

            // Case 1: viewer offers video as `SendOnly` (so server answer is
            // `RecvOnly` — still carries `m=video` and `VP8/90000`, yet
            // `self.video_track` is `None` because server is not sending!).
            let mut server_peer = Str0mPeerFactory
                .open(WebRtcSessionConfig {
                    ice_servers: Vec::new(),
                    local_ip: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                    connect_timeout: Duration::from_secs(5),
                    clock,
                    tasks: (*owner).clone(),
                })
                .await
                .unwrap();
            let mut viewer_rtc = RtcConfig::new()
                .clear_codecs()
                .enable_vp8(true)
                .set_crypto_provider(Arc::new(str0m::crypto::from_feature_flags()))
                .build(clock.now().into_std());
            viewer_rtc.add_local_candidate(
                Candidate::host(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9), "udp")
                    .unwrap(),
            );
            let mut changes = viewer_rtc.sdp_api();
            let _mid = changes.add_media(MediaKind::Video, Direction::SendOnly, None, None, None);
            let (sendonly_offer, _) = changes.apply().unwrap();

            let err = server_peer
                .accept_signal(LiveViewSignal::Offer {
                    sdp: sendonly_offer.to_sdp_string(),
                })
                .await
                .unwrap_err();
            assert!(
                matches!(err, WebRtcFailure::SdpRejected(_)),
                "sendonly viewer video offer must be rejected as SdpRejected, got {err:?}"
            );

            // Case 2: audio-only offer.
            let mut server_peer_audio = Str0mPeerFactory
                .open(WebRtcSessionConfig {
                    ice_servers: Vec::new(),
                    local_ip: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                    connect_timeout: Duration::from_secs(5),
                    clock,
                    tasks: (*owner).clone(),
                })
                .await
                .unwrap();
            let mut audio_rtc = RtcConfig::new()
                .set_crypto_provider(Arc::new(str0m::crypto::from_feature_flags()))
                .build(clock.now().into_std());
            audio_rtc.add_local_candidate(
                Candidate::host(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9), "udp")
                    .unwrap(),
            );
            let mut changes = audio_rtc.sdp_api();
            let _mid = changes.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None);
            let (audio_offer, _) = changes.apply().unwrap();

            let err = server_peer_audio
                .accept_signal(LiveViewSignal::Offer {
                    sdp: audio_offer.to_sdp_string(),
                })
                .await
                .unwrap_err();
            assert!(
                matches!(err, WebRtcFailure::SdpRejected(_)),
                "audio-only offer must be rejected as SdpRejected, got {err:?}"
            );

            owner.stop().await;
        });
    }

    #[test]
    fn ignores_stray_udp_datagrams_and_is_cancel_safe_across_poll_event_cancellations() {
        goodfetch_test_support::real_time_runtime().block_on(async {
            let owner = TaskOwner::root(BlockingPolicy::Threads);
            let clock = Clock::system();
            let mut server_peer = Str0mPeer::open(WebRtcSessionConfig {
                ice_servers: Vec::new(),
                local_ip: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                connect_timeout: Duration::from_secs(5),
                clock,
                tasks: (*owner).clone(),
            })
            .await
            .unwrap();
            let server_addr = server_peer.local_addr;

            // Send stray / malformed UDP datagrams to the server peer before
            // and during negotiation.
            let stray = bind_udp(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
                .await
                .unwrap();
            stray.send_to(b"\x00\x01bad", server_addr).await.unwrap();
            stray.send_to(b"stray-udp-garbage", server_addr).await.unwrap();

            let (viewer_socket, viewer_addr, mut viewer_rtc) =
                negotiate_loopback_viewer(&mut server_peer, clock).await;

            let jpeg = solid_jpeg(240, 160, 140);
            let server_task = async {
                // Repeatedly cancel `poll_event()` via short select timeouts
                // during ICE+DTLS handshake and post-connect PLI re-encode to
                // verify strict cancel safety.
                let connected = loop {
                    tokio::select! {
                        biased;
                        ev = server_peer.poll_event() => break ev.unwrap(),
                        () = clock.sleep(Duration::from_millis(2)) => {}
                    }
                };
                assert_eq!(connected, WebRtcEvent::Connected);
                server_peer.send_frame(&jpeg).await.unwrap();
                // Trigger a PLI-style keyframe re-encode while repeatedly
                // cancelling `poll_event()` on a tight cadence.
                server_peer.force_keyframe = true;
                for _ in 0..200 {
                    tokio::select! {
                        biased;
                        res = server_peer.poll_event() => {
                            let _ = res.unwrap();
                        }
                        () = clock.sleep(Duration::from_millis(2)) => {}
                    }
                }
            };
            let viewer_task = drive_viewer_until_vp8_keyframes(
                &viewer_socket,
                viewer_addr,
                &mut viewer_rtc,
                clock,
                2,
            );

            let dims = tokio::select! {
                dims = viewer_task => dims,
                () = server_task => panic!("server task ended before viewer received both VP8 keyframes"),
            };
            assert_eq!(dims, (240, 160));
            owner.stop().await;
        });
    }
}
