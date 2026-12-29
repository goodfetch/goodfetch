//! Replicated control-state push, sync, monotonic version enforcement, and
//! per-member `[group_member.<name>]` settings isolation over loopback mutual
//! TLS (ADR 0055, issue 243).
#![expect(
    clippy::disallowed_methods,
    reason = "loopback tests write Lead Daemon TOML files from the test thread"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use goodfetch_counted_work::CountedWork;
use goodfetch_protocol::browser_cache::BROWSER_EXECUTABLE_PATH;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{CALL_CANCELLED, EngineInstance};
use goodfetch_protocol::group::{
    CONTROL_STATE_PUSH, ControlStateSnapshot, GROUP_MEMBER_RE_REPORT, GROUP_MEMBER_UNREACHABLE,
    GROUP_RE_REPORTING, HELLO, LEAD_EPOCH_STALE, LEAD_UNCONFIRMED, LeadEpoch, NOT_LEAD_DAEMON,
    PEER_PROTOCOL_VERSION, PeerControlStatePushParams, PeerControlStatePushResult,
    PeerControlStateSyncParams, PeerControlStateSyncResult, PeerHelloParams, PeerHelloResult,
    PeerMemberReReportParams, PeerMemberReReportResult, RetainedControlStateSnapshot, StoredMember,
    StoredReplicatedStore, WireStoredLimit,
};
use goodfetch_protocol::run::{LimitScope, LimitSetter};
use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_NAVIGATION};
use goodfetch_protocol::usage::{INSTALL, Limit, PERSON, REQUESTS};
use goodfetch_test_support::{TestEnv, real_time_runtime};
use jiff::Timestamp;
use rstest::rstest;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::super::Peering;
use super::super::loopback::{LoopbackPeerServices, clock_at, identity, name, now};
use super::super::wire::ask_peer;
use super::{replicate_control_state, sync_control_state};
use crate::control_state::{
    STORE_NAMED_TOKENS, STORE_OPERATOR_POLICY, STORE_USAGE_LIMITS, STORE_USER_CONFIGURATION,
};
use crate::events::{Events, EventsOptions};
use crate::group::identity::KeptIdentity;
use crate::group::store::{self, Certified, Joining, PromotionRestore, STORE};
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

fn re_report_params(
    member: &str,
    lead_epoch: LeadEpoch,
    snapshots: Vec<ControlStateSnapshot>,
    writeback_only: bool,
) -> PeerMemberReReportParams {
    let snapshot_epoch = LeadEpoch::new(lead_epoch.get().saturating_sub(1));
    re_report_params_with_epochs(
        member,
        lead_epoch,
        snapshots
            .into_iter()
            .map(|snapshot| (snapshot_epoch, snapshot))
            .collect(),
        writeback_only,
    )
}

fn re_report_params_with_epochs(
    member: &str,
    lead_epoch: LeadEpoch,
    snapshots: Vec<(LeadEpoch, ControlStateSnapshot)>,
    writeback_only: bool,
) -> PeerMemberReReportParams {
    PeerMemberReReportParams {
        protocol_version: PEER_PROTOCOL_VERSION,
        product: Product::Collie,
        product_version: identity().product_version,
        lead_epoch,
        member: member.to_owned(),
        slices: Vec::new(),
        charges: Vec::new(),
        journaled_usage: Vec::new(),
        audit_entries: Vec::new(),
        control_state_snapshots: snapshots
            .into_iter()
            .map(|(snap_epoch, snapshot)| RetainedControlStateSnapshot {
                lead_epoch: snap_epoch,
                snapshot,
            })
            .collect(),
        run_index_rows: Vec::new(),
        writebacks: Vec::new(),
        writeback_only,
    }
}

struct PromotedPeerNode {
    _env: TestEnv,
    owner: Arc<TaskOwner>,
    peering: Arc<Peering>,
    kept: KeptIdentity,
    store: UserStore,
}

async fn start_promoted_node_from_backup(
    lead: &PeerNode,
    member_name: &str,
    backup_members: Vec<StoredMember>,
    backup_stores: Vec<StoredReplicatedStore>,
    local_policy_on_disk: Option<&str>,
    clock: crate::clock::Clock,
) -> PromotedPeerNode {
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
    if let Some(policy) = local_policy_on_disk {
        std::fs::create_dir_all(settings.files().operator_policy().parent().unwrap()).unwrap();
        std::fs::write(settings.files().operator_policy(), policy).unwrap();
    }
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
    let initial_kept = KeptIdentity {
        name: member_name.to_owned(),
        key: key.kept(),
        certificate: signed.certificate,
        authority: authority.certificate().clone(),
        revocations: lead.kept.revocations.clone(),
        peer_address: address.clone(),
        lead_address: lead.kept.peer_address.clone(),
        lead_name: lead.kept.name.clone(),
        certificate_expires_at: now() + CERTIFICATE_LIFETIME,
        renew_at: now() + CERTIFICATE_LIFETIME,
    };
    assert!(
        store::joined(&store, initial_kept, LeadEpoch::new(1))
            .await
            .unwrap()
    );

    let mut members = backup_members;
    if let Some(self_entry) = members.iter_mut().find(|m| m.name == member_name) {
        self_entry.peer_address = address;
    }
    let previous_names: Vec<String> = members.iter().map(|m| m.name.clone()).collect();
    let expected_re_report: BTreeSet<String> = previous_names
        .iter()
        .filter(|m| m.as_str() != member_name && m.as_str() != lead.kept.name)
        .cloned()
        .collect();
    let promoted_kept = store::restore_from_promotion(
        &store,
        PromotionRestore {
            authority: authority.kept(),
            new_epoch: LeadEpoch::new(2),
            backup_epoch: LeadEpoch::new(1),
            backup_id: "test-backup".to_owned(),
            previous_lead_name: lead.kept.name.clone(),
            revocations: lead.kept.revocations.clone(),
            members,
            certificates: Vec::new(),
            replicated_stores: backup_stores,
            pending_erasures: Vec::new(),
        },
    )
    .await
    .unwrap();

    let recovery = super::super::initial_promotion_recovery(
        &promoted_kept,
        LeadEpoch::new(2),
        &previous_names,
        true,
        expected_re_report,
    );
    let peering = Arc::new(
        Peering::new_with_recovery(
            id,
            store.clone(),
            &promoted_kept,
            LeadEpoch::new(2),
            previous_names,
            true,
            recovery,
            clock,
            LoopbackPeerServices {
                settings: Some(settings),
                owner: Some(Arc::clone(&owner)),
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
    PromotedPeerNode {
        _env: env,
        owner,
        peering,
        kept: promoted_kept,
        store,
    }
}

/// Protected control-state publication waits for strict-majority durable
/// persistence, refuses when protection is unavailable or cancelled, never
/// treats non-lead cached authority as sufficient, confirms once delayed
/// replication reaches a majority, and aborts immediately on fencing
/// (ADR 0055, `## Confirmation across promotion`).
///
/// Covers: `story:3-113`, `error:group_member_unreachable`, `error:call_cancelled`, `error:not_lead_daemon`, `error:lead_epoch_stale`
#[test]
fn protected_control_store_waits_confirms_refuses_and_rejects_cached_authority() {
    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let lead = start_lead_node(clock).await;
        let stalling = StallingListener::start(true).await;

        // 3-member group `{lead, worker-a, worker-b}`: both peers unreachable.
        let _dead_b = admit_member(&lead, "worker-b", stalling.address.clone()).await;
        let worker_a_listener = listen_peer("127.0.0.1:0").await.unwrap();
        let worker_a_addr = worker_a_listener.local_address().unwrap().to_string();
        let worker_a_kept = admit_member(&lead, "worker-a", worker_a_addr).await;

        // Hold `worker-a` closed before starting its peer listener so both
        // peers are initially unreachable.
        drop(worker_a_listener);
        let cancel = CancellationToken::new();
        let v1 = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 51000\n";
        let err = lead
            .peering
            .publish_protected_control_store(
                STORE_OPERATOR_POLICY,
                Some(v1.to_owned()),
                clock.now() + Duration::from_millis(250),
                &cancel,
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), GROUP_MEMBER_UNREACHABLE.name);

        // Retrying the identical content while still lacking majority must
        // refuse rather than confirming locally cached v1.
        let retry_err = lead
            .peering
            .publish_protected_control_store(
                STORE_OPERATOR_POLICY,
                Some(v1.to_owned()),
                clock.now() + Duration::from_millis(150),
                &cancel,
            )
            .await
            .unwrap_err();
        assert_eq!(retry_err.code(), GROUP_MEMBER_UNREACHABLE.name);

        // Cancelling while waiting fails immediately with `call_cancelled`.
        let cancelled = CancellationToken::new();
        let cancel_trigger = cancelled.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            cancel_trigger.cancel();
        });
        let cancel_err = lead
            .peering
            .publish_protected_control_store(
                STORE_OPERATOR_POLICY,
                Some(v1.to_owned()),
                clock.now() + Duration::from_secs(5),
                &cancelled,
            )
            .await
            .unwrap_err();
        assert_eq!(cancel_err.code(), CALL_CANCELLED.name);

        // Bring `worker-a` up on a live address (delayed replication) and start
        // a waiting protected publish: once `worker-a` persists v1, 2/3 confirms!
        let _ = store::revoke(&lead.store, "worker-a".to_owned(), now())
            .await
            .unwrap();
        lead.peering.on_member_removed("worker-a");
        let worker_a = start_push_only_worker_node(&lead, "worker-a", clock).await;
        let confirmed = lead
            .peering
            .publish_protected_control_store(
                STORE_OPERATOR_POLICY,
                Some(v1.to_owned()),
                clock.now() + Duration::from_secs(5),
                &cancel,
            )
            .await
            .expect("protected change must confirm once strict majority persists it")
            .expect("snapshot");
        assert_eq!(confirmed.version, 1);
        assert_eq!(
            worker_a
                .peering
                .control_state
                .lock()
                .await
                .version(STORE_OPERATOR_POLICY),
            1
        );

        // Cached authority on non-lead `worker-a` cannot satisfy protected
        // actions or protected writes.
        assert_eq!(
            worker_a
                .peering
                .require_protected_action_allowed()
                .unwrap_err()
                .code(),
            NOT_LEAD_DAEMON.name
        );
        assert_eq!(
            worker_a
                .peering
                .publish_protected_control_store(
                    STORE_OPERATOR_POLICY,
                    Some(v1.to_owned()),
                    clock.now() + Duration::from_secs(1),
                    &cancel,
                )
                .await
                .unwrap_err()
                .code(),
            NOT_LEAD_DAEMON.name
        );

        // Fencing `lead` while waiting on an unreachable v2 aborts immediately
        // with `lead_epoch_stale` without waiting for the long deadline.
        worker_a.owner.stop().await;
        let lead_for_fence = Arc::clone(&lead.peering);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            let _ = lead_for_fence.admit_epoch(LeadEpoch::new(2)).await;
        });
        let v2 = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 52000\n";
        let fenced_err = tokio::time::timeout(
            Duration::from_secs(2),
            lead.peering.publish_protected_control_store(
                STORE_OPERATOR_POLICY,
                Some(v2.to_owned()),
                clock.now() + Duration::from_secs(30),
                &cancel,
            ),
        )
        .await
        .expect("fencing must wake protected publish immediately")
        .unwrap_err();
        assert_eq!(fenced_err.code(), LEAD_EPOCH_STALE.name);
        let _ = worker_a_kept;

        lead.owner.stop().await;
        stalling.owner.stop().await;
    });
}

/// A promoted Lead Daemon restored from an older backup suspends disputed
/// actions, blocks protected writes, skips local disk refreshes (preventing
/// version collisions), and gates `control_state.sync` (without flipping a
/// syncing peer's lead reachability to `false`) even after hand `--confirm`,
/// until a strict majority of the previous membership re-reports and
/// monotonically restores the acknowledged change (ADR 0055).
///
/// Covers: `story:3-113`, `error:group_re_reporting`
#[test]
fn promoted_lead_suspends_actions_and_recovers_from_re_reporting_peer_even_when_hand_confirmed() {
    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let lead = start_lead_node(clock).await;
        let worker_b = start_push_only_worker_node(&lead, "worker-b", clock).await;

        let v1 = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 11000\n";
        let v2 = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 22000\n";
        let v3 = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 33000\n";

        // Backup predates v2 (contains v1); worker-b cached v2 before promotion.
        worker_b
            .peering
            .apply_snapshots_at_epoch(
                LeadEpoch::new(1),
                vec![ControlStateSnapshot {
                    store: STORE_OPERATOR_POLICY.to_owned(),
                    version: 2,
                    content: Some(v2.to_owned()),
                }],
            )
            .await
            .unwrap();

        let backup_members = vec![
            StoredMember {
                name: "lead".to_owned(),
                peer_address: lead.kept.peer_address.clone(),
                joined_at: now(),
            },
            StoredMember {
                name: "worker-a".to_owned(),
                peer_address: "127.0.0.1:1".to_owned(),
                joined_at: now(),
            },
            StoredMember {
                name: "worker-b".to_owned(),
                peer_address: worker_b.kept.peer_address.clone(),
                joined_at: now(),
            },
        ];
        let backup_stores = vec![StoredReplicatedStore {
            store: STORE_OPERATOR_POLICY.to_owned(),
            version: 1,
            content: Some(v1.to_owned()),
        }];

        // Give promoted `worker-a` a conflicting local policy on disk to prove
        // `run_publish_control_state` skips disk refresh until recovery finishes.
        let local_stale = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 99999\n";
        let promoted = start_promoted_node_from_backup(
            &lead,
            "worker-a",
            backup_members,
            backup_stores,
            Some(local_stale),
            clock,
        )
        .await;

        // Hand `--confirm` confirms leadership but MUST NOT bypass recovery!
        let snap = promoted.peering.confirm_by_operator().unwrap();
        assert!(snap.confirmed && snap.confirmed_by_operator);

        // Give the background control-state publisher a moment to tick.
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            promoted
                .peering
                .control_state
                .lock()
                .await
                .version(STORE_OPERATOR_POLICY),
            1,
            "unreconciled promoted lead must not bump local disk version before recovery"
        );
        assert_eq!(
            promoted
                .peering
                .require_protected_action_allowed()
                .unwrap_err()
                .code(),
            GROUP_RE_REPORTING.name
        );
        let cancel = CancellationToken::new();
        assert_eq!(
            promoted
                .peering
                .publish_protected_control_store(
                    STORE_OPERATOR_POLICY,
                    Some(v3.to_owned()),
                    clock.now() + Duration::from_secs(1),
                    &cancel,
                )
                .await
                .unwrap_err()
                .code(),
            GROUP_RE_REPORTING.name
        );

        // `answer_control_state_sync` refuses with `group_re_reporting`, and
        // `run_sync_control_state` must not flip lead reachability to false.
        let sync_params = PeerControlStateSyncParams {
            protocol_version: PEER_PROTOCOL_VERSION,
            product: Product::Collie,
            product_version: identity().product_version,
            lead_epoch: LeadEpoch::new(2),
            versions: BTreeMap::new(),
        };
        assert_eq!(
            promoted
                .peering
                .answer_control_state_sync(PEER_PROTOCOL_VERSION, sync_params)
                .await
                .unwrap_err()
                .code(),
            GROUP_RE_REPORTING.name
        );

        let sync_env = TestEnv::new();
        let sync_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let sync_events = Events::start(
            EventsOptions::default(),
            EngineInstance::new("sync-test"),
            &sync_owner,
            CountedWork::default(),
        );
        let mut reach_sub = sync_events
            .subscribe_for_run(None, None, false, false)
            .await
            .expect("event subscription opens");
        let mut sync_kept = worker_b.kept.clone();
        sync_kept.lead_name = "worker-a".to_owned();
        sync_kept.lead_address = promoted.kept.peer_address.clone();
        let sync_store = UserStore::open(
            Home::new(sync_env.home().to_path_buf())
                .per_major(&identity().product_version)
                .join(STORE.file()),
            &STORE,
            None,
            Arc::clone(&sync_owner),
        );
        assert!(
            store::joined(&sync_store, sync_kept.clone(), LeadEpoch::new(2))
                .await
                .unwrap()
        );
        let sync_peering = Arc::new(
            Peering::new(
                identity(),
                sync_store,
                &sync_kept,
                LeadEpoch::new(2),
                Vec::new(),
                clock,
                LoopbackPeerServices {
                    events: Some(sync_events),
                    ..LoopbackPeerServices::default()
                },
            )
            .unwrap(),
        );
        let sync_task = sync_owner.part("sync");
        sync_task.spawn(sync_control_state(
            Arc::clone(&sync_peering),
            sync_task.part("loop"),
        ));
        tokio::time::sleep(Duration::from_millis(120)).await;
        sync_task.stop().await;
        let maybe_event = tokio::time::timeout(Duration::from_millis(40), reach_sub.next(8)).await;
        assert!(
            maybe_event.is_err(),
            "live group_re_reporting refusal must not flip lead reachability to false: {maybe_event:?}"
        );

        // A `writeback_only` re-report from `worker-b` must NOT complete recovery.
        let wb_reply: PeerMemberReReportResult = ask_peer(
            &worker_b.kept,
            "worker-a",
            &promoted.kept.peer_address,
            clock,
            Duration::from_secs(5),
            GROUP_MEMBER_RE_REPORT,
            &re_report_params("worker-b", LeadEpoch::new(2), Vec::new(), true),
        )
        .await
        .unwrap();
        assert!(!wb_reply.re_reporting_complete);
        assert_eq!(
            promoted
                .peering
                .require_protected_action_allowed()
                .unwrap_err()
                .code(),
            GROUP_RE_REPORTING.name
        );

        // Full re-report from `worker-b` carries v2: recovers v2 monotonically
        // and lifts disputed-action suspension (2/3 of previous members).
        let recovered: PeerMemberReReportResult = ask_peer(
            &worker_b.kept,
            "worker-a",
            &promoted.kept.peer_address,
            clock,
            Duration::from_secs(5),
            GROUP_MEMBER_RE_REPORT,
            &re_report_params(
                "worker-b",
                LeadEpoch::new(2),
                vec![ControlStateSnapshot {
                    store: STORE_OPERATOR_POLICY.to_owned(),
                    version: 2,
                    content: Some(v2.to_owned()),
                }],
                false,
            ),
        )
        .await
        .unwrap();
        assert!(recovered.re_reporting_complete);
        assert_eq!(
            promoted.peering.require_protected_action_allowed().unwrap(),
            LeadEpoch::new(2)
        );
        {
            let state = promoted.peering.control_state.lock().await;
            let entry = state.get(STORE_OPERATOR_POLICY).unwrap();
            assert_eq!(entry.version, 2);
            assert_eq!(entry.content.as_deref(), Some(v2));
        }

        // Update worker-b's lead pointer so promoted `worker-a` can push v3 and
        // confirm it across the 2/3 majority (`worker-a` + `worker-b`).
        let _ = store::switch_lead(
            &worker_b.store,
            "worker-a".to_owned(),
            promoted.kept.peer_address.clone(),
            LeadEpoch::new(2),
        )
        .await
        .unwrap();
        let confirmed_v3 = promoted
            .peering
            .publish_protected_control_store(
                STORE_OPERATOR_POLICY,
                Some(v3.to_owned()),
                clock.now() + Duration::from_secs(5),
                &cancel,
            )
            .await
            .expect("reconciled promoted lead must confirm v3 once worker-b persists it")
            .expect("v3 snapshot");
        assert_eq!(confirmed_v3.version, 3);

        sync_owner.stop().await;
        promoted.owner.stop().await;
        worker_b.owner.stop().await;
        lead.owner.stop().await;
    });
}

