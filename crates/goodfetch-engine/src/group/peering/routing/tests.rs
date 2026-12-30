//! Loopback multi-member peer-link tests for Client routing, cached group Run
//! index lookups, `run_moved` refresh and retry-once, event stream redirect and
//! forwarding, Live view single-use token redirect and peer relay, headroom
//! reporting, and `_meta` Trace context propagation (ADRs 0055, 0056, 0132,
//! 0140 and 0149, issue 244).

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{DaemonEndpoint, EngineInstance, Form, Surface};
use goodfetch_protocol::events::EventsSubscribeParams;
use goodfetch_protocol::governor::GovernorLevel;
use goodfetch_protocol::group::{
    GROUP_HEADROOM_REPORT, GROUP_MEMBER_UNREACHABLE, LeadEpoch, MemberCapabilities, MemberHeadroom,
    PEER_PROTOCOL_VERSION, PeerHeadroomReportParams, PeerHeadroomReportResult, PlacementRequest,
    RUN_MOVED,
};
use goodfetch_protocol::jsonrpc::RequestId;
use goodfetch_protocol::live_view::{LiveViewEngineMessage, LiveViewScreen, LiveViewTier};
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::run::{
    Lifecycle, Presence, RunAxes, RunId, RunIndexRow, RunKind, RunOwner, Tags,
};
use goodfetch_test_support::TestEnv;
use serde_json::{Value, json};
use tokio::sync::{oneshot, watch};

use super::super::loopback::{
    self, Lead, LoopbackPeerServices, clock_at, identity, now, opened_store,
};
use super::super::{Peering, ask_lead};
use super::{LIVE_VIEW_TOKEN_TTL, LiveViewTokens};
use crate::engine_context::{
    EventsRoute, ForwardedCall, LiveViewRoute, LocalDispatcher, RoutedCall,
};
use crate::events::{Events, EventsOptions};
use crate::group::store;
use crate::live_view::{
    FrameSize, FrameSource, LiveView, SourceFrame, WatchFailure, WatchedSession, WatchedSessions,
    Watching,
};
use crate::run_index::RunIndex;
use crate::sync::{AtomicUsize, Mutex};
use crate::tasks::{BlockingPolicy, TaskOwner};
use crate::transport::listen_peer;

#[derive(Clone)]
enum StartReply {
    Default,
    Result(Value),
    Error(Value),
}

/// Local dispatcher used in loopback routing tests: captures every dispatched
/// call (including raw params & parsed W3C `_meta` traceparent) and returns a
/// deterministic JSON-RPC reply bearing the caller's `RequestId`.
struct RecordingDispatcher {
    member: String,
    calls: AtomicUsize,
    seen_traceparents: Mutex<Vec<Option<String>>>,
    start_reply: StartReply,
}

impl RecordingDispatcher {
    fn new(member: &str) -> Arc<Self> {
        Self::with_start_reply(member, StartReply::Default)
    }

    fn with_start_result(member: &str, result: Value) -> Arc<Self> {
        Self::with_start_reply(member, StartReply::Result(result))
    }

    fn with_start_error(member: &str, error: Value) -> Arc<Self> {
        Self::with_start_reply(member, StartReply::Error(error))
    }

    fn with_start_reply(member: &str, start_reply: StartReply) -> Arc<Self> {
        Arc::new(Self {
            member: member.to_owned(),
            calls: AtomicUsize::new(0),
            seen_traceparents: Mutex::new(Vec::new()),
            start_reply,
        })
    }

    fn count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn traceparents(&self) -> Vec<Option<String>> {
        self.seen_traceparents.lock().clone()
    }
}

impl LocalDispatcher for RecordingDispatcher {
    fn dispatch(&self, call: ForwardedCall) -> Pin<Box<dyn Future<Output = Vec<u8>> + Send>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let traceparent = call
            .params_raw
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .and_then(|v| {
                v.get("_meta")
                    .and_then(|m| m.get("traceparent"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
        self.seen_traceparents.lock().push(traceparent);
        let member = self.member.clone();
        let start_reply = self.start_reply.clone();
        Box::pin(async move {
            let payload = match (call.method.as_str(), start_reply) {
                ("run.start", StartReply::Result(result)) => json!({
                    "jsonrpc": "2.0",
                    "id": call.id,
                    "result": result,
                }),
                ("run.start", StartReply::Error(error)) => json!({
                    "jsonrpc": "2.0",
                    "id": call.id,
                    "error": error,
                }),
                _ => json!({
                    "jsonrpc": "2.0",
                    "id": call.id,
                    "result": {
                        "served_by": member,
                        "method": call.method,
                    }
                }),
            };
            let mut out = serde_json::to_vec(&payload).unwrap();
            out.push(b'\n');
            out
        })
    }
}

struct StubSource {
    sent_first: bool,
}

impl StubSource {
    fn new() -> Self {
        Self { sent_first: false }
    }
}

impl FrameSource for StubSource {
    fn tier(&self) -> LiveViewTier {
        LiveViewTier::Screencast
    }

    fn start<'a>(
        &'a mut self,
        _page: &'a PageId,
        _size: FrameSize,
    ) -> Watching<'a, Result<(), WatchFailure>> {
        Box::pin(async { Ok(()) })
    }

    fn next(&mut self) -> Watching<'_, Result<SourceFrame, WatchFailure>> {
        if self.sent_first {
            Box::pin(std::future::pending())
        } else {
            self.sent_first = true;
            Box::pin(async {
                Ok(SourceFrame {
                    width: 800.0,
                    height: 600.0,
                    data: "AAAA".to_owned(),
                })
            })
        }
    }

    fn stop(&mut self) -> Watching<'_, ()> {
        Box::pin(async {})
    }
}

struct StubSessions {
    sessions: Mutex<BTreeMap<SessionId, watch::Sender<Vec<PageId>>>>,
}

impl StubSessions {
    fn with(session: SessionId) -> Arc<Self> {
        let (tx, _rx) = watch::channel(vec![PageId("p1".to_owned())]);
        let mut map = BTreeMap::new();
        map.insert(session, tx);
        Arc::new(Self {
            sessions: Mutex::new(map),
        })
    }
}

impl WatchedSessions for StubSessions {
    fn watch(&self, session: &SessionId) -> Option<WatchedSession> {
        let guard = self.sessions.lock();
        let tx = guard.get(session)?;
        let (_, pause) = watch::channel(None);
        Some(WatchedSession {
            tabs: tx.subscribe(),
            sources: vec![Box::new(StubSource::new())],
            pause,
            pause_responder: None,
            input_dispatcher: None,
            control_timings: None,
            run_id: None,
        })
    }
}

struct PeerNode {
    peering: Arc<Peering>,
    peer_address: String,
    _owner: TaskOwner,
    _env: TestEnv,
}

async fn spawn_member(
    lead: &Lead,
    name: &str,
    clock: crate::clock::Clock,
    services: LoopbackPeerServices,
) -> PeerNode {
    let env = TestEnv::new();
    let store = opened_store(&env);
    let listener = listen_peer("127.0.0.1:0").await.unwrap();
    let peer_address = listener.local_address().unwrap().to_string();
    let (mut kept, cert) = lead.member(name, now() + Duration::from_hours(12));
    kept.peer_address = peer_address.clone();
    lead.admit_at(name, &peer_address, cert).await;
    assert!(
        store::joined(&store, kept.clone(), LeadEpoch::new(1))
            .await
            .unwrap()
    );
    let peering = Arc::new(
        Peering::new(
            identity(),
            store,
            &kept,
            LeadEpoch::new(1),
            Vec::new(),
            clock,
            services,
        )
        .unwrap(),
    );
    peering.set_self_peer(Arc::downgrade(&peering));
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    owner.spawn(Arc::clone(&peering).serve(listener, owner.part("peer link")));
    PeerNode {
        peering,
        peer_address,
        _owner: owner,
        _env: env,
    }
}

fn index_row(run_id: &str, owner: &str) -> RunIndexRow {
    RunIndexRow {
        run_id: RunId::parse(run_id).unwrap(),
        location: format!("/tmp/{run_id}"),
        kind: RunKind::Collie,
        needs: Product::Collie,
        tags: Tags::default(),
        lifecycle: Lifecycle::Running,
        verdict: None,
        completeness: None,
        started_at: now(),
        ended_at: None,
        owner: Some(RunOwner::GroupMember(owner.to_owned())),
        presence: Presence::Present,
        progress_message: None,
        stop_reason: None,
        replayed: false,
        run_instance: None,
    }
}

