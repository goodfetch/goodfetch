//! Shared `turmoil` Simulation harness hosting real Foxhound `Engine` Daemons
//! with production `goodfetch-crawl` Run state, production
//! `goodfetch-partitioned-crawl` coordinator handlers, `goodfetch-memory-site`
//! HTTP pages, and `transport` (`goodfetch_simulation::{listen, connect}`)
//! (ADRs 0054 and 0060).
#![expect(
    clippy::disallowed_methods,
    reason = "turmoil host servers run on paused simulation clocks and seeded Entropy (ADR 0059 and 0060)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "simulation harness coordinates in-process cluster membership and counters across turmoil hosts without holding locks across await"
)]

use std::collections::BTreeMap;
use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use goodfetch_crawl::CrawlRuntime;
use goodfetch_engine::daemon::{DaemonOptions, Drain, Holds, NoHandover};
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::ops::Ops;
use goodfetch_engine::politeness::PolitenessOptions;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::run_state::install::InstallDatabase;
use goodfetch_engine::secrets::Keychain;
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_engine::{
    AdoptPeerClient, CallError, Channel, Composition, Dependencies, Engine, GroupMembershipContext,
    GroupMembershipHook, GroupPeer, Identity, PeerExtensionContext, PeerExtensionHandler,
    RunAdoptHook, RunIndex,
};
use goodfetch_memory_site::{MemorySite, Page};
use goodfetch_partitioned_crawl::forwarding::PEER_FORWARD_LINKS;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::daemon::DaemonEndpoint;
use goodfetch_protocol::group::{LeadEpoch, MemberRoute, PlacementRequest};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_simulation::{Host, connect, listen};
use goodfetch_sink::Sinks;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

pub(super) const RPC_PORT: u16 = 9670;
pub(super) const PEER_PORT: u16 = 9671;
pub(super) const TOKEN: &str = "sim-partition-token";
pub(super) const RPC_TIMEOUT: Duration = Duration::from_secs(2);
pub(super) const UNARY_RPC_TIMEOUT: Duration = Duration::from_secs(3);

pub(super) fn per_major_runs(root: &std::path::Path, member: &str) -> PathBuf {
    let version = ProductVersion::parse("0.1.0").expect("valid version");
    Home::new(root.join(member)).runs(&version)
}

pub(super) fn per_major_run_index(root: &std::path::Path, member: &str) -> PathBuf {
    let version = ProductVersion::parse("0.1.0").expect("valid version");
    Home::new(root.join(member)).run_index(&version)
}

/// Decision returned by a simulated crawl handler for one `crawl_request.handle`
/// call delivered by a real `goodfetch-crawl` Partition.
#[derive(Clone, Debug)]
pub(super) struct HandlePlan {
    /// Simulated handler latency on the turmoil clock before answering.
    pub(super) delay: Duration,
    /// Additional `(url, label)` links to enqueue via `crawl_request.enqueue`
    /// during this attempt.
    pub(super) enqueue: Vec<(String, String)>,
    /// Record data committed into the `pages` Dataset.
    pub(super) record: Value,
}

impl Default for HandlePlan {
    fn default() -> Self {
        Self {
            delay: Duration::ZERO,
            enqueue: Vec::new(),
            record: json!({ "ok": true }),
        }
    }
}

pub(super) type HandleCallback = Arc<dyn Fn(&str, &Value) -> HandlePlan + Send + Sync>;
pub(super) type ExtraCallsCallback =
    Arc<dyn Fn(&str, &Value) -> Vec<(String, Value)> + Send + Sync>;
pub(super) type HandleGate =
    Arc<dyn Fn(&str, &Value) -> Option<Arc<tokio::sync::Notify>> + Send + Sync>;
pub(super) type FetchObserver = Arc<dyn Fn(&str, &str, &str) + Send + Sync>;

/// Injected fault for a peer-extension RPC in `turmoil` simulations (#4512).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PeerExtensionFault {
    /// Fail the call before invoking the target host's peer-extension handler.
    FailBeforeExec,
    /// Execute the target host's peer-extension handler to completion, then
    /// drop the reply so the caller observes a transport failure after remote
    /// execution succeeded.
    DropReplyAfterExec,
}

/// Callback `(sender, target, method) -> Option<PeerExtensionFault>` evaluated
/// on each peer-extension call.
pub(super) type PeerExtensionFaultHook =
    Arc<dyn Fn(&str, &str, &str) -> Option<PeerExtensionFault> + Send + Sync>;

type LocalCrawlStarter = tokio::sync::mpsc::UnboundedSender<(
    Value,
    tokio::sync::oneshot::Sender<Result<Value, CallError>>,
)>;