/// When the other peer is offline after promotion from an older backup, a
/// returning former Lead Daemon is fenced (`lead_epoch_stale`), demotes itself
/// while preserving its `replicated_stores`, and re-reports its newer
/// acknowledged snapshot so the promoted Lead Daemon recovers it and lifts
/// disputed-action suspension (ADR 0055).
///
/// Covers: `story:3-113`, `error:lead_epoch_stale`, `error:group_re_reporting`, `error:not_lead_daemon`
#[test]
fn promoted_lead_recovers_acknowledged_change_from_returning_fenced_former_lead() {
    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let lead = start_lead_node(clock).await;

        let v1 = "tokens=v1-active";
        let v2 = "tokens=v2-revoked";

        // Former lead durably persisted v1 then v2 after the backup at v1.
        let _ = lead
            .peering
            .publish_control_store(STORE_NAMED_TOKENS, Some(v1.to_owned()))
            .await
            .unwrap();
        let snap_v2 = lead
            .peering
            .publish_control_store(STORE_NAMED_TOKENS, Some(v2.to_owned()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snap_v2.version, 2);

        let backup_members = vec![
            StoredMember {
                name: "lead".to_owned(),
                peer_address: lead.kept.peer_address.clone(),
                joined_at: now(),
            },
            StoredMember {
                name: "worker-a".to_owned(),
                peer_address: "127.0.0.1:1".to_owned(),
                joined_at: now(),
            },
            StoredMember {
                name: "worker-b".to_owned(),
                peer_address: "127.0.0.1:2".to_owned(),
                joined_at: now(),
            },
        ];
        let backup_stores = vec![StoredReplicatedStore {
            store: STORE_NAMED_TOKENS.to_owned(),
            version: 1,
            content: Some(v1.to_owned()),
        }];

        // Promote `worker-a` from the older backup (v1) while `worker-b` is
        // offline, and hand-confirm leadership.
        let promoted = start_promoted_node_from_backup(
            &lead,
            "worker-a",
            backup_members,
            backup_stores,
            None,
            clock,
        )
        .await;
        promoted.peering.confirm_by_operator().unwrap();
        assert_eq!(
            promoted
                .peering
                .require_protected_action_allowed()
                .unwrap_err()
                .code(),
            GROUP_RE_REPORTING.name
        );

        // Returning former Lead Daemon `lead` contacts `worker-a` at stale
        // epoch 1: refused with `lead_epoch_stale` carrying epoch 2!
        let hello_err = ask_peer::<PeerHelloResult>(
            &lead.kept,
            "worker-a",
            &promoted.kept.peer_address,
            clock,
            Duration::from_secs(5),
            HELLO,
            &PeerHelloParams {
                protocol_version: PEER_PROTOCOL_VERSION,
                product: Product::Collie,
                product_version: identity().product_version,
                lead_epoch: LeadEpoch::new(1),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(hello_err.code(), LEAD_EPOCH_STALE.name);

        // Former lead admits epoch 2 (fencing itself) and transitions to a
        // member, preserving its `replicated_stores` and re-reporting v2!
        let _ = lead.peering.admit_epoch(LeadEpoch::new(2)).await.unwrap();
        assert_eq!(
            lead.peering.require_confirmed_lead().unwrap_err().code(),
            LEAD_EPOCH_STALE.name
        );
        lead.peering
            .transition_fenced_lead_to_member(
                "worker-a",
                &promoted.kept.peer_address,
                LeadEpoch::new(2),
            )
            .await;

        // Returning former lead is now demoted and can never act as lead.
        assert_eq!(
            lead.peering
                .require_protected_action_allowed()
                .unwrap_err()
                .code(),
            NOT_LEAD_DAEMON.name
        );

        // Promoted `worker-a` recovered v2 monotonically from the returning
        // fenced former lead and reached 2/3 of `previous_members` -> Ready!
        assert_eq!(
            promoted.peering.require_protected_action_allowed().unwrap(),
            LeadEpoch::new(2)
        );
        let recovered_entry = promoted
            .peering
            .control_state
            .lock()
            .await
            .get(STORE_NAMED_TOKENS)
            .cloned()
            .expect("recovered tokens");
        assert_eq!(recovered_entry.version, 2);
        assert_eq!(recovered_entry.content.as_deref(), Some(v2));

        // Verify persisted SQLite store on `worker-a` also durably holds v2.
        let persisted = store::load_replicated_stores_with_epoch(&promoted.store)
            .await
            .unwrap();
        assert!(
            persisted
                .iter()
                .any(|(_, s)| s.store == STORE_NAMED_TOKENS && s.version == 2),
            "promoted lead must durably persist recovered v2: {persisted:?}"
        );

        promoted.owner.stop().await;
        lead.owner.stop().await;
    });
}

struct PromotedNodeOptions<'a> {
    advertised_address: Option<String>,
    local_policy_on_disk: Option<&'a str>,
    spawn_replicator: bool,
}

async fn start_promoted_node_custom(
    lead: &PeerNode,
    member_name: &str,
    backup_members: Vec<StoredMember>,
    backup_stores: Vec<StoredReplicatedStore>,
    options: PromotedNodeOptions<'_>,
    clock: crate::clock::Clock,
) -> (PromotedPeerNode, String) {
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
    if let Some(policy) = options.local_policy_on_disk {
        std::fs::create_dir_all(settings.files().operator_policy().parent().unwrap()).unwrap();
        std::fs::write(settings.files().operator_policy(), policy).unwrap();
    }
    let store = UserStore::open(
        home.per_major(&id.product_version).join(STORE.file()),
        &STORE,
        None,
        Arc::clone(&owner),
    );
    let listener = listen_peer("127.0.0.1:0").await.unwrap();
    let listen_address = listener.local_address().unwrap().to_string();
    let advertised = options
        .advertised_address
        .unwrap_or_else(|| listen_address.clone());

    let authority = lead.authority.as_ref().unwrap();
    let key = GroupMemberKey::generate().unwrap();
    let signed = authority
        .sign(&name(member_name), &key.public_key(), now())
        .unwrap();
    let initial_kept = KeptIdentity {
        name: member_name.to_owned(),
        key: key.kept(),
        certificate: signed.certificate,
        authority: authority.certificate().clone(),
        revocations: lead.kept.revocations.clone(),
        peer_address: advertised.clone(),
        lead_address: lead.kept.peer_address.clone(),
        lead_name: lead.kept.name.clone(),
        certificate_expires_at: now() + CERTIFICATE_LIFETIME,
        renew_at: now() + CERTIFICATE_LIFETIME,
    };
    assert!(
        store::joined(&store, initial_kept, LeadEpoch::new(1))
            .await
            .unwrap()
    );

    let mut members = backup_members;
    if let Some(self_entry) = members.iter_mut().find(|m| m.name == member_name) {
        self_entry.peer_address.clone_from(&advertised);
    }
    let previous_names: Vec<String> = members.iter().map(|m| m.name.clone()).collect();
    let expected_re_report: BTreeSet<String> = previous_names
        .iter()
        .filter(|m| m.as_str() != member_name && m.as_str() != lead.kept.name)
        .cloned()
        .collect();
    let promoted_kept = store::restore_from_promotion(
        &store,
        PromotionRestore {
            authority: authority.kept(),
            new_epoch: LeadEpoch::new(2),
            backup_epoch: LeadEpoch::new(1),
            backup_id: "test-backup".to_owned(),
            previous_lead_name: lead.kept.name.clone(),
            revocations: lead.kept.revocations.clone(),
            members,
            certificates: Vec::new(),
            replicated_stores: backup_stores,
            pending_erasures: Vec::new(),
        },
    )
    .await
    .unwrap();

    let recovery = super::super::initial_promotion_recovery(
        &promoted_kept,
        LeadEpoch::new(2),
        &previous_names,
        true,
        expected_re_report,
    );
    let peering = Arc::new(
        Peering::new_with_recovery(
            id,
            store.clone(),
            &promoted_kept,
            LeadEpoch::new(2),
            previous_names,
            true,
            recovery,
            clock,
            LoopbackPeerServices {
                settings: Some(settings),
                owner: Some(Arc::clone(&owner)),
                ..LoopbackPeerServices::default()
            },
        )
        .unwrap(),
    );
    peering.set_self_peer(Arc::downgrade(&peering));
    peering.hydrate_control_state().await;
    if options.spawn_replicator {
        owner.spawn(replicate_control_state(
            Arc::clone(&peering),
            owner.part("control state replication"),
        ));
    }
    owner.spawn(Arc::clone(&peering).serve(listener, owner.part("peer link")));
    (
        PromotedPeerNode {
            _env: env,
            owner,
            peering,
            kept: promoted_kept,
            store,
        },
        listen_address,
    )
}

/// Regression for disp-B1 (2a): a partitioned epoch-1 Lead Daemon with an
/// unconfirmed local `v3` returning to a reconciled epoch-2 Lead Daemon
/// holding `v2` neither overwrites `v2` nor falsely acknowledges `v3`, and
/// receives epoch-2 `v2` (over both push and sync) overwriting its stale
/// epoch-1 `v3` in memory and SQLite.
///
/// Covers: `story:3-113`
#[test]
fn partitioned_epoch1_lead_with_unconfirmed_v3_cannot_overwrite_or_falsely_ack_epoch2_v2() {
    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let lead = start_lead_node(clock).await;
        let worker_b = start_push_only_worker_node(&lead, "worker-b", clock).await;

        let tok_v1 = "tokens=v1-initial";
        let tok_v2 = "tokens=v2-revoked";
        let tok_v3_stale = "tokens=v3-unconfirmed-partitioned-epoch1";
        let pol_v1 = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 10000\n";
        let pol_v2 = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 20000\n";
        let pol_v3_stale = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 30000\n";

        // Publish v1 -> v2 -> partitioned unconfirmed v3 on epoch-1 `lead`.
        for (store_name, vals) in [
            (STORE_NAMED_TOKENS, [tok_v1, tok_v2, tok_v3_stale]),
            (STORE_OPERATOR_POLICY, [pol_v1, pol_v2, pol_v3_stale]),
        ] {
            for val in vals {
                let _ = lead
                    .peering
                    .publish_control_store(store_name, Some(val.to_owned()))
                    .await
                    .unwrap();
            }
            assert_eq!(
                lead.peering.control_state.lock().await.version(store_name),
                3
            );
        }

        // `worker-b` cached acknowledged epoch-1 v2 before promotion.
        worker_b
            .peering
            .apply_snapshots_at_epoch(
                LeadEpoch::new(1),
                vec![
                    ControlStateSnapshot {
                        store: STORE_NAMED_TOKENS.to_owned(),
                        version: 2,
                        content: Some(tok_v2.to_owned()),
                    },
                    ControlStateSnapshot {
                        store: STORE_OPERATOR_POLICY.to_owned(),
                        version: 2,
                        content: Some(pol_v2.to_owned()),
                    },
                ],
            )
            .await
            .unwrap();

        let backup_members = vec![
            StoredMember {
                name: "lead".to_owned(),
                peer_address: lead.kept.peer_address.clone(),
                joined_at: now(),
            },
            StoredMember {
                name: "worker-a".to_owned(),
                peer_address: "127.0.0.1:1".to_owned(),
                joined_at: now(),
            },
            StoredMember {
                name: "worker-b".to_owned(),
                peer_address: worker_b.kept.peer_address.clone(),
                joined_at: now(),
            },
        ];
        let backup_stores = vec![
            StoredReplicatedStore {
                store: STORE_NAMED_TOKENS.to_owned(),
                version: 1,
                content: Some(tok_v1.to_owned()),
            },
            StoredReplicatedStore {
                store: STORE_OPERATOR_POLICY.to_owned(),
                version: 1,
                content: Some(pol_v1.to_owned()),
            },
        ];

        // Promote `worker-a` at epoch 2 without background pushes yet so we can
        // observe the exact re-report, push-ack, and sync behavior step by step.
        let (promoted, _) = start_promoted_node_custom(
            &lead,
            "worker-a",
            backup_members,
            backup_stores,
            PromotedNodeOptions {
                advertised_address: None,
                local_policy_on_disk: None,
                spawn_replicator: false,
            },
            clock,
        )
        .await;
        promoted.peering.confirm_by_operator().unwrap();

        // `worker-b` re-reports v2 -> `worker-a` reconciles (2/3) and promotes
        // its reconciled rows to `(epoch 2, v2)`.
        let recovered: PeerMemberReReportResult = ask_peer(
            &worker_b.kept,
            "worker-a",
            &promoted.kept.peer_address,
            clock,
            Duration::from_secs(5),
            GROUP_MEMBER_RE_REPORT,
            &re_report_params(
                "worker-b",
                LeadEpoch::new(2),
                vec![
                    ControlStateSnapshot {
                        store: STORE_NAMED_TOKENS.to_owned(),
                        version: 2,
                        content: Some(tok_v2.to_owned()),
                    },
                    ControlStateSnapshot {
                        store: STORE_OPERATOR_POLICY.to_owned(),
                        version: 2,
                        content: Some(pol_v2.to_owned()),
                    },
                ],
                false,
            ),
        )
        .await
        .unwrap();
        assert!(recovered.re_reporting_complete);
        assert_eq!(
            promoted.peering.require_protected_action_allowed().unwrap(),
            LeadEpoch::new(2)
        );

        // Returning partitioned `lead` is fenced at epoch 2, demotes, and sends
        // its stale epoch-1 `v3` in `group.member.re_report`.
        let _ = lead.peering.admit_epoch(LeadEpoch::new(2)).await.unwrap();
        lead.peering
            .transition_fenced_lead_to_member(
                "worker-a",
                &promoted.kept.peer_address,
                LeadEpoch::new(2),
            )
            .await;

        // 1. Reconciled `worker-a` MUST keep `(epoch 2, v2)` and MUST NOT adopt
        //    stale epoch-1 `v3` or credit `lead` with acking version 3.
        {
            let state = promoted.peering.control_state.lock().await;
            let tok = state.get(STORE_NAMED_TOKENS).unwrap();
            assert_eq!(tok.lead_epoch, LeadEpoch::new(2));
            assert_eq!(tok.version, 2);
            assert_eq!(tok.content.as_deref(), Some(tok_v2));
            let pol = state.get(STORE_OPERATOR_POLICY).unwrap();
            assert_eq!(pol.lead_epoch, LeadEpoch::new(2));
            assert_eq!(pol.version, 2);
            assert_eq!(pol.content.as_deref(), Some(pol_v2));
        }
        assert!(
            promoted
                .peering
                .control_protection
                .lock()
                .check_confirmed(STORE_NAMED_TOKENS, 3)
                .is_err(),
            "post-reconciliation re-report must never credit returning lead's stale v3"
        );

        // 2. Pushing an unrelated store at epoch 2 to `lead` MUST NOT return
        //    stale epoch-1 `v3` in `reply.versions` (no false ack at epoch 2).
        let probe_push: PeerControlStatePushResult = ask_peer(
            &promoted.kept,
            "lead",
            &lead.kept.peer_address,
            clock,
            Duration::from_secs(5),
            CONTROL_STATE_PUSH,
            &PeerControlStatePushParams {
                protocol_version: PEER_PROTOCOL_VERSION,
                product: Product::Collie,
                product_version: identity().product_version,
                lead_epoch: LeadEpoch::new(2),
                snapshots: vec![ControlStateSnapshot {
                    store: STORE_USER_CONFIGURATION.to_owned(),
                    version: 1,
                    content: Some("version = \"0.1\"\n".to_owned()),
                }],
            },
        )
        .await
        .unwrap();
        assert_eq!(probe_push.versions.get(STORE_USER_CONFIGURATION), Some(&1));
        assert_eq!(
            probe_push.versions.get(STORE_NAMED_TOKENS),
            None,
            "returning peer must omit stale epoch-1 v3 from epoch-2 push acks"
        );
        assert_eq!(probe_push.versions.get(STORE_OPERATOR_POLICY), None);

        // 3. Push path: epoch-2 `(epoch 2, v2)` overwrites stale `(epoch 1, v3)`
        //    on `lead` for `STORE_OPERATOR_POLICY`.
        let push_v2: PeerControlStatePushResult = ask_peer(
            &promoted.kept,
            "lead",
            &lead.kept.peer_address,
            clock,
            Duration::from_secs(5),
            CONTROL_STATE_PUSH,
            &PeerControlStatePushParams {
                protocol_version: PEER_PROTOCOL_VERSION,
                product: Product::Collie,
                product_version: identity().product_version,
                lead_epoch: LeadEpoch::new(2),
                snapshots: vec![ControlStateSnapshot {
                    store: STORE_OPERATOR_POLICY.to_owned(),
                    version: 2,
                    content: Some(pol_v2.to_owned()),
                }],
            },
        )
        .await
        .unwrap();
        assert_eq!(push_v2.versions.get(STORE_OPERATOR_POLICY), Some(&2));
        assert_eq!(push_v2.versions.get(STORE_NAMED_TOKENS), None);

        // 4. Sync path: `sync_control_state` on `lead` sends `versions_for_epoch(2)`
        //    (omitting epoch-1 `v3`) and overwrites `STORE_NAMED_TOKENS` with
        //    `(epoch 2, v2)` in memory and SQLite.
        sync_control_state(
            Arc::clone(&lead.peering),
            lead.owner.part("returning lead sync"),
        )
        .await;
        {
            let state = lead.peering.control_state.lock().await;
            let tok = state.get(STORE_NAMED_TOKENS).unwrap();
            assert_eq!(tok.lead_epoch, LeadEpoch::new(2));
            assert_eq!(tok.version, 2);
            assert_eq!(tok.content.as_deref(), Some(tok_v2));
            let pol = state.get(STORE_OPERATOR_POLICY).unwrap();
            assert_eq!(pol.lead_epoch, LeadEpoch::new(2));
            assert_eq!(pol.version, 2);
            assert_eq!(pol.content.as_deref(), Some(pol_v2));
        }
        let persisted = store::load_replicated_stores_with_epoch(&lead.store)
            .await
            .unwrap();
        assert!(
            persisted.iter().any(|(ep, s)| {
                *ep == LeadEpoch::new(2)
                    && s.store == STORE_NAMED_TOKENS
                    && s.version == 2
                    && s.content.as_deref() == Some(tok_v2)
            }),
            "SQLite on returning lead must hold epoch-2 v2: {persisted:?}"
        );
        assert!(
            persisted.iter().any(|(ep, s)| {
                *ep == LeadEpoch::new(2)
                    && s.store == STORE_OPERATOR_POLICY
                    && s.version == 2
                    && s.content.as_deref() == Some(pol_v2)
            }),
            "SQLite on returning lead must hold epoch-2 v2 policy: {persisted:?}"
        );

        promoted.owner.stop().await;
        worker_b.owner.stop().await;
        lead.owner.stop().await;
    });
}

