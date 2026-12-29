//! Group backup snapshotting, promotion/demotion transitions, lead switching,
//! and retained member state persistence in `group-store.sqlite` (ADR 0055).

use std::collections::{BTreeMap, BTreeSet};

use data_encoding::BASE64;
use goodfetch_protocol::group::{
    BackupMemberWatermark, BackupPendingErasure, BackupSlice, LeadEpoch, LeadEpochStaleDetails,
    RetainedChargeReport, RetainedSliceReport, SavedIdentityWritebackReport, StoredCertificate,
    StoredMember, StoredReplicatedStore,
};
use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension as _, params};
use rustls::pki_types::CertificateRevocationListDer;

use super::{insert_member, kept_authority, kept_identity, stored};
use crate::StoredTime;
use crate::group::KeptAuthority;
use crate::group::identity::KeptIdentity;
use crate::user_store::{UserStore, UserStoreError};

/// Consistent read of the Lead Daemon's group store for a Group backup
/// (ADR 0055).
pub(crate) struct GroupStoreBackupSnapshot {
    pub(crate) authority: KeptAuthority,
    pub(crate) identity: KeptIdentity,
    pub(crate) members: Vec<StoredMember>,
    pub(crate) certificates: Vec<StoredCertificate>,
    pub(crate) replicated_stores: Vec<StoredReplicatedStore>,
    pub(crate) pending_erasures: Vec<BackupPendingErasure>,
    pub(crate) member_watermarks: BTreeMap<String, BackupMemberWatermark>,
}

