//! Lead-epoch durability and majority confirmation over loopback on real time
//! (ADR 0055): a Group member durably records a raised lead epoch across
//! restarts and refuses lower ones; a restarting 3-member Lead Daemon stays
//! unconfirmed until it exchanges lead epochs with one other member (2 of 3)
//! or an operator confirms it; and a peer holding a higher lead epoch fences
//! the Lead Daemon off and durably raises its epoch.

use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::group::{
    HELLO, LEAD_EPOCH, LeadEpoch, LeadEpochParams, LeadEpochResult, PEER_PROTOCOL_VERSION,
    PeerHelloParams, PeerHelloResult,
};
use goodfetch_test_support::real_time_runtime;
use tracing_subscriber::layer::SubscriberExt as _;

use super::super::loopback::{clock_at, closed_address, identity, lead, now};
use super::super::wire::ask_peer;
use super::super::{LoopbackPeerServices, Peering};
use crate::group::CERTIFICATE_LIFETIME;
use crate::group::identity::KeptIdentity;
use crate::group::store;
use crate::sync::{AtomicUsize, Ordering};
use crate::tasks::{BlockingPolicy, TaskOwner};
use crate::transport::listen_peer;

/// Tracing layer observing `confirmation.rs`'s unreachable-peer debug event so
/// tests wait deterministically for failed confirmation probes instead of
/// sleeping.
struct UnreachableProbeLayer {
    peer: Option<&'static str>,
    hits: Arc<AtomicUsize>,
    notify: Arc<tokio::sync::Notify>,
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for UnreachableProbeLayer {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        struct Visitor {
            message: String,
            peer: String,
        }

        impl tracing::field::Visit for Visitor {
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                if field.name() == "peer" {
                    self.peer = value.to_owned();
                }
            }

            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.message = format!("{value:?}");
                } else if field.name() == "peer" && self.peer.is_empty() {
                    self.peer = format!("{value:?}");
                }
            }
        }

        let mut visitor = Visitor {
            message: String::new(),
            peer: String::new(),
        };
        event.record(&mut visitor);
        if visitor
            .message
            .contains("a Group member could not be reached for lead confirmation")
            && self
                .peer
                .is_none_or(|expected| visitor.peer.trim_matches('"') == expected)
        {
            self.hits.fetch_add(1, Ordering::SeqCst);
            self.notify.notify_waiters();
        }
    }
}

/// Installs a thread-local tracing subscriber watching unreachable-peer
/// confirmation events, returning the guard and a counter/notifier pair.
fn watch_unreachable_probes(
    peer: Option<&'static str>,
) -> (
    tracing::subscriber::DefaultGuard,
    Arc<AtomicUsize>,
    Arc<tokio::sync::Notify>,
) {
    let hits = Arc::new(AtomicUsize::new(0));
    let notify = Arc::new(tokio::sync::Notify::new());
    let subscriber = tracing_subscriber::registry().with(UnreachableProbeLayer {
        peer,
        hits: Arc::clone(&hits),
        notify: Arc::clone(&notify),
    });
    let guard = tracing::subscriber::set_default(subscriber);
    tracing::callsite::rebuild_interest_cache();
    (guard, hits, notify)
}

async fn wait_for_unreachable_probes(hits: &AtomicUsize, notify: &tokio::sync::Notify, min: usize) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while hits.load(Ordering::SeqCst) < min {
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if hits.load(Ordering::SeqCst) >= min {
                break;
            }
            notified.await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "timed out waiting for {min} unreachable confirmation probes (got {})",
            hits.load(Ordering::SeqCst)
        )
    });
}

