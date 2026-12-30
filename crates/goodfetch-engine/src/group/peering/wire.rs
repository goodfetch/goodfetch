//! Outbound peer-link dialing and newline-framed JSON-RPC exchange (ADR 0055):
//! joining a group with a pinned authority key, dialing a peer over mutual
//! TLS 1.3, sending a single request and reading its reply, and framing lines
//! on an accepted or dialled peer link.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use data_encoding::BASE64;
use goodfetch_protocol::catalog::ErrorCodeDefinition;
use goodfetch_protocol::daemon::DaemonToken;
use goodfetch_protocol::group::{
    GROUP_LEAD_UNREACHABLE, GROUP_MEMBER_UNKNOWN, GROUP_MEMBER_UNREACHABLE, JOIN, LeadEpoch,
    PEER_PROTOCOL_VERSION, PeerJoinParams, PeerJoinResult,
};
use goodfetch_protocol::jsonrpc::{ProtocolFailure, RequestId};
use rustls::pki_types::{CertificateDer, CertificateRevocationListDer, ServerName};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_rustls::TlsConnector;

use crate::call_error::CallError;
use crate::clock::Clock;
use crate::forward::answered_failure;
use crate::framing::{Frame, Framer, Incoming, MAX_MESSAGE_BYTES, decode};
use crate::group::errors::internal;
use crate::group::identity::KeptIdentity;
use crate::group::peer_tls::key_hash_of;
use crate::group::{GroupMemberName, GroupMemberPublicKey, connecting, joining};
use crate::known_certificates::KeyHash;
use crate::product::Identity;
use crate::transport::{PeerStream, connect_peer};
use crate::wire::request_line;

/// The longest message of the peer link (aligned with the protocol's
/// [`MAX_MESSAGE_BYTES`] so Run Checkpoints cross the peer link on scale-down
/// and `runs adopt`, ADR 0055); a longer one is refused.
const LINE_LIMIT: usize = MAX_MESSAGE_BYTES;

/// How many bytes one read of the peer link takes at most.
const READ_BYTES: usize = 8 * 1024;

/// The server name a Daemon that joins dials: its verifier checks the
/// authority it pinned, not a name, since it knows no Group member's yet.
const LEAD: &str = "lead-daemon";

/// Which peer role an outbound dial targets, selecting its error code and
/// prose for unreachable, revoked-certificate, and unexpected-reply failures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DialTarget {
    LeadDaemon,
    GroupMember,
}

impl DialTarget {
    const fn label(self) -> &'static str {
        match self {
            Self::LeadDaemon => "Lead Daemon",
            Self::GroupMember => "Group member",
        }
    }

    const fn unreachable_error(self) -> &'static ErrorCodeDefinition {
        match self {
            Self::LeadDaemon => &GROUP_LEAD_UNREACHABLE,
            Self::GroupMember => &GROUP_MEMBER_UNREACHABLE,
        }
    }
}

/// Parameters for opening one mutual-TLS peer link and sending one request.
struct PeerDial<'a> {
    target: DialTarget,
    kept: &'a KeptIdentity,
    peer_name: &'a str,
    peer_address: &'a str,
    clock: Clock,
    timeout: Duration,
}

/// Who asks the Lead Daemon to join its group.
pub(in crate::group) struct Asking<'a> {
    /// The `host:port` of the Lead Daemon's peer listener.
    pub(in crate::group) lead: &'a str,
    /// The SHA-256 of the group's certificate authority's public key.
    pub(in crate::group) pin: KeyHash,
    pub(in crate::group) token: Option<&'a DaemonToken>,
    pub(in crate::group) kubernetes_token: Option<&'a DaemonToken>,
    pub(in crate::group) name: &'a GroupMemberName,
    pub(in crate::group) public_key: &'a GroupMemberPublicKey,
    /// The `host:port` its own peer listener took.
    pub(in crate::group) peer_address: &'a str,
}

/// What a Daemon that joins receives: the Lead Daemon's answer, its
/// certificates and list read.
#[derive(Debug)]
pub(in crate::group) struct Admitted {
    pub(in crate::group) lead_epoch: LeadEpoch,
    /// The Lead Daemon's Group member name.
    pub(in crate::group) lead_name: String,
    pub(in crate::group) certificate: CertificateDer<'static>,
    pub(in crate::group) certificate_expires_at: std::time::SystemTime,
    pub(in crate::group) authority: CertificateDer<'static>,
    pub(in crate::group) revocations: CertificateRevocationListDer<'static>,
}

