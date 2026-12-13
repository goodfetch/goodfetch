//! Replicated control-state push, sync, monotonic version enforcement, and
//! per-member `[group_member.<name>]` settings isolation over loopback mutual
//! TLS (ADR 0055, issue 243).
#![expect(
    clippy::disallowed_methods,
    reason = "loopback tests write Lead Daemon TOML files from the test thread"
)]

use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::browser_cache::BROWSER_EXECUTABLE_PATH;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::group::{
    CONTROL_STATE_PUSH, ControlStateSnapshot, LeadEpoch, PEER_PROTOCOL_VERSION,
    PeerControlStatePushParams, PeerControlStatePushResult,
};
use goodfetch_protocol::run::{LimitScope, LimitSetter};
use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_NAVIGATION};
use goodfetch_protocol::usage::{INSTALL, Limit, PERSON, REQUESTS};
use goodfetch_test_support::{TestEnv, real_time_runtime};
use jiff::Timestamp;
use serde_json::json;

use super::super::loopback::{clock_at, identity, name, now};
use super::super::{PeerServices, Peering, ask_peer};
use super::{replicate_control_state, sync_control_state};
use crate::control_state::{STORE_OPERATOR_POLICY, STORE_USER_CONFIGURATION};
use crate::group::identity::KeptIdentity;
use crate::group::store::{self, Certified, Joining, STORE};
use crate::group::{CERTIFICATE_LIFETIME, GroupAuthority, GroupMemberKey};
use crate::home::Home;
use crate::ledger::Ledger;
use crate::settings::{Settings, SettingsFiles};
use crate::sync::{AtomicU64, Ordering};
use crate::tasks::{BlockingPolicy, TaskOwner};
use crate::transport::listen_peer;
use crate::user_store::UserStore;

struct PeerNode {
    _env: TestEnv,
    owner: Arc<TaskOwner>,
    settings: Settings,
    peering: Arc<Peering>,
    kept: KeptIdentity,
    store: UserStore,
    authority: Option<GroupAuthority>,
}

async fn start_lead_node(clock: crate::clock::Clock) -> PeerNode {
    let env = TestEnv::new();
    let id = identity();
    let home = Home::new(env.home().to_path_buf());
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let settings = Settings::new(
        SettingsFiles::of(&home, &id.product_version),
        Product::Collie,
        owner.part("settings"),
    );
    settings.set_group_member(Some("lead".to_owned()));
    let store = UserStore::open(
        home.per_major(&id.product_version).join(STORE.file()),
        &STORE,
        None,
        Arc::clone(&owner),
    );
    let listener = listen_peer("127.0.0.1:0").await.unwrap();
    let address = listener.local_address().unwrap().to_string();
    let mut authority = GroupAuthority::create(now()).unwrap();
    let kept = KeptIdentity::lead(&mut authority, &name("lead"), address, now()).unwrap();
    let epoch = store::form(&store, authority.kept(), kept.clone(), now())
        .await
        .unwrap()
        .unwrap();
    let peering = Arc::new(
        Peering::new(
            id,
            store.clone(),
            &kept,
            epoch,
            vec![kept.name.clone()],
            clock,
            PeerServices {
                settings: Some(settings.clone()),
                ..PeerServices::default()
            },
        )
        .unwrap(),
    );
    peering.hydrate_control_state().await;
    owner.spawn(Arc::clone(&peering).serve(listener, owner.part("peer link")));
    owner.spawn(replicate_control_state(
        Arc::clone(&peering),
        owner.part("control state replication"),
    ));
    PeerNode {
        _env: env,
        owner,
        settings,
        peering,
        kept,
        store,
        authority: Some(authority),
    }
}