/// Reads the Lead Daemon's group store in one consistent transaction for a
/// Group backup, returning `None` if this Daemon does not hold the group
/// authority.
pub(crate) async fn snapshot_for_backup(
    store: &UserStore,
) -> Result<Option<GroupStoreBackupSnapshot>, UserStoreError> {
    store
        .read(None, |connection| {
            let (Some(authority), Some(identity)) =
                (kept_authority(connection)?, kept_identity(connection)?)
            else {
                return Ok(None);
            };
            let members = connection
                .prepare_cached("SELECT name, peer_address, joined_at FROM members ORDER BY name")?
                .query_map([], |row| {
                    let StoredTime(joined_at) = row.get(2)?;
                    Ok(StoredMember {
                        name: row.get(0)?,
                        peer_address: row.get(1)?,
                        joined_at,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let certificates = connection
                .prepare_cached(
                    "SELECT serial, name, expires_at, revoked_at FROM certificates ORDER BY serial",
                )?
                .query_map([], |row| {
                    let StoredTime(expires_at) = row.get(2)?;
                    let revoked_at: Option<StoredTime> = row.get(3)?;
                    Ok(StoredCertificate {
                        serial: row.get(0)?,
                        name: row.get(1)?,
                        expires_at,
                        revoked_at: revoked_at.map(|StoredTime(t)| t),
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let replicated_stores = connection
                .prepare_cached(
                    "SELECT store, version, content FROM replicated_stores ORDER BY store",
                )?
                .query_map([], |row| {
                    let version = u64::try_from(row.get::<_, i64>(1)?).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(1, Type::Integer, Box::new(error))
                    })?;
                    Ok(StoredReplicatedStore {
                        store: row.get(0)?,
                        version,
                        content: row.get(2)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let pending_erasures = connection
                .prepare_cached(
                    "SELECT member, target FROM pending_erasures ORDER BY member, target",
                )?
                .query_map([], |row| {
                    let member: String = row.get(0)?;
                    let raw: String = row.get(1)?;
                    let target = serde_json::from_str(&raw).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(1, Type::Text, Box::new(error))
                    })?;
                    Ok(BackupPendingErasure { member, target })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut member_watermarks = BTreeMap::new();
            let mut wm_stmt = connection.prepare_cached(
                "SELECT member, audit_sequence, ledger_sequence, writeback_sequence
                 FROM member_watermarks ORDER BY member",
            )?;
            let wm_rows = wm_stmt.query_map([], |row| {
                let member: String = row.get(0)?;
                let audit_sequence = u64::try_from(row.get::<_, i64>(1)?).unwrap_or(0);
                let ledger_sequence = u64::try_from(row.get::<_, i64>(2)?).unwrap_or(0);
                let writeback_sequence = u64::try_from(row.get::<_, i64>(3)?).unwrap_or(0);
                Ok((
                    member,
                    BackupMemberWatermark {
                        audit_sequence,
                        ledger_sequence,
                        writeback_sequence,
                    },
                ))
            })?;
            for entry in wm_rows {
                let (member, wm) = entry?;
                member_watermarks.insert(member, wm);
            }
            Ok(Some(GroupStoreBackupSnapshot {
                authority,
                identity,
                members,
                certificates,
                replicated_stores,
                pending_erasures,
                member_watermarks,
            }))
        })
        .await
}

/// Durable post-promotion recovery progress persisted in `group-store.sqlite`
/// so restarting a promoted Lead Daemon (`peering::resume`) retains its
/// pending control-state recovery, previous-membership epoch confirmation, and
/// Slice re-reporting gates (ADR 0055).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PromotionRecovery {
    pub(crate) lead_epoch: LeadEpoch,
    pub(crate) backup_epoch: LeadEpoch,
    pub(crate) backup_id: String,
    pub(crate) previous_members: BTreeSet<String>,
    pub(crate) recovered_from: BTreeSet<String>,
    pub(crate) previous_recorded: BTreeSet<String>,
    pub(crate) expected_re_report: BTreeSet<String>,
    pub(crate) reported_re_report: BTreeSet<String>,
}

impl PromotionRecovery {
    /// Whether a strict majority of `previous_members` has already re-reported
    /// control-state snapshots.
    pub(crate) fn is_control_recovered(&self) -> bool {
        self.previous_members.is_empty()
            || self.recovered_from.len().saturating_mul(2) > self.previous_members.len()
    }
}

/// Parameters for restoring a Group member's store into a promoted Lead Daemon
/// from a Group backup (ADR 0055).
pub(crate) struct PromotionRestore {
    pub(crate) authority: KeptAuthority,
    pub(crate) new_epoch: LeadEpoch,
    pub(crate) backup_epoch: LeadEpoch,
    pub(crate) backup_id: String,
    pub(crate) previous_lead_name: String,
    pub(crate) revocations: CertificateRevocationListDer<'static>,
    pub(crate) members: Vec<StoredMember>,
    pub(crate) certificates: Vec<StoredCertificate>,
    pub(crate) replicated_stores: Vec<StoredReplicatedStore>,
    pub(crate) pending_erasures: Vec<BackupPendingErasure>,
}

fn encode_string_set(set: &BTreeSet<String>) -> rusqlite::Result<String> {
    serde_json::to_string(set)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

fn decode_string_set(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<BTreeSet<String>> {
    let raw: String = row.get(column)?;
    serde_json::from_str(&raw).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(column, Type::Text, Box::new(error))
    })
}

fn write_promotion_recovery(
    connection: &Connection,
    recovery: &PromotionRecovery,
) -> rusqlite::Result<()> {
    connection
        .prepare_cached(
            "INSERT INTO promotion_recovery (
                 only, lead_epoch, backup_epoch, backup_id,
                 previous_members, recovered_from, previous_recorded,
                 expected_re_report, reported_re_report
             )
             VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT (only) DO UPDATE SET
                 lead_epoch = excluded.lead_epoch,
                 backup_epoch = excluded.backup_epoch,
                 backup_id = excluded.backup_id,
                 previous_members = excluded.previous_members,
                 recovered_from = excluded.recovered_from,
                 previous_recorded = excluded.previous_recorded,
                 expected_re_report = excluded.expected_re_report,
                 reported_re_report = excluded.reported_re_report",
        )?
        .execute(params![
            stored(recovery.lead_epoch.get())?,
            stored(recovery.backup_epoch.get())?,
            recovery.backup_id,
            encode_string_set(&recovery.previous_members)?,
            encode_string_set(&recovery.recovered_from)?,
            encode_string_set(&recovery.previous_recorded)?,
            encode_string_set(&recovery.expected_re_report)?,
            encode_string_set(&recovery.reported_re_report)?,
        ])?;
    Ok(())
}

/// Loads persisted post-promotion recovery state from `group-store.sqlite`, if
/// any promotion recovery is still pending.
pub(crate) async fn load_promotion_recovery(
    store: &UserStore,
) -> Result<Option<PromotionRecovery>, UserStoreError> {
    store
        .read(None, |connection| {
            connection
                .prepare_cached(
                    "SELECT lead_epoch, backup_epoch, backup_id,
                            previous_members, recovered_from, previous_recorded,
                            expected_re_report, reported_re_report
                     FROM promotion_recovery WHERE only = 1",
                )?
                .query_row([], |row| {
                    let lead_epoch = u64::try_from(row.get::<_, i64>(0)?).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(0, Type::Integer, Box::new(error))
                    })?;
                    let backup_epoch = u64::try_from(row.get::<_, i64>(1)?).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(1, Type::Integer, Box::new(error))
                    })?;
                    Ok(PromotionRecovery {
                        lead_epoch: LeadEpoch::new(lead_epoch),
                        backup_epoch: LeadEpoch::new(backup_epoch),
                        backup_id: row.get(2)?,
                        previous_members: decode_string_set(row, 3)?,
                        recovered_from: decode_string_set(row, 4)?,
                        previous_recorded: decode_string_set(row, 5)?,
                        expected_re_report: decode_string_set(row, 6)?,
                        reported_re_report: decode_string_set(row, 7)?,
                    })
                })
                .optional()
        })
        .await
}

/// The identity this Daemon keeps in its group together with both the highest
/// lead epoch it recorded and the epoch its current `lead_name` was bound at
/// (`(identity, highest, bound)`). When `identity.is_lead()` and
/// `highest > bound`, this Lead Daemon was fenced before restart (ADR 0055).
///
/// # Errors
///
/// The store's, or a row this version cannot read.
pub(crate) async fn identity_with_epochs(
    store: &UserStore,
) -> Result<Option<(KeptIdentity, LeadEpoch, LeadEpoch)>, UserStoreError> {
    store
        .read(None, |connection| {
            let Some(identity) = kept_identity(connection)? else {
                return Ok(None);
            };
            let row: Option<(i64, i64)> = connection
                .prepare_cached("SELECT highest, bound FROM lead_epoch")?
                .query_row([], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional()?;
            row.map(|(highest, bound)| {
                let highest = u64::try_from(highest).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(0, Type::Integer, Box::new(error))
                })?;
                let bound = u64::try_from(bound).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(1, Type::Integer, Box::new(error))
                })?;
                Ok((identity, LeadEpoch::new(highest), LeadEpoch::new(bound)))
            })
            .transpose()
        })
        .await
}

/// Persistence action for the `promotion_recovery` table inside one atomic
/// group-store write transaction (ADR 0055).
#[derive(Clone, Debug)]
pub(crate) enum RecoveryPersistAction {
    /// Leave `promotion_recovery` untouched.
    NoChange,
    /// Upsert `promotion_recovery` with updated progress.
    Save(PromotionRecovery),
    /// Delete the `promotion_recovery` row once all gates have completed.
    Clear,
}

/// Atomically promotes earlier-epoch `replicated_stores` rows (when
/// `promote_stores_to` is `Some`) and updates or clears `promotion_recovery`
/// in one SQLite write transaction (ADR 0055).
pub(crate) async fn commit_promotion_recovery_step(
    store: &UserStore,
    promote_stores_to: Option<LeadEpoch>,
    action: RecoveryPersistAction,
) -> Result<(), UserStoreError> {
    store
        .write(move |connection| {
            if let Some(lead_epoch) = promote_stores_to {
                connection
                    .prepare_cached(
                        "UPDATE replicated_stores SET lead_epoch = ?1 WHERE lead_epoch < ?1",
                    )?
                    .execute([stored(lead_epoch.get())?])?;
            }
            match action {
                RecoveryPersistAction::NoChange => {}
                RecoveryPersistAction::Save(recovery) => {
                    write_promotion_recovery(connection, &recovery)?;
                }
                RecoveryPersistAction::Clear => {
                    connection
                        .prepare_cached("DELETE FROM promotion_recovery")?
                        .execute([])?;
                }
            }
            Ok(())
        })
        .await
}

/// Promotes this Group member's group store to Lead Daemon at
/// `restore.new_epoch`, installing the unwrapped group authority, members,
/// certificates, revocations, replicated stores (keeping any newer cached
/// version already held locally), and pending erasures in one transaction.
pub(crate) async fn restore_from_promotion(
    store: &UserStore,
    restore: PromotionRestore,
) -> Result<KeptIdentity, UserStoreError> {
    store
        .write(move |connection| {
            let mut identity = kept_identity(connection)?.ok_or_else(|| {
                rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(
                    "this Daemon is not in a group",
                )))
            })?;
            identity.lead_name.clone_from(&identity.name);
            identity.lead_address.clone_from(&identity.peer_address);
            connection
                .prepare_cached("DELETE FROM authority")?
                .execute([])?;
            connection
                .prepare_cached(
                    "INSERT INTO authority (only, name, key, certificate, lists_issued)
                     VALUES (1, ?1, ?2, ?3, ?4)",
                )?
                .execute(params![
                    restore.authority.name,
                    BASE64.encode(restore.authority.key.secret_pkcs8_der()),
                    BASE64.encode(&restore.authority.certificate),
                    stored(restore.authority.lists_issued)?,
                ])?;
            connection
                .prepare_cached(
                    "UPDATE identity SET lead_name = ?1, lead_address = ?2, revocations = ?3",
                )?
                .execute(params![
                    identity.lead_name,
                    identity.lead_address,
                    BASE64.encode(&restore.revocations),
                ])?;
            connection
                .prepare_cached(
                    "INSERT INTO lead_epoch (only, highest, bound) VALUES (1, ?1, ?1)
                     ON CONFLICT (only) DO UPDATE SET
                         highest = MAX(lead_epoch.highest, excluded.highest),
                         bound = MAX(lead_epoch.bound, excluded.bound)",
                )?
                .execute([stored(restore.new_epoch.get())?])?;
            write_promotion_tables(connection, &restore)?;
            write_initial_promotion_recovery(connection, &identity.name, &restore)?;
            identity.revocations = restore.revocations;
            Ok(identity)
        })
        .await
}

