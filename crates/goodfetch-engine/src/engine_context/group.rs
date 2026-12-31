//! Daemon group and peering interfaces held by [`crate::engine_context::EngineContext`]
//! without cyclic ownership or naming `group` or contribution crates
//! (ADRs 0054, 0055, 0087, 0126, 0132, 0140 and 0149).

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::time::Duration;

use goodfetch_protocol::connection::{Form, ProductVersion, Surface};
use goodfetch_protocol::daemon::DaemonToken;
use goodfetch_protocol::events::EventsSubscribeParams;
use goodfetch_protocol::group::{
    ErasureTarget, GroupLeadStatus, LeadEpoch, MemberRoute, PlacementRequest,
};
use goodfetch_protocol::jsonrpc::RequestId;
use goodfetch_protocol::live_view::LiveViewScreen;
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::run::RunId;
use serde_json::Value;
use tokio::sync::{mpsc, watch};

use crate::call_error::CallError;
use crate::clock::Clock;
use crate::home::Home;
use crate::run_index::RunIndex;
use crate::settings::Resolved;
use crate::user_store::{UserStore, UserStoreKind};

/// Boxed future answered by a [`PeerExtensionHandler`].
pub type PeerExtensionAnswer = Pin<Box<dyn Future<Output = Result<Value, CallError>> + Send>>;

/// Typed context passed to a [`PeerExtensionHandler`] on every authenticated
/// `group.peer.extension` dispatch (ADRs 0054, 0055 and 0087).
#[derive(Clone)]
pub struct PeerExtensionContext {
    /// Authenticated Group member that sent the extension request.
    pub sender_member: String,
    /// Lead epoch carried by the authenticated request.
    pub lead_epoch: LeadEpoch,
    /// Active Daemon group peer handle for this Group member.
    pub peer: Arc<dyn GroupPeer>,
}

/// Handles a contribution-registered Daemon group peer-link extension RPC
/// (`group.peer.extension`), authenticated by mTLS and fenced by `lead_epoch`
/// (ADRs 0054, 0055 and 0087).
pub trait PeerExtensionHandler: Send + Sync {
    /// Handles one authenticated peer-extension request with its sender,
    /// `lead_epoch`, active [`GroupPeer`], and JSON `payload`.
    fn handle(&self, context: PeerExtensionContext, payload: Value) -> PeerExtensionAnswer;
}

/// Engine handles handed to a [`GroupMembershipHook`] without forming an
/// `EngineContext <-> Peering` `Arc` cycle (ADRs 0054, 0055 and 0087).
#[derive(Clone)]
pub struct GroupMembershipContext {
    /// Peer-communication bridge for the running Daemon group.
    pub peer: Arc<dyn GroupPeer>,
    /// Goodfetch home of this engine.
    pub home: Home,
    /// Product version of this engine.
    pub product_version: ProductVersion,
    /// Engine clock.
    pub clock: Clock,
    /// Local Run index (for reading/writing per-domain Wall allowance state).
    pub run_index: RunIndex,
    /// Tracked task starter owned by this engine.
    pub task_starter: crate::tasks::TaskStarter,
}

/// Complete typed host bundle handed atomically to a [`GroupMembershipHook`]
/// once engine startup wiring completes (and refreshed when the Daemon group
/// peer changes), without forming an `EngineContext` or `Runs` strong
/// reference cycle (ADRs 0054, 0055 and 0087).
#[derive(Clone)]
pub struct GroupHostHandles {
    /// Local Run index (for reading/writing per-domain Wall allowance state).
    pub run_index: RunIndex,
    /// Engine clock.
    pub clock: Clock,
    /// Tracked task starter owned by this engine.
    pub task_starter: crate::tasks::TaskStarter,
    /// Weak reference to the current Daemon group peer, if already active.
    pub peer: Option<Weak<dyn GroupPeer>>,
    /// Contributed user stores opened by this engine.
    stores: Arc<[UserStore]>,
}