/// Starts a Group member listening on its own loopback port, serving `peering`.
async fn serving_member(
    lead: &super::super::loopback::Lead,
    name: &str,
    initial_epoch: LeadEpoch,
    clock: crate::clock::Clock,
) -> (
    KeptIdentity,
    Arc<Peering>,
    crate::user_store::UserStore,
    TaskOwner,
    goodfetch_test_support::TestEnv,
) {
    let listener = listen_peer("127.0.0.1:0").await.unwrap();
    let address = listener.local_address().unwrap().to_string();
    let (mut kept, certified) = lead.member(name, now() + CERTIFICATE_LIFETIME);
    kept.peer_address = address.clone();
    lead.admit_at(name, &address, certified).await;

    let env = goodfetch_test_support::TestEnv::new();
    let store = super::super::loopback::opened_store(&env);
    assert!(
        store::joined(&store, kept.clone(), initial_epoch)
            .await
            .unwrap()
    );
    let peering = Arc::new(
        Peering::new(
            identity(),
            store.clone(),
            &kept,
            initial_epoch,
            Vec::new(),
            clock,
            LoopbackPeerServices::default(),
        )
        .unwrap(),
    );
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    owner.spawn(Arc::clone(&peering).serve(listener, owner.part("peer link")));
    (kept, peering, store, owner, env)
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous test setup writes configuration.toml before entering the async runtime"
)]
fn peering_outbound_rpc_uses_settings_peer_opening_timeout() {
    use std::time::Duration;

    use crate::home::Home;
    use crate::settings::{Settings, SettingsFiles};

    let env = goodfetch_test_support::TestEnv::new();
    let home = Home::new(env.home().to_path_buf());
    let id = identity();
    let major_dir = home.per_major(&id.product_version);
    std::fs::create_dir_all(&major_dir).unwrap();
    std::fs::write(
        major_dir.join("configuration.toml"),
        "version = \"0.1\"\n\n[settings.timeout]\nhello = 50\n",
    )
    .unwrap();

    real_time_runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let settings = Settings::new(
            SettingsFiles::of(&home, &id.product_version),
            id.product,
            owner.part("settings"),
        );
        let _ = settings.snapshot().await;
        assert_eq!(
            settings.waits_now().peer_opening_timeout,
            Duration::from_millis(100)
        );

        let clock = clock_at(now());
        let lead = lead(clock, now() + CERTIFICATE_LIFETIME).await;
        let (mut kept, _certified) = lead.member("worker", now() + CERTIFICATE_LIFETIME);

        // Stall accepted connections without completing the TLS handshake.
        let stalling = listen_peer("127.0.0.1:0").await.unwrap();
        let stall_addr = stalling.local_address().unwrap().to_string();
        let stall_owner = owner.part("stall");
        let stall_token = stall_owner.token().clone();
        stall_owner.spawn(async move {
            tokio::select! {
                () = stall_token.cancelled() => {}
                accepted = stalling.accept() => {
                    if let Ok(_stream) = accepted {
                        stall_token.cancelled().await;
                    }
                }
            }
        });
        kept.lead_address = stall_addr;

        let store = super::super::loopback::opened_store(&env);
        assert!(
            store::joined(&store, kept.clone(), LeadEpoch::new(1))
                .await
                .unwrap()
        );
        let peering = Peering::new(
            id,
            store,
            &kept,
            LeadEpoch::new(1),
            Vec::new(),
            clock,
            LoopbackPeerServices {
                settings: Some(settings),
                ..LoopbackPeerServices::default()
            },
        )
        .unwrap();

        let timed = tokio::time::timeout(Duration::from_secs(2), peering.renewal_from_lead(&kept))
            .await
            .expect("outbound ask_lead must honor timeout.hello-derived peer_opening_timeout (100ms), not 10s default");
        let err = timed.expect_err("stalling peer must fail with group_lead_unreachable");
        assert_eq!(err.code(), "group_lead_unreachable");
        stall_owner.cancel();
        owner.stop().await;
    });
}

