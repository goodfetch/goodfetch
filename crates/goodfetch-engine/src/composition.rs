//! The composition (ADR 0087): each domain crate exports one
//! [`Contribution`] listing what it adds to the engine, and each Product's
//! executable crate passes the ones it links to the engine at start, a list
//! in its `main`. Nothing registers itself by being linked. A contribution
//! adds operation handlers and the drivers of its kinds of Run, the tables
//! it keeps in every run file and the Politeness file, its gates in
//! admission, its parts of a Run's report and progress, its Clean-up
//! versions, its send window, its "Needs you" sources, its Secret
//! providers and the controls and weakenings it records.
//!
//! A handler answers a value or a [`CallError`], which only the RPC layer
//! turns into the wire's error object.
//!
//! Size: one concern, the composition: each thing a contribution adds is
//! a field of [`Contribution`], its builder, the [`Composition`]'s
//! collection of it and, for what a call reads, its place in the
//! [`CallContext`], so each addition lands in all four together.

mod call_streams;
mod closing;
pub(crate) mod params;
#[cfg(test)]
mod tests;

use std::any::Any;
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

use goodfetch_protocol::catalog::{Operation, Product, Reach, Setting, SharedTypeValue};
use goodfetch_protocol::connection::{Form, PERSON_REQUIRED, PersonRequiredDetails, Surface};
use goodfetch_protocol::daemon::{DaemonHealth, DaemonSetupResult, DaemonState, DaemonStopping};
use goodfetch_protocol::jsonrpc::{ProtocolFailure, RequestId};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use tokio_util::sync::CancellationToken;

use crate::accounts::{NamedTokenGrant, Principal, TokenScope};
use crate::admission::Gates;
use crate::call_error::CallError;
use crate::client::Client;
use crate::control_state::ControlStateRegistry;
use crate::controls::{Controls, Recorded};
use crate::egress;
use crate::engine_context::EngineContext;
use crate::events::Events;
use crate::live_view::{LiveView, WatchedSessions};
use crate::log::ConnectionLog;
use crate::needs_you::NeedsYouSource;
use crate::politeness::PolitenessTables;
use crate::product::Identity;
use crate::run_identity::RunIdentity;
use crate::run_state::RunStateTables;
use crate::runs::{
    CleanUpVersions, Driving, ExplainPart, ProgressPart, ReportPart, RunEndObserver, RunParts,
    Runs, SendWindow,
};
use crate::secrets::ProviderFactory;
use crate::settings::{RunSettings, Values};
use crate::staging::{AttemptStaging, AttemptWrites};
use crate::user_store::UserStoreKind;
use goodfetch_protocol::group::ControlStateMode;
use goodfetch_protocol::run::{RunId, RunKind};
use goodfetch_protocol::secret_reference::Provider;
use goodfetch_protocol::settings::session_source::SessionSource;

pub use call_streams::{CallInput, CallStream};
pub(crate) use call_streams::{CallNotifier, InputSender, RecordsCollector};
pub(crate) use closing::Closing;
pub use params::Params;

/// What a handler is given beside its params: its Connection's handles,
/// shared by every call of that Connection, its cancellation, and for a
/// streaming call its own stream of notifications. A call clones one handle
/// of its Connection, so its boxed answer stays small (ADR 0134's figures
/// per dispatched message).
#[derive(Clone)]
pub struct CallContext {
    connection: Arc<ConnectionContext>,
    operation: &'static Operation,
    id: RequestId,
    token: CancellationToken,
    channels: Option<Arc<CallChannels>>,
    acting_for_model: bool,
    call_form: Option<Form>,
}

/// What only a streaming handler's or an input-taking handler's calls
/// carry, behind one handle, so every other call's context stays the size
/// it was with neither.
pub(crate) struct CallChannels {
    stream: Option<CallStream>,
    input: Option<CallInput>,
}

impl CallChannels {
    /// A call's `stream` when its handler streams, and `input` when it
    /// takes input.
    pub(crate) fn new(stream: Option<CallStream>, input: Option<CallInput>) -> Self {
        Self { stream, input }
    }
}

/// What every call of one Connection is given: the engine's identity, the
/// Connection's Client and the surface its `hello` named, the engine's
/// Runs, event stream and context, and on a Daemon the Daemon itself. The protocol
/// server builds it once per Connection and sets the surface at `hello`.
pub(crate) struct ConnectionContext {
    pub(crate) connection_id: u64,
    pub(crate) identity: Arc<Identity>,
    pub(crate) client: Client,
    pub(crate) surface: OnceLock<Surface>,
    /// Who it is, resolved at its `hello` from how it reached the engine
    /// (ADR 0149); set with the surface.
    pub(crate) principal: OnceLock<Principal>,
    /// The form its `hello` declared, or its surface's (ADR 0099); set
    /// with the surface.
    pub(crate) form: OnceLock<Form>,
    /// Whether its `hello` came from Goodfetch Cloud's gateway, which words
    /// `not_in_product` for it (ADR 0096); set with the surface.
    pub(crate) behind_gateway: OnceLock<bool>,
    /// The Connection's own settings, which its `hello` gave and the
    /// engine accepted: the run layer at the connection scope, beneath
    /// each Run's own (ADR 0083); set with the surface.
    pub(crate) settings: OnceLock<Map<String, Value>>,
    /// The run layer's `registered` values its `hello`'s SDK handlers give,
    /// beneath every other run-layer value (ADR 0104); set with the surface.
    pub(crate) registered: OnceLock<Map<String, Value>>,
    /// The SDK handlers declared by this Connection's `hello` (ADR 0104), by
    /// Plugin kind; set with the surface.
    pub(crate) sdk_handlers: OnceLock<BTreeMap<String, std::collections::BTreeSet<String>>>,
    /// The driver of each kind of Run that has one, which a resume starts
    /// again.
    pub(crate) drivers: Arc<BTreeMap<RunKind, Driver>>,
    /// Where the attempts of each contribution's live Runs stage, which a
    /// call through an attempt asks by Run ID (ADR 0145).
    pub(crate) attempt_stagings: Arc<[Arc<dyn AttemptStaging>]>,
    /// What finds the Run and Session settings a call names by its page or
    /// Session ID.
    pub(crate) runs_of_calls: Arc<[Arc<dyn RunOfCall>]>,
    pub(crate) runs: Runs,
    pub(crate) events: Events,
    /// What the engine gives every call: its home, clock and settings, and
    /// the user's stores.
    pub(crate) engine: EngineContext,
    pub(crate) daemon: Option<Arc<dyn DaemonSide>>,
    /// Whether it reached an Exposed Daemon's address (ADR 0049).
    pub(crate) exposed: bool,
    /// Whether this Connection serves a Browser host link (ADR 0022).
    pub(crate) browser_host: bool,
    /// The log events the Connection receives, at the level it asks for.
    pub(crate) log: ConnectionLog,
}

impl ConnectionContext {
    /// Whether the Connection answers as a person: gives a person-only
    /// answer and names the person it acts for, from its principal and the
    /// surface its `hello` claimed (ADR 0149). Before its `hello`, no.
    pub(crate) fn answers_as_a_person(&self) -> bool {
        match (self.principal.get(), self.surface.get()) {
            (Some(principal), Some(surface)) => principal.answers_as_a_person(*surface),
            _ => false,
        }
    }

    /// The resolved principal of this Connection, once `hello` succeeded.
    pub(crate) fn principal(&self) -> Option<&Principal> {
        self.principal.get()
    }

    /// Authority scope of this Connection (`TokenScope::Full` before `hello`
    /// or for OS/program tokens).
    pub(crate) fn token_scope(&self) -> TokenScope {
        self.principal
            .get()
            .map_or(TokenScope::Full, Principal::scope)
    }

    /// Whether this Connection's Named token has been revoked (in-memory check,
    /// zero store reads).
    pub(crate) fn is_revoked(&self) -> bool {
        self.principal.get().is_some_and(Principal::is_revoked)
    }

    /// Checks in memory whether this Connection's principal is authorized to
    /// call `operation` (`E1.store_reads = 0`).
    ///
    /// # Errors
    ///
    /// `token_not_authorized` when the Named token has been revoked or its
    /// scope is read-only for a mutating operation.
    pub(crate) fn check_authority(&self, operation: &'static Operation) -> Result<(), CallError> {
        let Some(principal) = self.principal.get() else {
            return Ok(());
        };
        principal.check_operation(operation).map_err(|reason| {
            let message = match reason {
                goodfetch_protocol::accounts::TokenRefusalReason::Revoked => format!(
                    "The Named token for this Connection has been revoked and cannot call `{}`.",
                    operation.name
                ),
                goodfetch_protocol::accounts::TokenRefusalReason::ReadOnlyScope => format!(
                    "The Named token for this Connection is read-only and cannot call `{}`.",
                    operation.name
                ),
                _ => format!(
                    "The Named token for this Connection is not authorized to call `{}`.",
                    operation.name
                ),
            };
            CallError::new(
                &goodfetch_protocol::accounts::TOKEN_NOT_AUTHORIZED,
                message,
                &goodfetch_protocol::accounts::TokenNotAuthorizedDetails {
                    reason,
                    operation: operation.name.to_owned(),
                },
            )
        })
    }
}

