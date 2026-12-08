//! Group backup serialization, CA key wrapping under the shared Secret
//! provider's key-encryption key, atomic local/object-storage persistence,
//! format-version validation, and local run journaled-Usage scanning
//! (ADRs 0015, 0055 and 0066, issue 246).

use std::io::Write as _;
use std::path::{Path, PathBuf};

use data_encoding::HEXLOWER;
use goodfetch_protocol::formats::{Compatibility, GROUP_BACKUP};
use goodfetch_protocol::group::{GroupBackupDocument, JournaledUsageReport};
use goodfetch_protocol::home::RUN_FILE;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::LimitScope;
use goodfetch_protocol::secret_reference::SecretReference;
use goodfetch_protocol::secrets::{
    RUN_STATE_KEY_REFERENCE, SECRET_PROVIDER_NOT_SHARED, SecretProviderNotSharedDetails,
};
use goodfetch_protocol::usage::{DAEMON, INSTALL, PERSON, RUN};
use hyper::body::Bytes;
use secrecy::SecretString;
use secrecy::zeroize::Zeroizing;
use sha2::{Digest as _, Sha256};

use crate::call_error::CallError;
use crate::checkpoint_storage::{Driver as CheckpointStorage, Location};
use crate::clock::Clock;
use crate::durable;
use crate::engine_context::{CALLER, EngineContext};
use crate::home::Home;
use crate::run::format_refusal;
use crate::run_key::{KeyError, sealing};
use crate::run_state::{LimitScopeReader, open_reader};
use crate::secrets::{Purpose, secret_error};
use crate::settings::Resolved;
use crate::tasks::BlockingThreads;

const CA_WRAP_DOMAIN: &[u8] = b"goodfetch group_backup ca_key wrap";
const CA_WRAPPING_KEY_INFO: &[u8] = b"goodfetch group_backup key-encryption key";

/// Wraps the group certificate authority's PKCS #8 DER private key under the
/// shared Secret provider's key-encryption key using HKDF-SHA256 and
/// XChaCha20-Poly1305, bound to `authority_name` as associated data (ADR 0055).
///
/// # Errors
///
/// [`KeyError::NoRandomness`] if the OS generator cannot supply a nonce.
pub fn wrap_ca_key(
    authority_name: &str,
    ca_key_pkcs8_der: &[u8],
    kek: &SecretString,
) -> Result<Vec<u8>, KeyError> {
    sealing::wrap_bytes(
        CA_WRAPPING_KEY_INFO,
        CA_WRAP_DOMAIN,
        &[authority_name],
        ca_key_pkcs8_der,
        kek,
    )
}

/// Unwraps a group certificate authority's PKCS #8 DER private key wrapped by
/// [`wrap_ca_key`] for `authority_name`.
///
/// # Errors
///
/// [`KeyError::DoesNotOpen`] if `kek` is wrong, the associated `authority_name`
/// differs, or the ciphertext was modified.
pub fn unwrap_ca_key(
    authority_name: &str,
    wrapped: &[u8],
    kek: &SecretString,
) -> Result<Zeroizing<Vec<u8>>, KeyError> {
    sealing::unwrap_bytes(
        CA_WRAPPING_KEY_INFO,
        CA_WRAP_DOMAIN,
        &[authority_name],
        wrapped,
        kek,
    )
}

