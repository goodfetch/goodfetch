//! Sans-IO `str0m` WebRTC peer wired through `goodfetch_engine::transport`,
//! `goodfetch_engine::clock::Clock`, and `goodfetch_engine::tasks::TaskStarter`
//! (ADRs 0031, 0043, 0059, 0060 and 0130).

use std::collections::VecDeque;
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
use str0m::net::{Protocol, Receive};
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

/// One viewer's active `str0m` WebRTC peer.
pub(crate) struct Str0mPeer {
    rtc: Box<Rtc>,
    socket: UdpSocket,
    local_addr: SocketAddr,
    clock: Clock,
    start_instant: Instant,
    connect_deadline: Instant,
    next_timeout: Instant,
    connected: bool,
    notified_connected: bool,
    video_track: Option<(Mid, Pt)>,
    last_rtp_ticks: u64,
    force_keyframe: bool,
    last_jpeg: Option<Vec<u8>>,
    pending_events: VecDeque<WebRtcEvent>,
    encoder_tx: mpsc::Sender<EncodeRequest>,
    recv_buf: Vec<u8>,
}

impl Str0mPeer {
    async fn open(config: WebRtcSessionConfig) -> Result<Self, WebRtcFailure> {
        let bind_ip = config
            .local_ip
            .filter(|ip| !ip.is_unspecified())
            .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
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

        let connect_deadline =
            goodfetch_engine::waits::saturating_deadline(start_instant, config.connect_timeout);

        let mut peer = Self {
            rtc,
            socket,
            local_addr,
            clock: config.clock,
            start_instant,
            connect_deadline,
            next_timeout: start_instant,
            connected: false,
            notified_connected: false,
            video_track: None,
            last_rtp_ticks: 0,
            force_keyframe: true,
            last_jpeg: None,
            pending_events: VecDeque::new(),
            encoder_tx,
            recv_buf: vec![0_u8; UDP_RECV_BUFFER],
        };
        peer.drain_outputs().await?;
        Ok(peer)
    }

    /// Drains `str0m`'s output queue until `Output::Timeout` (honoring str0m's
    /// single-mutation invariant).
    async fn drain_outputs(&mut self) -> Result<(), WebRtcFailure> {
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
                    self.socket
                        .send_to(&transmit.contents, transmit.destination)
                        .await
                        .map_err(|err| translate_peer_error(&PeerSourceError::Socket(err)))?;
                }
                Output::Event(event) => {
                    self.handle_event(event)?;
                }
            }
        }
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
        let answer = self
            .rtc
            .sdp_api()
            .accept_offer(offer)
            .map_err(|err| translate_peer_error(&PeerSourceError::Rtc(err)))?;
        let answer_sdp = answer.to_sdp_string();
        let has_vp8_video = answer_sdp.contains("m=video ") && answer_sdp.contains("VP8/90000");
        if !has_vp8_video {
            return Err(translate_peer_error(&PeerSourceError::NoVideoTrack));
        }
        self.drain_outputs().await?;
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
        let candidate = Candidate::from_sdp_string(line)
            .map_err(|err| translate_peer_error(&PeerSourceError::Rtc(err.into())))?;
        self.rtc.add_remote_candidate(candidate);
        self.drain_outputs().await
    }

    async fn encode_and_write(&mut self, jpeg: &[u8]) -> Result<(), WebRtcFailure> {
        let Some((mid, pt)) = self.video_track else {
            return Err(translate_peer_error(&PeerSourceError::NoVideoTrack));
        };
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
        self.drain_outputs().await
    }
}