/// Whether a Client's Connection holds the Daemon it reaches (ADR 0141).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Holding {
    /// It holds the Daemon off its idle stop, and off a handover to its
    /// major's pick.
    Holds,
    /// It only observes, holding off neither: a Kennel's, unless its
    /// `hello` asks to keep the Daemon alive.
    Observes,
}

/// A boxed future of a [`DaemonSide`]'s answer.
pub(crate) type Answering<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// How a Daemon's listener accepted or rejected a token in `hello`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TokenAcceptance {
    /// The token matches neither the Daemon's token, any configured program
    /// token, any active Named token, nor an active setup code.
    Rejected,
    /// The token authenticates a normal Client (persistent token or program
    /// token).
    Program,
    /// The token authenticates an active Named token with its resolved scope
    /// and in-memory revocation registry (ADR 0149).
    NamedToken(NamedTokenGrant),
    /// The token is the active, unexpired one-time setup code of a fresh
    /// Exposed Daemon: the Connection may call `daemon.setup` alone.
    SetupOnly,
}

/// What a Daemon gives each of its Connections (ADRs 0024 and 0098): the
/// token every `hello` carries, the count of its Clients, whether it hands
/// over on a refusal, its answers to `daemon.*`, and how it closes the
/// Connection.
pub(crate) trait DaemonSide: Send + Sync {
    /// The per-launch token.
    fn token(&self) -> &str;
    /// Checks `token` at `hello` on this Connection (persistent token,
    /// configured program tokens when `exposed`, or the active one-time setup
    /// code while setup is pending).
    fn authenticates(&self, token: &str, exposed: bool) -> Answering<'_, TokenAcceptance>;
    /// Whether this Daemon is an Exposed Daemon that still requires one-time
    /// setup before serving requests other than `daemon.setup` (ADR 0049).
    fn requires_setup(&self) -> bool;
    /// Completes one-time setup with `code` from `surface` (ADR 0049).
    fn complete_setup(
        &self,
        code: String,
        surface: Surface,
    ) -> Answering<'_, Result<DaemonSetupResult, CallError>>;
    /// How the Daemon closes this Connection.
    fn closing(&self) -> &Closing;
    /// A Client of `surface` opened; it counts until the value drops,
    /// toward the idle stop and a handover too as `holding` says (ADR
    /// 0141).
    fn opened(&self, surface: Surface, holding: Holding) -> Box<dyn Send + Sync>;
    /// A `hello` is being refused by Product or version: whether the Daemon
    /// hands over to its major's pick on it, which it has then begun.
    fn refusing(&self) -> Answering<'_, bool>;
    /// What `daemon.status` answers.
    fn status(&self) -> Answering<'_, DaemonState>;
    /// What `daemon.health` answers.
    fn health(&self) -> Answering<'_, DaemonHealth>;
    /// Stops the Daemon once `daemon.stop` has answered what it says,
    /// closing its other Connections with `closing`, which their calls in
    /// flight raise.
    fn stop(&self, closing: CallError) -> Answering<'_, DaemonStopping>;
    /// The Daemon's Live view, which its Live view channels watch through.
    fn live_view(&self) -> LiveView;
    /// Whether this Daemon serves accounts (`accounts.enabled`, ADR 0149).
    fn serves_accounts(&self) -> bool;
    /// The WebSocket URL of the Daemon's Live view channel (`ws://.../live-view`
    /// or `wss://.../live-view`), or `None` when no Live view listener is open.
    fn live_view_url(&self) -> Option<String> {
        None
    }
}

/// The Daemon handle and `exposed` flag installed on [`EngineContext`] while
/// `daemon::serve` runs so locally dispatched group-forwarded calls see the
/// real Daemon state (ADRs 0055, 0089 and 0149).
pub(crate) struct DaemonDispatch {
    pub(crate) side: Arc<dyn DaemonSide>,
    pub(crate) exposed: bool,
}

impl CallContext {
    /// The call `id` of `operation` on `connection`, cancelled through
    /// `token`, with `channels` when its handler streams or takes input.
    pub(crate) fn new(
        connection: Arc<ConnectionContext>,
        operation: &'static Operation,
        id: RequestId,
        token: CancellationToken,
        channels: Option<CallChannels>,
    ) -> Self {
        let acting_for_model = connection
            .surface
            .get()
            .is_some_and(|surface| surface.acts_for_model());
        Self {
            connection,
            operation,
            id,
            token,
            channels: channels.map(Arc::new),
            acting_for_model,
            call_form: None,
        }
    }

    /// Applies per-call metadata (`_meta.acting_for_model`, `_meta.form`)
    /// monotonically: `acting_for_model = false` never relaxes a restricted
    /// Connection or forwarded caller (ADR 0092).
    #[must_use]
    pub(crate) fn with_call_meta(mut self, acting_for_model: bool, form: Option<Form>) -> Self {
        self.acting_for_model |= acting_for_model;
        if form.is_some() {
            self.call_form = form;
        }
        self
    }

