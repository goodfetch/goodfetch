//! Lead Daemon promotion from a Group backup (`group promote --from-backup`)
//! and graceful Lead Daemon demotion (`group demote`, ADR 0055, issue 246).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use data_encoding::{BASE64, HEXLOWER};
use goodfetch_protocol::audit::{Actor, GROUP_LEAD_PROMOTED};
use goodfetch_protocol::group::{
    GROUP_LEAD_INFO, GroupBackupDocument, GroupDemoteParams, GroupDemoted, GroupPromoteParams,
    GroupPromoted, LeadEpoch, NOT_IN_A_GROUP, PEER_PROTOCOL_VERSION, PeerLeadInfoParams,
    PeerLeadInfoResult,
};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use rustls::pki_types::{CertificateDer, CertificateRevocationListDer, PrivatePkcs8KeyDer};
use serde_json::json;

use super::{LeadStartup, PeerHost, Peering, start_with_startup};
use crate::audit::Origin;
use crate::call_error::CallError;
use crate::clock::Clock;
use crate::engine_context::EngineContext;
use crate::group::authority::{GroupAuthority, GroupMemberName, KeptAuthority};
use crate::group::backup::{
    read_backup_location, resolve_shared_kek, scan_volume_journaled_usage, unwrap_ca_key,
};
use crate::group::errors::{former_lead_running, internal, store_failed};
use crate::group::identity::KeptIdentity;
use crate::group::kubernetes::{KubernetesClient, KubernetesConfig};
use crate::group::leadership::OPERATOR_CONFIRM_WARNING;
use crate::group::peer_tls::key_hash_of;
use crate::group::store;
use crate::product::Identity;
use crate::settings::Resolved;
use crate::transport::listen_peer;
use crate::user_store::UserStore;

/// Promotes this Group member to Lead Daemon from a Group backup (ADR 0055).
pub(in crate::group) async fn promote_from_backup(
    host: PeerHost,
    identity: Identity,
    store: UserStore,
    params: GroupPromoteParams,
) -> Result<GroupPromoted, CallError> {
    let engine = &host.engine;
    let Some((kept, current_epoch)) = store::identity(&store)
        .await
        .map_err(|error| store_failed(&error))?
    else {
        return Err(CallError::new(
            &NOT_IN_A_GROUP,
            "This Daemon belongs to no Daemon group; only a Group member can be promoted from a Group backup.",
            &(),
        ));
    };

    let settings_snapshot = engine.settings().snapshot().await;
    let resolved = settings_snapshot
        .resolved()
        .map_err(|error| internal(&error))?;
    let clock = engine.clock();
    let blocking = engine.owner().blocking_threads();
    let k8s_cfg = KubernetesConfig::from_settings(resolved, engine.environment(), &kept.name);
    if !params.former_lead_stopped && k8s_cfg.is_none() {
        return Err(former_lead_running(
            "Promotion requires confirming that the former Lead Daemon is stopped (`--former-lead-stopped`).",
        ));
    }

    // Read & validate the backup format version (ADR 0066).
    let backup = read_backup_location(
        &params.from_backup,
        engine,
        resolved,
        clock,
        blocking.clone(),
    )
    .await?;
    validate_backup_for_member(&backup, &identity, &kept, current_epoch)?;
    let opening_timeout = engine.waits().await.peer_opening_timeout;
    verify_former_lead_before_promotion(
        k8s_cfg,
        &backup,
        &identity,
        &kept,
        current_epoch,
        params.former_lead_force_deleted,
        clock,
        opening_timeout,
        blocking,
    )
    .await?;
    let (authority, revocations) =
        decode_backup_authority(engine, resolved, &backup, &kept, clock).await?;

    let new_epoch = LeadEpoch::new(current_epoch.max(backup.lead_epoch).get() + 1);
    restore_lead_stores(engine, &backup, &kept.name, new_epoch, clock).await?;

    let new_identity = store::restore_from_promotion(
        &store,
        store::PromotionRestore {
            authority,
            new_epoch,
            backup_epoch: backup.lead_epoch,
            backup_id: backup.backup_id.clone(),
            previous_lead_name: backup.lead_name.clone(),
            revocations,
            members: backup.members.clone(),
            certificates: backup.certificates.clone(),
            replicated_stores: backup.replicated_stores.clone(),
            pending_erasures: backup.pending_erasures.clone(),
        },
    )
    .await
    .map_err(|error| store_failed(&error))?;

    let runs = host.runs.clone();
    let engine = host.engine.clone();
    let peering =
        restart_as_promoted_lead(host, &identity, &store, &new_identity, &backup, new_epoch)
            .await?;
    finish_promoted_lead(
        &engine,
        &runs,
        &store,
        &peering,
        new_identity,
        &identity,
        backup,
        params.confirm,
        clock,
    )
    .await
}