async fn start_worker_node(
    lead: &PeerNode,
    member_name: &str,
    clock: crate::clock::Clock,
) -> PeerNode {
    let env = TestEnv::new();
    let id = identity();
    let home = Home::new(env.home().to_path_buf());
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let settings = Settings::new(
        SettingsFiles::of(&home, &id.product_version),
        Product::Collie,
        owner.part("settings"),
    );
    settings.set_group_member(Some(member_name.to_owned()));
    let store = UserStore::open(
        home.per_major(&id.product_version).join(STORE.file()),
        &STORE,
        None,
        Arc::clone(&owner),
    );
    let listener = listen_peer("127.0.0.1:0").await.unwrap();
    let address = listener.local_address().unwrap().to_string();

    let authority = lead.authority.as_ref().unwrap();
    let key = GroupMemberKey::generate().unwrap();
    let signed = authority
        .sign(&name(member_name), &key.public_key(), now())
        .unwrap();
    let token = crate::group::JoinToken::mint(now()).unwrap();
    assert!(
        store::record_token(&lead.store, &token, now())
            .await
            .unwrap()
    );
    let joining = Joining {
        name: member_name.to_owned(),
        peer_address: address.clone(),
        certificate: Certified::from(&signed),
    };
    let admitted = store::admit(
        &lead.store,
        secrecy::ExposeSecret::expose_secret(&token.token),
        joining,
        now(),
    )
    .await
    .unwrap();
    assert_eq!(admitted, store::Admission::Admitted);
    lead.peering.on_member_added(member_name.to_owned());
    lead.peering.notify_control_state();

    let kept = KeptIdentity {
        name: member_name.to_owned(),
        key: key.kept(),
        certificate: signed.certificate,
        authority: authority.certificate().clone(),
        revocations: lead.kept.revocations.clone(),
        peer_address: address,
        lead_address: lead.kept.peer_address.clone(),
        lead_name: lead.kept.name.clone(),
        certificate_expires_at: now() + CERTIFICATE_LIFETIME,
        renew_at: now() + CERTIFICATE_LIFETIME,
    };
    assert!(
        store::joined(&store, kept.clone(), LeadEpoch::new(1))
            .await
            .unwrap()
    );
    let peering = Arc::new(
        Peering::new(
            id,
            store.clone(),
            &kept,
            LeadEpoch::new(1),
            Vec::new(),
            clock,
            PeerServices {
                settings: Some(settings.clone()),
                ..PeerServices::default()
            },
        )
        .unwrap(),
    );
    peering.hydrate_control_state().await;
    owner.spawn(Arc::clone(&peering).serve(listener, owner.part("peer link")));
    owner.spawn(sync_control_state(
        Arc::clone(&peering),
        owner.part("control state sync"),
    ));
    PeerNode {
        _env: env,
        owner,
        settings,
        peering,
        kept,
        store,
        authority: None,
    }
}

