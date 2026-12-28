//! Daemon group backups, promotion, demotion and member re-reporting contracts
//! (ADRs 0055 and 0066, issue 246).
//!
//! A Group backup is a consistent snapshot of the Lead Daemon's control stores
//! (group authority with its private key wrapped by the shared Secret
//! provider's key-encryption key, Group members, certificates, revocations,
//! replicated read-mostly stores, Usage ledger, group Run index, Audit log,
//! saved identities and pending erasures), written atomically every 15 minutes
//! and on demand by `group.backup`. `group.promote` restores a Group backup on
//! another Group member once the former Lead Daemon is confirmed stopped,
//! waits for Group members to re-report before granting any Slice, and
//! requires a strict majority of the previous membership to record its lead
//! epoch before changing group membership. `group.demote` runs on a reachable
//! former Lead Daemon so it drops lead authority and becomes an ordinary Group
//! member.

use std::collections::BTreeMap;
use std::time::SystemTime;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{
    ControlStateSnapshot, ErasureTarget, LeadEpoch, PeerAuditEntry, StoredCertificate,
    StoredMember, StoredReplicatedStore, WireStoredLimit,
};
use crate::audit::ExportedAuditEntry;
use crate::catalog::{
    Authority, ErrorCodeDefinition, ErrorGroup, Operation, OperationClass, OperationKind, Product,
    ProtocolVersion, Reach, Setting, Stability, ValueKind, schema_of,
};
use crate::connection::ProductVersion;
use crate::point_in_time::PointInTime;
use crate::run::{LimitScope, RunIndexRow};

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// Current version of the `group-backup` registered format (ADR 0066).
pub const GROUP_BACKUP_VERSION: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// Peer-link method the Lead Daemon sends to each Group member when a covering
/// Group backup completes so the member can trim its retained slices, charges,
/// Audit events and saved-identity write-backs (ADR 0055).
pub const GROUP_BACKUP_ANNOUNCED: &str = "group.backup.announced";

/// Peer-link method a promoted Lead Daemon sends to each Group member with its
/// new lead epoch and peer address so the member re-reports its retained state.
pub const GROUP_PROMOTION_NOTIFY: &str = "group.promotion.notify";

/// Peer-link method a Group member sends to a promoted Lead Daemon to
/// re-report its retained slices, charges, journaled Usage, Audit events,
/// cached control-state snapshots, Run index rows and saved-identity
/// write-backs (ADR 0055).
pub const GROUP_MEMBER_RE_REPORT: &str = "group.member.re_report";

/// Peer-link method used to probe whether a Group member currently acts as
/// Lead Daemon and which Lead Daemon it recognizes (ADR 0055).
pub const GROUP_LEAD_INFO: &str = "group.lead.info";

fn none() -> serde_json::Value {
    serde_json::Value::Null
}

fn fifteen_minutes() -> serde_json::Value {
    serde_json::json!(15_u64 * 60 * 1000)
}

