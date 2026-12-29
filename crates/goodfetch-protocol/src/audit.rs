//! The Audit log (ADRs 0016, 0055 and 0067): one per-user, append-only
//! record of the security events of every run, in Goodfetch home outside
//! the per-major folders, and of the Usage ledger's format family (ADR
//! 0066). Each entry is chained to the one before it: its hash is
//! `SHA-256(previous hash ‖ RFC 8785 canonical JSON of the entry)`, the
//! first entry's previous hash being 32 zero bytes, and the chain's head is
//! also kept in a separate head file, so an edit, a deletion, a reordering
//! or a truncation shows. `audit.verify` answers whether the log is intact,
//! or the first sequence where it is not.
//!
//! `audit.export` answers every entry with its hash, which the CLI writes
//! as JSONL, one entry per line in sequence, and an engine whose
//! `audit.otlp` is on also sends each new entry to the OTLP collector
//! `otlp.logs_endpoint` names as an OpenTelemetry event. `audit.retention`
//! prunes the log from its beginning only: the entries older than it give
//! way to an anchor entry carrying the last pruned hash, from which the
//! rest still verifies, and a pruning record chained at the tail names
//! that anchor, so an anchor rewritten or moved shows too.
//!
//! The kinds of entry are the values of the shared type `audit_kind`, each
//! marked with the Product of the module that lists it, so that every area
//! registers its own; this module lists the security area's and the
//! Audit log's own.

use crate::point_in_time::PointInTime;
use std::time::SystemTime;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::catalog::{
    Authority, Entries, Operation, OperationClass, OperationKind, ProtocolVersion, Reach, Setting,
    SharedType, SharedTypeValue, Stability, ValueKind, schema_of,
};
use crate::connection::Surface;
use crate::run::RunId;
use crate::settings::SettingsLayer;

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// Who an entry's event was done by.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Actor {
    /// A person, by the name their account or OS user goes by.
    Person {
        /// Their name.
        #[schemars(extend("arrived_in" = "0.1"))]
        name: String,
    },
    /// A named token (area 12), by its name.
    NamedToken {
        /// Its name.
        #[schemars(extend("arrived_in" = "0.1"))]
        name: String,
    },
    /// A Client, by the surface its `hello` named.
    ClientSurface {
        /// Its surface.
        #[schemars(extend("arrived_in" = "0.1"))]
        surface: Surface,
    },
    /// The engine itself.
    Engine,
}

/// One entry of the Audit log, as its hash covers it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AuditEntry {
    /// Its place in the chain, from 1.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub sequence: u64,
    /// When it was recorded.
    #[serde(with = "crate::point_in_time")]
    #[schemars(with = "PointInTime", extend("arrived_in" = "0.1"))]
    pub time: SystemTime,
    /// Its kind, a value of the shared type `audit_kind`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub kind: String,
    /// Who did what it records.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub actor: Actor,
    /// The surface the actor acted through, such as `kennel` for a person
    /// in the Kennel; none for the engine's own events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub surface: Option<Surface>,
    /// The settings layer its event came from, such as an Operator policy
    /// that switched a control off; none where no layer applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub layer: Option<SettingsLayer>,
    /// The Run it happened in; none outside a Run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: Option<RunId>,
    /// What its kind records, such as a Secret reference and the domain it
    /// was sent to, never a secret's value.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub details: Value,
    /// Whether its hash chains it to the entry before it: `false` for an
    /// entry of a Run whose `security.audit_chain` was off, whose hash is
    /// `SHA-256` of 32 zero bytes and its own canonical JSON alone, and
    /// which `audit verify` steps over while it verifies the chain around
    /// it; left out when chained.
    #[serde(default = "chained", skip_serializing_if = "is_chained")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub chained: bool,
    /// The Group member whose event this entry records, in a Daemon group
    /// (ADR 0055); none on a single machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub group_member: Option<String>,
}

/// An entry's `chained` when left out.
const fn chained() -> bool {
    true
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's `skip_serializing_if` passes the field by reference"
)]
const fn is_chained(chained: &bool) -> bool {
    *chained
}

