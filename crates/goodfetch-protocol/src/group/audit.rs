//! Daemon group Audit log peer-link contracts (ADR 0055, issue 671):
//! Group members send their Audit log entries to the Lead Daemon over
//! mutual TLS (`group.audit.append`), each carrying its member-local
//! sequence number so retries never lose or duplicate an entry, and the
//! Lead Daemon appends each entry tagged with its member.

use std::time::SystemTime;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::LeadEpoch;
use crate::audit::Actor;
use crate::catalog::{Product, ProtocolVersion};
use crate::connection::{ProductVersion, Surface};
use crate::point_in_time::PointInTime;
use crate::run::RunId;
use crate::settings::SettingsLayer;

/// The method a Group member sends the Lead Daemon, on a peer link it opens
/// with its certificate, in place of [`super::HELLO`], to feed its Audit log
/// entries into the group's one Audit log (ADR 0055).
pub const GROUP_AUDIT_APPEND: &str = "group.audit.append";

/// One Audit log entry sent by a Group member to the Lead Daemon over the
/// peer link, carrying its member-local sequence for idempotent deduplication.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PeerAuditEntry {
    /// The entry's monotonic sequence in the sending Group member's local
    /// Audit log (from 1), used by the Lead Daemon to skip retried duplicates.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub member_sequence: u64,
    /// When the event was recorded on the Group member.
    #[serde(with = "crate::point_in_time")]
    #[schemars(with = "PointInTime", extend("arrived_in" = "0.1"))]
    pub time: SystemTime,
    /// Its kind, a value of the shared type `audit_kind`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub kind: String,
    /// Who did what it records.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub actor: Actor,
    /// The surface the actor acted through, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub surface: Option<Surface>,
    /// The settings layer the event came from, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub layer: Option<SettingsLayer>,
    /// The Run it happened in, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub run_id: Option<RunId>,
    /// What its kind records, never a secret's value.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub details: Value,
    /// Whether the entry is chained in the Audit log (`false` when
    /// `security.audit_chain` was off for its Run).
    #[serde(default = "default_chained", skip_serializing_if = "is_chained")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub chained: bool,
}

const fn default_chained() -> bool {
    true
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's `skip_serializing_if` passes the field by reference"
)]
const fn is_chained(chained: &bool) -> bool {
    *chained
}

/// What a Group member sends the Lead Daemon to append Audit log entries to
/// the group's one Audit log (`group.audit.append`, ADR 0055).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PeerAuditAppendParams {
    /// The peer protocol version the Group member speaks.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub protocol_version: ProtocolVersion,
    /// The Product it runs, which must be the group's.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub product: Product,
    /// Its Product version.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub product_version: ProductVersion,
    /// The highest lead epoch it has recorded.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub lead_epoch: LeadEpoch,
    /// Its Group member name, which the certificate it presents must name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub member: String,
    /// The entries to append, in ascending `member_sequence` order.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub entries: Vec<PeerAuditEntry>,
}

/// What the Lead Daemon answers to a `group.audit.append` it accepts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PeerAuditAppendResult {
    /// The peer protocol version both speak: the lower of the two.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub protocol_version: ProtocolVersion,
    /// The highest lead epoch the Lead Daemon has recorded.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub lead_epoch: LeadEpoch,
    /// How many new entries were appended (excluding already-recorded duplicates).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub appended: u64,
    /// The highest `member_sequence` now durably recorded at the Lead Daemon
    /// for the sending Group member.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub highest_member_sequence: u64,
}