/// `group.backup.destination` (ADR 0055): where the Lead Daemon writes Group
/// backups, a local directory path or object-storage prefix (`s3://`, `gs://`,
/// `az://`).
pub const GROUP_BACKUP_DESTINATION: Setting = Setting {
    name: "group.backup.destination",
    description: "Where the Lead Daemon writes periodic and on-demand Group backups (ADR 0055): a local directory path or an object-storage URL (`s3://`, `gs://`, `az://`). Set in user configuration or an Operator policy only.",
    kind: ValueKind::Text,
    default: none,
    clearable: true,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `group.backup.interval` (ADR 0055): how often the Lead Daemon writes a
/// periodic Group backup; 15 minutes by default.
pub const GROUP_BACKUP_INTERVAL: Setting = Setting {
    name: "group.backup.interval",
    description: "How often the Lead Daemon writes a periodic Group backup (ADR 0055): 15 minutes by default. Set in user configuration or an Operator policy only.",
    kind: ValueKind::Duration,
    default: fifteen_minutes,
    clearable: false,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `group.promote` refused because the former Lead Daemon is not confirmed
/// stopped or still answers as Lead Daemon (ADR 0055).
pub const FORMER_LEAD_RUNNING: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "former_lead_running",
    description: "Promotion was refused because the former Lead Daemon is not confirmed stopped or is still answering as Lead Daemon: stop the former Lead Daemon (or run `group demote` on it while reachable), then retry `group promote --from-backup` with `--former-lead-stopped`.",
    group: ErrorGroup::Refused,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// A Slice request refused because the promoted Lead Daemon is still waiting
/// for Group members to re-report their retained Usage and state (ADR 0055).
pub const GROUP_RE_REPORTING: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "group_re_reporting",
    description: "The promoted Lead Daemon grants no Usage ledger Slice until Group members have re-reported their kept slices, charges, Audit events and write-backs: retry once re-reporting finishes.",
    group: ErrorGroup::Unavailable,
    retryable: true,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// A membership change (`group.join`, `group.revoke`, `group.leave`) refused
/// because a promoted Lead Daemon has not yet had a strict majority of the
/// previous membership record its lead epoch (ADR 0055).
pub const MEMBERSHIP_CHANGE_BLOCKED: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "membership_change_blocked",
    description: "A promoted Lead Daemon changes the group's membership only once a strict majority of the previous membership has durably recorded its lead epoch: wait until a majority of the previous Group members has reconnected.",
    group: ErrorGroup::Unavailable,
    retryable: true,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// `group.backup` operation (ADR 0055).
pub const GROUP_BACKUP: Operation = Operation {
    name: "group.backup",
    description: "Writes a consistent Group backup of the Lead Daemon's control stores to `destination` (or `group.backup.destination`), with the group's certificate authority key wrapped by the shared Secret provider's key-encryption key, and announces the covering backup to every Group member. A Daemon that is not a confirmed Lead Daemon fails with `not_lead_daemon` or `lead_unconfirmed`; a local-only key provider fails with `secret_provider_not_shared`.",
    class: OperationClass::Effect,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<GroupBackupParams>,
    result: schema_of::<GroupBackupTaken>,
    events: &[],
    cancellable: false,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `group.promote` operation (ADR 0055).
pub const GROUP_PROMOTE: Operation = Operation {
    name: "group.promote",
    description: "Promotes this Group member to Lead Daemon from the Group backup at `from_backup`, only once the former Lead Daemon is confirmed stopped (`former_lead_stopped` and unreachable or already demoted). Unwraps the group CA key through the shared Secret provider, restores the group's stores at a strictly higher lead epoch, appends a promotion record to the Audit log, asks Group members to re-report before granting any Slice, and blocks membership changes until a majority of the previous membership has recorded its lead epoch.",
    class: OperationClass::Effect,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<GroupPromoteParams>,
    result: schema_of::<GroupPromoted>,
    events: &[],
    cancellable: false,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `group.demote` operation (ADR 0055).
pub const GROUP_DEMOTE: Operation = Operation {
    name: "group.demote",
    description: "Demotes a reachable Lead Daemon into an ordinary Group member: drops its local CA authority, stops granting Slices and single-writer control actions, optionally records the replacement Lead Daemon's name, peer address and higher lead epoch, and switches to following the new Lead Daemon.",
    class: OperationClass::Effect,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<GroupDemoteParams>,
    result: schema_of::<GroupDemoted>,
    events: &[],
    cancellable: false,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// What `group.backup` takes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GroupBackupParams {
    /// Destination file path, local directory, or object-storage URL (`s3://`,
    /// `gs://`, `az://`); defaults to `group.backup.destination`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub destination: Option<String>,
}

/// What `group.backup` answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GroupBackupTaken {
    /// Unique identifier of this Group backup.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub backup_id: String,
    /// Path or object-storage URL where the Group backup was written.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub location: String,
    /// Lead epoch of the Lead Daemon that wrote this Group backup.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub lead_epoch: LeadEpoch,
    /// When the Group backup was taken, in RFC 3339, UTC.
    #[serde(with = "crate::point_in_time")]
    #[schemars(with = "PointInTime", extend("arrived_in" = "0.1"))]
    pub created_at: SystemTime,
    /// Size of the written Group backup file in bytes.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub size: u64,
    /// Lowercase hex SHA-256 of the written Group backup file.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub sha256: String,
    /// Audit log head sequence captured in this Group backup, if non-empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub audit_head_sequence: Option<u64>,
    /// Audit log head hash captured in this Group backup, if non-empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub audit_head_hash: Option<String>,
}

/// What `group.promote` takes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GroupPromoteParams {
    /// Path or object-storage URL (`s3://`, `gs://`, `az://`) of the Group
    /// backup to promote from.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub from_backup: String,
    /// Operator confirmation that the former Lead Daemon has been stopped (or
    /// demoted via `group demote`). Promotion refuses when false or when the
    /// former Lead Daemon still answers as Lead Daemon.
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub former_lead_stopped: bool,
    /// Hand confirmation when no strict majority of the previous membership
    /// can be reached (ADR 0055); warns that the former Lead Daemon must not
    /// restart with its lead configuration.
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub confirm: bool,
    /// On Kubernetes, whether the former Lead Daemon's pod was force-deleted
    /// because its node was unreachable; when set, the promoted pod waits one
    /// lease period (`group.kubernetes.lease_period`) before taking the new
    /// lead epoch (ADR 0055).
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub former_lead_force_deleted: bool,
}

/// What `group.promote` answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GroupPromoted {
    /// The newly promoted Lead Daemon's Group member name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub name: String,
    /// The new, strictly higher lead epoch taken by this Lead Daemon.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub lead_epoch: LeadEpoch,
    /// The `backup_id` of the Group backup that was restored.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub backup_id: String,
    /// Whether this Lead Daemon has confirmed its new lead epoch.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub confirmed: bool,
    /// Whether confirmation came from hand `--confirm` rather than a majority.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub confirmed_by_operator: bool,
    /// Whether all expected Group members have finished re-reporting so Slice
    /// grants are unblocked.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub re_reporting_complete: bool,
    /// Group members whose re-report has been applied.
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub re_reported_members: Vec<String>,
    /// Warning emitted when confirmed by hand without a majority (ADR 0055).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub warning: Option<String>,
}

/// What `group.demote` takes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GroupDemoteParams {
    /// Optional name of the replacement Lead Daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub new_lead_name: Option<String>,
    /// Optional peer address of the replacement Lead Daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub new_lead_address: Option<String>,
    /// Optional higher lead epoch to record durably on demotion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub lead_epoch: Option<LeadEpoch>,
}