/// What `audit.verify` takes: nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AuditVerifyParams {}

/// What `audit.verify` answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AuditVerified {
    /// Whether every entry chains to the one before it and the head file
    /// agrees with the last one.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub intact: bool,
    /// How many entries the log holds.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub entries: u64,
    /// The first sequence that does not verify: an entry edited, missing
    /// or out of its place, or, past the last entry, a tail the head file
    /// says was there; none when intact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub first_broken: Option<u64>,
}

/// One entry of an exported Audit log, one line of its JSONL: the entry
/// and the hash that chains it to the line before it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExportedAuditEntry {
    /// The entry, as its hash covers it.
    #[serde(flatten)]
    pub entry: AuditEntry,
    /// `SHA-256(previous hash ‖ RFC 8785 canonical JSON of the entry)`, in
    /// lowercase hex; an anchor's is the last pruned entry's.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub hash: String,
}

/// What `audit.export` takes: nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AuditExportParams {}

/// What `audit.export` answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AuditExported {
    /// Every entry the log holds, in sequence, each with its hash: the
    /// anchor first when the log was pruned.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub entries: Vec<ExportedAuditEntry>,
}

/// `audit.export`.
pub const AUDIT_EXPORT: Operation = Operation {
    name: "audit.export",
    description: "Exports the user's Audit log: every entry in sequence, each with the hash that chains it to the one before it, the anchor first when `audit.retention` pruned its beginning. The CLI's `audit export` writes them as JSONL, one entry per line, which `audit verify --file` verifies off the machine.",
    class: OperationClass::Read,
    kind: OperationKind::Query,
    reach: Reach::AllSurfaces,
    params: schema_of::<AuditExportParams>,
    result: schema_of::<AuditExported>,
    events: &[],
    cancellable: false,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

fn none() -> Value {
    Value::Null
}

fn off() -> Value {
    Value::Bool(false)
}

/// `audit.refusals_per_minute`'s default.
pub const DEFAULT_REFUSALS_PER_MINUTE: u64 = 10;

fn ten() -> Value {
    Value::from(DEFAULT_REFUSALS_PER_MINUTE)
}

/// `audit.retention` (ADR 0016).
pub const AUDIT_RETENTION: Setting = Setting {
    name: "audit.retention",
    description: "How long the user's Audit log keeps an entry, in milliseconds, such as 15552000000 for the six months the EU AI Act asks of high-risk deployers. Unset, the default, nothing is ever pruned. Set, the engine prunes the entries older than it as it starts and then once a day, so an entry may stay up to a day longer, from the log's beginning only, leaving an anchor entry that carries the last pruned hash, from which `audit verify` checks the rest, and a pruning record at the tail. Set in user configuration or an Operator policy only.",
    kind: ValueKind::Duration,
    default: none,
    clearable: true,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `audit.otlp` (ADR 0016).
pub const AUDIT_OTLP: Setting = Setting {
    name: "audit.otlp",
    description: "Whether an engine process also sends each new Audit log entry, the hash with it, as an OpenTelemetry event to the OTLP/HTTP collector `otlp.logs_endpoint` names: off by default, and nothing is sent while `otlp.logs_endpoint` is unset. Read when the process starts; set in user configuration or an Operator policy only.",
    kind: ValueKind::Boolean,
    default: off,
    clearable: false,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `audit.refusals_per_minute` (#2324).
pub const AUDIT_REFUSALS_PER_MINUTE: Setting = Setting {
    name: "audit.refusals_per_minute",
    description: "How many of one listener's refusals the Audit log records in a minute, from its first: 10. Each refusal past them is still logged, and once the minute ends one `endpoint_refusals_folded` entry counts them, so a peer that retries a wrong token cannot make the engine write an entry per attempt. 0 records none but the counts. Set in user configuration or an Operator policy only.",
    kind: ValueKind::Count,
    default: ten,
    clearable: false,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `audit.verify`.
pub const AUDIT_VERIFY: Operation = Operation {
    name: "audit.verify",
    description: "Verifies the user's Audit log: every entry's hash chains it to the one before it, and the head file names the last one. Answers that it is intact, or the first sequence that does not verify, so an edited, deleted, reordered or truncated entry, a truncated tail included, shows.",
    class: OperationClass::Read,
    kind: OperationKind::Query,
    reach: Reach::AllSurfaces,
    params: schema_of::<AuditVerifyParams>,
    result: schema_of::<AuditVerified>,
    events: &[],
    cancellable: false,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// A kind of Audit log entry: a value of the shared type `audit_kind`.
const fn kind(name: &'static str, description: &'static str) -> SharedTypeValue {
    SharedTypeValue {
        shared_type: SharedType::AuditKind,
        name,
        description,
        arrived_in: ARRIVED_IN,
    }
}

/// A Secret reference resolved and used.
pub const SECRET_REFERENCE_USED: SharedTypeValue = kind(
    "secret_reference_used",
    "A Secret reference was resolved and used: its placeholder, its reference and the domain that received it, never its value.",
);

/// A security control switched off.
pub const SECURITY_SWITCH_TURNED_OFF: SharedTypeValue = kind(
    "security_switch_turned_off",
    "A security control was switched off for a run, once per run, with its setting and the layer that set it (ADR 0016).",
);

/// Private addresses allowed.
pub const PRIVATE_ADDRESSES_ALLOWED: SharedTypeValue = kind(
    "private_addresses_allowed",
    "A run allowed private addresses through `egress.private_ranges`, with the ranges it listed.",
);

/// A listener of the endpoint table (ADR 0067), by the name an
/// `endpoint_authentication_failed` entry and its log record give it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Listener {
    /// An Attached engine's stdio.
    Stdio,
    /// A Daemon's socket or named pipe.
    DaemonSocket,
    /// A Daemon's exposed address (`daemon.address`).
    ExposedDaemon,
    /// An Attached engine's private endpoint.
    PrivateEndpoint,
    /// A Daemon's WebSocket listener.
    DaemonWebsocket,
    /// A Daemon's Live view channels (ADR 0149).
    LiveView,
    /// The foreground Daemon's ops listener (ADR 0050).
    OpsListener,
    /// The Daemon's HTTP JSON-RPC listener (ADR 0027).
    HttpListener,
    /// The MCP server's Streamable HTTP listener (`mcp --http`, ADRs 0017 and 0070).
    McpHttp,
    /// A Session's egress relay.
    EgressRelay,
    /// A Session's upstream proxy relay.
    ProxyRelay,
    /// A Lent page's scoped WebSocket CDP listener (ADR 0089).
    LentPage,
    /// A Daemon group's mutual-TLS peer link (ADRs 0055 and 0067).
    PeerLink,
}

impl Listener {
    /// Every value, in declaration order.
    pub const ALL: [Self; 13] = [
        Self::Stdio,
        Self::DaemonSocket,
        Self::ExposedDaemon,
        Self::PrivateEndpoint,
        Self::DaemonWebsocket,
        Self::LiveView,
        Self::OpsListener,
        Self::HttpListener,
        Self::McpHttp,
        Self::EgressRelay,
        Self::ProxyRelay,
        Self::LentPage,
        Self::PeerLink,
    ];

    /// Its name on the wire.
    pub fn as_str(self) -> &'static str {
        crate::wire_name::of(&self)
    }
}

/// Why a listener refused an attempt, by its endpoint table's rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RefusalReason {
    /// A Connection's first message was no `hello`.
    HelloNotFirst,
    /// A Connection sent no complete `hello` within `timeout.hello`.
    HelloTimedOut,
    /// A Connection's line before its `hello` was accepted passed
    /// `network.max_hello_size`.
    HelloTooLarge,
    /// No token came.
    TokenMissing,
    /// The token is not the listener's.
    TokenWrong,
    /// The token has expired.
    TokenExpired,
    /// The request's `Host` names no address or `localhost`.
    HostForeign,
    /// The request carries an `Origin` the listener does not allow.
    OriginForeign,
    /// The request carries no `Origin` where one is required.
    OriginMissing,
    /// A Connection opened without TLS on a listener that serves TLS, such
    /// as an Exposed Daemon with its certificate files (ADR 0049).
    TlsRequired,
    /// A peer link presented a certificate signed by another group's
    /// certificate authority (ADRs 0055 and 0067).
    CertificateUnknownAuthority,
    /// A peer link presented a revoked Group member certificate (ADRs 0055
    /// and 0067).
    CertificateRevoked,
    /// A peer link presented an expired Group member certificate (ADRs 0055
    /// and 0067).
    CertificateExpired,
    /// A request reached an Exposed Daemon before its one-time setup code was
    /// used (ADRs 0049 and 0067).
    SetupRequired,
}

impl RefusalReason {
    /// Every value, in declaration order.
    pub const ALL: [Self; 14] = [
        Self::HelloNotFirst,
        Self::HelloTimedOut,
        Self::HelloTooLarge,
        Self::TokenMissing,
        Self::TokenWrong,
        Self::TokenExpired,
        Self::HostForeign,
        Self::OriginForeign,
        Self::OriginMissing,
        Self::TlsRequired,
        Self::CertificateUnknownAuthority,
        Self::CertificateRevoked,
        Self::CertificateExpired,
        Self::SetupRequired,
    ];

    /// Its name on the wire.
    pub fn as_str(self) -> &'static str {
        crate::wire_name::of(&self)
    }
}

/// The details of an `endpoint_authentication_failed` entry: which
/// listener refused, and why. They never hold a token.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EndpointRefusal {
    /// The listener that refused.
    pub listener: Listener,
    /// Why.
    pub reason: RefusalReason,
}

/// A listening endpoint refused a request.
pub const ENDPOINT_AUTHENTICATION_FAILED: SharedTypeValue = kind(
    "endpoint_authentication_failed",
    "A listening endpoint refused a request for a missing, wrong, expired or revoked token, a foreign `Host` or a foreign `Origin`, a Connection whose opening sent no `hello` first, in time or within its size limit, or one opened without TLS where the listener serves TLS. `audit.refusals_per_minute` bounds how many one listener records in a minute.",
);

/// The details of an `endpoint_refusals_folded` entry: which listener's
/// refusals the Audit log did not record one by one, and how many.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FoldedRefusals {
    /// The listener that refused.
    pub listener: Listener,
    /// How many refusals past `audit.refusals_per_minute` it counts.
    pub folded: u64,
}