async fn wait_for_store_version(node: &PeerNode, store: &str, min_version: u64) {
    for _ in 0..80 {
        if node.peering.control_state.lock().await.version(store) >= min_version {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!(
        "worker {} did not reach version {min_version} for {store}",
        node.kept.name
    );
}

async fn push_stale_and_verify(
    lead: &PeerNode,
    worker: &PeerNode,
    clock: crate::clock::Clock,
    stale_policy: &str,
) {
    let stale_push = PeerControlStatePushParams {
        protocol_version: PEER_PROTOCOL_VERSION,
        product: Product::Collie,
        product_version: identity().product_version,
        lead_epoch: LeadEpoch::new(1),
        snapshots: vec![ControlStateSnapshot {
            store: STORE_OPERATOR_POLICY.to_owned(),
            version: 1,
            content: Some(stale_policy.to_owned()),
        }],
    };
    let reply: PeerControlStatePushResult = ask_peer(
        &lead.kept,
        &worker.kept.name,
        &worker.kept.peer_address,
        clock,
        crate::waits::Waits::catalog_defaults().peer_opening_timeout,
        CONTROL_STATE_PUSH,
        &stale_push,
    )
    .await
    .unwrap();
    assert!(reply.versions[STORE_OPERATOR_POLICY] >= 2);
}

/// Lead Daemon replicates Operator policy and user configuration (including
/// `[group_member.<name>]` scopes) to every Group member, each member applies
/// only its own machine-specific scope, and stale/out-of-order pushes never
/// roll back a newer version.
///
/// Covers: story:3-93, story:3-107
#[test]
fn lead_replicates_policy_and_config_with_group_member_scope_and_ignores_stale_pushes() {
    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let lead = start_lead_node(clock).await;

        let policy_v1 = r#"version = "0.1"

[settings.timeout]
navigation = 45000

[group_member.worker-a.browser]
executable_path = "/opt/browsers/worker-a"

[group_member.worker-b.browser]
executable_path = "/opt/browsers/worker-b"
"#;
        let config_v1 = r#"version = "0.1"

[settings.timeout]
action = 12000
"#;
        std::fs::create_dir_all(lead.settings.files().operator_policy().parent().unwrap()).unwrap();
        std::fs::write(lead.settings.files().operator_policy(), policy_v1).unwrap();
        std::fs::write(lead.settings.files().user_configuration(), config_v1).unwrap();
        lead.settings.notify_written();

        let worker_a = start_worker_node(&lead, "worker-a", clock).await;
        let worker_b = start_worker_node(&lead, "worker-b", clock).await;
        for worker in [&worker_a, &worker_b] {
            wait_for_store_version(worker, STORE_OPERATOR_POLICY, 1).await;
            wait_for_store_version(worker, STORE_USER_CONFIGURATION, 1).await;
        }

        let resolved_a = worker_a
            .settings
            .snapshot()
            .await
            .resolved()
            .unwrap()
            .clone();
        let resolved_b = worker_b
            .settings
            .snapshot()
            .await
            .resolved()
            .unwrap()
            .clone();
        assert_eq!(
            resolved_a.effective(&TIMEOUT_NAVIGATION).unwrap().value,
            json!(45_000)
        );
        assert_eq!(
            resolved_a
                .effective(&BROWSER_EXECUTABLE_PATH)
                .unwrap()
                .value,
            json!("/opt/browsers/worker-a")
        );
        assert_eq!(
            resolved_a
                .effective(&BROWSER_EXECUTABLE_PATH)
                .unwrap()
                .layer,
            SettingsLayer::GroupMember
        );
        assert_eq!(
            resolved_b
                .effective(&BROWSER_EXECUTABLE_PATH)
                .unwrap()
                .value,
            json!("/opt/browsers/worker-b")
        );

        let policy_v2 = r#"version = "0.1"

[settings.timeout]
navigation = 60000

[group_member.worker-a.browser]
executable_path = "/opt/browsers/worker-a-v2"
"#;
        std::fs::write(lead.settings.files().operator_policy(), policy_v2).unwrap();
        lead.settings.notify_written();
        wait_for_store_version(&worker_a, STORE_OPERATOR_POLICY, 2).await;

        push_stale_and_verify(&lead, &worker_a, clock, policy_v1).await;
        let after_stale = worker_a
            .settings
            .snapshot()
            .await
            .resolved()
            .unwrap()
            .clone();
        assert_eq!(
            after_stale.effective(&TIMEOUT_NAVIGATION).unwrap().value,
            json!(60_000)
        );
        assert_eq!(
            after_stale
                .effective(&BROWSER_EXECUTABLE_PATH)
                .unwrap()
                .value,
            json!("/opt/browsers/worker-a-v2")
        );

        worker_a.owner.stop().await;
        worker_b.owner.stop().await;
        lead.owner.stop().await;
    });
}

fn make_limit(scope_kind: &str, scope_id: &str, amount: u64) -> Limit {
    Limit {
        scope: LimitScope {
            kind: scope_kind.to_owned(),
            id: scope_id.to_owned(),
        },
        usage_kind: REQUESTS.to_owned(),
        currency: None,
        period: None,
        amount,
        must_understand: true,
        set_by: LimitSetter::Person,
    }
}

async fn admit_member(lead: &PeerNode, member_name: &str, peer_address: String) -> KeptIdentity {
    let authority = lead.authority.as_ref().unwrap();
    let key = GroupMemberKey::generate().unwrap();
    let signed = authority
        .sign(&name(member_name), &key.public_key(), now())
        .unwrap();
    let token = crate::group::JoinToken::mint(now()).unwrap();
    assert!(
        store::record_token(&lead.store, &token, now())
            .await
            .unwrap()
    );
    let joining = Joining {
        name: member_name.to_owned(),
        peer_address: peer_address.clone(),
        certificate: Certified::from(&signed),
    };
    let admitted = store::admit(
        &lead.store,
        secrecy::ExposeSecret::expose_secret(&token.token),
        joining,
        now(),
    )
    .await
    .unwrap();
    assert_eq!(admitted, store::Admission::Admitted);
    lead.peering.on_member_added(member_name.to_owned());
    lead.peering.notify_control_state();

    KeptIdentity {
        name: member_name.to_owned(),
        key: key.kept(),
        certificate: signed.certificate,
        authority: authority.certificate().clone(),
        revocations: lead.kept.revocations.clone(),
        peer_address,
        lead_address: lead.kept.peer_address.clone(),
        lead_name: lead.kept.name.clone(),
        certificate_expires_at: now() + CERTIFICATE_LIFETIME,
        renew_at: now() + CERTIFICATE_LIFETIME,
    }
}