/// Asks the Lead Daemon to join its group, as the Daemon `identity`: opens
/// a peer link to it, trusting only the authority `asking` pins, and sends
/// its one `group.join`.
///
/// # Errors
///
/// `group_lead_unreachable` when no Lead Daemon answers in time,
/// `authority_key_mismatch` when the one that answers shows another
/// authority, and the Lead Daemon's own refusal.
pub(in crate::group) async fn ask_to_join(
    asking: &Asking<'_>,
    identity: &Identity,
    clock: Clock,
    timeout: Duration,
) -> Result<Admitted, CallError> {
    let answered = tokio::select! {
        answered = exchange(asking, identity, clock) => answered?,
        () = clock.sleep(timeout) => {
            return Err(unreachable(
                DialTarget::LeadDaemon,
                asking.lead,
                "it gave no answer in time",
            ));
        }
    };
    let unreadable = || {
        CallError::protocol(
            ProtocolFailure::InternalError,
            "the Lead Daemon's answer to `group.join` holds no readable certificate",
        )
    };
    let decoded = |text: &str| BASE64.decode(text.as_bytes()).map_err(|_| unreadable());
    let authority = CertificateDer::from(decoded(&answered.authority)?);
    if key_hash_of(&authority).as_ref() != Some(&asking.pin) {
        return Err(mismatch(asking.lead));
    }
    Ok(Admitted {
        lead_epoch: answered.lead_epoch,
        lead_name: answered.lead_name,
        certificate: CertificateDer::from(decoded(&answered.certificate)?),
        certificate_expires_at: answered.certificate_expires_at,
        authority,
        revocations: CertificateRevocationListDer::from(decoded(&answered.revocations)?),
    })
}

/// The `group.join` exchange of [`ask_to_join`], with no time limit.
async fn exchange(
    asking: &Asking<'_>,
    identity: &Identity,
    clock: Clock,
) -> Result<PeerJoinResult, CallError> {
    let stream = connect_peer(asking.lead)
        .await
        .map_err(|error| unreachable(DialTarget::LeadDaemon, asking.lead, &error))?;
    let server =
        ServerName::try_from(LEAD).expect("invariant: the Lead Daemon's name is a DNS name");
    let mut stream = TlsConnector::from(Arc::new(joining(asking.pin, clock)))
        .connect(server, stream)
        .await
        .map_err(|error| {
            let certificate = error
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<rustls::Error>())
                .is_some_and(|inner| matches!(inner, rustls::Error::InvalidCertificate(_)));
            if certificate {
                mismatch(asking.lead)
            } else {
                unreachable(DialTarget::LeadDaemon, asking.lead, &error)
            }
        })?;
    let params = PeerJoinParams {
        protocol_version: PEER_PROTOCOL_VERSION,
        product: identity.product,
        product_version: identity.product_version.clone(),
        token: asking.token.cloned(),
        kubernetes_token: asking.kubernetes_token.cloned(),
        name: asking.name.as_str().to_owned(),
        public_key: BASE64.encode(asking.public_key.raw()),
        peer_address: asking.peer_address.to_owned(),
    };
    ask_on(
        DialTarget::LeadDaemon,
        &mut stream,
        asking.lead,
        JOIN,
        &params,
    )
    .await
}

/// Opens a mutual-TLS 1.3 peer link from `kept` to the Group member
/// `peer_name` at `peer_address`, verified at `clock`.
///
/// # Errors
///
/// `group_member_unreachable` when the Group member does not answer.
pub(super) async fn connect_peer_tls(
    kept: &KeptIdentity,
    peer_name: &str,
    peer_address: &str,
    clock: Clock,
) -> Result<tokio_rustls::client::TlsStream<PeerStream>, CallError> {
    connect_tls(
        DialTarget::GroupMember,
        kept,
        peer_name,
        peer_address,
        clock,
    )
    .await
}

async fn connect_tls(
    target: DialTarget,
    kept: &KeptIdentity,
    peer_name: &str,
    peer_address: &str,
    clock: Clock,
) -> Result<tokio_rustls::client::TlsStream<PeerStream>, CallError> {
    let name = GroupMemberName::new(peer_name).map_err(|error| internal(&error))?;
    let config =
        connecting(kept.presented(), &kept.trust(), clock).map_err(|error| internal(&error))?;
    let stream = connect_peer(peer_address)
        .await
        .map_err(|error| unreachable(target, peer_address, &error))?;
    TlsConnector::from(Arc::new(config))
        .connect(name.server_name(), stream)
        .await
        .map_err(|error| unreachable(target, peer_address, &error))
}