#[test]
fn a_group_member_durably_records_a_higher_lead_epoch_across_restarts() {
    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let lead = lead(clock, now() + CERTIFICATE_LIFETIME).await;
        let (worker, _peering, worker_store, owner, _env) =
            serving_member(&lead, "worker", LeadEpoch::new(1), clock).await;

        let timeout = crate::waits::Waits::catalog_defaults().peer_opening_timeout;
        let raised: PeerHelloResult = ask_peer(
            &lead.kept,
            "worker",
            &worker.peer_address,
            clock,
            timeout,
            HELLO,
            &PeerHelloParams {
                protocol_version: PEER_PROTOCOL_VERSION,
                product: identity().product,
                product_version: identity().product_version,
                lead_epoch: LeadEpoch::new(4),
            },
        )
        .await
        .unwrap();
        assert_eq!(raised.lead_epoch, LeadEpoch::new(4));
        owner.stop().await;

        // Reopen from the same SQLite store as after a restart: epoch 4 stays
        // durable and epoch 3 is refused with `lead_epoch_stale`.
        let (reloaded, reloaded_epoch) = store::identity(&worker_store).await.unwrap().unwrap();
        assert_eq!(reloaded_epoch, LeadEpoch::new(4));
        let listener = listen_peer("127.0.0.1:0").await.unwrap();
        let new_address = listener.local_address().unwrap().to_string();
        let restarted = Arc::new(
            Peering::new(
                identity(),
                worker_store.clone(),
                &reloaded,
                reloaded_epoch,
                Vec::new(),
                clock,
                LoopbackPeerServices::default(),
            )
            .unwrap(),
        );
        let owner2 = TaskOwner::root(BlockingPolicy::Inline);
        owner2.spawn(Arc::clone(&restarted).serve(listener, owner2.part("peer")));

        let refused = ask_peer::<PeerHelloResult>(
            &lead.kept,
            "worker",
            &new_address,
            clock,
            timeout,
            HELLO,
            &PeerHelloParams {
                protocol_version: PEER_PROTOCOL_VERSION,
                product: identity().product,
                product_version: identity().product_version,
                lead_epoch: LeadEpoch::new(3),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(refused.code(), "lead_epoch_stale", "{refused}");
        assert_eq!(
            refused
                .details()
                .and_then(|d| d.get("highest_lead_epoch"))
                .and_then(serde_json::Value::as_u64),
            Some(4)
        );
        owner2.stop().await;
    });
}

#[test]
fn a_restarting_three_member_lead_daemon_confirms_by_majority_once_one_peer_answers() {
    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let lead = lead(clock, now() + CERTIFICATE_LIFETIME).await;
        // One reachable worker and one unreachable worker -> 3 members total.
        let (_w1, _p1, _s1, owner1, _env1) =
            serving_member(&lead, "w1", LeadEpoch::new(1), clock).await;
        let dead = closed_address().await;
        let (_w2, cert2) = lead.member("w2", now() + CERTIFICATE_LIFETIME);
        lead.admit_at("w2", &dead, cert2).await;

        let members: Vec<String> = store::members(&lead.store)
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.name)
            .collect();
        let restarted = Arc::new(
            Peering::new(
                identity(),
                lead.store.clone(),
                &lead.kept,
                LeadEpoch::new(1),
                members,
                clock,
                LoopbackPeerServices::default(),
            )
            .unwrap(),
        );

        assert!(restarted.is_unconfirmed());
        assert_eq!(
            restarted.require_confirmed_lead().unwrap_err().code(),
            "lead_unconfirmed"
        );

        let confirm_owner = TaskOwner::root(BlockingPolicy::Inline);
        super::confirm_majority(Arc::clone(&restarted), confirm_owner.part("confirm")).await;

        assert!(!restarted.is_unconfirmed());
        assert_eq!(
            restarted.require_confirmed_lead().unwrap(),
            LeadEpoch::new(1)
        );
        confirm_owner.stop().await;
        owner1.stop().await;
    });
}

#[test]
fn a_restarting_lead_daemon_is_fenced_when_a_peer_holds_a_higher_epoch() {
    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let lead = lead(clock, now() + CERTIFICATE_LIFETIME).await;
        let (_w1, _p1, _s1, owner1, _env1) =
            serving_member(&lead, "w1", LeadEpoch::new(3), clock).await;
        let dead = closed_address().await;
        let (_w2, cert2) = lead.member("w2", now() + CERTIFICATE_LIFETIME);
        lead.admit_at("w2", &dead, cert2).await;

        let members: Vec<String> = store::members(&lead.store)
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.name)
            .collect();
        let restarted = Arc::new(
            Peering::new(
                identity(),
                lead.store.clone(),
                &lead.kept,
                LeadEpoch::new(1),
                members,
                clock,
                LoopbackPeerServices::default(),
            )
            .unwrap(),
        );

        let confirm_owner = TaskOwner::root(BlockingPolicy::Inline);
        super::confirm_majority(Arc::clone(&restarted), confirm_owner.part("confirm")).await;

        assert_eq!(
            restarted.require_confirmed_lead().unwrap_err().code(),
            "lead_epoch_stale"
        );
        assert_eq!(
            restarted.confirm_by_operator().unwrap_err().code(),
            "lead_epoch_stale"
        );
        assert_eq!(
            store::identity(&lead.store).await.unwrap().unwrap().1,
            LeadEpoch::new(3)
        );
        confirm_owner.stop().await;
        owner1.stop().await;
    });
}