/// Regression for disp-B1 (2b): an unconfirmed restarting Lead Daemon skips
/// local disk refreshes (preventing divergent version bumps) and refuses both
/// `publish_control_store` and `publish_protected_control_store` with
/// `lead_unconfirmed`, then automatically refreshes once confirmed.
///
/// Covers: `story:3-113`, `error:lead_unconfirmed`
#[test]
fn unconfirmed_restarting_lead_skips_disk_refresh_and_refuses_publish_control_store() {
    real_time_runtime().block_on(async {
        let clock = clock_at(now());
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

        let policy_v1 = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 15000\n";
        let policy_v2 = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 25000\n";
        store::save_replicated_store_at_epoch(
            &store,
            epoch,
            ControlStateSnapshot {
                store: STORE_OPERATOR_POLICY.to_owned(),
                version: 1,
                content: Some(policy_v1.to_owned()),
            },
        )
        .await
        .unwrap();
        std::fs::create_dir_all(settings.files().operator_policy().parent().unwrap()).unwrap();
        std::fs::write(settings.files().operator_policy(), policy_v2).unwrap();

        // Restarting 3-member Lead Daemon (`promoted = false`): starts Unconfirmed.
        let peering = Arc::new(
            Peering::new(
                id,
                store.clone(),
                &kept,
                epoch,
                vec![
                    "lead".to_owned(),
                    "worker-a".to_owned(),
                    "worker-b".to_owned(),
                ],
                clock,
                LoopbackPeerServices {
                    settings: Some(settings.clone()),
                    owner: Some(Arc::clone(&owner)),
                    ..LoopbackPeerServices::default()
                },
            )
            .unwrap(),
        );
        assert!(peering.is_unconfirmed());
        peering.hydrate_control_state().await;
        owner.spawn(replicate_control_state(
            Arc::clone(&peering),
            owner.part("control state replication"),
        ));
        owner.spawn(Arc::clone(&peering).serve(listener, owner.part("peer link")));

        settings.notify_written();
        tokio::time::sleep(Duration::from_millis(120)).await;
        {
            let state = peering.control_state.lock().await;
            let entry = state.get(STORE_OPERATOR_POLICY).unwrap();
            assert_eq!(
                entry.version, 1,
                "unconfirmed restarting lead must skip disk refresh"
            );
            assert_eq!(entry.content.as_deref(), Some(policy_v1));
        }

        // Direct publish_control_store and publish_protected_control_store both
        // refuse with `lead_unconfirmed` without mutating memory or SQLite.
        let direct_err = peering
            .publish_control_store(STORE_OPERATOR_POLICY, Some(policy_v2.to_owned()))
            .await
            .unwrap_err();
        assert_eq!(direct_err.code(), LEAD_UNCONFIRMED.name);
        let cancel = CancellationToken::new();
        let protected_err = peering
            .publish_protected_control_store(
                STORE_OPERATOR_POLICY,
                Some(policy_v2.to_owned()),
                clock.now() + Duration::from_secs(1),
                &cancel,
            )
            .await
            .unwrap_err();
        assert_eq!(protected_err.code(), LEAD_UNCONFIRMED.name);
        assert_eq!(
            peering
                .control_state
                .lock()
                .await
                .version(STORE_OPERATOR_POLICY),
            1
        );

        // Once confirmed, the waiting publisher wakes up and publishes v2 from disk.
        peering.confirm_by_operator().unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if peering
                    .control_state
                    .lock()
                    .await
                    .version(STORE_OPERATOR_POLICY)
                    >= 2
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("confirmed restarting lead must wake and publish policy_v2 from disk");
        assert_eq!(
            peering
                .control_state
                .lock()
                .await
                .get(STORE_OPERATOR_POLICY)
                .unwrap()
                .content
                .as_deref(),
            Some(policy_v2)
        );

        owner.stop().await;
    });
}

/// Toggleable loopback TCP proxy modeling a bidirectional network partition
/// without releasing the listening port.
struct PartitionedProxy {
    address: String,
    owner: TaskOwner,
    open: Arc<AtomicBool>,
    dropped_count: Arc<AtomicU64>,
}

impl PartitionedProxy {
    async fn start(target: String, initially_open: bool) -> Self {
        let listener = listen_peer("127.0.0.1:0").await.unwrap();
        let address = listener.local_address().unwrap().to_string();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let token = owner.token().clone();
        let open = Arc::new(AtomicBool::new(initially_open));
        let dropped_count = Arc::new(AtomicU64::new(0));
        let open_flag = Arc::clone(&open);
        let dropped = Arc::clone(&dropped_count);
        let worker_owner = owner.part("proxy links");
        owner.spawn(async move {
            loop {
                let mut inbound = tokio::select! {
                    () = token.cancelled() => return,
                    accepted = listener.accept() => match accepted {
                        Ok(stream) => stream,
                        Err(_) => return,
                    },
                };
                if !open_flag.load(Ordering::Acquire) {
                    dropped.fetch_add(1, Ordering::Relaxed);
                    drop(inbound);
                    continue;
                }
                let target_addr = target.clone();
                worker_owner.spawn(async move {
                    if let Ok(mut outbound) = crate::transport::connect_peer(&target_addr).await {
                        let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                    }
                });
            }
        });
        Self {
            address,
            owner,
            open,
            dropped_count,
        }
    }
}

/// Regression for rev-B3 & disp-B3 (2c): when a promoted Lead Daemon is
/// initially partitioned from `worker-b` (first outbound notify fails, then
/// inbound re-report fails), `notify_promotion_until_reconciled` retries
/// `group.promotion.notify` until delivered and `worker-b`'s coalesced
/// `spawn_re_report_retry` automatically delivers `group.member.re_report` once
/// the return path heals — recovering `v2` and lifting `group_re_reporting`
/// with zero manual `GROUP_MEMBER_RE_REPORT` RPCs.
///
/// Covers: `story:3-113`, `error:group_re_reporting`
#[test]
fn partitioned_worker_auto_recovers_via_retried_promotion_notify_and_re_report_retry() {
    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let lead = start_lead_node(clock).await;
        let worker_b = start_push_only_worker_node(&lead, "worker-b", clock).await;
        worker_b
            .peering
            .set_self_peer(Arc::downgrade(&worker_b.peering));
        let starter: &crate::tasks::TaskStarter = &worker_b.owner;
        let _ = worker_b.peering.group_owner.set(starter.clone());

        let v1 = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 11000\n";
        let v2 = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 22000\n";
        worker_b
            .peering
            .apply_snapshots_at_epoch(
                LeadEpoch::new(1),
                vec![ControlStateSnapshot {
                    store: STORE_OPERATOR_POLICY.to_owned(),
                    version: 2,
                    content: Some(v2.to_owned()),
                }],
            )
            .await
            .unwrap();

        // Partitioned proxies in both directions:
        // - `proxy_to_b` gates `worker-a -> worker-b` (`GROUP_PROMOTION_NOTIFY`).
        // - `proxy_to_promoted` gates `worker-b -> worker-a` (`GROUP_MEMBER_RE_REPORT`).
        let proxy_to_b = PartitionedProxy::start(worker_b.kept.peer_address.clone(), false).await;
        let promoted_listener = listen_peer("127.0.0.1:0").await.unwrap();
        let promoted_real_addr = promoted_listener.local_address().unwrap().to_string();
        drop(promoted_listener);
        let proxy_to_promoted = PartitionedProxy::start(promoted_real_addr, false).await;

        let backup_members = vec![
            StoredMember {
                name: "lead".to_owned(),
                peer_address: "127.0.0.1:1".to_owned(),
                joined_at: now(),
            },
            StoredMember {
                name: "worker-a".to_owned(),
                peer_address: proxy_to_promoted.address.clone(),
                joined_at: now(),
            },
            StoredMember {
                name: "worker-b".to_owned(),
                peer_address: proxy_to_b.address.clone(),
                joined_at: now(),
            },
        ];
        let backup_stores = vec![StoredReplicatedStore {
            store: STORE_OPERATOR_POLICY.to_owned(),
            version: 1,
            content: Some(v1.to_owned()),
        }];

        let (promoted, listen_addr) = start_promoted_node_custom(
            &lead,
            "worker-a",
            backup_members,
            backup_stores,
            PromotedNodeOptions {
                advertised_address: Some(proxy_to_promoted.address.clone()),
                local_policy_on_disk: None,
                spawn_replicator: true,
            },
            clock,
        )
        .await;
        // Re-bind `proxy_to_promoted` to the actual promoted listener address.
        proxy_to_promoted.owner.stop().await;
        let proxy_to_promoted = PartitionedProxy::start(listen_addr, false).await;
        // Update stored lead/peer address on `promoted` to the live proxy address.
        let _ = store::switch_lead(
            &promoted.store,
            "worker-a".to_owned(),
            proxy_to_promoted.address.clone(),
            LeadEpoch::new(2),
        )
        .await;
        // Keep `promoted`'s peer_address aligned with `proxy_to_promoted.address`.
        let proxy_addr_for_db = proxy_to_promoted.address.clone();
        promoted
            .store
            .write(move |conn| {
                conn.prepare_cached("UPDATE identity SET peer_address = ?1, lead_address = ?1")?
                    .execute([proxy_addr_for_db])?;
                Ok(())
            })
            .await
            .unwrap();

        let notify_owner = promoted.owner.part("promotion notify");
        notify_owner.spawn(super::super::backup::notify_promotion_until_reconciled(
            Arc::clone(&promoted.peering),
            notify_owner.part("loop"),
            false,
        ));

        // Phase 1: `proxy_to_b` is closed -> `notify_promotion_until_reconciled`
        // fails its initial attempt and enters exponential backoff retry.
        let budget = Duration::from_secs(5);
        tokio::time::timeout(budget, async {
            while proxy_to_b.dropped_count.load(Ordering::Relaxed) == 0 {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("notify_promotion_until_reconciled must attempt notify to partitioned worker-b");
        assert!(promoted.peering.require_protected_action_allowed().is_err());

        // Phase 2: heal `worker-a -> worker-b` ONLY while keeping `worker-b -> worker-a`
        // partitioned. `notify_promotion_until_reconciled` retries and delivers
        // `GROUP_PROMOTION_NOTIFY`; `worker-b` switches lead to `worker-a` and
        // fails its inline `re_report_to_lead()`, spawning `spawn_re_report_retry`.
        proxy_to_b.open.store(true, Ordering::Release);
        tokio::time::timeout(budget, async {
            loop {
                let switched = store::identity(&worker_b.store)
                    .await
                    .ok()
                    .flatten()
                    .is_some_and(|(kept, _)| kept.lead_name == "worker-a");
                if switched && proxy_to_promoted.dropped_count.load(Ordering::Relaxed) >= 1 {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("retried notify must reach worker-b and trigger inline re_report attempt");

        // Stop `notify_promotion_until_reconciled` BEFORE opening the return
        // path so only `worker-b`'s `spawn_re_report_retry` can complete recovery.
        notify_owner.stop().await;
        assert_eq!(
            promoted
                .peering
                .require_control_state_reconciled()
                .unwrap_err()
                .code(),
            GROUP_RE_REPORTING.name
        );

        // Phase 3: heal `worker-b -> worker-a`: `spawn_re_report_retry` retries
        // automatically, recovers v2, and lifts `group_re_reporting`.
        proxy_to_promoted.open.store(true, Ordering::Release);
        tokio::time::timeout(budget, async {
            loop {
                if promoted.peering.require_protected_action_allowed().is_ok() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("spawn_re_report_retry must automatically reconcile promoted lead");

        let entry = promoted
            .peering
            .control_state
            .lock()
            .await
            .get(STORE_OPERATOR_POLICY)
            .cloned()
            .expect("recovered policy");
        assert_eq!(entry.lead_epoch, LeadEpoch::new(2));
        assert_eq!(entry.version, 2);
        assert_eq!(entry.content.as_deref(), Some(v2));

        proxy_to_promoted.owner.stop().await;
        proxy_to_b.owner.stop().await;
        promoted.owner.stop().await;
        worker_b.owner.stop().await;
        lead.owner.stop().await;
    });
}

async fn start_mock_k8s_statefulset_server(
    lead_pod: String,
    replicas: i32,
    owner: &TaskOwner,
) -> String {
    use http_body_util::Full;
    use hyper::body::{Bytes, Incoming};
    use hyper::service::service_fn;
    use hyper::{Request, Response, StatusCode};
    use hyper_util::rt::TokioIo;

    let listener = listen_peer("127.0.0.1:0").await.unwrap();
    let addr = listener.local_address().unwrap().to_string();
    let stopped = owner.token().clone();
    owner.spawn(async move {
        loop {
            let stream = tokio::select! {
                () = stopped.cancelled() => return,
                accepted = listener.accept() => match accepted {
                    Ok(stream) => stream,
                    Err(_) => return,
                },
            };
            let lead_pod = lead_pod.clone();
            let io = TokioIo::new(stream);
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(
                    io,
                    service_fn(move |req: Request<Incoming>| {
                        let lead_pod = lead_pod.clone();
                        async move {
                            let body = if req.uri().path()
                                == "/apis/apps/v1/namespaces/goodfetch-ns/statefulsets/goodfetch"
                            {
                                json!({
                                    "spec": {
                                        "replicas": replicas,
                                        "template": {
                                            "metadata": {
                                                "annotations": { "goodfetch.io/lead": lead_pod }
                                            },
                                            "spec": { "containers": [] }
                                        }
                                    },
                                    "status": { "updateRevision": "goodfetch-rev-2" }
                                })
                                .to_string()
                            } else {
                                "{}".to_owned()
                            };
                            Ok::<_, hyper::Error>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap(),
                            )
                        }
                    }),
                )
                .await;
        }
    });
    format!("http://{addr}")
}

/// Runs `probe` inside an attached engine context on `env` (with `group`
/// contribution registered so `group-store.sqlite` is attached), returning the
/// JSON reply.
async fn run_resume_engine_probe<F, Fut>(env: &TestEnv, probe: F) -> serde_json::Value
where
    F: FnOnce(super::super::PeerHost) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<serde_json::Value, crate::call_error::CallError>>
        + Send
        + 'static,
{
    use goodfetch_protocol::catalog::{
        Operation, OperationClass, OperationKind, Reach, Stability, schema_of,
    };
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    use crate::composition::{CallContext, Composition, Contribution, Handler};
    use crate::engine::{Dependencies, Engine};
    use crate::entropy::Entropy;
    use crate::home::RunStateLocation;
    use crate::run_state::RunStateOptions;
    use crate::sync::Mutex;
    use crate::transport::{self, Network};

    const RESUME_PROBE: Operation = Operation {
        name: "test.resume_probe",
        description: "Exercises peering::resume on a real EngineContext.",
        class: OperationClass::Read,
        kind: OperationKind::RoundTrip,
        reach: Reach::AllSurfaces,
        params: schema_of::<serde_json::Value>,
        result: schema_of::<serde_json::Value>,
        events: &[],
        cancellable: true,
        input: None,
        bound: None,
        stability: Stability::Experimental,
        deprecated: None,
        arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
    };

    let probe = Arc::new(Mutex::new(Some(probe)));
    let contribution = Contribution::new("test_resume_probe").with_handler(Handler::new(
        &RESUME_PROBE,
        move |_: serde_json::Value, ctx: CallContext| {
            let probe = Arc::clone(&probe);
            async move {
                let run = probe.lock().take().expect("resume probe called once");
                let engine = ctx.engine().clone();
                let local_dispatcher = engine
                    .local_dispatcher()
                    .expect("invariant: engine startup wires local_dispatcher");
                let host = super::super::PeerHost {
                    engine,
                    runs: ctx.runs().clone(),
                    live_view: ctx.daemon_live_view(),
                    local_dispatcher,
                };
                run(host).await
            }
        },
    ));
    let engine = Engine::new(
        identity(),
        &Composition::default()
            .with(crate::group::contribution())
            .with(contribution),
    )
    .unwrap();
    let deps = Dependencies {
        environment: BTreeMap::new(),
        keychain: crate::secrets::Keychain::absent(),
        home: Home::new(env.home().to_owned()),
        clock: clock_at(now()),
        entropy: Entropy::seeded(env.seed()),
        blocking: BlockingPolicy::Threads,
        run_state_location: RunStateLocation::PerMajor,
        run_state: RunStateOptions::default(),
        politeness: crate::politeness::PolitenessOptions::default(),
    };
    let (network, dialer) = transport::in_memory();
    let talk = async {
        let (reader, mut writer) = dialer.connect().await.unwrap().split();
        let mut lines = BufReader::new(reader).lines();
        let mut open = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 0,
            "method": "hello",
            "params": {
                "protocol_version": "0.1",
                "surface": "sdk_typescript",
                "needs": "collie",
                "product_version": "0.4.0",
            },
        }))
        .unwrap();
        open.push(b'\n');
        writer.write_all(&open).await.unwrap();
        let hello_reply: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert!(hello_reply.get("result").is_some(), "{hello_reply}");

        let mut call = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": RESUME_PROBE.name,
            "params": {},
        }))
        .unwrap();
        call.push(b'\n');
        writer.write_all(&call).await.unwrap();
        let reply: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        writer.shutdown().await.unwrap();
        reply
    };
    let (served, reply) = tokio::join!(engine.run_attached(Network::InMemory(network), deps), talk);
    served.unwrap();
    reply
}

async fn seed_promoted_store_for_resume(
    env: &TestEnv,
    authority: &GroupAuthority,
    revocations: rustls::pki_types::CertificateRevocationListDer<'static>,
    promoted_name: &str,
    previous_lead: &str,
    other_member: &str,
    v1: &str,
) -> (String, KeptIdentity) {
    let probe_listener = listen_peer("127.0.0.1:0").await.unwrap();
    let promoted_addr = probe_listener.local_address().unwrap().to_string();
    drop(probe_listener);

    let home = Home::new(env.home().to_path_buf());
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let store = UserStore::open(
        home.per_major(&identity().product_version)
            .join(STORE.file()),
        &STORE,
        None,
        Arc::clone(&owner),
    );
    let key = GroupMemberKey::generate().unwrap();
    let signed = authority
        .sign(&name(promoted_name), &key.public_key(), now())
        .unwrap();
    let initial_kept = KeptIdentity {
        name: promoted_name.to_owned(),
        key: key.kept(),
        certificate: signed.certificate,
        authority: authority.certificate().clone(),
        revocations: revocations.clone(),
        peer_address: promoted_addr.clone(),
        lead_address: "127.0.0.1:1".to_owned(),
        lead_name: previous_lead.to_owned(),
        certificate_expires_at: now() + CERTIFICATE_LIFETIME,
        renew_at: now() + CERTIFICATE_LIFETIME,
    };
    assert!(
        store::joined(&store, initial_kept, LeadEpoch::new(1))
            .await
            .unwrap()
    );
    let _ = store::restore_from_promotion(
        &store,
        PromotionRestore {
            authority: authority.kept(),
            new_epoch: LeadEpoch::new(2),
            backup_epoch: LeadEpoch::new(1),
            backup_id: "resume-backup-1".to_owned(),
            previous_lead_name: previous_lead.to_owned(),
            revocations: revocations.clone(),
            members: vec![
                StoredMember {
                    name: previous_lead.to_owned(),
                    peer_address: "127.0.0.1:1".to_owned(),
                    joined_at: now(),
                },
                StoredMember {
                    name: promoted_name.to_owned(),
                    peer_address: promoted_addr.clone(),
                    joined_at: now(),
                },
                StoredMember {
                    name: other_member.to_owned(),
                    peer_address: "127.0.0.1:2".to_owned(),
                    joined_at: now(),
                },
            ],
            certificates: Vec::new(),
            replicated_stores: vec![StoredReplicatedStore {
                store: STORE_OPERATOR_POLICY.to_owned(),
                version: 1,
                content: Some(v1.to_owned()),
            }],
            pending_erasures: Vec::new(),
        },
    )
    .await
    .unwrap();
    owner.stop().await;

    let other_key = GroupMemberKey::generate().unwrap();
    let other_signed = authority
        .sign(&name(other_member), &other_key.public_key(), now())
        .unwrap();
    let other_kept = KeptIdentity {
        name: other_member.to_owned(),
        key: other_key.kept(),
        certificate: other_signed.certificate,
        authority: authority.certificate().clone(),
        revocations,
        peer_address: "127.0.0.1:2".to_owned(),
        lead_address: promoted_addr.clone(),
        lead_name: promoted_name.to_owned(),
        certificate_expires_at: now() + CERTIFICATE_LIFETIME,
        renew_at: now() + CERTIFICATE_LIFETIME,
    };
    (promoted_addr, other_kept)
}

/// Regression for rev-B3 & disp-B2 (2d): a promoted Lead Daemon restarted via
/// `peering::resume` in both VM mode and Kubernetes mode restores its durable
/// `promotion_recovery` row and stays in `group_re_reporting` (even after VM
/// operator confirmation or immediate K8s `StatefulSet` confirmation) until a
/// strict majority of the previous membership re-reports, then clears the
/// recovery row.
///
/// Covers: `story:3-113`, `story:3-114`, `error:group_re_reporting`
#[test]
fn promoted_lead_restarted_via_peering_resume_stays_in_group_re_reporting_in_vm_and_k8s() {
    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let mut authority = GroupAuthority::create(now()).unwrap();
        let revocations = authority.revocation_list(&[], now()).unwrap().list;
        let v1 = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 11000\n";
        let v2 = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 22000\n";

        // --- Mode 1: VM `peering::resume` ---
        let vm_env = TestEnv::new();
        let (vm_addr, worker_b_kept) = seed_promoted_store_for_resume(
            &vm_env,
            &authority,
            revocations.clone(),
            "worker-a",
            "lead",
            "worker-b",
            v1,
        )
        .await;
        let vm_reply = run_resume_engine_probe(&vm_env, move |host| async move {
            let engine = host.engine.clone();
            let peering = super::super::resume_peering(host, identity())
                .await
                .expect("VM peering resumed");
            let unconfirmed_before_confirm = peering.is_unconfirmed();
            peering.confirm_by_operator().unwrap();
            let before_re_report = crate::group::require_protected_action_allowed(&engine)
                .await
                .err()
                .map(|e| e.code().to_owned());

            let rep: PeerMemberReReportResult = ask_peer(
                &worker_b_kept,
                "worker-a",
                &vm_addr,
                clock,
                Duration::from_secs(5),
                GROUP_MEMBER_RE_REPORT,
                &re_report_params(
                    "worker-b",
                    LeadEpoch::new(2),
                    vec![ControlStateSnapshot {
                        store: STORE_OPERATOR_POLICY.to_owned(),
                        version: 2,
                        content: Some(v2.to_owned()),
                    }],
                    false,
                ),
            )
            .await
            .unwrap();
            let after_re_report_ok = crate::group::require_protected_action_allowed(&engine)
                .await
                .is_ok();
            let version_after = peering
                .control_state
                .lock()
                .await
                .version(STORE_OPERATOR_POLICY);
            let recovery_cleared = store::load_promotion_recovery(
                engine.user_store(&store::STORE).expect("group store"),
            )
            .await
            .unwrap()
            .is_none();
            super::super::stop(&engine).await;
            Ok(json!({
                "unconfirmed_before_confirm": unconfirmed_before_confirm,
                "before_re_report": before_re_report,
                "re_reporting_complete": rep.re_reporting_complete,
                "after_re_report_ok": after_re_report_ok,
                "version_after": version_after,
                "recovery_cleared": recovery_cleared,
            }))
        })
        .await;
        assert_eq!(
            vm_reply["result"],
            json!({
                "unconfirmed_before_confirm": true,
                "before_re_report": GROUP_RE_REPORTING.name,
                "re_reporting_complete": true,
                "after_re_report_ok": true,
                "version_after": 2,
                "recovery_cleared": true,
            }),
            "VM peering::resume check failed: {vm_reply}"
        );

        // --- Mode 2: Kubernetes `peering::resume` ---
        let k8s_owner = TaskOwner::root(BlockingPolicy::Inline);
        let api_url =
            start_mock_k8s_statefulset_server("goodfetch-1".to_owned(), 3, &k8s_owner).await;
        let k8s_env = TestEnv::new();
        let token_path = k8s_env.folder().join("sa-token");
        std::fs::write(&token_path, "synthetic-sa-token").unwrap();
        let cfg_dir =
            goodfetch_protocol::home::per_major(k8s_env.home(), &identity().product_version);
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(
            cfg_dir.join("configuration.toml"),
            format!(
                "version = \"0.1\"\n\n[settings]\n\
                 group.kubernetes.api_url = \"{api_url}\"\n\
                 group.kubernetes.namespace = \"goodfetch-ns\"\n\
                 group.kubernetes.statefulset = \"goodfetch\"\n\
                 group.kubernetes.pod_name = \"goodfetch-1\"\n\
                 group.kubernetes.token_path = \"{}\"\n",
                token_path.display()
            ),
        )
        .unwrap();

        let (k8s_addr, pod2_kept) = seed_promoted_store_for_resume(
            &k8s_env,
            &authority,
            revocations,
            "goodfetch-1",
            "goodfetch-0",
            "goodfetch-2",
            v1,
        )
        .await;
        let k8s_reply = run_resume_engine_probe(&k8s_env, move |host| async move {
            let engine = host.engine.clone();
            let peering = super::super::resume_peering(host, identity())
                .await
                .expect("K8s peering resumed");
            // K8s StatefulSet immediately confirmed leadership, yet recovery MUST
            // still block protected actions with `group_re_reporting`.
            let confirmed_immediately_by_k8s = !peering.is_unconfirmed();
            let pending_recovery = peering.has_pending_promotion_recovery();
            let before_re_report = crate::group::require_protected_action_allowed(&engine)
                .await
                .err()
                .map(|e| e.code().to_owned());

            let rep: PeerMemberReReportResult = ask_peer(
                &pod2_kept,
                "goodfetch-1",
                &k8s_addr,
                clock,
                Duration::from_secs(5),
                GROUP_MEMBER_RE_REPORT,
                &re_report_params(
                    "goodfetch-2",
                    LeadEpoch::new(2),
                    vec![ControlStateSnapshot {
                        store: STORE_OPERATOR_POLICY.to_owned(),
                        version: 2,
                        content: Some(v2.to_owned()),
                    }],
                    false,
                ),
            )
            .await
            .unwrap();
            let after_re_report_ok = crate::group::require_protected_action_allowed(&engine)
                .await
                .is_ok();
            let version_after = peering
                .control_state
                .lock()
                .await
                .version(STORE_OPERATOR_POLICY);
            let recovery_cleared = store::load_promotion_recovery(
                engine.user_store(&store::STORE).expect("group store"),
            )
            .await
            .unwrap()
            .is_none();
            super::super::stop(&engine).await;
            Ok(json!({
                "confirmed_immediately_by_k8s": confirmed_immediately_by_k8s,
                "pending_recovery": pending_recovery,
                "before_re_report": before_re_report,
                "re_reporting_complete": rep.re_reporting_complete,
                "after_re_report_ok": after_re_report_ok,
                "version_after": version_after,
                "recovery_cleared": recovery_cleared,
            }))
        })
        .await;
        assert_eq!(
            k8s_reply["result"],
            json!({
                "confirmed_immediately_by_k8s": true,
                "pending_recovery": true,
                "before_re_report": GROUP_RE_REPORTING.name,
                "re_reporting_complete": true,
                "after_re_report_ok": true,
                "version_after": 2,
                "recovery_cleared": true,
            }),
            "K8s peering::resume check failed: {k8s_reply}"
        );

        k8s_owner.stop().await;
    });
}

