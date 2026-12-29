//! Group-wide Usage ledger slices, local *group redirect* server, unreachable
//! Lead Daemon behavior, 10-minute token check cache, and group erasure
//! broadcasts over loopback mutual TLS (ADRs 0041, 0046 and 0055, issue 258).
#![expect(
    clippy::disallowed_methods,
    reason = "loopback tests write Lead Daemon files and run blocking Charging calls on test threads"
)]

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use data_encoding::HEXLOWER;
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::EngineInstance;
use goodfetch_protocol::group::{
    ErasureTarget, GROUP_LEAD_REACHABILITY_CHANGED, GroupLeadReachabilityChanged, LEAD_EPOCH_STALE,
    LEAD_UNREACHABLE, LeadEpoch, PEER_PROTOCOL_VERSION, PeerErasureSyncResult,
};
use goodfetch_protocol::home::ACCOUNTS_STORE;
use goodfetch_protocol::jsonrpc::RequestId;
use goodfetch_protocol::run::{LimitScope, LimitSetter, Period, PeriodLength, RunId};
use goodfetch_protocol::settings::TIMEOUT_NAVIGATION;
use goodfetch_protocol::usage::{CONNECTION, DAEMON, INSTALL, Limit, PERSON, REQUESTS, TOKEN};
use goodfetch_test_support::{TestEnv, real_time_runtime};
use jiff::Timestamp;
use rusqlite::Connection;
use secrecy::{ExposeSecret as _, SecretString};
use sha2::{Digest as _, Sha256};

use super::super::Peering;
use super::super::control_state::{replicate_control_state, sync_control_state};
use super::super::erasure::{retry_pending_erasures, sync_pending_erasures};
use super::super::loopback::{LoopbackPeerServices, clock_at, identity, name, now};
use super::{
    GroupMemberLedger, TOKEN_CHECK_CACHE_MAX_TTL, TokenCheckCache, serve_local_redirect,
    start_local_redirect,
};
use crate::accounts::AccountsStore;
use crate::clock::Clock;
use crate::events::{Events, EventsOptions};
use crate::group::identity::KeptIdentity;
use crate::group::store::{self, Certified, Joining, STORE};
use crate::group::{
    CERTIFICATE_LIFETIME, GroupAuthority, GroupMemberKey, JoinToken, accepting, result_line,
};
use crate::home::Home;
use crate::ledger::{Charging, Holder, Ledger, Placement, RedirectClient, Refusal, SliceSizing};
use crate::metrics::Metrics;
use crate::response_cache::{CacheRequest, Lookup, Partition, ResponseCache, ResponseHead};
use crate::settings::{Settings, SettingsFiles};
use crate::tasks::{BlockingPolicy, TaskOwner};
use crate::transport::listen_peer;
use crate::user_store::UserStore;

struct GroupNode {
    _env: TestEnv,
    home: Home,
    owner: Arc<TaskOwner>,
    ledger: Ledger,
    work: CountedWork,
    settings: Settings,
    response_cache: ResponseCache,
    events: Events,
    peering: Arc<Peering>,
    kept: KeptIdentity,
    store: UserStore,
    authority: Option<GroupAuthority>,
}

fn sha256_hex(secret: &str) -> String {
    HEXLOWER.encode(&Sha256::digest(secret.as_bytes()))
}

fn make_services(
    home: &Home,
    owner: &Arc<TaskOwner>,
    settings: &Settings,
    ledger: &Ledger,
    response_cache: &ResponseCache,
    events: &Events,
    metrics: &Metrics,
) -> LoopbackPeerServices {
    LoopbackPeerServices {
        settings: Some(settings.clone()),
        ledger: Some(ledger.clone()),
        response_cache: Some(response_cache.clone()),
        events: Some(events.clone()),
        metrics: Some(metrics.clone()),
        home: Some(home.clone()),
        owner: Some(Arc::clone(owner)),
        ..LoopbackPeerServices::default()
    }
}

async fn start_lead_node(clock: Clock) -> GroupNode {
    let env = TestEnv::new();
    let id = identity();
    let home = Home::new(env.home().to_path_buf());
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    let work = CountedWork::default();
    let settings = Settings::new(
        SettingsFiles::of(&home, &id.product_version),
        Product::Collie,
        owner.part("settings"),
    );
    settings.set_group_member(Some("lead".to_owned()));
    let ledger = Ledger::at(home.usage_ledger(), None).counting(work.clone());
    ledger.set_own_redirect_member(Some("lead".to_owned()));
    let response_cache = ResponseCache::of(
        home.per_major(&id.product_version).join("response-cache"),
        None,
        Arc::clone(&owner),
        work.clone(),
    );
    let events = Events::start(
        EventsOptions::default(),
        EngineInstance::new("lead-inst"),
        &owner,
        work.clone(),
    );
    let metrics = Metrics::none();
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
            make_services(
                &home,
                &owner,
                &settings,
                &ledger,
                &response_cache,
                &events,
                &metrics,
            ),
        )
        .unwrap(),
    );
    peering.hydrate_control_state().await;
    let redirect = start_local_redirect(&peering).await;
    owner.spawn(Arc::clone(&peering).serve(listener, owner.part("peer link")));
    if let Some(redirect) = redirect {
        owner.spawn(serve_local_redirect(
            Arc::clone(&peering),
            redirect,
            owner.part("group redirect"),
        ));
    }
    owner.spawn(replicate_control_state(
        Arc::clone(&peering),
        owner.part("control state replication"),
    ));
    owner.spawn(retry_pending_erasures(
        Arc::clone(&peering),
        owner.part("erasure retry"),
    ));
    GroupNode {
        _env: env,
        home,
        owner,
        ledger,
        work,
        settings,
        response_cache,
        events,
        peering,
        kept,
        store,
        authority: Some(authority),
    }
}

async fn start_worker_node(lead: &mut GroupNode, member_name: &str, clock: Clock) -> GroupNode {
    let env = TestEnv::new();
    let id = identity();
    let home = Home::new(env.home().to_path_buf());
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    let work = CountedWork::default();
    let settings = Settings::new(
        SettingsFiles::of(&home, &id.product_version),
        Product::Collie,
        owner.part("settings"),
    );
    settings.set_group_member(Some(member_name.to_owned()));
    let ledger = Ledger::at(home.usage_ledger(), None).counting(work.clone());
    ledger.set_own_redirect_member(Some(member_name.to_owned()));
    let response_cache = ResponseCache::of(
        home.per_major(&id.product_version).join("response-cache"),
        None,
        Arc::clone(&owner),
        work.clone(),
    );
    let events = Events::start(
        EventsOptions::default(),
        EngineInstance::new(format!("{member_name}-inst")),
        &owner,
        work.clone(),
    );
    let metrics = Metrics::none();
    let store = UserStore::open(
        home.per_major(&id.product_version).join(STORE.file()),
        &STORE,
        None,
        Arc::clone(&owner),
    );
    let listener = listen_peer("127.0.0.1:0").await.unwrap();
    let address = listener.local_address().unwrap().to_string();

    let authority = lead.authority.as_mut().unwrap();
    let key = GroupMemberKey::generate().unwrap();
    let signed = authority
        .sign(&name(member_name), &key.public_key(), now())
        .unwrap();
    let token = JoinToken::mint(now()).unwrap();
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
    let admitted = store::admit(&lead.store, token.token.expose_secret(), joining, now())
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
    let epoch = lead.peering.highest_epoch().await;
    assert!(store::joined(&store, kept.clone(), epoch).await.unwrap());

    let peering = Arc::new(
        Peering::new(
            id,
            store.clone(),
            &kept,
            epoch,
            vec![lead.kept.name.clone(), member_name.to_owned()],
            clock,
            make_services(
                &home,
                &owner,
                &settings,
                &ledger,
                &response_cache,
                &events,
                &metrics,
            ),
        )
        .unwrap(),
    );
    peering.hydrate_control_state().await;
    ledger.set_authority(Some(Arc::new(GroupMemberLedger::new(
        Arc::clone(&peering),
        tokio::runtime::Handle::current(),
    ))));
    let redirect = start_local_redirect(&peering).await;
    owner.spawn(Arc::clone(&peering).serve(listener, owner.part("peer link")));
    if let Some(redirect) = redirect {
        owner.spawn(serve_local_redirect(
            Arc::clone(&peering),
            redirect,
            owner.part("group redirect"),
        ));
    }
    owner.spawn(sync_control_state(
        Arc::clone(&peering),
        owner.part("control state sync"),
    ));
    GroupNode {
        _env: env,
        home,
        owner,
        ledger,
        work,
        settings,
        response_cache,
        events,
        peering,
        kept,
        store,
        authority: None,
    }
}

fn ts(at: SystemTime) -> Timestamp {
    Timestamp::try_from(at).unwrap()
}