#[test]
fn operator_confirmation_unblocks_an_isolated_lead_daemon() {
    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let lead = lead(clock, now() + CERTIFICATE_LIFETIME).await;
        let dead1 = closed_address().await;
        let dead2 = closed_address().await;
        let (_, cert1) = lead.member("w1", now() + CERTIFICATE_LIFETIME);
        let (_, cert2) = lead.member("w2", now() + CERTIFICATE_LIFETIME);
        lead.admit_at("w1", &dead1, cert1).await;
        lead.admit_at("w2", &dead2, cert2).await;

        let members: Vec<String> = store::members(&lead.store)
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.name)
            .collect();
        let restarted = Arc::new(
            Peering::new(
                identity(),
                lead.store.clone(),
                &lead.kept,
                LeadEpoch::new(1),
                members,
                clock,
                LoopbackPeerServices::default(),
            )
            .unwrap(),
        );

        let (_guard, unreachable_hits, unreachable_notify) = watch_unreachable_probes(None);
        let confirm_owner = TaskOwner::root(BlockingPolicy::Inline);
        confirm_owner.spawn(super::confirm_majority(
            Arc::clone(&restarted),
            confirm_owner.part("confirm"),
        ));
        wait_for_unreachable_probes(&unreachable_hits, &unreachable_notify, 2).await;
        assert_eq!(
            restarted.require_confirmed_lead().unwrap_err().code(),
            "lead_unconfirmed"
        );

        let confirmed = restarted.confirm_by_operator().unwrap();
        assert!(confirmed.confirmed);
        assert!(confirmed.confirmed_by_operator);
        assert_eq!(
            restarted.require_confirmed_lead().unwrap(),
            LeadEpoch::new(1)
        );
        confirm_owner.cancel();
        confirm_owner.stop().await;
    });
}

#[test]
fn a_peer_link_lead_epoch_message_raises_epoch_durably() {
    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let lead = lead(clock, now() + CERTIFICATE_LIFETIME).await;
        let (worker, _peering, worker_store, owner, _env) =
            serving_member(&lead, "worker", LeadEpoch::new(1), clock).await;

        // Open one link, say hello at 1, then send group.lead_epoch at 5.
        let mut stream =
            super::super::wire::connect_peer_tls(&lead.kept, "worker", &worker.peer_address, clock)
                .await
                .unwrap();
        let _: PeerHelloResult = super::super::wire::ask(
            &mut stream,
            &worker.peer_address,
            HELLO,
            &PeerHelloParams {
                protocol_version: PEER_PROTOCOL_VERSION,
                product: identity().product,
                product_version: identity().product_version,
                lead_epoch: LeadEpoch::new(1),
            },
        )
        .await
        .unwrap();
        let raised: LeadEpochResult = super::super::wire::ask(
            &mut stream,
            &worker.peer_address,
            LEAD_EPOCH,
            &LeadEpochParams {
                lead_epoch: LeadEpoch::new(5),
            },
        )
        .await
        .unwrap();
        assert_eq!(raised.lead_epoch, LeadEpoch::new(5));
        assert_eq!(
            store::identity(&worker_store).await.unwrap().unwrap().1,
            LeadEpoch::new(5)
        );
        owner.stop().await;
    });
}

