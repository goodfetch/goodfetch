use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::time::Duration;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::group::MemberRoute;
use goodfetch_protocol::point_in_time;
use goodfetch_protocol::run::RunId;
use goodfetch_test_support::TestEnv;
use serde_json::{Value, json};

use super::{Client, attached_on, engine_with, opened, owed, request};
use crate::call_error::CallError;
use crate::composition::{
    Contribution, GroupMembershipContext, GroupMembershipHook, GroupRuntimeHandles,
};
use crate::engine_context::{EngineContext, GroupPeer};
use crate::settings::Resolved;
use crate::sync::Mutex;

/// The reply to `method`, called alone on `client`.
async fn called(client: &mut Client, id: i64, method: &str) -> Value {
    let mut call = request(id, method);
    if method == "group.init" {
        call["params"] = json!({ "name": "lead", "peer_address": "127.0.0.1:0" });
    }
    client.send(&[call]).await;
    owed(client).await.expect("the engine answers the call")
}

/// Covers: `operation:group.init`, `error:group_exists`
#[test]
fn group_init_forms_one_group_at_lead_epoch_one_and_refuses_a_second() {
    let env = TestEnv::new();
    let engine = engine_with(Product::Collie, Some(crate::group::contribution()));

    let (formed, again) = attached_on(&engine, &env, |mut client| async move {
        opened(&mut client).await;
        let formed = called(&mut client, 1, "group.init").await;
        let again = called(&mut client, 2, "group.init").await;
        (formed, again)
    });

    assert_eq!(formed["result"]["lead_epoch"], json!(1));
    let authority_key = formed["result"]["authority_key"].as_str().unwrap();
    assert!(authority_key.starts_with("sha256/"), "{authority_key}");
    assert_eq!(again["error"]["data"]["code"], json!("group_exists"));
}

/// Covers: `error:not_lead_daemon`
#[test]
fn group_token_is_refused_before_a_group_is_formed() {
    let env = TestEnv::new();
    let engine = engine_with(Product::Collie, Some(crate::group::contribution()));

    let refused = attached_on(&engine, &env, |mut client| async move {
        opened(&mut client).await;
        called(&mut client, 1, "group.token").await
    });

    assert_eq!(refused["error"]["data"]["code"], json!("not_lead_daemon"));
}