fn make_limit(scope_kind: &str, scope_id: &str, amount: u64, period: Option<Period>) -> Limit {
    Limit {
        scope: LimitScope {
            kind: scope_kind.to_owned(),
            id: scope_id.to_owned(),
        },
        usage_kind: REQUESTS.to_owned(),
        currency: None,
        period,
        amount,
        must_understand: true,
        set_by: LimitSetter::Person,
    }
}

fn holder(run_id: &str, folder: &std::path::Path) -> Holder {
    Holder {
        run_id: run_id.to_owned(),
        epoch: 1,
        folder: folder.to_path_buf(),
    }
}

fn placement(scopes: Vec<LimitScope>) -> Placement {
    Placement {
        product: Product::Collie,
        scopes,
    }
}

fn scope(kind: &str, id: &str) -> LimitScope {
    LimitScope {
        kind: kind.to_owned(),
        id: id.to_owned(),
    }
}

fn cache_request(path: &str) -> CacheRequest {
    CacheRequest::new(
        "GET",
        &format!("https://cache.test{path}").parse().unwrap(),
        &[],
        Bytes::new(),
    )
}

fn fresh_head() -> ResponseHead {
    ResponseHead {
        status: 200,
        headers: vec![
            ("content-type".to_owned(), "text/html".to_owned()),
            ("cache-control".to_owned(), "max-age=600".to_owned()),
        ],
    }
}