async fn lead_with_index(clock: crate::clock::Clock) -> (Lead, RunIndex, Arc<TaskOwner>, TestEnv) {
    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let run_index = RunIndex::of(
        env.home().join("run-index.sqlite"),
        &identity().product_version,
        None,
        Arc::clone(&owner),
    );
    let services = LoopbackPeerServices {
        run_index: Some(run_index.clone()),
        owner: Some(Arc::clone(&owner)),
        ..LoopbackPeerServices::default()
    };
    let lead =
        loopback::lead_with_services(clock, now() + Duration::from_hours(12), services).await;
    (lead, run_index, owner, env)
}

/// A unary call on a Run another Group member owns is forwarded over mTLS
/// after a cached group Run index lookup, preserving `_meta` Trace context,
/// and when the Run moves, the former owner answers `run_moved` so the
/// receiving Group member refreshes its cache and retries once.
///
/// Covers: `story:3-109`, `story:3-110`
fn sample_progress_call(run_id: &RunId, traceparent: &str) -> ForwardedCall {
    let raw_params = json!({
        "run_id": run_id.as_str(),
        "_meta": {
            "traceparent": traceparent,
            "tracestate": "vendor=1"
        }
    })
    .to_string();
    ForwardedCall {
        id: RequestId::Number(42),
        method: "run.progress".to_owned(),
        params_raw: Some(raw_params),
        surface: Surface::Rust,
        form: Form::Catalog,
        behind_gateway: false,
        answers_as_a_person: false,
        acting_for_model: false,
    }
}

#[test]
fn unary_call_forwards_with_trace_context_and_retries_once_after_run_moved() {
    goodfetch_test_support::real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let (lead, lead_index, lead_owner, _lead_index_env) = lead_with_index(clock).await;

        let disp_b = RecordingDispatcher::new("member-b");
        let disp_c = RecordingDispatcher::new("member-c");

        let member_a =
            spawn_member(&lead, "member-a", clock, LoopbackPeerServices::default()).await;
        let member_b = spawn_member(
            &lead,
            "member-b",
            clock,
            LoopbackPeerServices {
                local_dispatcher: Some(Arc::clone(&disp_b) as Arc<dyn LocalDispatcher>),
                ..LoopbackPeerServices::default()
            },
        )
        .await;
        let member_c = spawn_member(
            &lead,
            "member-c",
            clock,
            LoopbackPeerServices {
                local_dispatcher: Some(Arc::clone(&disp_c) as Arc<dyn LocalDispatcher>),
                ..LoopbackPeerServices::default()
            },
        )
        .await;

        let run_id = RunId::parse("run-routed-1").unwrap();
        lead_index
            .write(index_row(run_id.as_str(), "member-b"))
            .await
            .unwrap();

        let traceparent = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa09c902b7-01";
        let call = sample_progress_call(&run_id, traceparent);

        let RoutedCall::Forwarded(bytes) = member_a
            .peering
            .route_unary_call(call.clone(), Some(run_id.clone()), None)
            .await
            .unwrap()
        else {
            panic!("expected forwarded response from member-b");
        };
        let reply: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(reply["id"], 42);
        assert_eq!(reply["result"]["served_by"], "member-b");
        assert_eq!(disp_b.count(), 1);
        assert_eq!(disp_b.traceparents(), vec![Some(traceparent.to_owned())]);

        member_b
            .peering
            .mark_run_moved(&run_id, Some("member-c".to_owned()), None);
        lead_index
            .write(index_row(run_id.as_str(), "member-c"))
            .await
            .unwrap();

        let RoutedCall::Forwarded(bytes2) = member_a
            .peering
            .route_unary_call(call.clone(), Some(run_id.clone()), None)
            .await
            .unwrap()
        else {
            panic!("expected forwarded response from member-c after retry");
        };
        let reply2: Value = serde_json::from_slice(&bytes2).unwrap();
        assert_eq!(reply2["result"]["served_by"], "member-c");
        assert_eq!(disp_b.count(), 1);
        assert_eq!(disp_c.count(), 1);
        assert_eq!(disp_c.traceparents(), vec![Some(traceparent.to_owned())]);

        member_c.peering.mark_run_moved(&run_id, None, None);
        let err = member_a
            .peering
            .route_unary_call(call, Some(run_id), None)
            .await
            .err()
            .expect("second consecutive run_moved must fail without looping");
        assert_eq!(err.code(), RUN_MOVED.name);

        lead_owner.stop().await;
    });
}

async fn report_member_b_headroom(member_b: &PeerNode, clock: crate::clock::Clock) {
    let kept_b = store::identity(&member_b.peering.store)
        .await
        .unwrap()
        .unwrap()
        .0;
    let report_b = PeerHeadroomReportParams {
        protocol_version: PEER_PROTOCOL_VERSION,
        product: identity().product,
        product_version: identity().product_version,
        lead_epoch: LeadEpoch::new(1),
        member: "member-b".to_owned(),
        headroom: MemberHeadroom {
            http_available: 16,
            browser_available: 8,
            model_available: 4,
            level: GovernorLevel::Normal,
            ready: true,
        },
        capabilities: MemberCapabilities {
            browsers: vec!["chrome".to_owned()],
            plugins: vec!["alpha".to_owned()],
            local_addresses: vec!["203.0.113.1".to_owned()],
            local_model_servers: vec!["ollama".to_owned()],
            session_sources: Vec::new(),
            advertise_url: Some("https://member-b.example.test".to_owned()),
            product_version: identity().product_version,
        },
    };
    let timeout = crate::waits::Waits::catalog_defaults().peer_opening_timeout;
    let _: PeerHeadroomReportResult =
        ask_lead(&kept_b, clock, timeout, GROUP_HEADROOM_REPORT, &report_b)
            .await
            .unwrap();
}

async fn assert_live_view_redirect_and_relay(
    member_a: &PeerNode,
    member_b: &PeerNode,
    session_redirect: &SessionId,
    session_relay: &SessionId,
    clock: crate::clock::Clock,
) {
    let lv_route_b = member_a
        .peering
        .route_live_view_for(session_redirect)
        .await
        .unwrap();
    let LiveViewRoute::Redirect {
        url,
        token,
        owner: lv_owner,
    } = lv_route_b
    else {
        panic!("expected LiveViewRoute::Redirect for member-b");
    };
    assert_eq!(url, "https://member-b.example.test");
    assert_eq!(lv_owner, "member-b");
    assert!(member_b.peering.live_view_tokens.consume(
        session_redirect,
        token.expose(),
        clock.wall()
    ));
    assert!(!member_b.peering.live_view_tokens.consume(
        session_redirect,
        token.expose(),
        clock.wall()
    ));

    let lv_route_c = member_a
        .peering
        .route_live_view_for(session_relay)
        .await
        .unwrap();
    let LiveViewRoute::Relay {
        owner: relay_owner,
        peer_address: relay_addr,
    } = lv_route_c
    else {
        panic!("expected LiveViewRoute::Relay for member-c");
    };
    let mut relay = member_a
        .peering
        .open_live_view_relay_stream(
            relay_owner,
            relay_addr,
            session_relay.clone(),
            LiveViewScreen {
                width: 800,
                height: 600,
                device_pixel_ratio: 1.0,
            },
        )
        .await
        .unwrap();
    let first_msg = relay
        .from_owner
        .recv()
        .await
        .expect("relayed Opened arrives");
    let parsed: LiveViewEngineMessage = serde_json::from_str(&first_msg).unwrap();
    assert!(matches!(
        parsed,
        LiveViewEngineMessage::Opened { ref session, .. } if session == session_relay
    ));
}

async fn assert_peer_placement_and_zero_encode(
    member_a: &PeerNode,
    member_c: &PeerNode,
    clock: crate::clock::Clock,
    events_work: &CountedWork,
) {
    let kept_c = store::identity(&member_c.peering.store)
        .await
        .unwrap()
        .unwrap()
        .0;
    let report_c = PeerHeadroomReportParams {
        protocol_version: PEER_PROTOCOL_VERSION,
        product: identity().product,
        product_version: identity().product_version,
        lead_epoch: LeadEpoch::new(1),
        member: "member-c".to_owned(),
        headroom: MemberHeadroom {
            http_available: 2,
            browser_available: 1,
            model_available: 1,
            level: GovernorLevel::Pressure,
            ready: true,
        },
        capabilities: MemberCapabilities {
            browsers: vec!["chromium".to_owned()],
            product_version: identity().product_version,
            ..MemberCapabilities::default()
        },
    };
    let timeout = crate::waits::Waits::catalog_defaults().peer_opening_timeout;
    let _: PeerHeadroomReportResult =
        ask_lead(&kept_c, clock, timeout, GROUP_HEADROOM_REPORT, &report_c)
            .await
            .unwrap();
    let placed = member_a
        .peering
        .place_run(&PlacementRequest {
            receiving_member: "member-a".to_owned(),
            required_browsers: vec!["chrome".to_owned()],
            required_plugins: vec!["alpha".to_owned()],
            required_local_addresses: vec!["203.0.113.1".to_owned()],
            required_local_model_servers: vec!["ollama".to_owned()],
            ..PlacementRequest::default()
        })
        .await
        .unwrap();
    assert_eq!(placed.member, "member-b");

    // E1: publishing two events on member-c (one during a Human pause and one
    // after) and forwarding them over peer links to member-a (non-model + model
    // streams) must count exactly 2 MessageEncodes on the origin (one per
    // published event, zero extra payload re-encodes on the forward path).
    assert_eq!(events_work.read(Row::MessageEncodes), 2);
}