fn write_promotion_tables(
    connection: &Connection,
    restore: &PromotionRestore,
) -> rusqlite::Result<()> {
    connection
        .prepare_cached("DELETE FROM members")?
        .execute([])?;
    for member in &restore.members {
        insert_member(
            connection,
            &member.name,
            &member.peer_address,
            member.joined_at,
        )?;
    }
    connection
        .prepare_cached("DELETE FROM certificates")?
        .execute([])?;
    let mut ins_cert = connection.prepare_cached(
        "INSERT INTO certificates (serial, name, expires_at, revoked_at)
         VALUES (?1, ?2, ?3, ?4)",
    )?;
    for cert in &restore.certificates {
        ins_cert.execute(params![
            cert.serial,
            cert.name,
            StoredTime(cert.expires_at),
            cert.revoked_at.map(StoredTime),
        ])?;
    }
    // Merge replicated stores monotonically at `backup_epoch` so any newer
    // `(lead_epoch, version)` this Group member already cached is preserved
    // (ADR 0055).
    let backup_epoch_stored = stored(restore.backup_epoch.get())?;
    let mut upsert_rep = connection.prepare_cached(
        "INSERT INTO replicated_stores (store, lead_epoch, version, content)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(store) DO UPDATE SET
             lead_epoch = excluded.lead_epoch,
             version = excluded.version,
             content = excluded.content
         WHERE excluded.lead_epoch > replicated_stores.lead_epoch
            OR (excluded.lead_epoch = replicated_stores.lead_epoch
                AND excluded.version > replicated_stores.version)",
    )?;
    for rep in &restore.replicated_stores {
        upsert_rep.execute(params![
            rep.store,
            backup_epoch_stored,
            stored(rep.version)?,
            rep.content,
        ])?;
    }
    connection
        .prepare_cached("DELETE FROM pending_erasures")?
        .execute([])?;
    let mut ins_erasure = connection.prepare_cached(
        "INSERT OR IGNORE INTO pending_erasures (member, target) VALUES (?1, ?2)",
    )?;
    for item in &restore.pending_erasures {
        let raw = serde_json::to_string(&item.target)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        ins_erasure.execute(params![item.member, raw])?;
    }
    Ok(())
}

