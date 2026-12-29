//! Translation point for Live view WebRTC peers (ADR 0127): maps every raw
//! `str0m`, ICE, DTLS, SDP, packet, UDP socket, and VP8 encoder failure into a
//! typed [`WebRtcFailure`] variant. Unknown failures map to
//! [`WebRtcFailure::Unrecognized`] and are logged at `warn` with redacted text.
//! Every variant causes the Live view driver to fall back to JPEG over the
//! channel, never an error a person sees.

use std::fmt::Display;

use goodfetch_engine::live_view::{Diagnosis, WebRtcFailure};
use str0m::RtcError;

use crate::vp8::Vp8Error;

/// Maximum length kept in a redacted [`Diagnosis`] string so party text from
/// a remote peer cannot flood logs.
const MAX_DIAGNOSIS_LEN: usize = 160;

/// Raw failures entering the WebRTC translation point from `str0m`, UDP I/O,
/// ICE state transitions/timeouts, and the VP8 encoder.
#[derive(Debug)]
pub(crate) enum PeerSourceError {
    /// An error returned by `str0m`.
    Rtc(RtcError),
    /// ICE + DTLS did not reach `Connected` within the connection timeout.
    IceTimedOut,
    /// `str0m` reported `IceConnectionState::Disconnected`.
    IceDisconnected,
    /// `str0m` reported `Event::Closed`.
    PeerClosed,
    /// Remote offer contained no negotiable VP8 video track.
    NoVideoTrack,
    /// Binding, sending on, or receiving from `transport::UdpSocket` failed.
    Socket(std::io::Error),
    /// Decoding the captured JPEG or encoding VP8 failed.
    Encoder(Vp8Error),
    /// Any unexpected peer error outside the known failure categories.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "exercised in the ADR 0127 unknown-failure translation table"
        )
    )]
    Other(String),
}

/// Translates `source` into one typed [`WebRtcFailure`], logging unrecognized
/// failures at `warn` with redacted party text (ADR 0127).
pub(crate) fn translate_peer_error(source: &PeerSourceError) -> WebRtcFailure {
    let translated = match source {
        PeerSourceError::Rtc(err) => translate_rtc_error(err),
        PeerSourceError::IceTimedOut => {
            WebRtcFailure::IceFailed(Diagnosis::new("ice: connect timed out"))
        }
        PeerSourceError::IceDisconnected => WebRtcFailure::IceDisconnected,
        PeerSourceError::PeerClosed => WebRtcFailure::PeerClosed,
        PeerSourceError::NoVideoTrack => WebRtcFailure::SdpRejected(Diagnosis::new(
            "sdp: offer carries no negotiable VP8 video track",
        )),
        PeerSourceError::Socket(io_err) => {
            WebRtcFailure::SocketFailed(Diagnosis::new(format!("udp: {}", io_err.kind())))
        }
        PeerSourceError::Encoder(enc_err) => WebRtcFailure::EncoderFailed(redacted("vp8", enc_err)),
        PeerSourceError::Other(msg) => WebRtcFailure::Unrecognized(redacted("peer", msg)),
    };
    if let WebRtcFailure::Unrecognized(ref diagnosis) = translated {
        tracing::warn!(%diagnosis, "unrecognized Live view WebRTC peer failure");
    }
    translated
}

fn translate_rtc_error(err: &RtcError) -> WebRtcFailure {
    match err {
        RtcError::Ice(ice) => WebRtcFailure::IceFailed(redacted("ice", ice)),
        RtcError::Dtls(dtls) => WebRtcFailure::DtlsFailed(redacted("dtls", dtls)),
        RtcError::RemoteSdp(_) | RtcError::Sdp(_) | RtcError::ChangesOutOfOrder => {
            WebRtcFailure::SdpRejected(redacted("sdp", err))
        }
        RtcError::Rtp(_)
        | RtcError::Packet(..)
        | RtcError::Net(_)
        | RtcError::UnknownPt(_)
        | RtcError::UnknownRid(_)
        | RtcError::NoSenderSource
        | RtcError::NotSendingDirection(_)
        | RtcError::NotReceivingDirection
        | RtcError::NoReceiverSource(_)
        | RtcError::FeedbackNotEnabled(_)
        | RtcError::ResendRequiresRtxPt
        | RtcError::WriteWithoutPoll => WebRtcFailure::PacketFailed(redacted("packet", err)),
        RtcError::Io(io_err) => {
            WebRtcFailure::SocketFailed(Diagnosis::new(format!("io: {}", io_err.kind())))
        }
        // SCTP data channels are unused by Live view video, and any future
        // `#[non_exhaustive]` `RtcError` variant lands here so it is logged at
        // `warn` and still falls back cleanly to JPEG (ADR 0127).
        _ => WebRtcFailure::Unrecognized(redacted("str0m", err)),
    }
}

/// Formats a bounded, single-line [`Diagnosis`] stripping newlines and control
/// characters from untrusted remote/peer text.
fn redacted(prefix: &str, detail: &impl Display) -> Diagnosis {
    let raw = detail.to_string();
    let cleaned: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(MAX_DIAGNOSIS_LEN)
        .collect();
    Diagnosis::new(format!("{prefix}: {}", cleaned.trim()))
}