    /// The operation called, which an error of the call names.
    pub fn operation(&self) -> &'static Operation {
        self.operation
    }

    /// The call's id, which the handler requests it sends its Client may
    /// name, such as a route's `route.handle`.
    pub fn id(&self) -> RequestId {
        self.id.clone()
    }

    /// Whether `self` and `other` belong to the same RPC call invocation on
    /// the same Connection.
    #[must_use]
    pub fn same_call(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.connection, &other.connection)
            && self.id == other.id
            && std::ptr::eq(self.operation, other.operation)
    }

    /// The call's stream of input from its Client, which only a handler
    /// built with [`Handler::taking_input`] reads.
    ///
    /// # Panics
    ///
    /// When the handler takes no input: its calls carry none.
    pub fn input(&self) -> &CallInput {
        self.channels
            .as_deref()
            .and_then(|channels| channels.input.as_ref())
            .expect("invariant: a handler taking input gets its calls' input")
    }

    /// The engine's event stream, on which a handler publishes its events.
    pub fn events(&self) -> &Events {
        &self.connection.events
    }

    /// The call's own stream of notifications when its handler was built
    /// with [`Handler::streaming`], or `None` otherwise (including `Event`
    /// operations that publish through [`Self::events`]).
    pub fn try_stream(&self) -> Option<&CallStream> {
        self.channels
            .as_deref()
            .and_then(|channels| channels.stream.as_ref())
    }

    /// The call's own stream of notifications, which only a handler built
    /// with [`Handler::streaming`] reads.
    ///
    /// # Panics
    ///
    /// When the handler does not stream: its calls carry no stream.
    pub fn stream(&self) -> &CallStream {
        self.try_stream()
            .expect("invariant: a streaming handler's calls carry their stream")
    }

    /// The Client of the call's Connection, to which a Run started by the
    /// call sends its handler requests.
    pub fn client(&self) -> &Client {
        &self.connection.client
    }

    /// The engine-local ID of this call's JSON-RPC Connection, distinguishing
    /// two Connections of the same OS user for Control lock ownership (ADR 0151).
    #[must_use]
    pub fn connection_id(&self) -> u64 {
        self.connection.connection_id
    }

    /// The Audit actor and display principal acting on this call's Connection
    /// (ADR 0149):
    /// - `Principal::OsUser` (local carriage): `Actor::Person` with the host OS user.
    /// - `Principal::NamedToken(grant)`: `Actor::NamedToken` with the token name.
    /// - `Principal::TokenHolder` (remote program token on Exposed Daemon or
    ///   gateway relay, without a Checked person): `Actor::ClientSurface` —
    ///   never falling back to the host OS user.
    #[must_use]
    pub fn control_actor(&self) -> (String, goodfetch_protocol::audit::Actor) {
        match (self.principal(), self.exposed()) {
            (Some(Principal::NamedToken(grant)), _) => (
                grant.name.to_string(),
                goodfetch_protocol::audit::Actor::NamedToken {
                    name: grant.name.to_string(),
                },
            ),
            (Some(Principal::TokenHolder), _) | (None, true) => {
                let surface = self.surface();
                (
                    surface.as_str().to_owned(),
                    goodfetch_protocol::audit::Actor::ClientSurface { surface },
                )
            }
            (Some(Principal::OsUser), _) | (None, false) => {
                let person = self.engine().person().to_owned();
                (
                    person.clone(),
                    goodfetch_protocol::audit::Actor::Person { name: person },
                )
            }
        }
    }

    /// The principal name acting on this call's Connection (host OS user on a
    /// local carriage, Named token name for a Named token, or the Client's
    /// surface name for a remote program token holder).
    #[must_use]
    pub fn holder_principal(&self) -> String {
        self.control_actor().0
    }

    /// Takes the Control lock of `session` for this RPC Connection (ADR 0151).
    ///
    /// # Errors
    ///
    /// Returns `closed` if `session` is not open or no Live view driver is
    /// running.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after the command reaches the Feed actor does not
    /// undo an already-applied takeover; closing the Connection releases it.
    pub async fn take_session_control(
        &self,
        session: &goodfetch_protocol::page::SessionId,
    ) -> Result<goodfetch_protocol::page::attended::TakeControlOutcome, CallError> {
        let Some(live_view) = self.engine().live_view_handle::<LiveView>() else {
            return Err(CallError::new(
                &goodfetch_protocol::connection::CLOSED,
                format!("the Session `{}` is closed", session.0),
                &serde_json::json!({ "session_id": session }),
            ));
        };
        let (principal, actor) = self.control_actor();
        live_view
            .take_control(
                session,
                self.connection_id(),
                principal,
                actor,
                self.surface(),
            )
            .await
    }

    /// Hands back the Control lock of `session` held by this RPC Connection
    /// (ADR 0151).
    ///
    /// # Errors
    ///
    /// Returns `permission_denied` if this Connection does not hold control.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after the command reaches the Feed actor does not
    /// undo an already-applied hand-back.
    pub async fn hand_back_session_control(
        &self,
        session: &goodfetch_protocol::page::SessionId,
    ) -> Result<(), CallError> {
        let Some(live_view) = self.engine().live_view_handle::<LiveView>() else {
            return Err(CallError::new(
                &goodfetch_protocol::accounts::PERMISSION_DENIED,
                "Live view control action requires `current control holder`",
                &goodfetch_protocol::accounts::PermissionDeniedDetails {
                    required: "current control holder".to_owned(),
                },
            ));
        };
        let (principal, actor) = self.control_actor();
        live_view
            .hand_back(
                session,
                self.connection_id(),
                principal,
                actor,
                self.surface(),
            )
            .await
    }

    /// Refuses this call with `permission_denied` when it acts for a model
    /// (`mcp`, `worker`, `http_listener`, or `_meta.acting_for_model`;
    /// ADRs 0092, 0151).
    ///
    /// # Errors
    ///
    /// Returns `permission_denied` requiring a person surface when
    /// [`Self::acts_for_model`] is `true`.
    pub fn require_not_model(&self, operation: &str) -> Result<(), CallError> {
        if self.acts_for_model() {
            return Err(CallError::new(
                &goodfetch_protocol::accounts::PERMISSION_DENIED,
                format!("`{operation}` is not available on model surfaces"),
                &goodfetch_protocol::accounts::PermissionDeniedDetails {
                    required: "person surface".to_owned(),
                },
            ));
        }
        Ok(())
    }

    /// The surface the Connection's `hello` named, in whose language the
    /// engine renders the names and targets its errors show (ADRs 0079 and
    /// 0099).
    pub fn surface(&self) -> Surface {
        self.connection
            .surface
            .get()
            .copied()
            .expect("invariant: a call runs only on a Connection whose `hello` was answered")
    }

    /// Whether this invocation acts for a model: true when the Connection's
    /// surface acts for a model (`mcp`, `worker`, `http_listener`) or when the
    /// call carries `_meta.acting_for_model: true` (ADR 0092).
    pub fn acts_for_model(&self) -> bool {
        self.acting_for_model || self.surface().acts_for_model()
    }

    /// Whether the Connection itself (from `hello.surface`) acts for a model,
    /// independent of per-call `_meta.acting_for_model`. Used to preserve
    /// trusted Connection settings beneath per-call model restrictions.
    pub fn connection_acts_for_model(&self) -> bool {
        self.surface().acts_for_model()
    }

    /// Whether this invocation answers as a person: names the person it acts
    /// for in what it does (ADR 0149). A per-call model invocation on a local
    /// person Connection never answers as a person (ADR 0092).
    pub(crate) fn answers_as_a_person(&self) -> bool {
        self.connection.answers_as_a_person() && !self.acts_for_model()
    }

    /// The resolved principal of the call's Connection, once `hello` succeeded.
    pub fn principal(&self) -> Option<&Principal> {
        self.connection.principal()
    }

    /// Authority scope of the call's Connection (`TokenScope::Full` for the OS
    /// user or program tokens; `TokenScope::ReadOnly` for read-only Named
    /// tokens). Checked in memory with zero store reads.
    pub fn token_scope(&self) -> TokenScope {
        self.connection.token_scope()
    }

    /// Whether the call's Connection's Named token has been revoked. Checked
    /// in memory with zero store reads.
    pub fn is_revoked(&self) -> bool {
        self.connection.is_revoked()
    }

    /// Whether this call's Connection currently holds mutation authority
    /// (neither revoked nor read-only). Checked in memory with zero store reads.
    pub fn allows_mutation(&self) -> bool {
        !self.is_revoked() && self.token_scope().allows_mutation()
    }

    /// The Named token's name if this Connection authenticated with one.
    pub fn principal_token_name(&self) -> Option<&str> {
        self.connection.principal().and_then(Principal::token_name)
    }

    /// Checks in memory whether the call's Connection is authorized for its
    /// operation (`E1.store_reads = 0`).
    ///
    /// # Errors
    ///
    /// `token_not_authorized` when revoked or read-only on a mutating operation.
    pub fn check_authority(&self) -> Result<(), CallError> {
        self.connection.check_authority(self.operation)
    }

    /// The form this call's Client writes names in, honoring per-call
    /// `_meta.form` when present, which the engine spells an operation's name
    /// in at the head of its errors (ADRs 0079 and 0099).
    pub fn form(&self) -> Form {
        self.call_form.unwrap_or_else(|| {
            self.connection
                .form
                .get()
                .copied()
                .expect("invariant: a call runs only on a Connection whose `hello` was answered")
        })
    }

    /// The Connection's own settings, nested by key, as its `hello` gave
    /// them: empty when it gave none (ADR 0083).
    pub fn connection_settings(&self) -> &Map<String, Value> {
        self.connection
            .settings
            .get()
            .expect("invariant: a call runs only on a Connection whose `hello` was answered")
    }

    /// The run layer's `registered` values the Connection's SDK handlers
    /// give, by dotted key: empty when none has one (ADR 0104).
    pub fn registered_settings(&self) -> &Map<String, Value> {
        self.connection
            .registered
            .get()
            .expect("invariant: a call runs only on a Connection whose `hello` was answered")
    }

    /// The SDK handlers declared by the Connection's `hello`, by Plugin kind
    /// (ADR 0104): empty when none were declared.
    pub fn sdk_handlers(&self) -> &BTreeMap<String, std::collections::BTreeSet<String>> {
        self.connection
            .sdk_handlers
            .get()
            .expect("invariant: a call runs only on a Connection whose `hello` was answered")
    }

    /// Whether the Connection's `hello` came from Goodfetch Cloud's gateway
    /// (or the Stub gateway), on whose runs `not_in_product` names the run's
    /// Product rather than an install (ADR 0096).
    pub fn behind_gateway(&self) -> bool {
        self.connection
            .behind_gateway
            .get()
            .copied()
            .unwrap_or(false)
    }

    /// Whether the Connection reached an Exposed Daemon's address (ADR
    /// 0049), where the project configuration a Client sends has only the
    /// run layer's authority (ADR 0083).
    pub fn exposed(&self) -> bool {
        self.connection.exposed
    }

    /// The driver of Runs of `kind`, when the composition has one.
    pub fn driver(&self, kind: RunKind) -> Option<Driver> {
        self.connection.drivers.get(&kind).cloned()
    }

    /// The engine's Runs.
    pub fn runs(&self) -> &Runs {
        &self.connection.runs
    }

    /// Where the attempts of the live Run `run_id` stage their writes, as
    /// the contribution whose Run it is answers, without asking the Runs'
    /// registry (ADR 0145); none on a Run with no crawl, or one whose end
    /// is decided.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only the answer.
    pub async fn attempt_staging(&self, run_id: &RunId) -> Option<Arc<dyn AttemptWrites>> {
        for staging in self.connection.attempt_stagings.iter() {
            if let Some(writes) = staging.staging_of(run_id).await {
                return Some(writes);
            }
        }
        None
    }

    /// What the engine gives every call: its home, clock and settings, the
    /// user's Audit log, known-certificates store and Usage ledger, and
    /// where blocking work on them runs.
    pub fn engine(&self) -> &EngineContext {
        &self.connection.engine
    }

    /// The running engine's Product and version.
    pub fn identity(&self) -> &Identity {
        &self.connection.identity
    }

    /// The log events of the call's Connection.
    pub(crate) fn log(&self) -> &ConnectionLog {
        &self.connection.log
    }

    /// The Daemon the call's Connection reaches, or `None` on an Attached
    /// engine.
    pub(crate) fn daemon(&self) -> Option<&Arc<dyn DaemonSide>> {
        self.connection.daemon.as_ref()
    }

    /// Whether this call is served by a Daemon rather than an Attached engine.
    pub fn is_daemon(&self) -> bool {
        self.connection.daemon.is_some()
    }

    /// Whether this engine serves accounts: a Daemon started with
    /// `accounts.enabled` on (ADR 0149). Always `false` on an Attached engine.
    pub fn serves_accounts(&self) -> bool {
        self.connection
            .daemon
            .as_deref()
            .is_some_and(DaemonSide::serves_accounts)
            || self.connection.engine.daemon_serves_accounts()
    }

    /// Whether this call's engine serves people other than the program's own:
    /// a Daemon with accounts, an Exposed Daemon, an engine behind Goodfetch
    /// Cloud's gateway, a Daemon group member, or a Browser host link (ADRs
    /// 0022, 0056, 0089, 0149).
    pub fn is_shared_host(&self) -> bool {
        self.serves_accounts()
            || self.exposed()
            || self.behind_gateway()
            || self.engine().in_group()
            || self.connection.browser_host
    }

    /// Who is asking for a page navigation on `run` (ADRs 0022, 0056, 0089,
    /// 0149).
    pub fn navigator(&self, run: &RunIdentity) -> egress::Navigator {
        egress::Navigator {
            acting_for_model: self.acts_for_model(),
            recipe_run: run.is_recipe_run(),
            accounts: self.is_shared_host(),
        }
    }

    /// The person the call acts for, as the Audit log names them: the OS
    /// user, its own name on a single-user install (#826).
    pub fn person(&self) -> String {
        self.engine().person().to_owned()
    }

    /// Resolves when the call is cancelled: a handler that waits watches it at
    /// each cancellation point.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: delegates to [`CancellationToken::cancelled`], which
    /// preserves cancellation state if dropped before completion.
    pub async fn cancelled(&self) {
        self.token.cancelled().await;
    }

    /// Whether the call has been cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.token.is_cancelled()
    }

    /// A child token that is cancelled when the call is, without exposing the
    /// call's own cancellation token to be cancelled by callers.
    pub fn child_cancellation(&self) -> CancellationToken {
        self.token.child_token()
    }

    /// Encodes a JSON-RPC success line for this call's id and `result`.
    fn encode_answer(&self, result: &impl Serialize) -> Result<Answered, CallError> {
        Answered::of(&self.id, result)
    }

    /// The own settings and source of the live Session `session_id`, asked of
    /// the contributions that own Sessions (`config.explain` with `session_id`;
    /// ADR 0083; issue #3082). Returns `Ok(None)` when no contribution owns
    /// Sessions.
    pub(crate) async fn session_settings(
        &self,
        session_id: &str,
    ) -> Result<Option<SessionSettingsInfo>, CallError> {
        for runs in self.connection.runs_of_calls.iter() {
            if let Some(found) = runs.session_settings(session_id, self).await {
                return found.map(Some);
            }
        }
        Ok(None)
    }
}