/// Stops the old member peer listener and restarts it as the promoted Lead
/// Daemon at `new_epoch`.
async fn restart_as_promoted_lead(
    host: PeerHost,
    identity: &Identity,
    store: &UserStore,
    new_identity: &KeptIdentity,
    backup: &GroupBackupDocument,
    new_epoch: LeadEpoch,
) -> Result<Arc<Peering>, CallError> {
    let engine = host.engine.clone();
    super::stop(&engine).await;
    let listener = listen_peer(&new_identity.peer_address)
        .await
        .map_err(|error| internal(&error))?;
    let previous_members: Vec<String> = backup.members.iter().map(|m| m.name.clone()).collect();
    let recovery = store::load_promotion_recovery(store)
        .await
        .map_err(|error| store_failed(&error))?;

    let peering = start_with_startup(
        host,
        identity.clone(),
        store.clone(),
        listener,
        new_identity,
        new_epoch,
        previous_members,
        LeadStartup::PromotedFresh {
            recovery,
            defer_initial_notify: true,
        },
    )
    .await
    .map_err(|error| internal(&error))?;
    engine.settings().refresh().await;

    Ok(peering)
}

#[expect(
    clippy::too_many_arguments,
    reason = "applies local retained usage, notifies peers, confirms lead epoch, and builds GroupPromoted"
)]
async fn finish_promoted_lead(
    engine: &EngineContext,
    runs: &crate::runs::Runs,
    store: &UserStore,
    peering: &Arc<Peering>,
    new_identity: KeptIdentity,
    identity: &Identity,
    backup: GroupBackupDocument,
    confirm: bool,
    clock: Clock,
) -> Result<GroupPromoted, CallError> {
    apply_own_retained_and_volume_usage(engine, runs, store, identity, clock).await;
    peering
        .notify_promotion_peers_once(Some(&backup.lead_name))
        .await;

    if peering.kubernetes_client().await.is_some() {
        let _ = peering.confirm_kubernetes_once().await;
    }

    if confirm && peering.is_unconfirmed() {
        let _ = peering.confirm_by_operator()?;
    }

    let status = peering.lead_status()?;
    let (re_reporting_complete, re_reported_members) = peering.re_reporting.snapshot();
    Ok(GroupPromoted {
        name: new_identity.name,
        lead_epoch: status.lead_epoch,
        backup_id: backup.backup_id,
        confirmed: status.confirmed,
        confirmed_by_operator: status.confirmed_by_operator,
        re_reporting_complete,
        re_reported_members,
        warning: status
            .confirmed_by_operator
            .then(|| OPERATOR_CONFIRM_WARNING.to_owned()),
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "checks either Kubernetes pod clearance or non-Kubernetes former lead stop before promotion"
)]
async fn verify_former_lead_before_promotion(
    k8s_cfg: Option<KubernetesConfig>,
    backup: &GroupBackupDocument,
    identity: &Identity,
    kept: &KeptIdentity,
    current_epoch: LeadEpoch,
    force_deleted: bool,
    clock: Clock,
    opening_timeout: std::time::Duration,
    blocking: crate::tasks::BlockingThreads,
) -> Result<(), CallError> {
    if let Some(cfg) = k8s_cfg {
        if backup.lead_name != kept.name {
            let client = KubernetesClient::new(cfg, clock, blocking);
            client
                .verify_former_lead_cleared(&backup.lead_name, force_deleted)
                .await?;
        }
        Ok(())
    } else {
        ensure_former_lead_stopped(
            backup,
            identity,
            kept,
            current_epoch,
            clock,
            opening_timeout,
        )
        .await
    }
}

fn validate_backup_for_member(
    backup: &GroupBackupDocument,
    identity: &Identity,
    kept: &KeptIdentity,
    current_epoch: LeadEpoch,
) -> Result<(), CallError> {
    if GroupMemberName::new(&backup.lead_name).is_err() {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!(
                "Group backup `{}` has an invalid lead_name `{}`.",
                backup.backup_id, backup.lead_name
            ),
        ));
    }
    if backup.product != identity.product {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!(
                "Group backup belongs to Product `{:?}`, not `{:?}`.",
                backup.product, identity.product
            ),
        ));
    }
    if i64::try_from(backup.authority.lists_issued).is_err() {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!(
                "Group backup `{}` has an out-of-range authority.lists_issued value.",
                backup.backup_id
            ),
        ));
    }
    let next_epoch = current_epoch
        .max(backup.lead_epoch)
        .get()
        .checked_add(1)
        .and_then(|epoch| i64::try_from(epoch).ok());
    if i64::try_from(backup.lead_epoch.get()).is_err() || next_epoch.is_none() {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!(
                "Group backup `{}` has an out-of-range lead_epoch.",
                backup.backup_id
            ),
        ));
    }

    validate_backup_members_and_records(backup, kept)
}