/// Which phases of a single-request peer exchange [`PeerDial::timeout`] bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TimeoutScope {
    /// Bounds dialing, request write, reply read, and clean shutdown (control RPCs).
    FullExchange,
    /// Bounds only dialing and request write; reply awaits remote completion,
    /// peer EOF, or caller cancellation (`group.rpc.forward`).
    OpeningOnly,
}

impl PeerDial<'_> {
    async fn connect(&self) -> Result<tokio_rustls::client::TlsStream<PeerStream>, CallError> {
        connect_tls(
            self.target,
            self.kept,
            self.peer_name,
            self.peer_address,
            self.clock,
        )
        .await
    }

    async fn with_timeout<T>(
        &self,
        work: impl Future<Output = Result<T, CallError>>,
    ) -> Result<T, CallError> {
        tokio::select! {
            result = work => result,
            () = self.clock.sleep(self.timeout) => {
                Err(unreachable(self.target, self.peer_address, "it gave no answer in time"))
            }
        }
    }

    async fn exchange<T: DeserializeOwned>(
        &self,
        scope: TimeoutScope,
        method: &str,
        params: &impl Serialize,
    ) -> Result<T, CallError> {
        // Boxed: both timeout-scope arms hold a mutual-TLS handshake and
        // `TlsStream`; boxing keeps `ask_peer`, `forward_peer`, `ask_lead`,
        // and callers such as `run_daemon_announcing` well under clippy's
        // `large_futures` limit.
        Box::pin(async {
            match scope {
                TimeoutScope::FullExchange => {
                    self.with_timeout(async {
                        let mut stream = self.connect().await?;
                        let answered = match self.target {
                            DialTarget::LeadDaemon => {
                                ask_on(
                                    DialTarget::LeadDaemon,
                                    &mut stream,
                                    self.peer_address,
                                    method,
                                    params,
                                )
                                .await?
                            }
                            DialTarget::GroupMember => {
                                ask(&mut stream, self.peer_address, method, params).await?
                            }
                        };
                        shutdown_peer(&mut stream).await;
                        Ok(answered)
                    })
                    .await
                }
                TimeoutScope::OpeningOnly => {
                    let mut stream = self
                        .with_timeout(async {
                            let mut stream = self.connect().await?;
                            send_request(
                                self.target,
                                &mut stream,
                                self.peer_address,
                                method,
                                params,
                            )
                            .await?;
                            Ok(stream)
                        })
                        .await?;
                    let answered =
                        read_reply(self.target, &mut stream, self.peer_address, method).await?;
                    shutdown_peer(&mut stream).await;
                    Ok(answered)
                }
            }
        })
        .await
    }
}

async fn shutdown_peer(stream: &mut tokio_rustls::client::TlsStream<PeerStream>) {
    if let Err(error) = stream.shutdown().await {
        tracing::debug!(%error, "a peer link did not close cleanly");
    }
}

/// Sends the Group member `peer_name` at `peer_address` the one request
/// `method` with `params`, on a peer link `kept` opens with its certificate
/// at `clock`, and reads its answer.
///
/// # Errors
///
/// `group_member_unreachable` when the Group member gives no answer in time,
/// `group_member_unknown` when it refuses the certificate as revoked, and
/// its own refusal.
pub(super) async fn ask_peer<T: DeserializeOwned>(
    kept: &KeptIdentity,
    peer_name: &str,
    peer_address: &str,
    clock: Clock,
    timeout: Duration,
    method: &str,
    params: &impl Serialize,
) -> Result<T, CallError> {
    PeerDial {
        target: DialTarget::GroupMember,
        kept,
        peer_name,
        peer_address,
        clock,
        timeout,
    }
    .exchange(TimeoutScope::FullExchange, method, params)
    .await
}