struct ClusterInner {
    lead_member: String,
    members: Vec<MemberRoute>,
    forwarded_batches: u64,
    forward_retries: u64,
    last_forward_err: Option<String>,
    handler: HandleCallback,
    extra_calls: Option<ExtraCallsCallback>,
    environment: BTreeMap<String, String>,
    handle_gate: Option<HandleGate>,
    on_start_handle: Option<FetchObserver>,
    on_end_handle: Option<FetchObserver>,
    peer_extension_fault: Option<PeerExtensionFaultHook>,
    local_starters: BTreeMap<String, LocalCrawlStarter>,
}

/// Shared cluster directory and instrumentation across `turmoil` hosts.
#[derive(Clone)]
pub(super) struct SimCluster {
    inner: Arc<Mutex<ClusterInner>>,
}

impl SimCluster {
    pub(super) fn new(
        lead_member: &str,
        initial_members: &[&str],
        handler: HandleCallback,
    ) -> Self {
        let members = initial_members
            .iter()
            .map(|name| MemberRoute {
                member: (*name).to_owned(),
                peer_address: format!("{name}:{PEER_PORT}"),
                advertise_url: None,
            })
            .collect();
        Self {
            inner: Arc::new(Mutex::new(ClusterInner {
                lead_member: lead_member.to_owned(),
                members,
                forwarded_batches: 0,
                forward_retries: 0,
                last_forward_err: None,
                handler,
                extra_calls: None,
                environment: BTreeMap::new(),
                handle_gate: None,
                on_start_handle: None,
                on_end_handle: None,
                peer_extension_fault: None,
                local_starters: BTreeMap::new(),
            })),
        }
    }

    pub(super) fn with_extra_calls(self, hook: ExtraCallsCallback) -> Self {
        {
            let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            guard.extra_calls = Some(hook);
        }
        self
    }

    pub(super) fn with_environment(self, environment: BTreeMap<String, String>) -> Self {
        {
            let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            guard.environment = environment;
        }
        self
    }

    fn extra_calls(&self) -> Option<ExtraCallsCallback> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extra_calls
            .clone()
    }

    fn environment(&self) -> BTreeMap<String, String> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .environment
            .clone()
    }

    pub(super) fn with_handle_gate(self, gate: HandleGate) -> Self {
        {
            let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            guard.handle_gate = Some(gate);
        }
        self
    }

    pub(super) fn with_fetch_observers(
        self,
        on_start: FetchObserver,
        on_end: FetchObserver,
    ) -> Self {
        {
            let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            guard.on_start_handle = Some(on_start);
            guard.on_end_handle = Some(on_end);
        }
        self
    }

    pub(super) fn with_peer_extension_fault(self, hook: PeerExtensionFaultHook) -> Self {
        {
            let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            guard.peer_extension_fault = Some(hook);
        }
        self
    }

    fn peer_extension_fault(
        &self,
        sender: &str,
        target: &str,
        method: &str,
    ) -> Option<PeerExtensionFault> {
        let hook = self
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .peer_extension_fault
            .clone()?;
        hook(sender, target, method)
    }

    pub(super) fn add_member(&self, member: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if !guard.members.iter().any(|m| m.member == member) {
            guard.members.push(MemberRoute {
                member: member.to_owned(),
                peer_address: format!("{member}:{PEER_PORT}"),
                advertise_url: None,
            });
        }
    }

    pub(super) fn remove_member(&self, member: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        guard.members.retain(|m| m.member != member);
    }

    pub(super) fn members(&self) -> Vec<MemberRoute> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .members
            .clone()
    }

    pub(super) fn lead_route(&self) -> MemberRoute {
        let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        guard
            .members
            .iter()
            .find(|m| m.member == guard.lead_member)
            .cloned()
            .unwrap_or_else(|| MemberRoute {
                member: guard.lead_member.clone(),
                peer_address: format!("{}:{PEER_PORT}", guard.lead_member),
                advertise_url: None,
            })
    }

    pub(super) fn forwarded_batches(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .forwarded_batches
    }

    pub(super) fn forward_retries(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .forward_retries
    }

    pub(super) fn last_forward_err(&self) -> Option<String> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .last_forward_err
            .clone()
    }

    fn note_forward_ok(&self) {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .forwarded_batches += 1;
    }

    fn note_forward_retry(&self, err: String) {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        guard.forward_retries += 1;
        guard.last_forward_err = Some(err);
    }

    fn handler(&self) -> HandleCallback {
        Arc::clone(
            &self
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .handler,
        )
    }

    fn handle_gate(&self) -> Option<HandleGate> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .handle_gate
            .clone()
    }

    fn observers(&self) -> (Option<FetchObserver>, Option<FetchObserver>) {
        let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        (guard.on_start_handle.clone(), guard.on_end_handle.clone())
    }

    fn register_local_starter(&self, member: &str, tx: LocalCrawlStarter) {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .local_starters
            .insert(member.to_owned(), tx);
    }

    fn clear_local_starter(&self, member: &str) {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .local_starters
            .remove(member);
    }

    fn local_starter(&self, member: &str) -> Option<LocalCrawlStarter> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .local_starters
            .get(member)
            .cloned()
    }
}

