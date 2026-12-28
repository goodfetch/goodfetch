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