async fn start_sync_only_lead_node(clock: crate::clock::Clock) -> (PeerNode, Ledger) {
    let env = TestEnv::new();
    let id = identity();
    let home = Home::new(env.home().to_path_buf());
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let settings = Settings::new(
        SettingsFiles::of(&home, &id.product_version),
        Product::Collie,
        owner.part("settings"),
    );
    settings.set_group_member(Some("lead".to_owned()));
    let ledger = Ledger::at(home.usage_ledger(), None);
    ledger.set_own_redirect_member(Some("lead".to_owned()));
    let store = UserStore::open(
        home.per_major(&id.product_version).join(STORE.file()),
        &STORE,
        None,
        Arc::clone(&owner),
    );
    let listener = listen_peer("127.0.0.1:0").await.unwrap();
    let address = listener.local_address().unwrap().to_string();
    let mut authority = GroupAuthority::create(now()).unwrap();
    let kept = KeptIdentity::lead(&mut authority, &name("lead"), address, now()).unwrap();
    let epoch = store::form(&store, authority.kept(), kept.clone(), now())
        .await
        .unwrap()
        .unwrap();
    let peering = Arc::new(
        Peering::new(
            id,
            store.clone(),
            &kept,
            epoch,
            vec![kept.name.clone()],
            clock,
            PeerServices {
                settings: Some(settings.clone()),
                ledger: Some(ledger.clone()),
                owner: Some(Arc::clone(&owner)),
                ..PeerServices::default()
            },
        )
        .unwrap(),
    );
    peering.hydrate_control_state().await;
    // Serve peer RPCs without spawning `replicate_control_state` so the
    // sync RPC handler itself must publish fresh `usage_limits`.
    owner.spawn(Arc::clone(&peering).serve(listener, owner.part("peer link")));
    let lead = PeerNode {
        _env: env,
        owner,
        settings,
        peering,
        kept,
        store,
        authority: Some(authority),
    };
    (lead, ledger)
}

async fn run_one_sync(
    worker_store: &UserStore,
    worker_kept: &KeptIdentity,
    worker_owner: &TaskOwner,
    clock: crate::clock::Clock,
    part_name: &'static str,
) -> Arc<Peering> {
    let peering = Arc::new(
        Peering::new(
            identity(),
            worker_store.clone(),
            worker_kept,
            LeadEpoch::new(1),
            Vec::new(),
            clock,
            PeerServices::default(),
        )
        .unwrap(),
    );
    peering.hydrate_control_state().await;
    sync_control_state(Arc::clone(&peering), worker_owner.part(part_name)).await;
    peering
}

/// A joining or restarting Group member syncing via `group.control_state.sync`
/// receives up-to-date `usage_limits` immediately in the sync response even
/// when the background replicator has not yet published a newer ledger update.
#[test]
fn restarting_worker_sync_receives_up_to_date_usage_limits() {
    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let (lead, ledger) = start_sync_only_lead_node(clock).await;

        let ts = Timestamp::try_from(now()).unwrap();
        ledger.add_limit(&make_limit(INSTALL, "", 500), ts).unwrap();

        let id = identity();
        let worker_env = TestEnv::new();
        let worker_home = Home::new(worker_env.home().to_path_buf());
        let worker_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let worker_store = UserStore::open(
            worker_home
                .per_major(&id.product_version)
                .join(STORE.file()),
            &STORE,
            None,
            Arc::clone(&worker_owner),
        );
        let worker_kept = admit_member(&lead, "worker-restart", "127.0.0.1:1".to_owned()).await;
        assert!(
            store::joined(&worker_store, worker_kept.clone(), LeadEpoch::new(1))
                .await
                .unwrap()
        );

        let initial_peering = run_one_sync(
            &worker_store,
            &worker_kept,
            &worker_owner,
            clock,
            "initial sync",
        )
        .await;
        let initial_limits = initial_peering
            .cached_usage_limits()
            .await
            .expect("initial sync response must include usage_limits");
        assert_eq!(initial_limits.len(), 1);
        assert_eq!(initial_limits[0].limit().amount, 500);

        // Add a second limit on the Lead Daemon while the worker is restarting.
        ledger
            .add_limit(&make_limit(PERSON, "alice", 42), ts)
            .unwrap();

        let restarted_peering = run_one_sync(
            &worker_store,
            &worker_kept,
            &worker_owner,
            clock,
            "restart sync",
        )
        .await;
        let synced_limits = restarted_peering
            .cached_usage_limits()
            .await
            .expect("restart sync response must include updated usage_limits");
        assert_eq!(synced_limits.len(), 2);
        let mut amounts: Vec<u64> = synced_limits.iter().map(|l| l.limit().amount).collect();
        amounts.sort_unstable();
        assert_eq!(amounts, vec![42, 500]);

        worker_owner.stop().await;
        lead.owner.stop().await;
    });
}