async fn assert_events_redirect_and_forward(
    member_a: &PeerNode,
    member_c: &PeerNode,
    events_c: &Events,
    run_redirect: &RunId,
    run_fwd: &RunId,
) {
    let route_ev_b = member_a
        .peering
        .route_events_for(run_redirect)
        .await
        .unwrap();
    assert!(matches!(
        route_ev_b,
        EventsRoute::Redirect { ref url, ref owner }
        if url == "https://member-b.example.test" && owner == "member-b"
    ));

    let EventsRoute::Forward {
        owner: ev_owner,
        peer_address: ev_addr,
    } = member_a.peering.route_events_for(run_fwd).await.unwrap()
    else {
        panic!("expected EventsRoute::Forward for member-c");
    };
    assert_eq!(ev_owner, "member-c");
    assert_eq!(ev_addr, member_c.peer_address);

    let mut forwarded_rx = member_a
        .peering
        .forward_events_stream(
            ev_owner.clone(),
            ev_addr.clone(),
            EventsSubscribeParams {
                after: None,
                system_info: false,
                run_id: Some(run_fwd.clone()),
            },
            false,
        )
        .await
        .unwrap();
    let mut model_rx = member_a
        .peering
        .forward_events_stream(
            ev_owner,
            ev_addr,
            EventsSubscribeParams {
                after: None,
                system_info: false,
                run_id: Some(run_fwd.clone()),
            },
            true,
        )
        .await
        .unwrap();
    // Hold the Run's scope for a Human pause on the owning peer: the non-model
    // forwarded stream still receives the event while the model stream withholds
    // it (ADR 0092).
    let hold = events_c.hold_scope_from_models(run_fwd.as_str());
    events_c
        .publish_axes(RunAxes {
            run_id: run_fwd.clone(),
            lifecycle: Lifecycle::Running,
            verdict: None,
            completeness: None,
        })
        .await;
    let batch = forwarded_rx
        .recv()
        .await
        .expect("forwarded event batch arrives");
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].event, "run.axes_changed");
    assert_eq!(hold.finish(), 1);
    // After the Human pause ends, the model forwarded stream receives new events
    // (and did not receive the held one).
    events_c
        .publish_axes(RunAxes {
            run_id: run_fwd.clone(),
            lifecycle: Lifecycle::Finished,
            verdict: None,
            completeness: None,
        })
        .await;
    let after_program = forwarded_rx
        .recv()
        .await
        .expect("post-pause event arrives for non-model stream");
    assert_eq!(after_program.len(), 1);
    let after_model = model_rx
        .recv()
        .await
        .expect("post-pause event arrives for model stream");
    assert_eq!(after_model.len(), 1);
    assert!(
        after_model[0].data.get().contains("finished"),
        "model forwarded stream should only receive the post-pause event, got {}",
        after_model[0].data.get()
    );
}

/// Group members report headroom & `advertise_url` to Lead; event streams and
/// Live view streams redirect when `advertise_url` is set (with a single-use
/// Live view token verified in the owner's memory) and forward/relay over the
/// peer link when `advertise_url` is unset.
///
/// Covers: `story:3-109`, `story:3-110`, `setting:daemon.advertise_url`
#[test]
fn events_and_live_view_redirect_when_advertised_and_forward_otherwise() {
    goodfetch_test_support::real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let (lead, lead_index, lead_owner, _lead_index_env) = lead_with_index(clock).await;

        let member_a_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let member_a = spawn_member(
            &lead,
            "member-a",
            clock,
            LoopbackPeerServices {
                owner: Some(Arc::clone(&member_a_owner)),
                ..LoopbackPeerServices::default()
            },
        )
        .await;

        let session_redirect = SessionId("s-redirect".to_owned());
        let lv_owner_b = TaskOwner::root(BlockingPolicy::Inline);
        let lv_b = LiveView::with_settings(
            Arc::from([StubSessions::with(session_redirect.clone()) as Arc<dyn WatchedSessions>]),
            &lv_owner_b,
            clock,
            None,
        );
        let member_b = spawn_member(
            &lead,
            "member-b",
            clock,
            LoopbackPeerServices {
                live_view: Some(lv_b),
                ..LoopbackPeerServices::default()
            },
        )
        .await;

        let session_relay = SessionId("s-relay".to_owned());
        let lv_owner_c = TaskOwner::root(BlockingPolicy::Inline);
        let lv_c = LiveView::with_settings(
            Arc::from([StubSessions::with(session_relay.clone()) as Arc<dyn WatchedSessions>]),
            &lv_owner_c,
            clock,
            None,
        );
        let events_work_c = CountedWork::default();
        let events_owner_c = TaskOwner::root(BlockingPolicy::Inline);
        let events_c = Events::start(
            EventsOptions::default(),
            EngineInstance::new("member-c-inst"),
            &events_owner_c,
            events_work_c.clone(),
        );
        let member_c = spawn_member(
            &lead,
            "member-c",
            clock,
            LoopbackPeerServices {
                events: Some(events_c.clone()),
                live_view: Some(lv_c),
                ..LoopbackPeerServices::default()
            },
        )
        .await;

        report_member_b_headroom(&member_b, clock).await;

        let run_redirect = RunId::parse("run-redirect").unwrap();
        let run_fwd = RunId::parse("run-fwd").unwrap();
        lead_index
            .write(index_row(run_redirect.as_str(), "member-b"))
            .await
            .unwrap();
        lead_index
            .write(index_row(run_fwd.as_str(), "member-c"))
            .await
            .unwrap();

        assert_events_redirect_and_forward(
            &member_a,
            &member_c,
            &events_c,
            &run_redirect,
            &run_fwd,
        )
        .await;
        assert_live_view_redirect_and_relay(
            &member_a,
            &member_b,
            &session_redirect,
            &session_relay,
            clock,
        )
        .await;
        assert_peer_placement_and_zero_encode(&member_a, &member_c, clock, &events_work_c).await;

        events_owner_c.stop().await;
        lv_owner_b.stop().await;
        lv_owner_c.stop().await;
        member_a_owner.stop().await;
        lead_owner.stop().await;
    });
}

/// A Run recorded in Lead's Run index with `RunOwner::Daemon(_)` resolves to
/// Lead's own route on `lookup_run_owner`.
///
/// Covers: `story:3-109`, `story:3-110`
#[test]
fn lead_lookup_routes_lead_owned_daemon_run() {
    goodfetch_test_support::real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let (lead, lead_index, lead_owner, _lead_index_env) = lead_with_index(clock).await;
        let member_a =
            spawn_member(&lead, "member-a", clock, LoopbackPeerServices::default()).await;

        let lead_run = RunId::parse("run-on-lead").unwrap();
        let mut lead_row = index_row(lead_run.as_str(), "lead");
        lead_row.owner = Some(RunOwner::Daemon(DaemonEndpoint::Tcp(
            "127.0.0.1:7600".parse().unwrap(),
        )));
        lead_index.write(lead_row).await.unwrap();

        let looked_up = member_a
            .peering
            .lookup_run_owner(&lead_run, true)
            .await
            .unwrap();
        assert_eq!(
            looked_up.as_ref().map(|r| r.member.as_str()),
            Some("lead"),
            "lookup of a Run owned by Lead's local Daemon must route to `lead`"
        );

        drop(member_a);
        lead_owner.stop().await;
    });
}

/// Once Lead marks a `RunOwner::Daemon(_)` Run as moved, `lookup_run_owner`
/// stops routing it to Lead.
///
/// Covers: `story:3-109`, `story:3-110`
#[test]
fn lead_lookup_returns_none_for_moved_lead_daemon_run() {
    goodfetch_test_support::real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let (lead, lead_index, lead_owner, _lead_index_env) = lead_with_index(clock).await;
        let member_a =
            spawn_member(&lead, "member-a", clock, LoopbackPeerServices::default()).await;

        let lead_run = RunId::parse("run-on-lead-moved").unwrap();
        let mut lead_row = index_row(lead_run.as_str(), "lead");
        lead_row.owner = Some(RunOwner::Daemon(DaemonEndpoint::Tcp(
            "127.0.0.1:7600".parse().unwrap(),
        )));
        lead_index.write(lead_row).await.unwrap();
        lead.peering
            .mark_run_moved(&lead_run, Some("member-b".to_owned()), None);

        let looked_up = member_a
            .peering
            .lookup_run_owner(&lead_run, true)
            .await
            .unwrap();
        assert!(
            looked_up.is_none(),
            "moved Lead Daemon Run must not resolve back to `lead`"
        );

        drop(member_a);
        lead_owner.stop().await;
    });
}