/// Helper seeding a promoted Lead Daemon at `new_epoch` from a backup at
/// `backup_epoch` while optionally pre-seeding a locally cached replicated
/// store row at `local_cached` (simulating a second promotion from an older
/// epoch-1 backup).
#[expect(
    clippy::too_many_arguments,
    reason = "test fixture helper parameterizes authority, member roster, epochs, and pre-seeded cache rows"
)]
async fn start_promoted_node_at_epoch(
    authority: &GroupAuthority,
    revocations: rustls::pki_types::CertificateRevocationListDer<'static>,
    member_name: &str,
    previous_lead_name: &str,
    new_epoch: LeadEpoch,
    backup_epoch: LeadEpoch,
    backup_members: Vec<StoredMember>,
    backup_stores: Vec<StoredReplicatedStore>,
    local_cached: Vec<(LeadEpoch, ControlStateSnapshot)>,
    clock: crate::clock::Clock,
) -> PromotedPeerNode {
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

    let key = GroupMemberKey::generate().unwrap();
    let signed = authority
        .sign(&name(member_name), &key.public_key(), now())
        .unwrap();
    let initial_kept = KeptIdentity {
        name: member_name.to_owned(),
        key: key.kept(),
        certificate: signed.certificate,
        authority: authority.certificate().clone(),
        revocations: revocations.clone(),
        peer_address: address.clone(),
        lead_address: "127.0.0.1:1".to_owned(),
        lead_name: previous_lead_name.to_owned(),
        certificate_expires_at: now() + CERTIFICATE_LIFETIME,
        renew_at: now() + CERTIFICATE_LIFETIME,
    };
    let join_epoch = local_cached
        .iter()
        .map(|(ep, _)| *ep)
        .max()
        .unwrap_or(backup_epoch);
    assert!(
        store::joined(&store, initial_kept, join_epoch)
            .await
            .unwrap()
    );
    for (cached_epoch, snap) in local_cached {
        store::save_replicated_store_at_epoch(&store, cached_epoch, snap)
            .await
            .unwrap();
    }

    let mut members = backup_members;
    if let Some(self_entry) = members.iter_mut().find(|m| m.name == member_name) {
        self_entry.peer_address = address;
    }
    let previous_names: Vec<String> = members.iter().map(|m| m.name.clone()).collect();
    let promoted_kept = store::restore_from_promotion(
        &store,
        PromotionRestore {
            authority: authority.kept(),
            new_epoch,
            backup_epoch,
            backup_id: "test-backup-multi".to_owned(),
            previous_lead_name: previous_lead_name.to_owned(),
            revocations,
            members,
            certificates: Vec::new(),
            replicated_stores: backup_stores,
            pending_erasures: Vec::new(),
        },
    )
    .await
    .unwrap();
    let recovery = store::load_promotion_recovery(&store).await.unwrap();
    let peering = Arc::new(
        Peering::new_with_recovery(
            id,
            store.clone(),
            &promoted_kept,
            new_epoch,
            previous_names,
            true,
            recovery,
            clock,
            LoopbackPeerServices {
                settings: Some(settings),
                owner: Some(Arc::clone(&owner)),
                ..LoopbackPeerServices::default()
            },
        )
        .unwrap(),
    );
    peering.set_self_peer(Arc::downgrade(&peering));
    peering.hydrate_control_state().await;
    owner.spawn(Arc::clone(&peering).serve(listener, owner.part("peer link")));
    PromotedPeerNode {
        _env: env,
        owner,
        peering,
        kept: promoted_kept,
        store,
    }
}

fn signed_peer_identity(
    authority: &GroupAuthority,
    revocations: rustls::pki_types::CertificateRevocationListDer<'static>,
    member_name: &str,
    lead_name: &str,
    lead_address: &str,
) -> KeptIdentity {
    let key = GroupMemberKey::generate().unwrap();
    let signed = authority
        .sign(&name(member_name), &key.public_key(), now())
        .unwrap();
    KeptIdentity {
        name: member_name.to_owned(),
        key: key.kept(),
        certificate: signed.certificate,
        authority: authority.certificate().clone(),
        revocations,
        peer_address: "127.0.0.1:9".to_owned(),
        lead_address: lead_address.to_owned(),
        lead_name: lead_name.to_owned(),
        certificate_expires_at: now() + CERTIFICATE_LIFETIME,
        renew_at: now() + CERTIFICATE_LIFETIME,
    }
}