impl GroupHostHandles {
    /// Constructs a complete typed host bundle (for engine startup and tests).
    #[must_use]
    pub fn new(
        run_index: RunIndex,
        clock: Clock,
        task_starter: crate::tasks::TaskStarter,
        peer: Option<Weak<dyn GroupPeer>>,
        stores: Vec<UserStore>,
    ) -> Self {
        Self {
            run_index,
            clock,
            task_starter,
            peer,
            stores: Arc::from(stores),
        }
    }

    /// The contributed user store for `kind`, if declared by a contribution.
    #[must_use]
    pub fn user_store(&self, kind: &UserStoreKind) -> Option<&UserStore> {
        self.stores
            .iter()
            .find(|store| store.kind().file() == kind.file())
    }
}

/// Why a Run is being resumed when [`GroupMembershipHook::prepare_resume`]
/// runs, so Partition contributions distinguish a Partition `crawl.start`
/// carrying its own explicit attachment from standalone `run.resume`,
/// `run.retry_failed`, or startup auto-resume (#5205).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResumePurpose {
    /// A Partition `crawl.start` resuming an interrupted Partition Run or
    /// Checkpoint, which attaches its Partition forwarder explicitly when
    /// spawning the resumed driver.
    PartitionStart,
    /// Standalone `run.resume`, `run.retry_failed`, `batch.retry`, raw
    /// `crawl.start`, or Group member startup auto-resume.
    Standalone,
}

/// Contribution callback invoked when Daemon group membership changes or when a
/// Group member drains for removal (ADRs 0054, 0055 and 0087).
pub trait GroupMembershipHook: Send + Sync {
    /// Commit member state for an accepted resume before the driver can
    /// admit work. A refusal stops the Run at its new epoch.
    fn prepare_resume(
        &self,
        run_id: &RunId,
        settings: &Resolved,
        purpose: ResumePurpose,
    ) -> Pin<Box<dyn Future<Output = Result<(), CallError>> + Send>>;

    /// Atomically bind the complete typed host bundle (contributed stores,
    /// runtime handles, and weak group peer) once startup wiring finishes or
    /// when the Daemon group peer changes. Retain only individual handles,
    /// never `EngineContext` or `Runs`.
    fn bind_host(&self, host: GroupHostHandles) -> Pin<Box<dyn Future<Output = ()> + Send>>;

    /// Synchronously clear all bound runtime and peer handles on engine
    /// shutdown so no strong reference cycle survives shutdown.
    fn unbind_host(&self);