/// Forwards a unary request `method` with `params` to the Group member
/// `peer_name` at `peer_address` on a peer link `kept` opens with its
/// certificate at `clock`, bounding only the opening phase (TLS handshake
/// and request write) by `opening_timeout` and then awaiting the reply
/// under the remote operation's own timeout, peer EOF, or caller
/// cancellation.
///
/// # Errors
///
/// `group_member_unreachable` when the Group member does not finish opening
/// the link in time or closes the link before answering,
/// `group_member_unknown` when it refuses the certificate as revoked, and
/// its own refusal.
pub(super) async fn forward_peer<T: DeserializeOwned>(
    kept: &KeptIdentity,
    peer_name: &str,
    peer_address: &str,
    clock: Clock,
    opening_timeout: Duration,
    method: &str,
    params: &impl Serialize,
) -> Result<T, CallError> {
    PeerDial {
        target: DialTarget::GroupMember,
        kept,
        peer_name,
        peer_address,
        clock,
        timeout: opening_timeout,
    }
    .exchange(TimeoutScope::OpeningOnly, method, params)
    .await
}

/// Sends the Lead Daemon of the Group member `kept` the one request
/// `method` with `params`, on a peer link it opens with its certificate
/// at `clock`, and reads its answer.
///
/// # Errors
///
/// `group_lead_unreachable` when the Lead Daemon gives no answer in time,
/// `group_member_unknown` when it refuses the certificate as revoked, and
/// its own refusal.
pub(super) async fn ask_lead<T: DeserializeOwned>(
    kept: &KeptIdentity,
    clock: Clock,
    timeout: Duration,
    method: &str,
    params: &impl Serialize,
) -> Result<T, CallError> {
    PeerDial {
        target: DialTarget::LeadDaemon,
        kept,
        peer_name: &kept.lead_name,
        peer_address: &kept.lead_address,
        clock,
        timeout,
    }
    .exchange(TimeoutScope::FullExchange, method, params)
    .await
}

/// Resolves the peer opening timeout from `home`'s machine settings for
/// offline CLI commands that have no running [`crate::group::peering::Peering`]
/// (ADR 0059), falling back to the catalog default when machine settings cannot
/// be loaded.
pub(super) async fn offline_opening_timeout(
    home: &crate::home::Home,
    identity: &Identity,
    owner: &crate::tasks::TaskOwner,
) -> Duration {
    let files = crate::settings::SettingsFiles::of(home, &identity.product_version);
    let product = identity.product;
    owner
        .blocking(move || {
            files
                .load(product)
                .and_then(|layers| layers.resolve(product))
                .map_or_else(
                    |_| crate::waits::Waits::catalog_defaults().peer_opening_timeout,
                    |resolved| resolved.waits().peer_opening_timeout,
                )
        })
        .await
}

/// Sends the Group member at `address` the one request `method` with `params`
/// on `stream` and reads its answer.
///
/// # Errors
///
/// `group_member_unreachable` when the link closes first,
/// `group_member_unknown` when the peer closes it on this side's
/// certificate as revoked, and the peer's own refusal.
pub(super) async fn ask<T: DeserializeOwned>(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    address: &str,
    method: &str,
    params: &impl Serialize,
) -> Result<T, CallError> {
    ask_on(DialTarget::GroupMember, stream, address, method, params).await
}

async fn ask_on<T: DeserializeOwned>(
    target: DialTarget,
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    address: &str,
    method: &str,
    params: &impl Serialize,
) -> Result<T, CallError> {
    send_request(target, stream, address, method, params).await?;
    read_reply(target, stream, address, method).await
}

async fn send_request(
    target: DialTarget,
    stream: &mut (impl AsyncWrite + Unpin),
    address: &str,
    method: &str,
    params: &impl Serialize,
) -> Result<(), CallError> {
    let request =
        request_line(&RequestId::Number(1), method, params).map_err(|error| internal(&error))?;
    if !write(stream, &request).await {
        return Err(unreachable(
            target,
            address,
            "the link closed before the request was sent",
        ));
    }
    Ok(())
}

async fn read_reply<T: DeserializeOwned>(
    target: DialTarget,
    stream: &mut (impl AsyncRead + Unpin),
    address: &str,
    method: &str,
) -> Result<T, CallError> {
    let mut lines = Lines::new();
    let Some(Frame::Line(reply)) = lines.next(stream).await else {
        if lines.refused_as_revoked() {
            return Err(CallError::new(
                &GROUP_MEMBER_UNKNOWN,
                format!(
                    "The {} at `{address}` refused this Daemon's certificate as revoked: it is no Group member any more.",
                    target.label()
                ),
                &(),
            ));
        }
        return Err(unreachable(
            target,
            address,
            "the link closed before its answer",
        ));
    };
    let unexpected = || {
        CallError::protocol(
            ProtocolFailure::InternalError,
            format!(
                "the {}'s answer to `{method}` is not the peer protocol's",
                target.label()
            ),
        )
    };
    match decode(reply) {
        Ok(Incoming::Reply {
            answer: Ok(result), ..
        }) => result.read().map_err(|_| unexpected()),
        Ok(Incoming::Reply {
            answer: Err(failure),
            ..
        }) => Err(answered_failure(&failure)),
        Ok(Incoming::Request { .. } | Incoming::Notification(_)) | Err(_) => Err(unexpected()),
    }
}

