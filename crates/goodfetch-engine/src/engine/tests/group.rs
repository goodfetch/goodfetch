use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::time::Duration;

use goodfetch_protocol::catalog::{
    Operation, OperationClass, OperationKind, Product, Reach, Stability, schema_of,
};
use goodfetch_protocol::connection::{Form, Surface};
use goodfetch_protocol::daemon::DaemonEndpoint;
use goodfetch_protocol::group::MemberRoute;
use goodfetch_protocol::jsonrpc::RequestId;
use goodfetch_protocol::point_in_time;
use goodfetch_protocol::run::{RunId, RunOwner};
use goodfetch_test_support::TestEnv;
use serde_json::{Value, json};

use super::daemon::{cli_hello, daemon, opened as daemon_opened, the_pick};
use super::run::call;
use super::{Client, attached_on, dependencies, engine_with, opened, owed, request, version};
use crate::call_error::CallError;
use crate::composition::{
    CallContext, Composition, Contribution, DaemonSide, GroupHostHandles, GroupMembershipContext,
    GroupMembershipHook, Handler,
};
use crate::daemon::DaemonEnd;
use crate::engine::{Dependencies, Engine, StartedEngine};
use crate::engine_context::{
    ForwardedCall, GroupPeer, GroupRouter, LocalDispatcher, PeerLinkControl,
};
use crate::product::{Channel, Identity};
use crate::settings::Resolved;
use crate::sync::{AtomicBool, Mutex};
use crate::tasks::{BlockingPolicy, TaskOwner};
use crate::transport::{self, Network};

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
    observed_peers: Mutex<Vec<Weak<dyn GroupPeer>>>,
    prepared_resumes: Mutex<Vec<(RunId, crate::ResumePurpose)>>,
    fail_prepare_resume_for: Mutex<Option<RunId>>,
}

impl HookLog {
    fn clear(&self) {
        self.events.lock().clear();
        self.runtime_peer_present.lock().clear();
        *self.last_peer.lock() = None;
        self.observed_peers.lock().clear();
        self.prepared_resumes.lock().clear();
    }
}

struct RecordingMembershipHook(Arc<HookLog>);

impl GroupMembershipHook for RecordingMembershipHook {
    fn prepare_resume(
        &self,
        run_id: &RunId,
        _settings: &Resolved,
        purpose: crate::ResumePurpose,
    ) -> Pin<Box<dyn Future<Output = Result<(), CallError>> + Send>> {
        self.0
            .prepared_resumes
            .lock()
            .push((run_id.clone(), purpose));
        let should_fail = self
            .0
            .fail_prepare_resume_for
            .lock()
            .as_ref()
            .is_some_and(|target| target == run_id);
        Box::pin(async move {
            if should_fail {
                Err(CallError::new(
                    &goodfetch_protocol::run::RUN_BUSY,
                    "simulated startup resume preparation failure",
                    &(),
                ))
            } else {
                Ok(())
            }
        })
    }

    fn bind_host(&self, host: GroupHostHandles) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        self.0.events.lock().push("bind_host");
        self.0
            .runtime_peer_present
            .lock()
            .push(host.peer.as_ref().and_then(Weak::upgrade).is_some());
        if let Some(peer) = host.peer {
            self.0.observed_peers.lock().push(Weak::clone(&peer));
            *self.0.last_peer.lock() = Some(peer);
        }
        Box::pin(async {})
    }

    fn unbind_host(&self) {
        self.0.events.lock().push("unbind_host");
        *self.0.last_peer.lock() = None;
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
            if log_during.events.lock().contains(&"bind_host") {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(*log_during.events.lock(), vec!["bind_host"]);
        assert_eq!(*log_during.runtime_peer_present.lock(), vec![true]);
        drop(client);
    });

    // After engine shutdown (`clear_runtime_handles`), host binding must be cleared.
    let events = log.events.lock().clone();
    assert!(
        events.contains(&"unbind_host"),
        "expected unbind_host on shutdown: {events:?}"
    );
    drop(engine);
    assert!(
        weak_peer.upgrade().is_none(),
        "GroupPeer must drop cleanly once Engine drops (no reference cycle)"
    );
}

