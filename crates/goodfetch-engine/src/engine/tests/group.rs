use std::time::Duration;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::point_in_time;
use goodfetch_test_support::TestEnv;
use serde_json::{Value, json};

use super::{Client, attached_on, engine_with, opened, owed, request};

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