async fn wait_for_cached_limits(node: &GroupNode, expected: usize) {
    for _ in 0..50 {
        if let Some(limits) = node.peering.cached_usage_limits().await
            && limits.len() == expected
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("worker did not receive {expected} cached usage_limits");
}

/// Group members (`lead`, `worker-a`, `worker-b`) and an Attached engine
/// redirected through `worker-a`'s *group redirect* row share group-wide
/// Limits across `install`, `daemon`, `person`, `token`, and `connection`
/// scopes; in-memory held-Slice charges perform 0 peer calls and 0 SQL
/// statements (`E3`), while taking a Slice costs 1 SQLite transaction on the
/// Lead Daemon.
///
/// Covers: `story:3-112`, `story:3-115`
#[test]
fn group_wide_limits_and_redirect_enforce_with_zero_in_memory_round_trips() {
    let runtime = real_time_runtime();
    runtime.block_on(async {
        let clock = clock_at(now());
        let mut lead = start_lead_node(clock).await;
        let worker_a = start_worker_node(&mut lead, "worker-a", clock).await;
        let worker_b = start_worker_node(&mut lead, "worker-b", clock).await;

        let id = identity();
        let lead_major = lead.home.per_major(&id.product_version);
        std::fs::create_dir_all(&lead_major).unwrap();
        std::fs::write(
            lead_major.join("operator-policy.toml"),
            "version = \"0.1\"\n\n[settings.politeness]\nsharing = \"per_daemon\"\n\n[settings.timeout]\nnavigation = 42000\n",
        )
        .unwrap();
        lead.settings.notify_written();

        for _ in 0..50 {
            let snap = worker_a.settings.snapshot().await;
            if let Ok(resolved) = snap.resolved()
                && resolved.get::<Duration>(&TIMEOUT_NAVIGATION) == Duration::from_secs(42)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // Attached engine beside worker-a sees worker-a's group redirect row
        // and fetches cached policy + Politeness configuration through it.
        let attached_ledger = Ledger::at(worker_a.home.usage_ledger(), None);
        let redirect_row = attached_ledger
            .external_group_redirect()
            .unwrap()
            .expect("worker-a wrote its group redirect row");
        let redirect_client = RedirectClient::new(redirect_row);
        let redirect_cfg = worker_a
            .owner
            .blocking(move || redirect_client.fetch_config().unwrap())
            .await;
        assert_eq!(redirect_cfg.member_name, "worker-a");
        assert_eq!(
            redirect_cfg.politeness_sharing.as_deref(),
            Some("per_daemon")
        );
        assert!(
            redirect_cfg
                .operator_policy
                .as_deref()
                .is_some_and(|text| text.contains("navigation = 42000"))
        );

        let month = Some(Period {
            every: PeriodLength::Month,
            time_zone: "UTC".to_owned(),
        });
        // install limit = 500 -> SliceSizing::default() gives slice size 5
        lead.ledger
            .add_limit(&make_limit(INSTALL, "", 500, None), ts(now()))
            .unwrap();
        // person monthly limit = 6 -> slice size 1
        lead.ledger
            .add_limit(&make_limit(PERSON, "alice", 6, month), ts(now()))
            .unwrap();
        lead.ledger
            .add_limit(&make_limit(DAEMON, "0.4", 50, None), ts(now()))
            .unwrap();
        lead.ledger
            .add_limit(&make_limit(TOKEN, "ci", 50, None), ts(now()))
            .unwrap();
        lead.ledger
            .add_limit(&make_limit(CONNECTION, "conn-1", 50, None), ts(now()))
            .unwrap();

        let mut install_run = Charging::new(
            worker_a.ledger.clone(),
            holder("run-install", worker_a.home.root()),
            placement(vec![scope(INSTALL, "")]),
            SliceSizing::default(),
        );
        let t0 = ts(now());
        let lead_work = lead.work.clone();
        let lead_ledger = lead.ledger.clone();
        let first_work = worker_a.work.clone();
        let first_ledger = worker_a.ledger.clone();
        let first_root = worker_a.home.root().to_path_buf();
        let second_ledger = worker_b.ledger.clone();
        let second_root = worker_b.home.root().to_path_buf();
        worker_a
            .owner
            .blocking(move || {
                install_run.may_start(t0).unwrap();
                let before_tx = lead_work.read(Row::ChargeTransactions);
                let before_worker_stmts = first_work.read(Row::ChargeStatements);
                // Charge #1 takes a Slice of 5 from Lead Daemon (1 SQLite tx on Lead).
                install_run.charge(REQUESTS, 1, t0).unwrap();
                assert_eq!(
                    lead_work.read(Row::ChargeTransactions) - before_tx,
                    1,
                    "taking one Slice costs exactly one transaction on the Lead Daemon"
                );
                // Charges #2..=#5 spend the held Slice in memory: 0 statements, 0 Lead txs.
                let mid_tx = lead_work.read(Row::ChargeTransactions);
                let mid_stmts = lead_work.read(Row::ChargeStatements);
                let mid_worker_stmts = first_work.read(Row::ChargeStatements);
                for _ in 0..4 {
                    install_run.charge(REQUESTS, 1, t0).unwrap();
                }
                assert_eq!(lead_work.read(Row::ChargeTransactions), mid_tx);
                assert_eq!(lead_work.read(Row::ChargeStatements), mid_stmts);
                assert_eq!(first_work.read(Row::ChargeStatements), mid_worker_stmts);
                assert_eq!(mid_worker_stmts, before_worker_stmts);
                install_run.give_back().unwrap();

                // Enforce monthly person Limit (amount = 6) across worker-a, worker-b,
                // and the Attached engine beside worker-a.
                let scopes = vec![
                    scope(INSTALL, ""),
                    scope(PERSON, "alice"),
                    scope(DAEMON, "0.4"),
                    scope(TOKEN, "ci"),
                    scope(CONNECTION, "conn-1"),
                ];
                let mut run_a = Charging::new(
                    first_ledger,
                    holder("run-a", &first_root),
                    placement(scopes.clone()),
                    SliceSizing::default(),
                );
                let mut run_b = Charging::new(
                    second_ledger,
                    holder("run-b", &second_root),
                    placement(scopes.clone()),
                    SliceSizing::default(),
                );
                let mut run_attached = Charging::new(
                    attached_ledger,
                    holder("run-attached", &first_root),
                    placement(scopes),
                    SliceSizing::default(),
                );
                run_a.may_start(t0).unwrap();
                run_b.may_start(t0).unwrap();
                run_attached.may_start(t0).unwrap();

                for _ in 0..2 {
                    run_a.charge(REQUESTS, 1, t0).unwrap();
                    run_b.charge(REQUESTS, 1, t0).unwrap();
                    run_attached.charge(REQUESTS, 1, t0).unwrap();
                }

                for runner in [&mut run_a, &mut run_b, &mut run_attached] {
                    match runner.charge(REQUESTS, 1, t0) {
                        Err(Refusal::Reached(reached)) => {
                            assert_eq!(reached.scope.kind, PERSON);
                            assert_eq!(reached.scope.id, "alice");
                            assert_eq!(
                                reached.period.as_ref().map(|p| p.every),
                                Some(PeriodLength::Month)
                            );
                        }
                        other => panic!("expected Reached(person/month), got {other:?}"),
                    }
                }
                run_a.give_back().unwrap();
                run_b.give_back().unwrap();
                run_attached.give_back().unwrap();

                let usage = lead_ledger.usage(Product::Collie, t0).unwrap();
                let alice = usage
                    .iter()
                    .find(|entry| {
                        entry.limit.scope.kind == PERSON && entry.limit.scope.id == "alice"
                    })
                    .expect("alice limit present");
                assert_eq!((alice.charged, alice.held, alice.left), (6, 0, 0));
            })
            .await;

        worker_a.owner.stop().await;
        worker_b.owner.stop().await;
        lead.owner.stop().await;
    });
}

/// When the Lead Daemon becomes unreachable:
/// - live runs spend their held Slices in memory and stop with `lead_unreachable`
///   when needing a new Slice;
/// - new runs covered by a Limit fail with `lead_unreachable`, while runs with
///   no covering Limit still start;
/// - cached named-token checks stay valid for at most 10 minutes
///   (`TOKEN_CHECK_CACHE_MAX_TTL`), then fail with `lead_unreachable`, and
///   unknown tokens fail immediately with `lead_unreachable`;
/// - the last pushed Operator policy still applies;
/// - `group.lead_reachability_changed` is published on transitions.
///
/// Covers: `story:3-112`, `story:3-115`, `event:group.lead_reachability_changed`
#[test]
fn unreachable_lead_spends_held_slices_caches_tokens_and_emits_event() {
    let runtime = real_time_runtime();
    runtime.block_on(async {
        let clock = clock_at(now());
        let mut lead = start_lead_node(clock).await;
        let worker = start_worker_node(&mut lead, "worker-a", clock).await;
        let id = identity();

        let accounts_path = lead
            .home
            .per_major(&id.product_version)
            .join(ACCOUNTS_STORE);
        let token_secret = "gf_test_token_value_for_258";
        let token_hash = sha256_hex(token_secret);
        let unknown_hash = sha256_hex("gf_unknown_token_value_258");
        AccountsStore::open(&accounts_path, None)
            .unwrap()
            .add_named_token(
                "ci-bot",
                &SecretString::from(token_secret.to_owned()),
                ts(now()),
            )
            .unwrap();

        let lead_major = lead.home.per_major(&id.product_version);
        std::fs::create_dir_all(&lead_major).unwrap();
        std::fs::write(
            lead_major.join("operator-policy.toml"),
            "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 33000\n",
        )
        .unwrap();
        lead.settings.notify_written();
        lead.ledger
            .add_limit(&make_limit(PERSON, "alice", 200, None), ts(now()))
            .unwrap();

        wait_for_cached_limits(&worker, 1).await;
        for _ in 0..50 {
            let snap = worker.settings.snapshot().await;
            if let Ok(resolved) = snap.resolved()
                && resolved.get::<Duration>(&TIMEOUT_NAVIGATION) == Duration::from_secs(33)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // Verify named token while Lead Daemon is reachable (populates TokenCheckCache).
        assert_eq!(
            worker.peering.check_named_token(&token_hash).await.unwrap(),
            Some("ci-bot".to_owned())
        );

        let mut sub = worker
            .events
            .subscribe_for_run(None, None, false, false)
            .await
            .expect("event subscription opens");

        // Start a live run on worker and take 1 Slice (size 2), spending 1 and keeping 1 held.
        let t0 = ts(clock.wall());
        let worker_ledger = worker.ledger.clone();
        let worker_root = worker.home.root().to_path_buf();
        let mut live_run = worker
            .owner
            .blocking(move || {
                let mut charging = Charging::new(
                    worker_ledger,
                    holder("live-run", &worker_root),
                    placement(vec![scope(PERSON, "alice")]),
                    SliceSizing::default(),
                );
                charging.may_start(t0).unwrap();
                charging.charge(REQUESTS, 1, t0).unwrap();
                charging
            })
            .await;

        // Take the Lead Daemon completely offline.
        lead.owner.stop().await;
        drop(lead);

        // 1. Live run spends its remaining held Slice (1 left) with Lead unreachable,
        //    then fails closed with LeadUnreachable when needing a new Slice.
        let worker_ledger = worker.ledger.clone();
        let worker_root = worker.home.root().to_path_buf();
        worker
            .owner
            .blocking(move || {
                live_run.charge(REQUESTS, 1, t0).unwrap();
                let err = live_run
                    .charge(REQUESTS, 1, t0)
                    .expect_err("needing a new Slice with Lead unreachable must fail");
                assert!(
                    matches!(err, Refusal::LeadUnreachable(_)),
                    "expected LeadUnreachable, got {err:?}"
                );

                // 2. New run covered by alice's Limit fails may_start with LeadUnreachable.
                let mut covered = Charging::new(
                    worker_ledger.clone(),
                    holder("covered-new", &worker_root),
                    placement(vec![scope(PERSON, "alice")]),
                    SliceSizing::default(),
                );
                assert!(matches!(
                    covered.may_start(t0),
                    Err(Refusal::LeadUnreachable(_))
                ));

                // 3. New run with NO covering Limit still starts while Lead is unreachable.
                let mut uncovered = Charging::new(
                    worker_ledger,
                    holder("uncovered-new", &worker_root),
                    placement(vec![scope(PERSON, "bob")]),
                    SliceSizing::default(),
                );
                uncovered.may_start(t0).unwrap();
            })
            .await;

        // 4. Event `group.lead_reachability_changed` reported `reachable: false`.
        let batch = tokio::time::timeout(Duration::from_secs(5), sub.next(8))
            .await
            .expect("reachability event arrives")
            .expect("stream open");
        let reachability_event = batch
            .iter()
            .find(|env| env.event == GROUP_LEAD_REACHABILITY_CHANGED.name)
            .expect("group.lead_reachability_changed event published");
        let payload: GroupLeadReachabilityChanged =
            serde_json::from_value(serde_json::to_value(&reachability_event.data).unwrap())
                .unwrap();
        assert!(!payload.reachable);
        assert_eq!(payload.lead_name, "lead");

        // 5. Last pushed policy still applies while Lead is unreachable.
        let snap = worker.settings.snapshot().await;
        assert_eq!(
            snap.resolved()
                .unwrap()
                .get::<Duration>(&TIMEOUT_NAVIGATION),
            Duration::from_secs(33)
        );

        // 6. Cached token check serves cached token while Lead is unreachable and
        //    refuses unknown tokens with `lead_unreachable`.
        assert_eq!(
            worker.peering.check_named_token(&token_hash).await.unwrap(),
            Some("ci-bot".to_owned())
        );
        let unknown_err = worker
            .peering
            .check_named_token(&unknown_hash)
            .await
            .expect_err("unknown token fails when Lead is unreachable");
        assert_eq!(unknown_err.code(), LEAD_UNREACHABLE.name);

        // Verify exact 10-minute TTL boundary on TokenCheckCache.
        let cache = TokenCheckCache::default();
        cache.record(
            token_hash.clone(),
            true,
            Some("ci-bot".to_owned()),
            None,
            now(),
        );
        assert_eq!(
            cache
                .lookup_while_unreachable(
                    &token_hash,
                    now() + TOKEN_CHECK_CACHE_MAX_TTL - Duration::from_secs(1)
                )
                .unwrap(),
            Some("ci-bot".to_owned())
        );
        let expired = cache
            .lookup_while_unreachable(
                &token_hash,
                now() + TOKEN_CHECK_CACHE_MAX_TTL + Duration::from_secs(1),
            )
            .expect_err("cached token check must expire past 10 minutes");
        assert_eq!(expired.code(), LEAD_UNREACHABLE.name);

        worker.owner.stop().await;
    });
}

/// Erasures (a discarded Run and a deleted Saved identity) are broadcast by
/// the Lead Daemon to every Group member's local Response cache, collecting
/// acknowledgements and recording offline members as pending.
///
/// Covers: `story:3-112`
#[test]
fn erasure_broadcast_clears_caches_across_group_and_tracks_offline_members() {
    let runtime = real_time_runtime();
    runtime.block_on(async {
        let clock = clock_at(now());
        let mut lead = start_lead_node(clock).await;
        let worker_a = start_worker_node(&mut lead, "worker-a", clock).await;
        let worker_b = start_worker_node(&mut lead, "worker-b", clock).await;
        let id = identity();

        let run_id = RunId::parse("run-erased-258").unwrap();
        let req_run = cache_request("/products/run-erased");
        let req_ident = cache_request("/account/profile");
        let alice = Partition {
            person: "alice".to_owned(),
            ..Partition::default()
        };

        for node in [&lead, &worker_a, &worker_b] {
            assert!(
                node.response_cache
                    .store(
                        &alice,
                        &req_run,
                        &fresh_head(),
                        Bytes::from_static(b"run-body"),
                        Some(&run_id),
                        now(),
                    )
                    .await
            );
            assert!(
                node.response_cache
                    .store(
                        &alice,
                        &req_ident,
                        &fresh_head(),
                        Bytes::from_static(b"ident-body"),
                        None,
                        now(),
                    )
                    .await
            );
            // Tag the second cached response with the Saved identity partition name.
            let index_path = node
                .home
                .per_major(&id.product_version)
                .join("response-cache")
                .join("index.sqlite");
            let conn = Connection::open(&index_path).unwrap();
            conn.execute(
                "UPDATE entries SET partition = ?1 WHERE url LIKE '%/account/profile'",
                ["saved-identity-alice"],
            )
            .unwrap();
            drop(conn);

            assert!(matches!(
                node.response_cache.lookup(&alice, &req_run, now()).await,
                Lookup::Fresh(_)
            ));
            let stats = node.response_cache.stats("alice").await.unwrap();
            assert!(
                stats
                    .partitions
                    .iter()
                    .any(|p| p.partition == "saved-identity-alice" && p.entries == 1),
                "saved identity partition missing before erasure: {stats:?}"
            );
        }

        // Broadcast discarded Run from worker-a -> forwarded through Lead Daemon to all members.
        let run_result = worker_a
            .peering
            .broadcast_erasure(ErasureTarget::Run {
                run_id: run_id.clone(),
            })
            .await
            .unwrap();
        assert!(run_result.pending.is_empty(), "{run_result:?}");
        for expected in ["lead", "worker-a", "worker-b"] {
            assert!(
                run_result.acknowledged.iter().any(|m| m == expected),
                "missing ack from {expected}: {run_result:?}"
            );
        }
        for node in [&lead, &worker_a, &worker_b] {
            assert!(matches!(
                node.response_cache.lookup(&alice, &req_run, now()).await,
                Lookup::Miss
            ));
        }

        // Take worker-b offline, then broadcast Saved identity deletion from Lead Daemon.
        worker_b.owner.stop().await;
        let ident_result = lead
            .peering
            .broadcast_erasure(ErasureTarget::SavedIdentity {
                name: "saved-identity-alice".to_owned(),
            })
            .await
            .unwrap();
        assert!(ident_result.acknowledged.iter().any(|m| m == "lead"));
        assert!(ident_result.acknowledged.iter().any(|m| m == "worker-a"));
        assert_eq!(ident_result.pending, vec!["worker-b".to_owned()]);
        for node in [&lead, &worker_a] {
            let stats = node.response_cache.stats("alice").await.unwrap();
            assert!(
                !stats
                    .partitions
                    .iter()
                    .any(|p| p.partition == "saved-identity-alice"),
                "saved identity partition remained after erasure: {stats:?}"
            );
        }

        worker_a.owner.stop().await;
        lead.owner.stop().await;
    });
}

/// A Group member that was unreachable during an erasure broadcast pulls,
/// applies, and acknowledges every pending erasure on rejoin before serving
/// cached entries (ADRs 0046 and 0055, issue 821).
///
/// Covers: `story:6-45`
#[test]
fn rejoining_group_member_syncs_pending_erasures_before_serving() {
    let runtime = real_time_runtime();
    runtime.block_on(async {
        let clock = clock_at(now());
        let mut lead = start_lead_node(clock).await;
        let group_member_a = start_worker_node(&mut lead, "group-member-a", clock).await;
        let group_member_b = start_worker_node(&mut lead, "group-member-b", clock).await;

        let run_id = RunId::parse("run-erased-rejoin-821").unwrap();
        let req_run = cache_request("/products/rejoin-erased");
        let alice = Partition {
            person: "alice".to_owned(),
            ..Partition::default()
        };

        for group_member in [&lead, &group_member_a, &group_member_b] {
            assert!(
                group_member
                    .response_cache
                    .store(
                        &alice,
                        &req_run,
                        &fresh_head(),
                        Bytes::from_static(b"rejoin-secret-body"),
                        Some(&run_id),
                        now(),
                    )
                    .await
            );
        }

        // Take group-member-b offline before the erasure broadcast.
        group_member_b.owner.stop().await;
        let result = lead
            .peering
            .broadcast_erasure(ErasureTarget::Run {
                run_id: run_id.clone(),
            })
            .await
            .unwrap();
        assert_eq!(result.pending, vec!["group-member-b".to_owned()]);
        assert!(matches!(
            group_member_b
                .response_cache
                .lookup(&alice, &req_run, now())
                .await,
            Lookup::Fresh(_)
        ));

        // Simulate group-member-b rejoining: sync pending erasures synchronously before
        // serving any entry, without waiting for Lead's retry timer.
        let rejoined_owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let rejoined_cache = ResponseCache::of(
            group_member_b
                .home
                .per_major(&identity().product_version)
                .join("response-cache"),
            None,
            Arc::clone(&rejoined_owner),
            group_member_b.work.clone(),
        );
        let rejoined_store = UserStore::open(
            group_member_b
                .home
                .per_major(&identity().product_version)
                .join(STORE.file()),
            &STORE,
            None,
            Arc::clone(&rejoined_owner),
        );
        let rejoined_peering = Arc::new(
            Peering::new(
                identity(),
                rejoined_store,
                &group_member_b.kept,
                lead.peering.highest_epoch().await,
                Vec::new(),
                clock,
                LoopbackPeerServices {
                    response_cache: Some(rejoined_cache.clone()),
                    ..LoopbackPeerServices::default()
                },
            )
            .unwrap(),
        );
        rejoined_peering.sync_pending_erasures_once().await.unwrap();

        assert!(matches!(
            rejoined_cache.lookup(&alice, &req_run, now()).await,
            Lookup::Miss
        ));
        assert_eq!(rejoined_cache.stats("alice").await.unwrap().entries, 0);
        let remaining = store::load_pending_erasures(&lead.store).await.unwrap();
        assert!(
            remaining.is_empty(),
            "Lead must clear acknowledged pending erasures after rejoin sync: {remaining:?}"
        );

        rejoined_owner.stop().await;
        group_member_a.owner.stop().await;
        lead.owner.stop().await;
    });
}

/// If reading `pending_erasures` from the Lead Daemon's Group store fails,
/// `group.erasure.sync` propagates the error instead of falsely answering
/// `pending: []` to a rejoining Group member (ADR 0055, issue 821).
///
/// Covers: `story:6-45`
#[test]
fn erasure_sync_propagates_pending_erasures_store_read_error() {
    let runtime = real_time_runtime();
    runtime.block_on(async {
        let clock = clock_at(now());
        let mut lead = start_lead_node(clock).await;
        let group_member_b = start_worker_node(&mut lead, "group-member-b", clock).await;

        // Corrupt a row in Lead's `pending_erasures` table and restart Lead's
        // Peering so its in-memory PendingErasures cache is unloaded.
        let group_store_path = lead
            .home
            .per_major(&identity().product_version)
            .join(STORE.file());
        {
            let conn = Connection::open(&group_store_path).unwrap();
            conn.prepare_cached("INSERT INTO pending_erasures (member, target) VALUES (?1, ?2)")
                .unwrap()
                .execute(["group-member-b", "{not-valid-json"])
                .unwrap();
        }

        let restarted_lead_owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let restarted_lead_listener = listen_peer("127.0.0.1:0").await.unwrap();
        let restarted_lead_addr = restarted_lead_listener.local_address().unwrap().to_string();
        let restarted_lead_store = UserStore::open(
            group_store_path,
            &STORE,
            None,
            Arc::clone(&restarted_lead_owner),
        );
        let restarted_lead_peering = Arc::new(
            Peering::new(
                identity(),
                restarted_lead_store,
                &lead.kept,
                lead.peering.highest_epoch().await,
                vec!["lead".to_owned()],
                clock,
                LoopbackPeerServices::default(),
            )
            .unwrap(),
        );
        restarted_lead_owner.spawn(Arc::clone(&restarted_lead_peering).serve(
            restarted_lead_listener,
            restarted_lead_owner.part("peer link"),
        ));

        let mut member_kept = group_member_b.kept.clone();
        member_kept.lead_address = restarted_lead_addr;
        let member_env = TestEnv::new();
        let member_home = Home::new(member_env.home().to_path_buf());
        let member_owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let member_store = UserStore::open(
            member_home
                .per_major(&identity().product_version)
                .join(STORE.file()),
            &STORE,
            None,
            Arc::clone(&member_owner),
        );
        assert!(
            store::joined(
                &member_store,
                member_kept.clone(),
                lead.peering.highest_epoch().await,
            )
            .await
            .unwrap()
        );
        let rejoined_peering = Arc::new(
            Peering::new(
                identity(),
                member_store,
                &member_kept,
                lead.peering.highest_epoch().await,
                Vec::new(),
                clock,
                LoopbackPeerServices::default(),
            )
            .unwrap(),
        );

        let err = rejoined_peering
            .sync_pending_erasures_once()
            .await
            .expect_err("corrupted pending_erasures store read must fail erasure sync");
        assert_eq!(err.code(), "internal_error", "{err}");

        member_owner.stop().await;
        restarted_lead_owner.stop().await;
        group_member_b.owner.stop().await;
        lead.owner.stop().await;
    });
}

/// `sync_pending_erasures_once` refuses an answer carrying a lower Lead epoch
/// than the Group member has durably recorded with `lead_epoch_stale`
/// (ADR 0055, issue 821).
///
/// Covers: `story:6-45`
#[test]
fn erasure_sync_rejects_stale_lead_epoch_from_peer() {
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio_rustls::TlsAcceptor;

    let runtime = real_time_runtime();
    runtime.block_on(async {
        let clock = clock_at(now());
        let mut lead = start_lead_node(clock).await;
        let group_member_b = start_worker_node(&mut lead, "group-member-b", clock).await;

        // Start a loopback mTLS peer presenting Lead's certificate that answers
        // `group.erasure.sync` with a stale Lead epoch (1) and `pending: []`.
        let stale_listener = listen_peer("127.0.0.1:0").await.unwrap();
        let stale_addr = stale_listener.local_address().unwrap().to_string();
        let acceptor = TlsAcceptor::from(Arc::new(
            accepting(lead.kept.presented(), &lead.kept.trust(), clock).unwrap(),
        ));
        let responder_owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let responder_token = responder_owner.token().clone();
        responder_owner.spawn(async move {
            let accepted = tokio::select! {
                () = responder_token.cancelled() => return,
                accepted = stale_listener.accept() => accepted,
            };
            if let Ok(stream) = accepted
                && let Ok(mut tls) = acceptor.accept(stream).await
            {
                let mut reader = BufReader::new(&mut tls);
                let mut line = String::new();
                let _ = reader.read_line(&mut line).await;
                let reply = result_line(
                    &RequestId::Number(1),
                    &PeerErasureSyncResult {
                        protocol_version: PEER_PROTOCOL_VERSION,
                        lead_epoch: LeadEpoch::new(1),
                        pending: Vec::new(),
                    },
                );
                let _ = tls.write_all(&reply).await;
                let _ = tls.shutdown().await;
            }
        });

        let raised_epoch = LeadEpoch::new(2);
        let mut member_kept = group_member_b.kept.clone();
        member_kept.lead_address = stale_addr;
        let member_env = TestEnv::new();
        let member_home = Home::new(member_env.home().to_path_buf());
        let member_owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let member_store = UserStore::open(
            member_home
                .per_major(&identity().product_version)
                .join(STORE.file()),
            &STORE,
            None,
            Arc::clone(&member_owner),
        );
        assert!(
            store::joined(&member_store, member_kept.clone(), raised_epoch)
                .await
                .unwrap()
        );
        let rejoined_peering = Arc::new(
            Peering::new(
                identity(),
                member_store,
                &member_kept,
                raised_epoch,
                Vec::new(),
                clock,
                LoopbackPeerServices::default(),
            )
            .unwrap(),
        );

        let err = rejoined_peering
            .sync_pending_erasures_once()
            .await
            .expect_err("stale Lead epoch answer must be rejected");
        assert_eq!(err.code(), LEAD_EPOCH_STALE.name, "{err}");

        member_owner.stop().await;
        responder_owner.stop().await;
        group_member_b.owner.stop().await;
        lead.owner.stop().await;
    });
}

/// While a rejoining Group member's startup erasure sync is deferred and
/// retrying, `ResponseCache` reads fail closed with misses; once erasure sync
/// finishes, non-erased entries are served again while erased entries stay
/// gone (ADRs 0046 and 0055, issue 821).
///
/// Covers: `story:6-45`
#[test]
fn deferred_erasure_sync_pauses_cache_reads_until_sync_completes() {
    let runtime = real_time_runtime();
    runtime.block_on(async {
        let clock = clock_at(now());
        let mut lead = start_lead_node(clock).await;
        let group_member_b = start_worker_node(&mut lead, "group-member-b", clock).await;

        let erased_run = RunId::parse("run-erased-deferred-821").unwrap();
        let kept_run = RunId::parse("run-kept-deferred-821").unwrap();
        let req_erased = cache_request("/products/deferred-erased");
        let req_kept = cache_request("/products/deferred-kept");
        let alice = Partition {
            person: "alice".to_owned(),
            ..Partition::default()
        };

        assert!(
            group_member_b
                .response_cache
                .store(
                    &alice,
                    &req_erased,
                    &fresh_head(),
                    Bytes::from_static(b"erased-body"),
                    Some(&erased_run),
                    now(),
                )
                .await
        );
        assert!(
            group_member_b
                .response_cache
                .store(
                    &alice,
                    &req_kept,
                    &fresh_head(),
                    Bytes::from_static(b"kept-body"),
                    Some(&kept_run),
                    now(),
                )
                .await
        );
        assert!(
            group_member_b
                .response_cache
                .store_replayed(
                    &alice,
                    &req_kept,
                    &fresh_head(),
                    Bytes::from_static(b"kept-replay-body"),
                    Some(&kept_run),
                    now(),
                )
                .await
        );

        // Take group-member-b offline and broadcast erasure for erased_run.
        group_member_b.owner.stop().await;
        let result = lead
            .peering
            .broadcast_erasure(ErasureTarget::Run {
                run_id: erased_run.clone(),
            })
            .await
            .unwrap();
        assert_eq!(result.pending, vec!["group-member-b".to_owned()]);

        // Reopen group-member-b's cache with deferred erasure sync pending:
        // every lookup and replay read must fail closed with Miss / None.
        let rejoined_owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let rejoined_cache = ResponseCache::of(
            group_member_b
                .home
                .per_major(&identity().product_version)
                .join("response-cache"),
            None,
            Arc::clone(&rejoined_owner),
            group_member_b.work.clone(),
        );
        let hold = rejoined_cache.hold_reads_until_erasure_sync();
        assert!(matches!(
            rejoined_cache.lookup(&alice, &req_erased, now()).await,
            Lookup::Miss
        ));
        assert!(matches!(
            rejoined_cache.lookup(&alice, &req_kept, now()).await,
            Lookup::Miss
        ));
        assert!(
            rejoined_cache
                .replayed(&alice, &req_kept, now())
                .await
                .is_none()
        );

        // Once deferred erasure sync finishes and releases its hold, cache
        // reads resume for non-erased entries while the erased entry stays gone.
        let rejoined_store = UserStore::open(
            group_member_b
                .home
                .per_major(&identity().product_version)
                .join(STORE.file()),
            &STORE,
            None,
            Arc::clone(&rejoined_owner),
        );
        let rejoined_peering = Arc::new(
            Peering::new(
                identity(),
                rejoined_store,
                &group_member_b.kept,
                lead.peering.highest_epoch().await,
                Vec::new(),
                clock,
                LoopbackPeerServices {
                    response_cache: Some(rejoined_cache.clone()),
                    ..LoopbackPeerServices::default()
                },
            )
            .unwrap(),
        );
        sync_pending_erasures(
            Arc::clone(&rejoined_peering),
            hold,
            rejoined_owner.part("group erasure sync"),
        )
        .await;

        assert!(matches!(
            rejoined_cache.lookup(&alice, &req_erased, now()).await,
            Lookup::Miss
        ));
        assert!(matches!(
            rejoined_cache.lookup(&alice, &req_kept, now()).await,
            Lookup::Fresh(_)
        ));
        assert!(
            rejoined_cache
                .replayed(&alice, &req_kept, now())
                .await
                .is_some()
        );

        rejoined_owner.stop().await;
        lead.owner.stop().await;
    });
}

#[test]
fn write_redirect_reply_logs_structured_warnings_on_write_and_flush_errors() {
    use std::io;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use tokio::io::AsyncWrite;
    use tracing::field::{Field, Visit};
    use tracing::{Event, Level, Metadata, Subscriber, span};

    use goodfetch_protocol::group::RedirectReply;

    use super::redirect::write_redirect_reply;

    #[derive(Clone, Default)]
    struct WarningCapture {
        #[expect(
            clippy::disallowed_types,
            reason = "test-only tracing subscriber captures warning messages"
        )]
        messages: Arc<std::sync::Mutex<Vec<String>>>,
    }

    struct MessageVisitor(String);

    impl Visit for MessageVisitor {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            use std::fmt::Write as _;
            if !self.0.is_empty() {
                self.0.push(' ');
            }
            let _ = write!(self.0, "{}={value:?}", field.name());
        }
    }

    impl Subscriber for WarningCapture {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            *metadata.level() <= Level::WARN
        }
        fn new_span(&self, _span: &span::Attributes<'_>) -> span::Id {
            span::Id::from_u64(1)
        }
        fn record(&self, _span: &span::Id, _values: &span::Record<'_>) {}
        fn record_follows_from(&self, _span: &span::Id, _follows: &span::Id) {}
        fn event(&self, event: &Event<'_>) {
            if *event.metadata().level() <= Level::WARN {
                let mut visitor = MessageVisitor(String::new());
                event.record(&mut visitor);
                self.messages.lock().unwrap().push(visitor.0);
            }
        }
        fn enter(&self, _span: &span::Id) {}
        fn exit(&self, _span: &span::Id) {}
    }

    struct FailingWriter {
        fail_write: bool,
        fail_flush: bool,
    }

    impl AsyncWrite for FailingWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            if self.fail_write {
                Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "peer closed",
                )))
            } else {
                Poll::Ready(Ok(buf.len()))
            }
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            if self.fail_flush {
                Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "flush failed",
                )))
            } else {
                Poll::Ready(Ok(()))
            }
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    let capture = WarningCapture::default();
    let dispatch = tracing::Dispatch::new(capture.clone());
    let reply = RedirectReply::Refused {
        code: "unauthorized".to_owned(),
        message: "mismatch".to_owned(),
    };

    real_time_runtime().block_on(async {
        let _guard = tracing::dispatcher::set_default(&dispatch);
        let mut bad_write = FailingWriter {
            fail_write: true,
            fail_flush: false,
        };
        write_redirect_reply("lead-a", &mut bad_write, &reply).await;

        let mut bad_flush = FailingWriter {
            fail_write: false,
            fail_flush: true,
        };
        write_redirect_reply("lead-b", &mut bad_flush, &reply).await;
    });

    let messages = capture.messages.lock().unwrap();
    assert!(
        messages
            .iter()
            .any(|m| m.contains("failed to write group redirect reply") && m.contains("lead-a")),
        "expected write warning, got: {messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|m| m.contains("failed to flush group redirect reply") && m.contains("lead-b")),
        "expected flush warning, got: {messages:?}"
    );
}