#[derive(Serialize, Deserialize)]
struct PeerFrame {
    sender: String,
    method: String,
    payload: Value,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum PeerReply {
    Ok { value: Value },
    Err { code: String, message: String },
}

fn decode_peer_error(code: &str, message: String) -> CallError {
    if let Some(definition) = goodfetch_protocol::entries::error_code(code) {
        return CallError::new(definition, message, &());
    }
    let protocol = ProtocolFailure::ALL
        .into_iter()
        .find(|protocol| protocol.name() == code)
        .unwrap_or(ProtocolFailure::InternalError);
    CallError::protocol(protocol, message)
}

/// [`GroupPeer`] and [`AdoptPeerClient`] backed by `transport`
/// (`goodfetch_simulation::{connect, listen}`) over `turmoil`.
pub(super) struct SimGroupPeer {
    member: String,
    owner: Arc<TaskOwner>,
    cluster: SimCluster,
    extensions: OnceLock<Arc<BTreeMap<&'static str, Arc<dyn PeerExtensionHandler>>>>,
    self_peer: OnceLock<std::sync::Weak<Self>>,
}

impl SimGroupPeer {
    pub(super) fn new(member: &str, owner: TaskOwner, cluster: SimCluster) -> Arc<Self> {
        let peer = Arc::new(Self {
            member: member.to_owned(),
            owner: Arc::new(owner),
            cluster,
            extensions: OnceLock::new(),
            self_peer: OnceLock::new(),
        });
        let _ = peer.self_peer.set(Arc::downgrade(&peer));
        peer
    }

    pub(super) fn set_extensions(
        &self,
        extensions: Arc<BTreeMap<&'static str, Arc<dyn PeerExtensionHandler>>>,
    ) {
        let _ = self.extensions.set(extensions);
    }

    fn peer_handle(&self) -> Arc<dyn GroupPeer> {
        self.self_peer
            .get()
            .and_then(std::sync::Weak::upgrade)
            .expect("invariant: SimGroupPeer self_peer set at construction")
    }

    async fn dispatch_local_extension(
        &self,
        sender: String,
        method: &str,
        payload: Value,
    ) -> Result<Value, CallError> {
        let Some(handler) = self.extensions.get().and_then(|map| map.get(method)) else {
            return Err(CallError::protocol(
                ProtocolFailure::MethodNotFound,
                format!("unknown peer extension `{method}` on `{}`", self.member),
            ));
        };
        let context = PeerExtensionContext {
            sender_member: sender,
            lead_epoch: LeadEpoch::new(1),
            peer: self.peer_handle(),
        };
        handler.handle(context, payload).await
    }
}

impl GroupPeer for SimGroupPeer {
    fn member_name(&self) -> &str {
        &self.member
    }

    fn is_lead(&self) -> Pin<Box<dyn Future<Output = Result<bool, CallError>> + Send>> {
        let is = self.cluster.lead_route().member == self.member;
        Box::pin(async move { Ok(is) })
    }