type Answer = Pin<Box<dyn Future<Output = Result<Answered, CallError>> + Send>>;

/// A call's result, encoded once, straight into the line of its success
/// (ADR 0140's E1).
#[derive(Debug)]
pub struct Answered(Vec<u8>);

impl Answered {
    /// The success of the call `context` names, with `result`.
    ///
    /// # Errors
    ///
    /// `internal_error` when `result` does not encode as JSON, such as a
    /// map whose keys are no strings.
    pub fn encode(context: &CallContext, result: &impl Serialize) -> Result<Self, CallError> {
        context.encode_answer(result)
    }

    fn of(id: &RequestId, result: &impl Serialize) -> Result<Self, CallError> {
        crate::wire::success_line(id, result)
            .map(Self)
            .map_err(|error| CallError::protocol(ProtocolFailure::InternalError, error.to_string()))
    }

    /// Its line.
    pub(crate) fn into_line(self) -> Vec<u8> {
        self.0
    }

    /// Its encoded JSON-RPC response bytes.
    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

/// What drives a kind of Run, such as Foxhound's crawl's delivery, given
/// the Run's parts (ADR 0145), the context of the call that resumed it,
/// whose Connection's Client serves it, and its settings: a resume starts
/// it again on the Run's committed state.
pub type Driver = Arc<
    dyn Fn(RunParts, CallContext, RunSettings) -> Pin<Box<dyn Future<Output = ()> + Send>>
        + Send
        + Sync,
>;

/// A live Session's Run, own `settings`, and optional own `source` argument,
/// returned by [`RunOfCall::session_settings`] so `config.explain` can
/// explain the Session over its Run's settings (ADR 0083; issue #3082).
#[derive(Clone, Debug)]
pub struct SessionSettingsInfo {
    /// The Run this Session belongs to.
    pub run_id: RunId,
    /// The Session's own `settings` map at the run layer (`origin: settings`).
    pub settings: Values,
    /// The Session's own `source` argument (`None` inherits the Run's
    /// `session.source`, `Some(None)` clears it to `null`, `Some(Some(source))`
    /// sets it).
    pub source: Option<Option<SessionSource>>,
}

/// The boxed answer of [`RunOfCall::session_settings`].
pub type SessionSettingsAnswer<'a> =
    Pin<Box<dyn Future<Output = Option<Result<SessionSettingsInfo, CallError>>> + Send + 'a>>;

/// What finds the Run a call names by its page or its Session, IDs only
/// the contribution that makes them reads: the Run whose trace records a
/// raw call (ADR 0099) that names no Run ID.
pub trait RunOfCall: Send + Sync {
    /// The Run of the page `page_id`, open or crashed, if it is one of
    /// this contribution's.
    fn page_run<'a>(
        &'a self,
        page_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Option<RunId>> + Send + 'a>>;

    /// The Run of the Session `session_id`, if it is one of this
    /// contribution's.
    fn session_run(&self, session_id: &str) -> Option<RunId>;

    /// The live Session's Run, own `settings`, and optional own `source`
    /// argument for `config.explain` (ADR 0083; issue #3082). Returns `None`
    /// when this contribution does not own Sessions; returns `Some(Err(..))`
    /// when `session_id` names a closed or unknown Session.
    fn session_settings<'a>(
        &'a self,
        _session_id: &'a str,
        _context: &'a CallContext,
    ) -> SessionSettingsAnswer<'a> {
        Box::pin(std::future::ready(None))
    }
}

/// A call's answer as a [`Guard`] gives it in place of its handler's: the
/// result, encoded, or its error.
pub type GuardAnswer = Answer;

/// What a contribution asks of each of its calls before its handler, given
/// the operation, the call's params as they arrived and as its handler's
/// type read them, and its context: an answer given in the handler's
/// place, or `None` to let the handler answer. It runs when the request
/// arrives, as the handler does.
pub type Guard = Arc<
    dyn for<'params, 'read> Fn(
            &'static Operation,
            Params<'params>,
            ReadParams<'read>,
            &CallContext,
        ) -> Option<GuardAnswer>
        + Send
        + Sync,
>;

/// What ends a contribution's calls at the end of an enclosing call (ADR
/// 0080), given the operation, the call's params as they arrived, its
/// context and its answer: that answer, ended once the enclosing call's
/// end passes first, such as a page call's in a crawl handler under
/// `timeout.handler`, or as it was when no call encloses it. It runs when
/// the request arrives, once the guards or the handler gave the answer,
/// and only on a cancellable operation, whose answer may be dropped.
#[derive(Clone)]
pub struct Enclose(Arc<EncloseFn>);

/// The function an [`Enclose`] holds.
type EncloseFn = dyn for<'params> Fn(&'static Operation, Params<'params>, &CallContext, GuardAnswer) -> GuardAnswer
    + Send
    + Sync;

impl Enclose {
    /// The one that ends each answer as `enclose` does.
    pub fn new(
        enclose: impl for<'params> Fn(
            &'static Operation,
            Params<'params>,
            &CallContext,
            GuardAnswer,
        ) -> GuardAnswer
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self(Arc::new(enclose))
    }
}

/// A call's params as its handler's type read them, when they read: what a
/// [`Guard`] answers from in the handler's place, so that a call decodes
/// its params once whoever answers it (ADR 0140's E1).
#[derive(Clone, Copy)]
pub struct ReadParams<'read>(Option<&'read dyn Any>);

impl<'read> ReadParams<'read> {
    /// Whether the call's params parsed into its handler's type.
    #[must_use]
    pub fn is_valid(self) -> bool {
        self.0.is_some()
    }

    /// The params as `P`: `None` when they did not read into the handler's
    /// type or its type is not `P`.
    #[must_use]
    pub fn get<P: 'static>(self) -> Option<&'read P> {
        self.0?.downcast_ref()
    }
}

/// A call started by [`PreparedHandler::call`]: its boxed answer future, and whether
/// its handler or guard opted into cooperative cancellation settlement before returning.
pub(crate) struct StartedCall {
    pub(crate) answer: Answer,
    pub(crate) settles_cancellation: bool,
}

/// One guard registered on a [`Handler`], paired with whether its cancellable
/// answers settle cancellation cooperatively instead of being dropped on
/// `$/cancel`.
#[derive(Clone)]
struct GuardEntry {
    guard: Guard,
    prepare: Option<PrepareGuard>,
    settles_cancellation: bool,
}

type Preparation = Pin<Box<dyn Future<Output = Result<(), CallError>> + Send>>;
type PrepareGuard = Arc<dyn Fn() -> Option<Preparation> + Send + Sync>;

/// Only guards ahead of a failed prerequisite get to answer. Keep the
/// refusal on this call, after the metadata check and inside its enclosures.
pub(crate) struct PreparedHandler<'a> {
    handler: &'a Handler,
    guards: &'a [GuardEntry],
    refusal: Option<CallError>,
}

/// A handler's call, given the call's params, its context and the guards
/// to ask: the read of the params into the handler's type, in whose pass
/// dispatch finds what it takes of them, then each guard, then the handler.
/// It fails, before any guard is asked, only with what refuses the request
/// before its call starts: a `_meta` dispatch does not take.
type Call = dyn for<'params> Fn(
        Params<'params>,
        CallContext,
        &[GuardEntry],
        Option<CallError>,
        bool,
    ) -> Result<StartedCall, CallError>
    + Send
    + Sync;