fn write_initial_promotion_recovery(
    connection: &Connection,
    self_name: &str,
    restore: &PromotionRestore,
) -> rusqlite::Result<()> {
    let mut previous_members: BTreeSet<String> =
        restore.members.iter().map(|m| m.name.clone()).collect();
    previous_members.insert(self_name.to_owned());
    let expected_re_report: BTreeSet<String> = restore
        .members
        .iter()
        .filter(|m| m.name != self_name && m.name != restore.previous_lead_name)
        .map(|m| m.name.clone())
        .collect();
    if previous_members.len() > 1 || !expected_re_report.is_empty() {
        let mut self_set = BTreeSet::new();
        self_set.insert(self_name.to_owned());
        let recovery = PromotionRecovery {
            lead_epoch: restore.new_epoch,
            backup_epoch: restore.backup_epoch,
            backup_id: restore.backup_id.clone(),
            previous_members,
            recovered_from: self_set.clone(),
            previous_recorded: self_set,
            expected_re_report,
            reported_re_report: BTreeSet::new(),
        };
        write_promotion_recovery(connection, &recovery)?;
    } else {
        connection
            .prepare_cached("DELETE FROM promotion_recovery")?
            .execute([])?;
        connection
            .prepare_cached("UPDATE replicated_stores SET lead_epoch = ?1 WHERE lead_epoch < ?1")?
            .execute([stored(restore.new_epoch.get())?])?;
    }
    Ok(())
}