/// Regression for R3 B1 (exploits 1 & 2): promoting a Group member from an
/// older epoch-1 backup (`current_epoch = 2`, `new_epoch = 3`) preserves each
/// re-reported snapshot's authoring `lead_epoch` (recovering confirmed
/// `(epoch 2, v2)` over local `(epoch 2, v1)`), rejects forged snapshots
/// claiming `snap_epoch >= current_lead_epoch`, and never credits unapplied or
/// pre-promotion peer versions in `ControlProtection` (preventing false write
/// quorum confirmation when a partitioned peer returns with unconfirmed
/// `(epoch 1, v3)`).
///
/// Covers: `story:3-113`, `error:group_member_unreachable`
#[test]
fn double_promotion_from_epoch1_backup_preserves_epoch2_revocation_and_rejects_phantom_quorum() {
    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let mut authority = GroupAuthority::create(now()).unwrap();
        let revocations = authority.revocation_list(&[], now()).unwrap().list;

        let v1_active = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 11000\n";
        let v2_revoked = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 22000\n";
        let v3_unconfirmed = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 33000\n";
        let v3_new = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 44000\n";

        let members_3 = || {
            vec![
                StoredMember {
                    name: "lead".to_owned(),
                    peer_address: "127.0.0.1:1".to_owned(),
                    joined_at: now(),
                },
                StoredMember {
                    name: "worker-a".to_owned(),
                    peer_address: "127.0.0.1:2".to_owned(),
                    joined_at: now(),
                },
                StoredMember {
                    name: "worker-b".to_owned(),
                    peer_address: "127.0.0.1:3".to_owned(),
                    joined_at: now(),
                },
            ]
        };
        let backup_b1 = || {
            vec![StoredReplicatedStore {
                store: STORE_OPERATOR_POLICY.to_owned(),
                version: 1,
                content: Some(v1_active.to_owned()),
            }]
        };

        // --- Exploit 1: worker-b holds (epoch 2, v1), promotes from B1 (epoch 1)
        // to epoch 3; returning `lead` re-reports confirmed (epoch 2, v2). ---
        let promoted_1 = start_promoted_node_at_epoch(
            &authority,
            revocations.clone(),
            "worker-b",
            "lead",
            LeadEpoch::new(3),
            LeadEpoch::new(1),
            members_3(),
            backup_b1(),
            vec![(
                LeadEpoch::new(2),
                ControlStateSnapshot {
                    store: STORE_OPERATOR_POLICY.to_owned(),
                    version: 1,
                    content: Some(v1_active.to_owned()),
                },
            )],
            clock,
        )
        .await;
        promoted_1.peering.confirm_by_operator().unwrap();
        let lead_kept_1 = signed_peer_identity(
            &authority,
            revocations.clone(),
            "lead",
            "worker-b",
            &promoted_1.kept.peer_address,
        );

        // Forged snapshot claiming `snap_epoch >= current_lead_epoch` (3 >= 3)
        // must be rejected without mutating state or completing recovery.
        let forged_err = ask_peer::<PeerMemberReReportResult>(
            &lead_kept_1,
            "worker-b",
            &promoted_1.kept.peer_address,
            clock,
            Duration::from_secs(5),
            GROUP_MEMBER_RE_REPORT,
            &re_report_params_with_epochs(
                "lead",
                LeadEpoch::new(3),
                vec![(
                    LeadEpoch::new(3),
                    ControlStateSnapshot {
                        store: STORE_OPERATOR_POLICY.to_owned(),
                        version: 9,
                        content: Some(v3_unconfirmed.to_owned()),
                    },
                )],
                false,
            ),
        )
        .await
        .unwrap_err();
        assert_eq!(forged_err.code(), "invalid_params");
        assert!(!promoted_1.peering.control_protection.lock().is_reconciled());

        // Legitimate re-report of confirmed (epoch 2, v2) must win over local
        // (epoch 2, v1) and promote to (epoch 3, v2).
        let rep1: PeerMemberReReportResult = ask_peer(
            &lead_kept_1,
            "worker-b",
            &promoted_1.kept.peer_address,
            clock,
            Duration::from_secs(5),
            GROUP_MEMBER_RE_REPORT,
            &re_report_params_with_epochs(
                "lead",
                LeadEpoch::new(3),
                vec![(
                    LeadEpoch::new(2),
                    ControlStateSnapshot {
                        store: STORE_OPERATOR_POLICY.to_owned(),
                        version: 2,
                        content: Some(v2_revoked.to_owned()),
                    },
                )],
                false,
            ),
        )
        .await
        .unwrap();
        assert!(
            rep1.re_reporting_complete
                || promoted_1.peering.control_protection.lock().is_reconciled()
        );
        assert_eq!(
            promoted_1
                .peering
                .require_protected_action_allowed()
                .unwrap(),
            LeadEpoch::new(3)
        );
        {
            let state = promoted_1.peering.control_state.lock().await;
            let entry = state.get(STORE_OPERATOR_POLICY).unwrap();
            assert_eq!(entry.lead_epoch, LeadEpoch::new(3));
            assert_eq!(entry.version, 2);
            assert_eq!(entry.content.as_deref(), Some(v2_revoked));
        }
        let persisted_1 = store::load_replicated_stores_with_epoch(&promoted_1.store)
            .await
            .unwrap();
        assert!(
            persisted_1.iter().any(|(ep, row)| {
                *ep == LeadEpoch::new(3)
                    && row.store == STORE_OPERATOR_POLICY
                    && row.version == 2
                    && row.content.as_deref() == Some(v2_revoked)
            }),
            "SQLite must hold reconciled (epoch 3, v2): {persisted_1:?}"
        );
        promoted_1.owner.stop().await;

        // --- Exploit 2: worker-b holds confirmed (epoch 2, v2), promotes from B1
        // to epoch 3; returning partitioned `lead` re-reports unconfirmed (epoch 1, v3).
        // (1, 3) must be dropped as stale AND must NEVER credit `lead` with v3 in
        // ControlProtection. ---
        let promoted_2 = start_promoted_node_at_epoch(
            &authority,
            revocations.clone(),
            "worker-b",
            "lead",
            LeadEpoch::new(3),
            LeadEpoch::new(1),
            members_3(),
            backup_b1(),
            vec![(
                LeadEpoch::new(2),
                ControlStateSnapshot {
                    store: STORE_OPERATOR_POLICY.to_owned(),
                    version: 2,
                    content: Some(v2_revoked.to_owned()),
                },
            )],
            clock,
        )
        .await;
        promoted_2.peering.confirm_by_operator().unwrap();
        let lead_kept_2 = signed_peer_identity(
            &authority,
            revocations,
            "lead",
            "worker-b",
            &promoted_2.kept.peer_address,
        );

        let _rep2: PeerMemberReReportResult = ask_peer(
            &lead_kept_2,
            "worker-b",
            &promoted_2.kept.peer_address,
            clock,
            Duration::from_secs(5),
            GROUP_MEMBER_RE_REPORT,
            &re_report_params_with_epochs(
                "lead",
                LeadEpoch::new(3),
                vec![(
                    LeadEpoch::new(1),
                    ControlStateSnapshot {
                        store: STORE_OPERATOR_POLICY.to_owned(),
                        version: 3,
                        content: Some(v3_unconfirmed.to_owned()),
                    },
                )],
                false,
            ),
        )
        .await
        .unwrap();
        assert_eq!(
            promoted_2
                .peering
                .require_protected_action_allowed()
                .unwrap(),
            LeadEpoch::new(3)
        );
        {
            let state = promoted_2.peering.control_state.lock().await;
            let entry = state.get(STORE_OPERATOR_POLICY).unwrap();
            assert_eq!(entry.lead_epoch, LeadEpoch::new(3));
            assert_eq!(entry.version, 2);
            assert_eq!(entry.content.as_deref(), Some(v2_revoked));
        }
        assert_eq!(
            promoted_2
                .peering
                .control_protection
                .lock()
                .acked_count(STORE_OPERATOR_POLICY, 3),
            0,
            "stale (epoch 1, v3) re-report must never credit phantom acks for v3"
        );
        // Publishing a new epoch-3 v3 with no peers reachable must fail closed
        // instead of confirming via phantom ack from `lead`.
        let cancel = CancellationToken::new();
        let err = promoted_2
            .peering
            .publish_protected_control_store(
                STORE_OPERATOR_POLICY,
                Some(v3_new.to_owned()),
                clock.now() + Duration::from_millis(120),
                &cancel,
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), GROUP_MEMBER_UNREACHABLE.name);
        promoted_2.owner.stop().await;
    });
}

/// Regression for R3 B1 (exploit 3): in a 5-member multi-promotion
/// `{lead, a, b, c, d}` from an epoch-1 backup (`new_epoch = 3`), confirmed
/// `(epoch 2, v2)` beats unconfirmed `(epoch 1, v3)` regardless of re-report
/// arrival order, and `ControlProtection` never retains a phantom `v3` durable
/// version even when `(epoch 1, v3)` arrived first before being superseded.
///
/// Covers: `story:3-113`
#[rstest]
#[case(false)]
#[case(true)]
fn five_member_multi_promotion_preserves_epoch2_revocation_regardless_of_re_report_order(
    #[case] lead_arrives_first: bool,
) {
    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let mut authority = GroupAuthority::create(now()).unwrap();
        let revocations = authority.revocation_list(&[], now()).unwrap().list;

        let v1_active = "tokens=v1-active";
        let v2_revoked = "tokens=v2-revoked-epoch2";
        let v3_unconfirmed = "tokens=v3-unconfirmed-epoch1";

        let members_5 = || {
            ["lead", "a", "b", "c", "d"]
                .into_iter()
                .enumerate()
                .map(|(i, member)| StoredMember {
                    name: member.to_owned(),
                    peer_address: format!("127.0.0.1:{}", i + 1),
                    joined_at: now(),
                })
                .collect::<Vec<_>>()
        };
        let backup_b1 = || {
            vec![StoredReplicatedStore {
                store: STORE_NAMED_TOKENS.to_owned(),
                version: 1,
                content: Some(v1_active.to_owned()),
            }]
        };

        let promoted = start_promoted_node_at_epoch(
            &authority,
            revocations.clone(),
            "d",
            "lead",
            LeadEpoch::new(3),
            LeadEpoch::new(1),
            members_5(),
            backup_b1(),
            Vec::new(),
            clock,
        )
        .await;
        promoted.peering.confirm_by_operator().unwrap();

        let b_kept = signed_peer_identity(
            &authority,
            revocations.clone(),
            "b",
            "d",
            &promoted.kept.peer_address,
        );
        let lead_kept = signed_peer_identity(
            &authority,
            revocations.clone(),
            "lead",
            "d",
            &promoted.kept.peer_address,
        );

        let report_b = (
            &b_kept,
            re_report_params_with_epochs(
                "b",
                LeadEpoch::new(3),
                vec![(
                    LeadEpoch::new(2),
                    ControlStateSnapshot {
                        store: STORE_NAMED_TOKENS.to_owned(),
                        version: 2,
                        content: Some(v2_revoked.to_owned()),
                    },
                )],
                false,
            ),
        );
        let report_lead = (
            &lead_kept,
            re_report_params_with_epochs(
                "lead",
                LeadEpoch::new(3),
                vec![(
                    LeadEpoch::new(1),
                    ControlStateSnapshot {
                        store: STORE_NAMED_TOKENS.to_owned(),
                        version: 3,
                        content: Some(v3_unconfirmed.to_owned()),
                    },
                )],
                false,
            ),
        );
        let order = if lead_arrives_first {
            [report_lead, report_b]
        } else {
            [report_b, report_lead]
        };

        // First peer reaches 2/5 -> still recovering.
        let _: PeerMemberReReportResult = ask_peer(
            order[0].0,
            "d",
            &promoted.kept.peer_address,
            clock,
            Duration::from_secs(5),
            GROUP_MEMBER_RE_REPORT,
            &order[0].1,
        )
        .await
        .unwrap();
        assert!(!promoted.peering.control_protection.lock().is_reconciled());

        // Second peer reaches 3/5 -> reconciles!
        let _: PeerMemberReReportResult = ask_peer(
            order[1].0,
            "d",
            &promoted.kept.peer_address,
            clock,
            Duration::from_secs(5),
            GROUP_MEMBER_RE_REPORT,
            &order[1].1,
        )
        .await
        .unwrap();
        assert_eq!(
            promoted.peering.require_protected_action_allowed().unwrap(),
            LeadEpoch::new(3)
        );
        {
            let state = promoted.peering.control_state.lock().await;
            let entry = state.get(STORE_NAMED_TOKENS).unwrap();
            assert_eq!(
                entry.lead_epoch,
                LeadEpoch::new(3),
                "lead_arrives_first={lead_arrives_first}"
            );
            assert_eq!(
                entry.version, 2,
                "lead_arrives_first={lead_arrives_first}"
            );
            assert_eq!(
                entry.content.as_deref(),
                Some(v2_revoked),
                "confirmed epoch-2 revocation must win (lead_arrives_first={lead_arrives_first})"
            );
        }
        assert_eq!(
            promoted
                .peering
                .control_protection
                .lock()
                .acked_count(STORE_NAMED_TOKENS, 3),
            0,
            "no phantom v3 durable version may remain after reconciling at v2 (lead_arrives_first={lead_arrives_first})"
        );
        assert_eq!(
            promoted
                .peering
                .control_protection
                .lock()
                .acked_count(STORE_NAMED_TOKENS, 2),
            1,
            "only local reconciled v2 may be credited before epoch-3 push acks"
        );

        promoted.owner.stop().await;
    });
}

/// Regression for R3 B2: restarting a fenced Lead Daemon via `peering::resume`
/// (both a non-promoted Lead Daemon at `bound=1, highest=2` and a promoted
/// Lead Daemon at `bound=2, highest=3` with a persisted `promotion_recovery`
/// row) honors `lead_epoch.bound`, boots permanently fenced
/// (`lead_epoch_stale`), never clears `promotion_recovery` into `Ready`, never
/// confirms at the higher epoch even when peers at that epoch are reachable,
/// and transitions cleanly to an ordinary Group member when a reconciled
/// successor Lead Daemon pushes higher-epoch control state.
///
/// Covers: `story:3-113`, `error:lead_epoch_stale`
#[test]
fn fenced_lead_restarted_via_peering_resume_stays_fenced_and_transitions_on_higher_epoch_push() {
    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let mut authority = GroupAuthority::create(now()).unwrap();
        let revocations = authority.revocation_list(&[], now()).unwrap().list;
        let v1 = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 11000\n";
        let v2 = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 22000\n";

        // --- Case 1: Non-promoted Lead Daemon at bound=1, highest=2 ---
        // Spin up a real reconciled successor Lead Daemon (`worker-a`) at epoch 2
        // so we prove (a) restarted fenced `lead` does NOT confirm against it at
        // epoch 2, and (b) a `CONTROL_STATE_PUSH(2)` from `worker-a` cleanly
        // transitions restarted fenced `lead` into a member and applies v2.
        let successor = start_promoted_node_at_epoch(
            &authority,
            revocations.clone(),
            "worker-a",
            "lead",
            LeadEpoch::new(2),
            LeadEpoch::new(1),
            vec![
                StoredMember {
                    name: "lead".to_owned(),
                    peer_address: "127.0.0.1:1".to_owned(),
                    joined_at: now(),
                },
                StoredMember {
                    name: "worker-a".to_owned(),
                    peer_address: "127.0.0.1:2".to_owned(),
                    joined_at: now(),
                },
                StoredMember {
                    name: "worker-b".to_owned(),
                    peer_address: "127.0.0.1:3".to_owned(),
                    joined_at: now(),
                },
            ],
            vec![StoredReplicatedStore {
                store: STORE_OPERATOR_POLICY.to_owned(),
                version: 1,
                content: Some(v1.to_owned()),
            }],
            Vec::new(),
            clock,
        )
        .await;
        successor.peering.confirm_by_operator().unwrap();
        let worker_b_kept = signed_peer_identity(
            &authority,
            revocations.clone(),
            "worker-b",
            "worker-a",
            &successor.kept.peer_address,
        );
        let _: PeerMemberReReportResult = ask_peer(
            &worker_b_kept,
            "worker-a",
            &successor.kept.peer_address,
            clock,
            Duration::from_secs(5),
            GROUP_MEMBER_RE_REPORT,
            &re_report_params(
                "worker-b",
                LeadEpoch::new(2),
                vec![ControlStateSnapshot {
                    store: STORE_OPERATOR_POLICY.to_owned(),
                    version: 2,
                    content: Some(v2.to_owned()),
                }],
                false,
            ),
        )
        .await
        .unwrap();
        assert_eq!(
            successor
                .peering
                .require_protected_action_allowed()
                .unwrap(),
            LeadEpoch::new(2)
        );

        let non_promoted_env = TestEnv::new();
        let probe_listener = listen_peer("127.0.0.1:0").await.unwrap();
        let lead_addr = probe_listener.local_address().unwrap().to_string();
        drop(probe_listener);
        {
            let home = Home::new(non_promoted_env.home().to_path_buf());
            let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
            let store = UserStore::open(
                home.per_major(&identity().product_version)
                    .join(STORE.file()),
                &STORE,
                None,
                Arc::clone(&owner),
            );
            let kept = KeptIdentity::lead(&mut authority, &name("lead"), lead_addr.clone(), now())
                .unwrap();
            assert_eq!(
                store::form(&store, authority.kept(), kept, now())
                    .await
                    .unwrap(),
                Some(LeadEpoch::new(1))
            );
            let token = crate::group::JoinToken::mint(now()).unwrap();
            assert!(store::record_token(&store, &token, now()).await.unwrap());
            let cert_a = authority
                .sign(
                    &name("worker-a"),
                    &GroupMemberKey::generate().unwrap().public_key(),
                    now(),
                )
                .unwrap();
            let _ = store::admit(
                &store,
                secrecy::ExposeSecret::expose_secret(&token.token),
                Joining {
                    name: "worker-a".to_owned(),
                    peer_address: successor.kept.peer_address.clone(),
                    certificate: Certified::from(&cert_a),
                },
                now(),
            )
            .await
            .unwrap();
            // Fence `lead` durably (`highest = 2 > bound = 1`) before restart.
            assert_eq!(
                store::admit_epoch(&store, LeadEpoch::new(2)).await.unwrap(),
                Ok(LeadEpoch::new(2))
            );
            owner.stop().await;
        }

        let successor_kept = successor.kept.clone();
        let lead_addr_for_push = lead_addr.clone();
        let v2_owned = v2.to_owned();
        let non_promoted_reply =
            run_resume_engine_probe(&non_promoted_env, move |host| async move {
                let engine = host.engine.clone();
                let peering = super::super::resume_peering(host, identity())
                    .await
                    .expect("fenced lead resumed");
                // Give any errant background confirmation task a window to run.
                tokio::time::sleep(Duration::from_millis(120)).await;
                let act_code = peering
                    .require_confirmed_lead()
                    .unwrap_err()
                    .code()
                    .to_owned();
                let confirm_code = peering.confirm_by_operator().unwrap_err().code().to_owned();
                let protected_code = crate::group::require_protected_action_allowed(&engine)
                    .await
                    .unwrap_err()
                    .code()
                    .to_owned();
                let status_code = peering.lead_status().unwrap_err().code().to_owned();

                // Reconciled successor Lead Daemon `worker-a` pushes epoch-2 v2:
                // fenced `lead` must transition cleanly to member and apply v2.
                let push_reply: PeerControlStatePushResult = ask_peer(
                    &successor_kept,
                    "lead",
                    &lead_addr_for_push,
                    clock,
                    Duration::from_secs(5),
                    CONTROL_STATE_PUSH,
                    &PeerControlStatePushParams {
                        protocol_version: PEER_PROTOCOL_VERSION,
                        product: Product::Collie,
                        product_version: identity().product_version,
                        lead_epoch: LeadEpoch::new(2),
                        snapshots: vec![ControlStateSnapshot {
                            store: STORE_OPERATOR_POLICY.to_owned(),
                            version: 2,
                            content: Some(v2_owned),
                        }],
                    },
                )
                .await
                .unwrap();
                let (demoted_kept, highest_after, bound_after) = store::identity_with_epochs(
                    engine.user_store(&store::STORE).expect("group store"),
                )
                .await
                .unwrap()
                .unwrap();
                let applied_version = peering
                    .control_state
                    .lock()
                    .await
                    .version(STORE_OPERATOR_POLICY);
                super::super::stop(&engine).await;
                Ok(json!({
                    "act_code": act_code,
                    "confirm_code": confirm_code,
                    "protected_code": protected_code,
                    "status_code": status_code,
                    "push_version": push_reply.versions.get(STORE_OPERATOR_POLICY).copied(),
                    "is_lead_after": demoted_kept.is_lead(),
                    "lead_name_after": demoted_kept.lead_name,
                    "highest_after": highest_after.get(),
                    "bound_after": bound_after.get(),
                    "applied_version": applied_version,
                }))
            })
            .await;
        assert_eq!(
            non_promoted_reply["result"],
            json!({
                "act_code": LEAD_EPOCH_STALE.name,
                "confirm_code": LEAD_EPOCH_STALE.name,
                "protected_code": LEAD_EPOCH_STALE.name,
                "status_code": LEAD_EPOCH_STALE.name,
                "push_version": 2,
                "is_lead_after": false,
                "lead_name_after": "worker-a",
                "highest_after": 2,
                "bound_after": 2,
                "applied_version": 2,
            }),
            "non-promoted fenced lead resume failed: {non_promoted_reply}"
        );
        successor.owner.stop().await;

        // --- Case 2: Promoted Lead Daemon at bound=2, highest=3 with durable
        // `promotion_recovery` row at epoch 2 ---
        let promoted_env = TestEnv::new();
        let _ = seed_promoted_store_for_resume(
            &promoted_env,
            &authority,
            revocations,
            "worker-a",
            "lead",
            "worker-b",
            v1,
        )
        .await;
        {
            let home = Home::new(promoted_env.home().to_path_buf());
            let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
            let store = UserStore::open(
                home.per_major(&identity().product_version)
                    .join(STORE.file()),
                &STORE,
                None,
                Arc::clone(&owner),
            );
            assert_eq!(
                store::admit_epoch(&store, LeadEpoch::new(3)).await.unwrap(),
                Ok(LeadEpoch::new(3))
            );
            owner.stop().await;
        }
        let promoted_reply = run_resume_engine_probe(&promoted_env, move |host| async move {
            let engine = host.engine.clone();
            let peering = super::super::resume_peering(host, identity())
                .await
                .expect("fenced promoted lead resumed");
            let act_code = peering
                .require_confirmed_lead()
                .unwrap_err()
                .code()
                .to_owned();
            let confirm_code = peering.confirm_by_operator().unwrap_err().code().to_owned();
            let protected_code = crate::group::require_protected_action_allowed(&engine)
                .await
                .unwrap_err()
                .code()
                .to_owned();
            let recovery_epoch = store::load_promotion_recovery(
                engine.user_store(&store::STORE).expect("group store"),
            )
            .await
            .unwrap()
            .map(|rec| rec.lead_epoch.get());
            super::super::stop(&engine).await;
            Ok(json!({
                "act_code": act_code,
                "confirm_code": confirm_code,
                "protected_code": protected_code,
                "recovery_epoch": recovery_epoch,
            }))
        })
        .await;
        assert_eq!(
            promoted_reply["result"],
            json!({
                "act_code": LEAD_EPOCH_STALE.name,
                "confirm_code": LEAD_EPOCH_STALE.name,
                "protected_code": LEAD_EPOCH_STALE.name,
                "recovery_epoch": 2,
            }),
            "promoted fenced lead resume failed: {promoted_reply}"
        );
    });
}