/// What `group.demote` answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GroupDemoted {
    /// This Group member's name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub name: String,
    /// The highest lead epoch now recorded on this Group member.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub lead_epoch: LeadEpoch,
    /// Whether this Daemon was acting as Lead Daemon before `group.demote`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub was_lead: bool,
}

/// The group's certificate authority inside a Group backup, with its private
/// key wrapped by the shared Secret provider's key-encryption key (ADR 0055).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BackupAuthority {
    /// The certificate authority's common name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub name: String,
    /// The CA private key (PKCS #8 DER), wrapped under the shared Secret
    /// provider's key-encryption key with XChaCha20-Poly1305, in standard
    /// base64. Never stored in the clear.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub wrapped_key: String,
    /// The shared Secret reference (`run_state.key_reference`) whose value
    /// wrapped `wrapped_key`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub key_reference: String,
    /// The CA self-signed certificate, DER in standard base64.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub certificate: String,
    /// Number of revocation lists the CA has issued.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub lists_issued: u64,
}

impl std::fmt::Debug for BackupAuthority {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BackupAuthority")
            .field("name", &self.name)
            .field("wrapped_key", &"[REDACTED]")
            .field("key_reference", &self.key_reference)
            .field("certificate", &self.certificate)
            .field("lists_issued", &self.lists_issued)
            .finish()
    }
}

/// State of one Slice row in a Group backup's Usage ledger snapshot (ADR 0055).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BackupSliceState {
    /// Slice is currently held by a Run.
    Held,
    /// Slice was returned with its actual charged amount.
    Returned,
    /// Slice was reclaimed after its holder ended.
    Reclaimed,
    /// Slice is marked for review.
    Review,
}

impl BackupSliceState {
    /// SQLite and wire string form of this Slice state.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Held => "held",
            Self::Returned => "returned",
            Self::Reclaimed => "reclaimed",
            Self::Review => "review",
        }
    }

    /// Parses a stored Slice state string from SQLite.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "held" => Some(Self::Held),
            "returned" => Some(Self::Returned),
            "reclaimed" => Some(Self::Reclaimed),
            "review" => Some(Self::Review),
            _ => None,
        }
    }
}

/// One Slice row captured in a Group backup's Usage ledger snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BackupSlice {
    /// Slice identifier from the Usage ledger.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub slice_id: i64,
    /// Limit identifier this Slice was drawn against.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub limit_id: i64,
    /// Period start timestamp (RFC 3339 or empty for no period).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub period_start: String,
    /// Run identifier holding or charged for this Slice.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: String,
    /// Run epoch when the Slice was taken.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_epoch: u64,
    /// Run folder recorded with the Slice.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_folder: String,
    /// Slice size reserved.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub size: u64,
    /// Amount charged when returned or reclaimed, if settled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub charged: Option<u64>,
    /// Slice state (`held`, `returned`, `reclaimed`, `review`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub state: BackupSliceState,
    /// When the Slice was taken (RFC 3339).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub taken_at: String,
}

