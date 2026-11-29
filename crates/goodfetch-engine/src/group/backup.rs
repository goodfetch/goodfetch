//! Group backup serialization, CA key wrapping under the shared Secret
//! provider's key-encryption key, atomic local/object-storage persistence,
//! format-version validation, and local run journaled-Usage scanning
//! (ADRs 0015, 0055 and 0066, issue 246).

use std::io::Write as _;
use std::path::{Path, PathBuf};

use chacha20poly1305::aead::{Aead as _, KeyInit as _, Payload};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use data_encoding::HEXLOWER;
use goodfetch_protocol::formats::{Compatibility, GROUP_BACKUP};
use goodfetch_protocol::group::{GroupBackupDocument, JournaledUsageReport};
use goodfetch_protocol::home::RUN_FILE;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::secret_reference::SecretReference;
use goodfetch_protocol::secrets::{
    RUN_STATE_KEY_REFERENCE, SECRET_PROVIDER_NOT_SHARED, SecretProviderNotSharedDetails,
};
use hkdf::Hkdf;
use hyper::body::Bytes;
use secrecy::zeroize::Zeroizing;
use secrecy::{ExposeSecret as _, SecretString};
use sha2::{Digest as _, Sha256};

use crate::call_error::CallError;
use crate::checkpoint_storage::{Driver as CheckpointStorage, Location};
use crate::clock::Clock;
use crate::durable;
use crate::engine_context::EngineContext;
use crate::home::Home;
use crate::run::format_refusal;
use crate::run_key::KeyError;
use crate::run_state::open_reader;
use crate::secrets::{Purpose, secret_error};
use crate::settings::Resolved;
use crate::tasks::BlockingThreads;

/// First byte of a wrapped CA key blob (`layout ‖ nonce ‖ ciphertext+tag`).
const LAYOUT: u8 = 1;
const KEY_LENGTH: usize = 32;
const NONCE_LENGTH: usize = 24;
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
    let key = derive_wrapping_key(kek);
    let aad = associated_data(authority_name);
    let mut nonce = [0_u8; NONCE_LENGTH];
    getrandom::fill(&mut nonce).map_err(KeyError::NoRandomness)?;
    let ciphertext = XChaCha20Poly1305::new(Key::from_slice(&*key))
        .encrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: ca_key_pkcs8_der,
                aad: &aad,
            },
        )
        .expect("invariant: XChaCha20-Poly1305 seals any CA private key");
    let mut out = Vec::with_capacity(1 + NONCE_LENGTH + ciphertext.len());
    out.push(LAYOUT);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ciphertext);
    Ok(out)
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
    let Some((&LAYOUT, rest)) = wrapped.split_first() else {
        return Err(KeyError::DoesNotOpen);
    };
    let Some((nonce, ciphertext)) = rest.split_at_checked(NONCE_LENGTH) else {
        return Err(KeyError::DoesNotOpen);
    };
    let key = derive_wrapping_key(kek);
    let aad = associated_data(authority_name);
    XChaCha20Poly1305::new(Key::from_slice(&*key))
        .decrypt(
            XNonce::from_slice(nonce),
            Payload {
                msg: ciphertext,
                aad: &aad,
            },
        )
        .map(Zeroizing::new)
        .map_err(|_| KeyError::DoesNotOpen)
}

fn derive_wrapping_key(kek: &SecretString) -> Zeroizing<[u8; KEY_LENGTH]> {
    let mut out = Zeroizing::new([0_u8; KEY_LENGTH]);
    Hkdf::<Sha256>::new(None, kek.expose_secret().as_bytes())
        .expand(CA_WRAPPING_KEY_INFO, out.as_mut_slice())
        .expect("invariant: 32 bytes is a valid HKDF-SHA256 output length");
    out
}

fn associated_data(authority_name: &str) -> Vec<u8> {
    let mut aad = Vec::with_capacity(1 + CA_WRAP_DOMAIN.len() + 4 + authority_name.len());
    aad.push(LAYOUT);
    aad.extend_from_slice(CA_WRAP_DOMAIN);
    let len = u32::try_from(authority_name.len()).expect("invariant: CA name fits u32");
    aad.extend_from_slice(&len.to_be_bytes());
    aad.extend_from_slice(authority_name.as_bytes());
    aad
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
    durable::sync_folder(parent);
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
) -> Vec<JournaledUsageReport> {
    let runs_dir = home.runs(product_version);
    let Ok(entries) = std::fs::read_dir(&runs_dir) else {
        return Vec::new();
    };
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
                scopes: Vec::new(),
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
        BackupAuthority, BackupMemberWatermark, BackupSlice, BackupUsageLedger,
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
                    state: "held".to_owned(),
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
}