#[cfg(test)]
mod tests {
    use std::io;

    use goodfetch_engine::live_view::WebRtcFailure;
    use rstest::rstest;
    use str0m::RtcError;
    use str0m::error::{DtlsError, IceError, NetError, RtpError, SdpError};

    use super::{PeerSourceError, translate_peer_error};
    use crate::vp8::Vp8Error;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum ExpectedKind {
        IceFailed,
        IceDisconnected,
        DtlsFailed,
        SdpRejected,
        PacketFailed,
        SocketFailed,
        EncoderFailed,
        PeerClosed,
        Unrecognized,
    }

    fn kind_of(failure: &WebRtcFailure) -> ExpectedKind {
        match failure {
            WebRtcFailure::IceFailed(_) => ExpectedKind::IceFailed,
            WebRtcFailure::IceDisconnected => ExpectedKind::IceDisconnected,
            WebRtcFailure::DtlsFailed(_) => ExpectedKind::DtlsFailed,
            WebRtcFailure::SdpRejected(_) => ExpectedKind::SdpRejected,
            WebRtcFailure::PacketFailed(_) => ExpectedKind::PacketFailed,
            WebRtcFailure::SocketFailed(_) => ExpectedKind::SocketFailed,
            WebRtcFailure::EncoderFailed(_) => ExpectedKind::EncoderFailed,
            WebRtcFailure::PeerClosed => ExpectedKind::PeerClosed,
            WebRtcFailure::Unrecognized(_) => ExpectedKind::Unrecognized,
        }
    }

    /// ADR 0127 translation-point table: one named case per known WebRTC peer
    /// failure plus an unknown case, each asserting its typed variant. Every
    /// variant falls back to JPEG in `goodfetch_engine::live_view::tests`.
    ///
    /// Covers: `story:12-39`
    #[rstest]
    #[case::ice_bad_candidate(
        PeerSourceError::Rtc(RtcError::Ice(IceError::BadCandidate("bad cand".to_owned()))),
        ExpectedKind::IceFailed,
    )]
    #[case::ice_timed_out(PeerSourceError::IceTimedOut, ExpectedKind::IceFailed)]
    #[case::ice_disconnected(PeerSourceError::IceDisconnected, ExpectedKind::IceDisconnected)]
    #[case::dtls_io(
        PeerSourceError::Rtc(RtcError::Dtls(DtlsError::Io(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "dtls reset",
        )))),
        ExpectedKind::DtlsFailed
    )]
    #[case::remote_sdp(
        PeerSourceError::Rtc(RtcError::RemoteSdp("missing a=fingerprint".to_owned())),
        ExpectedKind::SdpRejected,
    )]
    #[case::sdp_inconsistent(
        PeerSourceError::Rtc(RtcError::Sdp(SdpError::Inconsistent("bad m-line".to_owned()))),
        ExpectedKind::SdpRejected,
    )]
    #[case::changes_out_of_order(
        PeerSourceError::Rtc(RtcError::ChangesOutOfOrder),
        ExpectedKind::SdpRejected
    )]
    #[case::no_video_track(PeerSourceError::NoVideoTrack, ExpectedKind::SdpRejected)]
    #[case::rtp_parse(
        PeerSourceError::Rtc(RtcError::Rtp(RtpError::ParseHeader)),
        ExpectedKind::PacketFailed
    )]
    #[case::net_parse(
        PeerSourceError::Rtc(RtcError::Net(NetError::Io(io::Error::new(
            io::ErrorKind::InvalidData,
            "short packet",
        )))),
        ExpectedKind::PacketFailed
    )]
    #[case::no_sender_source(
        PeerSourceError::Rtc(RtcError::NoSenderSource),
        ExpectedKind::PacketFailed
    )]
    #[case::rtc_io(
        PeerSourceError::Rtc(RtcError::Io(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "socket closed",
        ))),
        ExpectedKind::SocketFailed
    )]
    #[case::udp_socket(
        PeerSourceError::Socket(io::Error::new(io::ErrorKind::AddrInUse, "bind failed")),
        ExpectedKind::SocketFailed
    )]
    #[case::vp8_encoder(
        PeerSourceError::Encoder(Vp8Error::JpegDecode("corrupt SOI".to_owned())),
        ExpectedKind::EncoderFailed,
    )]
    #[case::peer_closed(PeerSourceError::PeerClosed, ExpectedKind::PeerClosed)]
    #[case::unknown_failure(
        PeerSourceError::Other("unexpected peer fault\nwith control chars".to_owned()),
        ExpectedKind::Unrecognized,
    )]
    fn translates_every_known_peer_failure_and_unknown_into_typed_variant(
        #[case] source: PeerSourceError,
        #[case] expected: ExpectedKind,
    ) {
        let translated = translate_peer_error(&source);
        assert_eq!(kind_of(&translated), expected);
        // Diagnosis strips control characters (including newlines).
        let rendered = translated.to_string();
        assert!(
            !rendered.chars().any(char::is_control),
            "diagnosis must redact control characters: {rendered:?}"
        );
    }
}