/// Forwarding a newly placed `run.start` with `run_id: None` extracts the
/// engine-generated `result.run_id` and caches its route so an immediate
/// follow-up call forwards to the placed owner before any Run index report.
///
/// Covers: `story:3-109`, `story:3-110`
#[test]
fn placed_run_start_caches_engine_generated_run_id_route() {
    goodfetch_test_support::real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let (lead, _lead_index, lead_owner, _lead_index_env) = lead_with_index(clock).await;

        let generated_run = RunId::parse("run-generated-b").unwrap();
        let disp_b = RecordingDispatcher::with_start_result(
            "member-b",
            json!({ "run_id": generated_run.as_str(), "served_by": "member-b" }),
        );
        let member_a =
            spawn_member(&lead, "member-a", clock, LoopbackPeerServices::default()).await;
        let member_b = spawn_member(
            &lead,
            "member-b",
            clock,
            LoopbackPeerServices {
                local_dispatcher: Some(Arc::clone(&disp_b) as Arc<dyn LocalDispatcher>),
                ..LoopbackPeerServices::default()
            },
        )
        .await;

        let start_call = ForwardedCall {
            id: RequestId::Number(1),
            method: "run.start".to_owned(),
            params_raw: Some(json!({}).to_string()),
            surface: Surface::Cli,
            form: Form::Catalog,
            behind_gateway: false,
            answers_as_a_person: false,
            acting_for_model: false,
        };
        let placement = PlacementRequest {
            receiving_member: "member-a".to_owned(),
            group_member: Some("member-b".to_owned()),
            ..PlacementRequest::default()
        };
        let started = member_a
            .peering
            .route_unary_call(start_call, None, Some(placement))
            .await
            .unwrap();
        assert!(matches!(started, RoutedCall::Forwarded(_)));

        let follow_up = sample_progress_call(
            &generated_run,
            "00-11111111111111111111111111111111-2222222222222222-01",
        );
        let routed = member_a
            .peering
            .route_unary_call(follow_up, Some(generated_run.clone()), None)
            .await
            .unwrap();
        assert!(
            matches!(routed, RoutedCall::Forwarded(_)),
            "follow-up call after placed run.start must forward to placed owner"
        );
        assert_eq!(disp_b.count(), 2);

        drop(member_b);
        drop(member_a);
        lead_owner.stop().await;
    });
}

/// Forwarding a placed `run.start` that answers with a JSON-RPC `error` does
/// not cache a route for the requested Run ID.
///
/// Covers: `story:3-109`, `story:3-110`
#[test]
fn placed_run_start_error_reply_does_not_cache_route() {
    goodfetch_test_support::real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let (lead, _lead_index, lead_owner, _lead_index_env) = lead_with_index(clock).await;

        let disp_b = RecordingDispatcher::with_start_error(
            "member-b",
            json!({ "code": -32000, "message": "limit reached" }),
        );
        let member_a =
            spawn_member(&lead, "member-a", clock, LoopbackPeerServices::default()).await;
        let member_b = spawn_member(
            &lead,
            "member-b",
            clock,
            LoopbackPeerServices {
                local_dispatcher: Some(Arc::clone(&disp_b) as Arc<dyn LocalDispatcher>),
                ..LoopbackPeerServices::default()
            },
        )
        .await;

        let rejected_run = RunId::parse("run-rejected-b").unwrap();
        let start_call = ForwardedCall {
            id: RequestId::Number(1),
            method: "run.start".to_owned(),
            params_raw: Some(json!({ "run_id": rejected_run.as_str() }).to_string()),
            surface: Surface::Cli,
            form: Form::Catalog,
            behind_gateway: false,
            answers_as_a_person: false,
            acting_for_model: false,
        };
        let placement = PlacementRequest {
            receiving_member: "member-a".to_owned(),
            group_member: Some("member-b".to_owned()),
            ..PlacementRequest::default()
        };
        let started = member_a
            .peering
            .route_unary_call(start_call, Some(rejected_run.clone()), Some(placement))
            .await
            .unwrap();
        assert!(matches!(started, RoutedCall::Forwarded(_)));

        let follow_up = sample_progress_call(
            &rejected_run,
            "00-11111111111111111111111111111111-2222222222222222-01",
        );
        let routed = member_a
            .peering
            .route_unary_call(follow_up, Some(rejected_run.clone()), None)
            .await
            .unwrap();
        assert!(
            matches!(routed, RoutedCall::Local),
            "errored placed run.start must not cache a route for the rejected Run ID"
        );
        assert_eq!(disp_b.count(), 1);

        drop(member_b);
        drop(member_a);
        lead_owner.stop().await;
    });
}

/// `[group_member.<name>]` `session.pool.sources` advertises machine-bound
/// source keys in `MemberCapabilities.session_sources` (deduplicated against
/// `session.source`).
///
/// Covers: `story:6-252`, `story:6-254`
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test writes a temporary user configuration file from outside any async worker"
)]
fn read_local_capabilities_advertises_group_member_session_pool_sources() {
    use crate::group::placement::machine_bound_source_key;
    use crate::home::Home;
    use crate::settings::{Settings, SettingsFiles};
    use goodfetch_protocol::settings::session_source::{BrowserName, SessionSource};

    let env = TestEnv::new();
    let home = Home::new(env.home().to_path_buf());
    let id = identity();
    let files = SettingsFiles::of(&home, &id.product_version);
    std::fs::create_dir_all(files.user_configuration().parent().unwrap()).unwrap();
    std::fs::write(
        files.user_configuration(),
        r#"
version = "0.1"

[group_member.member-a.session.source]
kind = "profile_directory"
path = "/srv/profiles/shared"
browser = "chrome"
domains = ["example.com"]

[[group_member.member-a.session.pool.sources]]
kind = "cdp_url"
url = "ws://127.0.0.1:9222/devtools/browser/pool"
domains = ["example.com"]
"#,
    )
    .unwrap();

    goodfetch_test_support::real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let (lead, _lead_index, lead_owner, _lead_index_env) = lead_with_index(clock).await;

        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let settings = Settings::new(files, Product::Foxhound, owner.part("settings"));
        settings.set_group_member(Some("member-a".to_owned()));

        let member_a = spawn_member(
            &lead,
            "member-a",
            clock,
            LoopbackPeerServices {
                settings: Some(settings),
                ..LoopbackPeerServices::default()
            },
        )
        .await;

        let caps = member_a.peering.read_local_capabilities().await;
        let expected_profile = machine_bound_source_key(&SessionSource::ProfileDirectory {
            path: "/srv/profiles/shared".to_owned(),
            browser: BrowserName::Chrome,
            chromium_profile: None,
            domains: vec!["example.com".to_owned()],
        })
        .unwrap();
        let expected_cdp = machine_bound_source_key(&SessionSource::CdpUrl {
            url: "ws://127.0.0.1:9222/devtools/browser/pool".to_owned(),
            headers: None,
            exclusive: None,
            domains: Some(vec!["example.com".to_owned()]),
        })
        .unwrap();
        assert!(
            caps.session_sources.contains(&expected_profile),
            "expected {expected_profile} in {:?}",
            caps.session_sources
        );
        assert!(
            caps.session_sources.contains(&expected_cdp),
            "expected {expected_cdp} in {:?}",
            caps.session_sources
        );

        drop(member_a);
        owner.stop().await;
        lead_owner.stop().await;
    });
}