#[test]
fn a_stalling_peer_does_not_block_majority_confirmation() {
    use std::time::Duration;

    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let lead = lead(clock, now() + CERTIFICATE_LIFETIME).await;
        let owner = TaskOwner::root(BlockingPolicy::Inline);

        // Admit the stalling peer FIRST so sequential probing would hit its
        // 10s `peer_opening_timeout` before ever reaching the healthy peer.
        let stalling = listen_peer("127.0.0.1:0").await.unwrap();
        let stall_addr = stalling.local_address().unwrap().to_string();
        let stall_owner = owner.part("stall");
        let stall_token = stall_owner.token().clone();
        stall_owner.spawn(async move {
            loop {
                tokio::select! {
                    () = stall_token.cancelled() => break,
                    accepted = stalling.accept() => {
                        if let Ok(_stream) = accepted {
                            stall_token.cancelled().await;
                            break;
                        }
                    }
                }
            }
        });
        let (_w_stall, cert_stall) = lead.member("a-staller", now() + CERTIFICATE_LIFETIME);
        lead.admit_at("a-staller", &stall_addr, cert_stall).await;

        let (_w_ok, _p_ok, _s_ok, healthy_owner, _env_ok) =
            serving_member(&lead, "z-healthy", LeadEpoch::new(1), clock).await;

        let members: Vec<String> = store::members(&lead.store)
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.name)
            .collect();
        let restarted = Arc::new(
            Peering::new(
                identity(),
                lead.store.clone(),
                &lead.kept,
                LeadEpoch::new(1),
                members,
                clock,
                LoopbackPeerServices::default(),
            )
            .unwrap(),
        );

        let confirm_owner = owner.part("confirm");
        tokio::time::timeout(
            Duration::from_secs(4),
            super::confirm_majority(Arc::clone(&restarted), confirm_owner),
        )
        .await
        .expect("confirm_majority must probe peers concurrently and return immediately on majority without waiting for the 10s stalling peer");

        assert!(!restarted.is_unconfirmed());
        assert_eq!(
            restarted.require_confirmed_lead().unwrap(),
            LeadEpoch::new(1)
        );
        stall_owner.cancel();
        owner.stop().await;
        healthy_owner.stop().await;
    });
}

#[test]
fn confirm_majority_retries_recovering_peer_while_another_peer_stalls() {
    use std::time::Duration;

    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let lead = lead(clock, now() + CERTIFICATE_LIFETIME).await;
        let owner = TaskOwner::root(BlockingPolicy::Inline);

        // One peer accepts TCP connections and never answers (10s timeout).
        let stalling = listen_peer("127.0.0.1:0").await.unwrap();
        let stall_addr = stalling.local_address().unwrap().to_string();
        let stall_owner = owner.part("stall");
        let stall_token = stall_owner.token().clone();
        stall_owner.spawn(async move {
            loop {
                tokio::select! {
                    () = stall_token.cancelled() => break,
                    accepted = stalling.accept() => {
                        if let Ok(_stream) = accepted {
                            stall_token.cancelled().await;
                            break;
                        }
                    }
                }
            }
        });
        let (_w_stall, cert_stall) = lead.member("a-staller", now() + CERTIFICATE_LIFETIME);
        lead.admit_at("a-staller", &stall_addr, cert_stall).await;

        // Second peer fails its very first connection immediately (simulating
        // a member still starting up during the initial probe), then serves
        // normally on retry.
        let listener = listen_peer("127.0.0.1:0").await.unwrap();
        let recover_addr = listener.local_address().unwrap().to_string();
        let (mut kept, cert_recover) = lead.member("z-recovering", now() + CERTIFICATE_LIFETIME);
        kept.peer_address = recover_addr.clone();
        lead.admit_at("z-recovering", &recover_addr, cert_recover)
            .await;

        let worker_env = goodfetch_test_support::TestEnv::new();
        let worker_store = super::super::loopback::opened_store(&worker_env);
        assert!(
            store::joined(&worker_store, kept.clone(), LeadEpoch::new(1))
                .await
                .unwrap()
        );
        let worker_peering = Arc::new(
            Peering::new(
                identity(),
                worker_store,
                &kept,
                LeadEpoch::new(1),
                Vec::new(),
                clock,
                LoopbackPeerServices::default(),
            )
            .unwrap(),
        );
        let worker_owner = owner.part("recovering");
        let worker_serve_owner = worker_owner.part("peer link");
        let worker_token = worker_owner.token().clone();
        worker_owner.spawn(async move {
            tokio::select! {
                () = worker_token.cancelled() => return,
                first = listener.accept() => {
                    // Drop the first attempt immediately so the Lead must retry.
                    drop(first);
                }
            }
            worker_peering.serve(listener, worker_serve_owner).await;
        });

        let members: Vec<String> = store::members(&lead.store)
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.name)
            .collect();
        let restarted = Arc::new(
            Peering::new(
                identity(),
                lead.store.clone(),
                &lead.kept,
                LeadEpoch::new(1),
                members,
                clock,
                LoopbackPeerServices::default(),
            )
            .unwrap(),
        );

        let confirm_owner = owner.part("confirm");
        tokio::time::timeout(
            Duration::from_secs(4),
            super::confirm_majority(Arc::clone(&restarted), confirm_owner),
        )
        .await
        .expect("confirm_majority must retry a recovering peer without waiting for a stalling peer's 10s timeout");

        assert!(!restarted.is_unconfirmed());
        assert_eq!(
            restarted.require_confirmed_lead().unwrap(),
            LeadEpoch::new(1)
        );
        owner.cancel();
        owner.stop().await;
    });
}

