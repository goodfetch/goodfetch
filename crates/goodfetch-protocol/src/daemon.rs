//! The Daemon's contracts (ADRs 0024, 0030 and 0098): its runtime file, by
//! which a Client of its major finds it, the `daemon.*` operations a Client
//! asks it about itself with, its idle timeout, the per-user service that
//! `daemon install` registers, its health as its ops listener's probes and
//! `daemon health` check it (ADR 0050), and the `--json` outputs of
//! `daemon start`, `stop`, `restart`, `status`, `install`, `run`,
//! `uninstall`, `rotate-token`, `http-listener-token` and `health`.
//! One Daemon per user and major serves both Products, so everything here
//! is Collie's.
//!
//! Each field records the protocol minor that added it, as `arrived_in` in
//! its schema (ADR 0096).

use std::time::SystemTime;

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::catalog::{
    Authority, Entries, ErrorCodeDefinition, ErrorGroup, Operation, OperationClass, OperationKind,
    Product, ProtocolVersion, Reach, Setting, Stability, ValueKind, ValueShape, schema_of,
};
pub use crate::connection::DaemonEndpoint;
use crate::connection::ProductVersion;
use crate::egress::PrivateRange;

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// A token a Daemon or its HTTP listener takes, which only the command
/// whose output it is prints: plain text in JSON and in its schema, and
/// `[REDACTED]` in `Debug`, so no log line or failed assertion shows it
/// (STYLE.md).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
#[schemars(transparent, inline)]
pub struct DaemonToken(String);

impl DaemonToken {
    /// The token `text`.
    pub fn new(text: impl Into<String>) -> Self {
        Self(text.into())
    }

    /// Its text, for the `hello` or the output that carries it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for DaemonToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("DaemonToken([REDACTED])")
    }
}

/// The Daemon's runtime file, `daemon.json` in its per-major folder, mode
/// `0600` (ADR 0024): where it listens, the token its Clients' `hello`
/// carries, its Product version and its process.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DaemonRuntimeFile {
    /// Where it listens.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub endpoint: DaemonEndpoint,
    /// The per-launch token every Client's `hello` carries.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub token: DaemonToken,
    /// Its Product version.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub version: ProductVersion,
    /// Its process ID.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub pid: u32,
}

fn ten_minutes() -> serde_json::Value {
    serde_json::json!(10_u64 * 60 * 1000)
}