    fn eligible_members(
        &self,
        _request: PlacementRequest,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<MemberRoute>, CallError>> + Send>> {
        let members = self.cluster.members();
        Box::pin(async move { Ok(members) })
    }

    fn member_route(
        &self,
        member: String,
    ) -> Pin<Box<dyn Future<Output = Result<Option<MemberRoute>, CallError>> + Send>> {
        let found = self
            .cluster
            .members()
            .into_iter()
            .find(|m| m.member == member);
        Box::pin(async move { Ok(found) })
    }

    fn call_member_extension(
        &self,
        member: String,
        peer_address: String,
        extension_method: String,
        payload: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CallError>> + Send>> {
        if member == self.member {
            let local_ext = self.extensions.get().cloned();
            let peer = self.peer_handle();
            let sender = self.member.clone();
            let target = member;
            let is_forward = extension_method == PEER_FORWARD_LINKS;
            let cluster = self.cluster.clone();
            return Box::pin(async move {
                let fault = cluster.peer_extension_fault(&sender, &target, &extension_method);
                if fault == Some(PeerExtensionFault::FailBeforeExec) {
                    return Err(internal_err(format!(
                        "injected pre-exec peer extension failure for `{extension_method}`"
                    )));
                }
                let Some(handler) =
                    local_ext.and_then(|m| m.get(extension_method.as_str()).cloned())
                else {
                    return Err(CallError::protocol(
                        ProtocolFailure::MethodNotFound,
                        format!("unknown local peer extension `{extension_method}`"),
                    ));
                };
                let context = PeerExtensionContext {
                    sender_member: sender,
                    lead_epoch: LeadEpoch::new(1),
                    peer,
                };
                let res = handler.handle(context, payload).await;
                if fault == Some(PeerExtensionFault::DropReplyAfterExec) {
                    return Err(internal_err(format!(
                        "injected dropped reply after `{extension_method}` executed"
                    )));
                }
                if is_forward && res.is_ok() {
                    cluster.note_forward_ok();
                }
                res
            });
        }
        let owner = self.owner.child();
        let sender = self.member.clone();
        let cluster = self.cluster.clone();
        let is_forward = extension_method == PEER_FORWARD_LINKS;
        Box::pin(async move {
            let res =
                send_peer_extension(&owner, &peer_address, sender, extension_method, payload).await;
            if is_forward {
                match &res {
                    Ok(_) => cluster.note_forward_ok(),
                    Err(e) => cluster.note_forward_retry(e.to_string()),
                }
            }
            res
        })
    }

    fn call_lead_extension(
        &self,
        extension_method: String,
        payload: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CallError>> + Send>> {
        let lead = self.cluster.lead_route();
        GroupPeer::call_member_extension(
            self,
            lead.member,
            lead.peer_address,
            extension_method,
            payload,
        )
    }

    fn call_member_rpc(
        &self,
        member: String,
        _peer_address: String,
        method: String,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CallError>> + Send>> {
        let owner = Arc::clone(&self.owner);
        let cluster = self.cluster.clone();
        Box::pin(async move {
            if method == "crawl.start" {
                if let Some(starter) = cluster.local_starter(&member) {
                    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                    if starter.send((params.clone(), reply_tx)).is_ok() {
                        return reply_rx.await.unwrap_or_else(|_| {
                            Err(internal_err(format!(
                                "local crawl starter dropped on `{member}`"
                            )))
                        });
                    }
                }
                start_member_crawl_rpc(&owner, &member, params, cluster).await
            } else {
                unary_member_rpc(&owner, &member, &method, params).await
            }
        })
    }
}

impl AdoptPeerClient for SimGroupPeer {
    fn member_name(&self) -> &str {
        &self.member
    }

    fn call_lead_extension(
        &self,
        extension_method: String,
        payload: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CallError>> + Send>> {
        GroupPeer::call_lead_extension(self, extension_method, payload)
    }

    fn call_member_extension(
        &self,
        member: String,
        peer_address: String,
        extension_method: String,
        payload: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CallError>> + Send>> {
        GroupPeer::call_member_extension(self, member, peer_address, extension_method, payload)
    }
}

async fn send_peer_extension(
    owner: &TaskOwner,
    peer_address: &str,
    sender: String,
    method: String,
    payload: Value,
) -> Result<Value, CallError> {
    let timeout = if method == PEER_FORWARD_LINKS {
        Duration::from_millis(350)
    } else {
        RPC_TIMEOUT
    };
    let fut = async {
        let conn = connect(owner, peer_address)
            .await
            .map_err(|e| internal_err(format!("peer connect `{peer_address}`: {e}")))?;
        let (read, mut write) = conn.split();
        let mut line = serde_json::to_vec(&PeerFrame {
            sender,
            method,
            payload,
        })
        .map_err(|e| internal_err(format!("encode peer frame: {e}")))?;
        line.push(b'\n');
        write
            .write_all(&line)
            .await
            .map_err(|e| internal_err(format!("write peer frame: {e}")))?;
        write
            .flush()
            .await
            .map_err(|e| internal_err(format!("flush peer frame: {e}")))?;
        let mut lines = BufReader::new(read).lines();
        let reply_line = lines
            .next_line()
            .await
            .map_err(|e| internal_err(format!("read peer reply: {e}")))?
            .ok_or_else(|| internal_err("peer closed before reply".to_owned()))?;
        let reply: PeerReply = serde_json::from_str(&reply_line)
            .map_err(|e| internal_err(format!("decode peer reply: {e}")))?;
        match reply {
            PeerReply::Ok { value } => Ok(value),
            PeerReply::Err { code, message } => Err(decode_peer_error(&code, message)),
        }
    };
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| internal_err(format!("peer extension to `{peer_address}` timed out")))?
}

async fn send_json_line(
    writer: &mut (impl tokio::io::AsyncWrite + Unpin),
    value: &Value,
) -> Result<(), CallError> {
    let mut line =
        serde_json::to_string(value).map_err(|e| internal_err(format!("encode json: {e}")))?;
    line.push('\n');
    writer
        .write_all(line.as_bytes())
        .await
        .map_err(|e| internal_err(format!("write json: {e}")))?;
    writer
        .flush()
        .await
        .map_err(|e| internal_err(format!("flush json: {e}")))
}

async fn open_rpc_connection(
    owner: &TaskOwner,
    member: &str,
) -> Result<
    (
        tokio::io::Lines<BufReader<goodfetch_engine::transport::ConnectionReader>>,
        goodfetch_engine::transport::ConnectionWriter,
    ),
    CallError,
> {
    let conn = connect(owner, (member, RPC_PORT))
        .await
        .map_err(|e| internal_err(format!("rpc connect `{member}`: {e}")))?;
    let (read, mut write) = conn.split();
    let mut lines = BufReader::new(read).lines();
    send_json_line(
        &mut write,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "hello",
            "params": {
                "protocol_version": "0.1",
                "surface": "rust",
                "needs": "foxhound",
                "product_version": "0.1.0",
                "token": TOKEN,
            }
        }),
    )
    .await?;
    let hello = lines
        .next_line()
        .await
        .map_err(|e| internal_err(format!("hello read `{member}`: {e}")))?
        .ok_or_else(|| internal_err(format!("`{member}` closed during hello")))?;
    let hello_val: Value = serde_json::from_str(&hello)
        .map_err(|e| internal_err(format!("hello decode `{member}`: {e}")))?;
    if hello_val.get("error").is_some() {
        return Err(internal_err(format!(
            "hello failed on `{member}`: {hello_val}"
        )));
    }
    Ok((lines, write))
}

/// Sends a unary JSON-RPC call to `member` over `transport` (`turmoil`).
pub(super) async fn unary_member_rpc(
    owner: &TaskOwner,
    member: &str,
    method: &str,
    params: Value,
) -> Result<Value, CallError> {
    let fut = async {
        let (mut lines, mut write) = open_rpc_connection(owner, member).await?;
        send_json_line(
            &mut write,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": method,
                "params": params,
            }),
        )
        .await?;
        loop {
            let Some(raw) = lines
                .next_line()
                .await
                .map_err(|e| internal_err(format!("rpc read `{method}` on `{member}`: {e}")))?
            else {
                return Err(internal_err(format!(
                    "`{member}` closed before answering `{method}`"
                )));
            };
            let msg: Value = serde_json::from_str(&raw)
                .map_err(|e| internal_err(format!("rpc decode `{method}`: {e}")))?;
            if msg.get("id") == Some(&json!(2)) {
                if let Some(error) = msg.get("error") {
                    return Err(internal_err(format!(
                        "`{method}` on `{member}` error: {error}"
                    )));
                }
                return Ok(msg["result"].clone());
            }
        }
    };
    tokio::time::timeout(UNARY_RPC_TIMEOUT, fut)
        .await
        .map_err(|_| internal_err(format!("rpc `{method}` on `{member}` timed out")))?
}

/// Calls `crawl.start` on `member` over `transport` and keeps the Connection
/// alive in a background task on `owner` to serve every `crawl_request.handle`
/// callback through the real `goodfetch-crawl` delivery loop.
pub(super) async fn start_member_crawl_rpc(
    owner: &TaskOwner,
    member: &str,
    params: Value,
    cluster: SimCluster,
) -> Result<Value, CallError> {
    let (mut lines, mut write) = open_rpc_connection(owner, member).await?;
    send_json_line(
        &mut write,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "crawl.start",
            "params": params,
        }),
    )
    .await?;
    let started_result = loop {
        let Some(raw) = lines
            .next_line()
            .await
            .map_err(|e| internal_err(format!("crawl.start read on `{member}`: {e}")))?
        else {
            return Err(internal_err(format!(
                "`{member}` closed before answering `crawl.start`"
            )));
        };
        let msg: Value = serde_json::from_str(&raw)
            .map_err(|e| internal_err(format!("crawl.start decode: {e}")))?;
        if msg.get("id") == Some(&json!(2)) {
            if let Some(error) = msg.get("error") {
                return Err(internal_err(format!(
                    "`crawl.start` on `{member}` error: {error}"
                )));
            }
            break msg["result"].clone();
        }
    };

