//! The peer link's network side (ADR 0055): the peer listener a Group
//! member serves, and the one exchange of a Daemon that joins.
//!
//! The listener speaks mutual TLS 1.3 (ADR 0060). A Group member that
//! presents a certificate the group's authority signed opens a
//! [`PeerLink`], or sends one `group.renew` to have that certificate
//! renewed ([`renewal`]) or one `group.leave` to leave the group
//! ([`leaving`]); a Daemon that presents none may send one `group.join`.
//! The Lead Daemon answers each of these before it closes the link. Each
//! opening message is checked in ADR 0095's order, the Product first.
//!
//! The listener presents the identity the group store keeps and trusts
//! the revocation list it holds, both read again at each link, so a
//! renewal or a revocation counts from the next link on.
//!
//! Size: one concern, the peer listener's lifecycle and opening-message
//! dispatch (join, renew, leave, Run index feed, control-state replication,
//! and peer links) kept together so every peer link shares one TLS acceptor,
//! lead-epoch gate, and refusal path.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use data_encoding::BASE64;
use goodfetch_protocol::audit::{Listener, RefusalReason};
use goodfetch_protocol::catalog::{Product, ProtocolVersion};
use goodfetch_protocol::group::{
    CONTROL_STATE_PUSH, CONTROL_STATE_SYNC, GROUP_AUDIT_APPEND, GROUP_BACKUP_ANNOUNCED,
    GROUP_ERASURE, GROUP_ERASURE_SYNC, GROUP_EVENTS_SUBSCRIBE, GROUP_HEADROOM_REPORT,
    GROUP_LEAD_INFO, GROUP_LEDGER, GROUP_LIVE_VIEW_MINT, GROUP_LIVE_VIEW_RELAY,
    GROUP_MEMBER_EXISTS, GROUP_MEMBER_RE_REPORT, GROUP_MEMBERS_ELIGIBLE, GROUP_PEER_EXTENSION,
    GROUP_PROMOTION_NOTIFY, GROUP_RPC_FORWARD, GROUP_RUN_HANDOFF, GROUP_RUN_INDEX_LIST_ASSIGNED,
    GROUP_RUN_INDEX_LOOKUP, GROUP_RUN_PLACE, GROUP_TOKEN_CHECK, HELLO, JOIN, JOIN_TOKEN_REFUSED,
    LEAVE, LeadEpoch, PEER_PROTOCOL_VERSION, PeerAuditAppendParams, PeerBackupAnnouncedParams,
    PeerControlStatePushParams, PeerControlStateSyncParams, PeerErasureParams,
    PeerErasureSyncParams, PeerEventsSubscribeParams, PeerExtensionParams,
    PeerHeadroomReportParams, PeerJoinParams, PeerJoinResult, PeerLeadInfoParams, PeerLeaveParams,
    PeerLedgerParams, PeerLiveViewMintParams, PeerLiveViewRelayParams, PeerMemberReReportParams,
    PeerMembersEligibleParams, PeerPromotionNotifyParams, PeerRenewParams, PeerRpcForwardParams,
    PeerRunHandoffParams, PeerRunIndexListAssignedParams, PeerRunIndexLookupParams,
    PeerRunIndexReportParams, PeerRunPlaceParams, PeerTokenCheckParams, RENEW, RUN_INDEX_REPORT,
};
use goodfetch_protocol::jsonrpc::{ProtocolFailure, RequestId};
use goodfetch_protocol::tls::{CertificateFailure, KnownCertificateFailure};
use rustls::pki_types::{CertificateDer, CertificateRevocationListDer};
use rustls::server::ParsedCertificate;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Semaphore;
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;

use super::errors::{
    internal, lead_unconfirmed, membership_change_blocked, not_lead, protection_refusal,
    store_failed,
};
use super::identity::KeptIdentity;
use super::leadership::{ExchangeOutcome, LeadRefusal, LeadSnapshot, Leadership};
use super::protection::ControlProtection;
use super::store::{self, Admission, Certified, Joining};
use super::{
    Answer, GroupAuthority, GroupMemberName, GroupMemberPublicKey, LeadEpochs, PeerLink,
    PeerTlsError, accepting, client_verifier, failure_line, opening_refusal, result_line, stale,
};
use crate::audit::AuditLog;
use crate::call_error::CallError;
use crate::clock::Clock;
use crate::composition::PeerExtensionHandler;
use crate::control_state::{ControlStateRegistry, ReplicatedState};
use crate::endpoint::Refusals;
use crate::engine_context::{EngineContext, LocalDispatcher};
use crate::events::Events;
use crate::framing::{Call, Frame, Incoming, decode};
use crate::governor::Governor;
use crate::home::Home;
use crate::ledger::Ledger;
use crate::live_view::LiveView;
use crate::metrics::Metrics;
use crate::ops::connections_own;
use crate::product::Identity;
use crate::response_cache::ResponseCache;
use crate::run_index::RunIndex;
use crate::runs::Runs;
use crate::settings::Settings;
use crate::sync::{AsyncMutex, Mutex};
use crate::tasks::TaskOwner;
use crate::transport::{PeerListener, PeerStream, listen_peer};
use crate::user_store::UserStore;

use self::wire::{Lines, too_large, write};

/// The most peer links open at once; the listener closes one past them.
const OPEN_AT_MOST: usize = 64;

/// Maximum unread bytes drained from a refused TLS link before closing it.
const REFUSAL_DRAIN_LIMIT: usize = 32 * 1024;

/// Complete typed host dependencies for a production Daemon group peer link.
#[derive(Clone)]
pub(crate) struct PeerHost {
    pub(crate) engine: EngineContext,
    pub(crate) runs: Runs,
    pub(crate) live_view: Option<LiveView>,
    pub(crate) local_dispatcher: Arc<dyn LocalDispatcher>,
}

/// Typed read view over engine services shared with [`Peering`]: production
/// always implements this directly on [`PeerHost`], while isolated loopback
/// unit tests supply a fixture from `#[cfg(test)] mod loopback`.
pub(super) trait PeerServicesView: Send + Sync {
    fn engine(&self) -> Option<&EngineContext>;
    fn audit(&self) -> Option<&AuditLog>;
    fn settings(&self) -> Option<&Settings>;
    fn run_index(&self) -> Option<&RunIndex>;
    fn refusals(&self) -> Option<Refusals>;
    fn control_stores(&self) -> &Arc<ControlStateRegistry>;
    fn ledger(&self) -> Option<&Ledger>;
    fn response_cache(&self) -> Option<&ResponseCache>;
    fn events(&self) -> Option<&Events>;
    fn metrics(&self) -> Option<&Metrics>;
    fn home(&self) -> Option<&Home>;
    fn owner(&self) -> Option<&Arc<TaskOwner>>;
    fn governor(&self) -> Option<&Governor>;
    fn runs(&self) -> Option<&Runs>;
    fn live_view(&self) -> Option<&LiveView>;
    fn local_dispatcher(&self) -> Option<&Arc<dyn LocalDispatcher>>;
    fn sigterm_is_removal(&self) -> bool;
    fn peer_extensions(&self) -> &Arc<BTreeMap<&'static str, Arc<dyn PeerExtensionHandler>>>;
    fn group_membership_hooks(&self)
    -> &Arc<[Arc<dyn crate::engine_context::GroupMembershipHook>]>;
}

impl PeerServicesView for PeerHost {
    fn engine(&self) -> Option<&EngineContext> {
        Some(&self.engine)
    }

    fn audit(&self) -> Option<&AuditLog> {
        Some(self.engine.audit())
    }

    fn settings(&self) -> Option<&Settings> {
        Some(self.engine.settings())
    }

    fn run_index(&self) -> Option<&RunIndex> {
        Some(self.engine.run_index())
    }

    fn refusals(&self) -> Option<Refusals> {
        Some(self.engine.refusals())
    }

    fn control_stores(&self) -> &Arc<ControlStateRegistry> {
        self.engine.control_stores()
    }

    fn ledger(&self) -> Option<&Ledger> {
        Some(self.engine.ledger())
    }

    fn response_cache(&self) -> Option<&ResponseCache> {
        Some(self.engine.response_cache())
    }

    fn events(&self) -> Option<&Events> {
        Some(self.engine.events())
    }

    fn metrics(&self) -> Option<&Metrics> {
        Some(self.engine.metrics())
    }

    fn home(&self) -> Option<&Home> {
        Some(self.engine.home())
    }

    fn owner(&self) -> Option<&Arc<TaskOwner>> {
        Some(self.engine.owner())
    }

    fn governor(&self) -> Option<&Governor> {
        Some(self.engine.governor())
    }

    fn runs(&self) -> Option<&Runs> {
        Some(&self.runs)
    }

    fn live_view(&self) -> Option<&LiveView> {
        self.live_view.as_ref()
    }

    fn local_dispatcher(&self) -> Option<&Arc<dyn LocalDispatcher>> {
        Some(&self.local_dispatcher)
    }

    fn sigterm_is_removal(&self) -> bool {
        self.engine.sigterm_is_removal()
    }

    fn peer_extensions(&self) -> &Arc<BTreeMap<&'static str, Arc<dyn PeerExtensionHandler>>> {
        self.engine.peer_extensions()
    }

    fn group_membership_hooks(
        &self,
    ) -> &Arc<[Arc<dyn crate::engine_context::GroupMembershipHook>]> {
        self.engine.group_membership_hooks()
    }
}

/// Engine services shared with the peer listener: production always carries a
/// complete typed [`PeerHost`].
#[derive(Clone)]
pub(super) struct PeerServices(pub(super) Arc<dyn PeerServicesView>);

impl PeerServices {
    pub(super) fn engine(&self) -> Option<&EngineContext> {
        self.0.engine()
    }

    pub(super) fn audit(&self) -> Option<&AuditLog> {
        self.0.audit()
    }

    pub(super) fn settings(&self) -> Option<&Settings> {
        self.0.settings()
    }

    pub(super) fn run_index(&self) -> Option<&RunIndex> {
        self.0.run_index()
    }

    pub(super) fn refusals(&self) -> Option<Refusals> {
        self.0.refusals()
    }

    pub(super) fn control_stores(&self) -> &Arc<ControlStateRegistry> {
        self.0.control_stores()
    }

    pub(super) fn ledger(&self) -> Option<&Ledger> {
        self.0.ledger()
    }

    pub(super) fn response_cache(&self) -> Option<&ResponseCache> {
        self.0.response_cache()
    }

    pub(super) fn events(&self) -> Option<&Events> {
        self.0.events()
    }

    pub(super) fn metrics(&self) -> Option<&Metrics> {
        self.0.metrics()
    }

    pub(super) fn home(&self) -> Option<&Home> {
        self.0.home()
    }

    pub(super) fn owner(&self) -> Option<&Arc<TaskOwner>> {
        self.0.owner()
    }

    pub(super) fn governor(&self) -> Option<&Governor> {
        self.0.governor()
    }

    pub(super) fn runs(&self) -> Option<&Runs> {
        self.0.runs()
    }

    pub(super) fn live_view(&self) -> Option<&LiveView> {
        self.0.live_view()
    }

    pub(super) fn local_dispatcher(&self) -> Option<&Arc<dyn LocalDispatcher>> {
        self.0.local_dispatcher()
    }

    pub(super) fn sigterm_is_removal(&self) -> bool {
        self.0.sigterm_is_removal()
    }

    pub(super) fn peer_extensions(
        &self,
    ) -> &Arc<BTreeMap<&'static str, Arc<dyn PeerExtensionHandler>>> {
        self.0.peer_extensions()
    }

    pub(super) fn group_membership_hooks(
        &self,
    ) -> &Arc<[Arc<dyn crate::engine_context::GroupMembershipHook>]> {
        self.0.group_membership_hooks()
    }
}

impl From<PeerHost> for PeerServices {
    fn from(host: PeerHost) -> Self {
        Self(Arc::new(host))
    }
}