/// Resolves the shared Secret provider's key-encryption key from
/// `run_state.key_reference` (or an explicit `override_ref` from a backup
/// during promotion), refusing local-only providers (`keychain:` and
/// `secretfile:`) with `secret_provider_not_shared` (ADR 0055, issue 672).
pub(crate) async fn resolve_shared_kek(
    engine: &EngineContext,
    resolved: &Resolved,
    override_ref: Option<&str>,
) -> Result<(String, SecretString), CallError> {
    let reference: SecretReference = if let Some(raw) = override_ref {
        SecretReference::parse(raw).map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!("Group backup key reference `{raw}` is invalid: {error}"),
            )
        })?
    } else if let Some(configured) =
        resolved.get::<Option<SecretReference>>(&RUN_STATE_KEY_REFERENCE)
    {
        configured
    } else {
        return Err(CallError::new(
            &SECRET_PROVIDER_NOT_SHARED,
            "A Daemon group backup requires a shared Secret provider in `run_state.key_reference` (such as `vault:`, `aws:`, `gcp:`, `azure:`, `k8s:` or `env:`) to wrap the group CA key.",
            &SecretProviderNotSharedDetails {
                placeholder: RUN_STATE_KEY_REFERENCE.name.to_owned(),
                reference: String::new(),
                provider: "none".to_owned(),
                fix: "Set `run_state.key_reference` to a shared Secret provider reachable by every Group member (such as Vault, OpenBao, cloud KMS/secrets manager, Kubernetes Secret, or shared `env:`).".to_owned(),
            },
        ));
    };

    if reference.provider().is_local_only() {
        return Err(CallError::new(
            &SECRET_PROVIDER_NOT_SHARED,
            format!(
                "`{}` uses the local-only `{}` provider, which cannot wrap a Daemon group backup CA key.",
                reference.as_str(),
                reference.provider().as_str()
            ),
            &SecretProviderNotSharedDetails {
                placeholder: RUN_STATE_KEY_REFERENCE.name.to_owned(),
                reference: reference.as_str().to_owned(),
                provider: reference.provider().as_str().to_owned(),
                fix: "Configure `run_state.key_reference` with a shared Secret provider reachable by every Group member (Vault, OpenBao, cloud KMS/secrets manager, Kubernetes Secret, or shared `env:`).".to_owned(),
            },
        ));
    }

    let run_secrets = engine
        .secret_driver()
        .for_machine(resolved)
        .ok_or_else(|| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                "The engine's Secret-provider driver is not ready.",
            )
        })?;
    let purpose = Purpose {
        placeholder: RUN_STATE_KEY_REFERENCE.name,
        domain: None,
        domains: &[],
        layer: resolved
            .effective(&RUN_STATE_KEY_REFERENCE)
            .map(|set| set.layer),
        run_id: None,
    };
    let value = run_secrets
        .resolve(&reference, &purpose)
        .await
        .map_err(|error| secret_error(&error))?;
    Ok((reference.as_str().to_owned(), value))
}

/// Serializes `document` to canonical pretty JSON with trailing newline.
///
/// # Errors
///
/// Serialization error (unreachable for valid [`GroupBackupDocument`]).
pub fn serialize_backup(document: &GroupBackupDocument) -> Result<Vec<u8>, serde_json::Error> {
    let mut bytes = serde_json::to_vec_pretty(document)?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// Parses a `group-backup` JSON document and checks its `format_version`
/// against [`GROUP_BACKUP`] (ADRs 0030 and 0066): same major up to current
/// minor is accepted (including backups written by an older minor of the same
/// major); newer minor or another major fails with
/// `format_version_unsupported`.
///
/// # Errors
///
/// [`CallError`] with `format_version_unsupported` or `invalid_params`.
pub fn parse_and_validate_backup(bytes: &[u8]) -> Result<GroupBackupDocument, CallError> {
    // Check `format_version` before full deserialization so a newer minor or
    // another major with unknown fields still yields `format_version_unsupported`.
    let raw: serde_json::Value = serde_json::from_slice(bytes).map_err(|error| {
        CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!("Group backup is not valid JSON: {error}"),
        )
    })?;
    let found_str = raw
        .get("format_version")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            CallError::protocol(
                ProtocolFailure::InvalidParams,
                "Group backup is missing `format_version`",
            )
        })?;
    let found: goodfetch_protocol::catalog::ProtocolVersion =
        found_str.parse().map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!("Group backup `format_version` `{found_str}` is invalid: {error}"),
            )
        })?;
    let compat = GROUP_BACKUP.rule.compatibility(GROUP_BACKUP.version, found);
    if compat != Compatibility::Compatible {
        return Err(format_refusal(&GROUP_BACKUP, found_str, compat));
    }
    serde_json::from_value(raw).map_err(|error| {
        CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!("Group backup could not be decoded: {error}"),
        )
    })
}

/// Atomically writes `bytes` to a local file `path` (temp file in the same
/// directory, `sync_all`, rename, directory sync — like a Checkpoint in ADR
/// 0002), returning `(size, sha256_hex)`.
///
/// Blocks; callers run this inside a blocking policy.
///
/// # Errors
///
/// I/O error if the directory, temporary file, sync, or rename fails.
#[expect(
    clippy::disallowed_methods,
    reason = "atomic backup file write runs inside owner.blocking or a synchronous corpus writer"
)]
pub fn write_backup_file(path: &Path, bytes: &[u8], nonce: u64) -> std::io::Result<(u64, String)> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or("group-backup.json");
    let tmp_path = parent.join(format!(".{file_name}.{nonce}.tmp"));
    let write_res = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(error);
    }
    durable::sync_folder(parent)?;
    let digest = HEXLOWER.encode(&Sha256::digest(bytes));
    let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    Ok((size, digest))
}