    spawn_crawl_handle_loop(owner, member.to_owned(), &cluster, lines, write);

    Ok(started_result)
}

/// Calls `run.resume` followed by `crawl.serve` on `member` over one kept
/// Connection so the resumed non-detached Partition stays attached to its
/// client while the background loop handles `crawl_request.handle`.
pub(super) async fn resume_and_serve_member_crawl_rpc(
    owner: &TaskOwner,
    member: &str,
    resume_params: Value,
    run_id: &str,
    cluster: SimCluster,
) -> Result<Value, CallError> {
    let (mut lines, mut write) = open_rpc_connection(owner, member).await?;
    send_json_line(
        &mut write,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "run.resume",
            "params": resume_params,
        }),
    )
    .await?;
    let resumed_result = loop {
        let Some(raw) = lines
            .next_line()
            .await
            .map_err(|e| internal_err(format!("run.resume read on `{member}`: {e}")))?
        else {
            return Err(internal_err(format!(
                "`{member}` closed before answering `run.resume`"
            )));
        };
        let msg: Value = serde_json::from_str(&raw)
            .map_err(|e| internal_err(format!("run.resume decode: {e}")))?;
        if msg.get("id") == Some(&json!(2)) {
            if let Some(error) = msg.get("error") {
                return Err(internal_err(format!(
                    "`run.resume` on `{member}` error: {error}"
                )));
            }
            break msg["result"].clone();
        }
    };
    send_json_line(
        &mut write,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "crawl.serve",
            "params": { "run_id": run_id },
        }),
    )
    .await?;
    spawn_crawl_handle_loop(owner, member.to_owned(), &cluster, lines, write);
    Ok(resumed_result)
}

