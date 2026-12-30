//! Daemon groups (ADR 0055): the accepting side of the peer link, which
//! answers the lines another Group member sends, and the lead epochs a
//! Group member records.
//!
//! A peer link opens with the connecting Group member's `hello`, checked
//! in ADR 0095's order: its Product first, which must be the group's, since
//! runs move between Group members, refused with `not_in_product` naming
//! both; then its peer protocol version, the two settling on the lower
//! minor of one major and another major refused with
//! `protocol_version_unsupported` (ADR 0066); then its lead epoch. Every
//! message carries the group's lead epoch, and one carrying a lower epoch
//! than the highest recorded is refused with `lead_epoch_stale`, so a
//! former Lead Daemon that comes back is fenced off; a refused `hello`
//! closes the link.
//!
//! The lines come from the peer link's mutual TLS (ADR 0060), whose
//! configurations [`accepting`] and [`connecting`] make. The group's
//! certificate authority, [`GroupAuthority`], signs each Group member's
//! certificate for it once that Group member presents a [`JoinToken`], and
//! revokes one through its revocation list. `group.init` forms the group
//! and `group.token` mints a join token ([`contribution`]); the group store
//! keeps both across restarts.
//!
//! `group.join` dials the Lead Daemon with no certificate, pinning the
//! authority key it was given, and sends one `group.join` line, checked as
//! a `hello` would be; the Lead Daemon redeems the token and answers the
//! signed certificate. Forming or joining opens the Daemon's peer
//! listener, which [`resume`] opens again when the Daemon restarts.

mod authority;
mod backup;
pub mod drain;
mod errors;
mod identity;
mod join_tokens;
mod kubernetes;
mod leadership;
mod operations;
mod peer_tls;
mod peering;
pub mod placement;
mod protection;
mod store;

pub use crate::control_state::{
    ApplyOutcome, ControlStateConflict, ControlStateError, ControlStateRegistry,
    ENGINE_CONTROL_STORES, ReplicatedEntry, ReplicatedState, STORE_OPERATOR_POLICY,
    STORE_USER_CONFIGURATION,
};
pub(crate) use authority::KeptAuthority;
pub use authority::{
    AUTHORITY_LIFETIME, AuthorityError, CERTIFICATE_LIFETIME, GroupAuthority,
    GroupMemberCertificate, GroupMemberKey, GroupMemberName, GroupMemberNameInvalid,
    GroupMemberPublicKey, GroupMemberPublicKeyInvalid, RevocationList,
};
pub use backup::serialize_backup;
pub use drain::{DrainMode, classify_drain, classify_sigterm_drain, pod_ordinal};
pub use join_tokens::{JOIN_TOKEN_LIFETIME, JoinToken, JoinTokenRefused};
pub use leadership::{ExchangeOutcome, LeadRefusal, LeadSnapshot, Leadership};
pub use operations::contribution;
pub use peer_tls::{
    PeerIdentity, PeerTlsError, PeerTrust, accepting, client_verifier, connecting, joining,
};
pub use peering::{
    AdoptedSummary, TOKEN_CHECK_CACHE_MAX_TTL, TokenCheckCache, adopt_runs, adopt_runs_with_hooks,
    reindex_to_lead,
};
pub(crate) use peering::{PeerHost, resume};
pub use protection::{ControlProtection, ProtectionRefusal, RecoveryState};

/// Verifies that `engine` is genuinely standalone when no peer listener is
/// running: refuses with `not_lead_daemon` if `engine` is marked in a group or
/// `group-store.sqlite` records group membership, and fails closed if the group
/// store cannot be read.
async fn ensure_standalone_or_not_lead(
    engine: &crate::engine_context::EngineContext,
) -> Result<(), CallError> {
    if engine.in_group() {
        return Err(errors::not_lead());
    }
    if let Some(store) = engine.user_store(&store::STORE)
        && store::is_in_a_group(store)
            .await
            .map_err(|error| errors::store_failed(&error))?
    {
        return Err(errors::not_lead());
    }
    Ok(())
}