/// `group_lead_unreachable` or `group_member_unreachable` for `target` at
/// `address`.
fn unreachable(target: DialTarget, address: &str, why: impl std::fmt::Display) -> CallError {
    CallError::new(
        target.unreachable_error(),
        format!("No {} answered at `{address}`: {why}.", target.label()),
        &(),
    )
}

/// `authority_key_mismatch` for the Daemon at `lead`.
fn mismatch(lead: &str) -> CallError {
    CallError::new(
        &goodfetch_protocol::group::AUTHORITY_KEY_MISMATCH,
        format!(
            "The Daemon at `{lead}` showed no certificate authority whose public key `group join` pins, so this Daemon sent it nothing."
        ),
        &(),
    )
}

/// The refusal of a peer message longer than [`LINE_LIMIT`].
pub(super) fn too_large() -> CallError {
    CallError::protocol(
        ProtocolFailure::MessageTooLarge,
        format!("a peer link's message is longer than {LINE_LIMIT} bytes"),
    )
}

/// Writes `line` to `stream`: whether it went.
pub(super) async fn write(stream: &mut (impl AsyncWrite + Unpin), line: &[u8]) -> bool {
    let written = async {
        stream.write_all(line).await?;
        stream.flush().await
    };
    match written.await {
        Ok(()) => true,
        Err(error) => {
            tracing::debug!(%error, "a peer link closed while it was written to");
            false
        }
    }
}

/// The messages a peer link reads, framed by newlines.
pub(super) struct Lines {
    framer: Framer,
    buffer: Vec<u8>,
    ready: VecDeque<Frame>,
    ended: bool,
    /// The read failure that ended it, if one did.
    failure: Option<std::io::Error>,
}

impl Lines {
    pub(super) fn new() -> Self {
        Self {
            framer: Framer::new(LINE_LIMIT),
            buffer: vec![0; READ_BYTES],
            ready: VecDeque::new(),
            ended: false,
            failure: None,
        }
    }

    /// Whether the link ended on the other side's TLS alert that this
    /// side's certificate is revoked.
    fn refused_as_revoked(&self) -> bool {
        self.failure
            .as_ref()
            .and_then(std::io::Error::get_ref)
            .and_then(|inner| inner.downcast_ref::<rustls::Error>())
            .is_some_and(|inner| {
                matches!(
                    inner,
                    rustls::Error::AlertReceived(rustls::AlertDescription::CertificateRevoked)
                )
            })
    }