/// Reads a Group backup file from a local path or object-storage URL (`s3://`,
/// `gs://`, `az://`) and validates its `format_version`.
pub(crate) async fn read_backup_location(
    location: &str,
    engine: &EngineContext,
    resolved: &Resolved,
    clock: Clock,
    blocking: BlockingThreads,
) -> Result<GroupBackupDocument, CallError> {
    let parsed = Location::parse(location)
        .map_err(|error| CallError::protocol(ProtocolFailure::InvalidParams, error.to_string()))?;
    let bytes = match parsed {
        Location::Local(path) =>
        {
            #[expect(
                clippy::disallowed_methods,
                reason = "reading a Group backup file runs on the owner's blocking threads"
            )]
            blocking
                .run(move || std::fs::read(&path))
                .await
                .map_err(|error| {
                    CallError::protocol(
                        ProtocolFailure::InvalidParams,
                        format!("Could not read Group backup at `{location}`: {error}"),
                    )
                })?
        }
        Location::Object(object) => {
            let run_secrets = engine
                .secret_driver()
                .for_machine(resolved)
                .ok_or_else(|| {
                    CallError::protocol(
                        ProtocolFailure::InternalError,
                        "The engine's Secret-provider driver is not ready.",
                    )
                })?;
            let storage = CheckpointStorage::from_settings(
                object.scheme,
                resolved,
                &run_secrets,
                None,
                clock,
                blocking,
            )
            .await
            .map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!("Could not configure object storage for Group backup: {error}"),
                )
            })?;
            storage
                .download_bytes(&object)
                .await
                .map_err(|error| {
                    CallError::protocol(
                        ProtocolFailure::InvalidParams,
                        format!("Could not download Group backup `{location}`: {error}"),
                    )
                })?
                .to_vec()
        }
    };
    parse_and_validate_backup(&bytes)
}

/// Writes a Group backup document to a local file/directory or object-storage
/// URL (`s3://`, `gs://`, `az://`), returning `(final_location, size, sha256)`.
pub(crate) async fn write_backup_location(
    destination: &str,
    backup_id: &str,
    bytes: Vec<u8>,
    nonce: u64,
    engine: &EngineContext,
    resolved: &Resolved,
) -> Result<(String, u64, String), CallError> {
    let clock = engine.clock();
    let blocking = engine.owner().blocking_threads();
    let parsed = Location::parse(destination)
        .map_err(|error| CallError::protocol(ProtocolFailure::InvalidParams, error.to_string()))?;
    match parsed {
        Location::Local(path) => {
            let target: PathBuf =
                if path.extension().and_then(std::ffi::OsStr::to_str) == Some("json") {
                    path
                } else {
                    path.join(format!("group-backup-{backup_id}.json"))
                };
            let display = target.display().to_string();
            let (size, sha256) = blocking
                .run(move || write_backup_file(&target, &bytes, nonce))
                .await
                .map_err(|error| {
                    CallError::protocol(
                        ProtocolFailure::InternalError,
                        format!("Could not write Group backup to `{display}`: {error}"),
                    )
                })?;
            Ok((display, size, sha256))
        }
        Location::Object(mut object) => {
            let has_json_ext = Path::new(&object.key)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"));
            if !has_json_ext {
                let prefix = object.key.trim_end_matches('/');
                object.key = if prefix.is_empty() {
                    format!("group-backup-{backup_id}.json")
                } else {
                    format!("{prefix}/group-backup-{backup_id}.json")
                };
            }
            let display = format!(
                "{}://{}/{}",
                match object.scheme {
                    crate::checkpoint_storage::Scheme::S3 => "s3",
                    crate::checkpoint_storage::Scheme::Gs => "gs",
                    crate::checkpoint_storage::Scheme::Az => "az",
                },
                object.bucket,
                object.key
            );
            let digest = HEXLOWER.encode(&Sha256::digest(&bytes));
            let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
            let run_secrets = engine
                .secret_driver()
                .for_machine(resolved)
                .ok_or_else(|| {
                    CallError::protocol(
                        ProtocolFailure::InternalError,
                        "The engine's Secret-provider driver is not ready.",
                    )
                })?;
            let storage = CheckpointStorage::from_settings(
                object.scheme,
                resolved,
                &run_secrets,
                None,
                clock,
                blocking,
            )
            .await
            .map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!("Could not configure object storage for Group backup: {error}"),
                )
            })?;
            storage
                .upload_bytes(Bytes::from(bytes), &object)
                .await
                .map_err(|error| {
                    CallError::protocol(
                        ProtocolFailure::InternalError,
                        format!("Could not upload Group backup to `{display}`: {error}"),
                    )
                })?;
            Ok((display, size, digest))
        }
    }
}