/// A listener's refusals past the rate the Audit log records.
pub const ENDPOINT_REFUSALS_FOLDED: SharedTypeValue = kind(
    "endpoint_refusals_folded",
    "A listener refused more attempts in a minute than `audit.refusals_per_minute` records: the count of those not recorded one by one, each still logged.",
);

/// A raw CDP client attached.
pub const RAW_CDP_ATTACHED: SharedTypeValue = kind(
    "raw_cdp_attached",
    "A raw CDP client attached to a Session's browser.",
);

/// A Lent page attached.
pub const LENT_PAGE_ATTACHED: SharedTypeValue = kind(
    "lent_page_attached",
    "A page was lent to the program's own Playwright client (ADR 0089).",
);

/// A Lent page's raw CDP attach ended or was cut (ADRs 0003 and 0089).
pub const LENT_PAGE_ENDED: SharedTypeValue = kind(
    "lent_page_ended",
    "A Lent page's raw CDP attach ended or was cut (`lease_lost`, `lease_released`, `unconfirmed`, `closed`, `browser_close`, `client_disconnected`, or `page_closed`), recorded beside its attach in the Audit log (ADR 0003).",
);

/// A `stealth` Session's Fingerprint method chosen.
pub const FINGERPRINT_METHOD_CHOSEN: SharedTypeValue = kind(
    "fingerprint_method_chosen",
    "A `stealth` Session opened with a Fingerprint method: the Session, the method, whether it fell back to `basic` because no Goodfetch Chromium exists for the machine (ADR 0035), and whether `stealth.allow_runtime` let its pages turn on the browser's `Runtime` domain.",
);