async fn start_push_only_worker_node(
    lead: &PeerNode,
    member_name: &str,
    clock: crate::clock::Clock,
) -> PeerNode {
    let env = TestEnv::new();
    let id = identity();
    let home = Home::new(env.home().to_path_buf());
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let settings = Settings::new(
        SettingsFiles::of(&home, &id.product_version),
        Product::Collie,
        owner.part("settings"),
    );
    settings.set_group_member(Some(member_name.to_owned()));
    let store = UserStore::open(
        home.per_major(&id.product_version).join(STORE.file()),
        &STORE,
        None,
        Arc::clone(&owner),
    );
    let listener = listen_peer("127.0.0.1:0").await.unwrap();
    let address = listener.local_address().unwrap().to_string();
    let kept = admit_member(lead, member_name, address).await;
    assert!(
        store::joined(&store, kept.clone(), LeadEpoch::new(1))
            .await
            .unwrap()
    );
    let peering = Arc::new(
        Peering::new(
            id,
            store.clone(),
            &kept,
            LeadEpoch::new(1),
            Vec::new(),
            clock,
            PeerServices {
                settings: Some(settings.clone()),
                ..PeerServices::default()
            },
        )
        .unwrap(),
    );
    peering.hydrate_control_state().await;
    owner.spawn(Arc::clone(&peering).serve(listener, owner.part("peer link")));
    PeerNode {
        _env: env,
        owner,
        settings,
        peering,
        kept,
        store,
        authority: None,
    }
}