/// What the peer listener answers with.
pub(super) struct Peering {
    /// The Daemon's identity, whose Product the group's is.
    identity: Identity,
    /// Its Group member name.
    name: String,
    /// What the listener presented at its last link.
    presenting: Mutex<Presenting>,
    /// The group store.
    store: UserStore,
    clock: Clock,
    /// The lead epochs every peer link durably records; held across the
    /// SQLite write so no concurrent link observes an unpersisted raise.
    epochs: AsyncMutex<LeadEpochs>,
    /// Lead Daemon confirmation and fencing state (ADR 0055).
    leadership: Mutex<Leadership>,
    /// Monotonic deadline until which a Kubernetes Lead Daemon's `StatefulSet`
    /// confirmation lease remains valid (`None` in VM mode or once self-fenced).
    k8s_lease_deadline: Mutex<Option<tokio::time::Instant>>,
    /// Re-reporting gate blocking Slice grants after promotion until Group
    /// members have re-reported their kept state (ADR 0055).
    re_reporting: backup::ReReportingGate,
    /// Durable post-promotion recovery progress persisted in `group-store.sqlite`
    /// while any promotion recovery gate remains pending.
    promotion_recovery: Mutex<Option<store::PromotionRecovery>>,
    /// Serializes durable `promotion_recovery` saves, clears, and demotions so
    /// an older `save_promotion_recovery` can never overwrite a later
    /// `clear_promotion_recovery` or demotion delete (ADR 0055).
    pub(super) promotion_recovery_write_lock: AsyncMutex<()>,
    /// Coalesces background `re_report_to_lead` retry loops on a Group member
    /// so at most one retry task runs at a time.
    re_report_retry_running: Arc<crate::sync::AtomicBool>,
    /// Replicated read-mostly control-state snapshots and versions (ADR 0055).
    control_state: AsyncMutex<ReplicatedState>,
    /// Quorum protection and post-promotion recovery state for replicated
    /// control-state stores (ADR 0055, `## Confirmation across promotion`).
    control_protection: Mutex<ControlProtection>,
    /// Wakes callers waiting for a protected control-state version to reach
    /// majority durable persistence or for recovery/leadership changes.
    control_protection_notify: Arc<tokio::sync::Notify>,
    /// Wakes the Lead Daemon's control-state replicator on new writes or joins.
    control_wake: Arc<tokio::sync::Notify>,
    /// Single-owner refresh channel to the Lead Daemon's control-state publisher.
    control_refresh: Mutex<control_state::ControlRefreshSlot>,
    /// Last observed Lead Daemon reachability for metrics & events.
    lead_reachability: limits::LeadReachability,
    /// 10-minute bounded cache of named-token verifications.
    token_cache: limits::TokenCheckCache,
    /// Erasures awaiting acknowledgement from temporarily offline Group members.
    pending_erasures: erasure::PendingErasures,
    /// Cached Run and Session ownership routes (ADR 0055).
    route_cache: routing::RouteCache,
    /// Lead Daemon's view of every Group member's headroom, capabilities and
    /// `daemon.advertise_url` (ADR 0055).
    directory: routing::MemberDirectory,
    /// In-memory single-use Live view redirect tokens (ADRs 0055 and 0149).
    live_view_tokens: routing::LiveViewTokens,
    /// Runs that have moved off this Group member (ADR 0055).
    moved_runs: routing::MovedRuns,
    /// Active authenticated peer links by ID, so revoking a Group member
    /// immediately closes its existing open link(s) (ADR 0055, issue 670).
    active_links: Mutex<ActiveLinks>,
    /// Serializes `TakeSlice` / `GiveBack` member RPCs so member-assigned
    /// ledger sequences commit on the Lead Daemon in strict monotonic order
    /// (ADR 0055).
    ledger_mutation_lock: AsyncMutex<()>,
    /// Serializes saved-identity write-backs so member-assigned writeback
    /// sequences commit on the Lead Daemon in strict monotonic order.
    writeback_lock: AsyncMutex<()>,
    /// Parent `daemon group` task starter, set at `peering::start_with_mode` so
    /// in-place demotion can swap role tasks without stopping the peer link.
    group_owner: std::sync::OnceLock<crate::tasks::TaskStarter>,
    /// Child task owner holding role-specific background tasks (lead tasks vs
    /// member tasks), swapped atomically on in-place demotion (ADR 0055).
    role_tasks: Mutex<Option<TaskOwner>>,
    /// Engine services (settings, Run index, endpoint refusals, ledger, cache).
    services: PeerServices,
    /// Weak self-handle set once at `peering::start` so membership hooks can
    /// build a [`GroupPeer`] without forming a strong `Arc` cycle.
    self_peer: std::sync::OnceLock<std::sync::Weak<Self>>,
}

/// Active authenticated peer links currently served by [`Peering`].
#[derive(Default)]
struct ActiveLinks {
    next_id: u64,
    links: BTreeMap<u64, (CertificateDer<'static>, CancellationToken)>,
}

/// RAII guard removing an authenticated peer link from [`ActiveLinks`] when
/// [`Peering::answer`] finishes.
struct ActiveLinkGuard<'a> {
    peering: &'a Peering,
    id: u64,
}

impl Drop for ActiveLinkGuard<'_> {
    fn drop(&mut self) {
        if let Some(mut active) = self.peering.active_links.lock_on_drop() {
            active.links.remove(&self.id);
        }
    }
}

/// The TLS side of the listener, and the certificate and revocation list
/// it was made of.
#[derive(Clone)]
struct Presenting {
    certificate: CertificateDer<'static>,
    /// The list it enforces, which the Lead Daemon hands a Group member
    /// that joins or renews.
    revocations: CertificateRevocationListDer<'static>,
    acceptor: TlsAcceptor,
    verifier: Arc<dyn rustls::server::danger::ClientCertVerifier>,
}

impl Presenting {
    /// The TLS side presenting `kept` at `clock`.
    ///
    /// # Errors
    ///
    /// [`PeerTlsError`] when the kept certificate, key or authority is
    /// unusable.
    fn of(kept: &KeptIdentity, clock: Clock) -> Result<Self, PeerTlsError> {
        let trust = kept.trust();
        let verifier = client_verifier(&trust)?;
        Ok(Self {
            certificate: kept.certificate.clone(),
            revocations: kept.revocations.clone(),
            acceptor: TlsAcceptor::from(Arc::new(accepting(kept.presented(), &trust, clock)?)),
            verifier,
        })
    }

    /// Whether this snapshot already presents `kept`'s certificate and
    /// revocation list.
    fn matches(&self, kept: &KeptIdentity) -> bool {
        kept.certificate == self.certificate && kept.revocations == self.revocations
    }

    /// Completes the server-side mutual TLS 1.3 handshake on `stream`,
    /// returning the revocation list enforced during that handshake alongside
    /// the authenticated stream, or the handshake error together with the raw
    /// stream so the caller can half-close (`FIN`) and drain it cleanly.
    async fn accept(
        &self,
        stream: PeerStream,
    ) -> Result<
        (
            CertificateRevocationListDer<'static>,
            tokio_rustls::server::TlsStream<PeerStream>,
        ),
        (std::io::Error, PeerStream),
    > {
        let stream = self.acceptor.accept(stream).into_fallible().await?;
        Ok((self.revocations.clone(), stream))
    }

    /// Re-verifies `chain` against this snapshot if its revocation list moved
    /// past `previous`, returning the refreshed list when it changed and still
    /// trusts `chain`, `None` when unchanged, or the verification error.
    fn verify_if_revocations_changed(
        &self,
        previous: &CertificateRevocationListDer<'_>,
        chain: &[CertificateDer<'_>],
        clock: Clock,
    ) -> Result<Option<CertificateRevocationListDer<'static>>, rustls::Error> {
        if &self.revocations == previous {
            return Ok(None);
        }
        self.verify_peer_chain(chain, clock)?;
        Ok(Some(self.revocations.clone()))
    }

    /// Re-verifies `chain` against this snapshot's authority and revocation
    /// list at `clock`, closing the TOCTOU window between TLS accept and
    /// active-link registration (ADR 0055, issue 670).
    fn verify_peer_chain(
        &self,
        chain: &[CertificateDer<'_>],
        clock: Clock,
    ) -> Result<(), rustls::Error> {
        let Some((end_entity, intermediates)) = chain.split_first() else {
            return Ok(());
        };
        let now = rustls::pki_types::UnixTime::since_unix_epoch(
            clock
                .wall()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .unwrap_or_default(),
        );
        self.verifier
            .verify_client_cert(end_entity, intermediates, now)
            .map(|_| ())
    }
}

/// Starts the peer listener on `listener`, presenting `kept`'s
/// certificate, for the Daemon `identity` of the group whose store is
/// `store` and whose highest lead epoch it recorded is `lead_epoch`, and
/// keeps that certificate renewed; both run until the engine stops or the
/// Daemon leaves its group ([`stop`]).
///
/// # Errors
///
/// [`PeerTlsError`] when the kept certificate, key or authority is
/// unusable.
pub(super) async fn start(
    host: PeerHost,
    identity: Identity,
    store: UserStore,
    listener: PeerListener,
    kept: &KeptIdentity,
    lead_epoch: LeadEpoch,
    members: Vec<String>,
) -> Result<Arc<Peering>, PeerTlsError> {
    start_with_mode(
        host,
        identity,
        store,
        listener,
        kept,
        lead_epoch,
        members,
        false,
        BTreeSet::new(),
    )
    .await
}

pub(super) fn initial_promotion_recovery(
    kept: &KeptIdentity,
    lead_epoch: LeadEpoch,
    members: &[String],
    promoted: bool,
    expected_re_report: BTreeSet<String>,
) -> Option<store::PromotionRecovery> {
    if !promoted || !kept.is_lead() {
        return None;
    }
    let mut previous_members: BTreeSet<String> = members.iter().cloned().collect();
    previous_members.insert(kept.name.clone());
    if previous_members.len() <= 1 && expected_re_report.is_empty() {
        return None;
    }
    let mut self_set = BTreeSet::new();
    self_set.insert(kept.name.clone());
    Some(store::PromotionRecovery {
        lead_epoch,
        backup_epoch: LeadEpoch::new(lead_epoch.get().saturating_sub(1)),
        backup_id: String::new(),
        previous_members,
        recovered_from: self_set.clone(),
        previous_recorded: self_set,
        expected_re_report,
        reported_re_report: BTreeSet::new(),
    })
}

/// Starts the peer listener with explicit promotion mode and expected
/// re-reporting members (ADR 0055).
#[expect(
    clippy::too_many_arguments,
    reason = "peer listener startup takes host, identity, store, listener, epoch, member roster, and promotion gate"
)]
pub(super) async fn start_with_mode(
    host: PeerHost,
    identity: Identity,
    store: UserStore,
    listener: PeerListener,
    kept: &KeptIdentity,
    lead_epoch: LeadEpoch,
    members: Vec<String>,
    promoted: bool,
    expected_re_report: BTreeSet<String>,
) -> Result<Arc<Peering>, PeerTlsError> {
    let recovery =
        initial_promotion_recovery(kept, lead_epoch, &members, promoted, expected_re_report);
    let startup = if promoted {
        LeadStartup::PromotedFresh {
            recovery,
            defer_initial_notify: false,
        }
    } else if let Some(rec) = recovery {
        LeadStartup::ResumingPromoted(rec)
    } else {
        LeadStartup::Normal
    };
    start_with_startup(
        host, identity, store, listener, kept, lead_epoch, members, startup,
    )
    .await
}

/// How a Lead Daemon boots inside [`Peering::new_with_startup`].
pub(super) enum LeadStartup {
    /// Normal Lead Daemon startup or `group init` at `lead_epoch`.
    Normal,
    /// Fresh promotion (`group.promote`) with optional initial recovery state.
    PromotedFresh {
        recovery: Option<store::PromotionRecovery>,
        defer_initial_notify: bool,
    },
    /// Restart (`peering::resume`) of a promoted Lead Daemon with pending
    /// durable `promotion_recovery` at `lead_epoch`.
    ResumingPromoted(store::PromotionRecovery),
    /// Restart (`peering::resume`) of a Lead Daemon whose durable store already
    /// recorded `highest > bound` (or stale `promotion_recovery`): boots
    /// permanently fenced at `bound` against `highest`.
    Fenced { bound: LeadEpoch },
}