/// A certificate pinned on first use.
pub const CERTIFICATE_PINNED: SharedTypeValue = kind(
    "certificate_pinned",
    "A host's certificate was pinned on first use under its domain's exception, with the SHA-256 of its public key (ADR 0042).",
);

/// A changed certificate accepted.
pub const CERTIFICATE_CHANGE_ACCEPTED: SharedTypeValue = kind(
    "certificate_change_accepted",
    "A person accepted a pinned host's changed certificate, with both hashes (ADR 0042).",
);

/// A pinned host forgotten.
pub const CERTIFICATE_PIN_FORGOTTEN: SharedTypeValue = kind(
    "certificate_pin_forgotten",
    "A person removed their pin of a host, and any change waiting for it, so its next connection under trust on first use pins again (ADR 0042).",
);

/// Any certificate accepted for a domain.
pub const CERTIFICATE_ANY_USED: SharedTypeValue = kind(
    "certificate_any_used",
    "A run reached a host whose domain accepts any certificate, `any` (ADR 0042).",
);

/// The certificate exceptions one run used.
pub const CERTIFICATE_EXCEPTIONS_USED: SharedTypeValue = kind(
    "certificate_exceptions_used",
    "The certificate exceptions a run used, once per run, by host and kind (ADR 0042).",
);