const INSPECT_DAEMON_GROUP: Operation = Operation {
    name: "test.inspect_daemon_group",
    description: "Captures weak references to live Daemon group runtime handles.",
    class: OperationClass::Read,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<Value>,
    result: schema_of::<Value>,
    events: &[],
    cancellable: false,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
};

const CHECK_FORWARDED_DAEMON: Operation = Operation {
    name: "test.check_forwarded_daemon",
    description: "Reports Daemon state observed through RpcLocalDispatcher.",
    ..INSPECT_DAEMON_GROUP
};

struct CapturedRuntimeRefs {
    group_peer: Weak<dyn GroupPeer>,
    group_router: Weak<dyn GroupRouter>,
    peer_link_control: Weak<dyn PeerLinkControl>,
    local_dispatcher: Weak<dyn LocalDispatcher>,
    daemon_side: Option<Weak<dyn DaemonSide>>,
    task_owner: Weak<TaskOwner>,
    in_group_flag: Weak<AtomicBool>,
}

impl CapturedRuntimeRefs {
    fn assert_all_live(&self, phase: &str) {
        assert!(
            self.group_peer.upgrade().is_some(),
            "{phase}: GroupPeer must be live"
        );
        assert!(
            self.group_router.upgrade().is_some(),
            "{phase}: GroupRouter must be live"
        );
        assert!(
            self.peer_link_control.upgrade().is_some(),
            "{phase}: PeerLinkControl must be live"
        );
        assert!(
            self.local_dispatcher.upgrade().is_some(),
            "{phase}: LocalDispatcher must be live"
        );
        if let Some(side) = &self.daemon_side {
            assert!(side.upgrade().is_some(), "{phase}: DaemonSide must be live");
        }
        assert!(
            self.task_owner.upgrade().is_some(),
            "{phase}: TaskOwner must be live"
        );
        assert!(
            self.in_group_flag.upgrade().is_some(),
            "{phase}: EngineContext::Held must be live"
        );
    }

    fn assert_all_dropped(&self, phase: &str) {
        assert!(
            self.group_peer.upgrade().is_none(),
            "{phase}: GroupPeer leaked past shutdown"
        );
        assert!(
            self.group_router.upgrade().is_none(),
            "{phase}: GroupRouter leaked past shutdown"
        );
        assert!(
            self.peer_link_control.upgrade().is_none(),
            "{phase}: PeerLinkControl leaked past shutdown"
        );
        assert!(
            self.local_dispatcher.upgrade().is_none(),
            "{phase}: LocalDispatcher leaked past shutdown"
        );
        if let Some(side) = &self.daemon_side {
            assert!(
                side.upgrade().is_none(),
                "{phase}: DaemonSide leaked past shutdown"
            );
        }
        assert!(
            self.task_owner.upgrade().is_none(),
            "{phase}: TaskOwner leaked past shutdown"
        );
        assert!(
            self.in_group_flag.upgrade().is_none(),
            "{phase}: EngineContext::Held leaked past shutdown"
        );
    }
}