/// `daemon.idle_timeout` (ADR 0024): how long a Daemon with no connected
/// Client waits before it stops.
pub const IDLE_TIMEOUT: Setting = Setting {
    name: "daemon.idle_timeout",
    description: "How long a Daemon with no connected Client waits before it stops: 10 minutes. `daemon start --keep-alive`, a held Schedule and an installed service keep it running. Set in user configuration or an Operator policy only.",
    kind: ValueKind::Duration,
    default: ten_minutes,
    clearable: false,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// The foreground Daemon's ports: a release major's is this plus the major.
const RELEASE_PORT_BASE: u16 = 7900;
/// A `0.y` preview's is this plus the minor: each preview minor counts as a
/// major (ADR 0030).
const PREVIEW_PORT_BASE: u16 = 7600;

/// Where `daemon run` of `version`'s major listens by default: `127.0.0.1`
/// on port 7900 plus the major, or 7600 plus the minor during `0.y`
/// previews, so the foreground Daemons of two majors never share a port.
pub fn default_address(version: &ProductVersion) -> SocketAddr {
    version.loopback_of_its_major(RELEASE_PORT_BASE, PREVIEW_PORT_BASE)
}

fn address_of_this_version() -> serde_json::Value {
    let address = ProductVersion::parse(env!("CARGO_PKG_VERSION")).map_or_else(
        |_| SocketAddr::from((Ipv4Addr::LOCALHOST, RELEASE_PORT_BASE)),
        |version| default_address(&version),
    );
    serde_json::Value::String(address.to_string())
}

/// `daemon.address` (ADR 0049): where the foreground Daemon listens, and
/// any other Daemon's Live view channels.
pub const ADDRESS: Setting = Setting {
    name: "daemon.address",
    description: "Where `daemon run`, the foreground Daemon, listens, as `host:port`: `127.0.0.1` on port 7900 plus the major (7600 plus the minor during `0.y` previews). Any other Daemon listens there for Live view channels alone, while `live_view.enabled` is on. Port 0 takes a free port, which its log and `daemon.status` name. An address other than loopback needs `daemon.tls.cert_file` and `daemon.tls.key_file`, or `daemon.tls.upstream`, so no token crosses a network in clear. Set in user configuration or an Operator policy, or for `daemon run` through `GOODFETCH_DAEMON_ADDRESS`.",
    kind: ValueKind::Text,
    default: address_of_this_version,
    clearable: false,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

fn hundred_and_ten_seconds() -> serde_json::Value {
    serde_json::json!(110_u64 * 1000)
}

/// `daemon.drain_grace` (ADR 0049): how long a Daemon drains, the
/// foreground Daemon on `SIGTERM` and any Daemon whose listener is closed
/// for good, and how long an Attached engine stopping on a panic in a part
/// every Run shares waits for its Runs (ADR 0148).
pub const DRAIN_GRACE: Setting = Setting {
    name: "daemon.drain_grace",
    description: "How long `daemon run`, the foreground Daemon, drains on `SIGTERM` before it exits: 110 seconds, below the 120-second `terminationGracePeriodSeconds` of the Helm chart, which must exceed it. Each run that reaches its next safe point in that time stops with a Checkpoint, resumable by its Run ID; one that does not stays resumable from its run file. Any Daemon whose listener is closed for good drains the same way within it, then exits 1. An Attached engine that stops on a panic in a part every run shares waits as long for its runs to stop, leaving each one not stopped resumable from its run file, then exits 1. Set in user configuration or an Operator policy, or for `daemon run` through `GOODFETCH_DAEMON_DRAIN_GRACE` in milliseconds.",
    kind: ValueKind::Duration,
    default: hundred_and_ten_seconds,
    clearable: false,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

fn unset() -> serde_json::Value {
    serde_json::Value::Null
}

/// `daemon.tls.cert_file` (ADR 0049): the certificate chain an Exposed
/// Daemon serves TLS with.
pub const TLS_CERT_FILE: Setting = Setting {
    name: "daemon.tls.cert_file",
    description: "The certificate chain `daemon run`, the foreground Daemon, serves TLS with on `daemon.address`, a PEM or DER file, set together with `daemon.tls.key_file`. With both set, every Connection opens with a TLS handshake, its JSON-RPC lines and its WebSocket alike, and one that does not is closed and recorded in the Audit log; a replaced file is read again at the next Connection, with no restart. Unset by default, which limits `daemon.address` to loopback unless `daemon.tls.upstream` is set. Set in user configuration or an Operator policy.",
    kind: ValueKind::Text,
    default: unset,
    clearable: true,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `daemon.tls.key_file` (ADR 0049): the private key of
/// `daemon.tls.cert_file`'s certificate.
pub const TLS_KEY_FILE: Setting = Setting {
    name: "daemon.tls.key_file",
    description: "The private key of `daemon.tls.cert_file`'s certificate, a PEM file (PKCS #8, PKCS #1 or SEC 1) or a DER file, set together with it. A replaced file is read again at the next Connection, with no restart. Unset by default. Set in user configuration or an Operator policy.",
    kind: ValueKind::Text,
    default: unset,
    clearable: true,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

fn no() -> serde_json::Value {
    serde_json::Value::Bool(false)
}

/// `daemon.tls.upstream` (ADR 0049): TLS terminated in front of an
/// Exposed Daemon.
pub const TLS_UPSTREAM: Setting = Setting {
    name: "daemon.tls.upstream",
    description: "Whether TLS is terminated in front of `daemon run`, the foreground Daemon, by an ingress or a reverse proxy, which lets `daemon.address` be other than loopback with no `daemon.tls.cert_file`. The Daemon then serves in plain, still requires its token, checks each WebSocket handshake's `Host` and `Origin`, and reads `X-Forwarded-Host` and `X-Forwarded-Proto` only from the addresses `daemon.trusted_proxies` lists. `false` by default, and refused together with the TLS files. A Daemon started with it records `tls_terminated_upstream` in the Audit log. Set in user configuration or an Operator policy.",
    kind: ValueKind::Boolean,
    default: no,
    clearable: false,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// One entry of `daemon.trusted_proxies`: a CIDR range, or one address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrustedProxy {
    first: IpAddr,
    prefix: u8,
}

impl TrustedProxy {
    /// Reads one entry: `10.0.0.0/8`, `192.0.2.7`, `[::1]` or `fd00::/8`.
    ///
    /// # Errors
    ///
    /// What is wrong with it, for a `setting_invalid` message: a host name
    /// among them, since a proxy is known by its peer address.
    pub fn parse(entry: &str) -> Result<Self, String> {
        match PrivateRange::parse(entry) {
            Ok(PrivateRange::Block { first, prefix }) => Ok(Self { first, prefix }),
            Ok(PrivateRange::Host(_)) | Err(_) => Err(format!(
                "expected a CIDR range or an IP address, found `{entry}`"
            )),
        }
    }

    /// Reads the setting's value, a list of entries.
    ///
    /// # Errors
    ///
    /// What is wrong with the first entry that does not read.
    pub fn list(value: &serde_json::Value) -> Result<Vec<Self>, String> {
        match value {
            serde_json::Value::Null => Ok(Vec::new()),
            serde_json::Value::Array(entries) => entries
                .iter()
                .map(|entry| match entry.as_str() {
                    Some(text) => Self::parse(text),
                    None => Err(format!(
                        "expected a CIDR range or an IP address, found `{entry}`"
                    )),
                })
                .collect(),
            _ => Err(format!(
                "expected a list of CIDR ranges and IP addresses, found `{value}`"
            )),
        }
    }

    /// Whether `peer`, a Connection's peer address, is in the range: an
    /// IPv4 peer as a dual-stack socket maps it into IPv6 too.
    pub fn holds(self, peer: IpAddr) -> bool {
        match (self.first, peer.to_canonical()) {
            (IpAddr::V4(first), IpAddr::V4(peer)) => {
                let mask = u32::MAX
                    .checked_shl(32 - u32::from(self.prefix))
                    .unwrap_or(0);
                first.to_bits() & mask == peer.to_bits() & mask
            }
            (IpAddr::V6(first), IpAddr::V6(peer)) => {
                let mask = u128::MAX
                    .checked_shl(128 - u32::from(self.prefix))
                    .unwrap_or(0);
                first.to_bits() & mask == peer.to_bits() & mask
            }
            _ => false,
        }
    }
}

impl fmt::Display for TrustedProxy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}/{}", self.first, self.prefix)
    }
}

/// `daemon.trusted_proxies`' values: what [`TrustedProxy::list`] reads.
pub const TRUSTED_PROXIES_SHAPE: ValueShape = ValueShape {
    name: "TrustedProxies",
    check: |value| TrustedProxy::list(value).map(drop),
    schema: || {
        serde_json::json!({
            "type": "array",
            "items": {
                "type": "string",
                "description": "A CIDR range such as `10.0.0.0/8`, or an IP address such as `192.0.2.7`.",
            },
        })
    },
    examples: || vec![serde_json::json!(["10.0.0.0/8", "192.0.2.7"])],
};

fn none_listed() -> serde_json::Value {
    serde_json::json!([])
}

/// `daemon.advertise_url` (ADR 0055): the reachable URL another Group member
/// redirects Clients' event streams and Live view channels to when this Group
/// member owns their Run or Session.
pub const ADVERTISE_URL: Setting = Setting {
    name: "daemon.advertise_url",
    description: "The URL Clients reach this Group member at, such as a per-pod Ingress or a VM address. When set, another Group member redirects a Client's event stream (`events.subscribe`) and Live view channel to this URL instead of forwarding them over the peer link. Unset by default, in which case those streams are forwarded over the peer link. Set in user configuration or an Operator policy, including under `[group_member.<name>]`.",
    kind: ValueKind::Text,
    default: unset,
    clearable: true,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `daemon.trusted_proxies` (ADR 0049): the proxies whose `X-Forwarded-*`
/// an Exposed Daemon behind them reads.
pub const TRUSTED_PROXIES: Setting = Setting {
    name: "daemon.trusted_proxies",
    description: "The proxies in front of `daemon run`, the foreground Daemon, whose `X-Forwarded-Host` and `X-Forwarded-Proto` it reads under `daemon.tls.upstream`: IP addresses and CIDR ranges such as `10.0.0.0/8`, matched on a Connection's peer address. From a listed proxy, `X-Forwarded-Proto: https` makes a WebSocket handshake's `Origin` one over `https`, and with it the name `X-Forwarded-Host` gives is one the Daemon answers to; each header's first value counts. From any other address both are ignored, and `Forwarded` and `X-Forwarded-For` are never read. Empty by default, and refused without `daemon.tls.upstream`. Set in user configuration or an Operator policy.",
    kind: ValueKind::Shape(&TRUSTED_PROXIES_SHAPE),
    default: none_listed,
    clearable: false,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `daemon.setup_token` (ADR 0049; ticket #668): Secret reference of the
/// one-time setup code a fresh Exposed Daemon accepts to complete setup.
pub const SETUP_TOKEN: Setting = Setting {
    name: "daemon.setup_token",
    description: "The Secret reference of the one-time setup code a fresh Exposed Daemon accepts through `daemon.setup` before taking any other request (ADR 0049). When unset, a fresh Exposed Daemon generates a 256-bit code and prints it once to its log. The code expires 24 hours after the Daemon starts. Set in user configuration or an Operator policy only.",
    kind: ValueKind::SecretReference,
    default: unset,
    clearable: true,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `daemon.program_tokens` (ADR 0049; ticket #669): program tokens declared in
/// configuration as Secret references.
pub const PROGRAM_TOKENS: Setting = Setting {
    name: "daemon.program_tokens",
    description: "Program tokens declared in configuration for an Exposed Daemon, each entry a Secret reference such as `env:GOODFETCH_PROGRAM_TOKEN` (ADR 0049). Raw token values are refused with `setting_invalid`. Each resolved token authenticates a program on the Exposed Daemon's protocol listeners once setup completes, never in a query string and never on other listeners; removing an entry revokes the token at the next configuration reload. Empty by default. Set in user configuration or an Operator policy only.",
    kind: ValueKind::List(&ValueKind::SecretReference),
    default: none_listed,
    clearable: false,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// An Exposed Daemon has not completed setup yet, or refused a setup code
/// (ADR 0049; ticket #668).
pub const SETUP_REQUIRED: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "setup_required",
    description: "This Exposed Daemon requires its one-time setup code before taking any other request, or refused the setup code submitted to `daemon.setup` (wrong, expired after 24 hours, or already completed) (ADR 0049).",
    group: ErrorGroup::Refused,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// Why a call failed with `setup_required`.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SetupRefusal {
    /// Setup has not completed yet; only `daemon.setup` is accepted.
    Pending,
    /// The setup code sent to `daemon.setup` does not match.
    CodeWrong,
    /// The setup code expired after 24 hours.
    CodeExpired,
    /// Setup was already completed; a setup code is one-time only.
    AlreadyCompleted,
}

/// What `setup_required` details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SetupRequiredDetails {
    /// Why the request was refused.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: SetupRefusal,
}

/// A run started or resumed on a draining foreground Daemon.
pub const DAEMON_DRAINING: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "daemon_draining",
    description: "The foreground Daemon is draining on `SIGTERM`: it takes no run and checkpoints every live run as resumable, then exits. Start or resume the run on the Daemon that replaces it.",
    group: ErrorGroup::Unavailable,
    retryable: true,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// What `daemon_draining` details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DaemonDrainingDetails {
    /// The Run ID of the run refused, when the call named one.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: Option<String>,
}

/// A `daemon.*` operation called on an engine that is no Daemon.
pub const NOT_A_DAEMON: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "not_a_daemon",
    description: "The call asks a Daemon about itself, and this engine is an Attached engine. Ask the Daemon of the major, found through its runtime file, or run `daemon status`.",
    group: ErrorGroup::Program,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// No Daemon a CLI command could reach (ADRs 0024 and 0069): nothing
/// answers where `GOODFETCH_URL` or the runtime file says it listens, it
/// closed the Connection before it answered `hello`, it went away while
/// the command connected, or its files cannot be read or its pick
/// started.
pub const DAEMON_UNREACHABLE: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "daemon_unreachable",
    description: "No Daemon could be reached, so nothing was called: nothing answers where `GOODFETCH_URL` or its runtime file says it listens, it closed the Connection before it answered `hello`, as one does for a wrong `GOODFETCH_TOKEN`, it went away while the command connected, or its files cannot be read or its major's pick cannot be started. The message says which, and the `fix` what to do.",
    group: ErrorGroup::Unavailable,
    retryable: true,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// What `daemon_unreachable` details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DaemonUnreachableDetails {
    /// What to do, such as starting the Daemon `GOODFETCH_URL` names or
    /// checking `GOODFETCH_TOKEN`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub fix: String,
}

/// The Client called `daemon.stop` but the serving lock is still held.
/// A retry could stop a replacement or rotate the tokens twice.
pub const DAEMON_STOP_UNCONFIRMED: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "daemon_stop_unconfirmed",
    description: "The Client called `daemon.stop`, but the serving lock is still held. The Daemon may still be stopping or a replacement may hold the lock. Check `daemon status` and follow the command's `fix`.",
    group: ErrorGroup::Unavailable,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// What `daemon_stop_unconfirmed` details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DaemonStopUnconfirmedDetails {
    /// What remains to do given the steps the command already took.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub fix: String,
}

/// What `not_a_daemon` details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NotADaemonDetails {
    /// The operation called.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub operation: String,
}

/// What `daemon.status` and `daemon.stop` take: nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DaemonParams {}

/// What `daemon.status` answers: the running Daemon's state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DaemonState {
    /// The Product the Daemon runs as.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub product: Product,
    /// Its Product version.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub product_version: ProductVersion,
    /// Its process ID.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub pid: u32,
    /// Where it listens.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub endpoint: DaemonEndpoint,
    /// How many Clients are connected, the caller included.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub clients: u32,
    /// How many of its Runs are live.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub live_runs: u32,
    /// Whether it never stops idle: `--keep-alive`, a held Schedule or an
    /// installed service.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub kept_alive: bool,
    /// Its `daemon.idle_timeout`, in milliseconds.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub idle_timeout: u64,
    /// Whether it has accounts (`accounts.enabled`, ADR 0149): its Accounts
    /// store is open. Without, its person is the OS user, on its own
    /// machine only, as with a Daemon that does not say.
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub accounts: bool,
    /// Its live heap: the bytes its own allocations hold now, as its
    /// executable's allocator counts them, without the pages that
    /// allocator keeps once they are freed; none where nothing counts
    /// them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub heap: Option<u64>,
    /// Where a Live view channel opens, the WebSocket's `host:port`; none
    /// where it accepts none, as with `live_view.enabled` off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub live_view: Option<SocketAddr>,
    /// Where the Daemon's HTTP JSON-RPC listener listens (`host:port`); none
    /// while `http_listener.enabled` is off (ADR 0027).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub http_listener: Option<SocketAddr>,
}

/// What `daemon.stop` answers, before the Daemon stops.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DaemonStopping {
    /// How many live Runs it stops, each resumable from its own state.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub live_runs: u32,
}