/// Demotes a Lead Daemon into an ordinary Group member: drops its CA
/// authority, join tokens, member roster, certificates and pending erasures,
/// raises `lead_epoch` if `new_epoch` is supplied, and updates `lead_name` /
/// `lead_address` (setting a sentinel non-self lead name when the replacement
/// is not yet known so `is_lead()` immediately becomes `false`).
pub(crate) async fn demote_to_member(
    store: &UserStore,
    new_lead_name: Option<String>,
    new_lead_address: Option<String>,
    new_epoch: Option<LeadEpoch>,
) -> Result<Option<(KeptIdentity, LeadEpoch, bool)>, UserStoreError> {
    store
        .write(move |connection| {
            let Some(mut identity) = kept_identity(connection)? else {
                return Ok(None);
            };
            let was_lead = identity.is_lead() || kept_authority(connection)?.is_some();
            connection
                .prepare_cached("DELETE FROM authority")?
                .execute([])?;
            connection
                .prepare_cached("DELETE FROM join_tokens")?
                .execute([])?;
            connection
                .prepare_cached("DELETE FROM members")?
                .execute([])?;
            connection
                .prepare_cached("DELETE FROM certificates")?
                .execute([])?;
            connection
                .prepare_cached("DELETE FROM pending_erasures")?
                .execute([])?;
            connection
                .prepare_cached("DELETE FROM promotion_recovery")?
                .execute([])?;
            if let Some(name) = new_lead_name {
                identity.lead_name = name;
            } else if identity.is_lead() {
                identity.lead_name = String::new();
            }
            if let Some(address) = new_lead_address {
                identity.lead_address = address;
            } else if identity.lead_name.is_empty() {
                identity.lead_address = String::new();
            }
            connection
                .prepare_cached("UPDATE identity SET lead_name = ?1, lead_address = ?2")?
                .execute(params![identity.lead_name, identity.lead_address])?;
            let (current, bound): (i64, i64) = connection
                .prepare_cached("SELECT highest, bound FROM lead_epoch")?
                .query_row([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            let current = LeadEpoch::new(u64::try_from(current).unwrap_or(0));
            let bound = LeadEpoch::new(u64::try_from(bound).unwrap_or(0));
            let final_epoch = match new_epoch {
                Some(epoch) if epoch > current => epoch,
                _ => current,
            };
            let new_bound = if identity.lead_name.is_empty() {
                bound
            } else {
                bound.max(final_epoch)
            };
            if final_epoch > current || new_bound > bound {
                connection
                    .prepare_cached("UPDATE lead_epoch SET highest = ?1, bound = ?2")?
                    .execute(params![
                        stored(final_epoch.get())?,
                        stored(new_bound.get())?,
                    ])?;
            }
            Ok(Some((identity, final_epoch, was_lead)))
        })
        .await
}

/// Outcome of an atomic [`switch_lead`] attempt.
#[derive(Clone, Debug)]
pub(crate) enum SwitchLeadOutcome {
    /// This Daemon belongs to no Daemon group.
    NotInGroup,
    /// `new_epoch` was below the recorded epoch, or equal to the epoch at
    /// which another Lead Daemon was already bound.
    Stale(LeadEpochStaleDetails),
    /// Lead pointer switched (or confirmed idempotently for the same lead at
    /// the current epoch).
    Switched { epoch: LeadEpoch, was_lead: bool },
}

/// Switches a Group member's Lead Daemon pointer to `(new_lead_name,
/// new_lead_address)` and raises its durable `lead_epoch` to at least
/// `new_epoch`. Switching to a different `lead_name` requires `new_epoch` to
/// be at least the highest seen `lead_epoch` and strictly higher than the
/// epoch at which the current `lead_name` was bound; equal bound epoch is
/// accepted only for idempotent retries naming the already-recorded Lead
/// Daemon. If this Daemon still held a former Lead Daemon's authority, that
/// authority is dropped so it becomes an ordinary Group member (ADR 0055).
pub(crate) async fn switch_lead(
    store: &UserStore,
    new_lead_name: String,
    new_lead_address: String,
    new_epoch: LeadEpoch,
) -> Result<SwitchLeadOutcome, UserStoreError> {
    store
        .write(move |connection| {
            let Some(mut identity) = kept_identity(connection)? else {
                return Ok(SwitchLeadOutcome::NotInGroup);
            };
            let (current, bound): (i64, i64) = connection
                .prepare_cached("SELECT highest, bound FROM lead_epoch")?
                .query_row([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            let current = LeadEpoch::new(u64::try_from(current).unwrap_or(0));
            let bound = LeadEpoch::new(u64::try_from(bound).unwrap_or(0));
            if new_epoch < current
                || new_epoch < bound
                || (new_epoch == bound
                    && !identity.lead_name.is_empty()
                    && new_lead_name != identity.lead_name)
            {
                return Ok(SwitchLeadOutcome::Stale(LeadEpochStaleDetails {
                    lead_epoch: new_epoch,
                    highest_lead_epoch: current.max(bound),
                }));
            }
            let was_lead = identity.is_lead() && new_lead_name != identity.name;
            if new_lead_name != identity.name {
                connection
                    .prepare_cached("DELETE FROM authority")?
                    .execute([])?;
                connection
                    .prepare_cached("DELETE FROM join_tokens")?
                    .execute([])?;
                connection
                    .prepare_cached("DELETE FROM members")?
                    .execute([])?;
                connection
                    .prepare_cached("DELETE FROM certificates")?
                    .execute([])?;
                connection
                    .prepare_cached("DELETE FROM pending_erasures")?
                    .execute([])?;
                connection
                    .prepare_cached("DELETE FROM promotion_recovery")?
                    .execute([])?;
            }
            identity.lead_name = new_lead_name;
            identity.lead_address = new_lead_address;
            connection
                .prepare_cached("UPDATE identity SET lead_name = ?1, lead_address = ?2")?
                .execute(params![identity.lead_name, identity.lead_address])?;
            let final_epoch = current.max(new_epoch);
            let final_bound = bound.max(new_epoch);
            if final_epoch > current || final_bound > bound {
                connection
                    .prepare_cached("UPDATE lead_epoch SET highest = ?1, bound = ?2")?
                    .execute(params![
                        stored(final_epoch.get())?,
                        stored(final_bound.get())?,
                    ])?;
            }
            Ok(SwitchLeadOutcome::Switched {
                epoch: final_epoch,
                was_lead,
            })
        })
        .await
}

fn allocate_ledger_sequence(connection: &Connection) -> rusqlite::Result<u64> {
    connection
        .prepare_cached("INSERT INTO ledger_sequences DEFAULT VALUES")?
        .execute([])?;
    let seq = connection.last_insert_rowid();
    Ok(u64::try_from(seq).unwrap_or(0))
}

/// Allocates the next monotonic member-local ledger sequence for a
/// `TakeSlice` or `GiveBack` RPC so the Lead Daemon's backup watermark stays
/// in the member's own sequence space (ADR 0055).
pub(crate) async fn next_ledger_sequence(store: &UserStore) -> Result<u64, UserStoreError> {
    store.write(allocate_ledger_sequence).await
}

/// Durably retains a Slice taken by this Group member under member-assigned
/// `sequence` until a covering Group backup is announced (ADR 0055).
pub(crate) async fn record_retained_slice_at(
    store: &UserStore,
    sequence: u64,
    slice: &BackupSlice,
) -> Result<u64, UserStoreError> {
    let payload = serde_json::to_string(slice).map_err(|error| UserStoreError::Sqlite {
        path: std::path::PathBuf::from("group-store.sqlite"),
        message: error.to_string(),
    })?;
    store
        .write(move |connection| {
            connection
                .prepare_cached(
                    "INSERT OR REPLACE INTO retained_slices (sequence, payload) VALUES (?1, ?2)",
                )?
                .execute(params![stored(sequence)?, payload])?;
            Ok(sequence)
        })
        .await
}

/// Durably retains one or more Slice charges/give-backs under member-assigned
/// `sequence` until a covering Group backup is announced (ADR 0055).
pub(crate) async fn record_retained_charges_at(
    store: &UserStore,
    sequence: u64,
    charges: Vec<(i64, u64)>,
) -> Result<u64, UserStoreError> {
    store
        .write(move |connection| {
            let seq_stored = stored(sequence)?;
            let mut stmt = connection.prepare_cached(
                "INSERT INTO retained_charges (sequence, slice_id, charged) VALUES (?1, ?2, ?3)",
            )?;
            for (slice_id, charged) in charges {
                stmt.execute(params![seq_stored, slice_id, stored(charged)?])?;
            }
            Ok(sequence)
        })
        .await
}

/// Durably retains a saved-identity write-back until a covering Group backup
/// is announced (ADR 0055), returning its local sequence number.
pub(crate) async fn record_retained_writeback(
    store: &UserStore,
    name: String,
    sealed_record_base64: String,
) -> Result<u64, UserStoreError> {
    store
        .write(move |connection| {
            connection
                .prepare_cached("INSERT INTO retained_writebacks (name, payload) VALUES (?1, ?2)")?
                .execute(params![name, sealed_record_base64])?;
            let seq = connection.last_insert_rowid();
            Ok(u64::try_from(seq).unwrap_or(0))
        })
        .await
}

/// All retained slices, charges, write-backs and covered watermark on a Group
/// member, kept until a covering Group backup is announced (ADR 0055).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RetainedMemberState {
    pub(crate) slices: Vec<RetainedSliceReport>,
    pub(crate) charges: Vec<RetainedChargeReport>,
    pub(crate) writebacks: Vec<SavedIdentityWritebackReport>,
    pub(crate) covered_audit_sequence: u64,
}

/// Loads all retained state not yet covered by a Group backup.
pub(crate) async fn load_retained_state(
    store: &UserStore,
) -> Result<RetainedMemberState, UserStoreError> {
    store
        .read(RetainedMemberState::default(), |connection| {
            let slices = connection
                .prepare_cached("SELECT sequence, payload FROM retained_slices ORDER BY sequence")?
                .query_map([], |row| {
                    let sequence = u64::try_from(row.get::<_, i64>(0)?).unwrap_or(0);
                    let raw: String = row.get(1)?;
                    let slice: BackupSlice = serde_json::from_str(&raw).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(1, Type::Text, Box::new(error))
                    })?;
                    Ok(RetainedSliceReport { sequence, slice })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let charges = connection
                .prepare_cached(
                    "SELECT sequence, slice_id, charged FROM retained_charges ORDER BY sequence, id",
                )?
                .query_map([], |row| {
                    Ok(RetainedChargeReport {
                        sequence: u64::try_from(row.get::<_, i64>(0)?).unwrap_or(0),
                        slice_id: row.get(1)?,
                        charged: u64::try_from(row.get::<_, i64>(2)?).unwrap_or(0),
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let writebacks = connection
                .prepare_cached(
                    "SELECT sequence, name, payload FROM retained_writebacks ORDER BY sequence",
                )?
                .query_map([], |row| {
                    Ok(SavedIdentityWritebackReport {
                        sequence: u64::try_from(row.get::<_, i64>(0)?).unwrap_or(0),
                        name: row.get(1)?,
                        sealed_record_base64: row.get(2)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let covered_audit_sequence = connection
                .prepare_cached("SELECT audit_sequence FROM backup_watermarks WHERE only = 1")?
                .query_row([], |row| row.get::<_, i64>(0))
                .optional()?
                .and_then(|v| u64::try_from(v).ok())
                .unwrap_or(0);
            Ok(RetainedMemberState {
                slices,
                charges,
                writebacks,
                covered_audit_sequence,
            })
        })
        .await
}

/// Trims retained slices, charges, write-backs and updates the covered Audit
/// watermark once the Lead Daemon announces a covering Group backup (ADR 0055).
pub(crate) async fn trim_retained_to_watermark(
    store: &UserStore,
    backup_id: String,
    watermark: BackupMemberWatermark,
) -> Result<(), UserStoreError> {
    store
        .write(move |connection| {
            let ledger_seq = stored(watermark.ledger_sequence)?;
            let wb_seq = stored(watermark.writeback_sequence)?;
            let audit_seq = stored(watermark.audit_sequence)?;
            connection
                .prepare_cached("DELETE FROM retained_slices WHERE sequence <= ?1")?
                .execute([ledger_seq])?;
            connection
                .prepare_cached("DELETE FROM retained_charges WHERE sequence <= ?1")?
                .execute([ledger_seq])?;
            connection
                .prepare_cached("DELETE FROM retained_writebacks WHERE sequence <= ?1")?
                .execute([wb_seq])?;
            connection
                .prepare_cached(
                    "INSERT INTO backup_watermarks (only, backup_id, audit_sequence, ledger_sequence, writeback_sequence)
                     VALUES (1, ?1, ?2, ?3, ?4)
                     ON CONFLICT (only) DO UPDATE SET
                         backup_id = excluded.backup_id,
                         audit_sequence = MAX(backup_watermarks.audit_sequence, excluded.audit_sequence),
                         ledger_sequence = MAX(backup_watermarks.ledger_sequence, excluded.ledger_sequence),
                         writeback_sequence = MAX(backup_watermarks.writeback_sequence, excluded.writeback_sequence)",
                )?
                .execute(params![backup_id, audit_seq, ledger_seq, wb_seq])?;
            Ok(())
        })
        .await
}

/// Records the Lead Daemon's observed progress watermark for `member` so the
/// next Group backup knows what it covers for that member.
pub(crate) async fn advance_member_watermark(
    store: &UserStore,
    member: String,
    watermark: BackupMemberWatermark,
) -> Result<(), UserStoreError> {
    store
        .write(move |connection| {
            connection
                .prepare_cached(
                    "INSERT INTO member_watermarks (member, audit_sequence, ledger_sequence, writeback_sequence)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT (member) DO UPDATE SET
                         audit_sequence = MAX(member_watermarks.audit_sequence, excluded.audit_sequence),
                         ledger_sequence = MAX(member_watermarks.ledger_sequence, excluded.ledger_sequence),
                         writeback_sequence = MAX(member_watermarks.writeback_sequence, excluded.writeback_sequence)",
                )?
                .execute(params![
                    member,
                    stored(watermark.audit_sequence)?,
                    stored(watermark.ledger_sequence)?,
                    stored(watermark.writeback_sequence)?,
                ])?;
            Ok(())
        })
        .await
}