/// Regression for B2: `group.member.re_report` must be refused by an ordinary
/// non-lead / demoted Group member (`not_lead_daemon`) and by a fenced Lead
/// Daemon (`lead_epoch_stale`), while an unconfirmed promoted Lead Daemon
/// continues to accept member re-reports.
///
/// Covers: `story:3-113`
#[test]
fn member_re_report_refused_by_non_lead_and_fenced_lead_but_accepted_by_unconfirmed_promoted_lead()
{
    use std::collections::BTreeSet;

    use goodfetch_protocol::group::{
        GROUP_MEMBER_RE_REPORT, PeerMemberReReportParams, PeerMemberReReportResult,
    };

    use super::super::wire::ask_peer;

    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let mut lead = start_lead_node(clock).await;
        let worker_a = start_worker_node(&mut lead, "worker-a", clock).await;
        let worker_b = start_worker_node(&mut lead, "worker-b", clock).await;

        let re_report = |member: &str, epoch: LeadEpoch| PeerMemberReReportParams {
            protocol_version: PEER_PROTOCOL_VERSION,
            product: Product::Collie,
            product_version: identity().product_version,
            lead_epoch: epoch,
            member: member.to_owned(),
            slices: Vec::new(),
            charges: Vec::new(),
            journaled_usage: Vec::new(),
            audit_entries: Vec::new(),
            control_state_snapshots: Vec::new(),
            run_index_rows: Vec::new(),
            writebacks: Vec::new(),
            writeback_only: false,
        };

        // 1. Ordinary non-lead member (`worker-b`) refuses `group.member.re_report`
        //    with `not_lead_daemon`.
        let err = ask_peer::<PeerMemberReReportResult>(
            &worker_a.kept,
            "worker-b",
            &worker_b.kept.peer_address,
            clock,
            Duration::from_secs(5),
            GROUP_MEMBER_RE_REPORT,
            &re_report("worker-a", LeadEpoch::new(1)),
        )
        .await
        .expect_err("non-lead member must refuse group.member.re_report");
        assert_eq!(err.code(), "not_lead_daemon");

        // 2. Sending a higher epoch (`2`) in `group.member.re_report` to `lead`
        //    (currently at epoch 1) fences `lead` via `admit_epoch` and immediately
        //    refuses the re-report with `lead_epoch_stale` without mutating state.
        let fenced_err = ask_peer::<PeerMemberReReportResult>(
            &worker_a.kept,
            "lead",
            &lead.kept.peer_address,
            clock,
            Duration::from_secs(5),
            GROUP_MEMBER_RE_REPORT,
            &re_report("worker-a", LeadEpoch::new(2)),
        )
        .await
        .expect_err("fenced Lead Daemon must refuse group.member.re_report");
        assert_eq!(fenced_err.code(), "lead_epoch_stale");

        // 3. An unconfirmed promoted Lead Daemon (3 members, self alone != majority)
        //    still accepts `group.member.re_report` from a Group member.
        let promoted_env = TestEnv::new();
        let promoted_id = identity();
        let promoted_home = Home::new(promoted_env.home().to_path_buf());
        let promoted_owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let promoted_work = CountedWork::default();
        let promoted_settings = Settings::new(
            SettingsFiles::of(&promoted_home, &promoted_id.product_version),
            Product::Collie,
            promoted_owner.part("settings"),
        );
        let promoted_ledger =
            Ledger::at(promoted_home.usage_ledger(), None).counting(promoted_work.clone());
        let promoted_cache = ResponseCache::of(
            promoted_home
                .per_major(&promoted_id.product_version)
                .join("response-cache"),
            None,
            Arc::clone(&promoted_owner),
            promoted_work.clone(),
        );
        let promoted_events = Events::start(
            EventsOptions::default(),
            EngineInstance::new("promoted-inst"),
            &promoted_owner,
            promoted_work.clone(),
        );
        let promoted_store = UserStore::open(
            promoted_home
                .per_major(&promoted_id.product_version)
                .join(STORE.file()),
            &STORE,
            None,
            Arc::clone(&promoted_owner),
        );
        let promoted_listener = listen_peer("127.0.0.1:0").await.unwrap();
        let promoted_addr = promoted_listener.local_address().unwrap().to_string();
        let authority = lead.authority.as_mut().unwrap();
        let promoted_key = GroupMemberKey::generate().unwrap();
        let promoted_cert = authority
            .sign(&name("worker-c"), &promoted_key.public_key(), now())
            .unwrap();
        let promoted_kept = KeptIdentity {
            name: "worker-c".to_owned(),
            key: promoted_key.kept(),
            certificate: promoted_cert.certificate,
            authority: authority.certificate().clone(),
            revocations: lead.kept.revocations.clone(),
            peer_address: promoted_addr.clone(),
            lead_address: promoted_addr.clone(),
            lead_name: "worker-c".to_owned(),
            certificate_expires_at: now() + CERTIFICATE_LIFETIME,
            renew_at: now() + CERTIFICATE_LIFETIME,
        };
        let _ = store::form(
            &promoted_store,
            authority.kept(),
            promoted_kept.clone(),
            now(),
        )
        .await
        .unwrap();
        let promoted_members = vec![
            "lead".to_owned(),
            "worker-a".to_owned(),
            "worker-b".to_owned(),
            "worker-c".to_owned(),
        ];
        let promoted_recovery = super::super::initial_promotion_recovery(
            &promoted_kept,
            LeadEpoch::new(2),
            &promoted_members,
            true,
            ["worker-a".to_owned(), "worker-b".to_owned()]
                .into_iter()
                .collect::<BTreeSet<_>>(),
        );
        let promoted_peering = Arc::new(
            Peering::new_with_recovery(
                promoted_id,
                promoted_store,
                &promoted_kept,
                LeadEpoch::new(2),
                promoted_members,
                true,
                promoted_recovery,
                clock,
                make_services(
                    &promoted_home,
                    &promoted_owner,
                    &promoted_settings,
                    &promoted_ledger,
                    &promoted_cache,
                    &promoted_events,
                    &Metrics::none(),
                ),
            )
            .unwrap(),
        );
        assert!(promoted_peering.is_unconfirmed());
        promoted_owner.spawn(
            Arc::clone(&promoted_peering)
                .serve(promoted_listener, promoted_owner.part("peer link")),
        );

        let reply = ask_peer::<PeerMemberReReportResult>(
            &worker_a.kept,
            "worker-c",
            &promoted_addr,
            clock,
            Duration::from_secs(5),
            GROUP_MEMBER_RE_REPORT,
            &re_report("worker-a", LeadEpoch::new(2)),
        )
        .await
        .expect("unconfirmed promoted Lead Daemon must accept group.member.re_report");
        assert_eq!(reply.lead_epoch, LeadEpoch::new(2));
        assert!(!reply.re_reporting_complete);

        promoted_owner.stop().await;
        worker_b.owner.stop().await;
        worker_a.owner.stop().await;
        lead.owner.stop().await;
    });
}