/// `daemon.status`.
pub const STATUS: Operation = Operation {
    name: "daemon.status",
    description: "Says what the Daemon runs as, where it listens, how many Clients and live Runs it has, when it stops idle, and its live heap.",
    class: OperationClass::Read,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<DaemonParams>,
    result: schema_of::<DaemonState>,
    events: &[],
    cancellable: false,
    input: None,
    bound: None,
    stability: Stability::Stable,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `daemon.stop`.
pub const STOP: Operation = Operation {
    name: "daemon.stop",
    description: "Stops the Daemon once it answered: its live Runs stop, each resumable from its own state, and its runtime file and socket are removed.",
    class: OperationClass::Effect,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<DaemonParams>,
    result: schema_of::<DaemonStopping>,
    events: &[],
    cancellable: false,
    input: None,
    bound: None,
    stability: Stability::Stable,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// Why a Daemon cannot take a new Run now, as its ops listener's
/// `/readyz` and `daemon health` check it (ADR 0050).
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Unready {
    /// It drains, taking no Run (ADR 0049).
    Draining,
    /// Its run state cannot be written.
    RunStateNotWritable,
    /// A browser its configuration uses is not installed.
    BrowsersMissing,
    /// Its Resource governor is at its last resort: memory stayed critical
    /// at the floor past `governor.last_resort_after` (ADR 0040).
    GovernorLastResort,
    /// The filesystem holding its run state, or the Goodfetch home's, is
    /// at the `critical` storage level, where a new Run's start is refused
    /// (ADR 0122).
    StorageCritical,
}

/// What `daemon.health` answers: what the ops listener's `/livez` and
/// `/readyz` check (ADR 0050). In a Daemon group, readiness ignores the
/// Lead Daemon's reachability.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DaemonHealth {
    /// Whether it is live: its runtime and its Runs' registry, which writes
    /// their run state, respond.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub live: bool,
    /// Whether it is ready: live, and able to take a new Run.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub ready: bool,
    /// Why it is not ready, when it is not; empty when it is.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub unready: Vec<Unready>,
}

/// `daemon.health`.
pub const HEALTH: Operation = Operation {
    name: "daemon.health",
    description: "Says whether the Daemon is live and ready to take a new Run, and why not: what its ops listener's `/livez` and `/readyz` answer with a status alone.",
    class: OperationClass::Read,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<DaemonParams>,
    result: schema_of::<DaemonHealth>,
    events: &[],
    cancellable: false,
    input: None,
    bound: None,
    stability: Stability::Stable,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// Which of the ops listener's probes `daemon health` answers.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum HealthProbe {
    /// `/livez`'s: whether the Daemon is live.
    Live,
    /// `/readyz`'s: whether it is ready to take a new Run.
    Ready,
}

/// What `daemon health --json` prints.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DaemonHealthOutput {
    /// The probe it answers.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub probe: HealthProbe,
    /// Its answer, which its exit code repeats: 0 when `true`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub healthy: bool,
    /// What the Daemon answered, or `None` when no Daemon of the major
    /// answered.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub daemon: Option<DaemonHealth>,
}