/// Dialing an unreachable non-Lead Group member across unary routing,
/// `invoke_member_extension`, event-stream forwarding, and Live view peer relay
/// emits `group_member_unreachable` with member-scoped prose rather than
/// `group_lead_unreachable`.
///
/// Covers: `error:group_member_unreachable`
#[test]
fn unreachable_group_member_dials_emit_group_member_unreachable() {
    goodfetch_test_support::real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let (lead, lead_index, lead_owner, _lead_index_env) = lead_with_index(clock).await;

        let member_a_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let member_a = spawn_member(
            &lead,
            "member-a",
            clock,
            LoopbackPeerServices {
                owner: Some(Arc::clone(&member_a_owner)),
                ..LoopbackPeerServices::default()
            },
        )
        .await;

        let listener = listen_peer("127.0.0.1:0").await.unwrap();
        let dead_addr = listener.local_address().unwrap().to_string();
        drop(listener);
        let (_, dead_cert) = lead.member("dead-member", now() + Duration::from_hours(12));
        lead.admit_at("dead-member", &dead_addr, dead_cert).await;

        let run_id = RunId::parse("run-on-dead-member").unwrap();
        lead_index
            .write(index_row(run_id.as_str(), "dead-member"))
            .await
            .unwrap();

        let expected_prefix = format!("No Group member answered at `{dead_addr}`:");
        let assert_member_unreachable = |label: &str, err: crate::call_error::CallError| {
            assert_eq!(
                err.code(),
                GROUP_MEMBER_UNREACHABLE.name,
                "{label}: expected group_member_unreachable, got {err}"
            );
            assert!(err.retryable(), "{label}: error must be retryable");
            assert!(
                err.message().starts_with(&expected_prefix),
                "{label}: expected message starting with `{expected_prefix}`, got `{}`",
                err.message()
            );
        };

        let call = sample_progress_call(
            &run_id,
            "00-11111111111111111111111111111111-2222222222222222-01",
        );
        let err = member_a
            .peering
            .route_unary_call(call, Some(run_id.clone()), None)
            .await
            .err()
            .expect("route_unary_call to unreachable Group member must fail");
        assert_member_unreachable("route_unary_call", err);

        let err = member_a
            .peering
            .invoke_member_extension("dead-member", &dead_addr, "ext.ping".to_owned(), json!({}))
            .await
            .expect_err("invoke_member_extension to unreachable Group member must fail");
        assert_member_unreachable("invoke_member_extension", err);

        let err = member_a
            .peering
            .open_events_peer_stream(
                "dead-member",
                &dead_addr,
                &EventsSubscribeParams {
                    after: None,
                    system_info: false,
                    run_id: Some(run_id),
                },
                false,
            )
            .await
            .expect_err("open_events_peer_stream to unreachable Group member must fail");
        assert_member_unreachable("open_events_peer_stream", err);

        let err = member_a
            .peering
            .open_live_view_relay_stream(
                "dead-member".to_owned(),
                dead_addr.clone(),
                SessionId("s-dead-member".to_owned()),
                LiveViewScreen {
                    width: 800,
                    height: 600,
                    device_pixel_ratio: 1.0,
                },
            )
            .await
            .err()
            .expect("open_live_view_relay_stream to unreachable Group member must fail");
        assert_member_unreachable("open_live_view_relay_stream", err);

        drop(member_a);
        member_a_owner.stop().await;
        lead_owner.stop().await;
    });
}

/// A Live view redirect token is single-use, scoped to the Session it was
/// minted for, and expires after one minute (ADRs 0055 and 0149).
///
/// Covers: story:12-117
#[test]
fn live_view_redirect_token_is_single_use_session_scoped_and_expires_after_one_minute() {
    let tokens = LiveViewTokens::default();
    let t0 = now();
    let session_a = SessionId("run-1.session-1".to_owned());
    let session_b = SessionId("run-1.session-2".to_owned());

    let tok_a = tokens.mint(session_a.clone(), t0).unwrap();
    // Wrong session is refused and does not consume the token.
    assert!(!tokens.consume(&session_b, tok_a.expose(), t0));
    // Valid just before the 60-second expiry, once only.
    let almost_expired = t0 + LIVE_VIEW_TOKEN_TTL - Duration::from_secs(1);
    assert!(tokens.consume(&session_a, tok_a.expose(), almost_expired));
    assert!(!tokens.consume(&session_a, tok_a.expose(), almost_expired));

    // At exactly 60 seconds (and past), an unused token is expired and refused.
    let tok_expiring = tokens.mint(session_a.clone(), t0).unwrap();
    assert!(!tokens.consume(&session_a, tok_expiring.expose(), t0 + LIVE_VIEW_TOKEN_TTL));
    assert!(!tokens.consume(
        &session_a,
        tok_expiring.expose(),
        t0 + LIVE_VIEW_TOKEN_TTL + Duration::from_secs(1),
    ));
}

async fn report_member_headroom(
    member: &PeerNode,
    name: &str,
    advertise_url: Option<&str>,
    clock: crate::clock::Clock,
) {
    let kept = store::identity(&member.peering.store)
        .await
        .unwrap()
        .unwrap()
        .0;
    let report = PeerHeadroomReportParams {
        protocol_version: PEER_PROTOCOL_VERSION,
        product: identity().product,
        product_version: identity().product_version,
        lead_epoch: LeadEpoch::new(1),
        member: name.to_owned(),
        headroom: MemberHeadroom {
            http_available: 16,
            browser_available: 8,
            model_available: 4,
            level: GovernorLevel::Normal,
            ready: true,
        },
        capabilities: MemberCapabilities {
            advertise_url: advertise_url.map(str::to_owned),
            product_version: identity().product_version,
            ..MemberCapabilities::default()
        },
    };
    let timeout = crate::waits::Waits::catalog_defaults().peer_opening_timeout;
    let _: PeerHeadroomReportResult =
        ask_lead(&kept, clock, timeout, GROUP_HEADROOM_REPORT, &report)
            .await
            .unwrap();
}

/// `verify_local_run_ownership` resolves `run_moved.advertise_url` via live
/// Lead Daemon lookup on both Lead and follower Group members, and emits
/// explicit `advertise_url: None` (never stale cached data) when the Lead
/// Daemon confirms the owning Group member lacks `daemon.advertise_url` or
/// left the Daemon group (ADR 0055).
///
/// Covers: `story:3-109`, `story:3-110`
#[test]
fn verify_local_run_ownership_resolves_live_advertise_url_and_clears_stale_when_departed_or_unadvertised()
 {
    goodfetch_test_support::real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let (lead, lead_index, lead_owner, _lead_index_env) = lead_with_index(clock).await;

        let member_a =
            spawn_member(&lead, "member-a", clock, LoopbackPeerServices::default()).await;
        let member_b =
            spawn_member(&lead, "member-b", clock, LoopbackPeerServices::default()).await;
        let member_c =
            spawn_member(&lead, "member-c", clock, LoopbackPeerServices::default()).await;

        report_member_headroom(
            &member_b,
            "member-b",
            Some("https://member-b-live.example.test"),
            clock,
        )
        .await;
        report_member_headroom(&member_c, "member-c", None, clock).await;

        // 1. Live Lead lookup overrides stale MovedRuns advertise_url on both follower and Lead.
        let run_b = RunId::parse("run-moved-live-b").unwrap();
        lead_index
            .write(index_row(run_b.as_str(), "member-b"))
            .await
            .unwrap();
        member_a.peering.mark_run_moved(
            &run_b,
            Some("member-b".to_owned()),
            Some("https://stale-b.example.test".to_owned()),
        );

        let err_follower = member_a
            .peering
            .verify_local_run_ownership(&run_b)
            .await
            .expect_err("follower must answer run_moved");
        assert_eq!(err_follower.code(), RUN_MOVED.name);
        let details = err_follower.details().unwrap();
        assert_eq!(details.get("owner"), Some(&json!("member-b")));
        assert_eq!(
            details.get("advertise_url"),
            Some(&json!("https://member-b-live.example.test"))
        );

        let err_lead = lead
            .peering
            .verify_local_run_ownership(&run_b)
            .await
            .expect_err("lead must answer run_moved for member-b's run");
        assert_eq!(err_lead.code(), RUN_MOVED.name);
        let details = err_lead.details().unwrap();
        assert_eq!(details.get("owner"), Some(&json!("member-b")));
        assert_eq!(
            details.get("advertise_url"),
            Some(&json!("https://member-b-live.example.test"))
        );

        // 2. Owner with no `daemon.advertise_url`: explicit None even with stale cache + MovedRuns.
        let run_c = RunId::parse("run-moved-unadvertised-c").unwrap();
        lead_index
            .write(index_row(run_c.as_str(), "member-c"))
            .await
            .unwrap();
        member_a.peering.mark_run_moved(
            &run_c,
            Some("member-c".to_owned()),
            Some("https://stale-c.example.test".to_owned()),
        );
        member_a.peering.route_cache.insert_run(
            run_c.clone(),
            goodfetch_protocol::group::MemberRoute {
                member: "member-c".to_owned(),
                peer_address: member_c.peer_address.clone(),
                advertise_url: Some("https://cached-stale-c.example.test".to_owned()),
            },
        );

        let err_unadv = member_a
            .peering
            .verify_local_run_ownership(&run_c)
            .await
            .expect_err("follower must answer run_moved");
        assert_eq!(err_unadv.code(), RUN_MOVED.name);
        let details = err_unadv.details().unwrap();
        assert_eq!(details.get("owner"), Some(&json!("member-c")));
        assert_eq!(
            details.get("advertise_url"),
            None,
            "unadvertised owner must emit explicit None rather than stale cached URL: {details:?}"
        );

        let err_lead_unadv = lead
            .peering
            .verify_local_run_ownership(&run_c)
            .await
            .expect_err("lead must answer run_moved");
        assert_eq!(err_lead_unadv.code(), RUN_MOVED.name);
        assert_eq!(err_lead_unadv.details().unwrap().get("advertise_url"), None);

        // 3. Owning Group member left the Daemon group: explicit None even with stale cache + MovedRuns.
        let _ = store::revoke(&lead.peering.store, "member-b".to_owned(), now())
            .await
            .unwrap();
        lead.peering.directory.remove("member-b");
        member_a.peering.route_cache.insert_run(
            run_b.clone(),
            goodfetch_protocol::group::MemberRoute {
                member: "member-b".to_owned(),
                peer_address: member_b.peer_address.clone(),
                advertise_url: Some("https://cached-stale-b.example.test".to_owned()),
            },
        );

        let err_departed = member_a
            .peering
            .verify_local_run_ownership(&run_b)
            .await
            .expect_err("follower must answer run_moved for departed owner");
        assert_eq!(err_departed.code(), RUN_MOVED.name);
        assert_eq!(
            err_departed.details().unwrap().get("advertise_url"),
            None,
            "departed owner must emit explicit None rather than stale URL"
        );

        let err_lead_departed = lead
            .peering
            .verify_local_run_ownership(&run_b)
            .await
            .expect_err("lead must answer run_moved for departed owner");
        assert_eq!(err_lead_departed.code(), RUN_MOVED.name);
        assert_eq!(
            err_lead_departed.details().unwrap().get("owner"),
            Some(&json!("member-b"))
        );
        assert_eq!(
            err_lead_departed.details().unwrap().get("advertise_url"),
            None
        );

        drop((member_a, member_b, member_c));
        lead_owner.stop().await;
    });
}

