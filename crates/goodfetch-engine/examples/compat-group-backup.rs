//! The `group-backup` format's writer for the Compatibility corpus (ADRs 0055
//! and 0066): writes a deterministic [`GroupBackupDocument`] covering every
//! schema property at ADR 0059's fixed test `Clock` start into the folder
//! given as its only argument as `group-backup.json`. `xtask compat write`
//! runs it.
#![expect(
    clippy::disallowed_methods,
    reason = "a synchronous corpus writer that writes a file (ADR 0066)"
)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use data_encoding::BASE64;
use goodfetch_engine::group::serialize_backup;
use goodfetch_protocol::audit::{Actor, AuditEntry, ExportedAuditEntry, SECRET_REFERENCE_USED};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{
    DaemonEndpoint, PrivateEndpoint, ProductVersion, StoppedBy, Surface,
};
use goodfetch_protocol::group::{
    BackupAuditHead, BackupAuthority, BackupMemberWatermark, BackupPendingErasure,
    BackupReportedUsage, BackupRunLimit, BackupSavedIdentity, BackupSlice, BackupSliceState,
    BackupUsageLedger, ErasureTarget, GROUP_BACKUP_VERSION, GroupBackupDocument, LeadEpoch,
    StoredCertificate, StoredMember, StoredReplicatedStore, WireStoredLimit,
};
use goodfetch_protocol::run::{
    Completeness, Lifecycle, LimitScope, Period, PeriodLength, Presence, ReachedLimit, Resource,
    RunId, RunIndexRow, RunInstance, RunKind, RunOwner, StopReason, Tags, Verdict,
};
use goodfetch_protocol::settings::SettingsLayer;
use serde_json::json;

/// ADR 0059's test `Clock` start.
const START: &str = "2026-01-05T09:00:00Z";