#[expect(
    clippy::too_many_arguments,
    reason = "peer listener startup takes host, identity, store, listener, epoch, member roster, and LeadStartup mode"
)]
pub(super) async fn start_with_startup(
    host: PeerHost,
    identity: Identity,
    store: UserStore,
    listener: PeerListener,
    kept: &KeptIdentity,
    lead_epoch: LeadEpoch,
    members: Vec<String>,
    startup: LeadStartup,
) -> Result<Arc<Peering>, PeerTlsError> {
    let engine = host.engine.clone();
    let is_fenced_lead = kept.is_lead() && matches!(startup, LeadStartup::Fenced { .. });
    let defer_initial_notify = matches!(
        startup,
        LeadStartup::PromotedFresh {
            defer_initial_notify: true,
            ..
        }
    );
    let peering = Arc::new(Peering::new_with_startup(
        identity,
        store,
        kept,
        lead_epoch,
        members,
        startup,
        engine.clock(),
        PeerServices::from(host),
    )?);
    peering.set_self_peer(Arc::downgrade(&peering));
    peering.hydrate_control_state().await;
    attach_engine_peer_handles(&engine, &peering, &kept.name).await;
    let erasure_sync_hold = if kept.is_lead() {
        None
    } else {
        // Pull and apply any erasures queued while this Group member was
        // unreachable before accepting peer calls, pushing headroom, or
        // serving cached entries (ADRs 0046 and 0055).
        if let Err(error) = peering.sync_pending_erasures_once().await {
            tracing::warn!(
                %error,
                "initial group erasure sync deferred; pausing Response cache reads while retrying in background"
            );
            Some(engine.response_cache().hold_reads_until_erasure_sync())
        } else {
            None
        }
    };
    let local_redirect = limits::start_local_redirect(&peering).await;
    let group = engine.owner().part("daemon group");
    let group_starter = (*group).clone();
    let k8s_lead = kept.is_lead() && !is_fenced_lead && peering.kubernetes_client().await.is_some();
    if k8s_lead {
        let _ = peering.confirm_kubernetes_once().await;
    }
    let _ = peering.group_owner.set(group_starter.clone());
    {
        let mut role_slot = peering.role_tasks.lock();
        let role_tasks = group_starter.part("role tasks");
        if k8s_lead {
            role_tasks.spawn(confirmation::confirm_kubernetes(
                Arc::clone(&peering),
                role_tasks.part("kubernetes lead lease"),
            ));
        } else if !is_fenced_lead && (peering.is_unconfirmed() || peering.needs_previous_majority())
        {
            role_tasks.spawn(confirmation::confirm_majority(
                Arc::clone(&peering),
                role_tasks.part("lead confirmation"),
            ));
        }
        if kept.is_lead() && !is_fenced_lead {
            spawn_lead_role_tasks(&peering, &role_tasks, defer_initial_notify);
        } else if !kept.is_lead() {
            spawn_member_role_tasks(&peering, &role_tasks, erasure_sync_hold);
        }
        *role_slot = Some(role_tasks);
    }
    engine.hold_peer_link(
        group,
        Arc::new(PeerLinkControlImpl {
            peering: Arc::clone(&peering),
        }),
    );
    group_starter.spawn(Arc::clone(&peering).serve(listener, group_starter.part("peer link")));
    if let Some(redirect) = local_redirect {
        group_starter.spawn(limits::serve_local_redirect(
            Arc::clone(&peering),
            redirect,
            group_starter.part("group redirect"),
        ));
    }
    group_starter.spawn(renewal::keep_renewed(
        Arc::clone(&peering),
        group_starter.part("certificate renewal"),
    ));
    group_starter.spawn(routing::push_headroom(
        Arc::clone(&peering),
        group_starter.part("headroom push"),
    ));
    Ok(peering)
}

async fn attach_engine_peer_handles(
    engine: &EngineContext,
    peering: &Arc<Peering>,
    member_name: &str,
) {
    engine.set_group_member(Some(member_name.to_owned()));
    engine
        .ledger()
        .set_own_redirect_member(Some(member_name.to_owned()));
    engine
        .ledger()
        .set_authority(Some(Arc::new(limits::GroupMemberLedger::new(
            Arc::clone(peering),
            tokio::runtime::Handle::current(),
        ))));
    engine.set_erasure_broadcaster(Some(Arc::new(erasure::GroupErasureBroadcaster::new(
        Arc::clone(peering),
    ))));
    engine.set_group_router(Some(Arc::new(GroupRouterImpl::new(Arc::clone(peering)))));
    engine
        .set_group_peer(Some(Arc::new(GroupPeerImpl::new(Arc::clone(peering)))))
        .await;
}

fn spawn_lead_role_tasks(
    peering: &Arc<Peering>,
    role_tasks: &TaskOwner,
    defer_initial_notify: bool,
) {
    if peering.has_pending_promotion_recovery() {
        role_tasks.spawn(backup::notify_promotion_until_reconciled(
            Arc::clone(peering),
            role_tasks.part("promotion notify"),
            defer_initial_notify,
        ));
    }
    role_tasks.spawn(control_state::replicate_control_state(
        Arc::clone(peering),
        role_tasks.part("control state replication"),
    ));
    role_tasks.spawn(erasure::retry_pending_erasures(
        Arc::clone(peering),
        role_tasks.part("group erasure retries"),
    ));
    role_tasks.spawn(backup::backup_periodically(
        Arc::clone(peering),
        role_tasks.part("group backups"),
    ));
}

fn spawn_member_role_tasks(
    peering: &Arc<Peering>,
    role_tasks: &TaskOwner,
    erasure_sync_hold: Option<crate::response_cache::ErasureSyncHold>,
) {
    role_tasks.spawn(run_index::feed_run_index(
        Arc::clone(peering),
        role_tasks.part("run index feed"),
    ));
    role_tasks.spawn(audit::feed_audit_log(
        Arc::clone(peering),
        role_tasks.part("audit log feed"),
    ));
    role_tasks.spawn(control_state::sync_control_state(
        Arc::clone(peering),
        role_tasks.part("control state sync"),
    ));
    if let Some(hold) = erasure_sync_hold {
        role_tasks.spawn(erasure::sync_pending_erasures(
            Arc::clone(peering),
            hold,
            role_tasks.part("group erasure sync"),
        ));
    }
}

/// The typed control handle of the running peer link on `engine`, if this
/// Daemon is currently in a group.
pub(super) fn running(
    engine: &EngineContext,
) -> Option<Arc<dyn crate::engine_context::PeerLinkControl>> {
    engine.peer_link_control()
}

/// Stops the peer listener and the certificate's renewal of a Daemon that
/// left its group: once this answers, the listener's address is free and its
/// *group redirect* row has been removed from the per-user Usage ledger.
pub(super) async fn stop(engine: &EngineContext) {
    let member = engine.ledger().own_redirect_member();
    let running_peering = running(engine);
    let version = running_peering
        .as_ref()
        .map(|control| control.product_version().clone());
    engine.stop_peer_link().await;
    if let Some(peering) = running_peering {
        peering.stop_role_tasks().await;
    }
    engine.set_group_router(None);
    engine.set_group_peer(None).await;
    engine.set_erasure_broadcaster(None);
    engine.ledger().set_authority(None);
    engine.ledger().set_own_redirect_member(None);
    if let Some(member) = member {
        let ledger = engine.ledger().clone();
        let _ = engine
            .owner()
            .blocking(move || ledger.remove_group_redirect(&member))
            .await;
    }
    if let Some(version) = version {
        let token_path = engine
            .home()
            .per_major(&version)
            .join(limits::REDIRECT_TOKEN_FILE);
        #[expect(
            clippy::disallowed_methods,
            reason = "runs inside owner.blocking on a dedicated blocking thread, never on an async worker"
        )]
        let _ = engine
            .owner()
            .blocking(move || std::fs::remove_file(token_path))
            .await;
    }
    engine.set_group_member(None);
    engine.settings().refresh().await;
}

/// Serves the peer link again when the Daemon starts in a group: listens
/// at the address its group store keeps. A Daemon in no group, or whose
/// engine keeps no group store, listens for nothing.
pub(crate) async fn resume(host: PeerHost, identity: Identity) {
    let _ = resume_peering(host, identity).await;
}

pub(super) async fn resume_peering(host: PeerHost, identity: Identity) -> Option<Arc<Peering>> {
    let engine = host.engine.clone();
    let store = engine.user_store(&store::STORE).cloned()?;
    let (kept, highest_epoch, bound_epoch) = match store::identity_with_epochs(&store).await {
        Ok(Some(kept)) => kept,
        Ok(None) => return None,
        Err(error) => {
            tracing::warn!(%error, "the group store cannot be read; the peer listener stays closed");
            return None;
        }
    };
    let (members, startup) = if kept.is_lead() {
        let members = match store::members(&store).await {
            Ok(members) => members.into_iter().map(|member| member.name).collect(),
            Err(error) => {
                tracing::warn!(%error, "the group store's members cannot be read; the peer listener stays closed");
                return None;
            }
        };
        let persisted_recovery = match store::load_promotion_recovery(&store).await {
            Ok(recovery) => recovery,
            Err(error) => {
                tracing::warn!(%error, "the group store's promotion recovery state cannot be read; the peer listener stays closed");
                return None;
            }
        };
        let startup = if highest_epoch > bound_epoch {
            let bound = if bound_epoch.get() > 0 {
                bound_epoch
            } else {
                persisted_recovery
                    .as_ref()
                    .map_or(bound_epoch, |rec| rec.lead_epoch)
            };
            LeadStartup::Fenced { bound }
        } else if let Some(rec) = persisted_recovery {
            if rec.lead_epoch < highest_epoch {
                LeadStartup::Fenced {
                    bound: rec.lead_epoch,
                }
            } else {
                LeadStartup::ResumingPromoted(rec)
            }
        } else {
            LeadStartup::Normal
        };
        (members, startup)
    } else {
        (Vec::new(), LeadStartup::Normal)
    };
    let listener = match listen_peer(&kept.peer_address).await {
        Ok(listener) => listener,
        Err(error) => {
            tracing::warn!(%error, address = %kept.peer_address, "the peer listener cannot listen again");
            return None;
        }
    };
    match start_with_startup(
        host,
        identity,
        store,
        listener,
        &kept,
        highest_epoch,
        members,
        startup,
    )
    .await
    {
        Err(error) => {
            tracing::warn!(%error, "the peer listener cannot present the kept identity");
            None
        }
        Ok(peering) => {
            engine.settings().refresh().await;
            let _ = peering.resume_assigned_runs().await;
            Some(peering)
        }
    }
}

/// Typed [`crate::engine_context::PeerLinkControl`] bridge for a running
/// Daemon group [`Peering`].
struct PeerLinkControlImpl {
    peering: Arc<Peering>,
}

impl crate::engine_context::PeerLinkControl for PeerLinkControlImpl {
    fn product_version(&self) -> &goodfetch_protocol::connection::ProductVersion {
        &self.peering.identity.product_version
    }

    fn require_confirmed_lead(&self) -> Result<LeadEpoch, CallError> {
        self.peering.require_confirmed_lead()
    }

    fn require_membership_change_allowed(&self) -> Result<LeadEpoch, CallError> {
        self.peering.require_membership_change_allowed()
    }

    fn require_protected_action_allowed(&self) -> Result<LeadEpoch, CallError> {
        self.peering.require_protected_action_allowed()
    }