/// One Run-level Limit row captured in a Group backup's Usage ledger snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BackupRunLimit {
    /// Run identifier.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: String,
    /// Usage kind name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub usage_kind: String,
    /// Optional currency code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub currency: Option<String>,
    /// Run Limit amount.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub amount: u64,
}

/// One deduplicated journaled Usage record captured in a Group backup.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BackupReportedUsage {
    /// Run identifier whose journal recorded this Usage.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: String,
    /// Monotonic journal position within that Run, for idempotent
    /// deduplication across backup restore and re-reporting (ADR 0055).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub journal_position: u64,
    /// Limit identifier charged.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub limit_id: i64,
    /// Period start timestamp.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub period_start: String,
    /// Usage kind charged.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub usage_kind: String,
    /// Optional currency code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub currency: Option<String>,
    /// Amount charged.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub amount: u64,
    /// When the Usage was recorded (RFC 3339).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reported_at: String,
}

/// Snapshot of the Lead Daemon's Usage ledger inside a Group backup.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BackupUsageLedger {
    /// Standing and connection Limits (excluding machine-local redirect rows).
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub limits: Vec<WireStoredLimit>,
    /// Slices and charges recorded against those Limits.
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub slices: Vec<BackupSlice>,
    /// Run-level Limits recorded on start.
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_limits: Vec<BackupRunLimit>,
    /// Journaled Usage reports deduplicated by `(run_id, journal_position)`.
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reported_usage: Vec<BackupReportedUsage>,
}

/// Audit log chain head captured in a Group backup (ADR 0055).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BackupAuditHead {
    /// Highest Audit log sequence number included in the backup.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub sequence: u64,
    /// Lowercase hex SHA-256 chain hash at `sequence`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub hash: String,
    /// Timestamp of that entry, in RFC 3339, UTC.
    #[serde(with = "crate::point_in_time")]
    #[schemars(with = "PointInTime", extend("arrived_in" = "0.1"))]
    pub time: SystemTime,
}

/// One sealed Saved identity row carried in a Group backup (encrypted payload
/// stays wrapped by the shared Secret provider's KEK).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BackupSavedIdentity {
    /// Saved identity name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub name: String,
    /// Opaque JSON metadata + sealed bytes (base64) for lossless restore.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub sealed_record_base64: String,
}

impl std::fmt::Debug for BackupSavedIdentity {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BackupSavedIdentity")
            .field("name", &self.name)
            .field("sealed_record_base64", &"[REDACTED]")
            .finish()
    }
}

/// One pending erasure entry awaiting acknowledgement from a Group member.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BackupPendingErasure {
    /// Target Group member name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub member: String,
    /// Target Run or Saved identity to erase.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub target: ErasureTarget,
}

/// Per-member watermarks covered by a Group backup, announced to each Group
/// member so it knows which retained items it may safely drop (ADR 0055).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BackupMemberWatermark {
    /// Highest local Audit sequence from this member covered by the backup.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub audit_sequence: u64,
    /// Highest local ledger event sequence from this member covered by the backup.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub ledger_sequence: u64,
    /// Highest saved-identity write-back sequence from this member covered.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub writeback_sequence: u64,
}