/// When the Lead Daemon is unreachable, `verify_local_run_ownership` never
/// masks `run_moved` behind `lead_unreachable` and falls back to `route_cache`
/// or `MovedRuns` for `advertise_url` (ADR 0055).
///
/// Covers: `story:3-109`, `story:3-110`
#[test]
fn verify_local_run_ownership_falls_back_to_cache_and_moved_runs_when_lead_unreachable() {
    goodfetch_test_support::real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let (lead, _lead_index, lead_owner, _lead_index_env) = lead_with_index(clock).await;

        let member_a_env = TestEnv::new();
        let member_a_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let member_a_index = RunIndex::of(
            member_a_env.home().join("run-index.sqlite"),
            &identity().product_version,
            None,
            Arc::clone(&member_a_owner),
        );
        let member_a = spawn_member(
            &lead,
            "member-a",
            clock,
            LoopbackPeerServices {
                run_index: Some(member_a_index.clone()),
                owner: Some(Arc::clone(&member_a_owner)),
                ..LoopbackPeerServices::default()
            },
        )
        .await;

        let run_moved = RunId::parse("run-moved-offline-fallback").unwrap();
        member_a.peering.mark_run_moved(
            &run_moved,
            Some("member-b".to_owned()),
            Some("https://moved-fallback.example.test".to_owned()),
        );

        let run_cached = RunId::parse("run-cached-offline-fallback").unwrap();
        member_a_index
            .write(index_row(run_cached.as_str(), "member-b"))
            .await
            .unwrap();
        member_a.peering.route_cache.insert_run(
            run_cached.clone(),
            goodfetch_protocol::group::MemberRoute {
                member: "member-b".to_owned(),
                peer_address: "127.0.0.1:9999".to_owned(),
                advertise_url: Some("https://cached-fallback.example.test".to_owned()),
            },
        );

        // Shut down Lead Daemon so peer lookups fail with `group_lead_unreachable`.
        drop(lead);
        lead_owner.stop().await;

        let err_moved = member_a
            .peering
            .verify_local_run_ownership(&run_moved)
            .await
            .expect_err("must still return run_moved when Lead is unreachable");
        assert_eq!(err_moved.code(), RUN_MOVED.name);
        let details = err_moved.details().unwrap();
        assert_eq!(details.get("owner"), Some(&json!("member-b")));
        assert_eq!(
            details.get("advertise_url"),
            Some(&json!("https://moved-fallback.example.test"))
        );

        let err_cached = member_a
            .peering
            .verify_local_run_ownership(&run_cached)
            .await
            .expect_err("must still return run_moved from run_index when Lead is unreachable");
        assert_eq!(err_cached.code(), RUN_MOVED.name);
        let details = err_cached.details().unwrap();
        assert_eq!(details.get("owner"), Some(&json!("member-b")));
        assert_eq!(
            details.get("advertise_url"),
            Some(&json!("https://cached-fallback.example.test"))
        );

        drop(member_a);
        member_a_owner.stop().await;
    });
}

/// `verify_streaming_run_ownership` returns `run_moved` carrying the live
/// `advertise_url` for remote-owned Runs, explicit `advertise_url: None` when
/// the owner has no `daemon.advertise_url` or leaves the group, `Ok(())` for
/// unknown Runs (letting local execution answer `run_not_found`), and
/// fast-paths locally owned Runs with zero network round trips (ADR 0055).
///
/// Covers: `story:3-109`, `story:3-110`
#[test]
fn verify_streaming_run_ownership_answers_run_moved_for_remote_runs_and_fast_paths_local_runs() {
    goodfetch_test_support::real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let (lead, lead_index, lead_owner, _lead_index_env) = lead_with_index(clock).await;

        let member_a_env = TestEnv::new();
        let member_a_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let member_a_index = RunIndex::of(
            member_a_env.home().join("run-index.sqlite"),
            &identity().product_version,
            None,
            Arc::clone(&member_a_owner),
        );
        let member_a = spawn_member(
            &lead,
            "member-a",
            clock,
            LoopbackPeerServices {
                run_index: Some(member_a_index.clone()),
                owner: Some(Arc::clone(&member_a_owner)),
                ..LoopbackPeerServices::default()
            },
        )
        .await;
        let member_b =
            spawn_member(&lead, "member-b", clock, LoopbackPeerServices::default()).await;
        let member_c =
            spawn_member(&lead, "member-c", clock, LoopbackPeerServices::default()).await;

        report_member_headroom(&member_b, "member-b", Some("ws://127.0.0.1:9443"), clock).await;
        report_member_headroom(&member_c, "member-c", None, clock).await;

        let run_b = RunId::parse("run-stream-on-b").unwrap();
        let run_c = RunId::parse("run-stream-on-c").unwrap();
        let run_local = RunId::parse("run-stream-local-a").unwrap();
        let run_missing = RunId::parse("run-stream-missing").unwrap();
        lead_index
            .write(index_row(run_b.as_str(), "member-b"))
            .await
            .unwrap();
        lead_index
            .write(index_row(run_c.as_str(), "member-c"))
            .await
            .unwrap();
        member_a_index
            .write(index_row(run_local.as_str(), "member-a"))
            .await
            .unwrap();

        // Remote advertised owner: follower and Lead emit run_moved with advertise_url.
        for (label, peering) in [("follower", &member_a.peering), ("lead", &lead.peering)] {
            let err = peering
                .verify_streaming_run_ownership(&run_b)
                .await
                .expect_err("remote streaming run must answer run_moved");
            assert_eq!(err.code(), RUN_MOVED.name, "{label}");
            let details = err.details().unwrap();
            assert_eq!(details.get("owner"), Some(&json!("member-b")), "{label}");
            assert_eq!(
                details.get("advertise_url"),
                Some(&json!("ws://127.0.0.1:9443")),
                "{label}"
            );
        }

        // Remote owner without advertise_url: run_moved with advertise_url: None.
        for (label, peering) in [("follower", &member_a.peering), ("lead", &lead.peering)] {
            let err = peering
                .verify_streaming_run_ownership(&run_c)
                .await
                .expect_err("unadvertised remote streaming run must answer run_moved");
            assert_eq!(err.code(), RUN_MOVED.name, "{label}");
            let details = err.details().unwrap();
            assert_eq!(details.get("owner"), Some(&json!("member-c")), "{label}");
            assert_eq!(details.get("advertise_url"), None, "{label}");
        }

        // Unknown Run passes ownership check so local execution returns run_not_found.
        assert!(
            member_a
                .peering
                .verify_streaming_run_ownership(&run_missing)
                .await
                .is_ok()
        );
        assert!(
            lead.peering
                .verify_streaming_run_ownership(&run_missing)
                .await
                .is_ok()
        );

        // Departed owner: both follower (with cached route) and Lead emit run_moved with advertise_url: None.
        let _ = store::revoke(&lead.peering.store, "member-b".to_owned(), now())
            .await
            .unwrap();
        lead.peering.directory.remove("member-b");
        for (label, peering) in [("follower", &member_a.peering), ("lead", &lead.peering)] {
            let err = peering
                .verify_streaming_run_ownership(&run_b)
                .await
                .expect_err("departed owner must still answer run_moved, not run_not_found");
            assert_eq!(err.code(), RUN_MOVED.name, "{label}");
            assert_eq!(err.details().unwrap().get("advertise_url"), None, "{label}");
        }

        // Locally owned Run fast-paths with zero network round trips even when Lead is down.
        drop((lead, member_b, member_c));
        lead_owner.stop().await;
        assert!(
            member_a
                .peering
                .verify_streaming_run_ownership(&run_local)
                .await
                .is_ok(),
            "locally owned Run must pass with zero Lead round trips"
        );

        drop(member_a);
        member_a_owner.stop().await;
    });
}