/// Regression for B4: when a reachable promoted Lead Daemon refuses `TakeSlice`
/// with `group_re_reporting`, `ask_lead_ledger` preserves `group_re_reporting`
/// without marking the Lead Daemon unreachable or emitting
/// `group.lead_reachability_changed { reachable: false }`, and the local
/// `RedirectClient` maps `group_re_reporting` to `Refusal::LeadUnreachable`
/// instead of `Refusal::Ledger(Sqlite)`.
///
/// Covers: `story:3-113`, `error:group_re_reporting`
#[test]
fn ask_lead_ledger_and_redirect_handle_group_re_reporting_without_marking_lead_unreachable() {
    use std::collections::BTreeSet;

    use goodfetch_protocol::group::{PeerLedgerAction, WireHolder, WireSliceSizing};

    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        // Start a confirmed promoted Lead Daemon that still waits for `worker-b`
        // to re-report, so `TakeSlice` returns `group_re_reporting`.
        let lead_env = TestEnv::new();
        let id = identity();
        let lead_home = Home::new(lead_env.home().to_path_buf());
        let lead_owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let lead_work = CountedWork::default();
        let lead_settings = Settings::new(
            SettingsFiles::of(&lead_home, &id.product_version),
            Product::Collie,
            lead_owner.part("settings"),
        );
        let lead_ledger = Ledger::at(lead_home.usage_ledger(), None).counting(lead_work.clone());
        let lead_cache = ResponseCache::of(
            lead_home
                .per_major(&id.product_version)
                .join("response-cache"),
            None,
            Arc::clone(&lead_owner),
            lead_work.clone(),
        );
        let lead_events = Events::start(
            EventsOptions::default(),
            EngineInstance::new("lead-inst"),
            &lead_owner,
            lead_work.clone(),
        );
        let lead_store = UserStore::open(
            lead_home.per_major(&id.product_version).join(STORE.file()),
            &STORE,
            None,
            Arc::clone(&lead_owner),
        );
        let lead_listener = listen_peer("127.0.0.1:0").await.unwrap();
        let lead_addr = lead_listener.local_address().unwrap().to_string();
        let mut authority = GroupAuthority::create(now()).unwrap();
        let lead_kept = KeptIdentity::lead(&mut authority, &name("lead"), lead_addr, now()).unwrap();
        let epoch = store::form(&lead_store, authority.kept(), lead_kept.clone(), now())
            .await
            .unwrap()
            .unwrap();
        let lead_members = vec!["lead".to_owned()];
        let lead_recovery = super::super::initial_promotion_recovery(
            &lead_kept,
            epoch,
            &lead_members,
            true,
            ["worker-b".to_owned()].into_iter().collect::<BTreeSet<_>>(),
        );
        let lead_peering = Arc::new(
            Peering::new_with_recovery(
                id.clone(),
                lead_store.clone(),
                &lead_kept,
                epoch,
                lead_members,
                true,
                lead_recovery,
                clock,
                make_services(
                    &lead_home,
                    &lead_owner,
                    &lead_settings,
                    &lead_ledger,
                    &lead_cache,
                    &lead_events,
                    &Metrics::none(),
                ),
            )
            .unwrap(),
        );
        lead_owner.spawn(Arc::clone(&lead_peering).serve(lead_listener, lead_owner.part("peer link")));

        let t0: Timestamp = "2026-11-27T12:00:00Z".parse().unwrap();
        let limit = Limit {
            scope: LimitScope {
                kind: INSTALL.to_owned(),
                id: String::new(),
            },
            usage_kind: REQUESTS.to_owned(),
            currency: None,
            period: None,
            amount: 100,
            must_understand: true,
            set_by: LimitSetter::Person,
        };
        let _ = lead_ledger.add_limit(&limit, t0).unwrap();
        let stored_limit = lead_ledger.non_redirect_limits().unwrap().pop().unwrap();

        let mut lead_node = GroupNode {
            _env: lead_env,
            home: lead_home,
            owner: lead_owner,
            ledger: lead_ledger,
            work: lead_work,
            settings: lead_settings,
            response_cache: lead_cache,
            events: lead_events,
            peering: lead_peering,
            kept: lead_kept,
            store: lead_store,
            authority: Some(authority),
        };
        let worker = start_worker_node(&mut lead_node, "worker-a", clock).await;
        let mut sub = worker
            .events
            .subscribe_for_run(None, None, false, false)
            .await
            .expect("event subscription opens");

        let action = PeerLedgerAction::TakeSlice {
            stored: crate::ledger::to_wire_limit(&stored_limit),
            holder: WireHolder {
                run_id: "run-1".to_owned(),
                epoch: 1,
                folder: "/tmp/run-1".to_owned(),
            },
            at: t0.to_string(),
            sizing: WireSliceSizing {
                share: 100,
                minimum: 1,
            },
            needing: 1,
        };

        let err = worker
            .peering
            .ask_lead_ledger(action)
            .await
            .expect_err("TakeSlice during re-reporting must be refused");
        assert_eq!(err.code(), "group_re_reporting");

        // No `group.lead_reachability_changed` event may have been emitted.
        let maybe_event = tokio::time::timeout(Duration::from_millis(50), sub.next(8)).await;
        assert!(
            maybe_event.is_err(),
            "live RPC refusal `group_re_reporting` must not emit lead reachability failure: {maybe_event:?}"
        );

        // Local `RedirectClient` against `worker` must map `group_re_reporting`
        // to `Refusal::LeadUnreachable`, never `Refusal::Ledger(Sqlite)`.
        let attached_ledger = Ledger::at(worker.home.usage_ledger(), None);
        let redirect_row = attached_ledger
            .external_group_redirect()
            .unwrap()
            .expect("worker wrote group redirect row");
        let client = RedirectClient::new(redirect_row);
        let holder = Holder {
            run_id: "run-1".to_owned(),
            epoch: 1,
            folder: std::path::PathBuf::from("/tmp/run-1"),
        };
        let redirect_err = tokio::task::spawn_blocking(move || {
            use crate::ledger::SliceAuthority as _;
            client.take_slice(&stored_limit, &holder, t0, SliceSizing::default(), 1)
        })
        .await
        .unwrap()
        .expect_err("redirect TakeSlice during re-reporting must be refused");
        assert!(
            matches!(redirect_err, Refusal::LeadUnreachable(ref msg) if msg.contains("re-report")),
            "expected Refusal::LeadUnreachable, got {redirect_err:?}"
        );

        worker.owner.stop().await;
        lead_node.owner.stop().await;
    });
}