fn validate_backup_members_and_records(
    backup: &GroupBackupDocument,
    kept: &KeptIdentity,
) -> Result<(), CallError> {
    let mut seen_members = BTreeSet::new();
    for member in &backup.members {
        if GroupMemberName::new(&member.name).is_err() {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!(
                    "Group backup `{}` contains an invalid member name `{}`.",
                    backup.backup_id, member.name
                ),
            ));
        }
        if !seen_members.insert(member.name.as_str()) {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!(
                    "Group backup `{}` contains duplicate member `{}`.",
                    backup.backup_id, member.name
                ),
            ));
        }
    }
    if !seen_members.contains(kept.name.as_str()) {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!(
                "This Group member `{}` is not listed in Group backup `{}`.",
                kept.name, backup.backup_id
            ),
        ));
    }

    let mut seen_serials = BTreeSet::new();
    for cert in &backup.certificates {
        if GroupMemberName::new(&cert.name).is_err() {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!(
                    "Group backup `{}` contains a certificate with invalid member name `{}`.",
                    backup.backup_id, cert.name
                ),
            ));
        }
        if cert.serial.is_empty() || HEXLOWER.decode(cert.serial.as_bytes()).is_err() {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!(
                    "Group backup `{}` contains a certificate with invalid hex serial `{}`.",
                    backup.backup_id, cert.serial
                ),
            ));
        }
        if !seen_serials.insert(cert.serial.as_str()) {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!(
                    "Group backup `{}` contains duplicate certificate serial `{}`.",
                    backup.backup_id, cert.serial
                ),
            ));
        }
    }

    for rep in &backup.replicated_stores {
        if rep.version == 0 || i64::try_from(rep.version).is_err() {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!(
                    "Group backup `{}` contains an invalid replicated_stores version {} for `{}`.",
                    backup.backup_id, rep.version, rep.store
                ),
            ));
        }
    }
    Ok(())
}

async fn ensure_former_lead_stopped(
    backup: &GroupBackupDocument,
    identity: &Identity,
    kept: &KeptIdentity,
    current_epoch: LeadEpoch,
    clock: Clock,
    opening_timeout: std::time::Duration,
) -> Result<(), CallError> {
    if backup.lead_name != kept.name
        && let Some(former) = backup.members.iter().find(|m| m.name == backup.lead_name)
    {
        let probe = PeerLeadInfoParams {
            protocol_version: PEER_PROTOCOL_VERSION,
            product: identity.product,
            product_version: identity.product_version.clone(),
            lead_epoch: current_epoch.max(backup.lead_epoch),
        };
        if let Ok(reply) = super::wire::ask_peer::<PeerLeadInfoResult>(
            kept,
            &former.name,
            &former.peer_address,
            clock,
            opening_timeout,
            GROUP_LEAD_INFO,
            &probe,
        )
        .await
            && reply.is_lead
        {
            return Err(former_lead_running(format!(
                "Former Lead Daemon `{}` at `{}` is still running as Lead Daemon: stop it or run `group demote` on it first.",
                former.name, former.peer_address
            )));
        }
    }
    Ok(())
}