/// A self-contained Group backup document, the schema of the registered
/// `group-backup` format (ADRs 0055 and 0066).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct GroupBackupDocument {
    /// Version of the `group-backup` format (`0.1`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub format_version: ProtocolVersion,
    /// Unique backup identifier.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub backup_id: String,
    /// When the Group backup was taken, in RFC 3339, UTC.
    #[serde(with = "crate::point_in_time")]
    #[schemars(with = "PointInTime", extend("arrived_in" = "0.1"))]
    pub created_at: SystemTime,
    /// Group member name of the Lead Daemon that wrote this backup.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub lead_name: String,
    /// Lead epoch at which this backup was taken.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub lead_epoch: LeadEpoch,
    /// Product of this Daemon group (`collie` or `foxhound`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub product: Product,
    /// Product version of the Lead Daemon that wrote this backup.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub product_version: ProductVersion,
    /// Group certificate authority with its private key wrapped by the shared
    /// Secret provider's KEK.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub authority: BackupAuthority,
    /// Every Group member in the group when the backup was taken.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub members: Vec<StoredMember>,
    /// Unexpired Group member certificates (active and revoked).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub certificates: Vec<StoredCertificate>,
    /// Latest certificate revocation list, DER in standard base64.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub revocations: String,
    /// Read-mostly replicated control-state snapshots with their versions.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub replicated_stores: Vec<StoredReplicatedStore>,
    /// Consistent snapshot of the Lead Daemon's Usage ledger.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub usage_ledger: BackupUsageLedger,
    /// Group Run index rows.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_index: Vec<RunIndexRow>,
    /// Audit log head at the time of the backup, if any entries exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub audit_head: Option<BackupAuditHead>,
    /// Chained Audit log entries captured in this backup.
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub audit_entries: Vec<ExportedAuditEntry>,
    /// Saved identities held by the Lead Daemon (still sealed).
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub saved_identities: Vec<BackupSavedIdentity>,
    /// Pending erasures awaiting acknowledgement from offline Group members.
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub pending_erasures: Vec<BackupPendingErasure>,
    /// Per-member watermarks covered by this backup.
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub member_watermarks: BTreeMap<String, BackupMemberWatermark>,
}

/// Announcement sent by the Lead Daemon to a Group member once a Group backup
/// covering its retained state has been durably written (ADR 0055).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PeerBackupAnnouncedParams {
    /// Peer protocol version.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub protocol_version: ProtocolVersion,
    /// Product of the Daemon group.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub product: Product,
    /// Product version.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub product_version: ProductVersion,
    /// Lead Daemon's lead epoch.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub lead_epoch: LeadEpoch,
    /// Identifier of the completed Group backup.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub backup_id: String,
    /// When the Group backup was taken, in RFC 3339, UTC.
    #[serde(with = "crate::point_in_time")]
    #[schemars(with = "PointInTime", extend("arrived_in" = "0.1"))]
    pub created_at: SystemTime,
    /// Watermark covered for the receiving Group member.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub watermark: BackupMemberWatermark,
}

/// Reply to `group.backup.announced`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PeerBackupAnnouncedResult {
    /// Settled peer protocol version.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub protocol_version: ProtocolVersion,
    /// Highest lead epoch recorded by the receiving Group member.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub lead_epoch: LeadEpoch,
    /// Whether the backup announcement was accepted and retained state trimmed.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub acknowledged: bool,
}

/// Notification sent by a newly promoted Lead Daemon to each Group member so
/// it switches its lead pointer, records the new lead epoch, and re-reports
/// its retained state (ADR 0055).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PeerPromotionNotifyParams {
    /// Peer protocol version.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub protocol_version: ProtocolVersion,
    /// Product of the Daemon group.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub product: Product,
    /// Product version.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub product_version: ProductVersion,
    /// The promoted Lead Daemon's new lead epoch.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub lead_epoch: LeadEpoch,
    /// The promoted Lead Daemon's Group member name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub new_lead_name: String,
    /// The promoted Lead Daemon's peer address.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub new_lead_address: String,
    /// Backup identifier restored by the promoted Lead Daemon.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub backup_id: String,
}

/// Reply to `group.promotion.notify`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PeerPromotionNotifyResult {
    /// Settled peer protocol version.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub protocol_version: ProtocolVersion,
    /// Highest lead epoch now durably recorded by this Group member.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub lead_epoch: LeadEpoch,
    /// Receiving Group member's name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub member: String,
    /// Whether this Group member accepted the promotion notification.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub accepted: bool,
}

/// A Slice retained by a Group member until a covering Group backup is
/// announced (ADR 0055).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RetainedSliceReport {
    /// Monotonic local sequence on the Group member.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub sequence: u64,
    /// Slice row details.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub slice: BackupSlice,
}

/// A Usage charge / Slice give-back retained by a Group member until a
/// covering Group backup is announced (ADR 0055).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RetainedChargeReport {
    /// Monotonic local sequence on the Group member.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub sequence: u64,
    /// Slice identifier settled.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub slice_id: i64,
    /// Amount charged against that Slice.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub charged: u64,
}

