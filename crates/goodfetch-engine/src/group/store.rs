//! The group store (ADR 0055): one per-major SQLite file in the Daemon's
//! own folder, mode `0700`, which the engine opens as a user store
//! ([`crate::user_store`]). On the Lead Daemon it keeps the group's
//! certificate authority, so a restart signs for the same group, the join
//! tokens minted and not yet redeemed, each by its SHA-256 only, the Group
//! members it admitted, and the serial numbers of the Group member
//! certificates it signed until they expire, so it can revoke them; on
//! every Daemon of a group, its own identity on the peer link and the
//! highest lead epoch it has recorded.
//!
//! A Group backup carries the authority's key wrapped by the Secret
//! provider's key-encryption key (ADR 0055); this file is never one.
//!
//! Size: one cohesive SQLite store module for `group-store.sqlite` (schema,
//! authority/member/certificate rows, lead epoch, replicated control-state
//! snapshots, pending erasures, promotion/demotion transitions, and member
//! backup-retention tables) so every transaction against the group store lives
//! in one place.

use std::collections::BTreeMap;
use std::time::SystemTime;

use data_encoding::{BASE64, HEXLOWER};
use goodfetch_protocol::catalog::{ProtocolVersion, schema_of};
use goodfetch_protocol::formats::{Format, Rule, Storage};
use goodfetch_protocol::group::{
    BackupMemberWatermark, BackupPendingErasure, BackupSlice, ControlStateSnapshot, LeadEpoch,
    LeadEpochStaleDetails, RetainedChargeReport, RetainedSliceReport, SavedIdentityWritebackReport,
    StoredCertificate, StoredGroup, StoredMember, StoredReplicatedStore,
};
use goodfetch_protocol::home;
use rcgen::SerialNumber;
use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, params};
use rustls::pki_types::{CertificateDer, CertificateRevocationListDer, PrivatePkcs8KeyDer};

use super::identity::KeptIdentity;
use super::join_tokens::digest;
use super::{
    GroupAuthority, GroupMemberCertificate, JOIN_TOKEN_LIFETIME, JoinToken, JoinTokenRefused,
    KeptAuthority,
};
use crate::StoredTime;
use crate::user_store::{UserStore, UserStoreError, UserStoreKind};

/// The group store's format. Only the Daemon of its major opens it; its
/// registration in the format list and its compatibility corpus are the
/// formats ticket's, as the Schedule store's are.
pub(crate) const GROUP_STORE: Format = Format {
    name: "group-store",
    version: ProtocolVersion { major: 0, minor: 1 },
    storage: Storage::Sqlite,
    rule: Rule::Default,
    hello_from: &[],
    schema: schema_of::<StoredGroup>,
};

/// The store's tables of this version.
const TABLES: &[&str] = &[
    "authority",
    "lead_epoch",
    "join_tokens",
    "identity",
    "members",
    "certificates",
    "replicated_stores",
    "pending_erasures",
    "ledger_sequences",
    "retained_slices",
    "retained_charges",
    "retained_writebacks",
    "backup_watermarks",
    "member_watermarks",
];