/// What `daemon start`, `restart`, `stop`, `status`, `install` and `run`
/// print under `--json` (spec #608): the Daemon of the executable's major
/// that runs once the command is done, each field `None` but `major` when
/// none runs, as after `daemon stop`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DaemonStatus {
    /// Its process ID.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub pid: Option<u32>,
    /// The executable's major, whose Daemon it is, such as `1` or `0.4`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub major: String,
    /// The Product it runs as.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub product: Option<Product>,
    /// Its Product version.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub version: Option<ProductVersion>,
    /// Where it listens: its socket's path, or `host:port`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub address: Option<String>,
    /// The per-user service `daemon install` registered for the major;
    /// absent when none is installed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub service: Option<InstalledService>,
}

/// The OS's service manager a Daemon is installed with (ADR 0024).
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ServiceManager {
    /// macOS's launchd, as a launch agent with socket activation.
    Launchd,
    /// Linux's systemd, as a user unit with socket activation.
    Systemd,
    /// Windows' Task Scheduler, as a logon task.
    TaskScheduler,
}

/// The per-user service of one major that `daemon install` registered,
/// recorded in `daemon-service.json` in the major's per-major folder (ADRs
/// 0024, 0031 and 0098): what starts the major's pick, from which versioned
/// copy, and the socket its service manager listens on for it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InstalledService {
    /// The service manager it is registered with.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub manager: ServiceManager,
    /// Its name there: a launch agent's label, a user unit's name without
    /// its suffix, or a logon task's path.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub name: String,
    /// The socket the service manager listens on and hands the Daemon it
    /// starts at the first connection, or `None` where the OS has no socket
    /// activation (Windows).
    #[schemars(with = "Option<String>", extend("arrived_in" = "0.1"))]
    pub socket: Option<PathBuf>,
    /// The versioned copy in the Browser cache that the service starts,
    /// which starts its major's pick.
    #[schemars(with = "String", extend("arrived_in" = "0.1"))]
    pub executable: PathBuf,
    /// The files that define it to the service manager.
    #[schemars(with = "Vec<String>", extend("arrived_in" = "0.1"))]
    pub files: Vec<PathBuf>,
}