    fn publish_protected_control_store(
        &self,
        store_name: String,
        content: Option<String>,
        deadline: tokio::time::Instant,
        cancel: CancellationToken,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        Option<goodfetch_protocol::group::ControlStateSnapshot>,
                        CallError,
                    >,
                > + Send,
        >,
    > {
        let peering = Arc::clone(&self.peering);
        Box::pin(async move {
            peering
                .publish_protected_control_store(&store_name, content, deadline, &cancel)
                .await
        })
    }

    fn is_lead_member(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool, CallError>> + Send>> {
        let peering = Arc::clone(&self.peering);
        Box::pin(async move { peering.is_lead_member().await })
    }

    fn retain_saved_identity_writeback(
        &self,
        name: String,
        sealed_record_base64: String,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<u64, CallError>> + Send>> {
        let peering = Arc::clone(&self.peering);
        Box::pin(async move {
            peering
                .retain_saved_identity_writeback(name, sealed_record_base64)
                .await
        })
    }

    fn lead_status(
        &self,
        confirm: bool,
    ) -> Result<goodfetch_protocol::group::GroupLeadStatus, CallError> {
        let snapshot = if confirm {
            self.peering.confirm_by_operator()?
        } else {
            self.peering.lead_status()?
        };
        Ok(goodfetch_protocol::group::GroupLeadStatus {
            name: self.peering.name().to_owned(),
            lead_epoch: snapshot.lead_epoch,
            confirmed: snapshot.confirmed,
            confirmed_by_operator: snapshot.confirmed_by_operator,
            warning: snapshot
                .confirmed_by_operator
                .then(|| super::leadership::OPERATOR_CONFIRM_WARNING.to_owned()),
        })
    }

    fn on_member_removed(&self, member: &str) {
        self.peering.on_member_removed(member);
    }

    fn drain_and_handoff_for_removal(
        &self,
        grace: Duration,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = crate::engine_context::GroupRemovalSummary> + Send>,
    > {
        let peering = Arc::clone(&self.peering);
        Box::pin(async move { peering.drain_and_handoff_for_removal(grace).await })
    }

    fn take_group_backup(
        &self,
        destination: Option<String>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<goodfetch_protocol::group::GroupBackupTaken, CallError>,
                > + Send,
        >,
    > {
        let peering = Arc::clone(&self.peering);
        Box::pin(async move { peering.take_group_backup(destination).await })
    }

    fn stop_role_tasks(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        let role_tasks = self.peering.role_tasks.lock().take();
        Box::pin(async move {
            if let Some(role_tasks) = role_tasks {
                role_tasks.stop().await;
            }
        })
    }

    fn run_demotion(
        &self,
        work: Box<
            dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send,
        >,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        let peering = Arc::clone(&self.peering);
        Box::pin(async move {
            let _recovery_guard = peering.promotion_recovery_write_lock.lock().await;
            peering.demote_leadership();
            work().await;
        })
    }
}

/// Accepts peer links on `listener` until `owner` stops, each answered by
/// a task of its own: at most [`OPEN_AT_MOST`] at once.
///
/// # Cancel safety
///
/// Dropping the future stops accepting; the links are `owner`'s, which its
/// stop ends.
/// Engine hook bridging `EngineContext::group_router()` into the running
/// Daemon group [`Peering`].
pub(super) struct GroupRouterImpl {
    peering: Arc<Peering>,
}

impl GroupRouterImpl {
    pub(super) fn new(peering: Arc<Peering>) -> Self {
        Self { peering }
    }
}

impl crate::engine_context::GroupRouter for GroupRouterImpl {
    fn route_unary(
        &self,
        call: crate::engine_context::ForwardedCall,
        run_id: Option<goodfetch_protocol::run::RunId>,
        placement: Option<goodfetch_protocol::group::PlacementRequest>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<crate::engine_context::RoutedCall, CallError>>
                + Send,
        >,
    > {
        let peering = Arc::clone(&self.peering);
        Box::pin(async move { peering.route_unary_call(call, run_id, placement).await })
    }

    fn verify_streaming_run_ownership(
        &self,
        run_id: goodfetch_protocol::run::RunId,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), CallError>> + Send>> {
        let peering = Arc::clone(&self.peering);
        Box::pin(async move { peering.verify_streaming_run_ownership(&run_id).await })
    }

    fn route_events(
        &self,
        run_id: goodfetch_protocol::run::RunId,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<crate::engine_context::EventsRoute, CallError>>
                + Send,
        >,
    > {
        let peering = Arc::clone(&self.peering);
        Box::pin(async move { peering.route_events_for(&run_id).await })
    }

    fn forward_events(
        &self,
        owner: String,
        peer_address: String,
        params: goodfetch_protocol::events::EventsSubscribeParams,
        for_model: bool,
    ) -> crate::engine_context::ForwardedEventsFuture {
        let peering = Arc::clone(&self.peering);
        Box::pin(async move {
            peering
                .forward_events_stream(owner, peer_address, params, for_model)
                .await
        })
    }

    fn route_live_view(
        &self,
        session: goodfetch_protocol::page::SessionId,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<crate::engine_context::LiveViewRoute, CallError>,
                > + Send,
        >,
    > {
        let peering = Arc::clone(&self.peering);
        Box::pin(async move { peering.route_live_view_for(&session).await })
    }

    fn open_live_view_relay(
        &self,
        owner: String,
        peer_address: String,
        session: goodfetch_protocol::page::SessionId,
        screen: goodfetch_protocol::live_view::LiveViewScreen,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<crate::engine_context::LiveViewRelay, CallError>,
                > + Send,
        >,
    > {
        let peering = Arc::clone(&self.peering);
        Box::pin(async move {
            peering
                .open_live_view_relay_stream(owner, peer_address, session, screen)
                .await
        })
    }

    fn verify_live_view_token(
        &self,
        session: &goodfetch_protocol::page::SessionId,
        token: &str,
    ) -> bool {
        self.peering.verify_live_view_token(session, token)
    }

    fn handoff_after_drain(
        &self,
        deadline: tokio::time::Instant,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        let peering = Arc::clone(&self.peering);
        Box::pin(async move {
            peering.handoff_after_drain(deadline).await;
        })
    }

    fn member_name(&self) -> &str {
        self.peering.name()
    }
}

/// Public [`crate::engine_context::GroupPeer`] bridge exposed on
/// `EngineContext::group_peer()` for contribution crates (ADRs 0054, 0055 and
/// 0087).
pub(super) struct GroupPeerImpl {
    peering: Arc<Peering>,
}

impl GroupPeerImpl {
    pub(super) fn new(peering: Arc<Peering>) -> Self {
        Self { peering }
    }
}

impl crate::engine_context::GroupPeer for GroupPeerImpl {
    fn member_name(&self) -> &str {
        self.peering.name()
    }

    fn directory_changes(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        Some(self.peering.directory.subscribe_changes())
    }

    fn is_lead(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool, CallError>> + Send>> {
        let peering = Arc::clone(&self.peering);
        Box::pin(async move { peering.is_lead_member().await })
    }

    fn eligible_members(
        &self,
        request: goodfetch_protocol::group::PlacementRequest,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<Vec<goodfetch_protocol::group::MemberRoute>, CallError>,
                > + Send,
        >,
    > {
        let peering = Arc::clone(&self.peering);
        Box::pin(async move { peering.query_eligible_members(&request).await })
    }

    fn member_route(
        &self,
        member: String,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<Option<goodfetch_protocol::group::MemberRoute>, CallError>,
                > + Send,
        >,
    > {
        let peering = Arc::clone(&self.peering);
        Box::pin(async move { peering.resolve_member_route(&member).await })
    }

    fn call_member_extension(
        &self,
        member: String,
        peer_address: String,
        extension_method: String,
        payload: serde_json::Value,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<serde_json::Value, CallError>> + Send>,
    > {
        let peering = Arc::clone(&self.peering);
        Box::pin(async move {
            peering
                .invoke_member_extension(&member, &peer_address, extension_method, payload)
                .await
        })
    }

    fn call_lead_extension(
        &self,
        extension_method: String,
        payload: serde_json::Value,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<serde_json::Value, CallError>> + Send>,
    > {
        let peering = Arc::clone(&self.peering);
        Box::pin(async move {
            peering
                .invoke_lead_extension(extension_method, payload)
                .await
        })
    }

    fn call_member_rpc(
        &self,
        member: String,
        peer_address: String,
        method: String,
        params: serde_json::Value,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<serde_json::Value, CallError>> + Send>,
    > {
        let peering = Arc::clone(&self.peering);
        Box::pin(async move {
            peering
                .invoke_member_rpc(&member, &peer_address, method, params)
                .await
        })
    }
}

impl Peering {
    /// Accepts links on `listener` until `owner` stops, answering each in
    /// a task of its own: at most [`OPEN_AT_MOST`] at once.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops accepting; the links are `owner`'s, which its
    /// stop ends.
    pub(super) async fn serve(self: Arc<Self>, listener: PeerListener, owner: TaskOwner) {
        let open = Arc::new(Semaphore::new(OPEN_AT_MOST));
        loop {
            let accepted = tokio::select! {
                () = owner.token().cancelled() => break,
                accepted = listener.accept() => accepted,
            };
            match accepted {
                Ok(stream) => {
                    let Ok(permit) = Arc::clone(&open).try_acquire_owned() else {
                        tracing::debug!("a peer link past the ones open at once is closed");
                        continue;
                    };
                    let stopping = owner.token().clone();
                    let peering = Arc::clone(&self);
                    owner.spawn(async move {
                        let _permit = permit;
                        tokio::select! {
                            () = peering.answer(stream) => {}
                            () = stopping.cancelled() => {}
                        }
                    });
                }
                Err(error) => {
                    tracing::warn!(%error, "the peer listener cannot accept a link");
                    if !connections_own(&error) {
                        let accept_pause = self.waits().listener_accept_pause;
                        tokio::select! {
                            () = owner.token().cancelled() => break,
                            () = self.clock.sleep(accept_pause) => {}
                        }
                    }
                }
            }
        }
        owner.stop().await;
    }

    pub(super) fn set_self_peer(&self, weak: std::sync::Weak<Self>) {
        let _ = self.self_peer.set(weak);
    }

    pub(super) fn current_live_view(&self) -> Option<LiveView> {
        self.services.live_view().cloned()
    }

    pub(super) fn verify_live_view_token(
        &self,
        session: &goodfetch_protocol::page::SessionId,
        token: &str,
    ) -> bool {
        self.live_view_tokens
            .consume(session, token, self.clock.wall())
    }

    pub(super) async fn handoff_after_drain(&self, deadline: tokio::time::Instant) {
        let is_removal = if let Some(k8s) = self.kubernetes_client().await {
            match k8s.read_statefulset().await {
                Ok(state) => {
                    let ordinal = crate::group::drain::pod_ordinal(&k8s.config().pod_name);
                    crate::group::drain::classify_drain(false, ordinal, Some(state.replicas))
                        == crate::group::drain::DrainMode::Removal
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "could not read Kubernetes StatefulSet on drain; falling back to environment classification"
                    );
                    self.services.sigterm_is_removal()
                }
            }
        } else {
            self.services.sigterm_is_removal()
        };
        if is_removal {
            let _ = self.handoff_local_runs(deadline).await;
        }
    }

    /// Resolves a Kubernetes API client when `group.kubernetes.statefulset` is
    /// configured on this engine (ADR 0055, issue 247).
    pub(super) async fn kubernetes_client(
        &self,
    ) -> Option<crate::group::kubernetes::KubernetesClient> {
        let engine = self.services.engine()?;
        let settings = self.services.settings()?;
        let snapshot = settings.snapshot().await;
        let resolved = snapshot.resolved().ok()?;
        let config = crate::group::kubernetes::KubernetesConfig::from_settings(
            resolved,
            engine.environment(),
            &self.name,
        )?;
        Some(crate::group::kubernetes::KubernetesClient::new(
            config,
            self.clock,
            engine.owner().blocking_threads(),
        ))
    }

    /// Synchronously enforces the Kubernetes `StatefulSet` lease deadline so a
    /// cut-off Lead Daemon stops acting immediately when its lease expires even
    /// between background renewal ticks (ADR 0055).
    fn enforce_kubernetes_lease(&self) {
        let expired = {
            let mut guard = self.k8s_lease_deadline.lock();
            if let Some(deadline) = *guard
                && self.clock.now() >= deadline
            {
                *guard = None;
                true
            } else {
                false
            }
        };
        if expired
            && self
                .leadership
                .lock()
                .self_fence("Kubernetes StatefulSet lease period expired")
        {
            self.control_protection_notify.notify_waiters();
        }
    }

    /// Checks whether this Daemon is currently in a group as its Lead Daemon.
    pub(super) async fn is_lead_member(&self) -> Result<bool, CallError> {
        let Some((kept, _)) = store::identity(&self.store)
            .await
            .map_err(|error| store_failed(&error))?
        else {
            return Ok(false);
        };
        Ok(kept.is_lead())
    }

    /// Publishes a new version of a registered read-mostly control-state store
    /// on the Lead Daemon, persists it durably, and wakes the push loop.
    ///
    /// # Errors
    ///
    /// Returns an error if the store is unregistered, declared single-writer,
    /// or cannot be persisted to the group store.
    pub(super) async fn publish_control_store(
        &self,
        store_name: &str,
        content: Option<String>,
    ) -> Result<Option<goodfetch_protocol::group::ControlStateSnapshot>, CallError> {
        let _ = self.require_protected_action_allowed()?;
        let mut state = self.control_state.lock().await;
        let lead_epoch = self.require_protected_action_allowed()?;
        let Some(published) = state
            .next_snapshot_at_epoch(store_name, lead_epoch, content)
            .map_err(|error| {
                CallError::protocol(ProtocolFailure::InvalidParams, error.to_string())
            })?
        else {
            return Ok(None);
        };
        store::save_replicated_store_at_epoch(&self.store, lead_epoch, published.clone())
            .await
            .map_err(|error| store_failed(&error))?;
        let _ = state
            .commit_snapshot_at_epoch(lead_epoch, published.clone())
            .map_err(|error| {
                CallError::protocol(ProtocolFailure::InvalidParams, error.to_string())
            })?;
        self.control_protection
            .lock()
            .record_local_durable(&published.store, published.version);
        self.control_wake.notify_one();
        self.control_protection_notify.notify_waiters();
        Ok(Some(published))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Peering construction binds identity, store, epoch, member roster, startup mode, and services"
    )]
    pub(super) fn new_with_startup(
        identity: Identity,
        store: UserStore,
        kept: &KeptIdentity,
        lead_epoch: LeadEpoch,
        members: Vec<String>,
        startup: LeadStartup,
        clock: Clock,
        services: impl Into<PeerServices>,
    ) -> Result<Self, PeerTlsError> {
        let services = services.into();
        let state_owner = services.owner().map(|owner| owner.state_owner());
        let (leadership, control_protection, re_reporting, kept_recovery) = if kept.is_lead() {
            match startup {
                LeadStartup::Fenced { bound } => (
                    Leadership::fenced(&kept.name, bound, lead_epoch),
                    ControlProtection::not_lead(&kept.name),
                    backup::ReReportingGate::expecting(BTreeSet::new(), state_owner.clone()),
                    None,
                ),
                LeadStartup::PromotedFresh { recovery, .. } => {
                    let expected = recovery
                        .as_ref()
                        .map(|rec| rec.expected_re_report.clone())
                        .unwrap_or_default();
                    (
                        Leadership::promoted(&kept.name, lead_epoch, members.clone()),
                        ControlProtection::promoted(&kept.name, members),
                        backup::ReReportingGate::expecting(expected, state_owner.clone()),
                        recovery,
                    )
                }
                LeadStartup::ResumingPromoted(rec) => {
                    let leadership = Leadership::resuming_promoted(
                        &kept.name,
                        lead_epoch,
                        members.clone(),
                        rec.previous_members.clone(),
                        rec.previous_recorded.clone(),
                    );
                    let protection = ControlProtection::resuming_promoted(
                        &kept.name,
                        members,
                        rec.previous_members.clone(),
                        rec.recovered_from.clone(),
                    );
                    let gate = backup::ReReportingGate::restored(
                        rec.expected_re_report.clone(),
                        rec.reported_re_report.clone(),
                        state_owner.clone(),
                    );
                    (leadership, protection, gate, Some(rec))
                }
                LeadStartup::Normal => (
                    Leadership::starting(&kept.name, lead_epoch, members.clone()),
                    ControlProtection::starting(&kept.name, members),
                    backup::ReReportingGate::expecting(BTreeSet::new(), state_owner.clone()),
                    None,
                ),
            }
        } else {
            (
                Leadership::not_lead(&kept.name),
                ControlProtection::not_lead(&kept.name),
                backup::ReReportingGate::expecting(BTreeSet::new(), state_owner.clone()),
                None,
            )
        };
        let control_state = ReplicatedState::new(Arc::clone(services.control_stores()));
        Ok(Self {
            identity,
            name: kept.name.clone(),
            presenting: Mutex::new(Presenting::of(kept, clock)?),
            store,
            clock,
            epochs: AsyncMutex::new(LeadEpochs::for_member(kept.name.clone(), lead_epoch)),
            leadership: Mutex::new(leadership),
            k8s_lease_deadline: owned_mutex(None, state_owner.as_ref()),
            re_reporting,
            promotion_recovery: owned_mutex(kept_recovery, state_owner.as_ref()),
            promotion_recovery_write_lock: owned_async_mutex((), state_owner.as_ref()),
            re_report_retry_running: Arc::new(crate::sync::AtomicBool::new(false)),
            control_state: AsyncMutex::new(control_state),
            control_protection: owned_mutex(control_protection, state_owner.as_ref()),
            control_protection_notify: Arc::new(tokio::sync::Notify::new()),
            control_wake: Arc::new(tokio::sync::Notify::new()),
            control_refresh: owned_mutex(
                control_state::ControlRefreshSlot::default(),
                state_owner.as_ref(),
            ),
            lead_reachability: limits::LeadReachability::default(),
            token_cache: limits::TokenCheckCache::default(),
            pending_erasures: erasure::PendingErasures::default(),
            route_cache: routing::RouteCache::default(),
            directory: routing::MemberDirectory::default(),
            live_view_tokens: routing::LiveViewTokens::default(),
            moved_runs: routing::MovedRuns::default(),
            active_links: owned_mutex(ActiveLinks::default(), state_owner.as_ref()),
            ledger_mutation_lock: owned_async_mutex((), state_owner.as_ref()),
            writeback_lock: owned_async_mutex((), state_owner.as_ref()),
            group_owner: std::sync::OnceLock::new(),
            role_tasks: owned_mutex(None, state_owner.as_ref()),
            services,
            self_peer: std::sync::OnceLock::new(),
        })
    }

    /// Stops Lead Daemon background tasks (`replicate_control_state`,
    /// `retry_pending_erasures`, `backup_periodically`, confirmation loops)
    /// and starts ordinary Group member background tasks (`feed_run_index`,
    /// `feed_audit_log`, `sync_control_state`, and `sync_pending_erasures` if
    /// needed) under the parent `daemon group` owner without tearing down the
    /// live peer listener (ADR 0055).
    pub(super) async fn swap_to_member_tasks(&self) {
        let Some(group) = self.group_owner.get().cloned() else {
            return;
        };
        let Some(peering) = self.self_peer.get().and_then(std::sync::Weak::upgrade) else {
            return;
        };
        let old = self.role_tasks.lock().take();
        if let Some(old_tasks) = old {
            old_tasks.token().cancel();
            group.spawn(async move {
                old_tasks.stop().await;
            });
        }
        let erasure_sync_hold = tokio::select! {
            () = group.cancelled() => return,
            result = peering.sync_pending_erasures_once() => {
                if let Err(error) = result {
                    tracing::warn!(
                        %error,
                        "post-demotion group erasure sync deferred; retrying in background"
                    );
                    peering
                        .services
                        .engine()
                        .map(|engine| engine.response_cache().hold_reads_until_erasure_sync())
                } else {
                    None
                }
            }
        };
        let mut role_slot = self.role_tasks.lock();
        if group.is_cancelled() {
            return;
        }
        let member_tasks = group.part("role tasks");
        spawn_member_role_tasks(&peering, &member_tasks, erasure_sync_hold);
        *role_slot = Some(member_tasks);
    }

    /// This Group member's name.
    pub(super) fn name(&self) -> &str {
        &self.name
    }

    /// Whether this Lead Daemon is still waiting for majority confirmation.
    pub(super) fn is_unconfirmed(&self) -> bool {
        self.leadership.lock().is_unconfirmed()
    }

    /// Whether this promoted Lead Daemon still needs a majority of its previous
    /// membership to record its lead epoch before changing membership.
    pub(super) fn needs_previous_majority(&self) -> bool {
        self.leadership.lock().needs_previous_majority()
    }

    /// Last-known Group members that have not yet confirmed this Lead Daemon.
    pub(super) fn unconfirmed_peers(&self) -> Vec<String> {
        self.leadership.lock().unconfirmed_peers()
    }

    /// Records the lead epoch `peer_epoch` that `peer` answered with.
    pub(super) fn record_peer_exchange(
        &self,
        peer: &str,
        peer_epoch: LeadEpoch,
    ) -> ExchangeOutcome {
        let outcome = self
            .leadership
            .lock()
            .record_peer_exchange(peer, peer_epoch);
        if matches!(
            outcome,
            ExchangeOutcome::Confirmed | ExchangeOutcome::Fenced(_)
        ) {
            self.control_protection_notify.notify_waiters();
        }
        outcome
    }

    /// Fences this Lead Daemon when a higher lead epoch is observed.
    fn fence_if_higher(&self, higher: LeadEpoch) {
        self.leadership.lock().fence_if_higher(higher);
        self.control_protection_notify.notify_waiters();
    }

    /// Whether this `Peering` currently represents a Lead Daemon (confirmed,
    /// unconfirmed, or fenced), rather than a non-lead Group member.
    pub(super) fn is_lead_role(&self) -> bool {
        self.leadership.lock().is_lead()
    }

    /// Demotes this Lead Daemon's in-memory leadership and control-protection
    /// state and wakes any callers waiting for protected confirmation.
    pub(super) fn demote_leadership(&self) {
        self.leadership.lock().demote();
        self.control_protection.lock().demote();
        *self.promotion_recovery.lock() = None;
        self.control_protection_notify.notify_waiters();
    }

    /// Whether this promoted Lead Daemon still has pending post-promotion
    /// control-state recovery, previous-membership epoch recording, or Slice
    /// re-reporting.
    pub(super) fn has_pending_promotion_recovery(&self) -> bool {
        !self.control_protection.lock().is_reconciled()
            || self.re_reporting.has_pending()
            || self.needs_previous_majority()
    }

    /// Checks whether this Lead Daemon may accept an incoming
    /// `group.member.re_report` RPC (ADR 0055).
    pub(super) fn require_re_report_allowed(
        &self,
        writeback_only: bool,
    ) -> Result<LeadEpoch, CallError> {
        self.enforce_kubernetes_lease();
        let awaiting_recovery = self.has_pending_promotion_recovery();
        self.leadership
            .lock()
            .can_accept_re_report(writeback_only, awaiting_recovery)
            .map_err(lead_refusal)
    }

    /// Requires that this Daemon is a confirmed Lead Daemon before acting.
    pub(super) fn require_confirmed_lead(&self) -> Result<LeadEpoch, CallError> {
        self.enforce_kubernetes_lease();
        self.leadership.lock().can_act().map_err(lead_refusal)
    }

    /// Requires that this Daemon is a confirmed Lead Daemon AND that any
    /// post-promotion control-state recovery has reached a strict majority of
    /// the previous membership (ADR 0055, `## Confirmation across promotion`).
    pub(super) fn require_protected_action_allowed(&self) -> Result<LeadEpoch, CallError> {
        let epoch = self.require_confirmed_lead()?;
        self.require_control_state_reconciled()?;
        Ok(epoch)
    }

    /// Checks whether this Lead Daemon's control-state stores are reconciled
    /// after promotion (non-lead returns `not_lead_daemon`, unreconciled
    /// promoted lead returns `group_re_reporting`).
    pub(super) fn require_control_state_reconciled(&self) -> Result<(), CallError> {
        self.control_protection
            .lock()
            .require_action_allowed()
            .map_err(protection_refusal)
    }

    /// Requires that this Daemon is a confirmed Lead Daemon AND (when promoted)
    /// that a strict majority of the previous membership has recorded its lead
    /// epoch before changing group membership (ADR 0055).
    pub(super) fn require_membership_change_allowed(&self) -> Result<LeadEpoch, CallError> {
        self.enforce_kubernetes_lease();
        self.leadership
            .lock()
            .can_change_membership()
            .map_err(lead_refusal)
    }

    /// Confirms this Lead Daemon by hand (`group lead --confirm`).
    pub(super) fn confirm_by_operator(&self) -> Result<LeadSnapshot, CallError> {
        let snapshot = self
            .leadership
            .lock()
            .confirm_by_operator()
            .map_err(lead_refusal)?;
        self.control_protection_notify.notify_waiters();
        Ok(snapshot)
    }

    /// Current Lead Daemon confirmation status (`group lead`).
    pub(super) fn lead_status(&self) -> Result<LeadSnapshot, CallError> {
        self.enforce_kubernetes_lease();
        self.leadership.lock().status().map_err(lead_refusal)
    }

    /// Builds a [`GroupMembershipContext`] for contribution hooks when this
    /// `Peering` is running inside a full engine.
    pub(super) fn membership_context(
        &self,
    ) -> Option<crate::engine_context::GroupMembershipContext> {
        let peering = self.self_peer.get()?.upgrade()?;
        let home = self.services.home().cloned()?;
        let run_index = self.services.run_index().cloned()?;
        let owner = self.services.owner().cloned()?;
        let task_starter: &crate::tasks::TaskStarter = &owner;
        Some(crate::engine_context::GroupMembershipContext {
            peer: Arc::new(GroupPeerImpl::new(peering)),
            home,
            product_version: self.identity.product_version.clone(),
            clock: self.clock,
            run_index,
            task_starter: task_starter.clone(),
        })
    }

    /// Records an admitted Group member once confirmed.
    pub(super) fn on_member_added(&self, member: String) {
        self.leadership.lock().on_member_added(member.clone());
        self.control_protection.lock().on_member_added(member);
        self.control_protection_notify.notify_waiters();
    }

    /// Notifies contribution membership hooks after a Group member is admitted.
    fn notify_member_added(&self, member: String, peer_address: String) {
        if self.services.group_membership_hooks().is_empty() {
            return;
        }
        let Some(ctx) = self.membership_context() else {
            return;
        };
        let hooks = Arc::clone(self.services.group_membership_hooks());
        ctx.task_starter.clone().spawn(async move {
            for hook in hooks.iter() {
                hook.on_member_added(member.clone(), peer_address.clone(), ctx.clone())
                    .await;
            }
        });
    }

    /// Records a removed Group member once confirmed and immediately closes
    /// any existing open peer link(s) authenticated with its certificate
    /// (ADR 0055, issue 670).
    pub(super) fn on_member_removed(&self, member: &str) {
        self.close_links_for_member(member);
        self.directory.remove(member);
        self.route_cache.invalidate_member(member);
        self.leadership.lock().on_member_removed(member);
        self.control_protection.lock().on_member_removed(member);
        self.control_protection_notify.notify_waiters();
        self.notify_control_state();
        if self.services.group_membership_hooks().is_empty() {
            return;
        }
        let Some(ctx) = self.membership_context() else {
            return;
        };
        let hooks = Arc::clone(self.services.group_membership_hooks());
        let removed = member.to_owned();
        ctx.task_starter.clone().spawn(async move {
            for hook in hooks.iter() {
                hook.on_member_removed(removed.clone(), ctx.clone()).await;
            }
        });
    }

    /// The highest lead epoch durably recorded.
    pub(super) async fn highest_epoch(&self) -> LeadEpoch {
        self.epochs.lock().await.highest()
    }

    /// What the listener presents now: the identity the group store keeps,
    /// made again when its certificate or revocation list changed since
    /// the last link; none once the Daemon left its group. A store that
    /// cannot be read, or an identity that cannot be presented, leaves the
    /// last one in place.
    async fn presenting(&self) -> Option<Presenting> {
        let kept = match store::identity(&self.store).await {
            Ok(Some((kept, _))) => Some(kept),
            Ok(None) => return None,
            Err(error) => {
                tracing::warn!(%error, "the group store cannot be read; the peer listener presents what it read last");
                None
            }
        };
        let mut presenting = self.presenting.lock();
        if let Some(kept) = kept
            && !presenting.matches(&kept)
        {
            match Presenting::of(&kept, self.clock) {
                Ok(current) => *presenting = current,
                Err(error) => {
                    tracing::warn!(%error, "the group store's identity cannot be presented; the peer listener presents what it read last");
                }
            }
        }
        Some(presenting.clone())
    }

    /// The highest lead epoch durably recorded, once `lead_epoch`, which a
    /// Group member's message carries, is admitted and persisted.
    ///
    /// # Errors
    ///
    /// `lead_epoch_stale` when it is below the highest recorded, or the
    /// store's error if a raised epoch cannot be persisted.
    pub(super) async fn admit_epoch(&self, lead_epoch: LeadEpoch) -> Result<LeadEpoch, CallError> {
        let mut epochs = self.epochs.lock().await;
        let before = epochs.highest();
        if lead_epoch < before {
            return match epochs.admit(lead_epoch) {
                Ok(()) => Ok(epochs.highest()),
                Err(details) => Err(stale(&details)),
            };
        }
        if lead_epoch > before {
            match store::admit_epoch(&self.store, lead_epoch)
                .await
                .map_err(|error| store_failed(&error))?
            {
                Ok(persisted) => {
                    let _ = epochs.admit(persisted);
                    self.fence_if_higher(persisted);
                }
                Err(details) => {
                    *epochs = LeadEpochs::for_member(self.name.clone(), details.highest_lead_epoch);
                    self.fence_if_higher(details.highest_lead_epoch);
                    return Err(stale(&details));
                }
            }
        }
        Ok(epochs.highest())
    }

    /// Records a peer-link refusal in the Audit log when refusals are wired.
    async fn record_refusal(&self, reason: RefusalReason) {
        if let Some(refusals) = self.services.refusals() {
            refusals.refused(Listener::PeerLink, reason).await;
        }
    }

    /// The group's certificate authority, which the Lead Daemon alone
    /// keeps.
    ///
    /// # Errors
    ///
    /// `not_lead_daemon` on another Group member, and the store's.
    async fn authority(&self) -> Result<GroupAuthority, CallError> {
        let kept = store::authority(&self.store)
            .await
            .map_err(|error| store_failed(&error))?
            .ok_or_else(not_lead)?;
        GroupAuthority::restore(kept).map_err(|error| internal(&error))
    }

    /// Registers an open authenticated peer link so revocation can close it.
    fn register_active_link(
        &self,
        certificate: CertificateDer<'static>,
    ) -> (ActiveLinkGuard<'_>, CancellationToken) {
        let token = CancellationToken::new();
        let mut active = self.active_links.lock();
        active.next_id = active.next_id.wrapping_add(1);
        let id = active.next_id;
        active.links.insert(id, (certificate, token.clone()));
        drop(active);
        (ActiveLinkGuard { peering: self, id }, token)
    }

    /// Cancels every currently open peer link whose presented certificate
    /// names `member` (ADR 0055).
    fn close_links_for_member(&self, member: &str) {
        let Ok(name) = GroupMemberName::new(member) else {
            return;
        };
        let server_name = name.server_name();
        let tokens: Vec<CancellationToken> = {
            let active = self.active_links.lock();
            active
                .links
                .values()
                .filter(|(cert, _)| {
                    ParsedCertificate::try_from(cert).is_ok_and(|parsed| {
                        rustls::client::verify_server_name(&parsed, &server_name).is_ok()
                    })
                })
                .map(|(_, token)| token.clone())
                .collect()
        };
        for token in tokens {
            token.cancel();
        }
    }

    /// Closes the TOCTOU window between the pre-handshake CRL snapshot and
    /// `register_active_link`: `store::revoke` persists the updated CRL before
    /// `close_links_for_member` scans `active_links`, so any revocation that
    /// raced ahead of registration is caught here. Returns the latest
    /// revocations when the peer stays permitted, or `None` to shut down the
    /// link.
    async fn reverify_registered_peer(
        &self,
        revocations: CertificateRevocationListDer<'static>,
        peer_chain: &[CertificateDer<'_>],
    ) -> Option<CertificateRevocationListDer<'static>> {
        let current = self.presenting().await?;
        match current.verify_if_revocations_changed(&revocations, peer_chain, self.clock) {
            Ok(Some(updated)) => Some(updated),
            Ok(None) => Some(revocations),
            Err(error) => {
                tracing::debug!(
                    %error,
                    "a peer link's certificate was revoked before active-link registration"
                );
                if let Some(reason) = peer_tls_refusal(&error) {
                    self.record_refusal(reason).await;
                }
                None
            }
        }
    }

    /// Derived wait durations from this engine's settings snapshot (or the
    /// catalog defaults when isolated unit tests run without settings,
    /// ADR 0059).
    pub(super) fn waits(&self) -> crate::waits::Waits {
        self.services
            .settings()
            .map_or_else(crate::waits::Waits::catalog_defaults, Settings::waits_now)
    }

    /// Sends `method` with `params` to `peer_name` at `peer_address` using
    /// this engine's configured `peer_opening_timeout` (ADR 0059).
    pub(super) async fn ask_peer<T: serde::de::DeserializeOwned>(
        &self,
        kept: &KeptIdentity,
        peer_name: &str,
        peer_address: &str,
        method: &str,
        params: &impl serde::Serialize,
    ) -> Result<T, CallError> {
        wire::ask_peer(
            kept,
            peer_name,
            peer_address,
            self.clock,
            self.waits().peer_opening_timeout,
            method,
            params,
        )
        .await
    }

    /// Forwards unary `method` with `params` to `peer_name` at `peer_address`,
    /// bounding only the opening phase (TLS handshake and request write) by
    /// this engine's configured `peer_opening_timeout` (ADR 0059).
    pub(super) async fn forward_peer<T: serde::de::DeserializeOwned>(
        &self,
        kept: &KeptIdentity,
        peer_name: &str,
        peer_address: &str,
        method: &str,
        params: &impl serde::Serialize,
    ) -> Result<T, CallError> {
        wire::forward_peer(
            kept,
            peer_name,
            peer_address,
            self.clock,
            self.waits().peer_opening_timeout,
            method,
            params,
        )
        .await
    }

    /// Sends `method` with `params` to this member's Lead Daemon using this
    /// engine's configured `peer_opening_timeout` (ADR 0059).
    pub(super) async fn ask_lead<T: serde::de::DeserializeOwned>(
        &self,
        kept: &KeptIdentity,
        method: &str,
        params: &impl serde::Serialize,
    ) -> Result<T, CallError> {
        wire::ask_lead(
            kept,
            self.clock,
            self.waits().peer_opening_timeout,
            method,
            params,
        )
        .await
    }

    /// Answers the peer link `stream` until it closes: a Group member's
    /// messages or its one `group.renew` or `group.leave`, or a Daemon's
    /// one `group.join`.
    async fn answer(&self, stream: PeerStream) {
        let mut lines = Lines::new();
        let opening_timeout = self.waits().peer_opening_timeout;
        let accepted = tokio::select! {
            accepted = async {
                let Some(presenting) = self.presenting().await else {
                    tracing::debug!("a peer link reached a Daemon that left its group");
                    return Ok(None);
                };
                let accepted = presenting.accept(stream).await?;
                Ok::<_, (std::io::Error, PeerStream)>(Some(accepted))
            } => accepted,
            () = self.clock.sleep(opening_timeout) => {
                tracing::debug!("a peer link did not complete its handshake in time");
                return;
            }
        };
        let (revocations, mut stream) = match accepted {
            Ok(Some(accepted)) => accepted,
            Ok(None) => return,
            Err((error, stream)) => {
                tracing::debug!(%error, "a peer link's handshake failed");
                if let Some(reason) = handshake_refusal(&error) {
                    self.record_refusal(reason).await;
                }
                close_after_handshake_failure(stream, self.clock, self.waits().connection_linger)
                    .await;
                return;
            }
        };
        let peer_chain: Vec<CertificateDer<'static>> = stream
            .get_ref()
            .1
            .peer_certificates()
            .map(<[CertificateDer<'static>]>::to_vec)
            .unwrap_or_default();
        let presented = peer_chain.first().cloned();
        let active_link = presented
            .as_ref()
            .map(|cert| self.register_active_link(cert.clone()));
        let revocations = if presented.is_some() {
            let Some(updated) = self
                .reverify_registered_peer(revocations, &peer_chain)
                .await
            else {
                let _ = stream.shutdown().await;
                return;
            };
            updated
        } else {
            revocations
        };
        let first = if let Some((_, ref link_token)) = active_link {
            tokio::select! {
                first = lines.next(&mut stream) => first,
                () = link_token.cancelled() => {
                    let _ = stream.shutdown().await;
                    return;
                }
                () = self.clock.sleep(opening_timeout) => {
                    tracing::debug!("a peer link sent no opening message in time");
                    return;
                }
            }
        } else {
            tokio::select! {
                first = lines.next(&mut stream) => first,
                () = self.clock.sleep(opening_timeout) => {
                    tracing::debug!("a peer link sent no opening message in time");
                    return;
                }
            }
        };
        let Some(first) = first else {
            return;
        };
        let reply = if let (Some(presented), Some((_, link_token))) = (&presented, &active_link) {
            tokio::select! {
                reply = self.dispatch_authenticated(presented, &revocations, first, &mut stream, &mut lines) => reply,
                () = link_token.cancelled() => {
                    tracing::debug!("a revoked Group member's existing peer link was closed");
                    None
                }
            }
        } else {
            self.join(first, &revocations).await
        };
        if let Some(reply) = reply {
            write(&mut stream, &reply).await;
        }
        if let Err(error) = stream.shutdown().await {
            tracing::debug!(%error, "a peer link did not close cleanly");
        }
    }

    /// Dispatches the first message of an mTLS-authenticated peer link.
    async fn dispatch_authenticated(
        &self,
        presented: &CertificateDer<'_>,
        revocations: &rustls::pki_types::CertificateRevocationListDer<'_>,
        first: Frame,
        stream: &mut tokio_rustls::server::TlsStream<PeerStream>,
        lines: &mut Lines,
    ) -> Option<Vec<u8>> {
        match opening(&self.identity, first) {
            Opening::Renew(request) => Some(self.renewal(presented, revocations, request).await),
            Opening::Leave(request) => Some(self.leaving(presented, request).await),
            Opening::RunIndexReport(request) => {
                Some(self.run_index_report(presented, request).await)
            }
            Opening::AuditAppend(request) => Some(self.audit_append(presented, *request).await),
            Opening::ControlStatePush(request) => {
                Some(self.control_state_push(presented, request).await)
            }
            Opening::ControlStateSync(request) => {
                Some(self.control_state_sync(presented, request).await)
            }
            Opening::Ledger(request) => Some(self.ledger_request(presented, *request).await),
            Opening::Erasure(request) => Some(self.erasure_request(presented, request).await),
            Opening::ErasureSync(request) => {
                Some(self.erasure_sync_request(presented, request).await)
            }
            Opening::TokenCheck(request) => {
                Some(self.token_check_request(presented, request).await)
            }
            Opening::HeadroomReport(request) => {
                Some(self.headroom_report(presented, request).await)
            }
            Opening::RunIndexLookup(request) => {
                Some(self.run_index_lookup(presented, request).await)
            }
            Opening::RunPlace(request) => Some(self.run_place(presented, *request).await),
            Opening::RpcForward(request) => Some(self.rpc_forward(presented, *request).await),
            Opening::LiveViewMint(request) => Some(self.live_view_mint(presented, request).await),
            Opening::LiveViewRelay(request) => {
                self.live_view_relay_peer(presented, request, stream, lines)
                    .await;
                None
            }
            Opening::EventsSubscribe(request) => {
                self.events_subscribe_peer(presented, request, stream).await;
                None
            }
            Opening::RunHandoff(request) => Some(self.receive_handoff(presented, *request).await),
            Opening::RunIndexListAssigned(request) => {
                Some(self.list_assigned_runs(presented, request).await)
            }
            Opening::MembersEligible(request) => {
                Some(self.members_eligible(presented, *request).await)
            }
            Opening::PeerExtension(request) => Some(self.peer_extension(presented, *request).await),
            Opening::BackupAnnounced(request) => {
                Some(self.backup_announced_request(presented, *request).await)
            }
            Opening::PromotionNotify(request) => {
                Some(self.promotion_notify_request(presented, *request).await)
            }
            Opening::MemberReReport(request) => {
                Some(self.member_re_report_request(presented, *request).await)
            }
            Opening::LeadInfo(request) => Some(self.lead_info_request(presented, *request).await),
            Opening::Refused(reply) => Some(reply),
            Opening::Other(first) => {
                self.member(stream, lines, first).await;
                None
            }
        }
    }

    /// Answers a Group member's messages, `first` the first, until the
    /// link closes.
    async fn member(
        &self,
        stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
        lines: &mut Lines,
        first: Frame,
    ) {
        let mut link = PeerLink::accepting(self.identity.clone());
        let mut frame = Some(first);
        let mut first_message = true;
        while let Some(received) = frame {
            let answer = match received {
                Frame::Line(sent) => {
                    if first_message && is_not_hello(&sent) {
                        self.record_refusal(RefusalReason::HelloNotFirst).await;
                    }
                    first_message = false;
                    let mut epochs = self.epochs.lock().await;
                    let before = epochs.highest();
                    let mut staged = epochs.clone();
                    let answer = link.receive(&mut staged, sent);
                    let after = staged.highest();
                    if after > before {
                        match store::admit_epoch(&self.store, after).await {
                            Ok(Ok(persisted)) => {
                                *epochs = LeadEpochs::for_member(self.name.clone(), persisted);
                                self.fence_if_higher(persisted);
                                answer
                            }
                            Ok(Err(details)) => {
                                *epochs = LeadEpochs::for_member(
                                    self.name.clone(),
                                    details.highest_lead_epoch,
                                );
                                self.fence_if_higher(details.highest_lead_epoch);
                                Answer {
                                    reply: Some(failure_line(None, &stale(&details))),
                                    close: answer.close,
                                }
                            }
                            Err(error) => Answer {
                                reply: Some(failure_line(None, &store_failed(&error))),
                                close: true,
                            },
                        }
                    } else {
                        answer
                    }
                }
                Frame::TooLarge => Answer {
                    reply: Some(failure_line(None, &too_large())),
                    close: false,
                },
            };
            if let Some(reply) = &answer.reply
                && !write(stream, reply).await
            {
                return;
            }
            if answer.close {
                return;
            }
            frame = lines.next(stream).await;
        }
    }

    /// The answer to a Daemon that presented no certificate and sent
    /// `first`, the listener enforcing `revocations`: none when it sent no
    /// request.
    async fn join(
        &self,
        first: Frame,
        revocations: &CertificateRevocationListDer<'_>,
    ) -> Option<Vec<u8>> {
        let line = match first {
            Frame::Line(line) => line,
            Frame::TooLarge => return Some(failure_line(None, &too_large())),
        };
        let request = match join_request(&self.identity, line) {
            Ok(request) => request,
            Err(refusal) => return refusal,
        };
        Some(
            match self
                .admit(request.settled, request.params, revocations)
                .await
            {
                Ok(admitted) => result_line(&request.id, &admitted),
                Err(error) => failure_line(Some(request.id), &error),
            },
        )
    }

    /// Admits the Daemon that asks with `params` into the group, the two
    /// speaking peer protocol `settled`: signs a Group member certificate
    /// for its public key once its join token and name are accepted, and
    /// hands it `revocations`, the list the listener enforces.
    async fn admit(
        &self,
        settled: ProtocolVersion,
        params: PeerJoinParams,
        revocations: &CertificateRevocationListDer<'_>,
    ) -> Result<PeerJoinResult, CallError> {
        let lead_epoch = self.require_membership_change_allowed()?;
        if let Some(settings) = self.services.settings() {
            politeness::check_politeness_for_group(settings).await?;
        }
        let name = GroupMemberName::new(&params.name).map_err(|error| {
            CallError::protocol(ProtocolFailure::InvalidParams, error.to_string())
        })?;
        let public_key = public_key_of(&params.public_key)?;
        let authority = self.authority().await?;
        let now = self.clock.wall();
        let signed = authority
            .sign(&name, &public_key, now)
            .map_err(|error| internal(&error))?;
        let joined_peer_address = params.peer_address.clone();
        let joining = Joining {
            name: params.name,
            peer_address: params.peer_address,
            certificate: Certified::from(&signed),
        };
        let admission = if let Some(k8s_token) = params.kubernetes_token {
            let Some(k8s) = self.kubernetes_client().await else {
                return Err(CallError::new(
                    &JOIN_TOKEN_REFUSED,
                    "The Lead Daemon is not configured for Kubernetes TokenReview joins (`group.kubernetes.statefulset` is unset).",
                    &(),
                ));
            };
            let projected = secrecy::SecretString::from(k8s_token.expose().to_owned());
            k8s.verify_pod_join(&projected, name.as_str())
                .await
                .map_err(|error| CallError::new(&JOIN_TOKEN_REFUSED, error.to_string(), &()))?;
            store::admit_kubernetes(&self.store, joining, now)
                .await
                .map_err(|error| store_failed(&error))?
        } else if let Some(token) = params.token {
            store::admit(&self.store, token.expose(), joining, now)
                .await
                .map_err(|error| store_failed(&error))?
        } else {
            return Err(CallError::new(
                &JOIN_TOKEN_REFUSED,
                "Neither a join token nor a projected Kubernetes ServiceAccount token was provided.",
                &(),
            ));
        };
        match admission {
            Admission::Admitted => {
                self.on_member_added(name.as_str().to_owned());
                self.notify_member_added(name.as_str().to_owned(), joined_peer_address);
                self.notify_control_state();
                Ok(PeerJoinResult {
                    lead_name: self.name.clone(),
                    protocol_version: settled,
                    lead_epoch,
                    certificate: BASE64.encode(&signed.certificate),
                    certificate_expires_at: signed.not_after,
                    authority: authority.certificate_base64(),
                    revocations: BASE64.encode(revocations),
                })
            }
            Admission::NotLead => Err(not_lead()),
            Admission::Refused(refused) => Err(CallError::new(
                &JOIN_TOKEN_REFUSED,
                format!(
                    "The Lead Daemon refused the join token: {refused}. Mint another with `group token` on the Lead Daemon."
                ),
                &(),
            )),
            Admission::NameTaken => Err(CallError::new(
                &GROUP_MEMBER_EXISTS,
                format!(
                    "The Daemon group has a Group member named `{}` already; join under another name.",
                    name.as_str()
                ),
                &(),
            )),
        }
    }
}

/// The public key a Daemon sent as `text` for the Lead Daemon to sign.
///
/// # Errors
///
/// `invalid_params` when it is no uncompressed P-256 point in standard
/// base64.
fn public_key_of(text: &str) -> Result<GroupMemberPublicKey, CallError> {
    BASE64
        .decode(text.as_bytes())
        .ok()
        .and_then(|raw| GroupMemberPublicKey::from_raw(raw).ok())
        .ok_or_else(|| {
            CallError::protocol(
                ProtocolFailure::InvalidParams,
                "`public_key` is an uncompressed P-256 point in standard base64",
            )
        })
}

/// The name `name` a Group member gives, which the certificate it
/// `presented` must name.
///
/// # Errors
///
/// `invalid_params` when `name` is no Group member name, or the
/// certificate names another.
fn presented_name(
    presented: &CertificateDer<'_>,
    name: &str,
) -> Result<GroupMemberName, CallError> {
    let name = GroupMemberName::new(name)
        .map_err(|error| CallError::protocol(ProtocolFailure::InvalidParams, error.to_string()))?;
    let names = ParsedCertificate::try_from(presented).is_ok_and(|parsed| {
        rustls::client::verify_server_name(&parsed, &name.server_name()).is_ok()
    });
    if !names {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!(
                "the certificate this peer link presents is not `{}`'s",
                name.as_str()
            ),
        ));
    }
    Ok(name)
}

/// A request a peer link opens with, accepted for its Product and version.
#[derive(Debug)]
struct Asked<P> {
    id: RequestId,
    /// The peer protocol version the two settle on.
    settled: ProtocolVersion,
    params: P,
}

/// What the opening message of a peer link that presents a certificate
/// is.
enum Opening {
    /// A `group.renew` of the group's Product and of a version this
    /// Daemon speaks.
    Renew(Asked<PeerRenewParams>),
    /// A `group.leave`, likewise.
    Leave(Asked<PeerLeaveParams>),
    /// A `group.run_index.report`, likewise.
    RunIndexReport(Asked<PeerRunIndexReportParams>),
    /// A `group.audit.append`, likewise.
    AuditAppend(Box<Asked<PeerAuditAppendParams>>),
    /// A `group.control_state.push`, likewise.
    ControlStatePush(Asked<PeerControlStatePushParams>),
    /// A `group.control_state.sync`, likewise.
    ControlStateSync(Asked<PeerControlStateSyncParams>),
    /// A `group.ledger` operation, likewise.
    Ledger(Box<Asked<PeerLedgerParams>>),
    /// A `group.erasure` broadcast or apply, likewise.
    Erasure(Asked<PeerErasureParams>),
    /// A `group.erasure.sync` pull/ack from a rejoining Group member, likewise.
    ErasureSync(Asked<PeerErasureSyncParams>),
    /// A `group.token.check`, likewise.
    TokenCheck(Asked<PeerTokenCheckParams>),
    /// A `group.headroom.report`, likewise.
    HeadroomReport(Asked<PeerHeadroomReportParams>),
    /// A `group.run_index.lookup`, likewise.
    RunIndexLookup(Asked<PeerRunIndexLookupParams>),
    /// A `group.run.place`, likewise.
    RunPlace(Box<Asked<PeerRunPlaceParams>>),
    /// A `group.rpc.forward`, likewise.
    RpcForward(Box<Asked<PeerRpcForwardParams>>),
    /// A `group.live_view.mint_token`, likewise.
    LiveViewMint(Asked<PeerLiveViewMintParams>),
    /// A `group.live_view.relay` stream, likewise.
    LiveViewRelay(Asked<PeerLiveViewRelayParams>),
    /// A `group.events.subscribe` stream, likewise.
    EventsSubscribe(Asked<PeerEventsSubscribeParams>),
    /// A `group.run.handoff` Checkpoint transfer, likewise.
    RunHandoff(Box<Asked<PeerRunHandoffParams>>),
    /// A `group.run_index.list_assigned` query, likewise.
    RunIndexListAssigned(Asked<PeerRunIndexListAssignedParams>),
    /// A `group.members.eligible` query, likewise.
    MembersEligible(Box<Asked<PeerMembersEligibleParams>>),
    /// A `group.peer.extension` call, likewise.
    PeerExtension(Box<Asked<PeerExtensionParams>>),
    /// A `group.backup.announced` watermark announcement from the Lead Daemon.
    BackupAnnounced(Box<Asked<PeerBackupAnnouncedParams>>),
    /// A `group.promotion.notify` notification from a promoted Lead Daemon.
    PromotionNotify(Box<Asked<PeerPromotionNotifyParams>>),
    /// A `group.member.re_report` re-report from a Group member after promotion.
    MemberReReport(Box<Asked<PeerMemberReReportParams>>),
    /// A `group.lead.info` probe of this Group member's lead role and pointer.
    LeadInfo(Box<Asked<PeerLeadInfoParams>>),
    /// The line refusing either.
    Refused(Vec<u8>),
    /// Another message, which opens a [`PeerLink`].
    Other(Frame),
}

/// What `first`, the opening message of a peer link that presents a
/// certificate, is to the Daemon `identity`.
fn opening(identity: &Identity, first: Frame) -> Opening {
    let Frame::Line(line) = first else {
        return Opening::Other(first);
    };
    let Ok(Incoming::Request { id, call }) = decode(line.clone()) else {
        return Opening::Other(Frame::Line(line));
    };
    let read = match call.method() {
        RENEW => asked(identity, id, call, |params: &PeerRenewParams| {
            (params.product, params.protocol_version)
        })
        .map(Opening::Renew),
        LEAVE => asked(identity, id, call, |params: &PeerLeaveParams| {
            (params.product, params.protocol_version)
        })
        .map(Opening::Leave),
        RUN_INDEX_REPORT => asked(identity, id, call, |params: &PeerRunIndexReportParams| {
            (params.product, params.protocol_version)
        })
        .map(Opening::RunIndexReport),
        GROUP_AUDIT_APPEND => asked(identity, id, call, |params: &PeerAuditAppendParams| {
            (params.product, params.protocol_version)
        })
        .map(|req| Opening::AuditAppend(Box::new(req))),
        CONTROL_STATE_PUSH => asked(identity, id, call, |params: &PeerControlStatePushParams| {
            (params.product, params.protocol_version)
        })
        .map(Opening::ControlStatePush),
        CONTROL_STATE_SYNC => asked(identity, id, call, |params: &PeerControlStateSyncParams| {
            (params.product, params.protocol_version)
        })
        .map(Opening::ControlStateSync),
        GROUP_LEDGER => asked(identity, id, call, |params: &PeerLedgerParams| {
            (params.product, params.protocol_version)
        })
        .map(|req| Opening::Ledger(Box::new(req))),
        GROUP_ERASURE => asked(identity, id, call, |params: &PeerErasureParams| {
            (params.product, params.protocol_version)
        })
        .map(Opening::Erasure),
        GROUP_ERASURE_SYNC => asked(identity, id, call, |params: &PeerErasureSyncParams| {
            (params.product, params.protocol_version)
        })
        .map(Opening::ErasureSync),
        GROUP_TOKEN_CHECK => asked(identity, id, call, |params: &PeerTokenCheckParams| {
            (params.product, params.protocol_version)
        })
        .map(Opening::TokenCheck),
        GROUP_HEADROOM_REPORT => asked(identity, id, call, |params: &PeerHeadroomReportParams| {
            (params.product, params.protocol_version)
        })
        .map(Opening::HeadroomReport),
        _ => return opening_routing(identity, id, call, line),
    };
    read.unwrap_or_else(Opening::Refused)
}

/// Parses the run-routing, streaming, and extension peer opening messages
/// delegated from [`opening`].
fn opening_routing(identity: &Identity, id: RequestId, call: Call, line: Vec<u8>) -> Opening {
    let read = match call.method() {
        GROUP_RUN_INDEX_LOOKUP => asked(identity, id, call, |params: &PeerRunIndexLookupParams| {
            (params.product, params.protocol_version)
        })
        .map(Opening::RunIndexLookup),
        GROUP_RUN_PLACE => asked(identity, id, call, |params: &PeerRunPlaceParams| {
            (params.product, params.protocol_version)
        })
        .map(|req| Opening::RunPlace(Box::new(req))),
        GROUP_RPC_FORWARD => asked(identity, id, call, |params: &PeerRpcForwardParams| {
            (params.product, params.protocol_version)
        })
        .map(|req| Opening::RpcForward(Box::new(req))),
        GROUP_LIVE_VIEW_MINT => asked(identity, id, call, |params: &PeerLiveViewMintParams| {
            (params.product, params.protocol_version)
        })
        .map(Opening::LiveViewMint),
        GROUP_LIVE_VIEW_RELAY => asked(identity, id, call, |params: &PeerLiveViewRelayParams| {
            (params.product, params.protocol_version)
        })
        .map(Opening::LiveViewRelay),
        GROUP_EVENTS_SUBSCRIBE => {
            asked(identity, id, call, |params: &PeerEventsSubscribeParams| {
                (params.product, params.protocol_version)
            })
            .map(Opening::EventsSubscribe)
        }
        GROUP_RUN_HANDOFF => asked(identity, id, call, |params: &PeerRunHandoffParams| {
            (params.product, params.protocol_version)
        })
        .map(|req| Opening::RunHandoff(Box::new(req))),
        GROUP_RUN_INDEX_LIST_ASSIGNED => asked(
            identity,
            id,
            call,
            |params: &PeerRunIndexListAssignedParams| (params.product, params.protocol_version),
        )
        .map(Opening::RunIndexListAssigned),
        GROUP_MEMBERS_ELIGIBLE => {
            asked(identity, id, call, |params: &PeerMembersEligibleParams| {
                (params.product, params.protocol_version)
            })
            .map(|req| Opening::MembersEligible(Box::new(req)))
        }
        GROUP_PEER_EXTENSION => asked(identity, id, call, |params: &PeerExtensionParams| {
            (params.product, params.protocol_version)
        })
        .map(|req| Opening::PeerExtension(Box::new(req))),
        GROUP_BACKUP_ANNOUNCED => {
            asked(identity, id, call, |params: &PeerBackupAnnouncedParams| {
                (params.product, params.protocol_version)
            })
            .map(|req| Opening::BackupAnnounced(Box::new(req)))
        }
        GROUP_PROMOTION_NOTIFY => {
            asked(identity, id, call, |params: &PeerPromotionNotifyParams| {
                (params.product, params.protocol_version)
            })
            .map(|req| Opening::PromotionNotify(Box::new(req)))
        }
        GROUP_MEMBER_RE_REPORT => asked(identity, id, call, |params: &PeerMemberReReportParams| {
            (params.product, params.protocol_version)
        })
        .map(|req| Opening::MemberReReport(Box::new(req))),
        GROUP_LEAD_INFO => asked(identity, id, call, |params: &PeerLeadInfoParams| {
            (params.product, params.protocol_version)
        })
        .map(|req| Opening::LeadInfo(Box::new(req))),
        _ => return Opening::Other(Frame::Line(line)),
    };
    read.unwrap_or_else(Opening::Refused)
}

/// `call`, the request `id`, read as the peer protocol's params `P` by the
/// Daemon `identity` and accepted for the Product and version
/// `opened_by` reads of them, or the line refusing it.
fn asked<P: DeserializeOwned>(
    identity: &Identity,
    id: RequestId,
    call: Call,
    opened_by: impl FnOnce(&P) -> (Product, ProtocolVersion),
) -> Result<Asked<P>, Vec<u8>> {
    let method = call.method().to_owned();
    let refuse = |error: CallError| failure_line(Some(id.clone()), &error);
    let params: P = call.into_params().read().map_err(|error| {
        refuse(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!("this `{method}` is not the peer protocol's: {error}"),
        ))
    })?;
    let (product, version) = opened_by(&params);
    if let Some(error) = opening_refusal(identity, product, version) {
        return Err(refuse(error));
    }
    Ok(Asked {
        id,
        settled: PEER_PROTOCOL_VERSION.min(version),
        params,
    })
}

/// Reads `line`, the one message of a Daemon that presented no
/// certificate, as the Daemon `identity`: a `group.join` of its Product and
/// of a version it speaks, or the line refusing it, none when it sent no
/// request.
fn join_request(
    identity: &Identity,
    line: Vec<u8>,
) -> Result<Asked<PeerJoinParams>, Option<Vec<u8>>> {
    let (id, call) = match decode(line) {
        Ok(Incoming::Request { id, call }) => (id, call),
        Ok(Incoming::Notification(_) | Incoming::Reply { .. }) => return Err(None),
        Err(error) => {
            return Err(Some(failure_line(
                error.id,
                &CallError::protocol(error.failure, error.detail),
            )));
        }
    };
    if call.method() != JOIN {
        return Err(Some(failure_line(
            Some(id),
            &CallError::protocol(
                ProtocolFailure::InvalidRequest,
                "a Daemon without a Group member certificate sends `group.join` alone",
            ),
        )));
    }
    asked(identity, id, call, |params: &PeerJoinParams| {
        (params.product, params.protocol_version)
    })
    .map_err(Some)
}

/// Classifies a peer-link TLS handshake error into its endpoint-table Audit
/// refusal reason (ADR 0067).
fn handshake_refusal(error: &std::io::Error) -> Option<RefusalReason> {
    let inner = error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<rustls::Error>())?;
    peer_tls_refusal(inner)
}

/// Classifies a rustls verification or protocol error on the peer link into its
/// endpoint-table Audit refusal reason (ADR 0067).
fn peer_tls_refusal(inner: &rustls::Error) -> Option<RefusalReason> {
    if let Some(CertificateFailure::Known(known)) = crate::tls::certificate_failure(inner) {
        return match known {
            KnownCertificateFailure::UnknownIssuer | KnownCertificateFailure::SelfSigned => {
                Some(RefusalReason::CertificateUnknownAuthority)
            }
            KnownCertificateFailure::Revoked => Some(RefusalReason::CertificateRevoked),
            KnownCertificateFailure::Expired | KnownCertificateFailure::NotYetValid => {
                Some(RefusalReason::CertificateExpired)
            }
            KnownCertificateFailure::NameMismatch => None,
        };
    }
    matches!(inner, rustls::Error::InvalidMessage(_)).then_some(RefusalReason::TlsRequired)
}

/// Half-closes (`FIN`) and briefly drains `stream` after a server-side TLS
/// handshake refusal.
///
/// In TLS 1.3 mutual authentication, the client finishes its handshake flight
/// before the server validates the client certificate and may immediately write
/// application data (such as `group.leave`). Dropping the raw `TcpStream` while
/// those unread bytes remain in the server's receive buffer causes TCP (notably
/// Winsock on Windows) to emit `RST`, discarding the server's unread fatal
/// `certificate_revoked` alert in the client's receive buffer and turning
/// `AlertReceived(CertificateRevoked)` into `ConnectionReset`. Calling
/// `shutdown()` (`FIN`) and draining until EOF within bounded time and bytes
/// preserves the alert for the client.
async fn close_after_handshake_failure(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    clock: Clock,
    linger_for: Duration,
) {
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
    let mut drained = 0usize;
    let mut buf = [0u8; 1024];
    let drain = async {
        while drained < REFUSAL_DRAIN_LIMIT {
            let max_read = (REFUSAL_DRAIN_LIMIT - drained).min(buf.len());
            match stream.read(&mut buf[..max_read]).await {
                Ok(0) | Err(_) => break,
                Ok(n) => drained += n,
            }
        }
    };
    tokio::select! {
        () = drain => {}
        () = clock.sleep(linger_for) => {}
    }
}

/// Whether `line`, the first message on an authenticated peer link that was
/// neither `group.renew`, `group.leave`, nor `group.run_index.report`, is not
/// a `hello` request.
fn is_not_hello(line: &[u8]) -> bool {
    !matches!(
        decode(line.to_vec()),
        Ok(Incoming::Request { call, .. }) if call.method() == HELLO
    )
}

fn owned_mutex<T>(value: T, owner: Option<&crate::sync::StateOwner>) -> Mutex<T> {
    match owner {
        Some(owner) => Mutex::owned(value, owner.clone()),
        None => Mutex::new(value),
    }
}

fn owned_async_mutex<T>(value: T, owner: Option<&crate::sync::StateOwner>) -> AsyncMutex<T> {
    match owner {
        Some(owner) => AsyncMutex::owned(value, owner.clone()),
        None => AsyncMutex::new(value),
    }
}

/// Maps a [`LeadRefusal`] to its wire [`CallError`].
fn lead_refusal(refusal: LeadRefusal) -> CallError {
    match refusal {
        LeadRefusal::NotLead => not_lead(),
        LeadRefusal::Unconfirmed {
            lead_epoch,
            confirmed_by,
            total_members,
        } => lead_unconfirmed(lead_epoch, confirmed_by, total_members),
        LeadRefusal::Fenced(details) => stale(&details),
        LeadRefusal::MembershipBlocked {
            lead_epoch,
            recorded_by,
            previous_total,
        } => membership_change_blocked(lead_epoch, recorded_by, previous_total),
    }
}

mod audit;
mod backup;
mod confirmation;
mod control_state;
mod erasure;
mod handoff;
mod leaving;
mod limits;
mod politeness;
mod promote;
mod renewal;
mod routing;
mod run_index;
mod wire;

pub use handoff::{AdoptedSummary, adopt_runs, adopt_runs_with_hooks};
pub(super) use leaving::ask_to_leave;
pub use limits::{TOKEN_CHECK_CACHE_MAX_TTL, TokenCheckCache};
pub(in crate::group) use promote::{demote_lead, promote_from_backup};
pub use run_index::reindex_to_lead;
use wire::ask_lead;
pub(super) use wire::{Asking, ask_to_join};

#[cfg(test)]
mod loopback;
#[cfg(test)]
mod tests;
