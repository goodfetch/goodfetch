//! Replicated control-state push, sync, monotonic version enforcement, and
//! per-member `[group_member.<name>]` settings isolation over loopback mutual
//! TLS (ADR 0055, issue 243).
#![expect(
    clippy::disallowed_methods,
    reason = "loopback tests write Lead Daemon TOML files from the test thread"
)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::browser_cache::BROWSER_EXECUTABLE_PATH;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::group::{
    CONTROL_STATE_PUSH, ControlStateSnapshot, LeadEpoch, PEER_PROTOCOL_VERSION,
    PeerControlStatePushParams, PeerControlStatePushResult, PeerControlStateSyncParams,
    PeerControlStateSyncResult, WireStoredLimit,
};
use goodfetch_protocol::run::{LimitScope, LimitSetter};
use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_NAVIGATION};
use goodfetch_protocol::usage::{INSTALL, Limit, PERSON, REQUESTS};
use goodfetch_test_support::{TestEnv, real_time_runtime};
use jiff::Timestamp;
use rstest::rstest;
use serde_json::json;

use super::super::loopback::{clock_at, identity, name, now};
use super::super::wire::ask_peer;
use super::super::{LoopbackPeerServices, Peering};
use super::{replicate_control_state, sync_control_state};
use crate::control_state::{STORE_OPERATOR_POLICY, STORE_USAGE_LIMITS, STORE_USER_CONFIGURATION};
use crate::group::identity::KeptIdentity;
use crate::group::store::{self, Certified, Joining, STORE};
use crate::group::{CERTIFICATE_LIFETIME, GroupAuthority, GroupMemberKey};
use crate::home::Home;
use crate::ledger::Ledger;
use crate::settings::{Settings, SettingsFiles};
use crate::sync::{AtomicBool, AtomicU64, Ordering};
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
            LoopbackPeerServices {
                settings: Some(settings.clone()),
                ..LoopbackPeerServices::default()
            },
        )
        .unwrap(),
    );
    peering.hydrate_control_state().await;
    owner.spawn(replicate_control_state(
        Arc::clone(&peering),
        owner.part("control state replication"),
    ));
    owner.spawn(Arc::clone(&peering).serve(listener, owner.part("peer link")));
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
            LoopbackPeerServices {
                settings: Some(settings.clone()),
                ..LoopbackPeerServices::default()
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

#[derive(Clone, Copy)]
enum AdmitNotification {
    Notify,
    Silent,
}

async fn admit_member(lead: &PeerNode, member_name: &str, peer_address: String) -> KeptIdentity {
    admit_member_with_notification(lead, member_name, peer_address, AdmitNotification::Notify).await
}

async fn admit_member_with_notification(
    lead: &PeerNode,
    member_name: &str,
    peer_address: String,
    notification: AdmitNotification,
) -> KeptIdentity {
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
    if matches!(notification, AdmitNotification::Notify) {
        lead.peering.notify_control_state();
    }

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

#[derive(Clone, Copy)]
enum ControlStateReplication {
    SyncOnly,
    Replicated,
}

async fn start_ledger_lead_node(
    clock: crate::clock::Clock,
    blocking: BlockingPolicy,
    replication: ControlStateReplication,
) -> (PeerNode, Ledger) {
    let env = TestEnv::new();
    let id = identity();
    let home = Home::new(env.home().to_path_buf());
    let owner = Arc::new(TaskOwner::root(blocking));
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
            LoopbackPeerServices {
                ledger: Some(ledger.clone()),
                owner: Some(Arc::clone(&owner)),
                ..LoopbackPeerServices::default()
            },
        )
        .unwrap(),
    );
    peering.hydrate_control_state().await;
    match replication {
        ControlStateReplication::Replicated => {
            owner.spawn(replicate_control_state(
                Arc::clone(&peering),
                owner.part("control state replication"),
            ));
        }
        ControlStateReplication::SyncOnly => {
            // Serve peer RPCs without spawning `replicate_control_state` so the
            // sync RPC handler itself must publish fresh `usage_limits`.
        }
    }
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

async fn start_sync_only_lead_node(clock: crate::clock::Clock) -> (PeerNode, Ledger) {
    start_ledger_lead_node(
        clock,
        BlockingPolicy::Inline,
        ControlStateReplication::SyncOnly,
    )
    .await
}

async fn start_replicated_ledger_lead_node(clock: crate::clock::Clock) -> (PeerNode, Ledger) {
    start_ledger_lead_node(
        clock,
        BlockingPolicy::Threads,
        ControlStateReplication::Replicated,
    )
    .await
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
            LoopbackPeerServices::default(),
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
    start_push_only_worker_node_with_notification(
        lead,
        member_name,
        clock,
        AdmitNotification::Notify,
    )
    .await
}

async fn start_push_only_worker_node_with_notification(
    lead: &PeerNode,
    member_name: &str,
    clock: crate::clock::Clock,
    notification: AdmitNotification,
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
    let kept = admit_member_with_notification(lead, member_name, address, notification).await;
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
            LoopbackPeerServices {
                settings: Some(settings.clone()),
                ..LoopbackPeerServices::default()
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

async fn wait_for_active_links_empty_within(node: &PeerNode, limit: Duration) {
    tokio::time::timeout(limit, async {
        loop {
            if node.peering.active_links.lock().links.is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "node {} still had open peer links after {limit:?}",
            node.kept.name
        )
    });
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

struct StallingListener {
    address: String,
    owner: TaskOwner,
    stall: Arc<AtomicBool>,
    dropped_count: Arc<AtomicU64>,
    stalled_count: Arc<AtomicU64>,
}

impl StallingListener {
    async fn start(initial_stall: bool) -> Self {
        let listener = listen_peer("127.0.0.1:0").await.unwrap();
        let address = listener.local_address().unwrap().to_string();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let token = owner.token().clone();
        let stall = Arc::new(AtomicBool::new(initial_stall));
        let dropped_count = Arc::new(AtomicU64::new(0));
        let stalled_count = Arc::new(AtomicU64::new(0));
        let stall_clone = Arc::clone(&stall);
        let dropped_clone = Arc::clone(&dropped_count);
        let stalled_clone = Arc::clone(&stalled_count);
        owner.spawn(async move {
            let mut held = Vec::new();
            loop {
                tokio::select! {
                    () = token.cancelled() => return,
                    accepted = listener.accept() => {
                        if let Ok(stream) = accepted {
                            if stall_clone.load(Ordering::Acquire) {
                                stalled_clone.fetch_add(1, Ordering::Relaxed);
                                held.push(stream);
                            } else {
                                dropped_clone.fetch_add(1, Ordering::Relaxed);
                                drop(stream);
                            }
                        }
                    }
                }
            }
        });
        Self {
            address,
            owner,
            stall,
            dropped_count,
            stalled_count,
        }
    }
}

/// An unreachable/stalling peer sorted first in the member list must not stall
/// either disk publication on the Lead Daemon or push replication to healthy
/// peers sorted after it (within the first round or on subsequent updates).
#[test]
fn healthy_peer_replication_and_publication_do_not_stall_behind_dead_peer() {
    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let lead = start_lead_node(clock).await;
        let stalling = StallingListener::start(true).await;

        // Register the dead peer with a name sorting before the healthy peer.
        let _dead = admit_member(&lead, "aaa-dead", stalling.address.clone()).await;
        let healthy = start_push_only_worker_node(&lead, "zzz-healthy", clock).await;

        let policy_v1 = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 41000\n";
        std::fs::create_dir_all(lead.settings.files().operator_policy().parent().unwrap()).unwrap();
        std::fs::write(lead.settings.files().operator_policy(), policy_v1).unwrap();
        lead.settings.notify_written();

        // Must arrive well before the 10 s `peer_opening_timeout` for `aaa-dead`.
        let fast_budget = Duration::from_secs(3);
        wait_for_store_version_within(&healthy, STORE_OPERATOR_POLICY, 1, fast_budget).await;
        tokio::time::timeout(fast_budget, async {
            while stalling.stalled_count.load(Ordering::Relaxed) == 0 {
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
        stalling.owner.stop().await;
    });
}

/// Outbound control-state push fan-out enforces `MAX_CONCURRENT_CONTROL_PUSHES`
/// so many unreachable peers cannot spawn unbounded concurrent push tasks.
#[test]
fn control_state_push_fan_out_bounds_concurrent_in_flight_pushes() {
    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let lead = start_lead_node(clock).await;
        let stalling = StallingListener::start(true).await;

        let cap = super::MAX_CONCURRENT_CONTROL_PUSHES;
        let cap_u64 = u64::try_from(cap).unwrap();
        for index in 0..(cap + 4) {
            let _ =
                admit_member(&lead, &format!("dead-{index:02}"), stalling.address.clone()).await;
        }

        let policy_v1 = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 43000\n";
        std::fs::create_dir_all(lead.settings.files().operator_policy().parent().unwrap()).unwrap();
        std::fs::write(lead.settings.files().operator_policy(), policy_v1).unwrap();
        lead.settings.notify_written();

        let fast_budget = Duration::from_secs(3);
        tokio::time::timeout(fast_budget, async {
            while stalling.stalled_count.load(Ordering::Relaxed) < cap_u64 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("Lead Daemon should fan out up to the bounded concurrency cap");

        // Give the runtime time to attempt any excess spawns if unbounded.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            stalling.stalled_count.load(Ordering::Relaxed),
            cap_u64,
            "in-flight control-state pushes must stay capped at MAX_CONCURRENT_CONTROL_PUSHES"
        );

        tokio::time::timeout(fast_budget, lead.owner.stop())
            .await
            .expect("Lead Daemon stop should cancel capped in-flight pushes promptly");
        stalling.owner.stop().await;
    });
}

/// When `>= MAX_CONCURRENT_CONTROL_PUSHES` dead peers are retrying and stalling
/// for `peer_opening_timeout` (10 s), reserved non-retrying slots ensure a
/// healthy peer still receives fresh updates immediately without waiting 10 s.
#[test]
fn healthy_peer_receives_updates_immediately_when_many_dead_peers_retry() {
    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let lead = start_lead_node(clock).await;
        let stalling = StallingListener::start(false).await;

        let dead_count = super::MAX_CONCURRENT_CONTROL_PUSHES;
        let dead_count_u64 = u64::try_from(dead_count).unwrap();
        for index in 0..dead_count {
            let _ =
                admit_member(&lead, &format!("dead-{index:02}"), stalling.address.clone()).await;
        }

        let policy_v1 = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 44000\n";
        std::fs::create_dir_all(lead.settings.files().operator_policy().parent().unwrap()).unwrap();
        std::fs::write(lead.settings.files().operator_policy(), policy_v1).unwrap();
        lead.settings.notify_written();

        // Phase 1: let every dead peer fail its first attempt quickly so all 16
        // transition into retrying state.
        let fast_budget = Duration::from_secs(3);
        tokio::time::timeout(fast_budget, async {
            while stalling.dropped_count.load(Ordering::Relaxed) < dead_count_u64 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("all 16 dead peers should fail their initial push quickly");

        // Phase 2: switch the listener to stall indefinitely and wait for the
        // retry wave to occupy retrying slots.
        stalling.stall.store(true, Ordering::Release);
        tokio::time::timeout(fast_budget, async {
            while stalling.stalled_count.load(Ordering::Relaxed) < 8 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("retrying dead peers should launch retry pushes");
        tokio::time::sleep(Duration::from_millis(200)).await;

        // While the retrying dead peers remain stalled, a healthy peer receiving
        // a new update must complete immediately without waiting 10 s.
        let healthy = start_push_only_worker_node(&lead, "zzz-healthy", clock).await;
        let policy_v2 = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 45000\n";
        std::fs::write(lead.settings.files().operator_policy(), policy_v2).unwrap();
        lead.settings.notify_written();

        wait_for_store_version_within(&healthy, STORE_OPERATOR_POLICY, 2, Duration::from_secs(2))
            .await;
        assert_eq!(
            stalling.stalled_count.load(Ordering::Relaxed),
            8,
            "retrying pushes must stay capped strictly below MAX_CONCURRENT_CONTROL_PUSHES"
        );

        tokio::time::timeout(fast_budget, lead.owner.stop())
            .await
            .expect("Lead Daemon stop should cancel retrying pushes promptly");
        healthy.owner.stop().await;
        stalling.owner.stop().await;
    });
}

fn parse_usage_limit_count(result: &PeerControlStateSyncResult) -> Option<(u64, usize)> {
    let snapshot = result
        .snapshots
        .iter()
        .find(|snap| snap.store == STORE_USAGE_LIMITS)?;
    let content = snapshot.content.as_deref()?;
    let limits: Vec<WireStoredLimit> = serde_json::from_str(content).unwrap();
    Some((snapshot.version, limits.len()))
}

/// Concurrent background publication and `group.control_state.sync` RPCs must
/// never let a stale ledger read publish an older `usage_limits` snapshot at a
/// higher version.
#[test]
fn concurrent_publish_and_sync_never_regress_usage_limits() {
    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let (lead, ledger) = start_replicated_ledger_lead_node(clock).await;

        let done = Arc::new(AtomicBool::new(false));
        let sync_owner = TaskOwner::root(BlockingPolicy::Threads);
        let (obs_tx, mut obs_rx) = tokio::sync::mpsc::channel::<(u64, usize)>(16_384);
        for _ in 0..8 {
            let peering = Arc::clone(&lead.peering);
            let done_flag = Arc::clone(&done);
            let tx = obs_tx.clone();
            sync_owner.spawn(async move {
                while !done_flag.load(Ordering::Acquire) {
                    let params = PeerControlStateSyncParams {
                        protocol_version: PEER_PROTOCOL_VERSION,
                        product: Product::Collie,
                        product_version: identity().product_version,
                        lead_epoch: LeadEpoch::new(1),
                        versions: BTreeMap::new(),
                    };
                    let reply = peering
                        .answer_control_state_sync(PEER_PROTOCOL_VERSION, params)
                        .await
                        .unwrap();
                    if let Some(pair) = parse_usage_limit_count(&reply) {
                        let _ = tx.send(pair).await;
                    }
                }
            });
        }
        drop(obs_tx);

        let ts = Timestamp::try_from(now()).unwrap();
        let total_limits = 40_usize;
        for index in 0..total_limits {
            let amount = 100 + u64::try_from(index).unwrap();
            ledger
                .add_limit(&make_limit(PERSON, &format!("user-{index:02}"), amount), ts)
                .unwrap();
            tokio::task::yield_now().await;
        }
        done.store(true, Ordering::Release);
        sync_owner.stop().await;

        let mut observed_by_version: BTreeMap<u64, usize> = BTreeMap::new();
        while let Some((version, count)) = obs_rx.recv().await {
            if let Some(&existing) = observed_by_version.get(&version) {
                assert_eq!(
                    existing, count,
                    "version {version} must always map to the same usage_limits count"
                );
            } else {
                observed_by_version.insert(version, count);
            }
        }

        let final_params = PeerControlStateSyncParams {
            protocol_version: PEER_PROTOCOL_VERSION,
            product: Product::Collie,
            product_version: identity().product_version,
            lead_epoch: LeadEpoch::new(1),
            versions: BTreeMap::new(),
        };
        let final_reply = lead
            .peering
            .answer_control_state_sync(PEER_PROTOCOL_VERSION, final_params)
            .await
            .unwrap();
        let (final_version, final_count) =
            parse_usage_limit_count(&final_reply).expect("final sync must include usage_limits");
        observed_by_version.insert(final_version, final_count);

        let mut prev_count = 0_usize;
        for (version, count) in &observed_by_version {
            assert!(
                *count >= prev_count,
                "usage_limits regressed from {prev_count} to {count} at version {version}: {observed_by_version:?}"
            );
            prev_count = *count;
        }
        assert_eq!(
            final_count, total_limits,
            "final usage_limits snapshot must include every added limit without stale overwrite"
        );

        lead.owner.stop().await;
    });
}

/// Removing a Group member wakes control-state replication to prune its
/// acknowledged versions so a fresh member rejoining under the same name
/// receives existing control-state snapshots via push.
#[test]
fn departed_member_rejoining_with_same_name_receives_existing_policy_push() {
    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let lead = start_lead_node(clock).await;

        let policy_v1 = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 46000\n";
        std::fs::create_dir_all(lead.settings.files().operator_policy().parent().unwrap()).unwrap();
        std::fs::write(lead.settings.files().operator_policy(), policy_v1).unwrap();
        lead.settings.notify_written();

        let fast_budget = Duration::from_secs(3);
        let worker_first = start_push_only_worker_node(&lead, "worker-rejoin", clock).await;
        wait_for_store_version_within(&worker_first, STORE_OPERATOR_POLICY, 1, fast_budget).await;
        // Wait for the Lead Daemon to receive the push acknowledgement and
        // close the peer link before stopping the departing worker.
        wait_for_active_links_empty_within(&worker_first, fast_budget).await;
        worker_first.owner.stop().await;

        // Revoke the departed member from the group store, register a silent
        // sentinel worker without waking replication, then notify Peering of
        // the removal. Because the sentinel is admitted after `store::revoke`
        // and only `on_member_removed` wakes the replicator, the sentinel
        // receiving version 1 proves `dispatch_pushes` ran and pruned the
        // departed member's push state before the same name rejoins.
        let _ = store::revoke(&lead.store, "worker-rejoin".to_owned(), now())
            .await
            .unwrap();
        let prune_fence = start_push_only_worker_node_with_notification(
            &lead,
            "worker-prune-fence",
            clock,
            AdmitNotification::Silent,
        )
        .await;
        lead.peering.on_member_removed("worker-rejoin");
        wait_for_store_version_within(&prune_fence, STORE_OPERATOR_POLICY, 1, fast_budget).await;

        // Rejoin with the same name and empty local state without writing a new
        // policy version: the Lead Daemon must push version 1 again.
        let worker_rejoined = start_push_only_worker_node(&lead, "worker-rejoin", clock).await;
        wait_for_store_version_within(
            &worker_rejoined,
            STORE_OPERATOR_POLICY,
            1,
            Duration::from_secs(2),
        )
        .await;

        worker_rejoined.owner.stop().await;
        prune_fence.owner.stop().await;
        lead.owner.stop().await;
    });
}

/// Per-peer control-state push retry backoff doubles on consecutive failures
/// and caps cleanly without overflow.
#[rstest]
#[case::first_failure_uses_base_delay(1, 200)]
#[case::second_failure_doubles(2, 400)]
#[case::third_failure_quadruples(3, 800)]
#[case::fourth_failure_is_8x(4, 1_600)]
#[case::eighth_failure_hits_cap(8, 25_600)]
#[case::ninth_failure_stays_at_cap(9, 25_600)]
#[case::max_failures_caps_without_overflow(u32::MAX, 25_600)]
fn control_push_retry_backoff_doubles_and_caps(
    #[case] consecutive_failures: u32,
    #[case] expected_ms: u64,
) {
    let base = Duration::from_millis(200);
    assert_eq!(
        super::retry_backoff_delay(base, consecutive_failures),
        Duration::from_millis(expected_ms)
    );
}