/// Builds a member certified at `at` and starts serving it on `owner`.
async fn serving_member_at(
    lead: &super::super::loopback::Lead,
    authority: &crate::group::GroupAuthority,
    name: &str,
    at: std::time::SystemTime,
    clock: crate::clock::Clock,
    owner: &TaskOwner,
) -> goodfetch_test_support::TestEnv {
    use crate::group::{GroupMemberKey, GroupMemberName};

    let listener = listen_peer("127.0.0.1:0").await.unwrap();
    let addr = listener.local_address().unwrap().to_string();
    let key = GroupMemberKey::generate().unwrap();
    let signed = authority
        .sign(&GroupMemberName::new(name).unwrap(), &key.public_key(), at)
        .unwrap();
    let kept = KeptIdentity {
        name: name.to_owned(),
        key: key.kept(),
        certificate: signed.certificate.clone(),
        authority: authority.certificate().clone(),
        revocations: lead.kept.revocations.clone(),
        peer_address: addr.clone(),
        lead_address: lead.kept.peer_address.clone(),
        lead_name: lead.kept.name.clone(),
        certificate_expires_at: signed.not_after,
        renew_at: at + CERTIFICATE_LIFETIME * 2 / 3,
    };
    lead.admit_at(name, &addr, store::Certified::from(&signed))
        .await;
    let env = goodfetch_test_support::TestEnv::new();
    let worker_store = super::super::loopback::opened_store(&env);
    assert!(
        store::joined(&worker_store, kept.clone(), LeadEpoch::new(1))
            .await
            .unwrap()
    );
    let peering = Arc::new(
        Peering::new(
            identity(),
            worker_store,
            &kept,
            LeadEpoch::new(1),
            Vec::new(),
            clock,
            LoopbackPeerServices::default(),
        )
        .unwrap(),
    );
    owner.spawn(Arc::clone(&peering).serve(listener, owner.part("peer link")));
    env
}