/// Checks whether a protected control-state action (ADR 0055,
/// `## Confirmation across promotion`) may proceed on `engine` right now:
/// allows standalone Daemons outside a group, requires a confirmed and
/// reconciled Lead Daemon when in a group, and refuses non-lead cached
/// authority or unreconciled promoted Lead Daemons.
///
/// # Cancel safety
///
/// Cancel-safe: reads only in-memory peering state or `group-store.sqlite`
/// without mutating state.
///
/// # Errors
///
/// `not_lead_daemon`, `lead_unconfirmed`, `lead_epoch_stale`,
/// `group_re_reporting`, or a group-store error if group membership cannot be
/// verified.
pub async fn require_protected_action_allowed(
    engine: &crate::engine_context::EngineContext,
) -> Result<(), CallError> {
    let Some(peering) = peering::running(engine) else {
        return ensure_standalone_or_not_lead(engine).await;
    };
    peering.require_protected_action_allowed().map(|_| ())
}

/// Publishes a protected control-state change for `store_name` on `engine` and
/// confirms it only once a strict majority of current Group members (the Lead
/// Daemon included) has durably persisted at least the published version
/// (ADR 0055, `## Confirmation across promotion`).
///
/// Returns `Ok(None)` when `engine` is standalone (not in a Daemon group) or
/// when `content` is `None` for a store that has never been published.
///
/// # Cancel safety
///
/// Not cancel-safe: dropping the future stops waiting for majority
/// confirmation, while any locally persisted snapshot remains durable and
/// continues replicating in the background.
///
/// # Errors
///
/// `not_lead_daemon`, `lead_unconfirmed`, `lead_epoch_stale`,
/// `group_re_reporting`, `group_member_unreachable` (when protection is
/// unavailable before `deadline`), `call_cancelled`, or a group-store error if
/// group membership cannot be verified.
pub async fn publish_protected_control_store(
    engine: &crate::engine_context::EngineContext,
    store_name: &str,
    content: Option<String>,
    deadline: tokio::time::Instant,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Option<goodfetch_protocol::group::ControlStateSnapshot>, CallError> {
    let Some(peering) = peering::running(engine) else {
        ensure_standalone_or_not_lead(engine).await?;
        return Ok(None);
    };
    peering
        .publish_protected_control_store(store_name.to_owned(), content, deadline, cancel.clone())
        .await
}

/// Retains an encrypted Saved identity write-back on a non-lead Group member
/// until the Lead Daemon announces a covering Group backup (ADR 0055).
///
/// # Cancel safety
///
/// Not cancel-safe: dropping the future may still commit the retained record.
pub async fn retain_saved_identity_writeback(
    engine: &crate::engine_context::EngineContext,
    name: String,
) {
    let Some(peering) = peering::running(engine) else {
        return;
    };
    if peering.is_lead_member().await.unwrap_or(true) {
        return;
    }
    let Ok(Some(sealed_record_base64)) = engine
        .saved_identities()
        .export_sealed_row(name.clone())
        .await
    else {
        return;
    };
    if let Err(error) = peering
        .retain_saved_identity_writeback(name, sealed_record_base64)
        .await
    {
        tracing::warn!(%error, "could not retain saved-identity write-back on Group member");
    }
}

use goodfetch_protocol::catalog::{Product, ProtocolVersion};
use goodfetch_protocol::connection::{
    NOT_IN_PRODUCT, PROTOCOL_VERSION_UNSUPPORTED, ProductVersion, ProtocolVersionUnsupportedDetails,
};
use goodfetch_protocol::formats::{Compatibility, PEER_PROTOCOL};
use goodfetch_protocol::group::{
    HELLO, LEAD_EPOCH, LEAD_EPOCH_STALE, LeadEpoch, LeadEpochParams, LeadEpochResult,
    LeadEpochStaleDetails, PEER_PROTOCOL_VERSION, PeerHelloParams, PeerHelloResult,
};
use goodfetch_protocol::jsonrpc::{ErrorResponse, ProtocolFailure, RequestId, Version};
use serde::Serialize;

use crate::call_error::CallError;
use crate::framing::{Call, Frame, Framer, Incoming, decode};
use crate::product::{Channel, Identity};
use crate::wire::{line, success_line};

/// The target of the `tracing` events that name the lead-epoch model's
/// transitions, each with its `transition` and the epochs as fields.
pub const TARGET: &str = "goodfetch::group";

/// The lead epochs a Group member has seen: the highest, which no peer
/// message may go below.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeadEpochs {
    highest: LeadEpoch,
    member: Option<String>,
}