/// Each operation's one handler, found by its name on every message.
///
/// A hash finds a name in one probe however many operations the
/// contributions add, where an ordered map compared it with a key on each
/// level of its tree, and foldhash hashes a short name in a few
/// multiplications where std's `SipHash` takes rounds (issue 2790). Its seed
/// is fixed: a random one would change a lookup's work from one process to
/// the next (randomness outside the Entropy handle, ADR 0059). Only the
/// composition inserts, so a Client's method name lengthens no probe.
/// Nothing iterates it.
pub(crate) type Handlers = HashMap<&'static str, Handler, foldhash::fast::FixedState>;

/// The handler of one operation of the catalog.
#[derive(Clone)]
pub struct Handler {
    operation: &'static Operation,
    call: Arc<Call>,
    /// The guards its calls ask before it, the last added first.
    guards: Arc<[GuardEntry]>,
    /// What ends its calls' answers at an enclosing call's end.
    encloses: Arc<[Enclose]>,
    streams: bool,
    input: Option<(&'static str, usize)>,
    settles_cancellation: bool,
}

impl Handler {
    /// Handles `operation` with `handle`, which takes the operation's params
    /// type and answers its result type; params that do not read as `P`,
    /// such as an array where a struct belongs, answer `invalid_params`.
    /// `handle` itself is called when the request arrives, before the
    /// Connection reads its next message, and its future runs as a task:
    /// what it does before returning its future, such as arming a route, is
    /// done in the order the Client sent its calls (ADR 0080).
    pub fn new<P, R, F, Fut>(operation: &'static Operation, handle: F) -> Self
    where
        P: DeserializeOwned + Send + 'static,
        R: Serialize + 'static,
        F: Fn(P, CallContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<R, CallError>> + Send + 'static,
    {
        let call = move |params: Params<'_>,
                         context: CallContext,
                         guards: &[GuardEntry],
                         refusal: Option<CallError>,
                         settles_cancellation: bool|
              -> Result<StartedCall, CallError> {
            // The one read of the params (ADR 0140's E1): into `P`, and in
            // the same pass what dispatch takes of them. It changes
            // nothing, so the order of refusals stays: a `_meta` dispatch
            // refuses, then a guard's answer, then params that are no `P`.
            let read = params.read::<P>();
            let meta = params.check_meta()?;
            let context = context.with_call_meta(meta.acting_for_model, meta.form);
            if operation.reach == Reach::PersonOnly && !context.answers_as_a_person() {
                let error = person_required(operation.name, context.identity().product);
                return Ok(StartedCall {
                    answer: Box::pin(std::future::ready(Err(error))),
                    settles_cancellation: false,
                });
            }
            if matches!(operation.name, "session.take_control" | "session.hand_back")
                && context.acts_for_model()
            {
                let error = CallError::new(
                    &goodfetch_protocol::accounts::PERMISSION_DENIED,
                    format!(
                        "`{}` cannot be called by a Client acting for a model",
                        operation.name
                    ),
                    &goodfetch_protocol::accounts::PermissionDeniedDetails {
                        required: "non-model surface".to_owned(),
                    },
                );
                return Ok(StartedCall {
                    answer: Box::pin(std::future::ready(Err(error))),
                    settles_cancellation: false,
                });
            }
            let typed = ReadParams(read.as_ref().ok().map(|params| params as &dyn Any));
            for entry in guards.iter().rev() {
                if let Some(answer) = (entry.guard)(operation, params, typed, &context) {
                    return Ok(StartedCall {
                        answer,
                        settles_cancellation: entry.settles_cancellation,
                    });
                }
            }
            if let Some(error) = refusal {
                return Ok(StartedCall {
                    answer: Box::pin(std::future::ready(Err(error))),
                    settles_cancellation: false,
                });
            }
            // `handle` runs when the request arrives, before the next one
            // is read, so what it does before its future (arming a route or
            // a waiter, ADR 0080) is done in the Connection's arrival order.
            let answering = read.map(|params| {
                let id = context.id();
                (id, handle(params, context))
            });
            Ok(StartedCall {
                answer: Box::pin(async move {
                    let (id, answering) = answering?;
                    let result = answering.await?;
                    Answered::of(&id, &result)
                }),
                settles_cancellation,
            })
        };
        Self {
            operation,
            call: Arc::new(call),
            guards: Arc::new([]),
            encloses: Arc::new([]),
            streams: false,
            input: None,
            settles_cancellation: false,
        }
    }

    /// The same handler, whose cancellable calls settle cancellation
    /// cooperatively before returning instead of being aborted on `$/cancel`.
    #[must_use]
    pub fn settling_cancellation(mut self) -> Self {
        self.settles_cancellation = true;
        self
    }

    /// The same handler, whose calls stream notifications under the credits
    /// their Client grants; only its calls get credits and a stream.
    #[must_use]
    pub fn streaming(mut self) -> Self {
        self.streams = true;
        self
    }

    /// Whether its calls stream notifications.
    pub(crate) fn streams(&self) -> bool {
        self.streams
    }

    /// The same handler, whose calls take the notifications `method` that
    /// name them as their input, through [`CallContext::input`], at most
    /// `room` of them unread: the most its calls' credits let a Client
    /// send unanswered. A Client that sends one more fails the call's next
    /// read with `invalid_params`.
    #[must_use]
    pub fn taking_input(mut self, method: &'static str, room: usize) -> Self {
        self.input = Some((method, room));
        self
    }

    /// The notification its calls take as their input, with their room,
    /// if any.
    pub(crate) fn input(&self) -> Option<(&'static str, usize)> {
        self.input
    }

    /// The operation it handles.
    pub fn operation(&self) -> &'static Operation {
        self.operation
    }

    /// Appends `guard` to the guards checked before this handler runs.
    fn push_guard(&mut self, guard: &Guard) {
        self.push_guard_entry(GuardEntry {
            guard: Arc::clone(guard),
            prepare: None,
            settles_cancellation: false,
        });
    }

    /// Appends a guard whose cancellable answers settle cancellation
    /// cooperatively before returning.
    fn push_settling_guard(&mut self, guard: &Guard) {
        self.push_guard_entry(GuardEntry {
            guard: Arc::clone(guard),
            prepare: None,
            settles_cancellation: true,
        });
    }

    fn push_guard_entry(&mut self, entry: GuardEntry) {
        self.guards = self.guards.iter().cloned().chain([entry]).collect();
    }

    /// Appends `enclose` to the wrappers applied to this handler's cancellable answers.
    fn push_enclose(&mut self, enclose: &Enclose) {
        self.encloses = self.encloses.iter().chain([enclose]).cloned().collect();
    }

    /// Finish local prerequisites in arrival order, before borrowing
    /// the request's params. Only cold guards need a future.
    pub(crate) async fn prepare(&self) -> PreparedHandler<'_> {
        for (index, entry) in self.guards.iter().enumerate().rev() {
            if let Some(prepare) = &entry.prepare
                && let Some(pending) = prepare()
                && let Err(error) = pending.await
            {
                return PreparedHandler {
                    handler: self,
                    guards: &self.guards[index + 1..],
                    refusal: Some(error),
                };
            }
        }
        PreparedHandler {
            handler: self,
            guards: &self.guards,
            refusal: None,
        }
    }
}

impl PreparedHandler<'_> {
    /// Starts its call on `params`: the guards it asks, then the handler,
    /// which reads `params` before this returns, its answer ended at an
    /// enclosing call's end when its operation is cancellable.
    ///
    /// # Errors
    ///
    /// `invalid_params` for a `_meta` dispatch refuses: the call does not
    /// start, and neither a guard nor the handler ran.
    pub(crate) fn call(
        self,
        params: Params<'_>,
        context: CallContext,
    ) -> Result<StartedCall, CallError> {
        let handler = self.handler;
        if handler.encloses.is_empty() || !handler.operation.cancellable {
            return (handler.call)(
                params,
                context,
                self.guards,
                self.refusal,
                handler.settles_cancellation,
            );
        }
        let enclosed = context.clone();
        let started = (handler.call)(
            params,
            context,
            self.guards,
            self.refusal,
            handler.settles_cancellation,
        )?;
        let meta = params.call_meta();
        let enclosed = enclosed.with_call_meta(meta.acting_for_model, meta.form);
        let answer = handler
            .encloses
            .iter()
            .fold(started.answer, |answer, enclose| {
                (enclose.0)(handler.operation, params, &enclosed, answer)
            });
        Ok(StartedCall {
            answer,
            settles_cancellation: started.settles_cancellation,
        })
    }
}

pub use crate::engine_context::{
    AdoptHookOutcome, AdoptPeerClient, GroupMembershipContext, GroupMembershipHook,
    GroupRuntimeHandles, LocalRunCoordinator, PeerExtensionAnswer, PeerExtensionHandler,
    RunAdoptHook,
};
pub(crate) use crate::engine_context::{NotificationDispatcher, TracePageCapturer};
pub use crate::run_state::LimitScopeReader;

pub use crate::runs::{SampledFolderResolver, StorageHolds};