enum PollStep {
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
                if let Some(event) = self.pending_events.pop_front() {
                    return Ok(event);
                }
                if self.notified_connected
                    && self.force_keyframe
                    && let Some(jpeg) = self.last_jpeg.clone()
                {
                    self.encode_and_write(&jpeg).await?;
                    continue;
                }
                let wake_at = if self.notified_connected {
                    self.next_timeout
                } else {
                    self.next_timeout.min(self.connect_deadline)
                };
                let step = tokio::select! {
                    biased;
                    () = self.clock.sleep_until(wake_at) => PollStep::Timer,
                    recv = self.socket.recv_from(&mut self.recv_buf) => PollStep::Datagram(recv),
                };
                match step {
                    PollStep::Timer => {
                        let now = self.clock.now();
                        if !self.notified_connected && now >= self.connect_deadline {
                            return Err(translate_peer_error(&PeerSourceError::IceTimedOut));
                        }
                        self.rtc
                            .handle_input(Input::Timeout(now.into_std()))
                            .map_err(|err| translate_peer_error(&PeerSourceError::Rtc(err)))?;
                        self.drain_outputs().await?;
                    }
                    PollStep::Datagram(Err(io_err)) => {
                        return Err(translate_peer_error(&PeerSourceError::Socket(io_err)));
                    }
                    PollStep::Datagram(Ok((len, source))) => {
                        let now = self.clock.now().into_std();
                        let receive = Receive::new(
                            Protocol::Udp,
                            source,
                            self.local_addr,
                            &self.recv_buf[..len],
                        )
                        .map_err(|err| translate_peer_error(&PeerSourceError::Rtc(err.into())))?;
                        self.rtc
                            .handle_input(Input::Receive(now, receive))
                            .map_err(|err| translate_peer_error(&PeerSourceError::Rtc(err)))?;
                        self.drain_outputs().await?;
                    }
                }
            }
        })
    }

    fn send_frame<'a>(&'a mut self, jpeg: &'a [u8]) -> Watching<'a, Result<(), WebRtcFailure>> {
        Box::pin(async move {
            self.last_jpeg = Some(jpeg.to_vec());
            self.encode_and_write(jpeg).await
        })
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::Arc;
    use std::time::Duration;

    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::live_view::{
        WebRtcEvent, WebRtcFailure, WebRtcPeerFactory as _, WebRtcSessionConfig,
    };
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_engine::transport::bind_udp;
    use goodfetch_protocol::live_view::LiveViewSignal;
    use str0m::change::SdpAnswer;
    use str0m::format::Codec;
    use str0m::media::{Direction, MediaKind};
    use str0m::net::{Protocol, Receive};
    use str0m::{Candidate, Event, Input, Output, RtcConfig};

    use super::Str0mPeerFactory;
    use crate::vp8::parse_vp8_keyframe_dimensions;
    use crate::vp8::test_helpers::solid_jpeg;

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

            // Independent remote viewer using its own UDP socket and str0m Rtc.
            let viewer_socket = bind_udp(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
                .await
                .unwrap();
            let viewer_addr = viewer_socket.local_address().unwrap();
            let mut viewer_rtc = RtcConfig::new()
                .clear_codecs()
                .enable_vp8(true)
                .set_crypto_provider(Arc::new(str0m::crypto::from_feature_flags()))
                .build(clock.now().into_std());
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

            // Drive both peers concurrently until connected and the viewer
            // receives the decoded VP8 frame carrying RFC 6386 dimensions.
            let jpeg = solid_jpeg(320, 240, 200);
            let server_task = async {
                let connected = server_peer.poll_event().await.unwrap();
                assert_eq!(connected, WebRtcEvent::Connected);
                server_peer.send_frame(&jpeg).await.unwrap();
                // Keep servicing RTCP / pacing until the viewer finishes.
                let _ = tokio::time::timeout(Duration::from_secs(2), server_peer.poll_event()).await;
            };
            let viewer_task = async {
                let mut buf = vec![0_u8; 65_536];
                let deadline = clock.now() + Duration::from_secs(5);
                loop {
                    let next_timeout = loop {
                        match viewer_rtc.poll_output().unwrap() {
                            Output::Timeout(t) => break tokio::time::Instant::from_std(t),
                            Output::Transmit(tx) => {
                                viewer_socket.send_to(&tx.contents, tx.destination).await.unwrap();
                            }
                            Output::Event(Event::MediaData(data)) => {
                                assert_eq!(data.params.spec().codec, Codec::Vp8);
                                if let Some(dims) = parse_vp8_keyframe_dimensions(&data.data) {
                                    return dims;
                                }
                            }
                            Output::Event(_) => {}
                        }
                    };
                    assert!(
                        clock.now() < deadline,
                        "timed out waiting for VP8 keyframe on remote str0m peer"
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
            };

            let dims = tokio::select! {
                dims = viewer_task => dims,
                () = server_task => panic!("server task ended before viewer received VP8 keyframe"),
            };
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
}