/// Regression for disp-B7: `group.member.re_report` (`writeback_only: true` and
/// `false`) is rejected with `lead_unconfirmed` on a self-fenced Kubernetes
/// Lead Daemon and on an unconfirmed non-promoted VM Lead Daemon, and
/// `writeback_only: true` is also rejected on an unconfirmed promoted Lead
/// Daemon.
///
/// Covers: `story:3-113`, `error:lead_unconfirmed`
#[test]
fn member_re_report_rejected_on_self_fenced_k8s_and_unconfirmed_non_promoted_lead() {
    use std::collections::BTreeSet;

    use goodfetch_protocol::group::{
        GROUP_MEMBER_RE_REPORT, PeerMemberReReportParams, PeerMemberReReportResult,
    };

    use super::super::wire::ask_peer;

    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let mut lead = start_lead_node(clock).await;
        let worker_a = start_worker_node(&mut lead, "worker-a", clock).await;

        let re_report =
            |member: &str, epoch: LeadEpoch, writeback_only: bool| PeerMemberReReportParams {
                protocol_version: PEER_PROTOCOL_VERSION,
                product: Product::Collie,
                product_version: identity().product_version,
                lead_epoch: epoch,
                member: member.to_owned(),
                slices: Vec::new(),
                charges: Vec::new(),
                journaled_usage: Vec::new(),
                audit_entries: Vec::new(),
                control_state_snapshots: Vec::new(),
                run_index_rows: Vec::new(),
                writebacks: Vec::new(),
                writeback_only,
            };

        let make_lead_peer = |member_name: &'static str,
                              authority: &mut GroupAuthority,
                              epoch: LeadEpoch,
                              members: Vec<String>,
                              promoted: bool,
                              expected: BTreeSet<String>| {
            let env = TestEnv::new();
            let id = identity();
            let home = Home::new(env.home().to_path_buf());
            let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
            let work = CountedWork::default();
            let settings = Settings::new(
                SettingsFiles::of(&home, &id.product_version),
                Product::Collie,
                owner.part("settings"),
            );
            let ledger = Ledger::at(home.usage_ledger(), None).counting(work.clone());
            let cache = ResponseCache::of(
                home.per_major(&id.product_version).join("response-cache"),
                None,
                Arc::clone(&owner),
                work.clone(),
            );
            let events = Events::start(
                EventsOptions::default(),
                EngineInstance::new(member_name),
                &owner,
                work.clone(),
            );
            let store = UserStore::open(
                home.per_major(&id.product_version).join(STORE.file()),
                &STORE,
                None,
                Arc::clone(&owner),
            );
            let key = GroupMemberKey::generate().unwrap();
            let cert = authority
                .sign(&name(member_name), &key.public_key(), now())
                .unwrap();
            let auth_kept = authority.kept();
            let auth_cert = authority.certificate().clone();
            let revocations = lead.kept.revocations.clone();
            async move {
                let listener = listen_peer("127.0.0.1:0").await.unwrap();
                let addr = listener.local_address().unwrap().to_string();
                let kept = KeptIdentity {
                    name: member_name.to_owned(),
                    key: key.kept(),
                    certificate: cert.certificate,
                    authority: auth_cert,
                    revocations,
                    peer_address: addr.clone(),
                    lead_address: addr.clone(),
                    lead_name: member_name.to_owned(),
                    certificate_expires_at: now() + CERTIFICATE_LIFETIME,
                    renew_at: now() + CERTIFICATE_LIFETIME,
                };
                let _ = store::form(&store, auth_kept, kept.clone(), now())
                    .await
                    .unwrap();
                let recovery = super::super::initial_promotion_recovery(
                    &kept, epoch, &members, promoted, expected,
                );
                let peering = Arc::new(
                    Peering::new_with_recovery(
                        id,
                        store,
                        &kept,
                        epoch,
                        members,
                        promoted,
                        recovery,
                        clock,
                        make_services(
                            &home,
                            &owner,
                            &settings,
                            &ledger,
                            &cache,
                            &events,
                            &Metrics::none(),
                        ),
                    )
                    .unwrap(),
                );
                owner.spawn(Arc::clone(&peering).serve(listener, owner.part("peer link")));
                (env, owner, peering, addr)
            }
        };

        let authority = lead.authority.as_mut().unwrap();

        // 1. Unconfirmed non-promoted VM Lead Daemon refuses both writeback_only
        //    and full re-reports with `lead_unconfirmed`.
        let (_env_vm, owner_vm, peering_vm, addr_vm) = make_lead_peer(
            "worker-vm",
            authority,
            LeadEpoch::new(1),
            vec![
                "worker-vm".to_owned(),
                "worker-a".to_owned(),
                "worker-b".to_owned(),
            ],
            false,
            BTreeSet::new(),
        )
        .await;
        assert!(peering_vm.is_unconfirmed());
        for writeback_only in [false, true] {
            let err = ask_peer::<PeerMemberReReportResult>(
                &worker_a.kept,
                "worker-vm",
                &addr_vm,
                clock,
                Duration::from_secs(5),
                GROUP_MEMBER_RE_REPORT,
                &re_report("worker-a", LeadEpoch::new(1), writeback_only),
            )
            .await
            .expect_err("unconfirmed non-promoted VM lead must refuse re_report");
            assert_eq!(err.code(), "lead_unconfirmed");
        }

        // 2. Self-fenced Kubernetes Lead Daemon (even if promoted and awaiting
        //    recovery) refuses both writeback_only and full re-reports with
        //    `lead_unconfirmed`.
        let (_env_k8s, owner_k8s, peering_k8s, addr_k8s) = make_lead_peer(
            "worker-k8s",
            authority,
            LeadEpoch::new(2),
            vec![
                "lead".to_owned(),
                "worker-k8s".to_owned(),
                "worker-a".to_owned(),
            ],
            true,
            ["worker-a".to_owned()].into_iter().collect(),
        )
        .await;
        assert!(
            peering_k8s
                .leadership
                .lock()
                .confirm_from_kubernetes()
                .is_ok()
        );
        *peering_k8s.k8s_lease_deadline.lock() = Some(clock.now());
        for writeback_only in [false, true] {
            let err = ask_peer::<PeerMemberReReportResult>(
                &worker_a.kept,
                "worker-k8s",
                &addr_k8s,
                clock,
                Duration::from_secs(5),
                GROUP_MEMBER_RE_REPORT,
                &re_report("worker-a", LeadEpoch::new(2), writeback_only),
            )
            .await
            .expect_err("self-fenced Kubernetes lead must refuse re_report");
            assert_eq!(err.code(), "lead_unconfirmed");
        }

        // 3. Unconfirmed promoted VM Lead Daemon refuses `writeback_only: true`
        //    with `lead_unconfirmed`.
        let (_env_prom, owner_prom, peering_prom, addr_prom) = make_lead_peer(
            "worker-prom",
            authority,
            LeadEpoch::new(2),
            vec![
                "lead".to_owned(),
                "worker-prom".to_owned(),
                "worker-a".to_owned(),
            ],
            true,
            ["worker-a".to_owned()].into_iter().collect(),
        )
        .await;
        assert!(peering_prom.is_unconfirmed());
        let wb_err = ask_peer::<PeerMemberReReportResult>(
            &worker_a.kept,
            "worker-prom",
            &addr_prom,
            clock,
            Duration::from_secs(5),
            GROUP_MEMBER_RE_REPORT,
            &re_report("worker-a", LeadEpoch::new(2), true),
        )
        .await
        .expect_err("unconfirmed promoted lead must refuse writeback_only re_report");
        assert_eq!(wb_err.code(), "lead_unconfirmed");

        owner_prom.stop().await;
        owner_k8s.stop().await;
        owner_vm.stop().await;
        worker_a.owner.stop().await;
        lead.owner.stop().await;
    });
}