/// What one domain crate adds to the engine.
#[derive(Clone)]
pub struct Contribution {
    name: &'static str,
    handlers: Vec<Handler>,
    operation_guards: Vec<(&'static [&'static str], GuardEntry)>,
    peer_extensions: Vec<(&'static str, Arc<dyn PeerExtensionHandler>)>,
    group_membership_hooks: Vec<Arc<dyn GroupMembershipHook>>,
    local_run_coordinators: Vec<LocalRunCoordinator>,
    run_adopt_hooks: Vec<Arc<dyn RunAdoptHook>>,
    limit_scope_readers: Vec<LimitScopeReader>,
    run_state_tables: Vec<RunStateTables>,
    politeness_tables: Vec<PolitenessTables>,
    drivers: Vec<(RunKind, Driver, Driving)>,
    admission_gates: Option<Arc<dyn Gates>>,
    report_parts: Vec<Arc<dyn ReportPart>>,
    explain_parts: Vec<Arc<dyn ExplainPart>>,
    progress_parts: Vec<Arc<dyn ProgressPart>>,
    clean_up_versions: Option<Arc<dyn CleanUpVersions>>,
    send_window: Option<Arc<dyn SendWindow>>,
    needs_you_sources: Vec<NeedsYouSource>,
    controls: Vec<(&'static Setting, Recorded)>,
    secret_providers: Vec<(Provider, ProviderFactory)>,
    runs_of_calls: Vec<Arc<dyn RunOfCall>>,
    watched_sessions: Vec<Arc<dyn WatchedSessions>>,
    user_stores: Vec<&'static UserStoreKind>,
    control_stores: Vec<(&'static str, ControlStateMode)>,
    attempt_stagings: Vec<Arc<dyn AttemptStaging>>,
    notification_dispatcher: Option<Arc<dyn NotificationDispatcher>>,
    trace_page_capturer: Option<Arc<dyn TracePageCapturer>>,
    run_end_observers: Vec<RunEndObserver>,
    sampled_folders: Vec<(StorageHolds, SampledFolderResolver)>,
    http_records_operation: Option<&'static str>,
}

impl Contribution {
    /// An empty contribution of the crate or concern `name`.
    pub fn new(name: &'static str) -> Self {
        Self {
            user_stores: Vec::new(),
            control_stores: Vec::new(),
            secret_providers: Vec::new(),
            runs_of_calls: Vec::new(),
            watched_sessions: Vec::new(),
            attempt_stagings: Vec::new(),
            notification_dispatcher: None,
            trace_page_capturer: None,
            run_end_observers: Vec::new(),
            sampled_folders: Vec::new(),
            http_records_operation: None,
            name,
            handlers: Vec::new(),
            operation_guards: Vec::new(),
            peer_extensions: Vec::new(),
            group_membership_hooks: Vec::new(),
            local_run_coordinators: Vec::new(),
            run_adopt_hooks: Vec::new(),
            limit_scope_readers: Vec::new(),
            run_state_tables: Vec::new(),
            politeness_tables: Vec::new(),
            drivers: Vec::new(),
            admission_gates: None,
            report_parts: Vec::new(),
            explain_parts: Vec::new(),
            progress_parts: Vec::new(),
            clean_up_versions: None,
            send_window: None,
            needs_you_sources: Vec::new(),
            controls: Vec::new(),
        }
    }

    /// Attaches `guard` to each named catalog operation across the composition,
    /// allowing this contribution to intercept calls before the operation's own
    /// handler runs (ADR 0087). `prepare` returns `None` when ready, otherwise
    /// local work whose failure refuses this call in the guard's place.
    /// The reader waits for it in arrival order, so it must never wait for
    /// another request or a peer.
    #[must_use]
    pub fn with_operation_guard<F>(
        mut self,
        operations: &'static [&'static str],
        guard: Guard,
        prepare: impl Fn() -> Option<F> + Send + Sync + 'static,
    ) -> Self
    where
        F: Future<Output = Result<(), CallError>> + Send + 'static,
    {
        let entry = GuardEntry {
            guard,
            prepare: Some(Arc::new(move || {
                prepare().map(|future| Box::pin(future) as Preparation)
            })),
            settles_cancellation: false,
        };
        self.operation_guards.push((operations, entry));
        self
    }

    /// Registers a Daemon group peer-link extension handler under `method`
    /// (ADR 0087).
    #[must_use]
    pub fn with_peer_extension(
        mut self,
        method: &'static str,
        handler: Arc<dyn PeerExtensionHandler>,
    ) -> Self {
        self.peer_extensions.push((method, handler));
        self
    }

    /// Registers a Daemon group membership / removal-drain hook (ADRs 0054,
    /// 0055 and 0087).
    #[must_use]
    pub fn with_group_membership_hook(mut self, hook: Arc<dyn GroupMembershipHook>) -> Self {
        self.group_membership_hooks.push(hook);
        self
    }

    /// Registers a synchronous predicate reporting whether a `RunId` is
    /// coordinated locally on this Group member, skipping single-Run Daemon
    /// group placement and route forwarding (ADRs 0054, 0055 and 0087).
    #[must_use]
    pub fn with_local_run_coordinator(mut self, predicate: LocalRunCoordinator) -> Self {
        self.local_run_coordinators.push(predicate);
        self
    }

    /// Registers a `runs adopt` folder hook (ADRs 0054, 0055 and 0087).
    #[must_use]
    pub fn with_run_adopt_hook(mut self, hook: Arc<dyn RunAdoptHook>) -> Self {
        self.run_adopt_hooks.push(hook);
        self
    }

    /// Registers a reader that recovers extra [`LimitScope`]s stored in a
    /// resumed Run's SQLite run file (ADR 0087).
    #[must_use]
    pub fn with_limit_scope_reader(mut self, reader: LimitScopeReader) -> Self {
        self.limit_scope_readers.push(reader);
        self
    }

    /// The same, reporting `setting` as a switchable control (ADR 0016): a
    /// Run that starts with a value of it that weakens is recorded once in
    /// the Audit log, warned of once through the host's logging and lists
    /// it in its report's `weakened`, as the `security.*` keys are.
    #[must_use]
    pub fn with_control(mut self, setting: &'static Setting) -> Self {
        self.controls.push((setting, Recorded::Switch));
        self
    }

    /// The same, recording a Run's value of `setting` that weakens as the
    /// Audit log kind `kind`, once per Run, with the value, its built-in
    /// default `built_in` and the layer that set it, warned of once through
    /// the host's logging and listed in its report's `weakened`: Foxhound's
    /// Politeness and Site-preferences values that press a site harder (ADR
    /// 0086).
    #[must_use]
    pub fn with_recorded_weakening(
        mut self,
        setting: &'static Setting,
        kind: &'static SharedTypeValue,
        built_in: fn() -> Value,
    ) -> Self {
        self.controls
            .push((setting, Recorded::As { kind, built_in }));
        self
    }

    /// The same, recording a Run's value of `setting` that lists anything
    /// as the Audit log kind `kind`, once per Run, always chained, with
    /// what it lists under `field` and the layer that set it, and listed in
    /// its report's `weakened`: an allowance of what the engine refuses by
    /// default, such as `egress.private_ranges` (ADR 0016).
    #[must_use]
    pub fn with_recorded_listing(
        mut self,
        setting: &'static Setting,
        kind: &'static SharedTypeValue,
        field: &'static str,
    ) -> Self {
        self.controls
            .push((setting, Recorded::Listing { kind, field }));
        self
    }

    /// The same, answering `provider`'s Secret references with the provider
    /// `factory` builds for each Run from its settings (ADR 0129), such as
    /// a built-in external provider configured by
    /// `secret_providers.<scheme>.*`.
    #[must_use]
    pub fn with_secret_provider(mut self, provider: Provider, factory: ProviderFactory) -> Self {
        self.secret_providers.push((provider, factory));
        self
    }

    /// The same, keeping the user's store `kind` (ADR 0098), which the
    /// engine opens in its major's folder and its handlers reach through
    /// [`EngineContext::user_store`].
    #[must_use]
    pub fn with_user_store(mut self, kind: &'static UserStoreKind) -> Self {
        self.user_stores.push(kind);
        self
    }

    /// The same, declaring `store` in the Daemon group control-state
    /// registry as either single-writer at the Lead Daemon or read-mostly
    /// and cached on every Group member (ADR 0055).
    #[must_use]
    pub fn with_control_store(mut self, store: &'static str, mode: ControlStateMode) -> Self {
        self.control_stores.push((store, mode));
        self
    }

    /// The same, driving the Runs of `kind` it starts with `driver`, which a
    /// resume starts again (ADR 0102), and saying how such a Run goes with
    /// `driving`: who ends it, how its start commits and which setting says
    /// whether it keeps a Provenance log (ADR 0099).
    #[must_use]
    pub fn with_driver(mut self, kind: RunKind, driver: Driver, driving: Driving) -> Self {
        self.drivers.push((kind, driver, driving));
        self
    }

    /// The same, finding with `runs` the Run a call names by one of its
    /// pages or Sessions, whose trace records a raw call (ADR 0099).
    #[must_use]
    pub fn with_run_of_call(mut self, runs: Arc<dyn RunOfCall>) -> Self {
        self.runs_of_calls.push(runs);
        self
    }

    /// The same, offering a Daemon's Live view the Sessions `sessions`
    /// drives (ADR 0031).
    #[must_use]
    pub fn with_watched_sessions(mut self, sessions: Arc<dyn WatchedSessions>) -> Self {
        self.watched_sessions.push(sessions);
        self
    }

    /// The same, staging the writes made through an attempt of one of its
    /// live Runs, such as a Key-value store write a crawl attempt's
    /// handler makes through its `ctx.run`, where `staging` says (ADRs
    /// 0093 and 0145).
    #[must_use]
    pub fn with_attempt_staging(mut self, staging: Arc<dyn AttemptStaging>) -> Self {
        self.attempt_stagings.push(staging);
        self
    }

    /// The same, adding `handler`.
    #[must_use]
    pub fn with_handler(mut self, handler: Handler) -> Self {
        self.handlers.push(handler);
        self
    }

    /// The same, each of its handlers' calls asking `guard` first, whose
    /// answer, when it gives one, the call takes in place of its handler's.
    #[must_use]
    pub fn guarded(mut self, guard: &Guard) -> Self {
        for handler in &mut self.handlers {
            handler.push_guard(guard);
        }
        self
    }

    /// The same as [`Self::guarded`], for a guard whose cancellable answers
    /// watch [`CallContext::cancelled`] and settle cancellation before
    /// returning (such as forwarding `$/cancel` to a remote Browser host and
    /// awaiting its reply) instead of being dropped on `$/cancel`.
    #[must_use]
    pub fn guarded_settling_cancellation(mut self, guard: &Guard) -> Self {
        for handler in &mut self.handlers {
            handler.push_settling_guard(guard);
        }
        self
    }

    /// The same, each of its handlers' cancellable calls ended by
    /// `enclose` at an enclosing call's end (ADR 0080).
    #[must_use]
    pub fn enclosed(mut self, enclose: &Enclose) -> Self {
        for handler in &mut self.handlers {
            handler.push_enclose(enclose);
        }
        self
    }

    /// The same, adding `tables` to every run file (ADR 0087).
    #[must_use]
    pub fn with_run_state_tables(mut self, tables: RunStateTables) -> Self {
        self.run_state_tables.push(tables);
        self
    }

    /// The same, adding `tables` to the per-user Politeness file, where a
    /// rule of its gate in admission keeps its keys' shared state (ADR
    /// 0053).
    #[must_use]
    pub fn with_politeness_tables(mut self, tables: PolitenessTables) -> Self {
        self.politeness_tables.push(tables);
        self
    }

    /// The same, passing in `gates` as the gate in admission each Run opens
    /// (ADR 0087).
    #[must_use]
    pub fn with_admission_gates(mut self, gates: Arc<dyn Gates>) -> Self {
        self.admission_gates = Some(gates);
        self
    }

    /// The same, passing in `window` as the send window each Run's
    /// commands mark (ADR 0106): the engine's declared Effects.
    #[must_use]
    pub(crate) fn with_send_window(mut self, window: Arc<dyn SendWindow>) -> Self {
        self.send_window = Some(window);
        self
    }

    /// The same, adding `part` to each Run's report when the Run ends (ADR
    /// 0102).
    #[must_use]
    pub fn with_report_part(mut self, part: Arc<dyn ReportPart>) -> Self {
        self.report_parts.push(part);
        self
    }

    /// The same, adding `part` to `config.explain` for a live Run (ADR 0103).
    #[must_use]
    pub fn with_explain_part(mut self, part: Arc<dyn ExplainPart>) -> Self {
        self.explain_parts.push(part);
        self
    }

    /// The same, contributing `operation` as the handler backing the HTTP
    /// listener's `GET /v1/runs/<run>/datasets/<dataset>/records` route
    /// (ADRs 0027 and 0087).
    #[must_use]
    pub fn with_http_records_operation(mut self, operation: &'static Operation) -> Self {
        self.http_records_operation = Some(operation.name);
        self
    }

    /// The same, adding `part` to each value of a Run's progress, read from
    /// its committed state (ADR 0102).
    #[must_use]
    pub fn with_progress_part(mut self, part: Arc<dyn ProgressPart>) -> Self {
        self.progress_parts.push(part);
        self
    }

    /// The same, passing in `versions` as the Clean-up rules that choose
    /// the version each new Run holds to (ADR 0047).
    #[must_use]
    pub fn with_clean_up_versions(mut self, versions: Arc<dyn CleanUpVersions>) -> Self {
        self.clean_up_versions = Some(versions);
        self
    }

    /// The same, adding `source` to "Needs you" (spec #592): its items join
    /// the one list, whatever their kind, without the engine naming it
    /// (ADR 0087).
    #[must_use]
    pub fn with_needs_you_source(mut self, source: NeedsYouSource) -> Self {
        self.needs_you_sources.push(source);
        self
    }

    /// Registers the engine's Notification channel dispatcher (ADRs 0027 and
    /// 0087), typically passed in from `goodfetch-notification`.
    #[must_use]
    pub fn with_notification_dispatcher(
        mut self,
        dispatcher: Arc<dyn NotificationDispatcher>,
    ) -> Self {
        self.notification_dispatcher = Some(dispatcher);
        self
    }

    /// Registers the CDP trace page capturer invoked on declared Effects
    /// (`effect.open` and `effect.close`, ADRs 0031, 0087 and 0145).
    #[must_use]
    pub fn with_trace_page_capturer(mut self, capturer: Arc<dyn TracePageCapturer>) -> Self {
        self.trace_page_capturer = Some(capturer);
        self
    }

    /// The same, adding `observer` notified when a Run's end is recorded and
    /// while its run state is still open (ADR 0027).
    #[must_use]
    pub fn with_run_end_observer(mut self, observer: RunEndObserver) -> Self {
        self.run_end_observers.push(observer);
        self
    }

    /// The same, registering a folder resolved from the engine's settings that
    /// the Resource governor samples and reports in the storage metrics under
    /// `holds` (ADR 0122).
    #[must_use]
    pub fn with_sampled_folder(
        mut self,
        holds: StorageHolds,
        resolver: SampledFolderResolver,
    ) -> Self {
        self.sampled_folders.push((holds, resolver));
        self
    }

    /// Who contributes it.
    fn name(&self) -> &'static str {
        self.name
    }
}