fn daemon_group_engine(
    hook_log: Arc<HookLog>,
    captured: &Arc<Mutex<Option<CapturedRuntimeRefs>>>,
) -> Engine {
    let hook = Arc::new(RecordingMembershipHook(hook_log));
    let inspect_capture = Arc::clone(captured);
    let contribution = Contribution::new("daemon-group-cycle-test")
        .with_group_membership_hook(hook)
        .with_handler(Handler::new(
            &CHECK_FORWARDED_DAEMON,
            |_: Value, context: CallContext| async move {
                Ok::<Value, CallError>(json!({
                    "is_daemon": context.is_daemon(),
                    "has_live_view": context.engine().has_live_view(),
                }))
            },
        ))
        .with_handler(Handler::new(
            &INSPECT_DAEMON_GROUP,
            move |params: Value, context: CallContext| {
                let inspect_capture = Arc::clone(&inspect_capture);
                async move {
                    let engine = context.engine();
                    let group_peer = engine.group_peer().expect("GroupPeer wired");
                    let group_router = engine.group_router().expect("GroupRouter wired");
                    let peer_link_control =
                        engine.peer_link_control().expect("PeerLinkControl wired");
                    let local_dispatcher =
                        engine.local_dispatcher().expect("LocalDispatcher wired");
                    let daemon_side = context.daemon().expect("DaemonSide wired");

                    let forwarded = if params
                        .get("exercise_forward")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        let bytes = local_dispatcher
                            .dispatch(ForwardedCall {
                                id: RequestId::Number(900),
                                method: CHECK_FORWARDED_DAEMON.name.to_owned(),
                                params_raw: Some("{}".to_owned()),
                                surface: Surface::Cli,
                                form: Form::Cli,
                                behind_gateway: false,
                                answers_as_a_person: false,
                                acting_for_model: false,
                            })
                            .await;
                        let reply: Value = serde_json::from_slice(&bytes).unwrap();
                        Some(reply["result"].clone())
                    } else {
                        None
                    };

                    let refs = CapturedRuntimeRefs {
                        group_peer: Arc::downgrade(&group_peer),
                        group_router: Arc::downgrade(&group_router),
                        peer_link_control: Arc::downgrade(&peer_link_control),
                        local_dispatcher: Arc::downgrade(&local_dispatcher),
                        daemon_side: Some(Arc::downgrade(daemon_side)),
                        task_owner: Arc::downgrade(engine.owner()),
                        in_group_flag: Arc::downgrade(&engine.in_group_flag()),
                    };
                    refs.assert_all_live("during RPC");
                    *inspect_capture.lock() = Some(refs);

                    Ok::<Value, CallError>(json!({
                        "is_daemon": context.is_daemon(),
                        "has_live_view": engine.has_live_view(),
                        "has_daemon_live_view": context.daemon_live_view().is_some(),
                        "in_group": engine.in_group(),
                        "has_group_router": engine.has_group_router(),
                        "forwarded": forwarded,
                    }))
                }
            },
        ));
    let identity = Identity {
        product: Product::Collie,
        product_version: version(),
        channel: Channel::CratesIo,
    };
    let composition = Composition::default()
        .with(crate::info::contribution())
        .with(crate::group::contribution())
        .with(contribution);
    Engine::new(identity, &composition).unwrap()
}

fn assert_hook_peers_dropped(log: &HookLog, phase: &str) {
    let peers = log.observed_peers.lock().clone();
    assert!(
        !peers.is_empty(),
        "{phase}: GroupMembershipHook must have observed a GroupPeer"
    );
    for peer in peers {
        assert!(
            peer.upgrade().is_none(),
            "{phase}: GroupMembershipHook peer leaked past shutdown"
        );
    }
}