/// Reporting headroom with a new or changed `daemon.advertise_url` refreshes
/// already-cached `RouteCache` entries so `route_events_for` switches from
/// `Forward` to `Redirect`, and `on_member_removed` invalidates cached Run and
/// Session routes for that member (ADR 0055).
///
/// Covers: `story:3-106`, `story:3-109`
#[test]
fn headroom_report_refreshes_cached_advertise_url_and_member_removal_invalidates_route_cache() {
    goodfetch_test_support::real_time_runtime().block_on(async {
        let clock = clock_at(now());
        let (lead, lead_index, lead_owner, _lead_index_env) = lead_with_index(clock).await;
        let member_b =
            spawn_member(&lead, "member-b", clock, LoopbackPeerServices::default()).await;

        let run_id = RunId::parse("run-stale-adv-cache").unwrap();
        let session_id = SessionId(format!("{run_id}.session-1"));
        lead_index
            .write(index_row(run_id.as_str(), "member-b"))
            .await
            .unwrap();

        // Simulate a Run placed on `member-b` before its first headroom report
        // delivered `daemon.advertise_url`.
        let pre_heartbeat = goodfetch_protocol::group::MemberRoute {
            member: "member-b".to_owned(),
            peer_address: member_b.peer_address.clone(),
            advertise_url: None,
        };
        lead.peering
            .route_cache
            .insert_run(run_id.clone(), pre_heartbeat.clone());
        lead.peering
            .route_cache
            .insert_session(session_id.clone(), pre_heartbeat);

        assert!(
            matches!(
                lead.peering.route_events_for(&run_id).await.unwrap(),
                EventsRoute::Forward { ref owner, .. } if owner == "member-b"
            ),
            "before headroom report, unadvertised owner forwards over peer link"
        );

        report_member_headroom(&member_b, "member-b", Some("ws://127.0.0.1:9455"), clock).await;

        assert!(
            matches!(
                lead.peering.route_events_for(&run_id).await.unwrap(),
                EventsRoute::Redirect { ref url, ref owner }
                    if url == "ws://127.0.0.1:9455" && owner == "member-b"
            ),
            "headroom report must refresh cached advertise_url so route_events_for redirects"
        );

        lead.peering.on_member_removed("member-b");
        assert!(
            lead.peering.route_cache.get_run(&run_id).is_none(),
            "on_member_removed must invalidate cached Run routes for the removed member"
        );
        assert!(
            lead.peering.route_cache.get_session(&session_id).is_none(),
            "on_member_removed must invalidate cached Session routes for the removed member"
        );

        drop((lead, member_b));
        lead_owner.stop().await;
    });
}

async fn assert_live_view_redirect_retry_once(
    member_a: &PeerNode,
    member_b: &PeerNode,
    member_c: &PeerNode,
    lead_index: &crate::run_index::RunIndex,
    run_redirect: &RunId,
    session_redirect: &SessionId,
    clock: crate::clock::Clock,
) {
    lead_index
        .write(index_row(run_redirect.as_str(), "member-b"))
        .await
        .unwrap();
    let first = member_a
        .peering
        .route_live_view_for(session_redirect)
        .await
        .unwrap();
    assert!(matches!(
        first,
        LiveViewRoute::Redirect { ref owner, .. } if owner == "member-b"
    ));

    lead_index
        .write(index_row(run_redirect.as_str(), "member-c"))
        .await
        .unwrap();
    member_b
        .peering
        .mark_run_moved(run_redirect, Some("member-c".to_owned()), None);

    let retried = member_a
        .peering
        .route_live_view_for(session_redirect)
        .await
        .unwrap();
    let LiveViewRoute::Redirect { url, token, owner } = retried else {
        panic!("expected Redirect to member-c after run_moved retry");
    };
    assert_eq!(owner, "member-c");
    assert_eq!(url, "https://member-c.example.test");
    assert!(member_c.peering.live_view_tokens.consume(
        session_redirect,
        token.expose(),
        clock.wall()
    ));

    member_c.peering.mark_run_moved(run_redirect, None, None);
    let Err(err) = member_a.peering.route_live_view_for(session_redirect).await else {
        panic!("second run_moved must stop after 1 retry");
    };
    assert_eq!(err.code(), RUN_MOVED.name);
}

async fn assert_live_view_relay_retry_once(
    member_a: &PeerNode,
    member_b: &PeerNode,
    member_c: &PeerNode,
    lead_index: &crate::run_index::RunIndex,
    run_relay: &RunId,
    session_relay: &SessionId,
    clock: crate::clock::Clock,
) {
    report_member_headroom(member_b, "member-b", None, clock).await;
    report_member_headroom(member_c, "member-c", None, clock).await;
    lead_index
        .write(index_row(run_relay.as_str(), "member-c"))
        .await
        .unwrap();
    member_b
        .peering
        .mark_run_moved(run_relay, Some("member-c".to_owned()), None);

    let screen = LiveViewScreen {
        width: 640,
        height: 480,
        device_pixel_ratio: 1.0,
    };
    let mut relay = member_a
        .peering
        .open_live_view_relay_stream(
            "member-b".to_owned(),
            member_b.peer_address.clone(),
            session_relay.clone(),
            screen,
        )
        .await
        .unwrap();
    let opened_msg = relay
        .from_owner
        .recv()
        .await
        .expect("relayed Opened arrives");
    let parsed: LiveViewEngineMessage = serde_json::from_str(&opened_msg).unwrap();
    assert!(matches!(
        parsed,
        LiveViewEngineMessage::Opened { ref session, .. } if session == session_relay
    ));
    drop(relay);

    member_c.peering.mark_run_moved(run_relay, None, None);
    let Err(relay_err) = member_a
        .peering
        .open_live_view_relay_stream(
            "member-b".to_owned(),
            member_b.peer_address.clone(),
            session_relay.clone(),
            screen,
        )
        .await
    else {
        panic!("second relay run_moved must stop after 1 retry");
    };
    assert_eq!(relay_err.code(), RUN_MOVED.name);
}

async fn assert_events_forward_retry_once(
    member_a: &PeerNode,
    member_b: &PeerNode,
    member_c: &PeerNode,
    events_c: &Events,
    lead_index: &crate::run_index::RunIndex,
    run_events: &RunId,
) {
    lead_index
        .write(index_row(run_events.as_str(), "member-c"))
        .await
        .unwrap();
    member_b
        .peering
        .mark_run_moved(run_events, Some("member-c".to_owned()), None);
    let mut ev_rx = member_a
        .peering
        .forward_events_stream(
            "member-b".to_owned(),
            member_b.peer_address.clone(),
            EventsSubscribeParams {
                after: None,
                system_info: false,
                run_id: Some(run_events.clone()),
            },
            false,
        )
        .await
        .unwrap();
    events_c
        .publish_axes(RunAxes {
            run_id: run_events.clone(),
            lifecycle: Lifecycle::Running,
            verdict: None,
            completeness: None,
        })
        .await;
    let batch = ev_rx
        .recv()
        .await
        .expect("forwarded event arrives from member-c");
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].event, "run.axes_changed");
    drop(ev_rx);

    member_c.peering.mark_run_moved(run_events, None, None);
    let ev_err = member_a
        .peering
        .forward_events_stream(
            "member-b".to_owned(),
            member_b.peer_address.clone(),
            EventsSubscribeParams {
                after: None,
                system_info: false,
                run_id: Some(run_events.clone()),
            },
            false,
        )
        .await
        .expect_err("second events run_moved must stop after 1 retry");
    assert_eq!(ev_err.code(), RUN_MOVED.name);
}

async fn spawn_stream_member(
    lead: &Lead,
    name: &str,
    sessions: &[SessionId],
    clock: crate::clock::Clock,
) -> (PeerNode, Events, TaskOwner, TaskOwner) {
    let lv_owner = TaskOwner::root(BlockingPolicy::Inline);
    let watched: Vec<Arc<dyn WatchedSessions>> = sessions
        .iter()
        .cloned()
        .map(|s| StubSessions::with(s) as Arc<dyn WatchedSessions>)
        .collect();
    let lv = LiveView::with_settings(watched.into(), &lv_owner, clock, None);
    let events_owner = TaskOwner::root(BlockingPolicy::Inline);
    let events = Events::start(
        EventsOptions::default(),
        EngineInstance::new(format!("{name}-inst")),
        &events_owner,
        CountedWork::default(),
    );
    let node = spawn_member(
        lead,
        name,
        clock,
        LoopbackPeerServices {
            events: Some(events.clone()),
            live_view: Some(lv),
            ..LoopbackPeerServices::default()
        },
    )
    .await;
    (node, events, lv_owner, events_owner)
}