/// The contributions an engine starts with.
#[derive(Clone, Default)]
pub struct Composition {
    contributions: Vec<Contribution>,
}

/// A composition no engine can start from.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum CompositionError {
    /// Two handlers for one operation.
    #[error("`{operation}` has a handler from both `{first}` and `{second}`")]
    DuplicateHandler {
        /// The operation.
        operation: &'static str,
        /// The first contribution that handles it.
        first: &'static str,
        /// The second.
        second: &'static str,
    },
    /// Two gates in admission.
    #[error("both `{first}` and `{second}` pass in a gate in admission")]
    DuplicateGates {
        /// The first contribution that passes one in.
        first: &'static str,
        /// The second.
        second: &'static str,
    },
    /// Two Clean-up rules.
    #[error("both `{first}` and `{second}` pass in the Clean-up rules")]
    DuplicateCleanUpVersions {
        /// The first contribution that passes them in.
        first: &'static str,
        /// The second.
        second: &'static str,
    },
    /// Two contributions declared one control-state store with conflicting
    /// replication modes (ADR 0055).
    #[error("control-state store `{store}` was declared as both {first:?} and {second:?}")]
    ConflictingControlStore {
        /// The store's name.
        store: String,
        /// The mode declared first.
        first: ControlStateMode,
        /// The conflicting mode declared later.
        second: ControlStateMode,
    },
}

impl Composition {
    /// The same, adding `contribution`.
    #[must_use]
    pub fn with(mut self, contribution: Contribution) -> Self {
        self.contributions.push(contribution);
        self
    }

    /// The name of each contribution, in order.
    pub fn contributions(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.contributions.iter().map(Contribution::name)
    }

    /// The operation of each handler, once per handler, so a test sees an
    /// operation handled twice.
    pub fn operations(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.contributions
            .iter()
            .flat_map(|contribution| &contribution.handlers)
            .map(|handler| handler.operation.name)
    }

    /// The tables every contribution adds to every run file, in order.
    pub(crate) fn run_state_tables(&self) -> Vec<RunStateTables> {
        self.contributions
            .iter()
            .flat_map(|contribution| contribution.run_state_tables.iter().copied())
            .collect()
    }

    /// The tables every contribution adds to the Politeness file, in order.
    pub(crate) fn politeness_tables(&self) -> Vec<PolitenessTables> {
        self.contributions
            .iter()
            .flat_map(|contribution| contribution.politeness_tables.iter().copied())
            .collect()
    }

    /// The driver of each kind of Run, the last given for a kind.
    pub(crate) fn drivers(&self) -> BTreeMap<RunKind, Driver> {
        self.contributions
            .iter()
            .flat_map(|contribution| &contribution.drivers)
            .map(|(kind, driver, _)| (*kind, Arc::clone(driver)))
            .collect()
    }

    /// How the Runs of each kind go, as the last driver given for the kind
    /// says.
    pub(crate) fn driving(&self) -> BTreeMap<RunKind, Driving> {
        self.contributions
            .iter()
            .flat_map(|contribution| &contribution.drivers)
            .map(|(kind, _, driving)| (*kind, *driving))
            .collect()
    }

    /// What every contribution adds to each Run's report, in order.
    pub(crate) fn report_parts(&self) -> Vec<Arc<dyn ReportPart>> {
        self.contributions
            .iter()
            .flat_map(|contribution| contribution.report_parts.iter().cloned())
            .collect()
    }

    /// What every contribution adds to `config.explain` for a live Run, in order.
    pub(crate) fn explain_parts(&self) -> Vec<Arc<dyn ExplainPart>> {
        self.contributions
            .iter()
            .flat_map(|contribution| contribution.explain_parts.iter().cloned())
            .collect()
    }