async fn wait_for_store_version_within(
    node: &PeerNode,
    store: &str,
    min_version: u64,
    limit: Duration,
) {
    tokio::time::timeout(limit, async {
        loop {
            if node.peering.control_state.lock().await.version(store) >= min_version {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "node {} did not reach version {min_version} for {store} within {limit:?}",
            node.kept.name
        )
    });
}

/// An unreachable/stalling peer sorted first in the member list must not stall
/// either disk publication on the Lead Daemon or push replication to healthy
/// peers sorted after it (within the first round or on subsequent updates).
#[test]
fn healthy_peer_replication_and_publication_do_not_stall_behind_dead_peer() {
    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let lead = start_lead_node(clock).await;

        // Listener that accepts TCP connections and stalls before TLS handshake
        // for the full `peer_opening_timeout` (10 s default).
        let stalling = listen_peer("127.0.0.1:0").await.unwrap();
        let stall_addr = stalling.local_address().unwrap().to_string();
        let stall_owner = TaskOwner::root(BlockingPolicy::Inline);
        let stall_token = stall_owner.token().clone();
        let accepted_count = Arc::new(AtomicU64::new(0));
        let accepted_clone = Arc::clone(&accepted_count);
        stall_owner.spawn(async move {
            let mut held = Vec::new();
            loop {
                tokio::select! {
                    () = stall_token.cancelled() => return,
                    accepted = stalling.accept() => {
                        if let Ok(stream) = accepted {
                            accepted_clone.fetch_add(1, Ordering::Relaxed);
                            held.push(stream);
                        }
                    }
                }
            }
        });

        // Register the dead peer with a name sorting before the healthy peer.
        let _dead = admit_member(&lead, "aaa-dead", stall_addr).await;
        let healthy = start_push_only_worker_node(&lead, "zzz-healthy", clock).await;

        let policy_v1 = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 41000\n";
        std::fs::create_dir_all(lead.settings.files().operator_policy().parent().unwrap()).unwrap();
        std::fs::write(lead.settings.files().operator_policy(), policy_v1).unwrap();
        lead.settings.notify_written();

        // Must arrive well before the 10 s `peer_opening_timeout` for `aaa-dead`.
        let fast_budget = Duration::from_secs(3);
        wait_for_store_version_within(&healthy, STORE_OPERATOR_POLICY, 1, fast_budget).await;
        tokio::time::timeout(fast_budget, async {
            while accepted_count.load(Ordering::Relaxed) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("Lead Daemon should have initiated a push to aaa-dead");

        // While `aaa-dead` is still stalled mid-timeout, write v2: both Lead
        // publication and delivery to `zzz-healthy` must proceed immediately.
        let policy_v2 = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 42000\n";
        std::fs::write(lead.settings.files().operator_policy(), policy_v2).unwrap();
        lead.settings.notify_written();

        wait_for_store_version_within(&lead, STORE_OPERATOR_POLICY, 2, fast_budget).await;
        wait_for_store_version_within(&healthy, STORE_OPERATOR_POLICY, 2, fast_budget).await;

        let resolved = healthy
            .settings
            .snapshot()
            .await
            .resolved()
            .unwrap()
            .clone();
        assert_eq!(
            resolved.effective(&TIMEOUT_NAVIGATION).unwrap().value,
            json!(42_000)
        );

        // Shutting down the Lead Daemon while `aaa-dead` is mid-timeout must
        // cancel in-flight pushes promptly rather than waiting 10 s.
        tokio::time::timeout(fast_budget, lead.owner.stop())
            .await
            .expect("Lead Daemon stop should cancel in-flight control-state pushes promptly");
        healthy.owner.stop().await;
        stall_owner.stop().await;
    });
}

/// Outbound control-state push fan-out enforces `MAX_CONCURRENT_CONTROL_PUSHES`
/// so many unreachable peers cannot spawn unbounded concurrent push tasks.
#[test]
fn control_state_push_fan_out_bounds_concurrent_in_flight_pushes() {
    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let lead = start_lead_node(clock).await;

        let stalling = listen_peer("127.0.0.1:0").await.unwrap();
        let stall_addr = stalling.local_address().unwrap().to_string();
        let stall_owner = TaskOwner::root(BlockingPolicy::Inline);
        let stall_token = stall_owner.token().clone();
        let accepted_count = Arc::new(AtomicU64::new(0));
        let accepted_clone = Arc::clone(&accepted_count);
        stall_owner.spawn(async move {
            let mut held = Vec::new();
            loop {
                tokio::select! {
                    () = stall_token.cancelled() => return,
                    accepted = stalling.accept() => {
                        if let Ok(stream) = accepted {
                            accepted_clone.fetch_add(1, Ordering::Relaxed);
                            held.push(stream);
                        }
                    }
                }
            }
        });

        let cap = super::MAX_CONCURRENT_CONTROL_PUSHES;
        let cap_u64 = u64::try_from(cap).unwrap();
        for index in 0..(cap + 4) {
            let _ = admit_member(&lead, &format!("dead-{index:02}"), stall_addr.clone()).await;
        }

        let policy_v1 = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 43000\n";
        std::fs::create_dir_all(lead.settings.files().operator_policy().parent().unwrap()).unwrap();
        std::fs::write(lead.settings.files().operator_policy(), policy_v1).unwrap();
        lead.settings.notify_written();

        let fast_budget = Duration::from_secs(3);
        tokio::time::timeout(fast_budget, async {
            while accepted_count.load(Ordering::Relaxed) < cap_u64 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("Lead Daemon should fan out up to the bounded concurrency cap");

        // Give the runtime time to attempt any excess spawns if unbounded.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            accepted_count.load(Ordering::Relaxed),
            cap_u64,
            "in-flight control-state pushes must stay capped at MAX_CONCURRENT_CONTROL_PUSHES"
        );

        tokio::time::timeout(fast_budget, lead.owner.stop())
            .await
            .expect("Lead Daemon stop should cancel capped in-flight pushes promptly");
        stall_owner.stop().await;
    });
}