/// Covers: `operation:group.token`
#[test]
fn group_token_mints_a_thirty_minute_token_for_the_groups_authority() {
    let env = TestEnv::new();
    let engine = engine_with(Product::Collie, Some(crate::group::contribution()));

    let (formed, minted) = attached_on(&engine, &env, |mut client| async move {
        opened(&mut client).await;
        let formed = called(&mut client, 1, "group.init").await;
        let minted = called(&mut client, 2, "group.token").await;
        (formed, minted)
    });

    let minted = &minted["result"];
    let token = minted["token"].as_str().unwrap();
    assert_eq!(token.len(), 64);
    assert!(token.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_eq!(
        minted["expires_at"],
        json!(point_in_time::to_rfc3339(env.start_time() + Duration::from_mins(30)).unwrap())
    );
    assert_eq!(minted["authority_key"], formed["result"]["authority_key"]);
}

/// Helper calling an arbitrary JSON-RPC operation with explicit `params`.
async fn called_with(client: &mut Client, id: i64, method: &str, params: Value) -> Value {
    let mut call = request(id, method);
    call["params"] = params;
    client.send(&[call]).await;
    owed(client).await.expect("the engine answers the call")
}

fn deps_with_kek(env: &TestEnv, kek_env: &str, kek_val: &str) -> crate::engine::Dependencies {
    let mut deps = super::dependencies(env);
    deps.environment.insert(kek_env.into(), kek_val.into());
    deps
}

/// Regression for B1: `group.promote` refuses a backup from a different Daemon
/// group (same member name and KEK, different CA cert) and a backup whose CA
/// certificate matches but whose unwrapped CA private key does not match the
/// group's CA public key, without corrupting `group-store.sqlite`.
///
/// Covers: `story:3-113`
#[test]
fn group_promote_refuses_cross_group_backup_and_mismatched_ca_key() {
    const KEK_ENV: &str = "ENGINE_TEST_GROUP_KEK";
    const KEK_VAL: &str = "shared-test-kek-for-cross-group-promote-check";

    let env_a = TestEnv::new();
    let env_b = TestEnv::new();
    for env in [&env_a, &env_b] {
        let folder = super::per_major(env);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join("configuration.toml"),
            format!(
                "version = \"0.1\"\n\n[settings]\nrun_state.key_reference = \"env:{KEK_ENV}\"\n"
            ),
        )
        .unwrap();
    }

    let engine_a = engine_with(Product::Collie, Some(crate::group::contribution()));
    let engine_b = engine_with(Product::Collie, Some(crate::group::contribution()));

    let backup_a_path = env_a.folder().join("backup-a.json");
    let backup_b_path = env_b.folder().join("backup-b.json");
    let first_backup_dest = backup_a_path.to_str().unwrap().to_owned();
    let second_backup_dest = backup_b_path.to_str().unwrap().to_owned();

    let (auth_a, _): (String, Value) = super::attached_with(
        &engine_a,
        || deps_with_kek(&env_a, KEK_ENV, KEK_VAL),
        |mut client| async move {
            opened(&mut client).await;
            let init = called_with(
                &mut client,
                1,
                "group.init",
                json!({ "name": "worker-a", "peer_address": "127.0.0.1:0" }),
            )
            .await;
            assert!(init.get("result").is_some(), "{init}");
            let auth_key = init["result"]["authority_key"].as_str().unwrap().to_owned();
            let backed = called_with(
                &mut client,
                2,
                "group.backup",
                json!({ "destination": first_backup_dest }),
            )
            .await;
            assert!(backed.get("result").is_some(), "{backed}");
            (auth_key, backed)
        },
    );

    let (auth_b, _): (String, Value) = super::attached_with(
        &engine_b,
        || deps_with_kek(&env_b, KEK_ENV, KEK_VAL),
        |mut client| async move {
            opened(&mut client).await;
            let init = called_with(
                &mut client,
                1,
                "group.init",
                json!({ "name": "worker-a", "peer_address": "127.0.0.1:0" }),
            )
            .await;
            assert!(init.get("result").is_some(), "{init}");
            let auth_key = init["result"]["authority_key"].as_str().unwrap().to_owned();
            let backed = called_with(
                &mut client,
                2,
                "group.backup",
                json!({ "destination": second_backup_dest }),
            )
            .await;
            assert!(backed.get("result").is_some(), "{backed}");
            (auth_key, backed)
        },
    );
    assert_ne!(auth_a, auth_b, "two distinct groups must have distinct CAs");

    // 1. Cross-group backup with same member name (`worker-a`) and same KEK.
    // 2. Backup keeping Group A's CA certificate but carrying Group B's wrapped
    //    CA private key (and matching AAD name so unwrap succeeds).
    let mut doc_a: goodfetch_protocol::group::GroupBackupDocument =
        serde_json::from_slice(&std::fs::read(&backup_a_path).unwrap()).unwrap();
    let doc_b: goodfetch_protocol::group::GroupBackupDocument =
        serde_json::from_slice(&std::fs::read(&backup_b_path).unwrap()).unwrap();
    doc_a.authority.name = doc_b.authority.name;
    doc_a.authority.wrapped_key = doc_b.authority.wrapped_key;
    let bad_key_path = env_a.folder().join("backup-bad-key.json");
    std::fs::write(&bad_key_path, serde_json::to_vec(&doc_a).unwrap()).unwrap();

    let engine_a_promote = engine_with(Product::Collie, Some(crate::group::contribution()));
    let (cross_err, bad_key_err) = super::attached_with(
        &engine_a_promote,
        || deps_with_kek(&env_a, KEK_ENV, KEK_VAL),
        |mut client| async move {
            opened(&mut client).await;
            let cross = called_with(
                &mut client,
                1,
                "group.promote",
                json!({
                    "from_backup": backup_b_path.to_str().unwrap(),
                    "former_lead_stopped": true,
                }),
            )
            .await;
            let bad_key = called_with(
                &mut client,
                2,
                "group.promote",
                json!({
                    "from_backup": bad_key_path.to_str().unwrap(),
                    "former_lead_stopped": true,
                }),
            )
            .await;
            (cross, bad_key)
        },
    );

    assert!(
        cross_err["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("CA certificate does not match")),
        "cross-group backup must be refused: {cross_err}"
    );
    assert!(
        bad_key_err["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("CA private key does not match")),
        "mismatched CA private key must be refused: {bad_key_err}"
    );

    // Group A's authority key in `group-store.sqlite` remains intact.
    let engine_a_check = engine_with(Product::Collie, Some(crate::group::contribution()));
    let minted_after = super::attached_with(
        &engine_a_check,
        || deps_with_kek(&env_a, KEK_ENV, KEK_VAL),
        |mut client| async move {
            opened(&mut client).await;
            called(&mut client, 1, "group.token").await
        },
    );
    assert_eq!(minted_after["result"]["authority_key"], json!(auth_a));
}

/// Regression for B1: `group.promote` pre-validates `saved_identities` and
/// `audit_entries`/`audit_head` before mutating `usage-ledger.sqlite` or
/// `run-index.sqlite`, leaving existing local stores untouched on rejection.
///
/// Covers: `story:3-113`
#[test]
fn group_promote_prevalidates_saved_identities_and_audit_before_mutating_stores() {
    use goodfetch_protocol::run::{
        Lifecycle, LimitScope, LimitSetter, Presence, RunId, RunIndexRow, RunKind, RunOwner, Tags,
    };
    use goodfetch_protocol::usage::{INSTALL, Limit, REQUESTS};

    const KEK_ENV: &str = "ENGINE_TEST_GROUP_KEK_PREVAL";
    const KEK_VAL: &str = "shared-test-kek-for-prevalidation-check";

    let env = TestEnv::new();
    let folder = super::per_major(&env);
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join("configuration.toml"),
        format!("version = \"0.1\"\n\n[settings]\nrun_state.key_reference = \"env:{KEK_ENV}\"\n"),
    )
    .unwrap();
    let engine = engine_with(Product::Collie, Some(crate::group::contribution()));
    let backup_path = env.folder().join("backup-valid.json");
    let backup_dest = backup_path.to_str().unwrap().to_owned();

    super::attached_with(
        &engine,
        || deps_with_kek(&env, KEK_ENV, KEK_VAL),
        |mut client| async move {
            opened(&mut client).await;
            let init = called_with(
                &mut client,
                1,
                "group.init",
                json!({ "name": "worker-a", "peer_address": "127.0.0.1:0" }),
            )
            .await;
            assert!(init.get("result").is_some(), "{init}");
            let backed = called_with(
                &mut client,
                2,
                "group.backup",
                json!({ "destination": backup_dest }),
            )
            .await;
            assert!(backed.get("result").is_some(), "{backed}");
        },
    );

    // Seed a distinct pre-existing Limit and Run index row that must remain
    // untouched when promotion rejects a corrupt backup.
    let ledger_path = env.home().join("usage-ledger.sqlite");
    let ledger = crate::ledger::Ledger::at(ledger_path, None);
    let t0: jiff::Timestamp = "2026-11-27T12:00:00Z".parse().unwrap();
    let sentinel_limit = Limit {
        scope: LimitScope {
            kind: INSTALL.to_owned(),
            id: String::new(),
        },
        usage_kind: REQUESTS.to_owned(),
        currency: None,
        period: None,
        amount: 777,
        must_understand: true,
        set_by: LimitSetter::Person,
    };
    ledger.add_limit(&sentinel_limit, t0).unwrap();

    let run_index_path = super::per_major(&env).join("run-index.sqlite");
    let rt = goodfetch_test_support::runtime();
    let sentinel_run_id = RunId::parse("run-sentinel-pre-promote").unwrap();
    let backup_run_id = RunId::parse("run-from-corrupt-backup").unwrap();
    let make_row = |run_id: RunId, location: &str| RunIndexRow {
        run_id,
        location: location.to_owned(),
        kind: RunKind::Collie,
        needs: Product::Collie,
        tags: Tags::default(),
        lifecycle: Lifecycle::Running,
        verdict: None,
        completeness: None,
        started_at: env.start_time(),
        ended_at: None,
        owner: Some(RunOwner::GroupMember("worker-a".to_owned())),
        presence: Presence::Present,
        progress_message: None,
        stop_reason: None,
        replayed: false,
        run_instance: None,
    };
    rt.block_on(async {
        let owner = std::sync::Arc::new(crate::tasks::TaskOwner::root(
            crate::tasks::BlockingPolicy::Inline,
        ));
        let index = crate::run_index::RunIndex::of(
            run_index_path.clone(),
            &super::version(),
            None,
            std::sync::Arc::clone(&owner),
        );
        index
            .write(make_row(sentinel_run_id.clone(), "runs/sentinel"))
            .await
            .unwrap();
        owner.stop().await;
    });

    let base_doc: goodfetch_protocol::group::GroupBackupDocument =
        serde_json::from_slice(&std::fs::read(&backup_path).unwrap()).unwrap();

    // Backup 1: mismatched saved_identity name (would overwrite ledger & add backup_run_id if not pre-validated).
    let mut bad_saved = base_doc.clone();
    bad_saved
        .run_index
        .push(make_row(backup_run_id.clone(), "runs/from-backup"));
    let mismatched_raw = json!({
        "name": "actual-name",
        "access_mode": "managed",
        "browser_family": "chromium",
        "proxy_bound": 0,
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
        "sealed_payload_base64": "AAAA",
        "sealed_binding_base64": "AAAA"
    });
    bad_saved
        .saved_identities
        .push(goodfetch_protocol::group::BackupSavedIdentity {
            name: "declared-name".to_owned(),
            sealed_record_base64: data_encoding::BASE64
                .encode(mismatched_raw.to_string().as_bytes()),
        });
    let bad_saved_path = env.folder().join("backup-bad-saved.json");
    std::fs::write(&bad_saved_path, serde_json::to_vec(&bad_saved).unwrap()).unwrap();

    // Backup 2: tampered audit chain (would also mutate ledger & run_index if not pre-validated).
    let mut bad_audit = base_doc;
    bad_audit
        .run_index
        .push(make_row(backup_run_id, "runs/from-backup"));
    bad_audit.audit_entries = vec![goodfetch_protocol::audit::ExportedAuditEntry {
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
            details: json!({}),
            chained: true,
            group_member: None,
        },
        hash: "0000000000000000000000000000000000000000000000000000000000000000".to_owned(),
    }];
    bad_audit.audit_head = Some(goodfetch_protocol::group::BackupAuditHead {
        sequence: 1,
        hash: "0000000000000000000000000000000000000000000000000000000000000000".to_owned(),
        time: std::time::SystemTime::UNIX_EPOCH,
    });
    let bad_audit_path = env.folder().join("backup-bad-audit.json");
    std::fs::write(&bad_audit_path, serde_json::to_vec(&bad_audit).unwrap()).unwrap();

    let engine_promote = engine_with(Product::Collie, Some(crate::group::contribution()));
    let (saved_err, audit_err) = super::attached_with(
        &engine_promote,
        || deps_with_kek(&env, KEK_ENV, KEK_VAL),
        |mut client| async move {
            opened(&mut client).await;
            let saved = called_with(
                &mut client,
                1,
                "group.promote",
                json!({
                    "from_backup": bad_saved_path.to_str().unwrap(),
                    "former_lead_stopped": true,
                }),
            )
            .await;
            let audit = called_with(
                &mut client,
                2,
                "group.promote",
                json!({
                    "from_backup": bad_audit_path.to_str().unwrap(),
                    "former_lead_stopped": true,
                }),
            )
            .await;
            (saved, audit)
        },
    );

    assert!(
        saved_err["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("does not match sealed row name")),
        "corrupt saved_identities must be refused: {saved_err}"
    );
    assert!(
        audit_err["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("broken at sequence 1")),
        "tampered audit chain must be refused: {audit_err}"
    );

    // Pre-existing Limit and Run index row must be untouched!
    let limits = ledger.non_redirect_limits().unwrap();
    assert_eq!(limits.len(), 1, "sentinel limit must remain intact");
    assert_eq!(limits[0].amount, 777);

    let rows = rt.block_on(async {
        let owner = std::sync::Arc::new(crate::tasks::TaskOwner::root(
            crate::tasks::BlockingPolicy::Inline,
        ));
        let index = crate::run_index::RunIndex::of(
            run_index_path,
            &super::version(),
            None,
            std::sync::Arc::clone(&owner),
        );
        let rows = index.rows().await.unwrap();
        owner.stop().await;
        rows
    });
    assert_eq!(rows.len(), 1, "only sentinel run row must exist: {rows:?}");
    assert_eq!(rows[0].run_id, sentinel_run_id);
}

/// Regression for disp-B6: `group.promote` refuses an invalid DER CRL (`"AAAA"`),
/// a wrong-CA CRL, a tampered-signature CRL, duplicate `members`, duplicate
/// `certificates` serials, and `u64::MAX` `replicated_stores` version with zero
/// store mutation.
///
/// Covers: `story:3-113`
#[test]
fn group_promote_refuses_invalid_crl_and_group_store_constraints_without_mutating_stores() {
    use goodfetch_protocol::group::{StoredCertificate, StoredReplicatedStore};
    use goodfetch_protocol::run::{
        Lifecycle, LimitScope, LimitSetter, Presence, RunId, RunIndexRow, RunKind, RunOwner, Tags,
    };
    use goodfetch_protocol::usage::{INSTALL, Limit, REQUESTS};

    const KEK_ENV: &str = "ENGINE_TEST_GROUP_KEK_CRL";
    const KEK_VAL: &str = "shared-test-kek-for-crl-and-store-prevalidation";

    let env_a = TestEnv::new();
    let env_b = TestEnv::new();
    for env in [&env_a, &env_b] {
        let folder = super::per_major(env);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join("configuration.toml"),
            format!(
                "version = \"0.1\"\n\n[settings]\nrun_state.key_reference = \"env:{KEK_ENV}\"\n"
            ),
        )
        .unwrap();
    }

    let engine_a = engine_with(Product::Collie, Some(crate::group::contribution()));
    let engine_b = engine_with(Product::Collie, Some(crate::group::contribution()));
    let backup_a_path = env_a.folder().join("backup-a.json");
    let backup_b_path = env_b.folder().join("backup-b.json");
    let dest_a = backup_a_path.to_str().unwrap().to_owned();
    let dest_b = backup_b_path.to_str().unwrap().to_owned();

    let auth_a: String = super::attached_with(
        &engine_a,
        || deps_with_kek(&env_a, KEK_ENV, KEK_VAL),
        |mut client| async move {
            opened(&mut client).await;
            let init = called_with(
                &mut client,
                1,
                "group.init",
                json!({ "name": "worker-a", "peer_address": "127.0.0.1:0" }),
            )
            .await;
            assert!(init.get("result").is_some(), "{init}");
            let auth_key = init["result"]["authority_key"].as_str().unwrap().to_owned();
            let backed = called_with(
                &mut client,
                2,
                "group.backup",
                json!({ "destination": dest_a }),
            )
            .await;
            assert!(backed.get("result").is_some(), "{backed}");
            auth_key
        },
    );
    super::attached_with(
        &engine_b,
        || deps_with_kek(&env_b, KEK_ENV, KEK_VAL),
        |mut client| async move {
            opened(&mut client).await;
            let init = called_with(
                &mut client,
                1,
                "group.init",
                json!({ "name": "worker-a", "peer_address": "127.0.0.1:0" }),
            )
            .await;
            assert!(init.get("result").is_some(), "{init}");
            let backed = called_with(
                &mut client,
                2,
                "group.backup",
                json!({ "destination": dest_b }),
            )
            .await;
            assert!(backed.get("result").is_some(), "{backed}");
        },
    );

    // Seed sentinel Limit + RunIndexRow on Group A that must remain untouched.
    let ledger_path = env_a.home().join("usage-ledger.sqlite");
    let ledger = crate::ledger::Ledger::at(ledger_path, None);
    let t0: jiff::Timestamp = "2026-11-27T12:00:00Z".parse().unwrap();
    ledger
        .add_limit(
            &Limit {
                scope: LimitScope {
                    kind: INSTALL.to_owned(),
                    id: String::new(),
                },
                usage_kind: REQUESTS.to_owned(),
                currency: None,
                period: None,
                amount: 888,
                must_understand: true,
                set_by: LimitSetter::Person,
            },
            t0,
        )
        .unwrap();

    let run_index_path = super::per_major(&env_a).join("run-index.sqlite");
    let rt = goodfetch_test_support::runtime();
    let sentinel_run_id = RunId::parse("run-sentinel-crl-check").unwrap();
    let corrupt_run_id = RunId::parse("run-corrupt-crl-backup").unwrap();
    let make_row = |run_id: RunId, location: &str| RunIndexRow {
        run_id,
        location: location.to_owned(),
        kind: RunKind::Collie,
        needs: Product::Collie,
        tags: Tags::default(),
        lifecycle: Lifecycle::Running,
        verdict: None,
        completeness: None,
        started_at: env_a.start_time(),
        ended_at: None,
        owner: Some(RunOwner::GroupMember("worker-a".to_owned())),
        presence: Presence::Present,
        progress_message: None,
        stop_reason: None,
        replayed: false,
        run_instance: None,
    };
    rt.block_on(async {
        let owner = std::sync::Arc::new(crate::tasks::TaskOwner::root(
            crate::tasks::BlockingPolicy::Inline,
        ));
        let index = crate::run_index::RunIndex::of(
            run_index_path.clone(),
            &super::version(),
            None,
            std::sync::Arc::clone(&owner),
        );
        index
            .write(make_row(sentinel_run_id.clone(), "runs/sentinel"))
            .await
            .unwrap();
        owner.stop().await;
    });

    let mut base_a: goodfetch_protocol::group::GroupBackupDocument =
        serde_json::from_slice(&std::fs::read(&backup_a_path).unwrap()).unwrap();
    base_a
        .run_index
        .push(make_row(corrupt_run_id, "runs/corrupt"));
    let doc_b: goodfetch_protocol::group::GroupBackupDocument =
        serde_json::from_slice(&std::fs::read(&backup_b_path).unwrap()).unwrap();

    let write_case = |name: &str, doc: &goodfetch_protocol::group::GroupBackupDocument| {
        let path = env_a.folder().join(format!("backup-{name}.json"));
        std::fs::write(&path, serde_json::to_vec(doc).unwrap()).unwrap();
        path.to_str().unwrap().to_owned()
    };

    // 1. Invalid DER CRL (`"AAAA"`).
    let mut bad_der = base_a.clone();
    bad_der.revocations = "AAAA".to_owned();
    let p_bad_der = write_case("bad-der", &bad_der);

    // 2. Wrong-CA CRL (valid CRL signed by Group B's CA).
    let mut wrong_ca = base_a.clone();
    wrong_ca.revocations = doc_b.revocations;
    let p_wrong_ca = write_case("wrong-ca", &wrong_ca);

    // 3. Tampered-signature CRL (flip last byte of Group A's CRL signature).
    let mut tampered = base_a.clone();
    let mut crl_bytes = data_encoding::BASE64
        .decode(tampered.revocations.as_bytes())
        .unwrap();
    let last = crl_bytes.last_mut().expect("non-empty CRL DER");
    *last ^= 0xff;
    tampered.revocations = data_encoding::BASE64.encode(&crl_bytes);
    let p_tampered = write_case("tampered-crl", &tampered);

    // 4. Duplicate `members`.
    let mut dup_members = base_a.clone();
    let first_member = dup_members.members[0].clone();
    dup_members.members.push(first_member);
    let p_dup_members = write_case("dup-members", &dup_members);

    // 5. Duplicate `certificates` serials.
    let mut dup_certs = base_a.clone();
    let cert = StoredCertificate {
        serial: "01020304".to_owned(),
        name: "worker-a".to_owned(),
        expires_at: env_a.start_time() + Duration::from_hours(24),
        revoked_at: None,
    };
    dup_certs.certificates = vec![cert.clone(), cert];
    let p_dup_certs = write_case("dup-certs", &dup_certs);

    // 6. `u64::MAX` `replicated_stores` version.
    let mut overflow_rep = base_a;
    overflow_rep.replicated_stores.push(StoredReplicatedStore {
        store: crate::control_state::STORE_OPERATOR_POLICY.to_owned(),
        version: u64::MAX,
        content: Some("version = \"0.1\"\n".to_owned()),
    });
    let p_overflow_rep = write_case("overflow-rep", &overflow_rep);

    let cases = [
        ("bad_der", p_bad_der, "revocation list is invalid"),
        ("wrong_ca", p_wrong_ca, "revocation list is invalid"),
        ("tampered", p_tampered, "revocation list is invalid"),
        ("dup_members", p_dup_members, "duplicate member"),
        ("dup_certs", p_dup_certs, "duplicate certificate serial"),
        (
            "overflow_rep",
            p_overflow_rep,
            "invalid replicated_stores version",
        ),
    ];

    let engine_promote = engine_with(Product::Collie, Some(crate::group::contribution()));
    let replies: Vec<(String, Value, String)> = super::attached_with(
        &engine_promote,
        || deps_with_kek(&env_a, KEK_ENV, KEK_VAL),
        |mut client| async move {
            opened(&mut client).await;
            let mut out = Vec::new();
            for (idx, (label, path, needle)) in cases.into_iter().enumerate() {
                let reply = called_with(
                    &mut client,
                    i64::try_from(idx + 1).unwrap(),
                    "group.promote",
                    json!({
                        "from_backup": path,
                        "former_lead_stopped": true,
                    }),
                )
                .await;
                out.push((label.to_owned(), reply, needle.to_owned()));
            }
            out
        },
    );

    for (label, reply, needle) in replies {
        assert!(
            reply["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains(&needle)),
            "case `{label}` must be refused with `{needle}`: {reply}"
        );
    }

    // Zero store mutation: sentinel Limit, sentinel RunIndexRow, and authority intact.
    let limits = ledger.non_redirect_limits().unwrap();
    assert_eq!(limits.len(), 1, "sentinel limit must remain intact");
    assert_eq!(limits[0].amount, 888);

    let rows = rt.block_on(async {
        let owner = std::sync::Arc::new(crate::tasks::TaskOwner::root(
            crate::tasks::BlockingPolicy::Inline,
        ));
        let index = crate::run_index::RunIndex::of(
            run_index_path,
            &super::version(),
            None,
            std::sync::Arc::clone(&owner),
        );
        let rows = index.rows().await.unwrap();
        owner.stop().await;
        rows
    });
    assert_eq!(rows.len(), 1, "only sentinel run row must exist: {rows:?}");
    assert_eq!(rows[0].run_id, sentinel_run_id);

    let engine_check = engine_with(Product::Collie, Some(crate::group::contribution()));
    let minted = super::attached_with(
        &engine_check,
        || deps_with_kek(&env_a, KEK_ENV, KEK_VAL),
        |mut client| async move {
            opened(&mut client).await;
            called(&mut client, 1, "group.token").await
        },
    );
    assert_eq!(minted["result"]["authority_key"], json!(auth_a));
}

struct StubPeer;

impl GroupPeer for StubPeer {
    fn member_name(&self) -> &'static str {
        "worker-a"
    }

    fn is_lead(&self) -> Pin<Box<dyn Future<Output = Result<bool, CallError>> + Send>> {
        Box::pin(async { Ok(false) })
    }

    fn eligible_members(
        &self,
        _request: goodfetch_protocol::group::PlacementRequest,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<MemberRoute>, CallError>> + Send>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn member_route(
        &self,
        _member: String,
    ) -> Pin<Box<dyn Future<Output = Result<Option<MemberRoute>, CallError>> + Send>> {
        Box::pin(async { Ok(None) })
    }

    fn call_member_rpc(
        &self,
        _member: String,
        _peer_address: String,
        _method: String,
        _params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CallError>> + Send>> {
        Box::pin(async { Ok(Value::Null) })
    }

    fn call_lead_extension(
        &self,
        _extension_method: String,
        _payload: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CallError>> + Send>> {
        Box::pin(async { Ok(Value::Null) })
    }

    fn call_member_extension(
        &self,
        _member: String,
        _peer_address: String,
        _extension_method: String,
        _payload: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CallError>> + Send>> {
        Box::pin(async { Ok(Value::Null) })
    }
}

#[derive(Default)]
struct HookLog {
    events: Mutex<Vec<&'static str>>,
    runtime_peer_present: Mutex<Vec<bool>>,
    last_peer: Mutex<Option<Weak<dyn GroupPeer>>>,
}

struct RecordingMembershipHook(Arc<HookLog>);

impl GroupMembershipHook for RecordingMembershipHook {
    fn prepare_resume(
        &self,
        _run_id: &RunId,
        _settings: &Resolved,
    ) -> Pin<Box<dyn Future<Output = Result<(), CallError>> + Send>> {
        Box::pin(async { Ok(()) })
    }

    fn bind_stores(&self, _engine: &EngineContext) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        self.0.events.lock().push("bind_stores");
        Box::pin(async {})
    }

    fn bind_runtime(&self, handles: Option<GroupRuntimeHandles>) {
        let mut events = self.0.events.lock();
        match handles {
            Some(handles) => {
                events.push("bind_runtime:some");
                self.0
                    .runtime_peer_present
                    .lock()
                    .push(handles.peer.as_ref().and_then(Weak::upgrade).is_some());
                if let Some(peer) = handles.peer {
                    *self.0.last_peer.lock() = Some(peer);
                }
            }
            None => {
                events.push("bind_runtime:none");
            }
        }
    }

    fn bind_peer(&self, peer: Option<Weak<dyn GroupPeer>>) {
        let mut events = self.0.events.lock();
        if let Some(weak) = peer {
            events.push("bind_peer:some");
            *self.0.last_peer.lock() = Some(weak);
        } else {
            events.push("bind_peer:none");
        }
    }

    fn on_member_added(
        &self,
        _member: String,
        _peer_address: String,
        _context: GroupMembershipContext,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async {})
    }

    fn on_member_removed(
        &self,
        _member: String,
        _context: GroupMembershipContext,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async {})
    }

    fn on_removal_drain(
        &self,
        _member: String,
        _deadline: tokio::time::Instant,
        _context: GroupMembershipContext,
    ) -> Pin<Box<dyn Future<Output = Vec<RunId>> + Send>> {
        Box::pin(async { Vec::new() })
    }
}

#[test]
fn group_membership_hooks_bind_runtime_eagerly_follow_peer_and_clear_on_shutdown() {
    let env = TestEnv::new();
    let log = Arc::new(HookLog::default());
    let hook = Arc::new(RecordingMembershipHook(Arc::clone(&log)));
    let contribution = Contribution::new("hook-test").with_group_membership_hook(hook);
    let peer: Arc<dyn GroupPeer> = Arc::new(StubPeer);
    let weak_peer = Arc::downgrade(&peer);
    let engine = engine_with(Product::Collie, Some(contribution)).with_group_peer(peer);

    let log_during = Arc::clone(&log);
    attached_on(&engine, &env, |client| async move {
        // Keep `client` open (with ZERO Client RPCs or `hello` sent) so the
        // Engine stays alive while we assert eager post-wiring binding order.
        for _ in 0..50 {
            if log_during.events.lock().contains(&"bind_runtime:some") {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(
            *log_during.events.lock(),
            vec!["bind_peer:some", "bind_stores", "bind_runtime:some"]
        );
        assert_eq!(*log_during.runtime_peer_present.lock(), vec![true]);
        drop(client);
    });

    // After engine shutdown (`clear_runtime_handles`), peer and runtime bindings
    // must both be cleared.
    let events = log.events.lock().clone();
    assert!(
        events.contains(&"bind_peer:none"),
        "expected bind_peer(None) on shutdown: {events:?}"
    );
    assert!(
        events.contains(&"bind_runtime:none"),
        "expected bind_runtime(None) on shutdown: {events:?}"
    );
    drop(engine);
    assert!(
        weak_peer.upgrade().is_none(),
        "GroupPeer must drop cleanly once Engine drops (no reference cycle)"
    );
}