/// Regression for R3 B3: serializing `persist_promotion_recovery` (and
/// demotions) under `promotion_recovery_write_lock` prevents a concurrent older
/// `save_promotion_recovery` from overwriting a later `clear_promotion_recovery`
/// or demotion delete, and prevents a fenced promoted Lead Daemon from clearing
/// its persisted `promotion_recovery` row.
///
/// Covers: `story:3-113`
#[test]
fn concurrent_persist_promotion_recovery_never_resurrects_cleared_row() {
    use goodfetch_protocol::group::{
        GROUP_PROMOTION_NOTIFY, PeerPromotionNotifyParams, PeerPromotionNotifyResult,
    };

    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let mut authority = GroupAuthority::create(now()).unwrap();
        let revocations = authority.revocation_list(&[], now()).unwrap().list;
        let v1 = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 11000\n";
        let v2 = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 22000\n";

        let members_3 = || {
            vec![
                StoredMember {
                    name: "lead".to_owned(),
                    peer_address: "127.0.0.1:1".to_owned(),
                    joined_at: now(),
                },
                StoredMember {
                    name: "worker-a".to_owned(),
                    peer_address: "127.0.0.1:2".to_owned(),
                    joined_at: now(),
                },
                StoredMember {
                    name: "worker-b".to_owned(),
                    peer_address: "127.0.0.1:3".to_owned(),
                    joined_at: now(),
                },
            ]
        };
        let backup_b1 = || {
            vec![StoredReplicatedStore {
                store: STORE_OPERATOR_POLICY.to_owned(),
                version: 1,
                content: Some(v1.to_owned()),
            }]
        };

        // --- Subcase 1: burst of concurrent `persist_promotion_recovery` calls
        // racing final `group.member.re_report` completion ---
        for _ in 0..8 {
            let promoted = start_promoted_node_at_epoch(
                &authority,
                revocations.clone(),
                "worker-a",
                "lead",
                LeadEpoch::new(2),
                LeadEpoch::new(1),
                members_3(),
                backup_b1(),
                Vec::new(),
                clock,
            )
            .await;
            let worker_b_kept = signed_peer_identity(
                &authority,
                revocations.clone(),
                "worker-b",
                "worker-a",
                &promoted.kept.peer_address,
            );
            let mut tasks = tokio::task::JoinSet::new();
            for _ in 0..8 {
                let p = Arc::clone(&promoted.peering);
                tasks.spawn(async move {
                    p.persist_promotion_recovery().await;
                });
            }
            let addr = promoted.kept.peer_address.clone();
            let mut re_report_tasks = tokio::task::JoinSet::new();
            re_report_tasks.spawn(async move {
                ask_peer::<PeerMemberReReportResult>(
                    &worker_b_kept,
                    "worker-a",
                    &addr,
                    clock,
                    Duration::from_secs(5),
                    GROUP_MEMBER_RE_REPORT,
                    &re_report_params(
                        "worker-b",
                        LeadEpoch::new(2),
                        vec![ControlStateSnapshot {
                            store: STORE_OPERATOR_POLICY.to_owned(),
                            version: 2,
                            content: Some(v2.to_owned()),
                        }],
                        false,
                    ),
                )
                .await
                .unwrap()
            });
            while let Some(res) = tasks.join_next().await {
                res.unwrap();
            }
            let rep = re_report_tasks.join_next().await.unwrap().unwrap();
            assert!(rep.re_reporting_complete);
            assert!(
                store::load_promotion_recovery(&promoted.store)
                    .await
                    .unwrap()
                    .is_none(),
                "concurrent persist_promotion_recovery must never resurrect cleared row"
            );
            promoted.owner.stop().await;
        }

        // --- Subcase 2: concurrent `persist_promotion_recovery` racing demotion
        // via `group.promotion.notify` at epoch 3 ---
        let promoted_demote = start_promoted_node_at_epoch(
            &authority,
            revocations.clone(),
            "worker-a",
            "lead",
            LeadEpoch::new(2),
            LeadEpoch::new(1),
            members_3(),
            backup_b1(),
            Vec::new(),
            clock,
        )
        .await;
        let worker_b_kept = signed_peer_identity(
            &authority,
            revocations.clone(),
            "worker-b",
            "worker-b",
            "127.0.0.1:9",
        );
        let mut persist_tasks = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let p = Arc::clone(&promoted_demote.peering);
            persist_tasks.spawn(async move {
                p.persist_promotion_recovery().await;
            });
        }
        let notify_reply: PeerPromotionNotifyResult = ask_peer(
            &worker_b_kept,
            "worker-a",
            &promoted_demote.kept.peer_address,
            clock,
            Duration::from_secs(5),
            GROUP_PROMOTION_NOTIFY,
            &PeerPromotionNotifyParams {
                protocol_version: PEER_PROTOCOL_VERSION,
                product: Product::Collie,
                product_version: identity().product_version,
                lead_epoch: LeadEpoch::new(3),
                new_lead_name: "worker-b".to_owned(),
                new_lead_address: "127.0.0.1:9".to_owned(),
                backup_id: "backup-3".to_owned(),
            },
        )
        .await
        .unwrap();
        assert!(notify_reply.accepted);
        while let Some(res) = persist_tasks.join_next().await {
            res.unwrap();
        }
        assert!(
            store::load_promotion_recovery(&promoted_demote.store)
                .await
                .unwrap()
                .is_none(),
            "concurrent persist_promotion_recovery must never resurrect row deleted by demotion"
        );
        promoted_demote.owner.stop().await;

        // --- Subcase 3: fencing a promoted Lead Daemon prevents
        // `persist_promotion_recovery` from clearing its persisted row ---
        let promoted_fenced = start_promoted_node_at_epoch(
            &authority,
            revocations,
            "worker-a",
            "lead",
            LeadEpoch::new(2),
            LeadEpoch::new(1),
            members_3(),
            backup_b1(),
            Vec::new(),
            clock,
        )
        .await;
        // Mark control-state and re-reporting complete while previous-majority
        // is still pending, then fence at epoch 3 and call persist.
        let _ = promoted_fenced
            .peering
            .control_protection
            .lock()
            .record_recovery_member("worker-b");
        let _ = promoted_fenced
            .peering
            .re_reporting
            .mark_reported("worker-b");
        let _ = promoted_fenced
            .peering
            .admit_epoch(LeadEpoch::new(3))
            .await
            .unwrap();
        promoted_fenced.peering.persist_promotion_recovery().await;
        assert_eq!(
            store::load_promotion_recovery(&promoted_fenced.store)
                .await
                .unwrap()
                .map(|rec| rec.lead_epoch),
            Some(LeadEpoch::new(2)),
            "fenced promoted lead must not clear promotion_recovery row"
        );
        promoted_fenced.owner.stop().await;
    });
}