/// What `daemon uninstall --json` prints.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DaemonUninstallOutput {
    /// The service it removed, or `None` when none was installed.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub removed: Option<InstalledService>,
}

/// What `daemon rotate-token --json` prints: when it replaced the
/// persistent token of the major's Daemon and the HTTP listener's token.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TokenRotated {
    /// When the tokens were replaced, in RFC 3339, UTC.
    #[serde(with = "crate::point_in_time")]
    #[schemars(with = "String", extend("format" = "date-time", "arrived_in" = "0.1"))]
    pub rotated_at: SystemTime,
}

/// What `daemon http-listener-token --json` prints: the token the
/// Daemon's HTTP listener takes, the one credential a command prints, on
/// stdout alone (spec #608).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HttpListenerToken {
    /// The token.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub token: DaemonToken,
}

/// What `daemon.setup` takes: the Exposed Daemon's one-time setup code.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DaemonSetupParams {
    /// The one-time setup code from `daemon.setup_token` or the Daemon's
    /// startup log.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub code: DaemonToken,
}

/// What `daemon.setup` answers once one-time setup completes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DaemonSetupResult {
    /// When setup completed, in RFC 3339, UTC.
    #[serde(with = "crate::point_in_time")]
    #[schemars(with = "String", extend("format" = "date-time", "arrived_in" = "0.1"))]
    pub completed_at: SystemTime,
}