/// The statements that make them.
const STATEMENTS: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS authority (
        only INTEGER PRIMARY KEY CHECK (only = 1),
        name TEXT NOT NULL,
        key TEXT NOT NULL,
        certificate TEXT NOT NULL,
        lists_issued INTEGER NOT NULL
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS lead_epoch (
        only INTEGER PRIMARY KEY CHECK (only = 1),
        highest INTEGER NOT NULL,
        bound INTEGER NOT NULL DEFAULT 0
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS join_tokens (
        digest TEXT PRIMARY KEY,
        expires_at TEXT NOT NULL
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS identity (
        only INTEGER PRIMARY KEY CHECK (only = 1),
        name TEXT NOT NULL,
        key TEXT NOT NULL,
        certificate TEXT NOT NULL,
        authority TEXT NOT NULL,
        revocations TEXT NOT NULL,
        peer_address TEXT NOT NULL,
        lead_address TEXT NOT NULL,
        lead_name TEXT NOT NULL,
        certificate_expires_at TEXT NOT NULL,
        renew_at TEXT NOT NULL
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS members (
        name TEXT PRIMARY KEY,
        peer_address TEXT NOT NULL,
        joined_at TEXT NOT NULL
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS certificates (
        serial TEXT PRIMARY KEY,
        name TEXT NOT NULL,
        expires_at TEXT NOT NULL,
        revoked_at TEXT
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS replicated_stores (
        store TEXT PRIMARY KEY,
        version INTEGER NOT NULL,
        content TEXT
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS pending_erasures (
        member TEXT NOT NULL,
        target TEXT NOT NULL,
        PRIMARY KEY (member, target)
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS ledger_sequences (
        sequence INTEGER PRIMARY KEY AUTOINCREMENT
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS retained_slices (
        sequence INTEGER PRIMARY KEY,
        payload TEXT NOT NULL
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS retained_charges (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        sequence INTEGER NOT NULL,
        slice_id INTEGER NOT NULL,
        charged INTEGER NOT NULL
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS retained_writebacks (
        sequence INTEGER PRIMARY KEY AUTOINCREMENT,
        name TEXT NOT NULL,
        payload TEXT NOT NULL
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS backup_watermarks (
        only INTEGER PRIMARY KEY CHECK (only = 1),
        backup_id TEXT NOT NULL,
        audit_sequence INTEGER NOT NULL,
        ledger_sequence INTEGER NOT NULL,
        writeback_sequence INTEGER NOT NULL
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS member_watermarks (
        member TEXT PRIMARY KEY,
        audit_sequence INTEGER NOT NULL,
        ledger_sequence INTEGER NOT NULL,
        writeback_sequence INTEGER NOT NULL
    ) STRICT",
];

/// The group store, as the group's contribution declares it.
pub(crate) static STORE: UserStoreKind = UserStoreKind::new(
    home::GROUP_STORE,
    &GROUP_STORE,
    TABLES,
    STATEMENTS,
    "group store",
);

/// Forms the group around `authority`, at lead epoch 1, with `lead` as its
/// Lead Daemon and first Group member at `now`, unless this Daemon is in a
/// group already, formed or joined, which its recorded lead epoch shows:
/// the lead epoch it formed it at, or none.
///
/// # Errors
///
/// The store's, after which nothing was recorded.
pub(crate) async fn form(
    store: &UserStore,
    authority: KeptAuthority,
    lead: KeptIdentity,
    now: SystemTime,
) -> Result<Option<LeadEpoch>, UserStoreError> {
    store
        .write(move |connection| {
            if in_a_group(connection)? {
                return Ok(None);
            }
            connection
                .prepare_cached(
                    "INSERT INTO authority (only, name, key, certificate, lists_issued)
                     VALUES (1, ?1, ?2, ?3, ?4)",
                )?
                .execute(params![
                    authority.name,
                    BASE64.encode(authority.key.secret_pkcs8_der()),
                    BASE64.encode(&authority.certificate),
                    stored(authority.lists_issued)?,
                ])?;
            insert_member(connection, &lead.name, &lead.peer_address, now)?;
            let first = LeadEpoch::new(1);
            enter(connection, &lead, first)?;
            Ok(Some(first))
        })
        .await
}

/// Records that this Daemon joined a group as `identity`, at the group's
/// `lead_epoch`, unless it is in a group already: whether it recorded it.
///
/// # Errors
///
/// The store's, after which nothing was recorded.
pub(crate) async fn joined(
    store: &UserStore,
    identity: KeptIdentity,
    lead_epoch: LeadEpoch,
) -> Result<bool, UserStoreError> {
    store
        .write(move |connection| {
            if in_a_group(connection)? {
                return Ok(false);
            }
            enter(connection, &identity, lead_epoch)?;
            Ok(true)
        })
        .await
}

/// Whether this Daemon is in a group: formed or joined.
///
/// # Errors
///
/// The store's.
pub(crate) async fn is_in_a_group(store: &UserStore) -> Result<bool, UserStoreError> {
    store.read(false, in_a_group).await
}

/// The identity this Daemon keeps in its group, and the highest lead
/// epoch it recorded, if it is in one.
///
/// # Errors
///
/// The store's, or a row this version cannot read.
pub(crate) async fn identity(
    store: &UserStore,
) -> Result<Option<(KeptIdentity, LeadEpoch)>, UserStoreError> {
    store
        .read(None, |connection| {
            let Some(identity) = kept_identity(connection)? else {
                return Ok(None);
            };
            let highest: Option<i64> = connection
                .prepare_cached("SELECT highest FROM lead_epoch")?
                .query_row([], |row| row.get(0))
                .optional()?;
            highest
                .map(|highest| {
                    u64::try_from(highest)
                        .map(|highest| (identity, LeadEpoch::new(highest)))
                        .map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(
                                0,
                                Type::Integer,
                                Box::new(error),
                            )
                        })
                })
                .transpose()
        })
        .await
}

/// A Group member recorded in the Lead Daemon's `members` table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Member {
    /// Its Group member name.
    pub(crate) name: String,
    /// Where it listens for peer links.
    pub(crate) peer_address: String,
}

/// Every Group member the Lead Daemon last knew, in name order.
///
/// # Errors
///
/// The store's.
pub(crate) async fn members(store: &UserStore) -> Result<Vec<Member>, UserStoreError> {
    store
        .read(Vec::new(), |connection| {
            connection
                .prepare_cached("SELECT name, peer_address FROM members ORDER BY name")?
                .query_map([], |row| {
                    Ok(Member {
                        name: row.get(0)?,
                        peer_address: row.get(1)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .await
}

/// Durably admits `epoch` against the highest lead epoch recorded in `store`:
/// refuses a lower epoch with [`LeadEpochStaleDetails`], raises the stored
/// row when `epoch` is higher, and returns the highest recorded epoch.
///
/// # Errors
///
/// The store's, after which nothing changed.
pub(crate) async fn admit_epoch(
    store: &UserStore,
    epoch: LeadEpoch,
) -> Result<Result<LeadEpoch, LeadEpochStaleDetails>, UserStoreError> {
    store
        .write(move |connection| {
            let current: Option<i64> = connection
                .prepare_cached("SELECT highest FROM lead_epoch")?
                .query_row([], |row| row.get(0))
                .optional()?;
            let current = match current {
                Some(value) => LeadEpoch::new(u64::try_from(value).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(0, Type::Integer, Box::new(error))
                })?),
                None => LeadEpoch::new(0),
            };
            if epoch < current {
                return Ok(Err(LeadEpochStaleDetails {
                    lead_epoch: epoch,
                    highest_lead_epoch: current,
                }));
            }
            if epoch > current {
                connection
                    .prepare_cached(
                        "INSERT INTO lead_epoch (only, highest) VALUES (1, ?1)
                         ON CONFLICT (only) DO UPDATE SET highest = excluded.highest",
                    )?
                    .execute([stored(epoch.get())?])?;
            }
            Ok(Ok(current.max(epoch)))
        })
        .await
}

/// Who asks to join: the Group member name it takes, the `host:port` it
/// listens at and the certificate the authority signed for it.
#[derive(Clone, Debug)]
pub(crate) struct Joining {
    /// Its Group member name.
    pub(crate) name: String,
    /// Where it listens for peer links.
    pub(crate) peer_address: String,
    /// Its certificate, which it receives once admitted.
    pub(crate) certificate: Certified,
}

/// What the Lead Daemon keeps of a Group member certificate it signed, to
/// revoke it until it expires.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Certified {
    pub(crate) serial: SerialNumber,
    pub(crate) expires_at: SystemTime,
}

impl From<&GroupMemberCertificate> for Certified {
    fn from(signed: &GroupMemberCertificate) -> Self {
        Self {
            serial: signed.serial.clone(),
            expires_at: signed.not_after,
        }
    }
}

/// What the Lead Daemon's store answers a Daemon that joins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Admission {
    /// It is a Group member now, and its join token is spent.
    Admitted,
    /// This Daemon keeps no group's authority.
    NotLead,
    /// Its join token is refused; an expired one is spent.
    Refused(JoinTokenRefused),
    /// Another Group member has its name; its join token stays valid.
    NameTaken,
}

/// Admits `joining` into the group at `now` with the join token `given`,
/// in one transaction: an unknown or expired token is refused before the
/// name is looked at, so a Daemon without a token learns no Group
/// member's name.
///
/// # Errors
///
/// The store's, after which nothing changed.
pub(crate) async fn admit(
    store: &UserStore,
    given: &str,
    joining: Joining,
    now: SystemTime,
) -> Result<Admission, UserStoreError> {
    let digest = digest(given);
    store
        .write(move |connection| {
            if kept_authority(connection)?.is_none() {
                return Ok(Admission::NotLead);
            }
            let expires: Option<StoredTime> = connection
                .prepare_cached("SELECT expires_at FROM join_tokens WHERE digest = ?1")?
                .query_row([&digest], |row| row.get(0))
                .optional()?;
            let mut spend =
                connection.prepare_cached("DELETE FROM join_tokens WHERE digest = ?1")?;
            match expires {
                None => return Ok(Admission::Refused(JoinTokenRefused::Unknown)),
                Some(StoredTime(expires)) if expires <= now => {
                    spend.execute([&digest])?;
                    return Ok(Admission::Refused(JoinTokenRefused::Expired));
                }
                Some(_) => {}
            }
            let taken = connection
                .prepare_cached("SELECT 1 FROM members WHERE name = ?1")?
                .exists([&joining.name])?;
            if taken {
                return Ok(Admission::NameTaken);
            }
            spend.execute([&digest])?;
            insert_member(connection, &joining.name, &joining.peer_address, now)?;
            record_certificate(connection, &joining.name, &joining.certificate, now)?;
            Ok(Admission::Admitted)
        })
        .await
}

/// Admits a Kubernetes `StatefulSet` pod verified via `TokenReview` without
/// touching or storing any join token (ADR 0055, issue 247).
pub(crate) async fn admit_kubernetes(
    store: &UserStore,
    joining: Joining,
    now: SystemTime,
) -> Result<Admission, UserStoreError> {
    store
        .write(move |connection| {
            if kept_authority(connection)?.is_none() {
                return Ok(Admission::NotLead);
            }
            connection
                .prepare_cached(
                    "INSERT INTO members (name, peer_address, joined_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT (name) DO UPDATE SET peer_address = excluded.peer_address",
                )?
                .execute(params![joining.name, joining.peer_address, StoredTime(now)])?;
            record_certificate(connection, &joining.name, &joining.certificate, now)?;
            Ok(Admission::Admitted)
        })
        .await
}

/// Whether a lead epoch is recorded, which forming or joining a group does.
fn in_a_group(connection: &Connection) -> rusqlite::Result<bool> {
    connection
        .prepare_cached("SELECT 1 FROM lead_epoch")?
        .exists([])
}

/// Records `identity` and `lead_epoch`, the rows of a Daemon in a group.
fn enter(
    connection: &Connection,
    identity: &KeptIdentity,
    lead_epoch: LeadEpoch,
) -> rusqlite::Result<()> {
    connection
        .prepare_cached(
            "INSERT INTO identity (only, name, key, certificate, authority, revocations,
                 peer_address, lead_address, lead_name, certificate_expires_at, renew_at)
             VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?
        .execute(params![
            identity.name,
            BASE64.encode(identity.key.secret_pkcs8_der()),
            BASE64.encode(&identity.certificate),
            BASE64.encode(&identity.authority),
            BASE64.encode(&identity.revocations),
            identity.peer_address,
            identity.lead_address,
            identity.lead_name,
            StoredTime(identity.certificate_expires_at),
            StoredTime(identity.renew_at),
        ])?;
    connection
        .prepare_cached("INSERT INTO lead_epoch (only, highest, bound) VALUES (1, ?1, ?1)")?
        .execute([stored(lead_epoch.get())?])?;
    Ok(())
}

/// Records the Group member `name`, listening at `peer_address`, as joined
/// at `now`.
fn insert_member(
    connection: &Connection,
    name: &str,
    peer_address: &str,
    now: SystemTime,
) -> rusqlite::Result<()> {
    connection
        .prepare_cached("INSERT INTO members (name, peer_address, joined_at) VALUES (?1, ?2, ?3)")?
        .execute(params![name, peer_address, StoredTime(now)])?;
    Ok(())
}

/// The identity the `identity` row keeps, if any.
fn kept_identity(connection: &Connection) -> rusqlite::Result<Option<KeptIdentity>> {
    connection
        .prepare_cached(
            "SELECT name, key, certificate, authority, revocations, peer_address, lead_address,
                 lead_name, certificate_expires_at, renew_at
             FROM identity",
        )?
        .query_row([], |row| {
            let StoredTime(certificate_expires_at) = row.get(8)?;
            let StoredTime(renew_at) = row.get(9)?;
            Ok(KeptIdentity {
                name: row.get(0)?,
                key: PrivatePkcs8KeyDer::from(decoded(row, 1)?),
                certificate: CertificateDer::from(decoded(row, 2)?),
                authority: CertificateDer::from(decoded(row, 3)?),
                revocations: CertificateRevocationListDer::from(decoded(row, 4)?),
                peer_address: row.get(5)?,
                lead_address: row.get(6)?,
                lead_name: row.get(7)?,
                certificate_expires_at,
                renew_at,
            })
        })
        .optional()
}

/// Keeps `renewed`'s key, certificate and revocation list in place of
/// those of the identity of the Group member it names: whether this Daemon
/// keeps that identity still. The Lead Daemon keeps its own list, which
/// only [`revoke`] replaces, so a revocation made while it renewed stands.
///
/// # Errors
///
/// The store's, after which nothing was recorded.
pub(crate) async fn renew(
    store: &UserStore,
    renewed: KeptIdentity,
) -> Result<bool, UserStoreError> {
    store
        .write(move |connection| {
            let updated = connection
                .prepare_cached(
                    "UPDATE identity SET key = ?1, certificate = ?2,
                         revocations = CASE WHEN EXISTS (SELECT 1 FROM authority)
                             THEN revocations ELSE ?3 END,
                         certificate_expires_at = ?4, renew_at = ?5
                     WHERE name = ?6",
                )?
                .execute(params![
                    BASE64.encode(renewed.key.secret_pkcs8_der()),
                    BASE64.encode(&renewed.certificate),
                    BASE64.encode(&renewed.revocations),
                    StoredTime(renewed.certificate_expires_at),
                    StoredTime(renewed.renew_at),
                    renewed.name,
                ])?;
            Ok(updated == 1)
        })
        .await
}

/// Records at `now` that the authority signed `certificate` for the Group
/// member `name`, if the Lead Daemon admitted it and has not revoked it:
/// whether it did, which hands it the certificate.
///
/// # Errors
///
/// The store's, after which nothing was recorded.
pub(crate) async fn certified(
    store: &UserStore,
    name: String,
    certificate: Certified,
    now: SystemTime,
) -> Result<bool, UserStoreError> {
    store
        .write(move |connection| {
            let member = connection
                .prepare_cached("SELECT 1 FROM members WHERE name = ?1")?
                .exists([&name])?;
            if member {
                record_certificate(connection, &name, &certificate, now)?;
            }
            Ok(member)
        })
        .await
}

/// What the Lead Daemon's store answers the revocation of a Group member.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Revocation {
    /// It is no Group member now, and the revocation list numbered so
    /// revokes every certificate signed for it that has not expired.
    Revoked(u64),
    /// This Daemon keeps no group's authority.
    NotLead,
    /// It is the Lead Daemon itself.
    Lead,
    /// The group has no Group member of that name.
    Unknown,
}

/// Removes the Group member `name` from the group at `now`, in one
/// transaction: revokes every certificate the authority signed for it in a
/// new revocation list, which the Lead Daemon's identity holds from then.
///
/// # Errors
///
/// The store's, or the authority's when it cannot sign the list, after
/// which nothing changed.
pub(crate) async fn revoke(
    store: &UserStore,
    name: String,
    now: SystemTime,
) -> Result<Revocation, UserStoreError> {
    store
        .write(move |connection| {
            let (Some(kept), Some(lead)) = (kept_authority(connection)?, kept_identity(connection)?)
            else {
                return Ok(Revocation::NotLead);
            };
            if lead.name == name {
                return Ok(Revocation::Lead);
            }
            let removed = connection
                .prepare_cached("DELETE FROM members WHERE name = ?1")?
                .execute([&name])?;
            if removed == 0 {
                return Ok(Revocation::Unknown);
            }
            connection
                .prepare_cached(
                    "UPDATE certificates SET revoked_at = ?1 WHERE name = ?2 AND revoked_at IS NULL",
                )?
                .execute(params![StoredTime(now), name])?;
            forget_expired_certificates(connection, now)?;
            let revoked = connection
                .prepare_cached("SELECT serial FROM certificates WHERE revoked_at IS NOT NULL")?
                .query_map([], |row| {
                    let text: String = row.get(0)?;
                    HEXLOWER
                        .decode(text.as_bytes())
                        .map(|bytes| SerialNumber::from_slice(&bytes))
                        .map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(0, Type::Text, Box::new(error))
                        })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let list = GroupAuthority::restore(kept)
                .and_then(|mut authority| authority.revocation_list(&revoked, now))
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
            connection
                .prepare_cached("UPDATE authority SET lists_issued = ?1")?
                .execute([stored(list.number)?])?;
            connection
                .prepare_cached("UPDATE identity SET revocations = ?1")?
                .execute([BASE64.encode(&list.list)])?;
            Ok(Revocation::Revoked(list.number))
        })
        .await
}

/// Forgets the group this Daemon is in, every row of it: whether it was in
/// one.
///
/// # Errors
///
/// The store's, after which nothing changed.
pub(crate) async fn leave(store: &UserStore) -> Result<bool, UserStoreError> {
    store
        .write(|connection| {
            let was = in_a_group(connection)?;
            for table in TABLES {
                connection
                    .prepare_cached(&format!("DELETE FROM {table}"))?
                    .execute([])?;
            }
            Ok(was)
        })
        .await
}

/// Records at `now` the certificate `certified` the authority signed for
/// the Group member `name`, and forgets every one that expired.
fn record_certificate(
    connection: &Connection,
    name: &str,
    certified: &Certified,
    now: SystemTime,
) -> rusqlite::Result<()> {
    forget_expired_certificates(connection, now)?;
    connection
        .prepare_cached("INSERT INTO certificates (serial, name, expires_at) VALUES (?1, ?2, ?3)")?
        .execute(params![
            HEXLOWER.encode(&certified.serial.to_bytes()),
            name,
            StoredTime(certified.expires_at),
        ])?;
    Ok(())
}

/// Deletes the certificates that expired by `now`, which no revocation
/// list needs to name any more.
fn forget_expired_certificates(connection: &Connection, now: SystemTime) -> rusqlite::Result<()> {
    let recorded: Vec<(String, StoredTime)> = connection
        .prepare_cached("SELECT serial, expires_at FROM certificates")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut delete = connection.prepare_cached("DELETE FROM certificates WHERE serial = ?1")?;
    for (serial, StoredTime(expires)) in recorded {
        if expires <= now {
            delete.execute([serial])?;
        }
    }
    Ok(())
}

/// The group's certificate authority, if this Daemon keeps it.
///
/// # Errors
///
/// The store's, or a row this version cannot read.
pub(crate) async fn authority(store: &UserStore) -> Result<Option<KeptAuthority>, UserStoreError> {
    store.read(None, kept_authority).await
}

/// Records the join token `minted` at `now`, if this Daemon keeps the
/// group's authority, and forgets every token that expired a lifetime ago
/// or more: whether it recorded it.
///
/// # Errors
///
/// The store's, after which nothing was recorded.
pub(crate) async fn record_token(
    store: &UserStore,
    minted: &JoinToken,
    now: SystemTime,
) -> Result<bool, UserStoreError> {
    let digest = minted.digest();
    let expires = minted.expires;
    store
        .write(move |connection| {
            if kept_authority(connection)?.is_none() {
                return Ok(false);
            }
            forget_old_tokens(connection, now)?;
            connection
                .prepare_cached("INSERT INTO join_tokens (digest, expires_at) VALUES (?1, ?2)")?
                .execute(params![digest, StoredTime(expires)])?;
            Ok(true)
        })
        .await
}

/// Deletes the join tokens that expired a lifetime or more before `now`.
fn forget_old_tokens(connection: &Connection, now: SystemTime) -> rusqlite::Result<()> {
    let pending: Vec<(String, StoredTime)> = connection
        .prepare_cached("SELECT digest, expires_at FROM join_tokens")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut delete = connection.prepare_cached("DELETE FROM join_tokens WHERE digest = ?1")?;
    for (digest, StoredTime(expires)) in pending {
        if expires + JOIN_TOKEN_LIFETIME <= now {
            delete.execute([digest])?;
        }
    }
    Ok(())
}

/// The authority the `authority` row keeps, if any.
fn kept_authority(connection: &Connection) -> rusqlite::Result<Option<KeptAuthority>> {
    connection
        .prepare_cached("SELECT name, key, certificate, lists_issued FROM authority")?
        .query_row([], |row| {
            Ok(KeptAuthority {
                name: row.get(0)?,
                key: PrivatePkcs8KeyDer::from(decoded(row, 1)?),
                certificate: CertificateDer::from(decoded(row, 2)?),
                lists_issued: u64::try_from(row.get::<_, i64>(3)?).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(3, Type::Integer, Box::new(error))
                })?,
            })
        })
        .optional()
}

/// The INTEGER column's value of the count `count`.
fn stored(count: u64) -> rusqlite::Result<i64> {
    i64::try_from(count).map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

/// The bytes of the base64 text in `column`.
fn decoded(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<Vec<u8>> {
    let text: String = row.get(column)?;
    BASE64.decode(text.as_bytes()).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(column, Type::Text, Box::new(error))
    })
}

/// Loads every persisted read-mostly control-state snapshot held in the group
/// store (ADR 0055).
///
/// # Errors
///
/// The store's, or a row this version cannot read.
pub(crate) async fn load_replicated_stores(
    store: &UserStore,
) -> Result<Vec<StoredReplicatedStore>, UserStoreError> {
    store
        .read(Vec::new(), |connection| {
            connection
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
                .collect()
        })
        .await
}

/// Persists `snapshot` in `replicated_stores` if and only if its version is
/// strictly greater than the version already stored for `snapshot.store`.
/// Returns `true` when the row was inserted or updated.
///
/// # Errors
///
/// The store's, after which nothing changed.
pub(crate) async fn save_replicated_store(
    store: &UserStore,
    snapshot: ControlStateSnapshot,
) -> Result<bool, UserStoreError> {
    store
        .write(move |connection| {
            let changed = connection
                .prepare_cached(
                    "INSERT INTO replicated_stores (store, version, content)
                     VALUES (?1, ?2, ?3)
                     ON CONFLICT(store) DO UPDATE SET
                         version = excluded.version,
                         content = excluded.content
                     WHERE excluded.version > replicated_stores.version",
                )?
                .execute(params![
                    snapshot.store,
                    stored(snapshot.version)?,
                    snapshot.content,
                ])?;
            Ok(changed > 0)
        })
        .await
}

/// Loads all durable pending erasures awaiting acknowledgement from offline
/// Group members (ADR 0055).
///
/// # Errors
///
/// The store's, or a row that cannot be decoded.
pub(crate) async fn load_pending_erasures(
    store: &UserStore,
) -> Result<Vec<(String, goodfetch_protocol::group::ErasureTarget)>, UserStoreError> {
    store
        .read(Vec::new(), |connection| {
            connection
                .prepare_cached(
                    "SELECT member, target FROM pending_erasures ORDER BY member, target",
                )?
                .query_map([], |row| {
                    let member: String = row.get(0)?;
                    let raw: String = row.get(1)?;
                    let target = serde_json::from_str(&raw).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(1, Type::Text, Box::new(error))
                    })?;
                    Ok((member, target))
                })?
                .collect()
        })
        .await
}

/// Durably records a pending erasure for `member` so it survives Lead Daemon
/// restarts until acknowledged.
///
/// # Errors
///
/// The store's.
pub(crate) async fn record_pending_erasure(
    store: &UserStore,
    member: String,
    target: goodfetch_protocol::group::ErasureTarget,
) -> Result<(), UserStoreError> {
    let raw = serde_json::to_string(&target).map_err(|error| UserStoreError::Sqlite {
        path: std::path::PathBuf::from("group-store.sqlite"),
        message: error.to_string(),
    })?;
    store
        .write(move |connection| {
            connection
                .prepare_cached(
                    "INSERT OR IGNORE INTO pending_erasures (member, target) VALUES (?1, ?2)",
                )?
                .execute(params![member, raw])?;
            Ok(())
        })
        .await
}

/// Removes an acknowledged (or departed-member) pending erasure from the group
/// store.
///
/// # Errors
///
/// The store's.
pub(crate) async fn remove_pending_erasure(
    store: &UserStore,
    member: String,
    target: goodfetch_protocol::group::ErasureTarget,
) -> Result<(), UserStoreError> {
    let raw = serde_json::to_string(&target).map_err(|error| UserStoreError::Sqlite {
        path: std::path::PathBuf::from("group-store.sqlite"),
        message: error.to_string(),
    })?;
    store
        .write(move |connection| {
            connection
                .prepare_cached("DELETE FROM pending_erasures WHERE member = ?1 AND target = ?2")?
                .execute(params![member, raw])?;
            Ok(())
        })
        .await
}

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

/// Parameters for restoring a Group member's store into a promoted Lead Daemon
/// from a Group backup (ADR 0055).
pub(crate) struct PromotionRestore {
    pub(crate) authority: KeptAuthority,
    pub(crate) new_epoch: LeadEpoch,
    pub(crate) revocations: CertificateRevocationListDer<'static>,
    pub(crate) members: Vec<StoredMember>,
    pub(crate) certificates: Vec<StoredCertificate>,
    pub(crate) replicated_stores: Vec<StoredReplicatedStore>,
    pub(crate) pending_erasures: Vec<BackupPendingErasure>,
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
            identity.revocations = restore.revocations;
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
                    BASE64.encode(&identity.revocations),
                ])?;
            connection
                .prepare_cached(
                    "INSERT INTO lead_epoch (only, highest, bound) VALUES (1, ?1, ?1)
                     ON CONFLICT (only) DO UPDATE SET
                         highest = MAX(lead_epoch.highest, excluded.highest),
                         bound = MAX(lead_epoch.bound, excluded.bound)",
                )?
                .execute([stored(restore.new_epoch.get())?])?;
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
            // Merge replicated stores monotonically so any newer version this
            // Group member already cached is preserved (ADR 0055).
            let mut upsert_rep = connection.prepare_cached(
                "INSERT INTO replicated_stores (store, version, content)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(store) DO UPDATE SET
                     version = excluded.version,
                     content = excluded.content
                 WHERE excluded.version > replicated_stores.version",
            )?;
            for rep in &restore.replicated_stores {
                upsert_rep.execute(params![rep.store, stored(rep.version)?, rep.content])?;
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
            Ok(identity)
        })
        .await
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
            let was_lead = identity.is_lead();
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

/// Durably retains a Slice taken by this Group member until a covering Group
/// backup is announced (ADR 0055), allocating and returning its local ledger
/// sequence number.
#[cfg(test)]
pub(crate) async fn record_retained_slice(
    store: &UserStore,
    slice: &BackupSlice,
) -> Result<u64, UserStoreError> {
    let payload = serde_json::to_string(slice).map_err(|error| UserStoreError::Sqlite {
        path: std::path::PathBuf::from("group-store.sqlite"),
        message: error.to_string(),
    })?;
    store
        .write(move |connection| {
            let seq = allocate_ledger_sequence(connection)?;
            connection
                .prepare_cached("INSERT INTO retained_slices (sequence, payload) VALUES (?1, ?2)")?
                .execute(params![stored(seq)?, payload])?;
            Ok(seq)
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

/// Durably retains a Slice charge/give-back made by this Group member until a
/// covering Group backup is announced (ADR 0055), allocating and returning its
/// local ledger sequence.
#[cfg(test)]
pub(crate) async fn record_retained_charge(
    store: &UserStore,
    slice_id: i64,
    charged: u64,
) -> Result<u64, UserStoreError> {
    store
        .write(move |connection| {
            let seq = allocate_ledger_sequence(connection)?;
            connection
                .prepare_cached(
                    "INSERT INTO retained_charges (sequence, slice_id, charged) VALUES (?1, ?2, ?3)",
                )?
                .execute(params![stored(seq)?, slice_id, stored(charged)?])?;
            Ok(seq)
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

#[cfg(test)]
mod tests;