/// Proves that Daemon startup sets `has_live_view` before `group::resume` and
/// that `clear_runtime_handles` + `DaemonDispatchSlot::clear` break every
/// strong reference cycle across `EngineContext`, `Runs`, `Events`, `Daemon`,
/// `Peering`, `LocalDispatcher`, and `GroupMembershipHook` on shutdown
/// (spec `#5195`, ticket `#5201` AC 1 & AC 3).
#[test]
fn daemon_group_shutdown_breaks_all_runtime_reference_cycles_across_init_and_resume() {
    let env = TestEnv::new();
    let hook_log = Arc::new(HookLog::default());
    let captured = Arc::new(Mutex::new(None));

    // Boot 1: form the Daemon group via `group.init`, inspect live handles,
    // stop cleanly, drop the Boot 1 Engine, and verify every runtime weak
    // reference drops to `None`.
    let boot1_engine = daemon_group_engine(Arc::clone(&hook_log), &captured);
    let (boot1_end, boot1_info) = daemon(&boot1_engine, &env, the_pick(), |dialer| async move {
        let mut client = daemon_opened(&dialer, cli_hello()).await;
        let formed = call(
            &mut client,
            1,
            "group.init",
            json!({ "name": "lead", "peer_address": "127.0.0.1:0" }),
        )
        .await;
        assert!(
            formed.get("result").is_some(),
            "boot 1 group.init: {formed}"
        );
        let inspected = call(&mut client, 2, INSPECT_DAEMON_GROUP.name, json!({})).await;
        assert!(
            inspected.get("result").is_some(),
            "boot 1 inspect: {inspected}"
        );
        let stopped = call(&mut client, 3, "daemon.stop", json!({})).await;
        assert!(stopped.get("result").is_some(), "boot 1 stop: {stopped}");
        inspected["result"].clone()
    });
    assert!(
        matches!(boot1_end, DaemonEnd::Stopped),
        "boot 1 expected Stopped, got {boot1_end:?}"
    );
    assert_eq!(
        boot1_info,
        json!({
            "is_daemon": true,
            "has_live_view": true,
            "has_daemon_live_view": true,
            "in_group": true,
            "has_group_router": true,
            "forwarded": null,
        })
    );
    let boot1_events = hook_log.events.lock().clone();
    assert_eq!(&boot1_events[..2], &["bind_host", "bind_host"]);
    assert!(
        boot1_events.len() >= 3
            && boot1_events[2..]
                .iter()
                .all(|event| *event == "unbind_host"),
        "boot 1 expected unbind_host after bind_host pair: {boot1_events:?}"
    );
    assert_eq!(*hook_log.runtime_peer_present.lock(), vec![false, true]);
    drop(boot1_engine);
    let boot1_refs = captured
        .lock()
        .take()
        .expect("boot 1 captured runtime refs");
    boot1_refs.assert_all_dropped("boot 1 (group.init)");
    assert_hook_peers_dropped(&hook_log, "boot 1 (group.init)");

    // Startup ordering check: `daemon::start_live_view` marks `has_live_view`
    // BEFORE `group::resume` starts peering, and `clear_runtime_handles` drops
    // every strong cycle even when `daemon::serve` never runs.
    hook_log.clear();
    let pre_serve_engine = daemon_group_engine(Arc::clone(&hook_log), &captured);
    let pre_serve_refs = goodfetch_test_support::runtime().block_on(async {
        let deps = Dependencies {
            blocking: BlockingPolicy::Inline,
            ..dependencies(&env)
        };
        let owner = TaskOwner::root(deps.blocking);
        let StartedEngine {
            runs,
            events,
            context,
            local_dispatcher,
            daemon_dispatch,
        } = pre_serve_engine
            .start_runs(
                deps,
                &owner,
                Some(RunOwner::Daemon(DaemonEndpoint::Unix("daemon.sock".into()))),
                None,
            )
            .await;
        assert!(
            !context.has_live_view(),
            "has_live_view must be false before daemon::start_live_view"
        );
        let live_view = crate::daemon::start_live_view(Arc::from([]), &context, &owner, None);
        assert!(
            context.has_live_view(),
            "has_live_view must be true BEFORE group::resume runs"
        );
        crate::group::resume(
            crate::group::PeerHost {
                engine: context.clone(),
                runs: runs.clone(),
                live_view: Some(live_view.driver()),
                local_dispatcher,
            },
            pre_serve_engine.identity().clone(),
        )
        .await;
        let refs = CapturedRuntimeRefs {
            group_peer: Arc::downgrade(&context.group_peer().expect("resumed GroupPeer")),
            group_router: Arc::downgrade(&context.group_router().expect("resumed GroupRouter")),
            peer_link_control: Arc::downgrade(
                &context
                    .peer_link_control()
                    .expect("resumed PeerLinkControl"),
            ),
            local_dispatcher: Arc::downgrade(
                &context.local_dispatcher().expect("wired LocalDispatcher"),
            ),
            daemon_side: None,
            task_owner: Arc::downgrade(context.owner()),
            in_group_flag: Arc::downgrade(&context.in_group_flag()),
        };
        refs.assert_all_live("after group::resume");
        daemon_dispatch.clear();
        context.clear_runtime_handles();
        assert!(!context.has_live_view());
        assert!(!context.has_group_router());
        assert!(context.group_peer().is_none());
        assert!(context.group_router().is_none());
        assert!(context.peer_link_control().is_none());
        assert!(context.local_dispatcher().is_none());
        drop((context, events, live_view));
        runs.stop_all().await;
        drop(runs);
        owner.stop().await;
        refs
    });
    drop(pre_serve_engine);
    pre_serve_refs.assert_all_dropped("pre-serve group::resume");
    assert_hook_peers_dropped(&hook_log, "pre-serve group::resume");

    // Boot 2: full `run_daemon_announcing` resumes the persisted group before
    // `on_ready` and `daemon::serve`, serves a forwarded call through
    // `LocalDispatcher` + `DaemonDispatchSlot`, then stops cleanly.
    hook_log.clear();
    let boot2_engine = daemon_group_engine(Arc::clone(&hook_log), &captured);
    let hook_in_ready = Arc::clone(&hook_log);
    let engine_ref = &boot2_engine;
    let (boot2_end, (ready_events, ready_peer_live, boot2_info)) =
        goodfetch_test_support::runtime().block_on(async {
            let deps = Dependencies {
                blocking: BlockingPolicy::Inline,
                ..dependencies(&env)
            };
            let clock = deps.clock;
            let _subscriber = goodfetch_test_support::subscriber_unless_own(move || clock.wall());
            let (network, dialer) = transport::in_memory();
            let (listener, _) = Network::InMemory(network)
                .listen(std::path::Path::new("daemon.sock"))
                .unwrap();
            let ready_snapshot = Arc::new(Mutex::new((Vec::new(), false)));
            let ready_out = Arc::clone(&ready_snapshot);
            let (ended, info) = tokio::join!(
                engine_ref.run_daemon_announcing(listener, deps, the_pick(), move || {
                    let events = hook_in_ready.events.lock().clone();
                    let peer_live = hook_in_ready
                        .last_peer
                        .lock()
                        .as_ref()
                        .and_then(Weak::upgrade)
                        .is_some();
                    *ready_out.lock() = (events, peer_live);
                    Ok::<(), &'static str>(())
                }),
                async move {
                    let mut client = daemon_opened(&dialer, cli_hello()).await;
                    let inspected = call(
                        &mut client,
                        1,
                        INSPECT_DAEMON_GROUP.name,
                        json!({ "exercise_forward": true }),
                    )
                    .await;
                    assert!(
                        inspected.get("result").is_some(),
                        "boot 2 inspect: {inspected}"
                    );
                    let stopped = call(&mut client, 2, "daemon.stop", json!({})).await;
                    assert!(stopped.get("result").is_some(), "boot 2 stop: {stopped}");
                    inspected["result"].clone()
                }
            );
            let (events, peer_live) = ready_snapshot.lock().clone();
            (ended, (events, peer_live, info))
        });

    assert!(
        matches!(boot2_end, Ok(DaemonEnd::Stopped)),
        "boot 2 expected Ok(DaemonEnd::Stopped), got {boot2_end:?}"
    );
    assert_eq!(
        ready_events,
        vec!["bind_host", "bind_host"],
        "group::resume must bind the group peer before on_ready and daemon::serve"
    );
    assert!(
        ready_peer_live,
        "GroupPeer must already be live when on_ready runs"
    );
    assert_eq!(
        boot2_info,
        json!({
            "is_daemon": true,
            "has_live_view": true,
            "has_daemon_live_view": true,
            "in_group": true,
            "has_group_router": true,
            "forwarded": {
                "is_daemon": true,
                "has_live_view": true,
            },
        })
    );
    let boot2_events = hook_log.events.lock().clone();
    assert_eq!(&boot2_events[..2], &["bind_host", "bind_host"]);
    assert!(
        boot2_events.len() >= 3
            && boot2_events[2..]
                .iter()
                .all(|event| *event == "unbind_host"),
        "boot 2 expected unbind_host after bind_host pair: {boot2_events:?}"
    );
    assert_eq!(*hook_log.runtime_peer_present.lock(), vec![false, true]);
    drop(boot2_engine);
    let boot2_refs = captured
        .lock()
        .take()
        .expect("boot 2 captured runtime refs");
    boot2_refs.assert_all_dropped("boot 2 (group::resume)");
    assert_hook_peers_dropped(&hook_log, "boot 2 (group::resume)");
}