/// Regression for R5 B1 + N2:
/// - `handle_member_re_report` pre-validates `control_state_snapshots` before
///   mutating leadership, control protection, re-reporting, Run index, Audit,
///   or SQLite `promotion_recovery` (N2).
/// - Completing control-state recovery commits `replicated_stores.lead_epoch`
///   and `promotion_recovery` in one atomic SQLite transaction before mutating
///   memory or lifting push gates, surviving crashes cleanly and remaining
///   retryable when SQLite fails (B1).
///
/// Covers: `story:3-113`
#[test]
fn re_report_prevalidates_before_mutating_and_commits_recovery_atomically_before_pushes() {
    use goodfetch_protocol::audit::Actor;
    use goodfetch_protocol::group::PeerAuditEntry;
    use goodfetch_protocol::run::{Lifecycle, Presence, RunId, RunIndexRow, RunKind, Tags};

    use crate::audit::AuditLog;
    use crate::group::protection::RecoveryState;
    use crate::run_index::RunIndex;

    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let mut authority = GroupAuthority::create(now()).unwrap();
        let revocations = authority.revocation_list(&[], now()).unwrap().list;
        let v1 = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 11000\n";
        let v2 = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 22000\n";

        // --- Part 1 (N2): pre-validation rejects bad snapshots with zero mutations ---
        {
            let env = TestEnv::new();
            let id = identity();
            let home = Home::new(env.home().to_path_buf());
            let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
            let settings = Settings::new(
                SettingsFiles::of(&home, &id.product_version),
                Product::Collie,
                owner.part("settings"),
            );
            settings.set_group_member(Some("worker-a".to_owned()));
            let audit = AuditLog::of(&home, None, Arc::clone(&owner));
            let run_index = RunIndex::of(
                home.per_major(&id.product_version).join("run-index.sqlite"),
                &id.product_version,
                None,
                Arc::clone(&owner),
            );
            let store = UserStore::open(
                home.per_major(&id.product_version).join(STORE.file()),
                &STORE,
                None,
                Arc::clone(&owner),
            );
            let listener = listen_peer("127.0.0.1:0").await.unwrap();
            let address = listener.local_address().unwrap().to_string();

            let key = GroupMemberKey::generate().unwrap();
            let signed = authority
                .sign(&name("worker-a"), &key.public_key(), now())
                .unwrap();
            let initial_kept = KeptIdentity {
                name: "worker-a".to_owned(),
                key: key.kept(),
                certificate: signed.certificate,
                authority: authority.certificate().clone(),
                revocations: revocations.clone(),
                peer_address: address.clone(),
                lead_address: "127.0.0.1:1".to_owned(),
                lead_name: "lead".to_owned(),
                certificate_expires_at: now() + CERTIFICATE_LIFETIME,
                renew_at: now() + CERTIFICATE_LIFETIME,
            };
            assert!(
                store::joined(&store, initial_kept, LeadEpoch::new(1))
                    .await
                    .unwrap()
            );
            let promoted_kept = store::restore_from_promotion(
                &store,
                PromotionRestore {
                    authority: authority.kept(),
                    new_epoch: LeadEpoch::new(2),
                    backup_epoch: LeadEpoch::new(1),
                    backup_id: "preval-backup-1".to_owned(),
                    previous_lead_name: "lead".to_owned(),
                    revocations: revocations.clone(),
                    members: vec![
                        StoredMember {
                            name: "lead".to_owned(),
                            peer_address: "127.0.0.1:1".to_owned(),
                            joined_at: now(),
                        },
                        StoredMember {
                            name: "worker-a".to_owned(),
                            peer_address: address.clone(),
                            joined_at: now(),
                        },
                        StoredMember {
                            name: "worker-b".to_owned(),
                            peer_address: "127.0.0.1:3".to_owned(),
                            joined_at: now(),
                        },
                    ],
                    certificates: Vec::new(),
                    replicated_stores: vec![StoredReplicatedStore {
                        store: STORE_OPERATOR_POLICY.to_owned(),
                        version: 1,
                        content: Some(v1.to_owned()),
                    }],
                    pending_erasures: Vec::new(),
                },
            )
            .await
            .unwrap();
            let recovery = store::load_promotion_recovery(&store).await.unwrap();
            let peering = Arc::new(
                Peering::new_with_recovery(
                    id,
                    store.clone(),
                    &promoted_kept,
                    LeadEpoch::new(2),
                    vec![
                        "lead".to_owned(),
                        "worker-a".to_owned(),
                        "worker-b".to_owned(),
                    ],
                    true,
                    recovery,
                    clock,
                    LoopbackPeerServices {
                        settings: Some(settings),
                        audit: Some(audit.clone()),
                        run_index: Some(run_index.clone()),
                        owner: Some(Arc::clone(&owner)),
                        ..LoopbackPeerServices::default()
                    },
                )
                .unwrap(),
            );
            peering.set_self_peer(Arc::downgrade(&peering));
            peering.hydrate_control_state().await;
            owner.spawn(Arc::clone(&peering).serve(listener, owner.part("peer link")));

            let worker_b_kept = signed_peer_identity(
                &authority,
                revocations.clone(),
                "worker-b",
                "worker-a",
                &address,
            );
            let sample_audit = PeerAuditEntry {
                member_sequence: 1,
                time: now(),
                kind: "run_started".to_owned(),
                actor: Actor::Engine,
                surface: None,
                layer: None,
                run_id: None,
                details: json!({ "probe": true }),
                chained: true,
            };
            let sample_row = RunIndexRow {
                run_id: RunId::parse("run-preval-1").unwrap(),
                kind: RunKind::Collie,
                needs: Product::Collie,
                lifecycle: Lifecycle::Running,
                verdict: None,
                completeness: None,
                started_at: now(),
                ended_at: None,
                tags: Tags::default(),
                location: "runs/run-preval-1".to_owned(),
                presence: Presence::Present,
                owner: None,
                progress_message: None,
                stop_reason: None,
                replayed: false,
                run_instance: None,
            };

            // Reject snapshot with lead_epoch >= current lead_epoch (2 >= 2).
            let mut bad_epoch = re_report_params_with_epochs(
                "worker-b",
                LeadEpoch::new(2),
                vec![(
                    LeadEpoch::new(2),
                    ControlStateSnapshot {
                        store: STORE_OPERATOR_POLICY.to_owned(),
                        version: 2,
                        content: Some(v2.to_owned()),
                    },
                )],
                false,
            );
            bad_epoch.audit_entries.push(sample_audit.clone());
            bad_epoch.run_index_rows.push(sample_row.clone());
            let err = ask_peer::<PeerMemberReReportResult>(
                &worker_b_kept,
                "worker-a",
                &address,
                clock,
                Duration::from_secs(5),
                GROUP_MEMBER_RE_REPORT,
                &bad_epoch,
            )
            .await
            .unwrap_err();
            assert_eq!(err.code(), "invalid_params");

            // Reject snapshot with version == 0.
            let mut bad_version = re_report_params_with_epochs(
                "worker-b",
                LeadEpoch::new(2),
                vec![(
                    LeadEpoch::new(1),
                    ControlStateSnapshot {
                        store: STORE_OPERATOR_POLICY.to_owned(),
                        version: 0,
                        content: Some(v2.to_owned()),
                    },
                )],
                false,
            );
            bad_version.audit_entries.push(sample_audit);
            bad_version.run_index_rows.push(sample_row);
            let err = ask_peer::<PeerMemberReReportResult>(
                &worker_b_kept,
                "worker-a",
                &address,
                clock,
                Duration::from_secs(5),
                GROUP_MEMBER_RE_REPORT,
                &bad_version,
            )
            .await
            .unwrap_err();
            assert_eq!(err.code(), "invalid_params");

            assert!(
                peering.is_unconfirmed(),
                "rejected re-report must not confirm leadership"
            );
            assert_eq!(
                peering.leadership.lock().previous_recorded(),
                BTreeSet::from(["worker-a".to_owned()])
            );
            assert!(!peering.control_protection.lock().is_reconciled());
            assert_eq!(
                peering.re_reporting.pending_members(),
                vec!["worker-b".to_owned()]
            );
            assert!(
                run_index.rows().await.unwrap().is_empty(),
                "rejected re-report must not write Run index rows"
            );
            assert!(
                audit.entries_after(0).unwrap().is_empty(),
                "rejected re-report must not append Audit entries"
            );
            let persisted = store::load_promotion_recovery(&store)
                .await
                .unwrap()
                .expect("promotion_recovery row untouched");
            assert_eq!(
                persisted.recovered_from,
                BTreeSet::from(["worker-a".to_owned()])
            );
            assert_eq!(
                persisted.previous_recorded,
                BTreeSet::from(["worker-a".to_owned()])
            );
            assert!(persisted.reported_re_report.is_empty());

            owner.stop().await;
        }

        // --- Part 2 (B1): 5-member crash-safe atomic commit & resume ---
        {
            let env5 = TestEnv::new();
            let id = identity();
            let home = Home::new(env5.home().to_path_buf());
            let v1_tok = "tokens=v1";
            let v2_tok = "tokens=v2-epoch2";
            let v3_tok = "tokens=v3-unconfirmed-epoch1";

            let probe_listener = listen_peer("127.0.0.1:0").await.unwrap();
            let d_addr = probe_listener.local_address().unwrap().to_string();
            drop(probe_listener);

            let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
            let settings = Settings::new(
                SettingsFiles::of(&home, &id.product_version),
                Product::Collie,
                owner.part("settings"),
            );
            settings.set_group_member(Some("d".to_owned()));
            let store = UserStore::open(
                home.per_major(&id.product_version).join(STORE.file()),
                &STORE,
                None,
                Arc::clone(&owner),
            );
            let d_key = GroupMemberKey::generate().unwrap();
            let d_signed = authority
                .sign(&name("d"), &d_key.public_key(), now())
                .unwrap();
            let d_initial = KeptIdentity {
                name: "d".to_owned(),
                key: d_key.kept(),
                certificate: d_signed.certificate,
                authority: authority.certificate().clone(),
                revocations: revocations.clone(),
                peer_address: d_addr.clone(),
                lead_address: "127.0.0.1:1".to_owned(),
                lead_name: "lead".to_owned(),
                certificate_expires_at: now() + CERTIFICATE_LIFETIME,
                renew_at: now() + CERTIFICATE_LIFETIME,
            };
            assert!(
                store::joined(&store, d_initial, LeadEpoch::new(1))
                    .await
                    .unwrap()
            );
            let members_5 = vec![
                StoredMember {
                    name: "lead".to_owned(),
                    peer_address: "127.0.0.1:1".to_owned(),
                    joined_at: now(),
                },
                StoredMember {
                    name: "a".to_owned(),
                    peer_address: "127.0.0.1:2".to_owned(),
                    joined_at: now(),
                },
                StoredMember {
                    name: "b".to_owned(),
                    peer_address: "127.0.0.1:3".to_owned(),
                    joined_at: now(),
                },
                StoredMember {
                    name: "c".to_owned(),
                    peer_address: "127.0.0.1:4".to_owned(),
                    joined_at: now(),
                },
                StoredMember {
                    name: "d".to_owned(),
                    peer_address: d_addr.clone(),
                    joined_at: now(),
                },
            ];
            let promoted_kept = store::restore_from_promotion(
                &store,
                PromotionRestore {
                    authority: authority.kept(),
                    new_epoch: LeadEpoch::new(3),
                    backup_epoch: LeadEpoch::new(1),
                    backup_id: "b1-5member-backup".to_owned(),
                    previous_lead_name: "lead".to_owned(),
                    revocations: revocations.clone(),
                    members: members_5,
                    certificates: Vec::new(),
                    replicated_stores: vec![StoredReplicatedStore {
                        store: STORE_NAMED_TOKENS.to_owned(),
                        version: 1,
                        content: Some(v1_tok.to_owned()),
                    }],
                    pending_erasures: Vec::new(),
                },
            )
            .await
            .unwrap();
            let recovery = store::load_promotion_recovery(&store).await.unwrap();
            let listener = listen_peer(&d_addr).await.unwrap();
            let peering = Arc::new(
                Peering::new_with_recovery(
                    id,
                    store.clone(),
                    &promoted_kept,
                    LeadEpoch::new(3),
                    vec![
                        "lead".to_owned(),
                        "a".to_owned(),
                        "b".to_owned(),
                        "c".to_owned(),
                        "d".to_owned(),
                    ],
                    true,
                    recovery,
                    clock,
                    LoopbackPeerServices {
                        settings: Some(settings),
                        owner: Some(Arc::clone(&owner)),
                        ..LoopbackPeerServices::default()
                    },
                )
                .unwrap(),
            );
            peering.set_self_peer(Arc::downgrade(&peering));
            peering.hydrate_control_state().await;
            owner.spawn(Arc::clone(&peering).serve(listener, owner.part("peer link")));

            let lead_kept =
                signed_peer_identity(&authority, revocations.clone(), "lead", "d", &d_addr);
            let b_kept = signed_peer_identity(&authority, revocations.clone(), "b", "d", &d_addr);
            let a_kept = signed_peer_identity(&authority, revocations.clone(), "a", "d", &d_addr);
            let c_kept = signed_peer_identity(&authority, revocations.clone(), "c", "d", &d_addr);

            let _: PeerMemberReReportResult = ask_peer(
                &lead_kept,
                "d",
                &d_addr,
                clock,
                Duration::from_secs(5),
                GROUP_MEMBER_RE_REPORT,
                &re_report_params_with_epochs(
                    "lead",
                    LeadEpoch::new(3),
                    vec![(
                        LeadEpoch::new(1),
                        ControlStateSnapshot {
                            store: STORE_NAMED_TOKENS.to_owned(),
                            version: 3,
                            content: Some(v3_tok.to_owned()),
                        },
                    )],
                    false,
                ),
            )
            .await
            .unwrap();
            let _: PeerMemberReReportResult = ask_peer(
                &b_kept,
                "d",
                &d_addr,
                clock,
                Duration::from_secs(5),
                GROUP_MEMBER_RE_REPORT,
                &re_report_params_with_epochs(
                    "b",
                    LeadEpoch::new(3),
                    vec![(
                        LeadEpoch::new(2),
                        ControlStateSnapshot {
                            store: STORE_NAMED_TOKENS.to_owned(),
                            version: 2,
                            content: Some(v2_tok.to_owned()),
                        },
                    )],
                    false,
                ),
            )
            .await
            .unwrap();

            // SQLite must atomically hold epoch-3 replicated_stores AND control-recovered promotion_recovery.
            let persisted_stores = store::load_replicated_stores_with_epoch(&store)
                .await
                .unwrap();
            let tok_row = persisted_stores
                .into_iter()
                .find(|(_, snap)| snap.store == STORE_NAMED_TOKENS)
                .expect("persisted named_tokens");
            assert_eq!(tok_row.0, LeadEpoch::new(3));
            assert_eq!(tok_row.1.version, 2);
            assert_eq!(tok_row.1.content.as_deref(), Some(v2_tok));

            let rec = store::load_promotion_recovery(&store)
                .await
                .unwrap()
                .expect("a and c still pending re-report");
            assert!(rec.is_control_recovered());
            assert_eq!(
                rec.recovered_from,
                BTreeSet::from(["d".to_owned(), "lead".to_owned(), "b".to_owned()])
            );

            // Simulate crash immediately after commit and restart via peering::resume.
            owner.stop().await;
            let d_addr_resume = d_addr.clone();
            let resumed = run_resume_engine_probe(&env5, move |host| async move {
                let engine = host.engine.clone();
                let peering = super::super::resume_peering(host, identity())
                    .await
                    .expect("promoted d resumed");
                let ready =
                    *peering.control_protection.lock().recovery_state() == RecoveryState::Ready;
                let rep_a: PeerMemberReReportResult = ask_peer(
                    &a_kept,
                    "d",
                    &d_addr_resume,
                    clock,
                    Duration::from_secs(5),
                    GROUP_MEMBER_RE_REPORT,
                    &re_report_params_with_epochs(
                        "a",
                        LeadEpoch::new(3),
                        vec![(
                            LeadEpoch::new(3),
                            ControlStateSnapshot {
                                store: STORE_NAMED_TOKENS.to_owned(),
                                version: 2,
                                content: Some(v2_tok.to_owned()),
                            },
                        )],
                        false,
                    ),
                )
                .await
                .unwrap();
                let rep_c: PeerMemberReReportResult = ask_peer(
                    &c_kept,
                    "d",
                    &d_addr_resume,
                    clock,
                    Duration::from_secs(5),
                    GROUP_MEMBER_RE_REPORT,
                    &re_report_params_with_epochs(
                        "c",
                        LeadEpoch::new(3),
                        vec![(
                            LeadEpoch::new(3),
                            ControlStateSnapshot {
                                store: STORE_NAMED_TOKENS.to_owned(),
                                version: 2,
                                content: Some(v2_tok.to_owned()),
                            },
                        )],
                        false,
                    ),
                )
                .await
                .unwrap();
                let cleared = store::load_promotion_recovery(
                    engine.user_store(&store::STORE).expect("group store"),
                )
                .await
                .unwrap()
                .is_none();
                super::super::stop(&engine).await;
                Ok(json!({
                    "ready": ready,
                    "a_complete": rep_a.re_reporting_complete,
                    "c_complete": rep_c.re_reporting_complete,
                    "cleared": cleared,
                }))
            })
            .await;
            assert_eq!(
                resumed["result"],
                json!({
                    "ready": true,
                    "a_complete": false,
                    "c_complete": true,
                    "cleared": true,
                }),
                "5-member crash-safe resume failed: {resumed}"
            );
        }

        // --- Part 3 (B1): SQLite abort trigger keeps memory unmutated & retryable ---
        let members_3 = || {
            vec![
                StoredMember {
                    name: "lead".to_owned(),
                    peer_address: "127.0.0.1:1".to_owned(),
                    joined_at: now(),
                },
                StoredMember {
                    name: "worker-a".to_owned(),
                    peer_address: "127.0.0.1:2".to_owned(),
                    joined_at: now(),
                },
                StoredMember {
                    name: "worker-b".to_owned(),
                    peer_address: "127.0.0.1:3".to_owned(),
                    joined_at: now(),
                },
            ]
        };
        let backup_b1 = || {
            vec![StoredReplicatedStore {
                store: STORE_OPERATOR_POLICY.to_owned(),
                version: 1,
                content: Some(v1.to_owned()),
            }]
        };
        {
            let promoted = start_promoted_node_at_epoch(
                &authority,
                revocations.clone(),
                "worker-a",
                "lead",
                LeadEpoch::new(2),
                LeadEpoch::new(1),
                members_3(),
                backup_b1(),
                Vec::new(),
                clock,
            )
            .await;
            promoted
                .store
                .write(|conn| {
                    conn.execute_batch(
                        "CREATE TRIGGER fail_recovery_clear
                         BEFORE DELETE ON promotion_recovery
                         BEGIN SELECT RAISE(ABORT, 'injected'); END;",
                    )
                })
                .await
                .unwrap();

            let worker_b_kept = signed_peer_identity(
                &authority,
                revocations.clone(),
                "worker-b",
                "worker-a",
                &promoted.kept.peer_address,
            );
            let params = re_report_params_with_epochs(
                "worker-b",
                LeadEpoch::new(2),
                vec![(
                    LeadEpoch::new(1),
                    ControlStateSnapshot {
                        store: STORE_OPERATOR_POLICY.to_owned(),
                        version: 2,
                        content: Some(v2.to_owned()),
                    },
                )],
                false,
            );
            assert!(
                ask_peer::<PeerMemberReReportResult>(
                    &worker_b_kept,
                    "worker-a",
                    &promoted.kept.peer_address,
                    clock,
                    Duration::from_secs(5),
                    GROUP_MEMBER_RE_REPORT,
                    &params,
                )
                .await
                .is_err(),
                "injected SQLite failure must fail re-report RPC"
            );
            assert!(!promoted.peering.control_protection.lock().is_reconciled());
            assert_eq!(
                promoted
                    .peering
                    .control_state
                    .lock()
                    .await
                    .get(STORE_OPERATOR_POLICY)
                    .unwrap()
                    .lead_epoch,
                LeadEpoch::new(1),
                "in-memory control_state must stay at epoch 1 on SQLite failure"
            );
            assert!(promoted.peering.require_protected_action_allowed().is_err());
            assert!(promoted.peering.promotion_recovery.lock().is_some());

            // Drop trigger and retry exact re-report -> converges cleanly.
            promoted
                .store
                .write(|conn| conn.execute_batch("DROP TRIGGER fail_recovery_clear;"))
                .await
                .unwrap();
            let rep: PeerMemberReReportResult = ask_peer(
                &worker_b_kept,
                "worker-a",
                &promoted.kept.peer_address,
                clock,
                Duration::from_secs(5),
                GROUP_MEMBER_RE_REPORT,
                &params,
            )
            .await
            .unwrap();
            assert!(rep.re_reporting_complete);
            assert_eq!(
                promoted.peering.require_protected_action_allowed().unwrap(),
                LeadEpoch::new(2)
            );
            assert_eq!(
                promoted
                    .peering
                    .control_state
                    .lock()
                    .await
                    .get(STORE_OPERATOR_POLICY)
                    .unwrap()
                    .lead_epoch,
                LeadEpoch::new(2)
            );
            assert!(promoted.peering.promotion_recovery.lock().is_none());
            assert!(
                store::load_promotion_recovery(&promoted.store)
                    .await
                    .unwrap()
                    .is_none()
            );
            promoted.owner.stop().await;
        }

        // --- Part 4 (B1): persist_promotion_recovery stays retryable on SQLite failure ---
        {
            let promoted = start_promoted_node_at_epoch(
                &authority,
                revocations,
                "worker-a",
                "lead",
                LeadEpoch::new(2),
                LeadEpoch::new(1),
                members_3(),
                backup_b1(),
                Vec::new(),
                clock,
            )
            .await;
            let _ = promoted
                .peering
                .record_peer_exchange("worker-b", LeadEpoch::new(2));
            let _ = promoted
                .peering
                .control_protection
                .lock()
                .record_recovery_member("worker-b");
            let _ = promoted.peering.re_reporting.mark_reported("worker-b");

            promoted
                .store
                .write(|conn| {
                    conn.execute_batch(
                        "CREATE TRIGGER fail_recovery_clear
                         BEFORE DELETE ON promotion_recovery
                         BEGIN SELECT RAISE(ABORT, 'injected'); END;",
                    )
                })
                .await
                .unwrap();
            promoted.peering.persist_promotion_recovery().await;
            assert!(
                promoted.peering.promotion_recovery.lock().is_some(),
                "failed clear must keep in-memory promotion_recovery retryable"
            );
            assert!(
                store::load_promotion_recovery(&promoted.store)
                    .await
                    .unwrap()
                    .is_some()
            );

            promoted
                .store
                .write(|conn| conn.execute_batch("DROP TRIGGER fail_recovery_clear;"))
                .await
                .unwrap();
            promoted.peering.persist_promotion_recovery().await;
            assert!(promoted.peering.promotion_recovery.lock().is_none());
            assert!(
                store::load_promotion_recovery(&promoted.store)
                    .await
                    .unwrap()
                    .is_none()
            );
            promoted.owner.stop().await;
        }
    });
}