/// A Session exported.
pub const SESSION_EXPORTED: SharedTypeValue = kind(
    "session_exported",
    "A Session was exported to an encrypted bundle.",
);

/// A Session imported.
pub const SESSION_IMPORTED: SharedTypeValue = kind(
    "session_imported",
    "A Session was imported from an encrypted bundle.",
);

/// TLS terminated upstream of an Exposed Daemon.
pub const TLS_TERMINATED_UPSTREAM: SharedTypeValue = kind(
    "tls_terminated_upstream",
    "An Exposed Daemon started with `daemon.tls.upstream`, TLS terminated in front of it (ADR 0049).",
);

/// An Exposed Daemon set up.
pub const EXPOSED_DAEMON_SET_UP: SharedTypeValue = kind(
    "exposed_daemon_set_up",
    "An Exposed Daemon's setup completed through its one-time setup code (ADR 0049).",
);

/// A value that presses a site harder than its default.
pub const PRESSING_HARDER_VALUE_SET: SharedTypeValue = kind(
    "pressing_harder_value_set",
    "A run set a value that presses a site harder than its default, with the setting and its value (ADR 0086).",
);

/// A Run rolled back to a Checkpoint behind its run file.
pub const RUN_ROLLED_BACK: SharedTypeValue = kind(
    "run_rolled_back",
    "A resume asked to roll back the Run's run file on this machine to a Checkpoint behind it, or one this engine could not read, losing the work done since that Checkpoint: the positions of both, the run file's null when unread. It is written before the run file is replaced, and a replacement that then fails leaves that file as it was (ADR 0002).",
);

/// The anchor a pruning leaves.
pub const AUDIT_LOG_ANCHOR: SharedTypeValue = kind(
    "audit_log_anchor",
    "The first entry of a pruned Audit log, in place of the entries `audit.retention` pruned: the last pruned sequence, its hash, from which the rest chains, and the time and layer of the pruning that left it.",
);

/// A pruning of the Audit log's beginning.
pub const AUDIT_LOG_PRUNED: SharedTypeValue = kind(
    "audit_log_pruned",
    "`audit.retention` pruned the Audit log's beginning: the last pruned sequence and its hash, which the anchor carries, and the retention, with the layer that set it.",
);

/// A Human pause ended by a person's answer or by its page or browser
/// closing (ADR 0113).
pub const HUMAN_PAUSE_ENDED: SharedTypeValue = kind(
    "human_pause_ended",
    "A Human pause ended by a person's answer (Done, Hand back or Decline) or by its page or browser closing outside every Client (ADR 0113).",
);