    /// The operation name contributed to back the HTTP listener's Records
    /// route, if any Product's contribution registered one.
    pub(crate) fn http_records_operation(&self) -> Option<&'static str> {
        self.contributions
            .iter()
            .find_map(|contribution| contribution.http_records_operation)
    }

    /// What finds the Run a call names by a page or a Session, each
    /// contribution's in order.
    pub(crate) fn runs_of_calls(&self) -> Arc<[Arc<dyn RunOfCall>]> {
        self.contributions
            .iter()
            .flat_map(|contribution| contribution.runs_of_calls.iter().cloned())
            .collect()
    }

    /// The Sessions a Daemon's Live view watches, each contribution's in
    /// order.
    pub(crate) fn watched_sessions(&self) -> Arc<[Arc<dyn WatchedSessions>]> {
        self.contributions
            .iter()
            .flat_map(|contribution| contribution.watched_sessions.iter().cloned())
            .collect()
    }

    /// Where the attempts of each contribution's live Runs stage, in
    /// order.
    pub(crate) fn attempt_stagings(&self) -> Arc<[Arc<dyn AttemptStaging>]> {
        self.contributions
            .iter()
            .flat_map(|contribution| contribution.attempt_stagings.iter().cloned())
            .collect()
    }

    /// What every contribution adds to each value of a Run's progress, in
    /// order.
    pub(crate) fn progress_parts(&self) -> Vec<Arc<dyn ProgressPart>> {
        self.contributions
            .iter()
            .flat_map(|contribution| contribution.progress_parts.iter().cloned())
            .collect()
    }

    /// Every contribution's run-end observers, in order.
    pub(crate) fn run_end_observers(&self) -> Vec<RunEndObserver> {
        self.contributions
            .iter()
            .flat_map(|contribution| contribution.run_end_observers.iter().cloned())
            .collect()
    }

    /// Every contribution's extra storage-metric folders, in order.
    pub(crate) fn sampled_folders(&self) -> Vec<(StorageHolds, SampledFolderResolver)> {
        self.contributions
            .iter()
            .flat_map(|contribution| contribution.sampled_folders.iter().cloned())
            .collect()
    }

    /// Every contribution's switchable controls.
    pub(crate) fn controls(&self) -> Controls {
        self.contributions
            .iter()
            .flat_map(|contribution| contribution.controls.iter().copied())
            .fold(Controls::default(), |controls, (setting, recorded)| {
                controls.with(setting, recorded)
            })
    }

    /// Every contribution's Secret providers built for each Run, in order:
    /// a later one for a scheme replaces an earlier.
    pub fn secret_providers(&self) -> Vec<(Provider, ProviderFactory)> {
        self.contributions
            .iter()
            .flat_map(|contribution| contribution.secret_providers.iter().cloned())
            .collect()
    }

    /// Every contribution's user stores, in order.
    pub(crate) fn user_stores(&self) -> Vec<&'static UserStoreKind> {
        self.contributions
            .iter()
            .flat_map(|contribution| contribution.user_stores.iter().copied())
            .collect()
    }

    /// The Daemon group control-state store registry built from ADR 0055's
    /// engine defaults and every contribution's declarations.
    ///
    /// # Errors
    ///
    /// [`CompositionError::ConflictingControlStore`] when two contributions
    /// declare one store under conflicting modes.
    pub(crate) fn control_stores(&self) -> Result<ControlStateRegistry, CompositionError> {
        let mut registry = ControlStateRegistry::with_defaults();
        for contribution in &self.contributions {
            for &(store, mode) in &contribution.control_stores {
                registry.register(store, mode).map_err(|conflict| {
                    CompositionError::ConflictingControlStore {
                        store: conflict.store,
                        first: conflict.first,
                        second: conflict.second,
                    }
                })?;
            }
        }
        Ok(registry)
    }

    /// Every contribution's sources of "Needs you", in order.
    pub(crate) fn needs_you_sources(&self) -> Vec<NeedsYouSource> {
        self.contributions
            .iter()
            .flat_map(|contribution| contribution.needs_you_sources.iter().cloned())
            .collect()
    }

    /// The Notification dispatcher passed in by a contribution, if any.
    pub(crate) fn notification_dispatcher(&self) -> Option<Arc<dyn NotificationDispatcher>> {
        self.contributions
            .iter()
            .rev()
            .find_map(|contribution| contribution.notification_dispatcher.clone())
    }

    /// The CDP trace page capturer passed in by a contribution, if any.
    pub(crate) fn trace_page_capturer(&self) -> Option<Arc<dyn TracePageCapturer>> {
        self.contributions
            .iter()
            .rev()
            .find_map(|contribution| contribution.trace_page_capturer.clone())
    }

    /// The one gate in admission the contributions pass in, if any.
    pub(crate) fn admission_gates(&self) -> Result<Option<Arc<dyn Gates>>, CompositionError> {
        let mut passed = self.contributions.iter().filter_map(|contribution| {
            Some((contribution.name, contribution.admission_gates.clone()?))
        });
        let first = passed.next();
        if let (Some((first, _)), Some((second, _))) = (&first, passed.next()) {
            return Err(CompositionError::DuplicateGates { first, second });
        }
        Ok(first.map(|(_, gates)| gates))
    }

    /// The one Clean-up rules the contributions pass in, if any.
    pub(crate) fn clean_up_versions(
        &self,
    ) -> Result<Option<Arc<dyn CleanUpVersions>>, CompositionError> {
        let mut passed = self.contributions.iter().filter_map(|contribution| {
            Some((contribution.name, contribution.clean_up_versions.clone()?))
        });
        let first = passed.next();
        if let (Some((first, _)), Some((second, _))) = (&first, passed.next()) {
            return Err(CompositionError::DuplicateCleanUpVersions { first, second });
        }
        Ok(first.map(|(_, versions)| versions))
    }

    /// The send window the engine's contribution, held once, passes in.
    pub(crate) fn send_window(&self) -> Option<Arc<dyn SendWindow>> {
        self.contributions
            .iter()
            .find_map(|each| each.send_window.clone())
    }

    /// All peer-link extension handlers registered across contributions.
    #[must_use]
    pub fn peer_extensions(&self) -> BTreeMap<&'static str, Arc<dyn PeerExtensionHandler>> {
        self.contributions
            .iter()
            .flat_map(|contribution| &contribution.peer_extensions)
            .map(|(method, handler)| (*method, Arc::clone(handler)))
            .collect()
    }

    /// All Daemon group membership hooks registered across contributions.
    #[must_use]
    pub fn group_membership_hooks(&self) -> Arc<[Arc<dyn GroupMembershipHook>]> {
        self.contributions
            .iter()
            .flat_map(|contribution| contribution.group_membership_hooks.iter().cloned())
            .collect()
    }

    /// All local-coordinator Run-ID predicates registered across contributions.
    #[must_use]
    pub(crate) fn local_run_coordinators(&self) -> Arc<[LocalRunCoordinator]> {
        self.contributions
            .iter()
            .flat_map(|contribution| contribution.local_run_coordinators.iter().cloned())
            .collect()
    }

    /// All `runs adopt` hooks registered across contributions.
    #[must_use]
    pub fn run_adopt_hooks(&self) -> Arc<[Arc<dyn RunAdoptHook>]> {
        self.contributions
            .iter()
            .flat_map(|contribution| contribution.run_adopt_hooks.iter().cloned())
            .collect()
    }

    /// All Run-state extra Limit-scope readers registered across contributions.
    pub(crate) fn limit_scope_readers(&self) -> Arc<[LimitScopeReader]> {
        self.contributions
            .iter()
            .flat_map(|contribution| contribution.limit_scope_readers.iter().cloned())
            .collect()
    }

    /// Each operation's one handler.
    pub(crate) fn handlers(&self) -> Result<Handlers, CompositionError> {
        let mut handlers = Handlers::default();
        let mut owners: BTreeMap<&'static str, &'static str> = BTreeMap::new();
        for contribution in &self.contributions {
            for handler in &contribution.handlers {
                let operation = handler.operation.name;
                if let Some(first) = owners.insert(operation, contribution.name) {
                    return Err(CompositionError::DuplicateHandler {
                        operation,
                        first,
                        second: contribution.name,
                    });
                }
                handlers.insert(operation, handler.clone());
            }
        }
        for contribution in &self.contributions {
            for (operations, guard) in &contribution.operation_guards {
                for &operation in *operations {
                    if let Some(handler) = handlers.get_mut(operation) {
                        handler.push_guard_entry(guard.clone());
                    }
                }
            }
        }
        Ok(handlers)
    }
}

/// `person_required`: `method` is a person's answer, which only the Kennel
/// and the CLI's interactive prompt ask for, at the engine's machine (ADRs
/// 0011, 0041, 0141 and 0149); its `fix` names the terminal command that
/// takes a person through what waits for them.
pub(crate) fn person_required(method: &str, product: Product) -> CallError {
    let executable = product.executable_name();
    CallError::new(
        &PERSON_REQUIRED,
        format!(
            "`{method}` is a person's answer: give it in the Kennel, or in the CLI's interactive prompt"
        ),
        &PersonRequiredDetails {
            fix: format!(
                "Give it as a person, at the engine's machine: in a terminal, `{executable} needs-you answer` takes you through what waits for you, and the Operation's own command prompts where it has one; or in the Kennel there."
            ),
        },
    )
}