/// Live view redirects, Live view peer relays, and forwarded event streams
/// refresh from the Lead Daemon and retry once on `run_moved`, then stop after
/// one retry if the replacement owner has also moved (ADR 0055).
///
/// Covers: story:12-117
#[test]
fn live_view_and_event_streams_retry_once_on_run_moved() {
    goodfetch_test_support::runtime().block_on(async {
        let clock = clock_at(now());
        let (lead, lead_index, lead_owner, _lead_index_env) = lead_with_index(clock).await;

        let member_a_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let member_a = spawn_member(
            &lead,
            "member-a",
            clock,
            LoopbackPeerServices {
                owner: Some(Arc::clone(&member_a_owner)),
                ..LoopbackPeerServices::default()
            },
        )
        .await;

        let run_redirect = RunId::parse("run-lv-redir").unwrap();
        let session_redirect = SessionId(format!("{run_redirect}.session-1"));
        let run_relay = RunId::parse("run-lv-relay").unwrap();
        let session_relay = SessionId(format!("{run_relay}.session-1"));
        let run_events = RunId::parse("run-ev-move").unwrap();
        let sessions = [session_redirect.clone(), session_relay.clone()];

        let (member_b, _events_b, lv_owner_b, events_owner_b) =
            spawn_stream_member(&lead, "member-b", &sessions, clock).await;
        let (member_c, events_c, lv_owner_c, events_owner_c) =
            spawn_stream_member(&lead, "member-c", &sessions, clock).await;

        report_member_headroom(
            &member_b,
            "member-b",
            Some("https://member-b.example.test"),
            clock,
        )
        .await;
        report_member_headroom(
            &member_c,
            "member-c",
            Some("https://member-c.example.test"),
            clock,
        )
        .await;

        assert_live_view_redirect_retry_once(
            &member_a,
            &member_b,
            &member_c,
            &lead_index,
            &run_redirect,
            &session_redirect,
            clock,
        )
        .await;
        assert_live_view_relay_retry_once(
            &member_a,
            &member_b,
            &member_c,
            &lead_index,
            &run_relay,
            &session_relay,
            clock,
        )
        .await;
        assert_events_forward_retry_once(
            &member_a,
            &member_b,
            &member_c,
            &events_c,
            &lead_index,
            &run_events,
        )
        .await;

        events_owner_b.stop().await;
        events_owner_c.stop().await;
        lv_owner_b.stop().await;
        lv_owner_c.stop().await;
        member_a_owner.stop().await;
        lead_owner.stop().await;
    });
}

struct GatedDispatcher {
    member: String,
    entered_tx: Mutex<Option<oneshot::Sender<()>>>,
    release_rx: Mutex<Option<oneshot::Receiver<()>>>,
}

impl LocalDispatcher for GatedDispatcher {
    fn dispatch(&self, call: ForwardedCall) -> Pin<Box<dyn Future<Output = Vec<u8>> + Send>> {
        let member = self.member.clone();
        let entered_tx = self.entered_tx.lock().take();
        let release_rx = self.release_rx.lock().take();
        Box::pin(async move {
            if let Some(tx) = entered_tx {
                let _ = tx.send(());
            }
            if let Some(rx) = release_rx {
                let _ = rx.await;
            }
            let payload = json!({
                "jsonrpc": "2.0",
                "id": call.id,
                "result": {
                    "served_by": member,
                    "method": call.method,
                }
            });
            let mut out = serde_json::to_vec(&payload).unwrap();
            out.push(b'\n');
            out
        })
    }
}

/// Forwarded unary calls bound only peer link opening (TLS handshake and
/// request send) by `peer_opening_timeout`, so a live remote peer's execution
/// can outlast the default 10 s opening timeout and still return its reply.
#[test]
fn forwarded_unary_call_outlasts_peer_opening_timeout() {
    goodfetch_test_support::real_time_runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let clock = clock_at(now());
        let (lead, lead_index, lead_owner, _lead_index_env) = lead_with_index(clock).await;

        let member_a =
            spawn_member(&lead, "member-a", clock, LoopbackPeerServices::default()).await;

        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let gated_dispatcher = Arc::new(GatedDispatcher {
            member: "member-b".to_owned(),
            entered_tx: Mutex::new(Some(entered_tx)),
            release_rx: Mutex::new(Some(release_rx)),
        });
        let member_b = spawn_member(
            &lead,
            "member-b",
            clock,
            LoopbackPeerServices {
                local_dispatcher: Some(gated_dispatcher as Arc<dyn LocalDispatcher>),
                ..LoopbackPeerServices::default()
            },
        )
        .await;

        let slow_run = RunId::parse("run-slow-forward").unwrap();
        lead_index
            .write(index_row(slow_run.as_str(), "member-b"))
            .await
            .unwrap();
        let traceparent = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa09c902b7-01";
        let slow_call = sample_progress_call(&slow_run, traceparent);

        let (outcome_tx, outcome_rx) = oneshot::channel();
        let peering_a = Arc::clone(&member_a.peering);
        owner.spawn(async move {
            let outcome = peering_a
                .route_unary_call(slow_call, Some(slow_run), None)
                .await;
            let _ = outcome_tx.send(outcome);
        });

        entered_rx.await.unwrap();
        tokio::task::yield_now().await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(15)).await;
        tokio::task::yield_now().await;
        tokio::time::resume();
        release_tx.send(()).unwrap();

        let RoutedCall::Forwarded(bytes) = outcome_rx
            .await
            .unwrap()
            .expect("forwarded unary call whose remote dispatcher outlasts peer_opening_timeout must succeed")
        else {
            panic!("expected forwarded response from member-b");
        };
        let reply: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(reply["id"], 42);
        assert_eq!(reply["result"]["served_by"], "member-b");

        drop(member_b);
        drop(member_a);
        owner.stop().await;
        lead_owner.stop().await;
    });
}

/// Forwarded unary calls still fail with `group_member_unreachable` once the
/// default 10 s `peer_opening_timeout` elapses while the remote peer stalls
/// during the TLS handshake.
#[test]
fn forwarded_unary_call_fails_within_peer_opening_timeout_when_handshake_stalls() {
    goodfetch_test_support::real_time_runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let clock = clock_at(now());
        let (lead, lead_index, lead_owner, _lead_index_env) = lead_with_index(clock).await;

        let member_a =
            spawn_member(&lead, "member-a", clock, LoopbackPeerServices::default()).await;

        // Stall accepted TCP connections without completing the TLS handshake,
        // signaling once `member-a` opens TCP to `stall_addr` (after `ask_lead`
        // completed under real time).
        let stalling = listen_peer("127.0.0.1:0").await.unwrap();
        let stall_addr = stalling.local_address().unwrap().to_string();
        let (accepted_tx, accepted_rx) = oneshot::channel();
        let stall_owner = owner.part("stall");
        let stall_token = stall_owner.token().clone();
        stall_owner.spawn(async move {
            tokio::select! {
                () = stall_token.cancelled() => {}
                accepted = stalling.accept() => {
                    if let Ok(_stream) = accepted {
                        let _ = accepted_tx.send(());
                        stall_token.cancelled().await;
                    }
                }
            }
        });
        let (_, stall_cert) = lead.member("member-stalled", now() + Duration::from_hours(12));
        lead.admit_at("member-stalled", &stall_addr, stall_cert)
            .await;

        let stalled_run = RunId::parse("run-stalled-handshake").unwrap();
        lead_index
            .write(index_row(stalled_run.as_str(), "member-stalled"))
            .await
            .unwrap();
        let traceparent = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa09c902b7-01";
        let stalled_call = sample_progress_call(&stalled_run, traceparent);

        let (outcome_tx, outcome_rx) = oneshot::channel();
        let peering_a = Arc::clone(&member_a.peering);
        owner.spawn(async move {
            let outcome = peering_a
                .route_unary_call(stalled_call, Some(stalled_run), None)
                .await;
            let _ = outcome_tx.send(outcome);
        });

        accepted_rx.await.unwrap();
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(11)).await;
        let err = outcome_rx
            .await
            .unwrap()
            .err()
            .expect("stalling peer handshake must fail with group_member_unreachable");
        tokio::time::resume();

        assert_eq!(err.code(), GROUP_MEMBER_UNREACHABLE.name);

        stall_owner.cancel();
        drop(member_a);
        owner.stop().await;
        lead_owner.stop().await;
    });
}