/// Scans the Run folders on this Daemon's local volume and extracts each Run's
/// journaled Usage totals with its journal position for deduplicated reporting
/// to a promoted Lead Daemon (ADR 0055).
///
/// Blocks; callers run this inside a blocking policy.
#[expect(
    clippy::disallowed_methods,
    reason = "scans local run folders inside owner.blocking, never on an async worker"
)]
pub(crate) fn scan_volume_journaled_usage(
    home: &Home,
    product_version: &goodfetch_protocol::connection::ProductVersion,
    recorded_at: &str,
    limit_scope_readers: &[LimitScopeReader],
) -> Vec<JournaledUsageReport> {
    let runs_dir = home.runs(product_version);
    let Ok(entries) = std::fs::read_dir(&runs_dir) else {
        return Vec::new();
    };
    let daemon_line = product_version.line().to_string();
    let mut reports = Vec::new();
    for entry in entries.flatten() {
        let run_file = entry.path().join(RUN_FILE);
        if !run_file.is_file() {
            continue;
        }
        let Ok(conn) = open_reader(&run_file, None) else {
            continue;
        };
        let Ok(held) = crate::checkpoint::read(&conn, &run_file) else {
            continue;
        };
        let journal_position = held.position.journal_position;
        let mut scopes = vec![
            LimitScope {
                kind: INSTALL.to_owned(),
                id: String::new(),
            },
            LimitScope {
                kind: PERSON.to_owned(),
                id: CALLER.to_owned(),
            },
            LimitScope {
                kind: RUN.to_owned(),
                id: held.run_id.clone(),
            },
            LimitScope {
                kind: DAEMON.to_owned(),
                id: daemon_line.clone(),
            },
        ];
        for reader in limit_scope_readers {
            if let Ok(extra) = reader(&conn) {
                scopes.extend(extra);
            }
        }
        let Ok(mut stmt) = conn.prepare_cached(
            "SELECT usage_kind, currency, amount FROM usage_totals ORDER BY usage_kind, currency",
        ) else {
            continue;
        };
        let Ok(rows) = stmt.query_map([], |row| {
            let kind: String = row.get(0)?;
            let currency: String = row.get(1)?;
            let amount = u64::try_from(row.get::<_, i64>(2)?).unwrap_or(0);
            Ok((kind, (!currency.is_empty()).then_some(currency), amount))
        }) else {
            continue;
        };
        for row in rows.flatten() {
            let (usage_kind, currency, amount) = row;
            if amount == 0 {
                continue;
            }
            reports.push(JournaledUsageReport {
                run_id: held.run_id.clone(),
                journal_position,
                usage_kind,
                currency,
                amount,
                scopes: scopes.clone(),
                recorded_at: recorded_at.to_owned(),
            });
        }
    }
    reports
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::group::{
        BackupAuthority, BackupMemberWatermark, BackupSlice, BackupSliceState, BackupUsageLedger,
        GROUP_BACKUP_VERSION, GroupBackupDocument, JournaledUsageReport, LeadEpoch,
    };
    use goodfetch_protocol::run::{LimitScope, LimitSetter, Period, PeriodLength};
    use goodfetch_protocol::usage::{Limit, REQUESTS};
    use jiff::Timestamp;
    use secrecy::SecretString;

    use super::{parse_and_validate_backup, serialize_backup, unwrap_ca_key, wrap_ca_key};
    use crate::group::leadership::{LeadRefusal, Leadership};
    use crate::group::store;
    use crate::ledger::Ledger;
    use crate::tasks::{BlockingPolicy, TaskOwner};
    use crate::user_store::UserStore;

    fn sample_backup_doc() -> GroupBackupDocument {
        let now = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_hours(491_001);
        GroupBackupDocument {
            format_version: GROUP_BACKUP_VERSION,
            backup_id: "e1-1767603600000".to_owned(),
            created_at: now,
            lead_name: "lead".to_owned(),
            lead_epoch: LeadEpoch::new(1),
            product: Product::Collie,
            product_version: ProductVersion::parse("0.1.0").unwrap(),
            authority: BackupAuthority {
                name: "goodfetch-group-ca".to_owned(),
                wrapped_key: "AAAA".to_owned(),
                key_reference: "env:GOODFETCH_TEST_KEK".to_owned(),
                certificate: "AAAA".to_owned(),
                lists_issued: 0,
            },
            members: Vec::new(),
            certificates: Vec::new(),
            revocations: "AAAA".to_owned(),
            replicated_stores: Vec::new(),
            usage_ledger: BackupUsageLedger::default(),
            run_index: Vec::new(),
            audit_head: None,
            audit_entries: Vec::new(),
            saved_identities: Vec::new(),
            pending_erasures: Vec::new(),
            member_watermarks: BTreeMap::new(),
        }
    }

    /// Covers: story:3-113
    #[test]
    fn ca_key_wrap_round_trips_and_rejects_wrong_kek_aad_or_tamper() {
        let kek = SecretString::from("synthetic-shared-kek-value-for-test".to_owned());
        let wrong_kek = SecretString::from("wrong-shared-kek-value-for-test".to_owned());
        let plain = b"synthetic-ca-private-key-pkcs8-der-payload";

        let wrapped = wrap_ca_key("group-ca-1", plain, &kek).unwrap();
        let opened = unwrap_ca_key("group-ca-1", &wrapped, &kek).unwrap();
        assert_eq!(&*opened, plain);

        assert!(unwrap_ca_key("group-ca-1", &wrapped, &wrong_kek).is_err());
        assert!(unwrap_ca_key("group-ca-other", &wrapped, &kek).is_err());

        let mut tampered = wrapped.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0xff;
        assert!(unwrap_ca_key("group-ca-1", &tampered, &kek).is_err());
    }

    /// Covers: story:3-113
    #[test]
    fn parse_and_validate_backup_accepts_same_version_and_refuses_incompatible() {
        let doc = sample_backup_doc();
        let bytes = serialize_backup(&doc).unwrap();
        let decoded = parse_and_validate_backup(&bytes).unwrap();
        assert_eq!(decoded.backup_id, doc.backup_id);

        // Under preview major 0 (ADR 0066), an older preview minor is refused
        // until upgraded.
        let mut older_preview = doc.clone();
        older_preview.format_version =
            goodfetch_protocol::catalog::ProtocolVersion { major: 0, minor: 0 };
        let err =
            parse_and_validate_backup(&serialize_backup(&older_preview).unwrap()).unwrap_err();
        assert_eq!(err.code(), "format_version_unsupported");

        let mut newer_minor = doc.clone();
        newer_minor.format_version = goodfetch_protocol::catalog::ProtocolVersion {
            major: GROUP_BACKUP_VERSION.major,
            minor: GROUP_BACKUP_VERSION.minor + 1,
        };
        let err = parse_and_validate_backup(&serialize_backup(&newer_minor).unwrap()).unwrap_err();
        assert_eq!(err.code(), "format_version_unsupported");

        let mut newer_major = doc;
        newer_major.format_version = goodfetch_protocol::catalog::ProtocolVersion {
            major: GROUP_BACKUP_VERSION.major + 1,
            minor: 0,
        };
        let err = parse_and_validate_backup(&serialize_backup(&newer_major).unwrap()).unwrap_err();
        assert_eq!(err.code(), "format_version_unsupported");
    }

    /// Covers: story:3-113
    #[test]
    fn promoted_lead_blocks_membership_changes_until_previous_majority_records_epoch() {
        let mut lead = Leadership::promoted(
            "worker-a",
            LeadEpoch::new(2),
            vec![
                "lead".to_owned(),
                "worker-a".to_owned(),
                "worker-b".to_owned(),
            ],
        );
        // Even after operator hand confirmation, membership changes stay blocked
        // until a majority (2 of 3) of the previous membership records epoch 2.
        lead.confirm_by_operator().unwrap();
        assert!(lead.can_act().is_ok());
        assert_eq!(
            lead.can_change_membership().unwrap_err(),
            LeadRefusal::MembershipBlocked {
                lead_epoch: LeadEpoch::new(2),
                recorded_by: 1,
                previous_total: 3,
            }
        );

        // Once worker-b records epoch 2 (2 of 3 previous members), membership changes unblock.
        lead.record_peer_exchange("worker-b", LeadEpoch::new(2));
        assert_eq!(lead.can_change_membership().unwrap(), LeadEpoch::new(2));

        // Demoting clears lead status.
        assert!(lead.demote());
        assert_eq!(lead.can_act().unwrap_err(), LeadRefusal::NotLead);
    }

    /// Covers: story:3-113
    #[test]
    fn retained_slices_charges_and_writebacks_persist_until_covering_backup_watermark() {
        goodfetch_runtime::current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async {
                let dir = tempfile::tempdir().unwrap();
                let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
                let store = UserStore::open(
                    dir.path().join("group.sqlite"),
                    &store::STORE,
                    None,
                    Arc::clone(&owner),
                );
                let slice = BackupSlice {
                    slice_id: 7,
                    limit_id: 1,
                    period_start: "2026-01-05T00:00:00Z".to_owned(),
                    run_id: "run-1".to_owned(),
                    run_epoch: 1,
                    run_folder: "/tmp/run-1".to_owned(),
                    size: 50,
                    charged: None,
                    state: BackupSliceState::Held,
                    taken_at: "2026-01-05T09:00:00Z".to_owned(),
                };
                let s1 = store::record_retained_slice(&store, &slice).await.unwrap();
                let c1 = store::record_retained_charge(&store, 7, 12).await.unwrap();
                let w1 = store::record_retained_writeback(
                    &store,
                    "shop-account".to_owned(),
                    "c2VhbGVk".to_owned(),
                )
                .await
                .unwrap();

                let retained = store::load_retained_state(&store).await.unwrap();
                assert_eq!(retained.slices.len(), 1);
                assert_eq!(retained.charges.len(), 1);
                assert_eq!(retained.writebacks.len(), 1);

                store::trim_retained_to_watermark(
                    &store,
                    "e1-1".to_owned(),
                    BackupMemberWatermark {
                        audit_sequence: 0,
                        ledger_sequence: s1.max(c1),
                        writeback_sequence: w1,
                    },
                )
                .await
                .unwrap();

                let after = store::load_retained_state(&store).await.unwrap();
                assert_eq!(after.slices.len(), 0);
                assert_eq!(after.charges.len(), 0);
                assert_eq!(after.writebacks.len(), 0);
                owner.stop().await;
            });
    }

    /// Covers: story:3-113
    #[test]
    fn ledger_deduplicates_journaled_usage_by_run_and_journal_position() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::at(dir.path().join("usage-ledger.sqlite"), None);
        let now: Timestamp = "2026-01-05T09:00:00Z".parse().unwrap();
        let scope = LimitScope {
            kind: "daemon".to_owned(),
            id: "0.1".to_owned(),
        };
        ledger
            .add_limit(
                &Limit {
                    scope: scope.clone(),
                    usage_kind: REQUESTS.to_owned(),
                    currency: None,
                    period: Some(Period {
                        every: PeriodLength::Day,
                        time_zone: "UTC".to_owned(),
                    }),
                    amount: 100,
                    must_understand: true,
                    set_by: LimitSetter::Person,
                },
                now,
            )
            .unwrap();

        let report = JournaledUsageReport {
            run_id: "vol-run-1".to_owned(),
            journal_position: 4,
            usage_kind: REQUESTS.to_owned(),
            currency: None,
            amount: 15,
            scopes: vec![scope],
            recorded_at: now.to_string(),
        };
        assert_eq!(
            ledger
                .report_journaled_usage(std::slice::from_ref(&report))
                .unwrap(),
            1
        );
        // Re-reporting the same (run_id, journal_position) is deduplicated (0 new rows).
        assert_eq!(ledger.report_journaled_usage(&[report]).unwrap(), 0);
        let snap = ledger.snapshot_for_backup().unwrap();
        assert_eq!(snap.reported_usage.len(), 1);
        assert_eq!(snap.reported_usage[0].amount, 15);
    }

    /// Regression for S2: member-local ledger sequences keep slices and charges
    /// in one member-originated sequence space independent of global `slice_id`.
    /// Covers: story:3-113
    #[test]
    fn retained_watermark_uses_member_sequence_not_global_slice_id() {
        goodfetch_runtime::current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async {
                let dir = tempfile::tempdir().unwrap();
                let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
                let store = UserStore::open(
                    dir.path().join("group.sqlite"),
                    &store::STORE,
                    None,
                    Arc::clone(&owner),
                );
                let make_slice = |slice_id: i64| BackupSlice {
                    slice_id,
                    limit_id: 1,
                    period_start: "2026-01-05T00:00:00Z".to_owned(),
                    run_id: "run-1".to_owned(),
                    run_epoch: 1,
                    run_folder: "/tmp/run-1".to_owned(),
                    size: 50,
                    charged: None,
                    state: BackupSliceState::Held,
                    taken_at: "2026-01-05T09:00:00Z".to_owned(),
                };
                // Simulate global slice_ids far above the member's local sequence space.
                let seq1 = store::next_ledger_sequence(&store).await.unwrap();
                store::record_retained_slice_at(&store, seq1, &make_slice(500))
                    .await
                    .unwrap();
                let seq2 = store::next_ledger_sequence(&store).await.unwrap();
                store::record_retained_charges_at(&store, seq2, vec![(500, 12)])
                    .await
                    .unwrap();
                let seq3 = store::next_ledger_sequence(&store).await.unwrap();
                store::record_retained_slice_at(&store, seq3, &make_slice(501))
                    .await
                    .unwrap();
                assert_eq!((seq1, seq2, seq3), (1, 2, 3));

                // Trimming to watermark ledger_sequence = seq2 deletes seq1 & seq2
                // while preserving the uncovered slice at seq3!
                store::trim_retained_to_watermark(
                    &store,
                    "e1-2".to_owned(),
                    BackupMemberWatermark {
                        audit_sequence: 0,
                        ledger_sequence: seq2,
                        writeback_sequence: 0,
                    },
                )
                .await
                .unwrap();

                let after = store::load_retained_state(&store).await.unwrap();
                assert_eq!(after.slices.len(), 1);
                assert_eq!(after.slices[0].sequence, seq3);
                assert_eq!(after.slices[0].slice.slice_id, 501);
                assert_eq!(after.charges.len(), 0);
                owner.stop().await;
            });
    }

    /// Regression for S3: `switch_lead` refuses equal `lead_epoch` when naming
    /// a different Lead Daemon, keeping the active Lead Daemon's authority intact.
    /// Covers: story:3-113
    #[test]
    fn switch_lead_rejects_equal_epoch_for_different_lead() {
        goodfetch_runtime::current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async {
                let dir = tempfile::tempdir().unwrap();
                let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
                let store = UserStore::open(
                    dir.path().join("group.sqlite"),
                    &store::STORE,
                    None,
                    Arc::clone(&owner),
                );
                let now =
                    std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_hours(491_001);
                let mut authority = crate::group::GroupAuthority::create(now).unwrap();
                let lead_name = crate::group::GroupMemberName::new("lead").unwrap();
                let kept = crate::group::identity::KeptIdentity::lead(
                    &mut authority,
                    &lead_name,
                    "127.0.0.1:9443".to_owned(),
                    now,
                )
                .unwrap();
                store::form(&store, authority.kept(), kept, now)
                    .await
                    .unwrap();

                // Equal epoch naming a different lead MUST be rejected as Stale!
                let outcome = store::switch_lead(
                    &store,
                    "attacker".to_owned(),
                    "127.0.0.1:9999".to_owned(),
                    LeadEpoch::new(1),
                )
                .await
                .unwrap();
                assert!(
                    matches!(outcome, store::SwitchLeadOutcome::Stale(_)),
                    "equal epoch for different lead must be rejected: {outcome:?}"
                );
                assert!(
                    store::authority(&store).await.unwrap().is_some(),
                    "active Lead Daemon authority must stay intact"
                );

                // Admitting epoch 2 via `hello` before `group.promotion.notify`
                // raises `highest` without binding epoch 2 to the old lead, so
                // the promoted lead at epoch 2 still switches cleanly.
                assert_eq!(
                    store::admit_epoch(&store, LeadEpoch::new(2))
                        .await
                        .unwrap()
                        .unwrap(),
                    LeadEpoch::new(2)
                );
                let outcome = store::switch_lead(
                    &store,
                    "worker-a".to_owned(),
                    "127.0.0.1:9444".to_owned(),
                    LeadEpoch::new(2),
                )
                .await
                .unwrap();
                assert!(
                    matches!(
                        outcome,
                        store::SwitchLeadOutcome::Switched {
                            epoch,
                            was_lead: true,
                        } if epoch == LeadEpoch::new(2)
                    ),
                    "higher epoch must switch lead: {outcome:?}"
                );
                assert!(store::authority(&store).await.unwrap().is_none());

                // Once epoch 2 is bound to `worker-a`, a different lead at
                // equal epoch 2 MUST be rejected as Stale!
                let hijacked = store::switch_lead(
                    &store,
                    "worker-b".to_owned(),
                    "127.0.0.1:9445".to_owned(),
                    LeadEpoch::new(2),
                )
                .await
                .unwrap();
                assert!(
                    matches!(hijacked, store::SwitchLeadOutcome::Stale(_)),
                    "equal bound epoch for different lead must be rejected: {hijacked:?}"
                );
                owner.stop().await;
            });
    }

    /// Regression for S5: `report_journaled_usage` never wildcard-matches empty
    /// scopes and reconciles against existing `slices` to prevent double-counting.
    /// Covers: story:3-113
    #[test]
    fn report_journaled_usage_requires_matching_scope_and_reconciles_existing_slices() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::at(dir.path().join("usage-ledger.sqlite"), None);
        let now: Timestamp = "2026-01-05T09:00:00Z".parse().unwrap();
        let scope_a = LimitScope {
            kind: "daemon".to_owned(),
            id: "0.1".to_owned(),
        };
        let scope_b = LimitScope {
            kind: "run".to_owned(),
            id: "other-run".to_owned(),
        };
        for scope in [&scope_a, &scope_b] {
            ledger
                .add_limit(
                    &Limit {
                        scope: scope.clone(),
                        usage_kind: REQUESTS.to_owned(),
                        currency: None,
                        period: Some(Period {
                            every: PeriodLength::Day,
                            time_zone: "UTC".to_owned(),
                        }),
                        amount: 100,
                        must_understand: true,
                        set_by: LimitSetter::Person,
                    },
                    now,
                )
                .unwrap();
        }

        // Empty scopes MUST NOT wildcard-charge any Limit!
        let empty_scope_report = JournaledUsageReport {
            run_id: "vol-run-empty".to_owned(),
            journal_position: 1,
            usage_kind: REQUESTS.to_owned(),
            currency: None,
            amount: 25,
            scopes: Vec::new(),
            recorded_at: now.to_string(),
        };
        assert_eq!(
            ledger
                .report_journaled_usage(&[empty_scope_report])
                .unwrap(),
            0
        );
        assert_eq!(ledger.snapshot_for_backup().unwrap().slices.len(), 0);

        // Existing slice for (limit 1, period, run-1) already charged 40.
        let snap_limits = ledger.snapshot_for_backup().unwrap().limits;
        let limit_a = snap_limits.iter().find(|l| l.scope == scope_a).unwrap().id;
        let period_start = "2026-01-05T00:00:00Z".to_owned();
        ledger
            .apply_retained_slice(&BackupSlice {
                slice_id: 1,
                limit_id: limit_a,
                period_start: period_start.clone(),
                run_id: "run-1".to_owned(),
                run_epoch: 1,
                run_folder: "/tmp/run-1".to_owned(),
                size: 50,
                charged: Some(40),
                state: BackupSliceState::Returned,
                taken_at: now.to_string(),
            })
            .unwrap();

        // Reporting cumulative journaled amount = 50 must only insert delta = 10
        // (total 50, NOT 40 + 50 = 90) and leave unrelated scope_b untouched!
        let report = JournaledUsageReport {
            run_id: "run-1".to_owned(),
            journal_position: 2,
            usage_kind: REQUESTS.to_owned(),
            currency: None,
            amount: 50,
            scopes: vec![scope_a],
            recorded_at: now.to_string(),
        };
        assert_eq!(ledger.report_journaled_usage(&[report]).unwrap(), 1);
        let snap = ledger.snapshot_for_backup().unwrap();
        let charged_a: u64 = snap
            .slices
            .iter()
            .filter(|s| s.limit_id == limit_a)
            .filter_map(|s| s.charged)
            .sum();
        assert_eq!(
            charged_a, 50,
            "must reconcile delta without double-counting"
        );
        assert!(
            snap.slices.iter().all(|s| s.limit_id == limit_a),
            "unrelated scope_b must receive zero charges"
        );
    }

    /// Regression for S10: Audit restore rejects tampered hash chains and
    /// mismatched `audit_head`, and `SavedIdentityStore` restore rejects
    /// `raw.name != record.name`.
    /// Covers: story:3-113
    #[test]
    fn backup_restore_rejects_tampered_audit_chain_and_mismatched_saved_identity_name() {
        goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let dir = tempfile::tempdir().unwrap();
                let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
                let audit = crate::audit::AuditLog::of(
                    &crate::home::Home::new(dir.path().to_path_buf()),
                    None,
                    Arc::clone(&owner),
                );
                let bad_entry = goodfetch_protocol::audit::ExportedAuditEntry {
                    entry: goodfetch_protocol::audit::AuditEntry {
                        sequence: 1,
                        time: std::time::SystemTime::UNIX_EPOCH,
                        actor: goodfetch_protocol::audit::Actor::Engine,
                        surface: None,
                        layer: None,
                        run_id: None,
                        kind: goodfetch_protocol::audit::SECRET_REFERENCE_USED
                            .name
                            .to_owned(),
                        details: serde_json::json!({}),
                        chained: true,
                        group_member: None,
                    },
                    hash: "0000000000000000000000000000000000000000000000000000000000000000"
                        .to_owned(),
                };
                let head = goodfetch_protocol::group::BackupAuditHead {
                    sequence: 1,
                    hash: bad_entry.hash.clone(),
                    time: std::time::SystemTime::UNIX_EPOCH,
                };
                let err = audit
                    .restore_from_backup(vec![bad_entry], Some(head), BTreeMap::new())
                    .await
                    .unwrap_err();
                assert!(
                    err.to_string().contains("broken at sequence 1"),
                    "tampered audit chain must be refused: {err}"
                );

                let store = crate::saved_identities::SavedIdentityStore::of(
                    dir.path().join("saved-identities.sqlite"),
                    dir.path().join("saved-identities.lock"),
                    &ProductVersion::parse("0.1.0").unwrap(),
                    None,
                    Arc::clone(&owner),
                );
                let mismatched_raw = serde_json::json!({
                    "name": "victim-account",
                    "access_mode": "managed",
                    "identity_seed": 1,
                    "browser_family": "chromium",
                    "was_lent": 0,
                    "domains": "[]",
                    "domain_expiries": "{}",
                    "cookie_count": 0,
                    "origin_count": 0,
                    "created_at": "2026-01-05T09:00:00Z",
                    "updated_at": "2026-01-05T09:00:00Z",
                    "last_used_at": "2026-01-05T09:00:00Z",
                    "wrapped_key_base64": "AAAA",
                    "key_reference": "env:K",
                    "sealed_payload_base64": "AAAA"
                });
                let err = store
                    .restore_from_backup(&[goodfetch_protocol::group::BackupSavedIdentity {
                        name: "declared-name".to_owned(),
                        sealed_record_base64: data_encoding::BASE64
                            .encode(mismatched_raw.to_string().as_bytes()),
                    }])
                    .await
                    .unwrap_err();
                assert!(
                    err.to_string().contains("does not match sealed row name"),
                    "mismatched saved identity name must be refused: {err}"
                );
                owner.stop().await;
            });
    }
}