async fn decode_backup_authority(
    engine: &EngineContext,
    resolved: &Resolved,
    backup: &GroupBackupDocument,
    kept: &KeptIdentity,
    clock: Clock,
) -> Result<(KeptAuthority, CertificateRevocationListDer<'static>), CallError> {
    let ca_cert_der = BASE64
        .decode(backup.authority.certificate.as_bytes())
        .map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!("Group backup CA certificate is invalid base64: {error}"),
            )
        })?;
    if ca_cert_der.as_slice() != kept.authority.as_ref() {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            "Group backup CA certificate does not match this Daemon group's certificate authority.",
        ));
    }
    let expected_hash = key_hash_of(&kept.authority)
        .ok_or_else(|| internal(&"kept group certificate authority is not a valid certificate"))?;
    let (_, kek) =
        resolve_shared_kek(engine, resolved, Some(&backup.authority.key_reference)).await?;
    let wrapped_ca = BASE64
        .decode(backup.authority.wrapped_key.as_bytes())
        .map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!("Group backup CA wrapped_key is invalid base64: {error}"),
            )
        })?;
    let ca_key_der = unwrap_ca_key(&backup.authority.name, &wrapped_ca, &kek).map_err(|_| {
        CallError::protocol(
            ProtocolFailure::InvalidParams,
            "Could not unwrap the Group backup's CA key with the shared Secret provider's key-encryption key.",
        )
    })?;
    let revocations_der = BASE64
        .decode(backup.revocations.as_bytes())
        .map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!("Group backup revocations is invalid base64: {error}"),
            )
        })?;
    let authority = KeptAuthority {
        name: backup.authority.name.clone(),
        key: PrivatePkcs8KeyDer::from(ca_key_der.to_vec()),
        certificate: CertificateDer::from(ca_cert_der),
        lists_issued: backup.authority.lists_issued,
    };
    let restored = GroupAuthority::restore(authority).map_err(|error| {
        CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!("Group backup CA private key is invalid: {error}"),
        )
    })?;
    if restored.key_hash() != expected_hash {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            "Group backup CA private key does not match this Daemon group's certificate authority.",
        ));
    }
    let revocations = CertificateRevocationListDer::from(revocations_der);
    crate::group::peer_tls::verify_crl_for_authority(&restored, &revocations, clock.wall())
        .map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!(
                    "Group backup revocation list is invalid for this Daemon group's certificate authority: {error}"
                ),
            )
        })?;
    Ok((restored.kept(), revocations))
}

async fn restore_lead_stores(
    engine: &EngineContext,
    backup: &GroupBackupDocument,
    new_lead: &str,
    new_epoch: LeadEpoch,
    clock: Clock,
) -> Result<(), CallError> {
    crate::saved_identities::validate_backup_records(&backup.saved_identities)
        .map_err(|error| CallError::protocol(ProtocolFailure::InvalidParams, error.to_string()))?;
    crate::audit::validate_backup_entries(&backup.audit_entries, backup.audit_head.as_ref())
        .map_err(|error| CallError::protocol(ProtocolFailure::InvalidParams, error))?;

    let ledger = engine.ledger().clone();
    let usage_snapshot = backup.usage_ledger.clone();
    engine
        .owner()
        .blocking(move || ledger.restore_from_backup(&usage_snapshot))
        .await
        .map_err(|error| internal(&error))?;

    for row in &backup.run_index {
        engine
            .run_index()
            .write(row.clone())
            .await
            .map_err(|error| internal(&error))?;
    }

    engine
        .saved_identities()
        .restore_from_backup(&backup.saved_identities)
        .await
        .map_err(|error| internal(&error))?;

    let audit_member_progress: BTreeMap<String, u64> = backup
        .member_watermarks
        .iter()
        .map(|(m, wm)| (m.clone(), wm.audit_sequence))
        .collect();
    engine
        .audit()
        .restore_from_backup(
            backup.audit_entries.clone(),
            backup.audit_head.clone(),
            audit_member_progress,
        )
        .await
        .map_err(|error| internal(&error))?;

    let promotion_details = json!({
        "backup_id": backup.backup_id,
        "previous_lead": backup.lead_name,
        "new_lead": new_lead,
        "lead_epoch": new_epoch.get(),
        "backup_created_at": jiff::Timestamp::try_from(backup.created_at)
            .map(|t| t.to_string())
            .unwrap_or_default(),
        "backup_audit_head_sequence": backup.audit_head.as_ref().map(|h| h.sequence),
        "backup_audit_head_hash": backup.audit_head.as_ref().map(|h| h.hash.clone()),
        "backup_audit_head_time": backup.audit_head.as_ref().and_then(|h| {
            jiff::Timestamp::try_from(h.time).ok().map(|t| t.to_string())
        }),
    });
    engine
        .audit()
        .record(
            &Origin {
                actor: Actor::Engine,
                surface: None,
                layer: None,
                run_id: None,
            },
            &GROUP_LEAD_PROMOTED,
            promotion_details,
            clock.timestamp(),
        )
        .await
        .map_err(|error| internal(&error))?;
    Ok(())
}