/// Calling [`GroupMemberLedger`] on a Lead Daemon from inside a current-thread
/// Tokio runtime (as [`BlockingPolicy::Inline`] in-process tests and the
/// Simulation do) executes locally without nesting `Handle::block_on`, while
/// still enforcing post-promotion re-reporting gates on `TakeSlice`.
///
/// Covers: `story:3-113`, `error:group_re_reporting`
#[test]
fn lead_group_member_ledger_runs_inline_on_current_thread_runtime_and_enforces_re_reporting() {
    use std::collections::BTreeSet;

    use crate::ledger::SliceAuthority as _;

    goodfetch_test_support::runtime().block_on(async {
        let clock = clock_at(now());
        let env = TestEnv::new();
        let id = identity();
        let home = Home::new(env.home().to_path_buf());
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let work = CountedWork::default();
        let settings = Settings::new(
            SettingsFiles::of(&home, &id.product_version),
            Product::Collie,
            owner.part("settings"),
        );
        let ledger = Ledger::at(home.usage_ledger(), None).counting(work.clone());
        let response_cache = ResponseCache::of(
            home.per_major(&id.product_version).join("response-cache"),
            None,
            Arc::clone(&owner),
            work.clone(),
        );
        let events = Events::start(
            EventsOptions::default(),
            EngineInstance::new("lead-inline-inst"),
            &owner,
            work.clone(),
        );
        let store = UserStore::open(
            home.per_major(&id.product_version).join(STORE.file()),
            &STORE,
            None,
            Arc::clone(&owner),
        );
        let mut authority = GroupAuthority::create(now()).unwrap();
        let kept = KeptIdentity::lead(
            &mut authority,
            &name("lead"),
            "127.0.0.1:0".to_owned(),
            now(),
        )
        .unwrap();
        let epoch = store::form(&store, authority.kept(), kept.clone(), now())
            .await
            .unwrap()
            .unwrap();
        let members = vec!["lead".to_owned()];
        let recovery = super::super::initial_promotion_recovery(
            &kept,
            epoch,
            &members,
            true,
            ["worker-b".to_owned()].into_iter().collect::<BTreeSet<_>>(),
        );
        let peering = Arc::new(
            Peering::new_with_recovery(
                id,
                store,
                &kept,
                epoch,
                members,
                true,
                recovery,
                clock,
                make_services(
                    &home,
                    &owner,
                    &settings,
                    &ledger,
                    &response_cache,
                    &events,
                    &Metrics::none(),
                ),
            )
            .unwrap(),
        );
        let t0: Timestamp = "2026-11-27T12:00:00Z".parse().unwrap();
        let limit = make_limit(INSTALL, "", 100, None);
        let _ = ledger.add_limit(&limit, t0).unwrap();
        let stored_limit = ledger.non_redirect_limits().unwrap().pop().unwrap();

        let member_ledger =
            GroupMemberLedger::new(Arc::clone(&peering), tokio::runtime::Handle::current());

        // Must execute inline on the current-thread runtime without panicking.
        let limits = member_ledger
            .limits(t0)
            .expect("lead limits read succeeds inline");
        assert_eq!(limits.len(), 1);

        // Post-promotion re-reporting gate must still refuse TakeSlice inline.
        let holder = Holder {
            run_id: "run-inline".to_owned(),
            epoch: 1,
            folder: std::path::PathBuf::from("/tmp/run-inline"),
        };
        let err = member_ledger
            .take_slice(&stored_limit, &holder, t0, SliceSizing::default(), 1)
            .expect_err("TakeSlice during re-reporting must be refused inline");
        assert!(
            matches!(err, Refusal::LeadUnreachable(ref msg) if msg.contains("re-report")),
            "expected re-report refusal, got {err:?}"
        );

        owner.stop().await;
    });
}