impl LeadEpochs {
    /// The record of a Group member whose highest lead epoch is `highest`.
    pub fn new(highest: LeadEpoch) -> Self {
        Self {
            highest,
            member: None,
        }
    }

    /// The record of the named Group member `member`, included on every
    /// `goodfetch::group` trace event so TLC matches the exact member.
    pub fn for_member(member: impl Into<String>, highest: LeadEpoch) -> Self {
        Self {
            highest,
            member: Some(member.into()),
        }
    }

    /// The highest lead epoch recorded.
    pub fn highest(&self) -> LeadEpoch {
        self.highest
    }

    /// Admits a message carrying `epoch`, raising the highest to it, or
    /// refuses it when it is lower.
    pub fn admit(&mut self, epoch: LeadEpoch) -> Result<(), LeadEpochStaleDetails> {
        if epoch < self.highest {
            if let Some(member) = &self.member {
                tracing::debug!(
                    target: TARGET,
                    transition = "refuse_stale",
                    member = %member,
                    lead_epoch = epoch.get(),
                    highest_lead_epoch = self.highest.get(),
                    "a peer message's lead epoch is lower than the highest recorded"
                );
            } else {
                tracing::debug!(
                    target: TARGET,
                    transition = "refuse_stale",
                    lead_epoch = epoch.get(),
                    highest_lead_epoch = self.highest.get(),
                    "a peer message's lead epoch is lower than the highest recorded"
                );
            }
            return Err(LeadEpochStaleDetails {
                lead_epoch: epoch,
                highest_lead_epoch: self.highest,
            });
        }
        if epoch > self.highest {
            if let Some(member) = &self.member {
                tracing::debug!(
                    target: TARGET,
                    transition = "raise",
                    member = %member,
                    lead_epoch = epoch.get(),
                    highest_lead_epoch = self.highest.get(),
                    "a peer message raises the highest lead epoch"
                );
            } else {
                tracing::debug!(
                    target: TARGET,
                    transition = "raise",
                    lead_epoch = epoch.get(),
                    highest_lead_epoch = self.highest.get(),
                    "a peer message raises the highest lead epoch"
                );
            }
            self.highest = epoch;
        }
        Ok(())
    }
}

/// What the accepting side does with a line it received.
#[derive(Debug, PartialEq)]
pub struct Answer {
    /// The line it sends back, if any.
    pub reply: Option<Vec<u8>>,
    /// Whether the link then closes.
    pub close: bool,
}

impl Answer {
    fn reply(reply: Vec<u8>) -> Self {
        Self {
            reply: Some(reply),
            close: false,
        }
    }

    fn closing(reply: Option<Vec<u8>>) -> Self {
        Self { reply, close: true }
    }

    fn none() -> Self {
        Self {
            reply: None,
            close: false,
        }
    }
}

/// The accepting side of one peer link.
#[derive(Debug)]
pub struct PeerLink {
    identity: Identity,
    /// The peer protocol version settled at `hello`; none before.
    settled: Option<ProtocolVersion>,
}