fn spawn_crawl_handle_loop(
    owner: &TaskOwner,
    member_owned: String,
    cluster: &SimCluster,
    mut lines: tokio::io::Lines<BufReader<goodfetch_engine::transport::ConnectionReader>>,
    mut write: goodfetch_engine::transport::ConnectionWriter,
) {
    let handler = cluster.handler();
    let extra_calls = cluster.extra_calls();
    let handle_gate = cluster.handle_gate();
    let (on_start, on_end) = cluster.observers();
    owner.spawn(async move {
        let mut next_call_id = 10_u64;
        let mut pending_handles: std::collections::VecDeque<Value> =
            std::collections::VecDeque::new();
        loop {
            let msg = if let Some(queued) = pending_handles.pop_front() {
                queued
            } else {
                let Ok(Some(raw)) = lines.next_line().await else {
                    break;
                };
                let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
                    continue;
                };
                parsed
            };
            if msg.get("method").and_then(Value::as_str) != Some("crawl_request.handle") {
                continue;
            }
            let req_id = msg["id"].clone();
            let req_params = msg["params"].clone();
            let url = req_params["crawl_request"]["url"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let host = goodfetch_frontier::host_of(&url).to_owned();
            let run_id = req_params["run_id"].as_str().unwrap_or_default().to_owned();
            let crawl_request_id = req_params["crawl_request"]["id"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let lease_epoch = req_params["lease_epoch"].as_u64().unwrap_or(1);
            if let Some(ref cb) = on_start {
                cb(&member_owned, &host, &url);
            }
            let plan = handler(&member_owned, &req_params);
            if let Some(gate) = handle_gate
                .as_ref()
                .and_then(|gate| gate(&member_owned, &req_params))
            {
                gate.notified().await;
            }
            if !plan.delay.is_zero() {
                tokio::time::sleep(plan.delay).await;
            }
            for (enq_url, enq_label) in plan.enqueue {
                let cid = next_call_id;
                next_call_id += 1;
                let _ = send_json_line(
                    &mut write,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": cid,
                        "method": "crawl_request.enqueue",
                        "params": {
                            "run_id": run_id,
                            "crawl_request_id": crawl_request_id,
                            "lease_epoch": lease_epoch,
                            "url": enq_url,
                            "label": enq_label,
                        }
                    }),
                )
                .await;
                // Drain until the enqueue reply arrives, preserving any
                // interleaved `crawl_request.handle` requests so none are lost.
                while let Ok(Some(reply_raw)) = lines.next_line().await {
                    let Ok(reply_val) = serde_json::from_str::<Value>(&reply_raw) else {
                        continue;
                    };
                    if reply_val.get("id") == Some(&json!(cid)) {
                        break;
                    }
                    if reply_val.get("method").and_then(Value::as_str)
                        == Some("crawl_request.handle")
                    {
                        pending_handles.push_back(reply_val);
                    }
                }
            }
            if let Some(ref extra_hook) = extra_calls {
                for (method, params) in extra_hook(&member_owned, &req_params) {
                    let cid = next_call_id;
                    next_call_id += 1;
                    let _ = send_json_line(
                        &mut write,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": cid,
                            "method": method,
                            "params": params,
                        }),
                    )
                    .await;
                    while let Ok(Some(reply_raw)) = lines.next_line().await {
                        let Ok(reply_val) = serde_json::from_str::<Value>(&reply_raw) else {
                            continue;
                        };
                        if reply_val.get("id") == Some(&json!(cid)) {
                            break;
                        }
                        if reply_val.get("method").and_then(Value::as_str)
                            == Some("crawl_request.handle")
                        {
                            pending_handles.push_back(reply_val);
                        }
                    }
                }
            }
            let cid = next_call_id;
            next_call_id += 1;
            let _ = send_json_line(
                &mut write,
                &json!({
                    "jsonrpc": "2.0",
                    "id": cid,
                    "method": "crawl_request.push",
                    "params": {
                        "run_id": run_id,
                        "crawl_request_id": crawl_request_id,
                        "lease_epoch": lease_epoch,
                        "dataset": "pages",
                        "records": [plan.record],
                    }
                }),
            )
            .await;
            while let Ok(Some(reply_raw)) = lines.next_line().await {
                let Ok(reply_val) = serde_json::from_str::<Value>(&reply_raw) else {
                    continue;
                };
                if reply_val.get("id") == Some(&json!(cid)) {
                    break;
                }
                if reply_val.get("method").and_then(Value::as_str) == Some("crawl_request.handle") {
                    pending_handles.push_back(reply_val);
                }
            }
            if let Some(ref cb) = on_end {
                cb(&member_owned, &host, &url);
            }
            let _ = send_json_line(
                &mut write,
                &json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {},
                }),
            )
            .await;
        }
    });
}