async fn apply_own_retained_and_volume_usage(
    engine: &EngineContext,
    runs: &crate::runs::Runs,
    store: &UserStore,
    identity: &Identity,
    clock: Clock,
) {
    if let Ok(own_retained) = store::load_retained_state(store).await {
        if !own_retained.writebacks.is_empty() {
            let records: Vec<goodfetch_protocol::group::BackupSavedIdentity> = own_retained
                .writebacks
                .iter()
                .map(|wb| goodfetch_protocol::group::BackupSavedIdentity {
                    name: wb.name.clone(),
                    sealed_record_base64: wb.sealed_record_base64.clone(),
                })
                .collect();
            let _ = engine
                .saved_identities()
                .restore_from_backup(&records)
                .await;
        }
        let ledger = engine.ledger().clone();
        let home = engine.home().clone();
        let version = identity.product_version.clone();
        let now_ts = clock.timestamp().to_string();
        let readers = runs.limit_scope_readers();
        engine
            .owner()
            .blocking(move || {
                for s in &own_retained.slices {
                    let _ = ledger.apply_retained_slice(&s.slice);
                }
                for c in &own_retained.charges {
                    let _ = ledger.apply_retained_charge(c.slice_id, c.charged);
                }
                let local_usage = scan_volume_journaled_usage(&home, &version, &now_ts, &readers);
                let _ = ledger.report_journaled_usage(&local_usage);
            })
            .await;
    }
}

/// Demotes a reachable Lead Daemon into an ordinary Group member (`group
/// demote`, ADR 0055).
pub(in crate::group) async fn demote_lead(
    host: PeerHost,
    identity: Identity,
    store: UserStore,
    params: GroupDemoteParams,
) -> Result<GroupDemoted, CallError> {
    let engine = host.engine.clone();
    let demoted = if let Some(peering) = super::running(&engine) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let store_clone = store.clone();
        peering
            .run_demotion(Box::new(move || {
                Box::pin(async move {
                    let _ = tx.send(
                        store::demote_to_member(
                            &store_clone,
                            params.new_lead_name,
                            params.new_lead_address,
                            params.lead_epoch,
                        )
                        .await,
                    );
                })
            }))
            .await;
        rx.await
            .map_err(|_| internal(&"demotion task stopped before committing"))?
            .map_err(|error| store_failed(&error))?
    } else {
        store::demote_to_member(
            &store,
            params.new_lead_name,
            params.new_lead_address,
            params.lead_epoch,
        )
        .await
        .map_err(|error| store_failed(&error))?
    };
    let Some((demoted_identity, final_epoch, was_lead)) = demoted else {
        return Err(CallError::new(
            &NOT_IN_A_GROUP,
            "This Daemon belongs to no Daemon group.",
            &(),
        ));
    };

    // Restart peer listener as an ordinary Group member (stops lead tasks &
    // installs GroupMemberLedger authority).
    super::stop(&engine).await;
    let listener = listen_peer(&demoted_identity.peer_address)
        .await
        .map_err(|error| internal(&error))?;
    let _ = super::start(
        host,
        identity,
        store,
        listener,
        &demoted_identity,
        final_epoch,
        Vec::new(),
    )
    .await
    .map_err(|error| internal(&error))?;
    engine.settings().refresh().await;

    Ok(GroupDemoted {
        name: demoted_identity.name,
        lead_epoch: final_epoch,
        was_lead,
    })
}