impl PeerLink {
    /// A link that waits for its `hello`, answered as `identity`.
    pub fn accepting(identity: Identity) -> Self {
        Self {
            identity,
            settled: None,
        }
    }

    /// Answers `line`, one message of the connecting Group member, checking
    /// the lead epoch it carries against `epochs`.
    pub fn receive(&mut self, epochs: &mut LeadEpochs, line: Vec<u8>) -> Answer {
        let message = match decode(line) {
            Ok(message) => message,
            Err(error) => {
                let failure =
                    failure_line(error.id, &CallError::protocol(error.failure, error.detail));
                return if self.settled.is_some() {
                    Answer::reply(failure)
                } else {
                    Answer::closing(Some(failure))
                };
            }
        };
        match (self.settled, message) {
            (None, Incoming::Request { id, call }) if call.method() == HELLO => {
                self.hello(epochs, &id, call)
            }
            (None, Incoming::Request { id, .. }) => Answer::closing(Some(failure_line(
                Some(id),
                &CallError::protocol(
                    ProtocolFailure::InvalidRequest,
                    "a peer link opens with `hello`",
                ),
            ))),
            (None, Incoming::Notification(_) | Incoming::Reply { .. }) => Answer::closing(None),
            (Some(_), Incoming::Request { id, call }) => Self::call(epochs, id, call),
            (Some(_), Incoming::Notification(_) | Incoming::Reply { .. }) => Answer::none(),
        }
    }

    /// Answers the link's `hello`: the Product, then the version, then the
    /// lead epoch.
    fn hello(&mut self, epochs: &mut LeadEpochs, id: &RequestId, call: Call) -> Answer {
        let refuse =
            |error: CallError| Answer::closing(Some(failure_line(Some(id.clone()), &error)));
        let hello: PeerHelloParams = match call.into_params().read() {
            Ok(hello) => hello,
            Err(error) => {
                return refuse(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("a Group member's `hello` is not the peer protocol's: {error}"),
                ));
            }
        };
        if let Some(error) = opening_refusal(&self.identity, hello.product, hello.protocol_version)
        {
            return refuse(error);
        }
        if let Err(details) = epochs.admit(hello.lead_epoch) {
            return refuse(stale(&details));
        }
        let settled = PEER_PROTOCOL_VERSION.min(hello.protocol_version);
        self.settled = Some(settled);
        Answer::reply(result_line(
            id,
            &PeerHelloResult {
                protocol_version: settled,
                lead_epoch: epochs.highest(),
            },
        ))
    }

    /// Answers a call on an open link.
    fn call(epochs: &mut LeadEpochs, id: RequestId, call: Call) -> Answer {
        match call.method() {
            LEAD_EPOCH => {
                let params: LeadEpochParams = match call.into_params().read() {
                    Ok(params) => params,
                    Err(error) => {
                        return Answer::reply(failure_line(
                            Some(id),
                            &CallError::protocol(
                                ProtocolFailure::InvalidParams,
                                format!("`group.lead_epoch` names a `lead_epoch`: {error}"),
                            ),
                        ));
                    }
                };
                match epochs.admit(params.lead_epoch) {
                    Ok(()) => Answer::reply(result_line(
                        &id,
                        &LeadEpochResult {
                            lead_epoch: epochs.highest(),
                        },
                    )),
                    Err(details) => Answer::reply(failure_line(Some(id), &stale(&details))),
                }
            }
            HELLO => Answer::reply(failure_line(
                Some(id),
                &CallError::protocol(
                    ProtocolFailure::InvalidRequest,
                    "a peer link opens with `hello` once",
                ),
            )),
            method => Answer::reply(failure_line(
                Some(id),
                &CallError::protocol(
                    ProtocolFailure::MethodNotFound,
                    format!("the peer protocol has no method `{method}`"),
                ),
            )),
        }
    }
}