/// A consent wall was accepted under an explicit `consent.domains` approval
/// or confirmed after a person answered a `consent.on_wall: ask` Human pause
/// (ADR 0048; tickets #2380, #4926).
pub const CONSENT_WALL_ACCEPTED: SharedTypeValue = kind(
    "consent_wall_accepted",
    "A consent wall was accepted under an explicit `consent.domains` approval, or confirmed by observed site state changes after a person answered a `consent.on_wall: ask` Human pause on the affected Page (ADR 0048), naming the domain and approval source.",
);

/// Extra Filter-list scriptlets from `filter_lists.extra` ran on a page
/// (ADR 0047; ticket #2377).
pub const FILTER_LIST_EXTRA_SCRIPTLETS: SharedTypeValue = kind(
    "filter_list_extra_scriptlets",
    "Extra Filter-list scriptlets from `filter_lists.extra` ran on a page, recorded under the configuration layer that set the list rather than as the engine's own acceptance (ADR 0047).",
);

/// A Group member was promoted to Lead Daemon from a Group backup, naming the
/// backup's Audit log head hash and time so any gap shows (ADRs 0016 and 0055).
pub const GROUP_LEAD_PROMOTED: SharedTypeValue = kind(
    "group_lead_promoted",
    "A Group member was promoted to Lead Daemon from a Group backup (ADR 0055), naming the backup's identifier, Audit log head hash and time, previous Lead Daemon, new Lead Daemon and lead epoch so any gap between the backup and promotion is visible.",
);

/// A Run switched off a costly per-page feature that is on by default
/// (ADR 0138), recorded once per run per key.
pub const FEATURE_SWITCHED_OFF: SharedTypeValue = kind(
    "feature_switched_off",
    "A run switched off a per-page feature that is on by default (`browser.block_classification`, or in Foxhound `provenance.log`, `dataset.records`, `fetch.block_classification`, `crawl.trap_links.avoid` or `fetch.http_from: transport`), once per run per key, with the key, its value, its built-in default and the layer that set it (ADR 0138): no page of the run does that feature's work.",
);

/// Every entry this module defines.
pub const ENTRIES: Entries = Entries {
    defined_in: module_path!(),
    operations: &[AUDIT_EXPORT, AUDIT_VERIFY],
    events: &[],
    handler_requests: &[],
    error_codes: &[],
    plugin_kinds: &[],
    metrics: &[],
    settings: &[AUDIT_RETENTION, AUDIT_OTLP, AUDIT_REFUSALS_PER_MINUTE],
    hook_stages: &[],
    shared_type_values: &[
        AUDIT_LOG_ANCHOR,
        AUDIT_LOG_PRUNED,
        SECRET_REFERENCE_USED,
        SECURITY_SWITCH_TURNED_OFF,
        PRIVATE_ADDRESSES_ALLOWED,
        ENDPOINT_AUTHENTICATION_FAILED,
        ENDPOINT_REFUSALS_FOLDED,
        RAW_CDP_ATTACHED,
        LENT_PAGE_ATTACHED,
        LENT_PAGE_ENDED,
        FINGERPRINT_METHOD_CHOSEN,
        CERTIFICATE_PINNED,
        CERTIFICATE_CHANGE_ACCEPTED,
        CERTIFICATE_PIN_FORGOTTEN,
        CERTIFICATE_ANY_USED,
        CERTIFICATE_EXCEPTIONS_USED,
        SESSION_EXPORTED,
        SESSION_IMPORTED,
        TLS_TERMINATED_UPSTREAM,
        EXPOSED_DAEMON_SET_UP,
        PRESSING_HARDER_VALUE_SET,
        RUN_ROLLED_BACK,
        HUMAN_PAUSE_ENDED,
        CONSENT_WALL_ACCEPTED,
        FILTER_LIST_EXTRA_SCRIPTLETS,
        GROUP_LEAD_PROMOTED,
        FEATURE_SWITCHED_OFF,
    ],
};