/// Regression for R5 B2 + N1 + N3:
/// - Fenced and unconfirmed Lead Daemons skip local Run resumption on
///   `resume_assigned_runs` (B2a).
/// - `start_with_startup` finishes K8s confirmation, `group_owner`,
///   `role_tasks`, and `hold_peer_link` strictly before spawning `serve`, and
///   `peering::stop` tears down `role_tasks` and frees the listener port (B2b + N1).
/// - Stale `group.promotion.notify` does not demote an active Lead, higher
///   `group.promotion.notify` demotes leadership *before* `switch_lead`, and
///   `notify_promotion_peers_once` admits higher epochs and fences on both
///   higher-epoch `Ok` replies and `LEAD_EPOCH_STALE` errors (N3).
///
/// Covers: `story:3-113`, `error:lead_epoch_stale`
#[test]
fn fenced_lead_resume_skips_assigned_runs_startup_wires_before_serve_and_demote_is_cancel_safe() {
    use goodfetch_protocol::group::{
        GROUP_PROMOTION_NOTIFY, PeerPromotionNotifyParams, PeerPromotionNotifyResult,
    };
    use goodfetch_protocol::run::{
        Lifecycle, Presence, RunId, RunIndexRow, RunKind, RunOwner, Tags,
    };
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

    use crate::group::leadership::LeadRefusal;
    use crate::group::peer_tls::{PeerIdentity, PeerTrust, accepting};
    use crate::run_index::RunIndex;
    use crate::run_state::{RunState, RunStateOptions};

    async fn seed_assigned_run(env: &TestEnv, owner_member: &str, run_id: &str) {
        let home = Home::new(env.home().to_path_buf());
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let run_folder = home.runs(&identity().product_version).join(run_id);
        std::fs::create_dir_all(&run_folder).unwrap();
        let run_file = run_folder.join(goodfetch_protocol::home::RUN_FILE);
        let state = RunState::open(run_file, &RunStateOptions::default(), Vec::new(), 1, &owner)
            .await
            .unwrap();
        let id_owned = run_id.to_owned();
        state
            .write(move |conn| {
                conn.execute(
                    "INSERT INTO run (run_id, kind, needs, caller, epoch, inputs, lifecycle, started_at)
                     VALUES (?1, 'collie', 'collie', 'os_user', 1, '{}', 'stopped', '2026-01-05T09:00:00Z')",
                    [id_owned],
                )
                .map(drop)
            })
            .await
            .unwrap();
        drop(state);

        let index = RunIndex::of(
            home.per_major(&identity().product_version)
                .join(goodfetch_protocol::home::RUN_INDEX),
            &identity().product_version,
            None,
            Arc::clone(&owner),
        );
        index
            .write(RunIndexRow {
                run_id: RunId::parse(run_id).unwrap(),
                kind: RunKind::Collie,
                needs: Product::Collie,
                lifecycle: Lifecycle::Stopped,
                verdict: None,
                completeness: None,
                started_at: now(),
                ended_at: None,
                tags: Tags::default(),
                location: format!("runs/{run_id}"),
                presence: Presence::Present,
                owner: Some(RunOwner::GroupMember(owner_member.to_owned())),
                progress_message: None,
                stop_reason: None,
                replayed: false,
                run_instance: None,
            })
            .await
            .unwrap();
        owner.stop().await;
    }

    async fn assert_lead_resume_skips_assigned_runs(
        authority: &mut GroupAuthority,
        fenced: bool,
        expected_err: &str,
    ) {
        let env = TestEnv::new();
        let probe = listen_peer("127.0.0.1:0").await.unwrap();
        let lead_addr = probe.local_address().unwrap().to_string();
        drop(probe);
        seed_assigned_run(&env, "lead", "run-b2a-1").await;
        {
            let home = Home::new(env.home().to_path_buf());
            let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
            let store = UserStore::open(
                home.per_major(&identity().product_version)
                    .join(STORE.file()),
                &STORE,
                None,
                Arc::clone(&owner),
            );
            let kept =
                KeptIdentity::lead(authority, &name("lead"), lead_addr.clone(), now()).unwrap();
            assert_eq!(
                store::form(&store, authority.kept(), kept, now())
                    .await
                    .unwrap(),
                Some(LeadEpoch::new(1))
            );
            for (peer_name, peer_port) in [("worker-a", 11_u16), ("worker-b", 12_u16)] {
                let token = crate::group::JoinToken::mint(now()).unwrap();
                assert!(store::record_token(&store, &token, now()).await.unwrap());
                let cert = authority
                    .sign(
                        &name(peer_name),
                        &GroupMemberKey::generate().unwrap().public_key(),
                        now(),
                    )
                    .unwrap();
                let _ = store::admit(
                    &store,
                    secrecy::ExposeSecret::expose_secret(&token.token),
                    Joining {
                        name: peer_name.to_owned(),
                        peer_address: format!("127.0.0.1:{peer_port}"),
                        certificate: Certified::from(&cert),
                    },
                    now(),
                )
                .await
                .unwrap();
            }
            if fenced {
                assert_eq!(
                    store::admit_epoch(&store, LeadEpoch::new(2)).await.unwrap(),
                    Ok(LeadEpoch::new(2))
                );
            }
            owner.stop().await;
        }
        let reply = run_resume_engine_probe(&env, move |host| async move {
            let engine = host.engine.clone();
            let peering = super::super::resume_peering(host, identity())
                .await
                .expect("lead resumed");
            let resumed = peering.resume_assigned_runs().await;
            let lead_err = peering
                .require_confirmed_lead()
                .unwrap_err()
                .code()
                .to_owned();
            super::super::stop(&engine).await;
            Ok(json!({
                "resumed_count": resumed.len(),
                "lead_err": lead_err,
            }))
        })
        .await;
        assert_eq!(
            reply["result"],
            json!({
                "resumed_count": 0,
                "lead_err": expected_err,
            }),
            "fenced={fenced} must skip resume_assigned_runs: {reply}"
        );
    }

    async fn assert_notify_once_fences_at_epoch4(
        authority: &GroupAuthority,
        revocations: rustls::pki_types::CertificateRevocationListDer<'static>,
        clock: crate::clock::Clock,
        v1: &str,
        reply_stale_error: bool,
    ) {
        use goodfetch_protocol::group::{
            GROUP_LEAD_INFO, LeadEpochStaleDetails, PeerLeadInfoResult,
        };
        use goodfetch_protocol::jsonrpc::RequestId;

        let mock_peer_listener = listen_peer("127.0.0.1:0").await.unwrap();
        let mock_peer_addr = mock_peer_listener.local_address().unwrap().to_string();
        let peer_kept = signed_peer_identity(
            authority,
            revocations.clone(),
            "worker-b",
            "worker-a",
            "127.0.0.1:1",
        );
        let server_cfg = accepting(
            PeerIdentity {
                chain: vec![peer_kept.certificate.clone()],
                key: rustls::pki_types::PrivateKeyDer::Pkcs8(peer_kept.key.clone_key()),
            },
            &PeerTrust {
                authority: peer_kept.authority.clone(),
                revocations: peer_kept.revocations.clone(),
            },
            clock,
        )
        .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_cfg));
        let mock_owner = TaskOwner::root(BlockingPolicy::Inline);
        let mock_stop = mock_owner.child_token();
        let mock_addr_for_info = mock_peer_addr.clone();
        mock_owner.spawn(async move {
            loop {
                let accepted = tokio::select! {
                    () = mock_stop.cancelled() => break,
                    res = mock_peer_listener.accept() => res,
                };
                let Ok(stream) = accepted else {
                    break;
                };
                let Ok(tls) = acceptor.accept(stream).await else {
                    continue;
                };
                let (r, mut w) = tokio::io::split(tls);
                let mut lines = BufReader::new(r).lines();
                if let Ok(Some(line)) = lines.next_line().await {
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let req_id: RequestId = serde_json::from_value(req["id"].clone()).unwrap();
                    let method = req["method"].as_str().unwrap_or("");
                    let out = if method == GROUP_LEAD_INFO {
                        crate::group::result_line(
                            &req_id,
                            &PeerLeadInfoResult {
                                protocol_version: PEER_PROTOCOL_VERSION,
                                lead_epoch: LeadEpoch::new(4),
                                is_lead: true,
                                lead_name: "worker-b".to_owned(),
                                lead_address: mock_addr_for_info.clone(),
                            },
                        )
                    } else if reply_stale_error {
                        let err = crate::group::stale(&LeadEpochStaleDetails {
                            lead_epoch: LeadEpoch::new(2),
                            highest_lead_epoch: LeadEpoch::new(4),
                        });
                        crate::group::failure_line(Some(req_id), &err)
                    } else {
                        crate::group::result_line(
                            &req_id,
                            &PeerPromotionNotifyResult {
                                protocol_version: PEER_PROTOCOL_VERSION,
                                lead_epoch: LeadEpoch::new(4),
                                member: "worker-b".to_owned(),
                                accepted: true,
                            },
                        )
                    };
                    let _ = w.write_all(&out).await;
                    let _ = w.shutdown().await;
                }
            }
        });

        let promoted = start_promoted_node_at_epoch(
            authority,
            revocations,
            "worker-a",
            "lead",
            LeadEpoch::new(2),
            LeadEpoch::new(1),
            vec![
                StoredMember {
                    name: "lead".to_owned(),
                    peer_address: "127.0.0.1:1".to_owned(),
                    joined_at: now(),
                },
                StoredMember {
                    name: "worker-a".to_owned(),
                    peer_address: "127.0.0.1:2".to_owned(),
                    joined_at: now(),
                },
                StoredMember {
                    name: "worker-b".to_owned(),
                    peer_address: mock_peer_addr,
                    joined_at: now(),
                },
            ],
            vec![StoredReplicatedStore {
                store: STORE_OPERATOR_POLICY.to_owned(),
                version: 1,
                content: Some(v1.to_owned()),
            }],
            Vec::new(),
            clock,
        )
        .await;

        promoted
            .peering
            .notify_promotion_peers_once(Some("lead"))
            .await;

        let (kept, persisted_epoch) = store::identity(&promoted.store).await.unwrap().unwrap();
        assert_eq!(
            persisted_epoch,
            LeadEpoch::new(4),
            "notify_promotion_peers_once must durably admit epoch 4 (reply_stale_error={reply_stale_error})"
        );
        assert!(
            !kept.is_lead(),
            "notify_promotion_peers_once must demote fenced Lead Daemon to member once peer answers group.lead.info (reply_stale_error={reply_stale_error})"
        );
        assert_eq!(
            promoted.peering.lead_status().unwrap_err().code(),
            NOT_LEAD_DAEMON.name,
            "demoted Lead Daemon must report not_lead_daemon (reply_stale_error={reply_stale_error})"
        );
        promoted.owner.stop().await;
        mock_owner.stop().await;
    }

    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let mut authority = GroupAuthority::create(now()).unwrap();
        let revocations = authority.revocation_list(&[], now()).unwrap().list;
        let v1 = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 11000\n";
        let v2 = "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 22000\n";

        // --- Part 1 (B2a): fenced & unconfirmed Lead Daemons skip resume_assigned_runs ---
        assert_lead_resume_skips_assigned_runs(&mut authority, true, LEAD_EPOCH_STALE.name).await;
        assert_lead_resume_skips_assigned_runs(&mut authority, false, LEAD_UNCONFIRMED.name).await;

        // --- Part 2 (B2b + N1): startup wires K8s confirm, group_owner, role_tasks
        // and hold_peer_link strictly before spawning serve, and stop cleans up ---
        {
            let successor = start_promoted_node_at_epoch(
                &authority,
                revocations.clone(),
                "goodfetch-1",
                "goodfetch-0",
                LeadEpoch::new(2),
                LeadEpoch::new(1),
                vec![
                    StoredMember {
                        name: "goodfetch-0".to_owned(),
                        peer_address: "127.0.0.1:1".to_owned(),
                        joined_at: now(),
                    },
                    StoredMember {
                        name: "goodfetch-1".to_owned(),
                        peer_address: "127.0.0.1:2".to_owned(),
                        joined_at: now(),
                    },
                    StoredMember {
                        name: "goodfetch-2".to_owned(),
                        peer_address: "127.0.0.1:3".to_owned(),
                        joined_at: now(),
                    },
                ],
                vec![StoredReplicatedStore {
                    store: STORE_OPERATOR_POLICY.to_owned(),
                    version: 1,
                    content: Some(v1.to_owned()),
                }],
                Vec::new(),
                clock,
            )
            .await;
            successor.peering.confirm_by_operator().unwrap();
            let g2_kept = signed_peer_identity(
                &authority,
                revocations.clone(),
                "goodfetch-2",
                "goodfetch-1",
                &successor.kept.peer_address,
            );
            let _: PeerMemberReReportResult = ask_peer(
                &g2_kept,
                "goodfetch-1",
                &successor.kept.peer_address,
                clock,
                Duration::from_secs(5),
                GROUP_MEMBER_RE_REPORT,
                &re_report_params(
                    "goodfetch-2",
                    LeadEpoch::new(2),
                    vec![ControlStateSnapshot {
                        store: STORE_OPERATOR_POLICY.to_owned(),
                        version: 2,
                        content: Some(v2.to_owned()),
                    }],
                    false,
                ),
            )
            .await
            .unwrap();

            // Mock K8s HTTP server holding its first StatefulSet reply behind a barrier.
            let k8s_listener = listen_peer("127.0.0.1:0").await.unwrap();
            let k8s_addr = k8s_listener.local_address().unwrap();
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
            let k8s_owner = TaskOwner::root(BlockingPolicy::Inline);
            let k8s_stop = k8s_owner.child_token();
            k8s_owner.spawn(async move {
                let mut entered = Some(entered_tx);
                let mut release = Some(release_rx);
                let body = json!({
                    "spec": {
                        "replicas": 3,
                        "template": {
                            "metadata": {
                                "annotations": { "goodfetch.io/lead": "goodfetch-1" }
                            },
                            "spec": { "containers": [] }
                        }
                    },
                    "status": { "updateRevision": "rev-2" }
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                loop {
                    let accepted = tokio::select! {
                        () = k8s_stop.cancelled() => break,
                        res = k8s_listener.accept() => res,
                    };
                    let Ok(mut sock) = accepted else {
                        break;
                    };
                    let mut req_buf = [0_u8; 2048];
                    let _ = sock.read(&mut req_buf).await;
                    if let Some(tx) = entered.take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = release.take() {
                        let _ = rx.await;
                    }
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                }
            });

            let env_k8s = TestEnv::new();
            let home_k8s = Home::new(env_k8s.home().to_path_buf());
            let token_file = env_k8s.home().join("sa-token");
            std::fs::write(&token_file, "dummy-token").unwrap();
            let user_cfg_path =
                SettingsFiles::of(&home_k8s, &identity().product_version).user_configuration().to_path_buf();
            std::fs::create_dir_all(user_cfg_path.parent().unwrap()).unwrap();
            std::fs::write(
                &user_cfg_path,
                format!(
                    "version = \"0.1\"\n\n[settings.group.kubernetes]\nstatefulset = \"goodfetch\"\napi_url = \"http://{k8s_addr}\"\nnamespace = \"default\"\npod_name = \"goodfetch-0\"\ntoken_path = \"{}\"\n",
                    token_file.display()
                ),
            )
            .unwrap();

            let probe = listen_peer("127.0.0.1:0").await.unwrap();
            let k8s_lead_addr = probe.local_address().unwrap().to_string();
            drop(probe);
            let kept_g0 = KeptIdentity::lead(
                &mut authority,
                &name("goodfetch-0"),
                k8s_lead_addr.clone(),
                now(),
            )
            .unwrap();
            {
                let seed_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
                let seed_store = UserStore::open(
                    home_k8s
                        .per_major(&identity().product_version)
                        .join(STORE.file()),
                    &STORE,
                    None,
                    Arc::clone(&seed_owner),
                );
                assert_eq!(
                    store::form(&seed_store, authority.kept(), kept_g0.clone(), now())
                        .await
                        .unwrap(),
                    Some(LeadEpoch::new(1))
                );
                let token = crate::group::JoinToken::mint(now()).unwrap();
                assert!(
                    store::record_token(&seed_store, &token, now())
                        .await
                        .unwrap()
                );
                let cert_g1 = authority
                    .sign(
                        &name("goodfetch-1"),
                        &GroupMemberKey::generate().unwrap().public_key(),
                        now(),
                    )
                    .unwrap();
                let _ = store::admit(
                    &seed_store,
                    secrecy::ExposeSecret::expose_secret(&token.token),
                    Joining {
                        name: "goodfetch-1".to_owned(),
                        peer_address: successor.kept.peer_address.clone(),
                        certificate: Certified::from(&cert_g1),
                    },
                    now(),
                )
                .await
                .unwrap();
                seed_owner.stop().await;
            }

            let g1_kept = signed_peer_identity(
                &authority,
                revocations.clone(),
                "goodfetch-1",
                "goodfetch-0",
                &k8s_lead_addr,
            );
            let successor_addr = successor.kept.peer_address.clone();
            let k8s_lead_addr_probe = k8s_lead_addr.clone();
            let k8s_reply = run_resume_engine_probe(&env_k8s, move |host| async move {
                let engine = host.engine.clone();
                let store = engine.user_store(&store::STORE).expect("group store").clone();
                let listener = listen_peer(&k8s_lead_addr_probe).await.unwrap();
                let start_fut = super::super::start_with_startup(
                    host,
                    identity(),
                    store,
                    listener,
                    &kept_g0,
                    LeadEpoch::new(1),
                    vec!["goodfetch-0".to_owned(), "goodfetch-1".to_owned()],
                    super::super::LeadStartup::Normal,
                );
                let probe_fut = async {
                    entered_rx.await.unwrap();
                    let running_before = super::super::running(&engine).is_some();
                    let hello_while_held = ask_peer::<PeerHelloResult>(
                        &g1_kept,
                        "goodfetch-0",
                        &k8s_lead_addr_probe,
                        clock,
                        Duration::from_millis(150),
                        HELLO,
                        &PeerHelloParams {
                            protocol_version: PEER_PROTOCOL_VERSION,
                            product: Product::Collie,
                            product_version: identity().product_version,
                            lead_epoch: LeadEpoch::new(1),
                        },
                    )
                    .await
                    .is_err();
                    release_tx.send(()).unwrap();
                    (running_before, hello_while_held)
                };
                let (start_res, (running_before, hello_while_held)) =
                    tokio::join!(start_fut, probe_fut);
                let peering = start_res.unwrap();
                let wired_group = peering.group_owner.get().is_some();
                let wired_role = peering.role_tasks.lock().is_some();

                let re_report_err = ask_peer::<PeerMemberReReportResult>(
                    &g1_kept,
                    "goodfetch-0",
                    &k8s_lead_addr_probe,
                    clock,
                    Duration::from_secs(5),
                    GROUP_MEMBER_RE_REPORT,
                    &re_report_params("goodfetch-1", LeadEpoch::new(1), Vec::new(), false),
                )
                .await
                .unwrap_err()
                .code()
                .to_owned();

                let notify_res: PeerPromotionNotifyResult = ask_peer(
                    &g1_kept,
                    "goodfetch-0",
                    &k8s_lead_addr_probe,
                    clock,
                    Duration::from_secs(5),
                    GROUP_PROMOTION_NOTIFY,
                    &PeerPromotionNotifyParams {
                        protocol_version: PEER_PROTOCOL_VERSION,
                        product: Product::Collie,
                        product_version: identity().product_version,
                        lead_epoch: LeadEpoch::new(2),
                        new_lead_name: "goodfetch-1".to_owned(),
                        new_lead_address: successor_addr,
                        backup_id: "k8s-backup-2".to_owned(),
                    },
                )
                .await
                .unwrap();

                // Wait for live `sync_control_state` spawned by `swap_to_member_tasks` to sync v2.
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        if peering
                            .control_state
                            .lock()
                            .await
                            .version(STORE_OPERATOR_POLICY)
                            == 2
                        {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                })
                .await
                .expect("swap_to_member_tasks must spawn live sync_control_state");
                let synced_version = peering
                    .control_state
                    .lock()
                    .await
                    .version(STORE_OPERATOR_POLICY);

                super::super::stop(&engine).await;
                let role_cleared = peering.role_tasks.lock().is_none();
                let rebound = listen_peer(&k8s_lead_addr_probe).await.is_ok();

                Ok(json!({
                    "running_before": running_before,
                    "hello_while_held": hello_while_held,
                    "wired_group": wired_group,
                    "wired_role": wired_role,
                    "re_report_err": re_report_err,
                    "notify_accepted": notify_res.accepted,
                    "synced_version": synced_version,
                    "role_cleared": role_cleared,
                    "rebound": rebound,
                }))
            })
            .await;
            assert_eq!(
                k8s_reply["result"],
                json!({
                    "running_before": false,
                    "hello_while_held": true,
                    "wired_group": true,
                    "wired_role": true,
                    "re_report_err": LEAD_UNCONFIRMED.name,
                    "notify_accepted": true,
                    "synced_version": 2,
                    "role_cleared": true,
                    "rebound": true,
                }),
                "K8s startup ordering / teardown failed: {k8s_reply}"
            );
            k8s_owner.stop().await;
            successor.owner.stop().await;
        }

        // --- Part 3 (N3): stale notify does not demote, higher notify demotes
        // pre-switch_lead, and notify_promotion_peers_once handles fencing ---
        {
            let lead = start_lead_node(clock).await;
            let worker_b_kept = signed_peer_identity(
                lead.authority.as_ref().unwrap(),
                lead.kept.revocations.clone(),
                "worker-b",
                "lead",
                &lead.kept.peer_address,
            );
            // Stale epoch 1 notify against active Lead at epoch 1 -> LEAD_EPOCH_STALE, no demote.
            let stale_err = ask_peer::<PeerPromotionNotifyResult>(
                &worker_b_kept,
                "lead",
                &lead.kept.peer_address,
                clock,
                Duration::from_secs(5),
                GROUP_PROMOTION_NOTIFY,
                &PeerPromotionNotifyParams {
                    protocol_version: PEER_PROTOCOL_VERSION,
                    product: Product::Collie,
                    product_version: identity().product_version,
                    lead_epoch: LeadEpoch::new(1),
                    new_lead_name: "worker-b".to_owned(),
                    new_lead_address: "127.0.0.1:9".to_owned(),
                    backup_id: "stale-1".to_owned(),
                },
            )
            .await
            .unwrap_err();
            assert_eq!(stale_err.code(), LEAD_EPOCH_STALE.name);
            assert!(
                lead.peering.leadership.lock().status().is_ok(),
                "stale promotion notify must not demote active Lead"
            );

            // Inject SQLite failure on identity update -> higher epoch 2 notify
            // errors on SQLite, yet in-memory leadership is already demoted.
            lead.store
                .write(|conn| {
                    conn.execute_batch(
                        "CREATE TRIGGER fail_identity_update
                         BEFORE UPDATE ON identity
                         BEGIN SELECT RAISE(ABORT, 'injected'); END;",
                    )
                })
                .await
                .unwrap();
            assert!(
                ask_peer::<PeerPromotionNotifyResult>(
                    &worker_b_kept,
                    "lead",
                    &lead.kept.peer_address,
                    clock,
                    Duration::from_secs(5),
                    GROUP_PROMOTION_NOTIFY,
                    &PeerPromotionNotifyParams {
                        protocol_version: PEER_PROTOCOL_VERSION,
                        product: Product::Collie,
                        product_version: identity().product_version,
                        lead_epoch: LeadEpoch::new(2),
                        new_lead_name: "worker-b".to_owned(),
                        new_lead_address: "127.0.0.1:9".to_owned(),
                        backup_id: "higher-2".to_owned(),
                    },
                )
                .await
                .is_err()
            );
            assert_eq!(
                lead.peering.leadership.lock().status(),
                Err(LeadRefusal::NotLead),
                "higher promotion notify must demote leadership before switch_lead"
            );
            lead.owner.stop().await;
        }

        // Unified `notify_promotion_peers_once`: higher-epoch Ok reply AND LEAD_EPOCH_STALE error
        // both durably admit epoch 4 and fence the promoted Lead Daemon.
        assert_notify_once_fences_at_epoch4(&authority, revocations.clone(), clock, v1, false)
            .await;
        assert_notify_once_fences_at_epoch4(&authority, revocations, clock, v1, true).await;
    });
}