/// `lead_epoch_stale` for `details`.
pub(in crate::group) fn stale(details: &LeadEpochStaleDetails) -> CallError {
    CallError::new(
        &LEAD_EPOCH_STALE,
        format!(
            "This message carries lead epoch {}, lower than {}, the highest this Group member has recorded.",
            details.lead_epoch, details.highest_lead_epoch
        ),
        details,
    )
}

/// The refusal of a peer link's opening message, `hello` or `group.join`,
/// from a Daemon of `product` speaking peer protocol `version`, checked in
/// ADR 0095's order by the Daemon `identity`: its Product, then its
/// version.
fn opening_refusal(
    identity: &Identity,
    product: Product,
    version: ProtocolVersion,
) -> Option<CallError> {
    if product != identity.product {
        let (message, details) = identity.not_in_group_product(product);
        return Some(CallError::new(&NOT_IN_PRODUCT, message, &details));
    }
    version_refusal(version)
        .map(|(message, details)| CallError::new(&PROTOCOL_VERSION_UNSUPPORTED, message, &details))
}

/// The message and details of `protocol_version_unsupported` for a Group
/// member that speaks peer protocol `found`; `None` when the two settle on
/// the lower minor of one major (ADR 0055). During `0.y` previews each
/// `0.y` minor counts as a major (ADR 0030).
fn version_refusal(found: ProtocolVersion) -> Option<(String, ProtocolVersionUnsupportedDetails)> {
    let own = PEER_PROTOCOL_VERSION;
    let fix = match PEER_PROTOCOL.rule.compatibility(own, found) {
        Compatibility::Compatible => return None,
        Compatibility::NewerMinor | Compatibility::NewerMajor => {
            format!("Upgrade this Daemon to a version that speaks peer protocol {found}.")
        }
        Compatibility::OlderMajor => {
            format!("Upgrade that Daemon to one that speaks peer protocol {own}.")
        }
    };
    Some((
        format!("This Group member speaks peer protocol {found}, and this Daemon speaks {own}."),
        ProtocolVersionUnsupportedDetails {
            engine_protocol_version: own,
            client_protocol_version: found,
            fix,
            handover: false,
        },
    ))
}

/// The line of the success of the request `id`.
fn result_line(id: &RequestId, result: &impl Serialize) -> Vec<u8> {
    success_line(id, result).expect("invariant: the peer protocol's results encode")
}

/// The line of a failure.
fn failure_line(id: Option<RequestId>, error: &CallError) -> Vec<u8> {
    line(&ErrorResponse {
        jsonrpc: Version,
        id,
        error: error.to_error_object(),
    })
}

/// The `peer_framing` fuzz target's body (ADR 0067): frames `data` in two
/// chunks under a small limit and has a fresh link answer each line, as a
/// Group member at lead epoch 1; the recorded lead epoch never goes down,
/// and the link answers no line after it closes. It panics only on a bug.
pub fn fuzz_peer_framing(data: &[u8]) {
    let mut splitter = Framer::new(4096);
    let mut frames = Vec::new();
    let split = data
        .first()
        .map_or(0, |first| usize::from(*first) % (data.len() + 1));
    splitter.feed(&data[..split], &mut frames);
    splitter.feed(&data[split..], &mut frames);
    frames.extend(splitter.finish());
    let mut accepting = PeerLink::accepting(Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse("0.4.0")
            .expect("invariant: the Product version is well formed"),
        channel: Channel::Installer,
    });
    let mut epochs = LeadEpochs::new(LeadEpoch::new(1));
    for frame in frames {
        let Frame::Line(line) = frame else {
            continue;
        };
        let before = epochs.highest();
        let answer = accepting.receive(&mut epochs, line);
        assert!(epochs.highest() >= before, "the lead epoch went down");
        if let Some(reply) = &answer.reply {
            assert!(
                serde_json::from_slice::<serde_json::Value>(reply).is_ok(),
                "a reply is one JSON message"
            );
        }
        if answer.close {
            break;
        }
    }
}

#[cfg(test)]
mod tests;