    /// Called on the Lead Daemon after a new Group member joins the group.
    fn on_member_added(
        &self,
        member: String,
        peer_address: String,
        context: GroupMembershipContext,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>>;

    /// Called on the Lead Daemon after a Group member is removed or leaves.
    fn on_member_removed(
        &self,
        member: String,
        context: GroupMembershipContext,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>>;

    /// Called on a leaving/scaling-down Group member before generic Checkpoint
    /// handoff. Returns Run IDs owned by this contribution (which are skipped
    /// by generic Checkpoint transfer because this contribution hands off or
    /// leaves them for `runs adopt` itself).
    fn on_removal_drain(
        &self,
        member: String,
        deadline: tokio::time::Instant,
        context: GroupMembershipContext,
    ) -> Pin<Box<dyn Future<Output = Vec<RunId>> + Send>>;
}

/// Contribution-registered synchronous predicate reporting whether `run_id` is
/// coordinated locally on this Group member (such as a Partitioned crawl ID
/// held in `CrawlRegistry` rather than `run_index`), so Daemon group
/// single-Run placement and route forwarding skip it (ADRs 0054, 0055 and
/// 0087).
pub type LocalRunCoordinator = Arc<dyn Fn(&RunId) -> bool + Send + Sync>;

/// Peer client exposed to [`RunAdoptHook`] during offline `runs adopt`
/// (ADRs 0054, 0055 and 0087).
pub trait AdoptPeerClient: Send + Sync {
    /// Name of the Group member running `runs adopt`.
    fn member_name(&self) -> &str;

    /// Invokes a peer extension on the Lead Daemon over mTLS.
    fn call_lead_extension(
        &self,
        extension_method: String,
        payload: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CallError>> + Send>>;

    /// Invokes a peer extension on a named Group member over mTLS.
    fn call_member_extension(
        &self,
        member: String,
        peer_address: String,
        extension_method: String,
        payload: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CallError>> + Send>>;
}

/// Outcome returned by a [`RunAdoptHook`] for one Run folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdoptHookOutcome {
    /// This folder does not belong to this hook; let standard Checkpoint
    /// adoption proceed.
    NotMine,
    /// Handled by this hook: added these adopted Runs and/or skipped Run IDs.
    Handled {
        /// Runs adopted (e.g. Partition domains handed off to their owners).
        adopted: Vec<goodfetch_protocol::run::AdoptedRun>,
        /// Run IDs skipped (e.g. already handed off or finished).
        skipped: Vec<String>,
    },
}

/// Contribution hook invoked by `runs adopt` for each kept Run folder before
/// generic Checkpoint transfer (ADRs 0054, 0055 and 0087).
pub trait RunAdoptHook: Send + Sync {
    /// Inspects `folder` on a removed Group member's kept volume and, if it
    /// belongs to this contribution (such as a Partition of a Partitioned
    /// crawl), completes its handoff over `peer`.
    fn try_adopt_folder(
        &self,
        folder: PathBuf,
        from_member: Option<String>,
        peer: Arc<dyn AdoptPeerClient>,
    ) -> Pin<Box<dyn Future<Output = Result<AdoptHookOutcome, CallError>> + Send>>;
}

/// Broadcasts an erasure (a discarded Run or deleted Saved identity) and
/// verifies named tokens across a Daemon group (ADRs 0046 and 0055).
pub(crate) trait ErasureBroadcaster: Send + Sync {
    /// Broadcasts `target` through the Lead Daemon to every Group member.
    fn broadcast(
        &self,
        target: ErasureTarget,
    ) -> Pin<Box<dyn Future<Output = Result<(), CallError>> + Send>>;

    /// Verifies a named token's SHA-256 digest against the Lead Daemon (or
    /// cached token verification valid for at most 10 minutes while the Lead
    /// Daemon is unreachable).
    fn check_named_token(
        &self,
        token_sha256: String,
    ) -> Pin<Box<dyn Future<Output = Result<Option<String>, CallError>> + Send>>;
}

/// One unary Client JSON-RPC call forwarded across a Daemon group peer link
/// without decoding `params_raw` into a `Value` copy (ADRs 0055, 0132 and 0140).
#[derive(Clone, Debug)]
pub(crate) struct ForwardedCall {
    /// The Client's JSON-RPC request ID.
    pub(crate) id: RequestId,
    /// The catalog operation method name.
    pub(crate) method: String,
    /// Raw JSON text of the call's params (preserving `_meta` Trace context).
    pub(crate) params_raw: Option<String>,
    /// The Client's surface.
    pub(crate) surface: Surface,
    /// The Client's error-name spelling form.
    pub(crate) form: Form,
    /// Whether the Client reached the receiving Group member behind a gateway.
    pub(crate) behind_gateway: bool,
    /// Whether the Client's Connection answers as a person.
    pub(crate) answers_as_a_person: bool,
    /// Whether this call acts for a model, either from its Connection surface
    /// or per-call `_meta.acting_for_model` (ADR 0092).
    pub(crate) acting_for_model: bool,
}

/// Executes a forwarded unary JSON-RPC call locally on the owning Group
/// member and returns its raw JSON-RPC response line (ADR 0055).
pub(crate) trait LocalDispatcher: Send + Sync {
    /// Dispatches `call` locally, opening its `SERVER` span from `_meta` and
    /// returning the encoded JSON-RPC reply line (newline-terminated).
    fn dispatch(&self, call: ForwardedCall) -> Pin<Box<dyn Future<Output = Vec<u8>> + Send>>;
}

/// Outcome of routing a unary Client call in a Daemon group (ADR 0055).
pub(crate) enum RoutedCall {
    /// Handle the call locally on this Group member.
    Local,
    /// Handled by the owning Group member: exact JSON-RPC reply line bytes to
    /// pass straight to the Client without decoding or encoding again (ADR 0140).
    Forwarded(Vec<u8>),
}

/// Outcome of routing an `events.subscribe` stream in a Daemon group (ADR 0055).
pub(crate) enum EventsRoute {
    /// Serve locally on this Group member.
    Local,
    /// Redirect the Client to the owning Group member's `daemon.advertise_url`.
    Redirect { url: String, owner: String },
    /// Forward events over the peer link from the owning Group member.
    Forward { owner: String, peer_address: String },
}

/// Outcome of routing a Live view channel in a Daemon group (ADRs 0055 and 0149).
pub(crate) enum LiveViewRoute {
    /// Serve locally (or no remote Group member owns this Session).
    Local,
    /// Redirect the viewer to the owning Group member's `daemon.advertise_url`
    /// using the single-use channel token minted in that owner's memory.
    Redirect {
        url: String,
        token: DaemonToken,
        owner: String,
    },
    /// Relay the Live view channel over the peer link to the owning Group member.
    Relay { owner: String, peer_address: String },
}

/// Bidirectional newline-JSON relay handle for a Live view channel forwarded
/// over a peer link when the owning Group member has no `daemon.advertise_url`.
pub(crate) struct LiveViewRelay {
    /// Sends viewer JSON messages to the owning Group member.
    pub(crate) to_owner: mpsc::Sender<String>,
    /// Receives engine JSON messages and frames from the owning Group member.
    pub(crate) from_owner: mpsc::Receiver<String>,
}

/// Summary of Run handoffs completed during `group.leave` removal drain.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct GroupRemovalSummary {
    /// Run IDs handed off and resumed on another Group member.
    pub(crate) handed_off: Vec<String>,
    /// Run IDs left checkpointed and still assigned to this Group member.
    pub(crate) left_checkpointed: Vec<String>,
    /// Run IDs bound to this machine (ADR 0056) that stayed assigned here.
    pub(crate) machine_bound: Vec<String>,
}

/// Typed control interface for a running Daemon group peer link held on
/// [`crate::engine_context::EngineContext`] without `Any` downcasting or
/// importing `group` (ADR 0126).
pub(crate) trait PeerLinkControl: Send + Sync {
    /// Product version of the running peer link.
    fn product_version(&self) -> &ProductVersion;

    /// Requires that this Daemon is a confirmed Lead Daemon before acting.
    fn require_confirmed_lead(&self) -> Result<LeadEpoch, CallError>;

    /// Requires that this Lead Daemon may change group membership right now.
    fn require_membership_change_allowed(&self) -> Result<LeadEpoch, CallError>;

    /// Requires that this Lead Daemon may perform a protected control-state
    /// action right now (confirmed and reconciled).
    fn require_protected_action_allowed(&self) -> Result<LeadEpoch, CallError>;

    /// Publishes a protected control-state change and waits until a strict
    /// majority has durably persisted it (ADR 0055).
    fn publish_protected_control_store(
        &self,
        store_name: String,
        content: Option<String>,
        deadline: tokio::time::Instant,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        Option<goodfetch_protocol::group::ControlStateSnapshot>,
                        CallError,
                    >,
                > + Send,
        >,
    >;

    /// Checks whether this Daemon is currently in a group as its Lead Daemon.
    fn is_lead_member(&self) -> Pin<Box<dyn Future<Output = Result<bool, CallError>> + Send>>;

    /// Retains an encrypted Saved identity write-back on a non-lead Group
    /// member until a covering Group backup is announced.
    fn retain_saved_identity_writeback(
        &self,
        name: String,
        sealed_record_base64: String,
    ) -> Pin<Box<dyn Future<Output = Result<u64, CallError>> + Send>>;

    /// Current Lead Daemon confirmation status (`group.lead`), optionally
    /// confirming by hand when `confirm` is `true`.
    fn lead_status(&self, confirm: bool) -> Result<GroupLeadStatus, CallError>;

    /// Closes open links and notifies hooks after a Group member is revoked.
    fn on_member_removed(&self, member: &str);

    /// Drains live Runs and hands off Checkpoints during `group.leave`.
    fn drain_and_handoff_for_removal(
        &self,
        grace: Duration,
    ) -> Pin<Box<dyn Future<Output = GroupRemovalSummary> + Send>>;

    /// Takes a consistent Group backup and announces it to Group members.
    fn take_group_backup(
        &self,
        destination: Option<String>,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<goodfetch_protocol::group::GroupBackupTaken, CallError>>
                + Send,
        >,
    >;

    /// Stops role-specific background tasks during peer link shutdown.
    fn stop_role_tasks(&self) -> Pin<Box<dyn Future<Output = ()> + Send>>;

    /// Serializes Lead Daemon demotion against in-flight promotion-recovery
    /// writes, marking in-memory leadership demoted while running `work`.
    fn run_demotion(
        &self,
        work: Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>>;
}

/// One peer-forwarded event whose pre-encoded JSON `data` payload is kept as a
/// raw JSON slice so forwarding never decodes or re-encodes payloads (ADR 0140's E1).
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct ForwardedEvent {
    /// Its position in the originating engine's stream.
    pub(crate) position: goodfetch_protocol::events::Position,
    /// The catalog's name of the event.
    pub(crate) event: String,
    /// Its pre-encoded JSON payload.
    pub(crate) data: Box<serde_json::value::RawValue>,
    /// For a telemetry event, how many of the same kind and scope it replaced.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub(crate) dropped: u64,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's `skip_serializing_if` passes a reference"
)]
fn is_zero_u64(count: &u64) -> bool {
    *count == 0
}

/// Boxed future yielding a peer-forwarded event batch receiver.
pub(crate) type ForwardedEventsFuture =
    Pin<Box<dyn Future<Output = Result<mpsc::Receiver<Vec<ForwardedEvent>>, CallError>> + Send>>;

/// Routes unary Client calls, event streams, Live view channels and run
/// placement across a Daemon group (ADRs 0055, 0056, 0132, 0140 and 0149).
pub(crate) trait GroupRouter: Send + Sync {
    /// Routes a unary call for `run_id` (or places a new/resumed run given
    /// `placement`). Answers `RoutedCall::Local` when this Group member handles
    /// it, or `RoutedCall::Forwarded(line)` with the owner's raw response line
    /// (retrying once after a cache refresh on `run_moved`).
    fn route_unary(
        &self,
        call: ForwardedCall,
        run_id: Option<RunId>,
        placement: Option<PlacementRequest>,
    ) -> Pin<Box<dyn Future<Output = Result<RoutedCall, CallError>> + Send>>;

    /// Verifies that this Group member owns `run_id` before starting a
    /// Run-scoped streaming operation (other than `events.subscribe`).
    /// Fast-paths locally owned Runs with zero network round trips and answers
    /// `Err(run_moved)` carrying `advertise_url` when another Group member
    /// owns `run_id` (ADR 0055).
    fn verify_streaming_run_ownership(
        &self,
        run_id: RunId,
    ) -> Pin<Box<dyn Future<Output = Result<(), CallError>> + Send>>;

    /// Resolves how `events.subscribe` for `run_id` should be served: locally,
    /// redirected to `daemon.advertise_url`, or forwarded over the peer link.
    fn route_events(
        &self,
        run_id: RunId,
    ) -> Pin<Box<dyn Future<Output = Result<EventsRoute, CallError>> + Send>>;

    /// Opens a forwarded event stream over the peer link from `owner` at
    /// `peer_address` for `params`, retrying once after a cache refresh on
    /// `run_moved`. `for_model` preserves Human-pause model isolation across
    /// the peer link (ADR 0092).
    fn forward_events(
        &self,
        owner: String,
        peer_address: String,
        params: EventsSubscribeParams,
        for_model: bool,
    ) -> ForwardedEventsFuture;

    /// Resolves how a Live view channel for `session` should be served when
    /// not open locally: redirected with a single-use token or relayed over
    /// the peer link.
    fn route_live_view(
        &self,
        session: SessionId,
    ) -> Pin<Box<dyn Future<Output = Result<LiveViewRoute, CallError>> + Send>>;

    /// Opens a relayed Live view channel over the peer link to `owner`.
    fn open_live_view_relay(
        &self,
        owner: String,
        peer_address: String,
        session: SessionId,
        screen: LiveViewScreen,
    ) -> Pin<Box<dyn Future<Output = Result<LiveViewRelay, CallError>> + Send>>;

    /// Verifies and consumes a single-use Live view redirect token minted in
    /// this Group member's memory for `session` (ADR 0149).
    fn verify_live_view_token(&self, session: &SessionId, token: &str) -> bool;

    /// Hands off checkpointed Runs over the peer link before `deadline` when a
    /// `SIGTERM` drain is a scale-down removal rather than a restart (ADR 0055).
    fn handoff_after_drain(
        &self,
        deadline: tokio::time::Instant,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>>;

    /// This Group member's name.
    fn member_name(&self) -> &str;
}

/// Public Daemon group peer-communication interface exposed on
/// [`crate::engine_context::EngineContext`] for contributions (such as
/// Foxhound's Partitioned crawls) without `goodfetch-engine` naming any
/// contribution types (ADRs 0054, 0055 and 0087).
pub trait GroupPeer: Send + Sync {
    /// This Group member's name.
    fn member_name(&self) -> &str;

    /// Whether this Group member is currently the Lead Daemon.
    fn is_lead(&self) -> Pin<Box<dyn Future<Output = Result<bool, CallError>> + Send>>;

    /// Queries the Lead Daemon for all eligible ready Group members satisfying
    /// `request`, ordered by descending headroom.
    fn eligible_members(
        &self,
        request: PlacementRequest,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<MemberRoute>, CallError>> + Send>>;

    /// Resolves `member`'s current route (`member`, `peer_address`,
    /// `advertise_url`), or `None` if no such member exists in the group.
    fn member_route(
        &self,
        member: String,
    ) -> Pin<Box<dyn Future<Output = Result<Option<MemberRoute>, CallError>> + Send>>;

    /// Invokes a contribution-registered peer extension `extension_method` on
    /// `member` (dispatched locally when `member == self.member_name()`, over
    /// mTLS `group.peer.extension` otherwise).
    fn call_member_extension(
        &self,
        member: String,
        peer_address: String,
        extension_method: String,
        payload: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CallError>> + Send>>;

    /// Invokes a contribution-registered peer extension `extension_method` on
    /// the Lead Daemon (locally when this member is the Lead Daemon).
    fn call_lead_extension(
        &self,
        extension_method: String,
        payload: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CallError>> + Send>>;

    /// Invokes a catalog JSON-RPC `method` with `params` on `member` (locally
    /// when `member == self.member_name()`, over `group.rpc.forward`
    /// otherwise), returning its parsed JSON `result` or `CallError`.
    fn call_member_rpc(
        &self,
        member: String,
        peer_address: String,
        method: String,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CallError>> + Send>>;

    /// Subscribes to monotonic revision notifications whenever this Group
    /// member's in-memory directory updates (headroom/capability reports or
    /// member removals).
    fn directory_changes(&self) -> Option<watch::Receiver<u64>> {
        None
    }
}