/// Journaled Usage reported by a Run on a Group member's or former Lead
/// Daemon's volume, deduplicated by `(run_id, journal_position)` (ADR 0055).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct JournaledUsageReport {
    /// Run identifier.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: String,
    /// Monotonic journal position within the Run.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub journal_position: u64,
    /// Usage kind (e.g. `requests`, `paid_fetch`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub usage_kind: String,
    /// Optional currency code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub currency: Option<String>,
    /// Usage amount recorded at `journal_position`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub amount: u64,
    /// Limit scopes this Run's Usage applies to.
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub scopes: Vec<LimitScope>,
    /// When the Usage was journaled (RFC 3339).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub recorded_at: String,
}

/// A saved-identity write-back retained by a Group member until a covering
/// Group backup is announced (ADR 0055).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SavedIdentityWritebackReport {
    /// Monotonic local sequence on the Group member.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub sequence: u64,
    /// Saved identity name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub name: String,
    /// Sealed saved-identity record (base64).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub sealed_record_base64: String,
}

impl std::fmt::Debug for SavedIdentityWritebackReport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SavedIdentityWritebackReport")
            .field("sequence", &self.sequence)
            .field("name", &self.name)
            .field("sealed_record_base64", &"[REDACTED]")
            .finish()
    }
}

/// Re-report sent by a Group member to a promoted Lead Daemon before Slice
/// grants resume (ADR 0055).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PeerMemberReReportParams {
    /// Peer protocol version.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub protocol_version: ProtocolVersion,
    /// Product of the Daemon group.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub product: Product,
    /// Product version.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub product_version: ProductVersion,
    /// Highest lead epoch recorded by the sending Group member.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub lead_epoch: LeadEpoch,
    /// Sending Group member's name (must match its mTLS certificate).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub member: String,
    /// Slices kept since the last covering Group backup.
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub slices: Vec<RetainedSliceReport>,
    /// Charges / give-backs kept since the last covering Group backup.
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub charges: Vec<RetainedChargeReport>,
    /// Journaled Usage from Runs on this member's volume.
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub journaled_usage: Vec<JournaledUsageReport>,
    /// Uncovered local Audit log entries.
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub audit_entries: Vec<PeerAuditEntry>,
    /// Cached read-mostly control-state snapshots so the promoted Lead Daemon
    /// recovers the newest version any Group member holds (ADR 0055).
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub control_state_snapshots: Vec<ControlStateSnapshot>,
    /// Local Run index rows owned by this Group member.
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_index_rows: Vec<RunIndexRow>,
    /// Retained saved-identity write-backs.
    #[serde(default)]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub writebacks: Vec<SavedIdentityWritebackReport>,
    /// True when pushing incremental saved-identity write-backs during normal
    /// operation rather than completing a full post-promotion re-report.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub writeback_only: bool,
}

/// Reply to `group.member.re_report`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PeerMemberReReportResult {
    /// Settled peer protocol version.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub protocol_version: ProtocolVersion,
    /// Promoted Lead Daemon's lead epoch.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub lead_epoch: LeadEpoch,
    /// Number of retained slices accepted.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub accepted_slices: u64,
    /// Number of retained charges accepted.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub accepted_charges: u64,
    /// Number of new (non-duplicate) journaled Usage reports applied.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub accepted_journaled_usage: u64,
    /// Number of new Audit log entries appended.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub accepted_audit_entries: u64,
    /// Number of saved-identity write-backs applied.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub accepted_writebacks: u64,
    /// Whether all expected Group members have now re-reported.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub re_reporting_complete: bool,
}

/// Request for `group.lead.info`, probing a Group member's lead role and
/// current Lead Daemon pointer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PeerLeadInfoParams {
    /// Peer protocol version.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub protocol_version: ProtocolVersion,
    /// Product of the Daemon group.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub product: Product,
    /// Product version.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub product_version: ProductVersion,
    /// Highest lead epoch recorded by the caller.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub lead_epoch: LeadEpoch,
}

/// Reply to `group.lead.info`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PeerLeadInfoResult {
    /// Settled peer protocol version.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub protocol_version: ProtocolVersion,
    /// Highest lead epoch recorded by the answering Group member.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub lead_epoch: LeadEpoch,
    /// Whether the answering Group member currently acts as Lead Daemon.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub is_lead: bool,
    /// The Lead Daemon name recognized by the answering Group member.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub lead_name: String,
    /// The Lead Daemon peer address recognized by the answering Group member.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub lead_address: String,
}