#[expect(
    clippy::too_many_lines,
    reason = "deterministic corpus fixture populating every GroupBackupDocument schema field"
)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let output = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .expect("invariant: xtask compat passes the output folder"),
    );
    let start_ts: jiff::Timestamp = START.parse()?;
    let start = SystemTime::from(start_ts);
    let later = start + Duration::from_secs(3600);

    let mut member_watermarks = BTreeMap::new();
    member_watermarks.insert(
        "worker-a".to_owned(),
        BackupMemberWatermark {
            audit_sequence: 4,
            ledger_sequence: 2,
            writeback_sequence: 1,
        },
    );

    let run_id = RunId::parse("run-0001")?;
    let entry_hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_owned();
    let tags = Tags::parse(vec!["env:test".to_owned()])?;

    let document = GroupBackupDocument {
        format_version: GROUP_BACKUP_VERSION,
        backup_id: "e1-1767603600000".to_owned(),
        created_at: start,
        lead_name: "lead".to_owned(),
        lead_epoch: LeadEpoch::new(1),
        product: Product::Collie,
        product_version: ProductVersion::parse("0.1.0").expect("valid ProductVersion"),
        authority: BackupAuthority {
            name: "goodfetch-group-ca".to_owned(),
            wrapped_key: BASE64.encode(b"0000000000000000"),
            key_reference: "vault:secret/data/goodfetch#group-kek".to_owned(),
            certificate: BASE64.encode(b"synthetic-ca-certificate-der"),
            lists_issued: 1,
        },
        members: vec![
            StoredMember {
                name: "lead".to_owned(),
                peer_address: "127.0.0.1:9443".to_owned(),
                joined_at: start,
            },
            StoredMember {
                name: "worker-a".to_owned(),
                peer_address: "127.0.0.1:9444".to_owned(),
                joined_at: start,
            },
        ],
        certificates: vec![StoredCertificate {
            serial: "01020304".to_owned(),
            name: "worker-a".to_owned(),
            expires_at: later,
            revoked_at: Some(later),
        }],
        revocations: BASE64.encode(b"synthetic-crl-der"),
        replicated_stores: vec![StoredReplicatedStore {
            store: "operator_policy".to_owned(),
            version: 1,
            content: Some("version = \"0.1\"\n".to_owned()),
        }],
        usage_ledger: BackupUsageLedger {
            limits: vec![WireStoredLimit {
                id: 1,
                scope: LimitScope {
                    kind: "daemon".to_owned(),
                    id: "0.1".to_owned(),
                },
                usage_kind: "requests".to_owned(),
                currency: Some("USD".to_owned()),
                period: Some("day".to_owned()),
                time_zone: Some("UTC".to_owned()),
                amount: 1000,
                must_understand: true,
                set_by: "person".to_owned(),
                managed_major: Some("0.1".to_owned()),
                set_at: START.to_owned(),
            }],
            slices: vec![BackupSlice {
                slice_id: 1,
                limit_id: 1,
                period_start: START.to_owned(),
                run_id: run_id.as_str().to_owned(),
                run_epoch: 1,
                run_folder: "/var/lib/goodfetch/runs/01JGF000000000000000000001".to_owned(),
                size: 50,
                charged: Some(12),
                state: BackupSliceState::Returned,
                taken_at: START.to_owned(),
            }],
            run_limits: vec![BackupRunLimit {
                run_id: run_id.as_str().to_owned(),
                usage_kind: "requests".to_owned(),
                currency: Some("USD".to_owned()),
                amount: 200,
            }],
            reported_usage: vec![BackupReportedUsage {
                run_id: run_id.as_str().to_owned(),
                journal_position: 3,
                limit_id: 1,
                period_start: START.to_owned(),
                usage_kind: "requests".to_owned(),
                currency: Some("USD".to_owned()),
                amount: 12,
                reported_at: START.to_owned(),
            }],
        },
        run_index: vec![
            RunIndexRow {
                run_id: run_id.clone(),
                location: "/var/lib/goodfetch/runs/01JGF000000000000000000001".to_owned(),
                kind: RunKind::Collie,
                needs: Product::Collie,
                tags: tags.clone(),
                lifecycle: Lifecycle::Finished,
                verdict: Some(Verdict::Verified),
                completeness: Some(Completeness::Complete),
                started_at: start,
                ended_at: Some(later),
                owner: Some(RunOwner::GroupMember("worker-a".to_owned())),
                presence: Presence::Present,
                progress_message: Some("done".to_owned()),
                stop_reason: Some(StopReason::Pause),
                replayed: false,
                run_instance: Some(RunInstance::parse("0123456789abcdef0123456789abcdef")?),
            },
            RunIndexRow {
                run_id: RunId::parse("run-0002")?,
                location: "/var/lib/goodfetch/runs/01JGF000000000000000000002".to_owned(),
                kind: RunKind::Collie,
                needs: Product::Collie,
                tags: tags.clone(),
                lifecycle: Lifecycle::Stopped,
                verdict: None,
                completeness: Some(Completeness::Incomplete),
                started_at: start,
                ended_at: Some(later),
                owner: Some(RunOwner::Daemon(DaemonEndpoint::Unix(PathBuf::from(
                    "/var/run/goodfetch/daemon.sock",
                )))),
                presence: Presence::Present,
                progress_message: Some("aborted".to_owned()),
                stop_reason: Some(StopReason::Abort {
                    by: StoppedBy::Person,
                    person: Some("operator".to_owned()),
                }),
                replayed: false,
                run_instance: None,
            },
            RunIndexRow {
                run_id: RunId::parse("run-0003")?,
                location: "/var/lib/goodfetch/runs/01JGF000000000000000000003".to_owned(),
                kind: RunKind::Collie,
                needs: Product::Collie,
                tags: tags.clone(),
                lifecycle: Lifecycle::Stopped,
                verdict: None,
                completeness: Some(Completeness::Incomplete),
                started_at: start,
                ended_at: Some(later),
                owner: Some(RunOwner::Daemon(DaemonEndpoint::Tcp(SocketAddr::from((
                    [127, 0, 0, 1],
                    7443,
                ))))),
                presence: Presence::Present,
                progress_message: Some("limit".to_owned()),
                stop_reason: Some(StopReason::Limit(Box::new(ReachedLimit {
                    scope: LimitScope {
                        kind: "daemon".to_owned(),
                        id: "0.1".to_owned(),
                    },
                    usage_kind: "paid_fetch".to_owned(),
                    currency: Some("USD".to_owned()),
                    period: Some(Period {
                        every: PeriodLength::Day,
                        time_zone: "UTC".to_owned(),
                    }),
                    resets_at: Some(later),
                }))),
                replayed: false,
                run_instance: None,
            },
            RunIndexRow {
                run_id: RunId::parse("run-0004")?,
                location: "/var/lib/goodfetch/runs/01JGF000000000000000000004".to_owned(),
                kind: RunKind::Collie,
                needs: Product::Collie,
                tags: tags.clone(),
                lifecycle: Lifecycle::Stopped,
                verdict: None,
                completeness: Some(Completeness::Incomplete),
                started_at: start,
                ended_at: Some(later),
                owner: Some(RunOwner::Attached(PrivateEndpoint {
                    address: DaemonEndpoint::Unix(PathBuf::from(
                        "/var/run/goodfetch/attached.sock",
                    )),
                    token_file: PathBuf::from("/var/run/goodfetch/attached.token"),
                })),
                presence: Presence::Present,
                progress_message: Some("storage".to_owned()),
                stop_reason: Some(StopReason::Resources {
                    resource: Resource::Storage,
                    folder: Some("/var/lib/goodfetch".to_owned()),
                }),
                replayed: false,
                run_instance: None,
            },
            RunIndexRow {
                run_id: RunId::parse("run-0005")?,
                location: "/var/lib/goodfetch/runs/01JGF000000000000000000005".to_owned(),
                kind: RunKind::Collie,
                needs: Product::Collie,
                tags,
                lifecycle: Lifecycle::Stopped,
                verdict: None,
                completeness: Some(Completeness::Incomplete),
                started_at: start,
                ended_at: Some(later),
                owner: Some(RunOwner::Attached(PrivateEndpoint {
                    address: DaemonEndpoint::Tcp(SocketAddr::from(([127, 0, 0, 1], 7444))),
                    token_file: PathBuf::from("/var/run/goodfetch/attached-tcp.token"),
                })),
                presence: Presence::Present,
                progress_message: Some("paused".to_owned()),
                stop_reason: Some(StopReason::Pause),
                replayed: false,
                run_instance: None,
            },
        ],
        audit_head: Some(BackupAuditHead {
            sequence: 3,
            hash: entry_hash.clone(),
            time: start,
        }),
        audit_entries: vec![
            ExportedAuditEntry {
                entry: AuditEntry {
                    sequence: 1,
                    time: start,
                    kind: SECRET_REFERENCE_USED.name.to_owned(),
                    actor: Actor::Engine,
                    surface: Some(Surface::Cli),
                    layer: Some(SettingsLayer::OperatorPolicy),
                    run_id: Some(run_id.clone()),
                    details: json!({ "placeholder": "run_state.key_reference" }),
                    chained: true,
                    group_member: Some("worker-a".to_owned()),
                },
                hash: entry_hash.clone(),
            },
            ExportedAuditEntry {
                entry: AuditEntry {
                    sequence: 2,
                    time: start,
                    kind: SECRET_REFERENCE_USED.name.to_owned(),
                    actor: Actor::Person {
                        name: "operator".to_owned(),
                    },
                    surface: Some(Surface::Cli),
                    layer: Some(SettingsLayer::OperatorPolicy),
                    run_id: Some(run_id.clone()),
                    details: json!({ "placeholder": "run_state.key_reference" }),
                    chained: false,
                    group_member: Some("worker-a".to_owned()),
                },
                hash: entry_hash.clone(),
            },
            ExportedAuditEntry {
                entry: AuditEntry {
                    sequence: 3,
                    time: start,
                    kind: SECRET_REFERENCE_USED.name.to_owned(),
                    actor: Actor::ClientSurface {
                        surface: Surface::Cli,
                    },
                    surface: Some(Surface::Cli),
                    layer: Some(SettingsLayer::OperatorPolicy),
                    run_id: Some(run_id.clone()),
                    details: json!({ "placeholder": "run_state.key_reference" }),
                    chained: true,
                    group_member: Some("worker-a".to_owned()),
                },
                hash: entry_hash,
            },
        ],
        saved_identities: vec![BackupSavedIdentity {
            name: "shop-account".to_owned(),
            sealed_record_base64: BASE64.encode(b"synthetic-sealed-identity"),
        }],
        pending_erasures: vec![
            BackupPendingErasure {
                member: "worker-a".to_owned(),
                target: ErasureTarget::Run {
                    run_id: run_id.clone(),
                },
            },
            BackupPendingErasure {
                member: "worker-a".to_owned(),
                target: ErasureTarget::SavedIdentity {
                    name: "shop-account".to_owned(),
                },
            },
        ],
        member_watermarks,
    };

    std::fs::write(
        output.join("group-backup.json"),
        serialize_backup(&document)?,
    )?;
    Ok(())
}