/// Verifies that Daemon startup `Peering::resume_assigned_runs` invokes
/// `GroupMembershipHook::prepare_resume` with `ResumePurpose::Standalone` for
/// each assigned Run it resumes and pauses any Run whose `prepare_resume` hook
/// fails (spec `#5199`, ticket `#5205`).
#[test]
fn startup_resume_assigned_runs_invokes_prepare_resume_standalone_and_pauses_on_failure() {
    use std::collections::BTreeMap;

    use goodfetch_protocol::run::{RunKind, Tags};

    use crate::runs::{EndedBy, Start, Started};

    const START_ASSIGNED_RUN: Operation = Operation {
        name: "test.start_assigned_run",
        description: "Starts a detached test Run under the given run_id.",
        ..INSPECT_DAEMON_GROUP
    };

    let build_engine = |hook_log: Arc<HookLog>| -> Engine {
        let hook = Arc::new(RecordingMembershipHook(hook_log));
        let contribution = Contribution::new("startup-auto-resume-test")
            .with_group_membership_hook(hook)
            .with_handler(Handler::new(
                &START_ASSIGNED_RUN,
                |params: Value, context: CallContext| async move {
                    let id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                    let Started::New(_) = context
                        .runs()
                        .start(Start {
                            run_id: Some(id.clone()),
                            tags: Tags::default(),
                            kind: RunKind::Collie,
                            needs: Product::Collie,
                            inputs: BTreeMap::new(),
                            ended_by: EndedBy::Driver,
                            initialize: None,
                            policy_version: None,
                            weakened: Vec::new(),
                            binding: None,
                            clean_up_digest: None,
                            checkpoint_interval: None,
                            timeout: None,
                            settings: None,
                            detached: true,
                        })
                        .await
                        .unwrap()
                    else {
                        panic!("expected fresh Run for `{id}`");
                    };
                    Ok::<Value, CallError>(json!({ "run_id": id.as_str() }))
                },
            ));
        let identity = Identity {
            product: Product::Collie,
            product_version: version(),
            channel: Channel::Homebrew,
        };
        let composition = Composition::default()
            .with(crate::contribution())
            .with(crate::group::contribution())
            .with(contribution);
        Engine::new(identity, &composition).unwrap()
    };

    let env = TestEnv::new();
    let hook_log = Arc::new(HookLog::default());
    let ok_id = RunId::parse("startup-resume-ok").unwrap();
    let fail_id = RunId::parse("startup-resume-fail").unwrap();

    // Boot 1: form the Daemon group, start two Runs assigned to `lead`, pause
    // both so their run files and Run index rows stay resumable, and stop.
    let boot1 = build_engine(Arc::clone(&hook_log));
    let (boot1_end, ()) = daemon(&boot1, &env, the_pick(), |dialer| {
        let ok_id = ok_id.clone();
        let fail_id = fail_id.clone();
        async move {
            let mut client = daemon_opened(&dialer, cli_hello()).await;
            let formed = call(
                &mut client,
                1,
                "group.init",
                json!({ "name": "lead", "peer_address": "127.0.0.1:0" }),
            )
            .await;
            assert!(formed.get("result").is_some(), "group.init: {formed}");
            let setup_runs = [(2, &ok_id), (3, &fail_id)];
            for (req_id, run_id) in setup_runs {
                let started = call(
                    &mut client,
                    req_id,
                    START_ASSIGNED_RUN.name,
                    json!({ "run_id": run_id.as_str() }),
                )
                .await;
                assert!(started.get("result").is_some(), "start {run_id}: {started}");
                let paused = call(
                    &mut client,
                    req_id + 10,
                    "run.pause",
                    json!({ "run_id": run_id.as_str() }),
                )
                .await;
                assert!(paused.get("result").is_some(), "pause {run_id}: {paused}");
            }
            let stopped = call(&mut client, 20, "daemon.stop", json!({})).await;
            assert!(stopped.get("result").is_some(), "boot 1 stop: {stopped}");
        }
    });
    assert!(matches!(boot1_end, DaemonEnd::Stopped), "{boot1_end:?}");
    drop(boot1);

    // Mark both stopped Runs as still assigned to `lead` in `run-index.sqlite`
    // (as after an abrupt Daemon restart) so `Peering::resume_assigned_runs`
    // picks them up on Boot 2.
    {
        let owner_json = serde_json::to_string(&RunOwner::GroupMember("lead".to_owned())).unwrap();
        let index_path = crate::home::Home::new(env.home().to_owned())
            .per_major(&version())
            .join("run-index.sqlite");
        #[expect(
            clippy::disallowed_methods,
            reason = "test assigns stopped Runs to the Lead Daemon in run-index.sqlite before restart"
        )]
        let conn = rusqlite::Connection::open(&index_path).unwrap();
        conn.execute("UPDATE runs SET owner = ?1", [&owner_json])
            .unwrap();
    }

    // Boot 2: fail `prepare_resume` for `fail_id` while succeeding for `ok_id`.
    hook_log.clear();
    *hook_log.fail_prepare_resume_for.lock() = Some(fail_id.clone());
    let boot2 = build_engine(Arc::clone(&hook_log));
    let (boot2_end, (ok_status, fail_status)) = daemon(&boot2, &env, the_pick(), |dialer| {
        let ok_id = ok_id.clone();
        let fail_id = fail_id.clone();
        async move {
            let mut client = daemon_opened(&dialer, cli_hello()).await;
            let listed = call(&mut client, 1, "run.list", json!({})).await;
            let rows = listed["result"]["runs"]
                .as_array()
                .expect("run.list returns runs array");
            let lifecycle_of = |target: &RunId| -> String {
                rows.iter()
                    .find(|row| row["run_id"] == target.as_str())
                    .and_then(|row| row["lifecycle"].as_str())
                    .unwrap_or_else(|| panic!("missing `{target}` in {listed}"))
                    .to_owned()
            };
            let ok_lifecycle = lifecycle_of(&ok_id);
            let fail_lifecycle = lifecycle_of(&fail_id);
            let stopped = call(&mut client, 2, "daemon.stop", json!({})).await;
            assert!(stopped.get("result").is_some(), "boot 2 stop: {stopped}");
            (ok_lifecycle, fail_lifecycle)
        }
    });
    assert!(matches!(boot2_end, DaemonEnd::Stopped), "{boot2_end:?}");

    let prepared = hook_log.prepared_resumes.lock().clone();
    assert!(
        prepared.contains(&(ok_id, crate::ResumePurpose::Standalone)),
        "expected prepare_resume(Standalone) for ok_id, got {prepared:?}"
    );
    assert!(
        prepared.contains(&(fail_id, crate::ResumePurpose::Standalone)),
        "expected prepare_resume(Standalone) for fail_id, got {prepared:?}"
    );
    assert_eq!(
        ok_status, "running",
        "ok_id must stay running after startup resume"
    );
    assert_eq!(
        fail_status, "stopped",
        "fail_id must be paused when prepare_resume fails on startup"
    );
}