fn sim_page(_url: &goodfetch_memory_site::Url) -> Page {
    Page::html(
        "<!doctype html><html><head><title>Sim</title></head><body><h1>Sim</h1></body></html>",
    )
}

/// Handles exported from a running simulated Foxhound member Daemon host.
pub(super) struct RunningMember {
    pub(super) peer: Arc<SimGroupPeer>,
    pub(super) hooks: Arc<[Arc<dyn GroupMembershipHook>]>,
    pub(super) adopt_hooks: Arc<[Arc<dyn RunAdoptHook>]>,
    pub(super) home: Home,
    pub(super) run_index: RunIndex,
    pub(super) product_version: ProductVersion,
    member: String,
    cluster: SimCluster,
    daemon_drain: TaskOwner,
    daemon_ended: tokio::sync::oneshot::Receiver<()>,
}

impl RunningMember {
    /// Drains the member's Foxhound Daemon cleanly so `Engine::run_daemon`
    /// runs `clear_runtime_handles()` and closes every SQLite store (such as
    /// `run-index.sqlite`) before the `turmoil` host runtime drops.
    pub(super) async fn shutdown(self) {
        self.cluster.clear_local_starter(&self.member);
        self.daemon_drain.cancel();
        let _ = self.daemon_ended.await;
    }

    pub(super) fn membership_context(&self, host: &Host) -> GroupMembershipContext {
        GroupMembershipContext {
            peer: Arc::clone(&self.peer) as Arc<dyn GroupPeer>,
            home: self.home.clone(),
            product_version: self.product_version.clone(),
            clock: *host.clock(),
            run_index: self.run_index.clone(),
            task_starter: goodfetch_engine::tasks::TaskStarter::clone(host.owner()),
        }
    }
}

/// Boots a real Foxhound `Engine::run_daemon` + `goodfetch-crawl` +
/// `goodfetch-partitioned-crawl` + `transport` peer-extension listener on a
/// `turmoil` host with the default per-major per-run storage layout.
pub(super) async fn start_member_host(
    member: &str,
    seed: u64,
    home_dir: PathBuf,
    host: &Host,
    cluster: SimCluster,
) -> Result<RunningMember, Box<dyn std::error::Error>> {
    start_member_host_with_storage(
        member,
        seed,
        home_dir,
        host,
        cluster,
        RunStateLocation::PerMajor,
        false,
    )
    .await
}