    /// The next message `stream` sends, none once it ends.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses no byte read: the framer keeps them.
    pub(super) async fn next(&mut self, stream: &mut (impl AsyncRead + Unpin)) -> Option<Frame> {
        loop {
            if let Some(frame) = self.ready.pop_front() {
                return Some(frame);
            }
            if self.ended {
                return None;
            }
            let mut frames = Vec::new();
            match stream.read(&mut self.buffer).await {
                Ok(0) => {
                    self.ended = true;
                    frames.extend(self.framer.finish());
                }
                Ok(read) => self.framer.feed(&self.buffer[..read], &mut frames),
                Err(error) => {
                    tracing::debug!(%error, "a peer link failed while it was read");
                    self.ended = true;
                    self.failure = Some(error);
                }
            }
            self.ready.extend(frames);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, ErrorKind};
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use goodfetch_protocol::group::GROUP_MEMBER_UNREACHABLE;
    use serde_json::json;

    use super::*;

    enum ReadBehavior {
        Eof,
        RevokedAlert,
        Bytes(Vec<u8>),
    }

    struct ScriptedStream {
        read: Option<ReadBehavior>,
    }

    impl ScriptedStream {
        fn new(read: ReadBehavior) -> Self {
            Self { read: Some(read) }
        }
    }

    impl AsyncRead for ScriptedStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            match self.read.take() {
                None | Some(ReadBehavior::Eof) => Poll::Ready(Ok(())),
                Some(ReadBehavior::RevokedAlert) => Poll::Ready(Err(io::Error::new(
                    ErrorKind::ConnectionAborted,
                    rustls::Error::AlertReceived(rustls::AlertDescription::CertificateRevoked),
                ))),
                Some(ReadBehavior::Bytes(bytes)) => {
                    buf.put_slice(&bytes);
                    Poll::Ready(Ok(()))
                }
            }
        }
    }

    impl AsyncWrite for ScriptedStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[test]
    fn ask_emits_group_member_scoped_errors_on_revoked_cert_unexpected_reply_and_eof() {
        goodfetch_test_support::runtime().block_on(async {
            let mut revoked_stream = ScriptedStream::new(ReadBehavior::RevokedAlert);
            let revoked = ask::<serde_json::Value>(
                &mut revoked_stream,
                "127.0.0.1:9999",
                "group.rpc.forward",
                &json!({}),
            )
            .await
            .unwrap_err();
            assert_eq!(revoked.code(), GROUP_MEMBER_UNKNOWN.name);
            assert_eq!(
                revoked.message(),
                "The Group member at `127.0.0.1:9999` refused this Daemon's certificate as revoked: it is no Group member any more."
            );

            let mut unexpected_stream =
                ScriptedStream::new(ReadBehavior::Bytes(b"not-valid-json\n".to_vec()));
            let unexpected = ask::<serde_json::Value>(
                &mut unexpected_stream,
                "127.0.0.1:9999",
                "group.rpc.forward",
                &json!({}),
            )
            .await
            .unwrap_err();
            assert_eq!(unexpected.code(), ProtocolFailure::InternalError.name());
            assert_eq!(
                unexpected.message(),
                "the Group member's answer to `group.rpc.forward` is not the peer protocol's"
            );

            let mut eof_stream = ScriptedStream::new(ReadBehavior::Eof);
            let eof = ask::<serde_json::Value>(
                &mut eof_stream,
                "127.0.0.1:9999",
                "group.rpc.forward",
                &json!({}),
            )
            .await
            .unwrap_err();
            assert_eq!(eof.code(), GROUP_MEMBER_UNREACHABLE.name);
            assert_eq!(
                eof.message(),
                "No Group member answered at `127.0.0.1:9999`: the link closed before its answer."
            );
        });
    }

    #[test]
    fn ask_on_lead_daemon_keeps_lead_daemon_scoped_errors() {
        goodfetch_test_support::runtime().block_on(async {
            let mut revoked_stream = ScriptedStream::new(ReadBehavior::RevokedAlert);
            let revoked = ask_on::<serde_json::Value>(
                DialTarget::LeadDaemon,
                &mut revoked_stream,
                "127.0.0.1:7000",
                "group.join",
                &json!({}),
            )
            .await
            .unwrap_err();
            assert_eq!(revoked.code(), GROUP_MEMBER_UNKNOWN.name);
            assert_eq!(
                revoked.message(),
                "The Lead Daemon at `127.0.0.1:7000` refused this Daemon's certificate as revoked: it is no Group member any more."
            );

            let mut unexpected_stream =
                ScriptedStream::new(ReadBehavior::Bytes(b"not-valid-json\n".to_vec()));
            let unexpected = ask_on::<serde_json::Value>(
                DialTarget::LeadDaemon,
                &mut unexpected_stream,
                "127.0.0.1:7000",
                "group.join",
                &json!({}),
            )
            .await
            .unwrap_err();
            assert_eq!(unexpected.code(), ProtocolFailure::InternalError.name());
            assert_eq!(
                unexpected.message(),
                "the Lead Daemon's answer to `group.join` is not the peer protocol's"
            );

            let mut eof_stream = ScriptedStream::new(ReadBehavior::Eof);
            let eof = ask_on::<serde_json::Value>(
                DialTarget::LeadDaemon,
                &mut eof_stream,
                "127.0.0.1:7000",
                "group.join",
                &json!({}),
            )
            .await
            .unwrap_err();
            assert_eq!(eof.code(), GROUP_LEAD_UNREACHABLE.name);
            assert_eq!(
                eof.message(),
                "No Lead Daemon answered at `127.0.0.1:7000`: the link closed before its answer."
            );
        });
    }
}