#[test]
fn a_concurrent_fencing_peer_never_desyncs_memory_from_sqlite() {
    use std::time::Duration;

    real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let lead = lead(clock, now() + CERTIFICATE_LIFETIME).await;
        let owner = TaskOwner::root(BlockingPolicy::Inline);

        // `a-fencer` serves immediately at higher epoch 3 (`LEAD_EPOCH_STALE`).
        let (_w_fence, _p_fence, _s_fence, fencer_owner, _env_fence) =
            serving_member(&lead, "a-fencer", LeadEpoch::new(3), clock).await;

        // `z-healthy` binds its listener now so the Lead's concurrent probe
        // connects immediately, then waits to serve `Ok(1)` until `a-fencer`
        // has triggered `admit_epoch(3)` against a busy SQLite writer.
        let healthy_listener = listen_peer("127.0.0.1:0").await.unwrap();
        let healthy_addr = healthy_listener.local_address().unwrap().to_string();
        let (mut healthy_kept, healthy_cert) =
            lead.member("z-healthy", now() + CERTIFICATE_LIFETIME);
        healthy_kept.peer_address = healthy_addr.clone();
        lead.admit_at("z-healthy", &healthy_addr, healthy_cert)
            .await;

        let healthy_env = goodfetch_test_support::TestEnv::new();
        let healthy_store = super::super::loopback::opened_store(&healthy_env);
        assert!(
            store::joined(&healthy_store, healthy_kept.clone(), LeadEpoch::new(1))
                .await
                .unwrap()
        );
        let healthy_peering = Arc::new(
            Peering::new(
                identity(),
                healthy_store,
                &healthy_kept,
                LeadEpoch::new(1),
                Vec::new(),
                clock,
                LoopbackPeerServices::default(),
            )
            .unwrap(),
        );

        let members: Vec<String> = store::members(&lead.store)
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.name)
            .collect();
        // Open the Lead Daemon's group store on a production `BlockingPolicy::Threads`
        // writer so blocking the SQLite writer thread never stalls the async runtime.
        let store_owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let threaded_store = crate::user_store::UserStore::open(
            lead.store.path().to_path_buf(),
            &store::STORE,
            None,
            Arc::clone(&store_owner),
        );
        let restarted = Arc::new(
            Peering::new(
                identity(),
                threaded_store.clone(),
                &lead.kept,
                LeadEpoch::new(1),
                members,
                clock,
                LoopbackPeerServices::default(),
            )
            .unwrap(),
        );

        // Block the SQLite writer thread so `a-fencer`'s `admit_epoch(3)`
        // suspends mid-write while `z-healthy` attempts to confirm epoch 1.
        let (writer_entered_tx, writer_entered_rx) = tokio::sync::oneshot::channel();
        let (release_writer_tx, release_writer_rx) = std::sync::mpsc::channel::<()>();
        let (blocker_done_tx, blocker_done_rx) = tokio::sync::oneshot::channel();
        let store_for_blocker = threaded_store.clone();
        owner.spawn(async move {
            let _ = store_for_blocker
                .write(move |_| {
                    let _ = writer_entered_tx.send(());
                    let _ = release_writer_rx.recv();
                    Ok(())
                })
                .await;
            let _ = blocker_done_tx.send(());
        });
        writer_entered_rx.await.unwrap();

        let (confirm_done_tx, confirm_done_rx) = tokio::sync::oneshot::channel();
        let confirm_owner = owner.part("confirm");
        let restarted_for_confirm = Arc::clone(&restarted);
        owner.spawn(async move {
            super::confirm_majority(restarted_for_confirm, confirm_owner).await;
            let _ = confirm_done_tx.send(());
        });

        // Wait deterministically until `a-fencer` has answered
        // `LEAD_EPOCH_STALE(3)` and `admit_epoch(3)` holds `restarted.epochs`
        // while awaiting the blocked SQLite writer, then start `z-healthy` so
        // it accepts the concurrent probe connection before the SQLite writer
        // is released. Note: `FuturesUnordered` is not polled while
        // `handle_probe_reply` awaits SQLite, so the TLS Client Finished
        // flight cannot complete until `release_writer_tx` fires.
        tokio::time::timeout(Duration::from_secs(10), async {
            while restarted.epochs.try_lock().is_some() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("a-fencer did not enter admit_epoch(3) within 10s");
        let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel();
        let healthy_owner = owner.part("healthy");
        let peer_link_owner = healthy_owner.part("peer link");
        let healthy_token = healthy_owner.token().clone();
        healthy_owner.spawn(async move {
            tokio::select! {
                () = healthy_token.cancelled() => return,
                accepted = healthy_listener.accept() => {
                    if let Ok(stream) = accepted {
                        let _ = accepted_tx.send(());
                        let peering_for_first = Arc::clone(&healthy_peering);
                        let first_token = healthy_token.clone();
                        peer_link_owner.spawn(async move {
                            tokio::select! {
                                () = peering_for_first.answer(stream) => {}
                                () = first_token.cancelled() => {}
                            }
                        });
                    }
                }
            }
            healthy_peering
                .serve(healthy_listener, peer_link_owner)
                .await;
        });
        tokio::time::timeout(Duration::from_secs(10), accepted_rx)
            .await
            .expect("z-healthy did not accept probe TCP connection within 10s")
            .unwrap();
        tokio::task::yield_now().await;

        let _ = release_writer_tx.send(());
        tokio::time::timeout(Duration::from_secs(10), confirm_done_rx)
            .await
            .expect("confirm_majority must finish once SQLite writer unblocks")
            .unwrap();
        blocker_done_rx.await.unwrap();

        let persisted = store::identity(&threaded_store).await.unwrap().unwrap().1;
        assert_eq!(
            restarted.highest_epoch().await,
            persisted,
            "in-memory lead epoch must never desync from SQLite"
        );
        assert_eq!(persisted, LeadEpoch::new(3));
        assert_eq!(
            restarted.require_confirmed_lead().unwrap_err().code(),
            "lead_epoch_stale"
        );
        owner.cancel();
        owner.stop().await;
        fencer_owner.stop().await;
        drop(restarted);
        drop(threaded_store);
        store_owner.stop().await;
    });
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test drives wall-clock jumps through Clock::paused_with_jump to exercise cert renewal past CERTIFICATE_LIFETIME"
)]
fn confirm_majority_reloads_renewed_identity_after_renew_at() {
    use std::time::Duration;

    use crate::clock::{Clock, WallClockControl};
    use crate::group::identity::Renewed;
    use crate::group::{GroupAuthority, GroupMemberKey, GroupMemberName};

    real_time_runtime().block_on(async {
        let control = WallClockControl::new();
        let clock = Clock::paused_with_jump(now(), &control);
        let lead = lead(clock, now() + CERTIFICATE_LIFETIME * 2 / 3).await;
        let owner = TaskOwner::root(BlockingPolicy::Inline);

        // Jump wall time past the Lead Daemon's initial certificate lifetime so
        // its initial `kept` identity is both past `renew_at` and expired.
        let jump_ms = i64::try_from((CERTIFICATE_LIFETIME + Duration::from_secs(60)).as_millis())
            .expect("jump fits i64");
        control.jump_wall(jump_ms);
        let after_expiry = clock.wall();

        let authority =
            GroupAuthority::restore(store::authority(&lead.store).await.unwrap().unwrap()).unwrap();
        let worker_owner = owner.part("worker");
        let _worker_env =
            serving_member_at(&lead, &authority, "w1", after_expiry, clock, &worker_owner).await;
        let dead = closed_address().await;
        let (_w2, cert2) = lead.member("w2", after_expiry + CERTIFICATE_LIFETIME);
        lead.admit_at("w2", &dead, cert2).await;

        let members: Vec<String> = store::members(&lead.store)
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.name)
            .collect();
        let restarted = Arc::new(
            Peering::new(
                identity(),
                lead.store.clone(),
                &lead.kept,
                LeadEpoch::new(1),
                members,
                clock,
                LoopbackPeerServices::default(),
            )
            .unwrap(),
        );

        let (_guard, unreachable_hits, unreachable_notify) = watch_unreachable_probes(Some("w1"));
        let (confirm_done_tx, confirm_done_rx) = tokio::sync::oneshot::channel();
        let confirm_owner = owner.part("confirm");
        let restarted_for_confirm = Arc::clone(&restarted);
        owner.spawn(async move {
            super::confirm_majority(restarted_for_confirm, confirm_owner).await;
            let _ = confirm_done_tx.send(());
        });

        wait_for_unreachable_probes(&unreachable_hits, &unreachable_notify, 1).await;
        assert!(
            restarted.is_unconfirmed(),
            "expired initial cert must fail TLS handshake before renewal"
        );

        // Self-renew the Lead Daemon's certificate in the group store; the
        // running confirmation loop must reload it and reach majority.
        let fresh_key = GroupMemberKey::generate().unwrap();
        let fresh_signed = authority
            .sign(
                &GroupMemberName::new("lead").unwrap(),
                &fresh_key.public_key(),
                after_expiry,
            )
            .unwrap();
        let renewed = lead.kept.clone().with(Renewed {
            key: fresh_key.kept(),
            certificate: fresh_signed.certificate,
            expires_at: fresh_signed.not_after,
            revocations: lead.kept.revocations.clone(),
            received_at: after_expiry,
        });
        assert!(store::renew(&lead.store, renewed).await.unwrap());

        tokio::time::timeout(Duration::from_secs(10), confirm_done_rx)
            .await
            .expect("confirm_majority must reload renewed identity from store and confirm")
            .unwrap();

        assert!(!restarted.is_unconfirmed());
        assert_eq!(
            restarted.require_confirmed_lead().unwrap(),
            LeadEpoch::new(1)
        );
        owner.cancel();
        owner.stop().await;
    });
}