/// `daemon.setup` (ADR 0049; ticket #668).
pub const SETUP: Operation = Operation {
    name: "daemon.setup",
    description: "Completes a fresh Exposed Daemon's one-time setup with its setup code (from `daemon.setup_token` or printed once at startup), lifting `setup_required` and recording `exposed_daemon_set_up` in the Audit log (ADR 0049).",
    class: OperationClass::Effect,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<DaemonSetupParams>,
    result: schema_of::<DaemonSetupResult>,
    events: &[],
    cancellable: false,
    input: None,
    bound: None,
    stability: Stability::Stable,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// Every entry this module defines.
pub const ENTRIES: Entries = Entries {
    defined_in: module_path!(),
    operations: &[STATUS, STOP, HEALTH, SETUP],
    events: &[],
    handler_requests: &[],
    error_codes: &[
        NOT_A_DAEMON,
        DAEMON_DRAINING,
        DAEMON_STOP_UNCONFIRMED,
        DAEMON_UNREACHABLE,
        SETUP_REQUIRED,
    ],
    plugin_kinds: &[],
    metrics: &[],
    settings: &[
        IDLE_TIMEOUT,
        ADDRESS,
        DRAIN_GRACE,
        TLS_CERT_FILE,
        TLS_KEY_FILE,
        TLS_UPSTREAM,
        TRUSTED_PROXIES,
        ADVERTISE_URL,
        SETUP_TOKEN,
        PROGRAM_TOKENS,
    ],
    hook_stages: &[],
    shared_type_values: &[],
};

#[cfg(test)]
mod tests;