/// Boots a real Foxhound `Engine::run_daemon` on a `turmoil` host with an
/// explicit [`RunStateLocation`] and optional `per_install` [`InstallDatabase`]
/// (`#4504`).
pub(super) async fn start_member_host_with_storage(
    member: &str,
    seed: u64,
    home_dir: PathBuf,
    host: &Host,
    cluster: SimCluster,
    run_state_location: RunStateLocation,
    per_install: bool,
) -> Result<RunningMember, Box<dyn std::error::Error>> {
    let product_version = ProductVersion::parse("0.1.0")?;
    let home = Home::new(home_dir);
    let per_major = home.per_major(&product_version);
    std::fs::create_dir_all(&per_major)?;
    let runs_dir = run_state_location.folder(&home, &product_version);
    std::fs::create_dir_all(&runs_dir)?;
    let install = if per_install {
        Some(InstallDatabase::of(
            &home,
            &product_version,
            &run_state_location,
            &RunStateOptions::default(),
        )?)
    } else {
        None
    };

    let peer = SimGroupPeer::new(member, host.owner().child(), cluster.clone());
    let (local_tx, mut local_rx) = tokio::sync::mpsc::unbounded_channel::<(
        Value,
        tokio::sync::oneshot::Sender<Result<Value, CallError>>,
    )>();
    cluster.register_local_starter(member, local_tx);
    let local_member = member.to_owned();
    let local_owner = Arc::new(host.owner().child());
    let local_cluster = cluster.clone();
    host.owner().spawn(async move {
        while let Some((params, reply_tx)) = local_rx.recv().await {
            let res =
                start_member_crawl_rpc(&local_owner, &local_member, params, local_cluster.clone())
                    .await;
            let _ = reply_tx.send(res);
        }
    });
    let runtime = CrawlRuntime::new(MemorySite::new(sim_page).tiers(), Sinks::new());
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_frontier::contribution())
        .with(goodfetch_session_pool::contribution())
        .with(goodfetch_dataset::contribution(goodfetch_crawl::url_of))
        .with(goodfetch_crawl::contribution_with(&runtime))
        .with(goodfetch_partitioned_crawl::contribution(runtime));

    let extensions = Arc::new(composition.peer_extensions());
    let hooks = composition.group_membership_hooks();
    let adopt_hooks = composition.run_adopt_hooks();
    peer.set_extensions(Arc::clone(&extensions));

    // Peer-extension listener carried over `transport` (`goodfetch_simulation::listen`).
    let peer_net = listen(host.owner(), PEER_PORT).await?;
    let (mut peer_listener, _) = peer_net
        .listen_at(SocketAddr::from((Ipv4Addr::UNSPECIFIED, PEER_PORT)))
        .await?;
    let peer_for_server = Arc::clone(&peer);
    let peer_tasks = host.owner().child();
    let server_member = member.to_owned();
    let server_cluster = cluster.clone();
    host.owner().spawn(async move {
        while let Ok(conn) = peer_listener.accept().await {
            let p = Arc::clone(&peer_for_server);
            let target_member = server_member.clone();
            let fault_cluster = server_cluster.clone();
            peer_tasks.spawn(async move {
                let (read, mut write) = conn.split();
                let mut lines = BufReader::new(read).lines();
                let Ok(Some(line)) = lines.next_line().await else {
                    return;
                };
                let Ok(frame) = serde_json::from_str::<PeerFrame>(&line) else {
                    return;
                };
                let fault = fault_cluster.peer_extension_fault(
                    &frame.sender,
                    &target_member,
                    &frame.method,
                );
                if fault == Some(PeerExtensionFault::FailBeforeExec) {
                    let reply = PeerReply::Err {
                        code: ProtocolFailure::InternalError.name().to_owned(),
                        message: format!(
                            "injected pre-exec peer extension failure for `{}`",
                            frame.method
                        ),
                    };
                    if let Ok(mut out) = serde_json::to_vec(&reply) {
                        out.push(b'\n');
                        let _ = write.write_all(&out).await;
                        let _ = write.flush().await;
                    }
                    return;
                }
                let reply = match p
                    .dispatch_local_extension(frame.sender, &frame.method, frame.payload)
                    .await
                {
                    Ok(value) => PeerReply::Ok { value },
                    Err(error) => PeerReply::Err {
                        code: error.code().to_owned(),
                        message: error.message().to_owned(),
                    },
                };
                if fault == Some(PeerExtensionFault::DropReplyAfterExec) {
                    return;
                }
                if let Ok(mut out) = serde_json::to_vec(&reply) {
                    out.push(b'\n');
                    let _ = write.write_all(&out).await;
                    let _ = write.flush().await;
                }
            });
        }
    });

    // Real Foxhound `Engine::run_daemon` listening on `transport` (`RPC_PORT`).
    let rpc_net = listen(host.owner(), RPC_PORT).await?;
    let (rpc_listener, _) = rpc_net
        .listen_at(SocketAddr::from((Ipv4Addr::UNSPECIFIED, RPC_PORT)))
        .await?;

    let identity = Identity {
        product: Product::Foxhound,
        product_version: product_version.clone(),
        channel: Channel::CratesIo,
    };
    let engine = Engine::new(identity, &composition)?
        .with_group_peer(Arc::clone(&peer) as Arc<dyn GroupPeer>);

    let dependencies = Dependencies {
        home: home.clone(),
        clock: *host.clock(),
        entropy: Entropy::seeded(seed),
        blocking: BlockingPolicy::Inline,
        run_state_location,
        run_state: RunStateOptions::default(),
        politeness: PolitenessOptions::default(),
        environment: cluster
            .environment()
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect(),
        keychain: Keychain::absent(),
    };
    let daemon_drain = host.owner().child();
    let options = DaemonOptions {
        token: TOKEN.to_owned(),
        endpoint: DaemonEndpoint::Unix(format!("{member}.sock").into()),
        pid: 4242,
        idle_timeout: Duration::from_secs(60),
        keep_alive: true,
        holds: Holds::new(),
        succession: Arc::new(NoHandover),
        drain: Drain {
            asked: Some(daemon_drain.child_token()),
            grace: Duration::from_secs(5),
        },
        install,
        ops: Ops::default(),
        websocket: None,
        accounts: None,
        live_view: None,
        http_listener: None,
    };

    let (daemon_ended_tx, daemon_ended) = tokio::sync::oneshot::channel();
    host.owner().spawn(async move {
        let _ended = engine.run_daemon(rpc_listener, dependencies, options).await;
        let _ = daemon_ended_tx.send(());
    });

    let run_index = RunIndex::of(
        per_major.join("run-index.sqlite"),
        &product_version,
        None,
        Arc::new(host.owner().child()),
    );

    Ok(RunningMember {
        peer,
        hooks,
        adopt_hooks,
        home,
        run_index,
        product_version,
        member: member.to_owned(),
        cluster,
        daemon_drain,
        daemon_ended,
    })
}

fn internal_err(message: String) -> CallError {
    CallError::protocol(ProtocolFailure::InternalError, message)
}
