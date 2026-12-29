//! Targeted unit/integration regression tests for Partitioned crawl handoff
//! durability, idempotency, epoch-safe persistence, and fail-closed handlers
//! (PR #4658 / Spec #4469).
#![expect(
    clippy::disallowed_methods,
    reason = "tests open temporary SQLite run/store files directly for assertions"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_crawl::CrawlRuntime;
use goodfetch_crawl::partition::{
    DomainHandoffSnapshot, RoutedCrawlRequest, TransferredCrawlRequest,
};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::politeness::PolitenessOptions;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::secrets::Keychain;
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner, TaskStarter};
use goodfetch_engine::transport::{self, Network};
use goodfetch_engine::user_store::UserStore;
use goodfetch_engine::{
    CallContext, CallError, Channel, Composition, Dependencies, Engine, GroupHostHandles,
    GroupMembershipContext, GroupMembershipHook as _, GroupPeer, Identity, PeerExtensionHandler,
    RunIndex,
};
use goodfetch_frontier::{ScopeSeed, Url};
use goodfetch_memory_site::{MemorySite, Page};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::foxhound::crawl::{CRAWL_START, CrawlStartParams, Seed};
use goodfetch_protocol::group::{LeadEpoch, MemberRoute, PlacementRequest};
use goodfetch_protocol::home::RUN_FILE;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::{RUN_PROGRESS_READ, RunId};
use goodfetch_sink::Sinks;
use goodfetch_test_support::TestEnv;
use rusqlite::Connection;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::watch;

use super::forwarder::{ForwarderHandle, ForwarderStop};
use super::handoff::{
    DrainDomainsHandler, HandoffDomainHandler, ListDomainsHandler, PartitionMembershipHook,
    RemoveMemberMapHandler, ResolveForwardOwnerHandler,
};
use super::peer_handlers::ReadRecordsHandler;
use super::{PreparedPartition, State};
use crate::handoff::{
    ActivateDomainRequest, DomainMove, DrainDomainsRequest, DrainDomainsResponse,
    HandoffDomainRequest, HandoffDomainResponse, ListDomainsRequest, ListDomainsResponse,
    PEER_ACTIVATE_DOMAIN, PEER_DRAIN_DOMAINS, PEER_HANDOFF_DOMAIN, PEER_LIST_DOMAINS,
    PEER_PUBLISH_MAP, PublishMapRequest, RemoveMemberMapRequest, ResolveForwardOwnerReason,
    ResolveForwardOwnerRequest, ResolveForwardOwnerResponse,
};
use crate::rendezvous::{PartitionMap, PartitionSlot};
use crate::store::{ArchivedPartition, PartitionedCrawlRecord, PendingRebalance};
use crate::sync::Mutex;

/// Runs when the caller polls its request, so a script can act while the
/// caller waits for this answer.
type Answer = Arc<dyn Fn(&str, &Value) -> Result<Value, CallError> + Send + Sync>;

type IsLeadAnswer = Arc<dyn Fn() -> Result<bool, CallError> + Send + Sync>;

pub(super) struct ScriptedPeer {
    member: String,
    is_lead: bool,
    on_is_lead: Option<IsLeadAnswer>,
    eligible: Vec<MemberRoute>,
    workers: BTreeMap<String, tokio::sync::mpsc::Sender<MemberCall>>,
    lead_channel: Option<tokio::sync::mpsc::Sender<MemberCall>>,
    on_extension: Answer,
    on_lead_extension: Answer,
    on_rpc: Answer,
}

impl ScriptedPeer {
    pub(super) fn new(
        member: &str,
        on_extension: impl Fn(&str, &Value) -> Result<Value, CallError> + Send + Sync + 'static,
        on_rpc: impl Fn(&str, &Value) -> Result<Value, CallError> + Send + Sync + 'static,
    ) -> Self {
        Self::with_lead(
            member,
            on_extension,
            |method, _| {
                if method == super::PEER_REGISTER {
                    Ok(json!({ "ok": true, "existed": false }))
                } else {
                    Ok(json!({ "ok": true }))
                }
            },
            on_rpc,
        )
    }

    pub(super) fn with_lead(
        member: &str,
        on_extension: impl Fn(&str, &Value) -> Result<Value, CallError> + Send + Sync + 'static,
        on_lead_extension: impl Fn(&str, &Value) -> Result<Value, CallError> + Send + Sync + 'static,
        on_rpc: impl Fn(&str, &Value) -> Result<Value, CallError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            member: member.to_owned(),
            is_lead: true,
            on_is_lead: None,
            eligible: Vec::new(),
            workers: BTreeMap::new(),
            lead_channel: None,
            on_extension: Arc::new(on_extension),
            on_lead_extension: Arc::new(on_lead_extension),
            on_rpc: Arc::new(on_rpc),
        }
    }

    pub(super) fn with_eligible(mut self, eligible: Vec<MemberRoute>) -> Self {
        self.eligible = eligible;
        self
    }

    fn with_joining_worker(self) -> Self {
        self.with_eligible(vec![MemberRoute {
            member: "worker-e".to_owned(),
            peer_address: "worker-e:9671".to_owned(),
            advertise_url: None,
        }])
    }

    fn ok(member: &str) -> Self {
        Self::new(
            member,
            |method, _| {
                if method == PEER_ACTIVATE_DOMAIN {
                    Ok(json!({ "ok": true, "activated": true }))
                } else if method == PEER_HANDOFF_DOMAIN {
                    Ok(serde_json::to_value(HandoffDomainResponse {
                        acked: true,
                        map_epoch: 2,
                        installed: 1,
                        already_activated: false,
                        already_acked: false,
                    })
                    .expect("invariant: HandoffDomainResponse encodes"))
                } else {
                    Ok(json!({ "ok": true }))
                }
            },
            |_, _| Ok(json!({ "ok": true })),
        )
    }
}

impl GroupPeer for ScriptedPeer {
    fn member_name(&self) -> &str {
        &self.member
    }

    fn is_lead(&self) -> Pin<Box<dyn Future<Output = Result<bool, CallError>> + Send>> {
        if let Some(on_is_lead) = &self.on_is_lead {
            let result = on_is_lead();
            return Box::pin(async move { result });
        }
        let is_lead = self.is_lead;
        Box::pin(async move { Ok(is_lead) })
    }

    fn member_route(
        &self,
        member: String,
    ) -> Pin<Box<dyn Future<Output = Result<Option<MemberRoute>, CallError>> + Send>> {
        let route = self
            .eligible
            .iter()
            .find(|route| route.member == member)
            .cloned();
        Box::pin(async move { Ok(route) })
    }

    fn eligible_members(
        &self,
        _request: PlacementRequest,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<MemberRoute>, CallError>> + Send>> {
        let eligible = self.eligible.clone();
        Box::pin(async move { Ok(eligible) })
    }

    fn call_lead_extension(
        &self,
        extension_method: String,
        payload: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CallError>> + Send>> {
        if let Some(lead) = self.lead_channel.clone() {
            return Box::pin(async move {
                let (answer, response) = tokio::sync::oneshot::channel();
                lead.send(MemberCall {
                    method: extension_method,
                    params: payload,
                    answer,
                })
                .await
                .unwrap();
                response.await.unwrap()
            });
        }
        let answer = Arc::clone(&self.on_lead_extension);
        Box::pin(async move { answer(&extension_method, &payload) })
    }

    fn call_member_extension(
        &self,
        member: String,
        peer_address: String,
        extension_method: String,
        payload: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CallError>> + Send>> {
        if self.workers.contains_key(&member) {
            return self.call_member_rpc(member, peer_address, extension_method, payload);
        }
        let answer = Arc::clone(&self.on_extension);
        Box::pin(async move { answer(&extension_method, &payload) })
    }

    fn call_member_rpc(
        &self,
        member: String,
        _peer_address: String,
        method: String,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CallError>> + Send>> {
        if let Some(worker) = self.workers.get(&member).cloned() {
            return Box::pin(async move {
                let (answer, response) = tokio::sync::oneshot::channel();
                worker
                    .send(MemberCall {
                        method,
                        params,
                        answer,
                    })
                    .await
                    .unwrap();
                response.await.unwrap()
            });
        }
        let answer = Arc::clone(&self.on_rpc);
        Box::pin(async move { answer(&method, &params) })
    }
}

struct PartitionSession {
    runtime: CrawlRuntime,
    extensions: BTreeMap<&'static str, Arc<dyn PeerExtensionHandler>>,
    peer: Arc<dyn GroupPeer>,
    run_file: PathBuf,
    moving_fetches: Arc<Mutex<usize>>,
    moving_fetch_notify: Arc<tokio::sync::Notify>,
    moving_fetched_urls: Arc<Mutex<Vec<String>>>,
    writer: transport::ConnectionWriter,
    lines: tokio::io::Lines<BufReader<transport::ConnectionReader>>,
}

impl PartitionSession {
    fn extension(&self, method: &str) -> Arc<dyn PeerExtensionHandler> {
        self.extensions
            .get(method)
            .cloned()
            .unwrap_or_else(|| panic!("extension `{method}` not registered"))
    }

    fn peer_ctx(
        &self,
        sender: &str,
        lead_epoch: LeadEpoch,
    ) -> goodfetch_engine::PeerExtensionContext {
        super::test_support::test_ext_ctx_with_peer(sender, lead_epoch, Arc::clone(&self.peer))
    }

    async fn abort_run(&mut self, run_id: &RunId) {
        let _ = send_rpc(
            &mut self.writer,
            &mut self.lines,
            "abort",
            "run.abort",
            json!({ "run_id": run_id.as_str() }),
        )
        .await;
    }

    async fn fence_and_admit(&self, run_id: &RunId, domain: &str, url: &str) {
        self.runtime
            .fence_domains(run_id, vec![domain.to_owned()])
            .await
            .unwrap();
        let _ = self
            .runtime
            .admit_forwarded(run_id, vec![forwarded_seed(url)])
            .await
            .unwrap();
    }

    async fn wait_for_moving_fetch(&self) -> bool {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let notified = self.moving_fetch_notify.notified();
                if *self.moving_fetches.lock() > 0 {
                    return;
                }
                notified.await;
            }
        })
        .await
        .is_ok()
    }
}

struct LivePartitionSpec {
    seed: u64,
    crawl_id: RunId,
    partition: u32,
    member: &'static str,
    run_id: RunId,
    map_epoch: u64,
    initial_seed_url: &'static str,
    initial_held_domains: Vec<String>,
}

fn empty_handoff_request(
    crawl_id: RunId,
    to_run_id: RunId,
    domain_key: &str,
    map_epoch: u64,
) -> HandoffDomainRequest {
    HandoffDomainRequest {
        crawl_id,
        from_partition: 0,
        from_member: "worker-a".to_owned(),
        to_partition: 1,
        to_run_id,
        to_member: "worker-b".to_owned(),
        map_epoch,
        sender_run_epoch: 1,
        snapshot: DomainHandoffSnapshot {
            domain_key: domain_key.to_owned(),
            seen_fingerprints: Vec::new(),
            pending: Vec::new(),
            domain_state: BTreeMap::new(),
            useful_identities: Vec::new(),
            scope_seeds: Vec::new(),
        },
        refetch_stops: Vec::new(),
        adopted: false,
    }
}

fn seed(url: &str) -> Seed {
    serde_json::from_value(json!({ "url": url, "label": "page" })).unwrap()
}

fn forwarded_seed(url: &str) -> TransferredCrawlRequest {
    TransferredCrawlRequest {
        url: url.to_owned(),
        label: "page".to_owned(),
        payload: None,
        method: goodfetch_protocol::foxhound::frontier::HttpMethod::get(),
        headers: BTreeMap::new(),
        secret_headers: BTreeMap::new(),
        body: None,
        key: None,
        priority: 0,
        forefront: false,
        depth: 0,
        is_seed: true,
        attempts: 0,
        retried_from: 0,
    }
}

fn forwarded_link(url: &str, depth: u32) -> TransferredCrawlRequest {
    TransferredCrawlRequest {
        depth,
        is_seed: false,
        ..forwarded_seed(url)
    }
}

async fn write_rpc(
    writer: &mut transport::ConnectionWriter,
    id: &str,
    method: &str,
    params: Value,
) {
    let mut bytes = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    }))
    .unwrap();
    bytes.push(b'\n');
    writer.write_all(&bytes).await.unwrap();
    writer.flush().await.unwrap();
}

async fn read_rpc_id(
    lines: &mut tokio::io::Lines<BufReader<transport::ConnectionReader>>,
    id: &str,
) -> Value {
    loop {
        let line = lines
            .next_line()
            .await
            .unwrap()
            .expect("engine closed before replying");
        let msg: Value = serde_json::from_str(&line).unwrap();
        if msg["id"] == json!(id) {
            return msg;
        }
    }
}

pub(super) async fn send_rpc(
    writer: &mut transport::ConnectionWriter,
    lines: &mut tokio::io::Lines<BufReader<transport::ConnectionReader>>,
    id: &str,
    method: &str,
    params: Value,
) -> Value {
    write_rpc(writer, id, method, params).await;
    read_rpc_id(lines, id).await
}

fn build_test_engine(
    env: &TestEnv,
    runtime: &CrawlRuntime,
    peer: Arc<dyn GroupPeer>,
    seed: u64,
) -> (
    Engine,
    Dependencies,
    BTreeMap<&'static str, Arc<dyn PeerExtensionHandler>>,
) {
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_frontier::contribution())
        .with(goodfetch_session_pool::contribution())
        .with(goodfetch_dataset::contribution(goodfetch_crawl::url_of))
        .with(goodfetch_crawl::contribution_with(runtime))
        .with(crate::contribution(runtime.clone()));
    let extensions = composition.peer_extensions();
    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse("0.1.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let engine = Engine::new(identity, &composition)
        .unwrap()
        .with_group_peer(peer);
    let dependencies = Dependencies {
        home: Home::new(env.home().to_path_buf()),
        clock: Clock::system(),
        entropy: Entropy::seeded(seed),
        blocking: BlockingPolicy::Inline,
        run_state_location: RunStateLocation::default(),
        run_state: RunStateOptions::default(),
        politeness: PolitenessOptions::default(),
        environment: BTreeMap::new(),
        keychain: Keychain::absent(),
    };
    (engine, dependencies, extensions)
}

pub(super) async fn connect_and_hello(
    dialer: transport::InMemoryDialer,
) -> (
    transport::ConnectionWriter,
    tokio::io::Lines<BufReader<transport::ConnectionReader>>,
) {
    let conn = dialer.connect().await.unwrap();
    let (reader, mut writer) = conn.split();
    let mut lines = BufReader::new(reader).lines();
    let hello = send_rpc(
        &mut writer,
        &mut lines,
        "1",
        "hello",
        json!({
            "protocol_version": "0.1",
            "surface": "rust",
            "needs": "foxhound",
            "product_version": "0.1.0",
        }),
    )
    .await;
    assert!(hello.get("result").is_some(), "hello failed: {hello}");
    (writer, lines)
}

fn admission_map() -> PartitionMap {
    let slots = ["lead", "worker-b"]
        .into_iter()
        .zip(0_u32..)
        .map(|(member, partition)| PartitionSlot {
            partition,
            member: member.to_owned(),
            run_id: RunId::parse(&format!("binding-p{partition}")).unwrap(),
            peer_address: format!("{member}:9671"),
        })
        .collect();
    let mut map = PartitionMap::new(1, slots);
    map.domain_overrides.insert("moving.test".to_owned(), 0);
    map
}

pub(super) struct AdmissionClient {
    writer: transport::ConnectionWriter,
    lines: tokio::io::Lines<BufReader<transport::ConnectionReader>>,
    extensions: BTreeMap<&'static str, Arc<dyn PeerExtensionHandler>>,
    fetched: Arc<tokio::sync::Notify>,
}

impl AdmissionClient {
    pub(super) async fn call(&mut self, method: &str, params: Value) -> Value {
        send_rpc(&mut self.writer, &mut self.lines, method, method, params).await
    }

    pub(super) async fn prepare(&self, slot: &PartitionSlot, map: &PartitionMap, token: &str) {
        let response = self.try_prepare(slot, map, token).await.unwrap();
        assert_eq!(response["admission"], true);
    }

    async fn try_prepare(
        &self,
        slot: &PartitionSlot,
        map: &PartitionMap,
        token: &str,
    ) -> Result<Value, CallError> {
        let prepared = PreparedPartition {
            crawl_id: RunId::parse("binding").unwrap(),
            partition: slot.partition,
            run_id: slot.run_id.clone(),
            map: map.clone(),
            initial_seeds: if slot.partition == 0 {
                vec![
                    seed("https://moving.test/first"),
                    seed("https://moving.test/second"),
                ]
            } else {
                Vec::new()
            },
            initial_held_domains: Vec::new(),
        };
        let payload = serde_json::to_value(super::PrepareMemberRequest {
            prepared,
            admission: Some(token.to_owned()),
        })
        .unwrap();
        self.extensions[super::PEER_PREPARE_MEMBER]
            .handle(
                super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                payload,
            )
            .await
    }

    async fn release(&self, id: &RunId, token: &str) -> Result<Value, CallError> {
        self.extensions[super::PEER_RELEASE_MEMBER]
            .handle(
                super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                json!({
                    "run_id": id, "admission": token
                }),
            )
            .await
    }
}

pub(super) fn admission_params(run_id: &RunId, token: &str) -> Value {
    json!({
        "run_id": run_id, "detached": true,
        "seeds": [seed("https://moving.test/first"), seed("https://moving.test/second")],
        "extraction": { "formats": { "text": true } },
        "settings": {
            (super::PARTITION_MEMBER_START_MARKER): token,
            "network": { "resolve": goodfetch_memory_site::resolve(["moving.test"]) },
            "politeness": { "sharing": "run", "domain": { "concurrency": 1, "delay": 0 } }
        }
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Launch {
    Current,
    OlderWorker,
    Rejected,
    LostReleaseReply,
}

#[rstest::rstest]
#[case::all_current(Launch::Current)]
#[case::older_worker(Launch::OlderWorker)]
#[case::failed_admission(Launch::Rejected)]
#[case::lost_release_reply(Launch::LostReleaseReply)]
#[tokio::test]
async fn the_coordinator_releases_only_after_every_partition_starts(#[case] launch: Launch) {
    let map = admission_map();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let starts = Arc::clone(&calls);
    let releases = Arc::clone(&calls);
    let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::new(
        "lead",
        move |method, payload| {
            let run_id = payload["run_id"].as_str().unwrap();
            if method == super::PEER_PREPARE_MEMBER {
                if launch == Launch::OlderWorker && run_id == "binding-p0" {
                    return Ok(json!({"ok":true, "prepared_marker":true}));
                }
                return Ok(json!({"ok":true, "prepared_marker":true, "admission":true}));
            }
            if matches!(
                method,
                super::PEER_RELEASE_MEMBER | super::PEER_UNPREPARE_MEMBER
            ) {
                releases.lock().push((
                    method.to_owned(),
                    run_id.to_owned(),
                    payload["admission"].clone(),
                ));
                if launch == Launch::LostReleaseReply && run_id == "binding-p0" {
                    return Err(CallError::protocol(
                        ProtocolFailure::InternalError,
                        "reply lost",
                    ));
                }
            }
            Ok(json!({"ok":true}))
        },
        move |method, payload| {
            let run_id = payload["run_id"].as_str().unwrap();
            if method != CRAWL_START.name {
                starts
                    .lock()
                    .push((method.to_owned(), run_id.to_owned(), Value::Null));
                return Ok(json!({"ok":true}));
            }
            starts.lock().push((
                method.to_owned(),
                run_id.to_owned(),
                payload["settings"][super::PARTITION_MEMBER_START_MARKER].clone(),
            ));
            if launch == Launch::Rejected && run_id == "binding-p1" {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    "invalid member start",
                ));
            }
            Ok(
                json!({"run_id":run_id, "started_as":"new", "lifecycle":"running", "needs":"foxhound"}),
            )
        },
    ));
    let params =
        serde_json::from_value(json!({"seeds":[seed("https://moving.test/first")]})).unwrap();
    let launched = super::launch_partitions(
        &peer,
        &RunId::parse("binding").unwrap(),
        &map,
        &params,
        BTreeMap::new(),
        "attempt",
        true,
    )
    .await;
    let calls = calls.lock();
    let observed: Vec<_> = calls
        .iter()
        .map(|(op, id, _)| (op.as_str(), id.as_str()))
        .collect();
    if launch == Launch::Rejected {
        let super::LaunchFailure::Rejected(error) = launched.unwrap_err() else {
            panic!("a held Partition never received permission to work");
        };
        assert_eq!(error.code(), ProtocolFailure::InvalidParams.name());
        assert_eq!(
            observed,
            [
                ("crawl.start", "binding-p0"),
                ("crawl.start", "binding-p1"),
                ("partition.unprepare_member", "binding-p0"),
                ("partition.unprepare_member", "binding-p1")
            ]
        );
        assert_eq!(calls[0].2, calls[2].2);
        assert_eq!(calls[1].2, calls[3].2);
    } else if launch == Launch::LostReleaseReply {
        let super::LaunchFailure::Unconfirmed(error) = launched.unwrap_err() else {
            panic!("a released Partition can already have incurred Usage");
        };
        assert_eq!(error.code(), ProtocolFailure::InternalError.name());
        assert_eq!(
            observed,
            [
                ("crawl.start", "binding-p0"),
                ("crawl.start", "binding-p1"),
                ("partition.release_member", "binding-p0"),
                ("partition.release_member", "binding-p1"),
                ("partition.unprepare_member", "binding-p0"),
                ("partition.unprepare_member", "binding-p1")
            ]
        );
        assert_eq!(calls[0].2, calls[4].2);
        assert_eq!(calls[1].2, calls[5].2);
    } else {
        let started = launched.unwrap();
        assert_eq!(started[0].run_id, map.slots[0].run_id);
        assert_eq!(started[1].run_id, map.slots[1].run_id);
        if launch == Launch::OlderWorker {
            assert_eq!(
                observed,
                [
                    ("crawl.start", "binding-p1"),
                    ("crawl.start", "binding-p0"),
                    ("partition.release_member", "binding-p1")
                ]
            );
            assert_eq!(calls[1].2, true);
        } else {
            assert_eq!(
                observed,
                [
                    ("crawl.start", "binding-p0"),
                    ("crawl.start", "binding-p1"),
                    ("partition.release_member", "binding-p0"),
                    ("partition.release_member", "binding-p1")
                ]
            );
            assert_eq!(calls[1].2, calls[3].2);
        }
        assert_eq!(calls[0].2, calls[2].2);
    }
    assert!(calls[0].2.is_string());
}

async fn with_admission_client<F: Future<Output = ()>>(
    scenario: impl FnOnce(AdmissionClient, PartitionMap) -> F,
) {
    with_state_admission_client(|client, _, map, _| scenario(client, map)).await;
}

/// Both member RPCs use the same in-process ledger. Delay the second until
/// the first has had an entire peer opening interval to consume the Limit.
#[tokio::test(start_paused = true)]
async fn a_partition_cannot_spend_the_shared_limit_before_its_sibling_starts() {
    with_admission_client(|mut client, map| async move {
        let limit = client.call("usage.set", json!({
            "scope": "partitioned_crawl", "scope_id": "binding", "usage_kind": "requests", "amount": 1
        })).await;
        assert!(limit.get("result").is_some(), "{limit}");
        let first = &map.slots[0].run_id;
        let second = &map.slots[1].run_id;
        for slot in &map.slots {
            client.prepare(slot, &map, "attempt").await;
        }
        let started = client.call("crawl.start", admission_params(first, "attempt")).await;
        assert_eq!(started["result"]["run_id"], json!(first), "{started}");
        // A replay of both packets must not replace the first waiting driver.
        client.prepare(&map.slots[0], &map, "attempt").await;
        let replay = client.call("crawl.start", admission_params(first, "attempt")).await;
        let early = tokio::time::timeout(Duration::from_secs(10), client.fetched.notified()).await;
        let sibling = client.call("crawl.start", admission_params(second, "attempt")).await;
        assert_eq!(sibling["result"]["run_id"], json!(second), "{sibling}");
        assert!(early.is_err(), "the first Partition already fetched a page");
        for slot in &map.slots {
            client.release(&slot.run_id, "attempt").await.unwrap();
        }
        // The reply to the first release can be lost.
        client.release(first, "attempt").await.unwrap();
        assert_eq!(replay["error"]["data"]["code"], "run_busy", "{replay}");
        let report = client.call("run.report", json!({"run_id":first})).await;
        assert_eq!(report["result"]["usage"]["requests"], 1, "{report}");
        assert_eq!(report["result"]["lifecycle"], "stopped", "{report}");
        client.prepare(&map.slots[0], &map, "exhausted").await;
        let refused = client.call("crawl.start", admission_params(first, "exhausted")).await;
        assert_eq!(refused["error"]["data"]["code"], "limit_reached", "{refused}");
    }).await;
}

#[tokio::test(start_paused = true)]
async fn an_aborted_partition_restart_ignores_the_previous_start_and_release() {
    with_admission_client(|mut client, map| async move {
        let first = &map.slots[0];
        let id = &first.run_id;
        client.prepare(first, &map, "old").await;
        let started = client.call("crawl.start", admission_params(id, "old")).await;
        assert_eq!(started["result"]["started_as"], "new", "{started}");
        let limit = client.call("usage.set", json!({
            "scope": "partitioned_crawl", "scope_id": "binding", "usage_kind": "requests", "amount": 0
        })).await;
        assert!(limit.get("result").is_some(), "{limit}");
        let second = &map.slots[1];
        client.prepare(second, &map, "old").await;
        let refused = client.call("crawl.start", admission_params(&second.run_id, "old")).await;
        assert_eq!(refused["error"]["data"]["code"], "limit_reached", "{refused}");
        let aborted = client.call("run.abort", json!({"run_id":id})).await;
        assert_eq!(aborted["result"]["usage"]["requests"], 0, "{aborted}");
        assert_eq!(aborted["result"]["lifecycle"], "stopped", "{aborted}");
        assert_eq!(aborted["result"]["stop_reason"], json!({"kind":"abort","by":"client"}), "{aborted}");
        client.prepare(first, &map, "new").await;
        let late = client.call("crawl.start", admission_params(id, "old")).await;
        assert_eq!(late["error"]["data"]["code"], "run_busy", "{late}");
        let resumed = client.call("crawl.start", admission_params(id, "new")).await;
        assert_eq!(resumed["result"]["started_as"], "resumed", "{resumed}");
        assert_eq!(client.release(id, "old").await.unwrap_err().code(), "run_busy");
        let waiting = client.call("run.progress", json!({"run_id":id})).await;
        assert_eq!(waiting["result"]["lifecycle"], "running", "{waiting}");
        client.release(id, "new").await.unwrap();
        let stopped = client.call("run.report", json!({"run_id":id})).await;
        assert_eq!(stopped["result"]["lifecycle"], "stopped", "{stopped}");
    }).await;
}

#[tokio::test(start_paused = true)]
async fn a_partition_without_a_release_stops_and_refuses_a_late_release() {
    with_admission_client(|mut client, map| async move {
        let slot = &map.slots[0];
        client.prepare(slot, &map, "lost").await;
        let started = client
            .call("crawl.start", admission_params(&slot.run_id, "lost"))
            .await;
        assert_eq!(started["result"]["started_as"], "new", "{started}");
        tokio::time::advance(super::PREPARED_TTL + Duration::from_secs(1)).await;
        assert_eq!(
            client
                .release(&slot.run_id, "lost")
                .await
                .unwrap_err()
                .code(),
            "run_busy"
        );
        let report = client
            .call("run.report", json!({"run_id":slot.run_id}))
            .await;
        assert_eq!(report["result"]["lifecycle"], "stopped", "{report}");
        assert_eq!(report["result"]["usage"]["requests"], 0, "{report}");
        assert_eq!(
            report["result"]["stop_reason"],
            json!({"kind":"abort","by":"program"}),
            "{report}"
        );
        let id = &slot.run_id;
        client.prepare(slot, &map, "fresh").await;
        let resumed = client
            .call("crawl.start", admission_params(id, "fresh"))
            .await;
        assert_eq!(resumed["result"]["started_as"], "resumed", "{resumed}");
        assert_eq!(
            client.release(id, "lost").await.unwrap_err().code(),
            "run_busy"
        );
        client.release(id, "fresh").await.unwrap();
        let reply = client.call("run.report", json!({"run_id":id})).await;
        assert_eq!(reply["result"]["usage"]["requests"], 2, "{reply}");
        client.prepare(slot, &map, "finished").await;
        let ended = client
            .call("crawl.start", admission_params(id, "finished"))
            .await;
        assert_eq!(ended["result"]["started_as"], "ended", "{ended}");
        assert_eq!(
            client.release(id, "finished").await.unwrap_err().code(),
            "run_busy"
        );
        let unchanged = client.call("run.report", json!({"run_id":id})).await;
        assert_eq!(unchanged["result"]["usage"]["requests"], 2, "{unchanged}");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_partition_waiting_for_admission_preserves_a_requested_pause() {
    with_admission_client(|mut client, map| async move {
        let slot = &map.slots[0];
        client.prepare(slot, &map, "pause").await;
        let start = client
            .call("crawl.start", admission_params(&slot.run_id, "pause"))
            .await;
        assert_eq!(start["result"]["started_as"], "new", "{start}");
        let report = client
            .call("run.pause", json!({"run_id":slot.run_id}))
            .await;
        assert_eq!(report["result"]["stop_reason"]["kind"], "pause", "{report}");
        assert_eq!(report["result"]["usage"]["requests"], 0, "{report}");
        assert_eq!(
            client
                .release(&slot.run_id, "pause")
                .await
                .unwrap_err()
                .code(),
            "run_busy"
        );
    })
    .await;
}

struct MemberCall {
    method: String,
    params: Value,
    answer: tokio::sync::oneshot::Sender<Result<Value, CallError>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StartReply {
    Confirmed,
    LostRelease,
    LostOlderStart,
    LimitReached,
    Replaced,
}

async fn has_crawl(env: &TestEnv, crawl_id: &str) -> bool {
    let (owner, store) = inline_store_at(env.home().join("0.1").join(crate::store::STORE.file()));
    let record = crate::store::load_record(&store, &RunId::parse(crawl_id).unwrap())
        .await
        .unwrap();
    owner.stop().await;
    record.is_some()
}

async fn has_binding(env: &TestEnv) -> bool {
    has_crawl(env, "binding").await
}

async fn member_answer(
    client: &mut AdmissionClient,
    method: &str,
    params: Value,
) -> Result<Value, CallError> {
    if let Some(handler) = client.extensions.get(method) {
        return handler
            .handle(
                super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                params,
            )
            .await;
    }
    let reply = client.call(method, params).await;
    if let Some(error) = reply.get("error") {
        return Err(CallError::from_wire(
            serde_json::from_value(error.clone()).unwrap(),
        ));
    }
    Ok(reply["result"].clone())
}

async fn serve_admission_member(
    member: &str,
    mut requests: tokio::sync::mpsc::Receiver<MemberCall>,
    reply: Option<StartReply>,
) -> (bool, Value, Value) {
    let env = TestEnv::new();
    let fetched = Arc::new(tokio::sync::Notify::new());
    let observed = Arc::clone(&fetched);
    let site = MemorySite::new(move |_: &Url| {
        observed.notify_one();
        Page::html("<html><body>local</body></html>")
    });
    let runtime = CrawlRuntime::new(site.tiers(), Sinks::new());
    let (engine, mut dependencies, extensions) =
        build_test_engine(&env, &runtime, Arc::new(ScriptedPeer::ok(member)), 778);
    dependencies.clock = Clock::paused(env.start_time());
    let (network, dialer) = transport::in_memory();
    let driver = async {
        let (writer, lines) = connect_and_hello(dialer).await;
        let mut client = AdmissionClient {
            writer,
            lines,
            extensions,
            fetched,
        };
        if let Some(reply) = reply {
            let amount = u64::from(reply != StartReply::LimitReached);
            let limit = client.call("usage.set", json!({
                "scope":"partitioned_crawl", "scope_id":"binding", "usage_kind":"requests", "amount":amount
            })).await;
            assert!(limit.get("result").is_some(), "{limit}");
        }
        let mut delivered = false;
        let legacy = reply == Some(StartReply::LostOlderStart);
        let activation = if legacy {
            CRAWL_START.name
        } else {
            super::PEER_RELEASE_MEMBER
        };
        let id = if reply.is_some() {
            "binding-p1"
        } else {
            "binding-p0"
        };
        let mut prepared = Value::Null;
        while let Some(MemberCall {
            method,
            mut params,
            answer,
        }) = requests.recv().await
        {
            if legacy && method == super::PEER_PREPARE_MEMBER {
                // An earlier member ignores the admission offer and starts immediately.
                params.as_object_mut().unwrap().remove("admission");
            }
            if reply == Some(StartReply::Replaced) {
                if method == super::PEER_PREPARE_MEMBER {
                    prepared = params.clone();
                } else if method == activation {
                    let paused = client.call("run.pause", json!({"run_id":id})).await;
                    assert_eq!(paused["result"]["stop_reason"]["kind"], "pause");
                    prepared["admission"] = json!("next");
                    member_answer(&mut client, super::PEER_PREPARE_MEMBER, prepared.take())
                        .await
                        .unwrap();
                    let resumed = client
                        .call(
                            "crawl.start",
                            admission_params(&RunId::parse(id).unwrap(), "next"),
                        )
                        .await;
                    assert_eq!(resumed["result"]["started_as"], "resumed", "{resumed}");
                }
            }
            let mut response = member_answer(&mut client, &method, params).await;
            if reply == Some(StartReply::Replaced)
                && matches!(method.as_str(), "run.abort" | super::PEER_UNPREPARE_MEMBER)
            {
                // Release directly after the stale rollback. Waiting for the
                // aggregate report would first wait for this driver to finish.
                let id = RunId::parse(id).unwrap();
                client.release(&id, "next").await.unwrap();
                assert_eq!(response.as_ref().unwrap()["removed"], false);
                delivered = true;
            }
            if method == activation
                && reply.is_some_and(|r| r != StartReply::Replaced)
                && !delivered
            {
                assert!(response.is_ok(), "{response:?}");
                let report = client.call("run.report", json!({"run_id":id})).await;
                assert_eq!(report["result"]["usage"]["requests"], 1, "{report}");
                assert!(has_binding(&env).await);
                client.fetched.notified().await;
                delivered = true;
                if reply != Some(StartReply::Confirmed) {
                    response = Err(CallError::new(
                        &goodfetch_protocol::group::GROUP_MEMBER_UNREACHABLE,
                        "link closed before its answer",
                        &(),
                    ));
                }
            }
            answer.send(response).unwrap();
        }
        assert_eq!(
            delivered,
            reply.is_some_and(|r| r != StartReply::LimitReached)
        );
        let report = client.call("run.report", json!({"run_id":id})).await;
        let ledger = client.call("usage.list", json!({})).await;
        (report, ledger)
    };
    let (served, (report, ledger)) = tokio::join!(
        engine.run_attached(Network::InMemory(network), dependencies),
        driver
    );
    served.unwrap();
    (has_binding(&env).await, report, ledger)
}

async fn read_crawl_report(lead: &TestEnv, peer: Arc<dyn GroupPeer>, crawl_id: &str) -> Value {
    let (engine, mut dependencies, _) =
        build_test_engine(lead, &CrawlRuntime::default(), peer, 779);
    dependencies.clock = Clock::paused(lead.start_time());
    let (network, dialer) = transport::in_memory();
    let driver = async {
        let (mut writer, mut lines) = connect_and_hello(dialer).await;
        send_rpc(
            &mut writer,
            &mut lines,
            "report",
            "run.report",
            json!({ "run_id": crawl_id }),
        )
        .await
    };
    let (served, report) = tokio::join!(
        engine.run_attached(Network::InMemory(network), dependencies),
        driver
    );
    served.unwrap();
    report
}

async fn read_binding(lead: &TestEnv, peer: Arc<dyn GroupPeer>, start: bool) -> (Value, Value) {
    if !start {
        return (Value::Null, read_crawl_report(lead, peer, "binding").await);
    }
    let (engine, mut dependencies, _) =
        build_test_engine(lead, &CrawlRuntime::default(), peer, 779);
    dependencies.clock = Clock::paused(lead.start_time());
    let (network, dialer) = transport::in_memory();
    let driver = async {
        let (mut writer, mut lines) = connect_and_hello(dialer).await;
        let mut params = admission_params(&RunId::parse("binding").unwrap(), "unused");
        params["settings"]
            .as_object_mut()
            .unwrap()
            .remove(super::PARTITION_MEMBER_START_MARKER);
        params["partitions"] = json!(2);
        let started = send_rpc(&mut writer, &mut lines, "start", "crawl.start", params).await;
        let report = send_rpc(
            &mut writer,
            &mut lines,
            "report",
            "run.report",
            json!({"run_id":"binding"}),
        )
        .await;
        (started, report)
    };
    let (served, result) = tokio::join!(
        engine.run_attached(Network::InMemory(network), dependencies),
        driver
    );
    served.unwrap();
    result
}

#[rstest::rstest]
#[case::confirmed(StartReply::Confirmed)]
#[case::unconfirmed(StartReply::LostRelease)]
#[case::older_member(StartReply::LostOlderStart)]
#[case::exhausted(StartReply::LimitReached)]
#[case::replacement(StartReply::Replaced)]
#[tokio::test(start_paused = true)]
async fn spent_partition_usage_survives_the_release_reply(#[case] reply: StartReply) {
    let lead = TestEnv::new();
    let (a, receiver_a) = tokio::sync::mpsc::channel(8);
    let (b, receiver_b) = tokio::sync::mpsc::channel(8);
    let workers = BTreeMap::from([("worker-a".to_owned(), a), ("worker-b".to_owned(), b)]);
    let mut topology = ScriptedPeer::ok("lead").with_eligible(
        workers
            .keys()
            .map(|member| MemberRoute {
                member: member.clone(),
                peer_address: format!("{member}:9671"),
                advertise_url: None,
            })
            .collect(),
    );
    topology.workers = workers;
    let peer: Arc<dyn GroupPeer> = Arc::new(topology);
    let coordinator = async {
        let (start, report) = read_binding(&lead, Arc::clone(&peer), true).await;
        let saved = has_binding(&lead).await;
        let (_, reopened) = read_binding(&lead, peer, false).await;
        (start, saved, report, reopened)
    };
    let ((start, saved, report, reopened), (saved_a, sibling, _), (saved_b, member, ledger)) = tokio::join!(
        coordinator,
        serve_admission_member("worker-a", receiver_a, None),
        serve_admission_member("worker-b", receiver_b, Some(reply))
    );
    if reply == StartReply::LimitReached {
        assert_eq!(start["error"]["data"]["code"], "limit_reached", "{start}");
        assert_eq!(
            sibling["result"]["stop_reason"],
            json!({"kind":"abort","by":"program"})
        );
        assert_eq!(sibling["result"]["usage"]["requests"], 0);
        assert!(!saved && !saved_a && !saved_b);
        assert_eq!(ledger["result"]["limits"][0]["charged"], 0, "{ledger}");
        assert_eq!(report["error"]["data"]["code"], "run_not_found", "{report}");
        assert_eq!(
            reopened["error"]["data"]["code"], "run_not_found",
            "{reopened}"
        );
        return;
    }
    assert_eq!(member["result"]["usage"]["requests"], 1, "{member}");
    assert_eq!(ledger["result"]["limits"][0]["charged"], 1, "{ledger}");
    assert_eq!(ledger["result"]["limits"][0]["held"], 0, "{ledger}");
    assert_eq!(ledger["result"]["limits"][0]["left"], 0, "{ledger}");
    if reply == StartReply::Replaced {
        assert_eq!(start["error"]["data"]["code"], "run_busy", "{start}");
        assert_eq!(start["error"]["data"]["run_id"], "binding", "{start}");
        assert_eq!(
            start["error"]["data"]["partition_run_id"], "binding-p1",
            "{start}"
        );
        assert_eq!(start["error"]["data"]["retryable"], false, "{start}");
    } else if reply != StartReply::Confirmed {
        assert_eq!(
            start["error"]["data"]["code"], "group_member_unreachable",
            "{start}"
        );
        assert_eq!(start["error"]["data"]["run_id"], "binding", "{start}");
        assert_eq!(start["error"]["data"]["retryable"], false, "{start}");
    } else {
        assert_eq!(start["result"]["run_id"], "binding", "{start}");
    }
    assert!(
        saved && saved_a && saved_b,
        "saved lead={saved} A={saved_a} B={saved_b}, usage={}, ledger={ledger}, start={start}, report={report}, reopened={reopened}",
        member["result"]["usage"]["requests"]
    );
    assert_eq!(report["result"]["usage"]["requests"], 1, "{report}");
    assert_eq!(reopened["result"]["usage"]["requests"], 1, "{reopened}");
}

#[tokio::test(start_paused = true)]
async fn another_start_cannot_retire_a_running_partitions_forwarder() {
    with_admission_client(|mut client, map| async move {
        let slot = &map.slots[0];
        let id = &slot.run_id;
        client.prepare(slot, &map, "original").await;
        let mut params = admission_params(id, "original");
        params["settings"]["politeness"]["domain"]["delay"] = json!(10000);
        let start = client.call("crawl.start", params.clone()).await;
        assert_eq!(start["result"]["started_as"], "new", "{start}");
        client.release(id, "original").await.unwrap();
        client.fetched.notified().await;
        let status = |client: &AdmissionClient| {
            client.extensions[super::PEER_FORWARD_STATUS].handle(
                super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)), json!({"run_id":id})
            )
        };
        status(&client).await.unwrap();
        client.release(id, "original").await.unwrap();
        let before = client.call("run.progress", json!({"run_id":id})).await;
        assert_eq!(before["result"]["lifecycle"], "running", "{before}");

        let prepare = client.try_prepare(slot, &map, "contender").await;
        params["settings"][super::PARTITION_MEMBER_START_MARKER] = json!("contender");
        let duplicate = client.call("crawl.start", params).await;
        let live = client.call("run.progress", json!({"run_id":id})).await;
        let forwarder = status(&client).await;
        let replay = client.release(id, "original").await;
        let end = client.call("run.report", json!({"run_id":id})).await;
        assert_eq!(live["result"]["lifecycle"], "running", "{live}");
        assert!(forwarder.is_ok() && replay.is_ok(),
            "duplicate={duplicate}, live={}, forward status={forwarder:?}, original release={replay:?}, final requests={}",
            live["result"]["lifecycle"], end["result"]["usage"]["requests"]);
        assert_eq!(end["result"]["usage"]["requests"], 2, "{end}");
        assert_eq!(prepare.unwrap_err().code(), "run_in_use");
        assert_eq!(duplicate["error"]["data"]["code"], "run_busy", "{duplicate}");
    }).await;
}

#[tokio::test(start_paused = true)]
async fn an_idle_check_cannot_authorize_overwriting_a_later_start() {
    let state = State::new(CrawlRuntime::default());
    let map = admission_map();
    let id = map.slots[0].run_id.clone();
    let prepared = PreparedPartition {
        crawl_id: RunId::parse("binding").unwrap(),
        partition: 0,
        run_id: id.clone(),
        map,
        initial_seeds: Vec::new(),
        initial_held_domains: Vec::new(),
    };
    let ticket = |token: &str| {
        Some(super::StartTicket {
            sender: "lead".to_owned(),
            epoch: LeadEpoch::new(1),
            token: token.to_owned(),
        })
    };
    // The contender's folder read completed before the other start opened.
    let previous = state.admitted_ticket(&id);
    assert!(state.live_folder(&id).await.is_none());
    state
        .insert_prepared(prepared.clone(), ticket("owner"), None)
        .unwrap();
    let (_, _, opening) = state.take_prepared(&id, Some("owner")).unwrap();
    tokio::time::advance(super::PREPARED_TTL).await;
    let contend = || state.insert_prepared(prepared.clone(), ticket("stale"), previous.as_ref());
    assert_eq!(contend().unwrap_err().code(), "run_busy");
    assert!(opening.admitted(state.monotonic_now()));
    assert_eq!(contend().unwrap_err().code(), "run_busy");
}

#[tokio::test(start_paused = true)]
async fn a_delayed_cleanup_cannot_cancel_another_accepted_preparation() {
    with_admission_client(|mut client, map| async move {
        let slot = &map.slots[0];
        let id = &slot.run_id;
        client.prepare(slot, &map, "old").await;
        let contender = client.try_prepare(slot, &map, "fresh").await;
        let cleanup = |ticket: &str| {
            client.extensions[super::PEER_UNPREPARE_MEMBER].handle(
                super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                json!({"run_id":id, "admission":ticket}),
            )
        };
        assert_eq!(cleanup("old").await.unwrap()["removed"], true);
        client.prepare(slot, &map, "fresh").await;
        let wrong_epoch = client.extensions[super::PEER_UNPREPARE_MEMBER]
            .handle(
                super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(2)),
                json!({"run_id":id, "admission":"fresh"}),
            )
            .await
            .unwrap();
        assert_eq!(wrong_epoch["removed"], false);
        let wrong_sender = client.extensions[super::PEER_UNPREPARE_MEMBER]
            .handle(
                super::test_support::test_ext_ctx("another".to_owned(), LeadEpoch::new(1)),
                json!({"run_id":id, "admission":"fresh"}),
            )
            .await
            .unwrap();
        assert_eq!(wrong_sender["removed"], false);
        let cleanup = cleanup("old").await.unwrap();
        let reply = client
            .call("crawl.start", admission_params(id, "fresh"))
            .await;
        assert_eq!(
            reply["result"]["started_as"], "new",
            "cleanup={cleanup}, start={reply}"
        );
        assert_eq!(cleanup["removed"], false);
        assert_eq!(contender.unwrap_err().code(), "run_busy");
        client.release(id, "fresh").await.unwrap();
        let report = client.call("run.report", json!({"run_id":id})).await;
        assert_eq!(report["result"]["usage"]["requests"], 2, "{report}");
    })
    .await;
}

fn partitioned_start_params(delay_ms: u64) -> Value {
    let mut params = admission_params(&RunId::parse("binding").unwrap(), "unused");
    params["settings"]
        .as_object_mut()
        .unwrap()
        .remove(super::PARTITION_MEMBER_START_MARKER);
    params["settings"]["politeness"]["domain"]["delay"] = json!(delay_ms);
    params["partitions"] = json!(2);
    params
}

fn two_worker_topology() -> (
    Arc<dyn GroupPeer>,
    tokio::sync::mpsc::Receiver<MemberCall>,
    tokio::sync::mpsc::Receiver<MemberCall>,
) {
    let (a_tx, a_rx) = tokio::sync::mpsc::channel(16);
    let (b_tx, b_rx) = tokio::sync::mpsc::channel(16);
    let workers = BTreeMap::from([("worker-a".to_owned(), a_tx), ("worker-b".to_owned(), b_tx)]);
    let mut topology = ScriptedPeer::ok("lead").with_eligible(
        workers
            .keys()
            .map(|member| MemberRoute {
                member: member.clone(),
                peer_address: format!("{member}:9671"),
                advertise_url: None,
            })
            .collect(),
    );
    topology.workers = workers;
    (Arc::new(topology), a_rx, b_rx)
}

async fn run_member_engine_in<R, F, Fut>(
    env: &TestEnv,
    member: &str,
    seed: u64,
    first_fetched: Option<Arc<tokio::sync::Notify>>,
    drive: F,
) -> R
where
    F: FnOnce(AdmissionClient) -> Fut,
    Fut: Future<Output = R>,
{
    let fetched = Arc::new(tokio::sync::Notify::new());
    let observed = Arc::clone(&fetched);
    let fetch_count = Arc::new(Mutex::new(0_usize));
    let site = MemorySite::new(move |_: &Url| {
        observed.notify_one();
        if let Some(notify) = &first_fetched {
            let mut count = fetch_count.lock();
            if *count == 0 {
                notify.notify_one();
            }
            *count += 1;
        }
        Page::html("<html><body>worker</body></html>")
    });
    let runtime = CrawlRuntime::new(site.tiers(), Sinks::new());
    let (engine, mut dependencies, extensions) =
        build_test_engine(env, &runtime, Arc::new(ScriptedPeer::ok(member)), seed);
    dependencies.clock = Clock::paused(env.start_time());
    let (network, dialer) = transport::in_memory();
    let driver = async {
        let (writer, lines) = connect_and_hello(dialer).await;
        drive(AdmissionClient {
            writer,
            lines,
            extensions,
            fetched,
        })
        .await
    };
    let (served, outcome) = tokio::join!(
        engine.run_attached(Network::InMemory(network), dependencies),
        driver
    );
    served.unwrap();
    outcome
}

async fn run_member_engine<R, F, Fut>(
    member: &str,
    seed: u64,
    first_fetched: Option<Arc<tokio::sync::Notify>>,
    drive: F,
) -> (bool, R)
where
    F: FnOnce(AdmissionClient) -> Fut,
    Fut: Future<Output = R>,
{
    let env = TestEnv::new();
    let outcome = run_member_engine_in(&env, member, seed, first_fetched, drive).await;
    (has_binding(&env).await, outcome)
}

async fn serve_member_calls(
    client: &mut AdmissionClient,
    rx: &mut tokio::sync::mpsc::Receiver<MemberCall>,
) {
    while let Some(MemberCall {
        method,
        params,
        answer,
    }) = rx.recv().await
    {
        let resp = member_answer(client, &method, params).await;
        answer.send(resp).unwrap();
    }
}

#[rstest::rstest]
#[case::sequential(false)]
#[case::delayed_unprepare_race(true)]
#[tokio::test(start_paused = true)]
async fn delayed_unprepare_and_unregister_cannot_erase_committed_replacement_start(
    #[case] delay_unprepare: bool,
) {
    let lead = TestEnv::new();
    let (peer, mut a_rx, mut b_rx) = two_worker_topology();

    let a_unprepared = Arc::new(tokio::sync::Notify::new());
    let b_unprepare_held = Arc::new(tokio::sync::Notify::new());
    let b_first_fetched = Arc::new(tokio::sync::Notify::new());
    let release_held_unprepare = Arc::new(tokio::sync::Notify::new());
    let check_b_after_start1 = Arc::new(tokio::sync::Notify::new());
    let b_checked_after_start1 = Arc::new(tokio::sync::Notify::new());

    let worker_a = {
        let a_unprepared = Arc::clone(&a_unprepared);
        run_member_engine("worker-a", 901, None, move |mut client| async move {
            let mut first_unprepare_seen = false;
            while let Some(MemberCall {
                method,
                params,
                answer,
            }) = a_rx.recv().await
            {
                let resp = member_answer(&mut client, &method, params).await;
                if method == super::PEER_UNPREPARE_MEMBER && !first_unprepare_seen {
                    first_unprepare_seen = true;
                    assert_eq!(resp.as_ref().unwrap()["removed"], true, "{resp:?}");
                    a_unprepared.notify_one();
                }
                answer.send(resp).unwrap();
            }
        })
    };

    let worker_b = {
        let b_unprepare_held = Arc::clone(&b_unprepare_held);
        let release_held_unprepare = Arc::clone(&release_held_unprepare);
        let check_b_after_start1 = Arc::clone(&check_b_after_start1);
        let b_checked_after_start1 = Arc::clone(&b_checked_after_start1);
        run_member_engine(
            "worker-b",
            902,
            Some(Arc::clone(&b_first_fetched)),
            move |mut client| async move {
                let limit = client
                    .call(
                        "usage.set",
                        json!({
                            "scope":"partitioned_crawl", "scope_id":"binding",
                            "usage_kind":"requests", "amount":2
                        }),
                    )
                    .await;
                assert!(limit.get("result").is_some(), "{limit}");

                let mut failed_first_prepare = false;
                let mut held_unprepare: Option<MemberCall> = None;
                let mut held_once = false;
                let mut held_unprepare_removed: Option<Value> = None;
                let mut forward_status_before: Option<Result<Value, CallError>> = None;
                let mut forward_status_after: Option<Result<Value, CallError>> = None;

                loop {
                    tokio::select! {
                        call = b_rx.recv() => {
                            let Some(call) = call else { break; };
                            if !failed_first_prepare && call.method == super::PEER_PREPARE_MEMBER {
                                failed_first_prepare = true;
                                call.answer
                                    .send(Err(CallError::new(
                                        &goodfetch_protocol::group::GROUP_MEMBER_UNREACHABLE,
                                        "transient link drop before worker-b prepared",
                                        &(),
                                    )))
                                    .unwrap();
                                continue;
                            }
                            if delay_unprepare
                                && !held_once
                                && call.method == super::PEER_UNPREPARE_MEMBER
                            {
                                held_once = true;
                                held_unprepare = Some(call);
                                b_unprepare_held.notify_one();
                                continue;
                            }
                            let resp = member_answer(&mut client, &call.method, call.params).await;
                            call.answer.send(resp).unwrap();
                        }
                        () = release_held_unprepare.notified(), if held_unprepare.is_some() => {
                            forward_status_before = Some(
                                client.extensions[super::PEER_FORWARD_STATUS]
                                    .handle(super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)), json!({"run_id":"binding-p1"}))
                                    .await
                            );
                            let held = held_unprepare.take().unwrap();
                            let resp = member_answer(&mut client, &held.method, held.params).await;
                            held_unprepare_removed = resp.as_ref().ok().cloned();
                            held.answer.send(resp).unwrap();
                        }
                        () = check_b_after_start1.notified() => {
                            forward_status_after = Some(
                                client.extensions[super::PEER_FORWARD_STATUS]
                                    .handle(super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)), json!({"run_id":"binding-p1"}))
                                    .await
                            );
                            b_checked_after_start1.notify_one();
                        }
                    }
                }
                let report = client
                    .call("run.report", json!({"run_id":"binding-p1"}))
                    .await;
                let ledger = client.call("usage.list", json!({})).await;
                (
                    report,
                    ledger,
                    held_unprepare_removed,
                    forward_status_before,
                    forward_status_after,
                )
            },
        )
    };

    let coordinator = async {
        let (engine, mut dependencies, _) =
            build_test_engine(&lead, &CrawlRuntime::default(), Arc::clone(&peer), 903);
        dependencies.clock = Clock::paused(lead.start_time());
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let (mut writer, mut lines) = connect_and_hello(dialer).await;
            let params = partitioned_start_params(10_000);
            write_rpc(&mut writer, "start1", "crawl.start", params.clone()).await;

            let (start1, start2, progress_before) = if delay_unprepare {
                a_unprepared.notified().await;
                b_unprepare_held.notified().await;

                write_rpc(&mut writer, "start2", "crawl.start", params).await;
                let start2 = read_rpc_id(&mut lines, "start2").await;
                assert_eq!(start2["result"]["run_id"], "binding", "{start2}");

                b_first_fetched.notified().await;
                let progress_before = send_rpc(
                    &mut writer,
                    &mut lines,
                    "progress_before",
                    "run.progress",
                    json!({"run_id":"binding"}),
                )
                .await;

                release_held_unprepare.notify_one();
                let start1 = read_rpc_id(&mut lines, "start1").await;
                check_b_after_start1.notify_one();
                b_checked_after_start1.notified().await;
                (start1, start2, progress_before)
            } else {
                let start1 = read_rpc_id(&mut lines, "start1").await;
                let start2 =
                    send_rpc(&mut writer, &mut lines, "start2", "crawl.start", params).await;
                assert_eq!(start2["result"]["run_id"], "binding", "{start2}");
                b_first_fetched.notified().await;
                let progress_before = send_rpc(
                    &mut writer,
                    &mut lines,
                    "progress_before",
                    "run.progress",
                    json!({"run_id":"binding"}),
                )
                .await;
                (start1, start2, progress_before)
            };

            let report_after = send_rpc(
                &mut writer,
                &mut lines,
                "report_after",
                "run.report",
                json!({"run_id":"binding"}),
            )
            .await;
            (start1, start2, progress_before, report_after)
        };
        let (served, res) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            driver
        );
        served.unwrap();
        let saved_lead = has_binding(&lead).await;
        let (_, reopened) = read_binding(&lead, peer, false).await;
        (res, saved_lead, reopened)
    };

    let (
        ((start1, start2, progress_before, report_after), saved_lead, reopened),
        (saved_a, ()),
        (
            saved_b,
            (
                member_b_report,
                ledger_b,
                held_unprepare_removed,
                forward_status_before,
                forward_status_after,
            ),
        ),
    ) = tokio::join!(coordinator, worker_a, worker_b);

    assert_eq!(
        start1["error"]["data"]["code"], "group_member_unreachable",
        "{start1}"
    );
    assert_eq!(start2["result"]["run_id"], "binding", "{start2}");
    assert_eq!(
        progress_before["result"]["lifecycle"], "running",
        "{progress_before}"
    );
    assert_eq!(
        member_b_report["result"]["usage"]["requests"], 2,
        "{member_b_report}"
    );
    assert_eq!(ledger_b["result"]["limits"][0]["charged"], 2, "{ledger_b}");
    assert_eq!(ledger_b["result"]["limits"][0]["held"], 0, "{ledger_b}");
    assert_eq!(ledger_b["result"]["limits"][0]["left"], 0, "{ledger_b}");
    if delay_unprepare {
        assert_eq!(held_unprepare_removed.as_ref().unwrap()["removed"], false);
        assert!(forward_status_before.as_ref().unwrap().is_ok());
        assert!(
            forward_status_after.as_ref().unwrap().is_ok(),
            "delayed unregister killed replacement live forwarder: {forward_status_after:?}"
        );
    }
    assert!(
        saved_lead && saved_a && saved_b,
        "delayed unregister erased binding: lead={saved_lead} a={saved_a} b={saved_b}"
    );
    assert_eq!(
        report_after["result"]["usage"]["requests"], 2,
        "{report_after}"
    );
    assert_eq!(reopened["result"]["usage"]["requests"], 2, "{reopened}");
}

#[tokio::test(start_paused = true)]
async fn failed_start_unregister_refuses_active_replacement_and_live_forwarder() {
    let (saved, ()) = run_member_engine("lead", 904, None, |mut client| async move {
        let map = admission_map();
        let slot = &map.slots[0];
        let id = &slot.run_id;
        let mut initial =
            PartitionedCrawlRecord::from_map(RunId::parse("binding").unwrap(), map.clone(), 42);
        initial.start_token = Some("attempt-1".to_owned());
        client.extensions[super::PEER_REGISTER]
            .handle(
                super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                serde_json::to_value(&initial).unwrap(),
            )
            .await
            .unwrap();

        // A replacement ticket prepares, opens, and releases WITHOUT re-running PEER_REGISTER
        // (simulating reordered/local replacement); a delayed guarded unregister for `attempt-1`
        // must refuse across Prepared, Waiting, and Released/live-forwarder phases.
        let try_stale_unregister = |client: &AdmissionClient| {
            client.extensions[super::PEER_UNREGISTER].handle(
                super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                json!({
                    "crawl_id": "binding",
                    "expected_created_at": 42,
                    "expected_start_token": "attempt-1"
                }),
            )
        };

        client.prepare(slot, &map, "attempt-2").await;
        assert_eq!(
            try_stale_unregister(&client).await.unwrap()["removed"],
            false
        );

        let mut params = admission_params(id, "attempt-2");
        params["settings"]["politeness"]["domain"]["delay"] = json!(10_000);
        let started = client.call("crawl.start", params).await;
        assert_eq!(started["result"]["started_as"], "new", "{started}");
        assert_eq!(
            try_stale_unregister(&client).await.unwrap()["removed"],
            false
        );

        client.release(id, "attempt-2").await.unwrap();
        client.fetched.notified().await;
        assert_eq!(
            try_stale_unregister(&client).await.unwrap()["removed"],
            false
        );

        let fwd = client.extensions[super::PEER_FORWARD_STATUS]
            .handle(
                super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                json!({"run_id": id}),
            )
            .await;
        assert!(
            fwd.is_ok(),
            "stale unregister killed live replacement forwarder: {fwd:?}"
        );
        let report = client.call("run.report", json!({"run_id": id})).await;
        assert_eq!(report["result"]["usage"]["requests"], 2, "{report}");
    })
    .await;
    assert!(saved, "SQLite registration must survive stale unregister");
}

async fn with_state_admission_client_policy<F: Future<Output = ()>>(
    blocking: BlockingPolicy,
    scenario: impl FnOnce(AdmissionClient, Arc<State>, PartitionMap, CallContext) -> F,
) {
    let env = TestEnv::new();
    let fetched = Arc::new(tokio::sync::Notify::new());
    let request = Arc::clone(&fetched);
    let site = MemorySite::new(move |_: &Url| {
        request.notify_one();
        Page::html("<html><body>ok</body></html>")
    });
    let runtime = CrawlRuntime::new(site.tiers(), Sinks::new());
    let state = Arc::new(State::new(runtime.clone()));
    // Only the first usage.list provides the context. Keeping it in the guard
    // would keep the Engine alive while run_attached is draining.
    let (capture, mut captured) = tokio::sync::oneshot::channel();
    let capture = Mutex::new(Some(capture));
    let capture_contrib = goodfetch_engine::Contribution::new("test-context-capture")
        .with_operation_guard(
            &["usage.list"],
            Arc::new(move |_op, _params, _typed, context| {
                if let Some(first) = capture.lock().take() {
                    let _ = first.send(context.clone());
                }
                None
            }),
            || None::<std::future::Ready<Result<(), CallError>>>,
        );
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_frontier::contribution())
        .with(goodfetch_session_pool::contribution())
        .with(goodfetch_dataset::contribution(goodfetch_crawl::url_of))
        .with(goodfetch_crawl::contribution_with(&runtime))
        .with(super::contribution_for_state(&state))
        .with(capture_contrib);
    let extensions = composition.peer_extensions();
    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse("0.1.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let engine = Engine::new(identity, &composition)
        .unwrap()
        .with_group_peer(Arc::new(ScriptedPeer::ok("lead")));
    let clock = match blocking {
        BlockingPolicy::Inline => {
            Clock::paused(std::time::UNIX_EPOCH + Duration::from_secs(1_730_000_000))
        }
        BlockingPolicy::Threads => Clock::system(),
    };
    let dependencies = Dependencies {
        home: Home::new(env.home().to_path_buf()),
        clock,
        entropy: Entropy::seeded(8_854_029_161_722_229),
        blocking,
        run_state_location: RunStateLocation::default(),
        run_state: RunStateOptions::default(),
        politeness: PolitenessOptions::default(),
        environment: BTreeMap::new(),
        keychain: Keychain::absent(),
    };
    let (network, dialer) = transport::in_memory();
    let driver = async move {
        let (writer, lines) = connect_and_hello(dialer).await;
        let map = admission_map();
        let record =
            PartitionedCrawlRecord::from_map(RunId::parse("binding").unwrap(), map.clone(), 1);
        extensions[super::PEER_REGISTER]
            .handle(
                super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                serde_json::to_value(record).unwrap(),
            )
            .await
            .unwrap();
        let mut client = AdmissionClient {
            writer,
            lines,
            extensions,
            fetched,
        };
        let _ = client.call("usage.list", json!({})).await;
        let context = captured
            .try_recv()
            .expect("usage.list reached the operation guard");
        scenario(client, state, map, context).await;
    };
    let (served, ()) = tokio::join!(
        engine.run_attached(Network::InMemory(network), dependencies),
        driver
    );
    served.unwrap();
}

pub(super) async fn with_state_admission_client<F: Future<Output = ()>>(
    scenario: impl FnOnce(AdmissionClient, Arc<State>, PartitionMap, CallContext) -> F,
) {
    with_state_admission_client_policy(BlockingPolicy::Inline, scenario).await;
}

async fn pause_after_first_request(client: &mut AdmissionClient, map: &PartitionMap, token: &str) {
    let slot = &map.slots[0];
    let id = &slot.run_id;
    client.prepare(slot, map, token).await;
    let mut params = admission_params(id, token);
    params["settings"]["fetch"] = json!({ "tier": "http" });
    params["settings"]["politeness"]["domain"]["delay"] = json!(10_000);
    let started = client.call("crawl.start", params).await;
    assert_eq!(started["result"]["started_as"], "new", "{started}");
    client.release(id, token).await.unwrap();
    client.fetched.notified().await;
    wait_for_first_request_settled(client, id).await;
    let paused = client.call("run.pause", json!({"run_id": id})).await;
    assert_eq!(paused["result"]["usage"]["requests"], 1, "{paused}");
    assert_eq!(paused["result"]["stop_reason"]["kind"], "pause", "{paused}");
}

async fn wait_for_first_request_settled(client: &mut AdmissionClient, id: &RunId) {
    let mut progress_params = json!({ "run_id": id });
    for _ in 0..32 {
        let progress = client.call("run.progress", progress_params.clone()).await;
        let done = progress["result"]["requests"]["succeeded"]
            .as_u64()
            .unwrap_or(0)
            + progress["result"]["requests"]["failed"]
                .as_u64()
                .unwrap_or(0);
        if done >= 1 {
            return;
        }
        assert_eq!(
            progress["result"]["last"], false,
            "crawl ended before request #1 completed: {progress}"
        );
        progress_params["after"] = progress["result"]["position"].clone();
    }
    panic!("request #1 did not settle before run.pause");
}

fn standalone_resume_params(id: &RunId) -> Value {
    json!({
        "run_id": id,
        "settings": {
            "fetch": { "tier": "http" },
            "network": { "resolve": goodfetch_memory_site::resolve(["moving.test"]) },
            "politeness": { "sharing": "run", "domain": { "concurrency": 1, "delay": 0 } }
        }
    })
}

fn attach_ticketed_opening_forwarder(
    state: &Arc<State>,
    id: &RunId,
    map: &PartitionMap,
    peer: &Arc<dyn GroupPeer>,
    ctx: &goodfetch_engine::CallContext,
    ticket: &super::StartTicket,
    opening: &mut super::registry::OpeningPartition,
) -> (
    Arc<dyn goodfetch_crawl::partition::PartitionRouter>,
    Arc<super::forwarder::ForwarderHandle>,
) {
    let (router, attached) = state
        .attach_forwarder(
            super::forwarder::ForwarderTarget {
                crawl_id: RunId::parse("binding").unwrap(),
                local_partition: 0,
                local_run_id: id.clone(),
                map: state.live_map_handle(&RunId::parse("binding").unwrap(), map.clone()),
                domain_keys: Arc::new(goodfetch_frontier::DomainKeys::default()),
                run_folder: None,
                durability: super::forwarder::ForwardDurabilityPolicy::default(),
                delivery_deadline: super::forwarder::DEFAULT_FORWARD_DELIVERY_DEADLINE,
            },
            Arc::clone(peer),
            ctx,
            &super::ForwarderFor::Start {
                ticket: Some(ticket.clone()),
                max_replaceable_seq: state.forwarder_seq(),
            },
        )
        .expect("ticketed opening attaches forwarder");
    opening.record_attached(&attached);
    (router, attached)
}

#[tokio::test(start_paused = true)]
async fn dropped_opening_and_stale_admission_cannot_trap_later_run_resume() {
    with_state_admission_client(|mut client, state, map, ctx| async move {
        let slot = &map.slots[0];
        let id = &slot.run_id;
        pause_after_first_request(&mut client, &map, "init").await;

        // Part A: start_prepared_partition attaches StartWaiter on active_forwarders
        // and is dropped/cancelled before transitioning to Waiting.
        client.prepare(slot, &map, "abandoned").await;
        let (_, ticket, mut opening) = state.take_prepared(id, Some("abandoned")).unwrap();
        let ticket = ticket.expect("ticketed start");
        let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::ok("lead"));
        let (_router, attached) =
            attach_ticketed_opening_forwarder(&state, id, &map, &peer, &ctx, &ticket, &mut opening);
        let decision_rx = attached
            .start_waiter()
            .expect("ticketed start attaches StartWaiter")
            .subscribe_decision();
        drop(opening);
        assert_eq!(
            *decision_rx.borrow(),
            super::start_gate::GateDecision::Cancelled,
            "OpeningPartition::drop must cancel its PartitionStartGate"
        );
        assert!(
            !state.release_start(id, &ticket),
            "OpeningPartition::drop must prevent release_start"
        );
        assert!(
            !state.registry.read().active_forwarders.contains_key(id),
            "OpeningPartition::drop must remove its cancellable forwarder from active_forwarders"
        );
        assert!(
            !state
                .active_protected_crawls()
                .contains(&RunId::parse("binding").unwrap()),
            "OpeningPartition::drop must release active_protected_crawls protection"
        );

        // Part B: Even if an orphaned Waiting StartWaiter remains on active_forwarders
        // while prepared is NOT in Opening (e.g. a resumed driver exited early before
        // wait_for_start), standalone run.resume must clear it and NOT inherit it.
        {
            let clock = ctx.engine().clock();
            let orphan_ticket = super::StartTicket {
                sender: "lead".to_owned(),
                epoch: LeadEpoch::new(1),
                token: "orphan".to_owned(),
            };
            let orphan_gate = super::start_gate::PartitionStartGate::new(
                PreparedPartition {
                    crawl_id: RunId::parse("binding").unwrap(),
                    partition: 0,
                    run_id: id.clone(),
                    map: map.clone(),
                    initial_seeds: Vec::new(),
                    initial_held_domains: Vec::new(),
                },
                Some(orphan_ticket),
                clock.now() + super::PREPARED_TTL,
            );
            assert!(orphan_gate.take_prepared().is_some());
            let super::start_gate::AttachOutcome::Hold(waiter) =
                orphan_gate.attach_forwarder(clock.now()).unwrap()
            else {
                panic!("ticketed orphan gate must yield a waiter");
            };
            attached.set_start_waiter(waiter);
            state
                .registry
                .write()
                .active_forwarders
                .insert(id.clone(), Arc::clone(&attached));
        }
        let resumed = client
            .call("run.resume", standalone_resume_params(id))
            .await;
        assert_eq!(resumed["result"]["lifecycle"], "running", "{resumed}");
        assert!(
            attached.start_waiter().is_none(),
            "standalone run.resume must clear stale previous StartWaiter"
        );
        let report = client.call("run.report", json!({"run_id": id})).await;
        assert_eq!(
            report["result"]["usage"]["requests"], 2,
            "standalone run.resume stole orphaned StartWaiter instead of finishing request #2: {report}"
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn run_resume_is_busy_during_opening_and_failed_start_preserves_unrelated_forwarder() {
    with_state_admission_client(|mut client, state, map, ctx| async move {
        let slot = &map.slots[0];
        let id = &slot.run_id;
        pause_after_first_request(&mut client, &map, "init").await;

        client.prepare(slot, &map, "opening").await;
        let (_, _ticket, opening) = state.take_prepared(id, Some("opening")).unwrap();

        let raced = client
            .call(
                "run.resume",
                json!({
                    "run_id": id,
                    "settings": { "crawl": { "domain_keys": { "race.test": "raced-key" } } }
                }),
            )
            .await;
        assert_eq!(
            raced["error"]["data"]["code"], "run_busy",
            "run.resume must be rejected with run_busy while PartitionStartGate opening holds run_id: {raced}"
        );
        let record = state.get_known(&RunId::parse("binding").unwrap()).unwrap();
        assert_ne!(
            state
                .domain_keys_for(&record, id, &serde_json::Map::new())
                .key("https://race.test/p"),
            "raced-key",
            "rejected run.resume must not overwrite cached domain_keys during Opening"
        );
        drop(opening);

        let resumed = client
            .call("run.resume", standalone_resume_params(id))
            .await;
        assert_eq!(resumed["result"]["lifecycle"], "running", "{resumed}");

        // A losing start's cleanup_failed_partition_start scoped to its own handle/ticket
        // must NOT cancel or remove the unrelated live resumed forwarder or its metadata.
        let starter = ctx.engine().task_starter().clone();
        let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::ok("lead"));
        let (losing_handle, _stop_rx) = ForwarderHandle::for_target(
            RunId::parse("binding").unwrap(),
            0,
            id.clone(),
            1024,
            &state,
            &peer,
            starter,
        );
        let losing_ticket = super::StartTicket {
            sender: "lead".to_owned(),
            epoch: LeadEpoch::new(1),
            token: "losing".to_owned(),
        };
        state.cleanup_failed_partition_start(id, &losing_handle, Some(&losing_ticket), &[]);

        let fwd = client.extensions[super::PEER_FORWARD_STATUS]
            .handle(super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)), json!({"run_id": id}))
            .await;
        assert!(
            fwd.is_ok(),
            "scoped cleanup_failed_partition_start disturbed unrelated resumed forwarder: {fwd:?}"
        );
        let report = client.call("run.report", json!({"run_id": id})).await;
        assert_eq!(report["result"]["usage"]["requests"], 2, "{report}");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn unprepare_member_during_opening_cancels_in_flight_start_and_allows_immediate_retry() {
    with_state_admission_client(|mut client, state, map, ctx| async move {
        let slot = &map.slots[0];
        let id = &slot.run_id;
        client.prepare(slot, &map, "t1").await;
        let (_, ticket, opening) = state.take_prepared(id, Some("t1")).unwrap();
        let ticket = ticket.expect("ticketed start");

        // Wrong ticket during Opening must be a no-op.
        let wrong = client.extensions[super::PEER_UNPREPARE_MEMBER]
            .handle(
                super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                json!({"run_id": id, "admission": "wrong"}),
            )
            .await
            .unwrap();
        assert_eq!(wrong["removed"], false, "{wrong}");

        // Matching ticket during Opening must mark cancelled and return removed=true.
        let cancelled = client.extensions[super::PEER_UNPREPARE_MEMBER]
            .handle(
                super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                json!({"run_id": id, "admission": "t1"}),
            )
            .await
            .unwrap();
        assert_eq!(
            cancelled["removed"], true,
            "unprepare_member during OpeningCancellable must cancel and return removed=true: {cancelled}"
        );
        // Second identical unprepare is idempotent (removed=false).
        let second = client.extensions[super::PEER_UNPREPARE_MEMBER]
            .handle(
                super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                json!({"run_id": id, "admission": "t1"}),
            )
            .await
            .unwrap();
        assert_eq!(second["removed"], false, "{second}");

        // Finishing the cancelled Opening must report cancelled and clear prepared[run_id]
        // instead of transitioning into Waiting(now + 60s).
        let _ = ticket;
        assert!(
            !opening.admitted(state.monotonic_now()),
            "cancelled Opening must not transition to Waiting"
        );
        assert!(
            !state.registry.read().prepared.contains_key(id),
            "cancelled Opening must clear prepared[run_id] instead of entering Waiting(60s)"
        );

        // Immediate retry at t + 0ms (no clock advance) must succeed cleanly.
        client.prepare(slot, &map, "t2").await;
        let mut params = admission_params(id, "t2");
        params["settings"]["fetch"] = json!({ "tier": "http" });
        params["settings"]["politeness"]["domain"]["delay"] = json!(10_000);
        let started = client.call("crawl.start", params).await;
        assert_eq!(started["result"]["started_as"], "new", "{started}");
        client.release(id, "t2").await.unwrap();
        client.fetched.notified().await;
        wait_for_first_request_settled(&mut client, id).await;
        let paused = client.call("run.pause", json!({"run_id": id})).await;
        assert_eq!(paused["result"]["usage"]["requests"], 1, "{paused}");

        // Part B: Unprepare during Opening AFTER a forwarder holds StartWaiter
        // cancels the gate immediately, and a StartResume forwarder clones the
        // same gate's waiter and observes Cancelled instead of running unheld.
        client.prepare(slot, &map, "t3").await;
        let (_, ticket3, mut opening3) = state.take_prepared(id, Some("t3")).unwrap();
        let ticket3 = ticket3.expect("ticketed start");
        let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::ok("lead"));
        let (_router3, attached) = attach_ticketed_opening_forwarder(
            &state,
            id,
            &map,
            &peer,
            &ctx,
            &ticket3,
            &mut opening3,
        );
        let decision_rx3 = attached
            .start_waiter()
            .expect("attached start waiter present")
            .subscribe_decision();
        let cancelled3 = client.extensions[super::PEER_UNPREPARE_MEMBER]
            .handle(
                super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                json!({"run_id": id, "admission": "t3"}),
            )
            .await
            .unwrap();
        assert_eq!(cancelled3["removed"], true, "{cancelled3}");
        assert_eq!(
            *decision_rx3.borrow(),
            super::start_gate::GateDecision::Cancelled,
            "unprepare_member during Opening must cancel PartitionStartGate immediately"
        );
        assert!(
            !state.release_start(id, &ticket3),
            "unprepare_member during Opening must block release_start"
        );
        let (_resumed_router, resumed_handle) = state
            .attach_forwarder(
                super::forwarder::ForwarderTarget {
                    crawl_id: RunId::parse("binding").unwrap(),
                    local_partition: 0,
                    local_run_id: id.clone(),
                    map: state.live_map_handle(&RunId::parse("binding").unwrap(), map.clone()),
                    domain_keys: Arc::new(goodfetch_frontier::DomainKeys::default()),
                    run_folder: None,
                    durability: super::forwarder::ForwardDurabilityPolicy::default(),
                    delivery_deadline: super::forwarder::DEFAULT_FORWARD_DELIVERY_DEADLINE,
                },
                peer,
                &ctx,
                &super::ForwarderFor::StartResume(Some(ticket3.clone())),
            )
            .expect("StartResume attaches resumed handle");
        let resumed_waiter = resumed_handle
            .start_waiter()
            .expect("StartResume shares the opening gate's StartWaiter");
        assert!(resumed_waiter.has_ticket(&ticket3));
        assert_eq!(
            *resumed_waiter.subscribe_decision().borrow(),
            super::start_gate::GateDecision::Cancelled
        );
        assert!(!state.release_start(id, &ticket3));
        assert!(!opening3.admitted(state.monotonic_now()));
        assert!(!state.registry.read().prepared.contains_key(id));

        let resumed = client
            .call("run.resume", standalone_resume_params(id))
            .await;
        assert_eq!(resumed["result"]["lifecycle"], "running", "{resumed}");
        let report = client.call("run.report", json!({"run_id": id})).await;
        assert_eq!(report["result"]["usage"]["requests"], 2, "{report}");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn older_peer_with_lost_phase2_start_reply_is_aborted_on_fresh_rollback() {
    let lead = TestEnv::new();
    let (peer, mut a_rx, mut b_rx) = two_worker_topology();
    let b_first_fetched = Arc::new(tokio::sync::Notify::new());

    let worker_a = {
        let env_a = TestEnv::new();
        async move {
            let (crawl_id, report_a) =
                run_member_engine_in(&env_a, "worker-a", 931, None, |mut client| async move {
                    let mut crawl_id = String::new();
                    while let Some(MemberCall {
                        method,
                        params,
                        answer,
                    }) = a_rx.recv().await
                    {
                        if method == super::PEER_REGISTER
                            && let Some(id) = params["crawl_id"].as_str()
                        {
                            crawl_id = id.to_owned();
                        }
                        let resp = member_answer(&mut client, &method, params).await;
                        answer.send(resp).unwrap();
                    }
                    let report = client
                        .call("run.report", json!({ "run_id": format!("{crawl_id}-p0") }))
                        .await;
                    (crawl_id, report)
                })
                .await;
            (has_crawl(&env_a, &crawl_id).await, report_a)
        }
    };

    let worker_b = {
        let env_b = TestEnv::new();
        let b_first_fetched = Arc::clone(&b_first_fetched);
        async move {
            let (crawl_id, saw_abort, report_b, ledger_b) = run_member_engine_in(
                &env_b,
                "worker-b",
                932,
                Some(Arc::clone(&b_first_fetched)),
                move |mut client| async move {
                    let mut crawl_id = String::new();
                    let mut saw_abort = false;
                    while let Some(MemberCall {
                        method,
                        mut params,
                        answer,
                    }) = b_rx.recv().await
                    {
                        if method == super::PEER_REGISTER
                            && let Some(id) = params["crawl_id"].as_str()
                        {
                            crawl_id = id.to_owned();
                            let limit = client
                                .call(
                                    "usage.set",
                                    json!({
                                        "scope": "partitioned_crawl",
                                        "scope_id": crawl_id,
                                        "usage_kind": "requests",
                                        "amount": 2
                                    }),
                                )
                                .await;
                            assert!(limit.get("result").is_some(), "{limit}");
                        }
                        if method == super::PEER_PREPARE_MEMBER {
                            // Simulate older minor member ignoring admission offer.
                            params.as_object_mut().unwrap().remove("admission");
                        }
                        if method == goodfetch_protocol::run::RUN_ABORT.name {
                            saw_abort = true;
                        }
                        let mut resp = member_answer(&mut client, &method, params).await;
                        if method == CRAWL_START.name {
                            assert!(resp.is_ok(), "{resp:?}");
                            b_first_fetched.notified().await;
                            resp = Err(CallError::new(
                                &goodfetch_protocol::group::GROUP_MEMBER_UNREACHABLE,
                                "link dropped after older peer started",
                                &(),
                            ));
                        }
                        answer.send(resp).unwrap();
                    }
                    let report = client
                        .call("run.report", json!({ "run_id": format!("{crawl_id}-p1") }))
                        .await;
                    let ledger = client.call("usage.list", json!({})).await;
                    (crawl_id, saw_abort, report, ledger)
                },
            )
            .await;
            (
                has_crawl(&env_b, &crawl_id).await,
                (saw_abort, report_b, ledger_b),
            )
        }
    };

    let coordinator = async {
        let (engine, mut dependencies, _) =
            build_test_engine(&lead, &CrawlRuntime::default(), Arc::clone(&peer), 933);
        dependencies.clock = Clock::paused(lead.start_time());
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let (mut writer, mut lines) = connect_and_hello(dialer).await;
            // Auto-generated crawl ID (omits `run_id`) allows safe uncertain
            // older-peer abort on `ErrorGroup::Unavailable` (ADR 0055).
            let mut params = partitioned_start_params(10_000);
            params.as_object_mut().unwrap().remove("run_id");
            let start = send_rpc(&mut writer, &mut lines, "start", "crawl.start", params).await;
            let generated_id = start["error"]["data"]["run_id"]
                .as_str()
                .expect("Unconfirmed error must report auto-generated crawl_id")
                .to_owned();
            let report = send_rpc(
                &mut writer,
                &mut lines,
                "report",
                "run.report",
                json!({ "run_id": generated_id }),
            )
            .await;
            (generated_id, start, report)
        };
        let (served, (generated_id, start, report)) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            driver
        );
        served.unwrap();
        let saved_lead = has_crawl(&lead, &generated_id).await;
        let reopened = read_crawl_report(&lead, peer, &generated_id).await;
        (generated_id, start, saved_lead, report, reopened)
    };

    let (
        (generated_id, start, saved_lead, report, reopened),
        (saved_a, report_a),
        (saved_b, (saw_abort_b, report_b, ledger_b)),
    ) = tokio::join!(coordinator, worker_a, worker_b);

    assert!(
        generated_id.starts_with("pc-"),
        "expected generated pc-... crawl ID, got `{generated_id}`"
    );
    assert_eq!(
        start["error"]["data"]["code"], "group_member_unreachable",
        "{start}"
    );
    assert_eq!(start["error"]["data"]["run_id"], generated_id, "{start}");
    assert_eq!(start["error"]["data"]["retryable"], false, "{start}");
    assert_eq!(report_a["result"]["usage"]["requests"], 0, "{report_a}");
    assert_eq!(
        report_a["result"]["stop_reason"],
        json!({"kind":"abort","by":"program"}),
        "{report_a}"
    );
    assert!(
        saw_abort_b,
        "auto-generated fresh rollback must abort older peer whose Phase 2 crawl.start reply was lost"
    );
    assert_eq!(
        report_b["result"]["usage"]["requests"], 1,
        "older peer must stop after abort instead of burning remaining Limit: {report_b}"
    );
    assert_eq!(ledger_b["result"]["limits"][0]["charged"], 1, "{ledger_b}");
    assert_eq!(ledger_b["result"]["limits"][0]["left"], 1, "{ledger_b}");
    assert!(saved_lead && saved_a && saved_b);
    assert_eq!(report["result"]["usage"]["requests"], 1, "{report}");
    assert_eq!(reopened["result"]["usage"]["requests"], 1, "{reopened}");

    // When `fresh_start == false` (pre-existing crawl), an uncertain older-peer
    // error must NOT send `run.abort` by Run ID (ADR 0055 safety).
    let map = admission_map();
    let aborts = Arc::new(Mutex::new(Vec::<String>::new()));
    let aborts_rpc = Arc::clone(&aborts);
    let pre_existing_peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::new(
        "lead",
        |method, payload| {
            if method == super::PEER_PREPARE_MEMBER && payload["run_id"] == "binding-p1" {
                return Ok(json!({"ok": true, "prepared_marker": true}));
            }
            Ok(json!({"ok": true, "prepared_marker": true, "admission": true}))
        },
        move |method, payload| {
            if method == goodfetch_protocol::run::RUN_ABORT.name {
                aborts_rpc
                    .lock()
                    .push(payload["run_id"].as_str().unwrap_or_default().to_owned());
                return Ok(json!({"ok": true}));
            }
            if method == CRAWL_START.name && payload["run_id"] == "binding-p1" {
                return Err(CallError::new(
                    &goodfetch_protocol::group::GROUP_MEMBER_UNREACHABLE,
                    "lost reply on pre-existing crawl",
                    &(),
                ));
            }
            Ok(
                json!({"run_id": payload["run_id"], "started_as": "new", "lifecycle": "running", "needs": "foxhound"}),
            )
        },
    ));
    let params =
        serde_json::from_value(json!({"seeds":[seed("https://moving.test/first")]})).unwrap();
    let Err(super::LaunchFailure::Unconfirmed(_)) = super::launch_partitions(
        &pre_existing_peer,
        &RunId::parse("binding").unwrap(),
        &map,
        &params,
        BTreeMap::new(),
        "retry",
        false,
    )
    .await
    else {
        panic!("lost older-peer reply on pre-existing crawl must remain Unconfirmed");
    };
    assert!(
        aborts.lock().is_empty(),
        "pre-existing crawl rollback must not send run.abort on uncertain older-peer reply"
    );
}

async fn with_live_partition<F, Fut>(spec: LivePartitionSpec, peer: Arc<dyn GroupPeer>, body: F)
where
    F: FnOnce(PartitionSession) -> Fut,
    Fut: Future<Output = ()>,
{
    let env = TestEnv::new();
    let moving_fetches = Arc::new(Mutex::new(0_usize));
    let moving_fetches_site = Arc::clone(&moving_fetches);
    let moving_fetch_notify = Arc::new(tokio::sync::Notify::new());
    let moving_fetch_notify_site = Arc::clone(&moving_fetch_notify);
    let moving_fetched_urls = Arc::new(Mutex::new(Vec::<String>::new()));
    let moving_fetched_urls_site = Arc::clone(&moving_fetched_urls);
    let site = MemorySite::new(move |url: &Url| {
        if url.as_str().contains("moving.test") {
            *moving_fetches_site.lock() += 1;
            moving_fetched_urls_site
                .lock()
                .push(url.as_str().to_owned());
            moving_fetch_notify_site.notify_waiters();
        }
        Page::html("<html><body>ok</body></html>")
    });
    let runtime = CrawlRuntime::new(site.tiers(), Sinks::new());
    let (engine, dependencies, extensions) =
        build_test_engine(&env, &runtime, Arc::clone(&peer), spec.seed);
    let (network, dialer) = transport::in_memory();
    let run_file = env
        .home()
        .join("0.1")
        .join("runs")
        .join(spec.run_id.as_str())
        .join(RUN_FILE);

    let driver = async move {
        let (mut writer, mut lines) = connect_and_hello(dialer).await;

        let map = PartitionMap::new(
            spec.map_epoch,
            vec![PartitionSlot {
                partition: spec.partition,
                member: spec.member.to_owned(),
                run_id: spec.run_id.clone(),
                peer_address: format!("{}:9671", spec.member),
            }],
        );
        let prepared = PreparedPartition {
            crawl_id: spec.crawl_id,
            partition: spec.partition,
            run_id: spec.run_id.clone(),
            map,
            initial_seeds: vec![seed(spec.initial_seed_url)],
            initial_held_domains: spec.initial_held_domains,
        };
        let prepare_handler = extensions
            .get(super::PEER_PREPARE_MEMBER)
            .cloned()
            .expect("prepare_member registered");
        let _ = prepare_handler
            .handle(
                super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                serde_json::to_value(prepared).unwrap(),
            )
            .await
            .unwrap();

        let start = send_rpc(
            &mut writer,
            &mut lines,
            "2",
            "crawl.start",
            json!({
                "run_id": spec.run_id.as_str(),
                "detached": true,
                "seeds": [{ "url": spec.initial_seed_url, "label": "page" }],
                "extraction": { "formats": { "text": true } },
                "settings": {
                    "crawl": { "scope": { "strategy": "all" } },
                    "network": {
                        "resolve": goodfetch_memory_site::resolve(["stay.test", "moving.test"])
                    },
                    "politeness": {
                        "sharing": "run",
                        "domain": { "concurrency": 1, "delay": 0 }
                    }
                }
            }),
        )
        .await;
        assert!(start.get("result").is_some(), "crawl.start failed: {start}");

        body(PartitionSession {
            runtime,
            extensions,
            peer,
            run_file,
            moving_fetches,
            moving_fetch_notify,
            moving_fetched_urls,
            writer,
            lines,
        })
        .await;
    };

    let (served, ()) = tokio::join!(
        engine.run_attached(Network::InMemory(network), dependencies),
        driver
    );
    served.unwrap();
}

fn count_sentinel(run_file: &Path, domain_key: &str, area: &str) -> i64 {
    let conn = Connection::open(run_file).unwrap();
    conn.query_row(
        "SELECT COUNT(*) FROM partition_domain_state WHERE domain_key = ?1 AND area = ?2",
        (domain_key, area),
        |row| row.get(0),
    )
    .unwrap()
}

fn drain_move(source_run_id: &RunId, target_run_id: &RunId) -> DomainMove {
    DomainMove {
        domain_key: "moving.test".to_owned(),
        from_partition: 0,
        from_member: "lead".to_owned(),
        from_run_id: source_run_id.clone(),
        to_partition: 1,
        to_member: "worker-b".to_owned(),
        to_run_id: target_run_id.clone(),
        to_peer_address: "worker-b:9671".to_owned(),
        map_epoch: 2,
    }
}

/// Regression for HIGH #1 (Disprove #2 / `NoConcurrentFetch`): once
/// `activate_acked_domain` is dispatched on `Rebalance`, an RPC drop/timeout
/// after remote execution MUST retry with bounded backoff and MUST NEVER roll
/// back `__goodfetch_draining_out` or unfence the live source Partition.
#[rstest::rstest]
#[case::lost_reply(None)]
#[case::negative_ack(Some(json!({"ok":true,"activated":false})))]
#[tokio::test]
async fn rebalance_activation_rpc_drop_never_unfences_source_and_retries_bounded(
    #[case] response: Option<Value>,
) {
    let activate_calls = Arc::new(Mutex::new(0_usize));
    let activate_calls_peer = Arc::clone(&activate_calls);
    let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::new(
        "lead",
        move |method, _| {
            if method == PEER_HANDOFF_DOMAIN {
                Ok(serde_json::to_value(HandoffDomainResponse {
                    acked: true,
                    map_epoch: 2,
                    installed: 1,
                    already_activated: false,
                    already_acked: false,
                })
                .expect("invariant: HandoffDomainResponse encodes"))
            } else if method == PEER_ACTIVATE_DOMAIN {
                *activate_calls_peer.lock() += 1;
                if let Some(reply) = &response {
                    return Ok(reply.clone());
                }
                Err(CallError::protocol(
                    ProtocolFailure::InternalError,
                    "simulated activate_domain RPC drop after remote execution",
                ))
            } else {
                Ok(json!({ "ok": true }))
            }
        },
        |_, _| Ok(json!({ "ok": true })),
    ));

    let crawl_id = RunId::parse("h1-drop-crawl").unwrap();
    let source_run_id = RunId::parse("h1-drop-p0").unwrap();
    let target_run_id = RunId::parse("h1-drop-p1").unwrap();

    with_live_partition(
        LivePartitionSpec {
            seed: 42,
            crawl_id: crawl_id.clone(),
            partition: 0,
            member: "lead",
            run_id: source_run_id.clone(),
            map_epoch: 1,
            initial_seed_url: "https://stay.test/page-1",
            initial_held_domains: vec!["stay.test".to_owned()],
        },
        peer,
        move |mut session| async move {
            session
                .fence_and_admit(&source_run_id, "moving.test", "https://moving.test/page-1")
                .await;
            let raw = session
                .extension(PEER_DRAIN_DOMAINS)
                .handle(
                    session.peer_ctx("lead", LeadEpoch::new(1)),
                    serde_json::to_value(DrainDomainsRequest {
                        crawl_id,
                        source_run_id: source_run_id.clone(),
                        source_partition: 0,
                        map_epoch: 2,
                        moves: vec![drain_move(&source_run_id, &target_run_id)],
                        reconcile_withdrawn_target: false,
                    })
                    .unwrap(),
                )
                .await
                .expect("drain_domains returns response even when activate fails");
            let resp: DrainDomainsResponse = serde_json::from_value(raw).unwrap();
            assert!(
                resp.handed_off.is_empty(),
                "unrecovered activate failure must not report domain as handed_off"
            );
            assert!(
                *activate_calls.lock() >= 3,
                "activate_acked_domain must retry with bounded backoff, got {} call(s)",
                *activate_calls.lock()
            );

            tokio::time::sleep(Duration::from_millis(80)).await;
            assert_eq!(
                *session.moving_fetches.lock(),
                0,
                "source MUST NOT unfence and fetch moving.test after activate_domain was dispatched"
            );
            assert_eq!(
                count_sentinel(&session.run_file, "moving.test", "__goodfetch_draining_out"),
                1,
                "__goodfetch_draining_out durable fence MUST remain persisted in source run.sqlite"
            );
            session.abort_run(&source_run_id).await;
        },
    )
    .await;
}

struct AckTraceCounter {
    ack_count: Arc<Mutex<usize>>,
}

struct TransitionVisitor {
    transition: Option<String>,
}

impl tracing::field::Visit for TransitionVisitor {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "transition" {
            self.transition = Some(value.to_owned());
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "transition" {
            self.transition = Some(format!("{value:?}"));
        }
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for AckTraceCounter {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if event.metadata().target() != crate::handoff::TARGET {
            return;
        }
        let mut visitor = TransitionVisitor { transition: None };
        event.record(&mut visitor);
        if visitor.transition.as_deref() == Some("ack_handoff") {
            *self.ack_count.lock() += 1;
        }
    }
}

/// Regression for HIGH #2 (Disprove #1/#4/#7): a delayed live-handoff retry
/// (`adopted: false`) arriving after `ActivateDomainHandler` MUST short-circuit
/// on the matching activation receipt without re-fencing the receiver, and
/// pre-activation live retries MUST NOT emit duplicate `ack_handoff` traces.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "exercises live handoff pre-activation retry, activation, and post-activation delayed retry against a live receiver"
)]
async fn delayed_live_handoff_retry_post_activation_does_not_re_fence_or_duplicate_ack_trace() {
    use tracing_subscriber::layer::SubscriberExt as _;

    let ack_count = Arc::new(Mutex::new(0_usize));
    let subscriber = tracing_subscriber::registry().with(AckTraceCounter {
        ack_count: Arc::clone(&ack_count),
    });
    let _guard = tracing::subscriber::set_default(subscriber);

    let crawl_id = RunId::parse("h2-retry-crawl").unwrap();
    let target_run_id = RunId::parse("h2-retry-p1").unwrap();
    let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::ok("worker-b"));

    with_live_partition(
        LivePartitionSpec {
            seed: 43,
            crawl_id: crawl_id.clone(),
            partition: 1,
            member: "worker-b",
            run_id: target_run_id.clone(),
            map_epoch: 2,
            initial_seed_url: "https://stay.test/page-1",
            initial_held_domains: vec!["stay.test".to_owned(), "moving.test".to_owned()],
        },
        peer,
        move |mut session| async move {
            let handoff_req =
                empty_handoff_request(crawl_id.clone(), target_run_id.clone(), "moving.test", 2);
            let handoff_handler = session.extension(PEER_HANDOFF_DOMAIN);
            let activate_handler = session.extension(PEER_ACTIVATE_DOMAIN);

            let r1: HandoffDomainResponse = serde_json::from_value(
                handoff_handler
                    .handle(
                        super::test_support::test_ext_ctx("worker-a".to_owned(), LeadEpoch::new(1)),
                        serde_json::to_value(&handoff_req).unwrap(),
                    )
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert!(r1.acked && !r1.already_activated && !r1.already_acked);
            assert_eq!(*ack_count.lock(), 1);

            let r2: HandoffDomainResponse = serde_json::from_value(
                handoff_handler
                    .handle(
                        super::test_support::test_ext_ctx("worker-a".to_owned(), LeadEpoch::new(1)),
                        serde_json::to_value(&handoff_req).unwrap(),
                    )
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert!(r2.acked && !r2.already_activated && r2.already_acked);
            assert_eq!(
                *ack_count.lock(),
                1,
                "pre-activation live retry must NOT emit duplicate ack_handoff trace"
            );

            let _ = activate_handler
                .handle(
                    super::test_support::test_ext_ctx("worker-a".to_owned(), LeadEpoch::new(1)),
                    serde_json::to_value(ActivateDomainRequest {
                        crawl_id,
                        from_member: "worker-a".to_owned(),
                        from_partition: 0,
                        target_run_id: target_run_id.clone(),
                        member: "worker-b".to_owned(),
                        domain_key: "moving.test".to_owned(),
                        map_epoch: 2,
                        reconcile_withdrawn_source: false,
                    })
                    .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                count_sentinel(
                    &session.run_file,
                    "moving.test",
                    "__goodfetch_held_incoming"
                ),
                0
            );

            let r3: HandoffDomainResponse = serde_json::from_value(
                handoff_handler
                    .handle(
                        super::test_support::test_ext_ctx("worker-a".to_owned(), LeadEpoch::new(1)),
                        serde_json::to_value(&handoff_req).unwrap(),
                    )
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert!(r3.acked && r3.already_activated && r3.already_acked && r3.installed == 0);
            assert_eq!(
                count_sentinel(
                    &session.run_file,
                    "moving.test",
                    "__goodfetch_held_incoming"
                ),
                0,
                "delayed live retry post-activation must NOT re-write __goodfetch_held_incoming"
            );
            assert_eq!(
                *ack_count.lock(),
                1,
                "delayed live retry post-activation must NOT emit duplicate ack_handoff trace"
            );
            session.abort_run(&target_run_id).await;
        },
    )
    .await;
}

/// A forwarder handle without its worker, for tests in which it refuses no
/// link: nothing its reporter could reach outlives this call.
pub(super) fn idle_forwarder(
    crawl_id: RunId,
    run_id: RunId,
) -> (Arc<ForwarderHandle>, watch::Receiver<ForwarderStop>) {
    let state = Arc::new(State::new(CrawlRuntime::default()));
    let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::ok("part-0"));
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    ForwarderHandle::for_target(
        crawl_id,
        0,
        run_id,
        super::ForwardDurabilityPolicy::default().report_domain_bytes,
        &state,
        &peer,
        TaskStarter::clone(&owner),
    )
}

pub(super) fn inline_store(env: &TestEnv) -> (Arc<TaskOwner>, UserStore) {
    inline_store_at(env.folder().join(crate::store::STORE.file()))
}

pub(super) fn inline_store_at(path: PathBuf) -> (Arc<TaskOwner>, UserStore) {
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let store = UserStore::open(path, &crate::store::STORE, None, Arc::clone(&owner));
    (owner, store)
}

pub(super) async fn persist_record(state: &State, crawl_id: &RunId) -> Result<(), CallError> {
    let store = state.bound_store()?;
    let registry = Arc::clone(&state.registry);
    let id = crawl_id.clone();
    crate::store::save_current(&store, move || registry.read().known.get(&id).cloned())
        .await
        .map_err(|error| super::store_error(&error))
}

fn registered_crawl(state: &State, name: &str) -> PartitionedCrawlRecord {
    let id = RunId::parse(name).unwrap();
    let map = PartitionMap::new(
        1,
        vec![PartitionSlot {
            partition: 0,
            member: "lead".to_owned(),
            run_id: RunId::parse(&format!("{name}-p0")).unwrap(),
            peer_address: "lead:9671".to_owned(),
        }],
    );
    state.cache_record(PartitionedCrawlRecord::from_map(id, map, 1))
}

#[tokio::test]
async fn unregister_does_not_forget_a_crawl_when_the_persisted_attempt_changed() {
    let env = TestEnv::new();
    let (owner, store) = inline_store(&env);
    let state = Arc::new(State::new(CrawlRuntime::default()));
    state.bind_store(store.clone());
    let mut record = registered_crawl(&state, "attempt");
    let guard = crate::store::FailedStartGuard::for_record(&record);
    record.start_token = Some("other".to_owned());
    crate::store::save_record(&store, record.clone())
        .await
        .unwrap();

    assert!(
        !state
            .unregister(&record.crawl_id, Some(&guard))
            .await
            .unwrap()
            .deleted()
    );
    assert!(state.get_known(&record.crawl_id).is_some());
    assert_eq!(
        crate::store::load_record(&store, &record.crawl_id)
            .await
            .unwrap(),
        Some(record)
    );
    owner.stop().await;
}

#[tokio::test]
async fn a_cancelled_unregister_cannot_be_undone_by_an_older_save() {
    let env = TestEnv::new();
    let (owner, store) = inline_store(&env);
    let state = Arc::new(State::new(CrawlRuntime::default()));
    state.bind_store(store.clone());
    let record = registered_crawl(&state, "cancelled");
    crate::store::save_record(&store, record.clone())
        .await
        .unwrap();
    // Drop the reply after enqueueing. The writer still runs both jobs in order.
    tokio::select! {
        biased;
        result = state.unregister(&record.crawl_id, None) => panic!("expected queued delete, got {result:?}"),
        () = std::future::ready(()) => {}
    }
    assert_eq!(
        persist_record(&state, &record.crawl_id)
            .await
            .unwrap_err()
            .code(),
        ProtocolFailure::InternalError.name()
    );
    assert_eq!(
        crate::store::load_record(&store, &record.crawl_id)
            .await
            .unwrap(),
        None
    );
    assert!(state.get_known(&record.crawl_id).is_none());
    owner.stop().await;
}

#[tokio::test]
async fn registration_requires_a_bound_store_before_claiming_the_crawl() {
    let state = Arc::new(State::new(CrawlRuntime::default()));
    let record = registered_crawl(&State::new(CrawlRuntime::default()), "unbound");
    let handler = super::RegisterHandler(Arc::clone(&state));
    let register = || {
        handler.handle(
            super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
            serde_json::to_value(&record).unwrap(),
        )
    };
    assert_eq!(
        register().await.unwrap_err().code(),
        ProtocolFailure::InternalError.name()
    );
    assert!(state.get_known(&record.crawl_id).is_none());
    let env = TestEnv::new();
    let (owner, store) = inline_store(&env);
    state.bind_store(store.clone());
    register().await.unwrap();
    assert!(
        crate::store::load_record(&store, &record.crawl_id)
            .await
            .unwrap()
            .is_some()
    );
    owner.stop().await;
}

#[tokio::test]
async fn unreadable_crawl_state_is_retried_after_repair() {
    let env = TestEnv::new();
    let (owner, store) = inline_store(&env);
    store
        .write(|db| db.execute_batch("INSERT INTO partitioned_crawls VALUES ('damaged', '{', 1)"))
        .await
        .unwrap();
    let state = Arc::new(State::new(CrawlRuntime::default()));
    state.bind_store(store.clone());
    let handler = RemoveMemberMapHandler(state);
    let request = || {
        handler.handle(
            super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
            json!({"crawl_id": "damaged", "member": "absent", "from_removal_drain": true}),
        )
    };
    assert_eq!(
        request().await.unwrap_err().code(),
        ProtocolFailure::InternalError.name()
    );
    let repaired = registered_crawl(&State::new(CrawlRuntime::default()), "damaged");
    crate::store::delete_record(&store, &repaired.crawl_id)
        .await
        .unwrap();
    crate::store::save_record(&store, repaired.clone())
        .await
        .unwrap();
    assert_eq!(
        request().await.unwrap()["map"],
        serde_json::to_value(repaired.map).unwrap()
    );
    owner.stop().await;
}

async fn damaged_engine_store(env: &TestEnv) -> (Arc<TaskOwner>, UserStore) {
    let (owner, store) = inline_store_at(env.home().join("0.1").join(crate::store::STORE.file()));
    let record = registered_crawl(&State::new(CrawlRuntime::default()), "recover");
    crate::store::save_record(&store, record).await.unwrap();
    store
        .write(|db| db.execute_batch("INSERT INTO partitioned_crawls VALUES ('damaged', '{', 1)"))
        .await
        .unwrap();
    (owner, store)
}

async fn repair_engine_store(store: &UserStore) {
    crate::store::delete_record(store, &RunId::parse("damaged").unwrap())
        .await
        .unwrap();
}

async fn first_rpc_after_repair(method: &str, params: Value) -> (Value, Vec<(String, Value)>) {
    use goodfetch_protocol::run::RunUsage;

    let env = TestEnv::new();
    let (owner, store) = damaged_engine_store(&env).await;
    let site = MemorySite::new(|_: &Url| Page::html("<html><body>ok</body></html>"));
    let runtime = CrawlRuntime::new(site.tiers(), Sinks::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&calls);
    let peer = ScriptedPeer::new(
        "lead",
        |name, _| panic!("unexpected extension {name}"),
        move |name, params| {
            seen.lock().push((name.to_owned(), params.clone()));
            Ok(serde_json::to_value(RunUsage {
                proxy_bytes: 17,
                ..RunUsage::default()
            })
            .unwrap())
        },
    );
    let (engine, dependencies, _) = build_test_engine(&env, &runtime, Arc::new(peer), 4524);
    let (network, dialer) = transport::in_memory();
    let request = async {
        let (mut writer, mut lines) = connect_and_hello(dialer).await;
        let invalid = send_rpc(
            &mut writer,
            &mut lines,
            "2",
            "run.usage",
            json!({"run_id": "recover", "_meta": {"unknown": true}}),
        )
        .await;
        assert_eq!(
            invalid["error"]["data"]["code"], "invalid_params",
            "{invalid}"
        );
        let refused = send_rpc(
            &mut writer,
            &mut lines,
            "3",
            "run.usage",
            json!({"run_id": "recover"}),
        )
        .await;
        assert_eq!(
            refused["error"]["data"]["code"], "internal_error",
            "{refused}"
        );
        assert!(calls.lock().is_empty());
        repair_engine_store(&store).await;
        send_rpc(&mut writer, &mut lines, "4", method, params).await
    };
    let (served, response) = tokio::join!(
        engine.run_attached(Network::InMemory(network), dependencies),
        request
    );
    served.unwrap();
    owner.stop().await;
    (response, calls.lock().clone())
}

#[tokio::test]
async fn first_guarded_rpc_after_repair_routes_the_recovered_crawl_once() {
    let (reply, calls) = first_rpc_after_repair("run.usage", json!({"run_id": "recover"})).await;
    assert_eq!(reply["result"]["proxy_bytes"], 17, "{reply}");
    assert_eq!(
        calls,
        [("run.usage".to_owned(), json!({"run_id": "recover-p0"}))]
    );
}

#[tokio::test]
async fn first_guarded_rpc_after_repair_falls_through_to_an_ordinary_crawl() {
    let (reply, calls) = first_rpc_after_repair(
        "crawl.start",
        json!({
            "run_id": "plain",
            "seeds": [{"url": "https://stay.test/plain", "label": "page"}],
            "extraction": {"formats": {"text": true}},
            "settings": {
                "crawl": {"scope": {"strategy": "all"}},
                "network": {"resolve": goodfetch_memory_site::resolve(["stay.test"])},
                "politeness": {"sharing": "run", "domain": {"concurrency": 1, "delay": 0}}
            }
        }),
    )
    .await;
    assert_eq!(reply["result"]["run_id"], "plain", "{reply}");
    assert_eq!(calls, Vec::new());
}

#[tokio::test]
async fn removing_a_member_after_restart_retries_the_refused_map_write() {
    let env = TestEnv::new();
    let (owner, store) = inline_store(&env);
    let mut record = registered_crawl(&State::new(CrawlRuntime::default()), "removal");
    record.map.slots.push(PartitionSlot {
        partition: 1,
        member: "leaving".to_owned(),
        run_id: RunId::parse("removal-p1").unwrap(),
        peer_address: "leaving:9671".to_owned(),
    });
    let id = record.crawl_id.clone();
    crate::store::save_record(&store, record).await.unwrap();
    store
        .write(|db| {
            db.execute_batch(
                "CREATE TRIGGER refuse_update BEFORE UPDATE ON partitioned_crawls
         BEGIN SELECT RAISE(ABORT, 'write refused'); END;",
            )
        })
        .await
        .unwrap();
    let failing_peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::new(
        "lead",
        |_, _| {
            Err(CallError::protocol(
                ProtocolFailure::InternalError,
                "peer unreachable during publication",
            ))
        },
        |_, _| Ok(Value::Null),
    ));
    let state = Arc::new(State::new(CrawlRuntime::default()));
    state.bind_store(store.clone());
    let handler = RemoveMemberMapHandler(Arc::clone(&state));
    let remove = || {
        handler.handle(
            super::test_support::test_ext_ctx_with_peer(
                "leaving",
                LeadEpoch::new(1),
                Arc::clone(&failing_peer),
            ),
            json!({"crawl_id": id, "member": "leaving", "from_removal_drain": true}),
        )
    };
    assert_eq!(
        remove().await.unwrap_err().code(),
        ProtocolFailure::InternalError.name()
    );
    assert_eq!(state.get_known(&id).unwrap().map.map_epoch, 1);
    store
        .write(|db| db.execute_batch("DROP TRIGGER refuse_update"))
        .await
        .unwrap();
    let unavailable = remove().await.unwrap_err();
    assert_eq!(unavailable.code(), ProtocolFailure::InternalError.name());
    let saved = crate::store::load_record(&store, &id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.map.map_epoch, 2);
    assert_eq!(saved.map.slots.len(), 1);
    owner.stop().await;
}

async fn remove_on_cold_lead(
    env: &TestEnv,
    id: &RunId,
    peer: Arc<dyn GroupPeer>,
) -> Result<Value, CallError> {
    let (engine, dependencies, extensions) =
        build_test_engine(env, &CrawlRuntime::default(), Arc::clone(&peer), 4518);
    let (network, dialer) = transport::in_memory();
    let request = async {
        let _client = connect_and_hello(dialer).await;
        extensions[crate::handoff::PEER_REMOVE_MEMBER_MAP]
            .handle(
                super::test_support::test_ext_ctx_with_peer(
                    "leaving",
                    LeadEpoch::new(1),
                    Arc::clone(&peer),
                ),
                json!({
                    "crawl_id": id,
                    "member": "leaving",
                    "from_removal_drain": true,
                    "moving_domains": ["moving.test", "stay.test"]
                }),
            )
            .await
    };
    let (served, result) = tokio::join!(
        engine.run_attached(Network::InMemory(network), dependencies),
        request
    );
    served.unwrap();
    result
}

#[rstest::rstest]
#[case::caller_retry(false)]
#[case::startup_without_any_request(true)]
#[tokio::test]
async fn a_refused_removal_publication_retries_its_exact_holds_after_lead_restart(
    #[case] unattended: bool,
) {
    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let path = env.home().join("0.1").join(crate::store::STORE.file());
    let store = UserStore::open(path.clone(), &crate::store::STORE, None, Arc::clone(&owner));
    let mut record = registered_crawl(&State::new(CrawlRuntime::default()), "refused");
    record.map.slots.push(PartitionSlot {
        partition: 1,
        member: "leaving".to_owned(),
        run_id: RunId::parse("refused-p1").unwrap(),
        peer_address: "leaving:9671".to_owned(),
    });
    record.map.domain_overrides =
        BTreeMap::from([("moving.test".to_owned(), 1), ("stay.test".to_owned(), 0)]);
    let id = record.crawl_id.clone();
    crate::store::save_record(&store, record).await.unwrap();
    owner.stop().await;
    let publications = Arc::new(Mutex::new(Vec::<PublishMapRequest>::new()));
    let sent = Arc::clone(&publications);
    let replayed = Arc::new(tokio::sync::Notify::new());
    let signal = Arc::clone(&replayed);
    let peer = ScriptedPeer::new(
        "coordinator",
        move |method, payload| {
            if method == PEER_PUBLISH_MAP {
                let mut requests = sent.lock();
                requests.push(serde_json::from_value(payload.clone()).unwrap());
                if requests.len() == 1 {
                    return Err(CallError::protocol(
                        ProtocolFailure::InternalError,
                        "survivor refused the map",
                    ));
                }
                signal.notify_one();
            }
            Ok(json!({ "ok": true, "map_epoch": 2 }))
        },
        |_, _| Ok(json!({})),
    );
    let peer: Arc<dyn GroupPeer> = Arc::new(peer);
    let refusal = remove_on_cold_lead(&env, &id, Arc::clone(&peer)).await;
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let store = UserStore::open(path, &crate::store::STORE, None, Arc::clone(&owner));
    let committed = crate::store::load_record(&store, &id)
        .await
        .unwrap()
        .unwrap();
    owner.stop().await;
    assert_eq!(
        refusal.unwrap_err().code(),
        ProtocolFailure::InternalError.name()
    );
    assert_eq!(committed.map.map_epoch, 2);
    if unattended {
        let (engine, dependencies, _) =
            build_test_engine(&env, &CrawlRuntime::default(), peer, 4519);
        let (network, dialer) = transport::in_memory();
        let wait = async {
            let _client = connect_and_hello(dialer).await;
            tokio::time::timeout(Duration::from_secs(3), replayed.notified()).await
        };
        let (served, replay) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            wait
        );
        served.unwrap();
        replay.expect("startup must retry the refused publication without another removal RPC");
    } else {
        let retry = remove_on_cold_lead(&env, &id, peer).await.unwrap();
        assert_eq!(retry["map"], serde_json::to_value(&committed.map).unwrap());
    }
    let requests = publications.lock();
    let [_, replay] = requests.as_slice() else {
        panic!("expected the refused publication and its retry");
    };
    assert_eq!(replay.map, committed.map);
    assert_eq!(replay.hold_incoming_domains, ["moving.test"]);
    assert_eq!(replay.hold_incoming_from["moving.test"], "leaving");
}

#[tokio::test]
async fn removing_another_member_retains_the_unpublished_domains() {
    let env = TestEnv::new();
    let (owner, store) = inline_store(&env);
    let mut record = registered_crawl(&State::new(CrawlRuntime::default()), "overlap");
    for (partition, member, domain) in [(1, "b", "first.test"), (2, "c", "second.test")] {
        record.map.slots.push(PartitionSlot {
            partition,
            member: member.to_owned(),
            run_id: RunId::parse(&format!("overlap-p{partition}")).unwrap(),
            peer_address: format!("{member}:9671"),
        });
        record
            .map
            .domain_overrides
            .insert(domain.to_owned(), partition);
        record.known_domains.insert(domain.to_owned());
    }
    crate::store::save_record(&store, record).await.unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let sent = Arc::clone(&requests);
    let peer = ScriptedPeer::new(
        "lead",
        move |method, payload| {
            if method == PEER_PUBLISH_MAP {
                let req: PublishMapRequest = serde_json::from_value(payload.clone()).unwrap();
                if req.map.map_epoch == 2 {
                    return Err(CallError::protocol(
                        ProtocolFailure::InternalError,
                        "publication refused",
                    ));
                }
                sent.lock().push(req);
            }
            Ok(json!({ "ok": true }))
        },
        |_, _| Ok(json!({})),
    );
    let version = ProductVersion::parse("0.1.0").unwrap();
    let ctx = GroupMembershipContext {
        home: Home::new(env.home().to_path_buf()),
        run_index: RunIndex::of(
            env.home().join("0.1/run-index.sqlite"),
            &version,
            None,
            Arc::clone(&owner),
        ),
        product_version: version,
        peer: Arc::new(peer),
        clock: Clock::system(),
        task_starter: goodfetch_engine::tasks::TaskStarter::clone(&owner),
    };
    let state = Arc::new(State::new(CrawlRuntime::default()));
    state.bind_store(store);
    let hook = PartitionMembershipHook(state);
    hook.on_member_removed("b".to_owned(), ctx.clone()).await;
    hook.on_member_removed("c".to_owned(), ctx).await;
    owner.stop().await;
    let requests = requests.lock();
    let published = requests
        .last()
        .expect("surviving Lead needs the combined assignment");
    assert_eq!(published.map.map_epoch, 3);
    assert_eq!(
        published.hold_incoming_domains,
        ["first.test", "second.test"]
    );
    assert_eq!(published.hold_incoming_from["first.test"], "b");
    assert_eq!(published.hold_incoming_from["second.test"], "c");
}

#[tokio::test]
async fn cancelling_publication_cannot_open_an_unfenced_domain() {
    let crawl_id = RunId::parse("cancel-publish").unwrap();
    let run_id = RunId::parse("cancel-publish-p0").unwrap();
    with_live_partition(
        LivePartitionSpec {
            seed: 4517,
            crawl_id: crawl_id.clone(),
            partition: 0,
            member: "lead",
            run_id: run_id.clone(),
            map_epoch: 1,
            initial_seed_url: "https://stay.test/page-1",
            initial_held_domains: vec!["stay.test".to_owned()],
        },
        Arc::new(ScriptedPeer::ok("lead")),
        move |mut session| async move {
            let handler = session.extension(PEER_PUBLISH_MAP);
            let publish = |epoch, holds: Vec<String>| {
                let map = PartitionMap::new(epoch, vec![PartitionSlot {
                    partition: 0, member: "lead".to_owned(), run_id: run_id.clone(), peer_address: "lead:9671".to_owned(),
                }]);
                handler.handle(super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)), serde_json::to_value(PublishMapRequest {
                    crawl_id: crawl_id.clone(), map, hold_incoming_domains: holds,
                    hold_incoming_from: BTreeMap::from([("moving.test".to_owned(), "leaving".to_owned())]),
                    target_run_id: Some(run_id.clone()),
                }).unwrap())
            };
            publish(1, Vec::new()).await.unwrap();
            tokio::select! {
                biased;
                result = publish(2, vec!["moving.test".to_owned()]) => panic!("expected an outstanding publication, got {result:?}"),
                () = std::future::ready(()) => {}
            }
            // A stale request observes the committed epoch without adding a hold.
            let observed = publish(1, Vec::new()).await.unwrap();
            let admitted = session.runtime
                .admit_forwarded(&run_id, vec![forwarded_seed("https://moving.test/late")])
                .await;
            assert!(matches!(
                (observed["map_epoch"].as_u64(), admitted.as_ref().map_err(CallError::code)),
                (Some(1), Ok(&1)) | (Some(2), Err("run_busy"))
            ));
            session.abort_run(&run_id).await;
        },
    ).await;
}

#[tokio::test]
async fn replaying_a_removal_map_does_not_hold_an_activated_domain_again() {
    let crawl_id = RunId::parse("removal-replay").unwrap();
    let run_id = RunId::parse("removal-replay-p0").unwrap();
    with_live_partition(
        LivePartitionSpec {
            seed: 4516,
            crawl_id: crawl_id.clone(),
            partition: 0,
            member: "lead",
            run_id: run_id.clone(),
            map_epoch: 1,
            initial_seed_url: "https://stay.test/page-1",
            initial_held_domains: vec!["stay.test".to_owned()],
        },
        Arc::new(ScriptedPeer::ok("lead")),
        move |mut session| async move {
            publish_single_slot_return_map(&session, &crawl_id, &run_id, 2, "worker-b").await;
            let response = install_moving_handoff_from(
                &session,
                &crawl_id,
                &run_id,
                "worker-b",
                1,
                2,
                DomainHandoffSnapshot {
                    domain_key: "moving.test".to_owned(),
                    seen_fingerprints: Vec::new(),
                    pending: Vec::new(),
                    domain_state: BTreeMap::new(),
                    useful_identities: Vec::new(),
                    scope_seeds: Vec::new(),
                },
            )
            .await;
            assert!(response.acked);
            activate_moving_from(&session, &crawl_id, &run_id, "worker-b", 1, 2).await;

            publish_single_slot_return_map(&session, &crawl_id, &run_id, 2, "worker-b").await;

            let admitted = session
                .runtime
                .admit_forwarded(
                    &run_id,
                    vec![forwarded_seed("https://moving.test/after-retry")],
                )
                .await
                .expect("the activated owner must still accept forwarded links");
            assert_eq!(admitted, 1);
            session.abort_run(&run_id).await;
        },
    )
    .await;
}

#[tokio::test]
async fn publish_map_retries_a_failed_commit_before_acknowledging_the_same_epoch() {
    let env = TestEnv::new();
    let (owner, store) = inline_store(&env);
    store
        .write(|db| {
            db.execute_batch(
                "CREATE TRIGGER refuse_publish BEFORE INSERT ON partitioned_crawls
         BEGIN SELECT RAISE(ABORT, 'write refused'); END;",
            )
        })
        .await
        .unwrap();
    let state = Arc::new(State::new(CrawlRuntime::default()));
    state.bind_store(store.clone());
    let crawl_id = RunId::parse("retry-publish").unwrap();
    let map = PartitionMap::new(
        4,
        vec![PartitionSlot {
            partition: 0,
            member: "lead".to_owned(),
            run_id: RunId::parse("retry-publish-p0").unwrap(),
            peer_address: "lead:9671".to_owned(),
        }],
    );
    let handler = super::handoff::PublishMapHandler(Arc::clone(&state));
    let publish = || {
        handler.handle(
            super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
            serde_json::to_value(PublishMapRequest {
                crawl_id: crawl_id.clone(),
                map: map.clone(),
                hold_incoming_domains: Vec::new(),
                hold_incoming_from: BTreeMap::new(),
                target_run_id: None,
            })
            .unwrap(),
        )
    };
    assert_eq!(
        publish().await.unwrap_err().code(),
        ProtocolFailure::InternalError.name()
    );
    assert!(state.get_known(&crawl_id).is_none());
    assert!(
        crate::store::load_record(&store, &crawl_id)
            .await
            .unwrap()
            .is_none()
    );
    store
        .write(|db| db.execute_batch("DROP TRIGGER refuse_publish"))
        .await
        .unwrap();
    publish().await.unwrap();
    let restarted = Arc::new(State::new(CrawlRuntime::default()));
    restarted.bind_store(store);
    let reply = RemoveMemberMapHandler(restarted)
        .handle(
            super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
            json!({"crawl_id": crawl_id, "member": "absent", "from_removal_drain": true}),
        )
        .await
        .unwrap();
    assert_eq!(reply["map"], serde_json::to_value(map).unwrap());
    owner.stop().await;
}

#[test]
fn resuming_with_only_a_report_budget_preserves_the_spill_policy() {
    use goodfetch_engine::settings::{Layers, Values, resolve};
    use goodfetch_protocol::settings::SettingsLayer;

    use super::{ForwardDurabilityPolicy, report_domain_bytes_from_resolved};

    let initial = json!({
        "run_state": {"memory": {"budget": 0}},
        "crawl": {"forwarding": {"max_report_domain_bytes": 17}}
    });
    let layers = Layers {
        user_configuration: Values::read(
            SettingsLayer::UserConfiguration,
            initial.as_object().unwrap(),
            Product::Foxhound,
        )
        .unwrap(),
        ..Layers::default()
    };
    let resolved = resolve(&layers, Product::Foxhound, Product::Foxhound).unwrap();
    let policy = ForwardDurabilityPolicy::from_resolved(&resolved);
    assert_eq!(policy.report_domain_bytes, 17);
    assert_eq!(report_domain_bytes_from_resolved(&resolved), 17);
    assert_eq!(policy.memory_budget_bytes, 0);

    let resumed_layers = Layers {
        run: Values::read(
            SettingsLayer::Run,
            json!({"crawl": {"forwarding": {"max_report_domain_bytes": 0}}})
                .as_object()
                .unwrap(),
            Product::Foxhound,
        )
        .unwrap(),
        ..layers
    };
    let resumed_resolved = resolve(&resumed_layers, Product::Foxhound, Product::Foxhound).unwrap();
    let resumed = ForwardDurabilityPolicy::from_resolved(&resumed_resolved);
    assert_eq!(resumed.report_domain_bytes, 0);
    assert_eq!(resumed.memory_budget_bytes, 0);

    let changed_layers = Layers {
        run: Values::read(
            SettingsLayer::Run,
            json!({
                "run_state": {"memory": {"budget": 4096}},
                "crawl": {"forwarding": {"max_report_domain_bytes": 0}}
            })
            .as_object()
            .unwrap(),
            Product::Foxhound,
        )
        .unwrap(),
        ..resumed_layers
    };
    let changed_resolved = resolve(&changed_layers, Product::Foxhound, Product::Foxhound).unwrap();
    let changed = ForwardDurabilityPolicy::from_resolved(&changed_resolved);
    assert_eq!(changed.memory_budget_bytes, 4096);
    assert_eq!(changed.report_domain_bytes, 0);
}

#[test]
fn forwarding_diagnostics_reject_a_budget_past_the_peer_message_allowance() {
    use goodfetch_engine::settings::{Layers, Values, resolve};
    use goodfetch_protocol::settings::SettingsLayer;

    use super::ForwardDurabilityPolicy;

    let defaults = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
    assert_eq!(
        ForwardDurabilityPolicy::from_resolved(&defaults).report_domain_bytes,
        65_536
    );
    let read = |size| {
        let value = json!({"crawl":{"forwarding":{"max_report_domain_bytes":size}}});
        Values::read(
            SettingsLayer::ProjectConfiguration,
            value.as_object().unwrap(),
            Product::Foxhound,
        )
    };
    assert!(read(4_194_304).is_ok());
    assert!(read(4_194_305).is_err());
}

async fn report_failure(
    state: &Arc<State>,
    crawl_id: &RunId,
    record: crate::store::ForwardingIncompleteRecord,
) -> Result<Value, CallError> {
    super::handoff::ReportIncompleteForwardHandler(Arc::clone(state))
        .handle(
            super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
            serde_json::to_value(crate::handoff::ReportIncompleteForwardRequest {
                crawl_id: crawl_id.clone(),
                record,
                settlement: None,
            })
            .unwrap(),
        )
        .await
}

pub(super) async fn refuse_forwarding_commit(store: &UserStore) {
    store
        .write(|db| db.execute_batch(REFUSE_REPORT))
        .await
        .unwrap();
}

const REFUSE_REPORT: &str = "CREATE TRIGGER refuse_report BEFORE INSERT ON partitioned_crawls
                 BEGIN SELECT RAISE(ABORT, 'report refused'); END;";

#[tokio::test]
async fn incomplete_forward_commits_before_ack_and_preserves_pending_work_on_retry() {
    use goodfetch_protocol::foxhound::crawl::PARTITION_FORWARD_INCOMPLETE;

    use crate::store::{ForwardingIncompleteReason, ForwardingIncompleteRecord};

    let env = TestEnv::new();
    let (owner, store) = inline_store(&env);
    let state = Arc::new(State::new(CrawlRuntime::default()));
    state.bind_store(store.clone());
    let mut record = registered_crawl(&state, "retry-incomplete");
    let crawl_id = record.crawl_id.clone();
    persist_record(&state, &crawl_id).await.unwrap();
    state
        .commit_known_record(&crawl_id, |_, pending| {
            pending.deferred.insert("joining".to_owned());
        })
        .await
        .unwrap();
    let pending = state.pending_added_handoffs(&crawl_id);
    let mut failure = ForwardingIncompleteRecord {
        code: PARTITION_FORWARD_INCOMPLETE.name.to_owned(),
        message: "no live owner".to_owned(),
        source_partition: 0,
        source_run_id: record.map.slots[0].run_id.clone(),
        undelivered_count: 1,
        domains: vec!["beta.test".to_owned()],
        domains_truncated: false,
        reason: ForwardingIncompleteReason::NoLiveOwner,
    };
    refuse_forwarding_commit(&store).await;
    assert_eq!(
        report_failure(&state, &crawl_id, failure.clone())
            .await
            .unwrap_err()
            .code(),
        ProtocolFailure::InternalError.name()
    );
    assert_eq!(state.get_known(&crawl_id).as_ref(), Some(&record));
    assert_eq!(
        crate::store::load_record(&store, &crawl_id)
            .await
            .unwrap()
            .as_ref(),
        Some(&record)
    );
    store
        .write(|db| db.execute_batch("DROP TRIGGER refuse_report"))
        .await
        .unwrap();
    report_failure(&state, &crawl_id, failure.clone())
        .await
        .unwrap();
    failure.undelivered_count = 3;
    report_failure(&state, &crawl_id, failure.clone())
        .await
        .unwrap();
    report_failure(&state, &crawl_id, failure.clone())
        .await
        .unwrap();
    record.incomplete_forwards.push(failure);
    assert_eq!(state.get_known(&crawl_id).as_ref(), Some(&record));
    owner.stop().await;

    let (new_owner, reopened) = inline_store(&env);
    let restarted = Arc::new(State::new(CrawlRuntime::default()));
    restarted.bind_store(reopened);
    restarted.hydrate().await.unwrap();
    assert_eq!(restarted.get_known(&crawl_id), Some(record));
    assert_eq!(restarted.pending_added_handoffs(&crawl_id), pending);
    let restored = super::handoff::ForwardStatusHandler(restarted)
        .handle(
            super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
            json!({"run_id":"retry-incomplete-p0"}),
        )
        .await
        .unwrap();
    assert_eq!(restored["incomplete"]["undelivered_count"], 3);
    new_owner.stop().await;
}

async fn report_after_forwarding_restart(failed: bool, bytes: u64) -> Value {
    use crate::aggregation::running_placeholder;
    use crate::store::{ForwardingIncompleteReason, ForwardingIncompleteRecord};
    use goodfetch_protocol::foxhound::crawl::PARTITION_FORWARD_INCOMPLETE;
    use goodfetch_protocol::run::{EndingError, Lifecycle, RunUsage};

    let env = TestEnv::new();
    let (owner, store) = inline_store_at(env.home().join("0.1").join(crate::store::STORE.file()));
    let runtime = CrawlRuntime::default();
    let mut crawl = registered_crawl(&State::new(runtime.clone()), "mixed");
    let run = crawl.map.slots[0].run_id.clone();
    let pending = ForwardingIncompleteRecord {
        code: PARTITION_FORWARD_INCOMPLETE.name.to_owned(),
        message: "pending".to_owned(),
        source_partition: 0,
        source_run_id: run.clone(),
        reason: ForwardingIncompleteReason::Cancelled,
        undelivered_count: 2,
        domains: vec!["beta.test".to_owned()],
        domains_truncated: false,
    };
    let refused = ForwardingIncompleteRecord {
        reason: ForwardingIncompleteReason::ForwarderClosed,
        undelivered_count: 3,
        domains: vec!["gamma.test".to_owned()],
        message: "refused".to_owned(),
        ..pending.clone()
    };
    let mut committed = refused.clone();
    committed.undelivered_count = 1;
    committed.domains_truncated = true;
    crawl.incomplete_forwards.push(committed);
    // The restarted worker recovered three of the five links recorded on disk.
    crawl.incomplete_forwards.push(ForwardingIncompleteRecord {
        undelivered_count: 5,
        reason: ForwardingIncompleteReason::NoLiveOwner,
        ..pending.clone()
    });
    crawl.incomplete_forwards.push(ForwardingIncompleteRecord {
        source_partition: 1,
        source_run_id: RunId::parse("departed-p1").unwrap(),
        undelivered_count: 4,
        ..pending.clone()
    });
    crawl.report_domain_bytes = Some(bytes);
    crate::store::save_record(&store, crawl).await.unwrap();
    owner.stop().await;
    let mut partition =
        running_placeholder(&run, std::time::SystemTime::UNIX_EPOCH, RunUsage::default());
    partition.lifecycle = Lifecycle::Finished;
    if failed {
        partition.lifecycle = Lifecycle::Failed;
        partition.error = Some(EndingError {
            code: "handler_failed".to_owned(),
            message: "failed handler".to_owned(),
            details: serde_json::Map::from_iter([("label".to_owned(), json!("product"))]),
        });
    }
    let peer = ScriptedPeer::new(
        "other",
        move |method, _| {
            assert_eq!(method, crate::handoff::PEER_FORWARD_STATUS);
            Ok(json!({"pending": 0, "incomplete": pending, "refused": refused}))
        },
        move |method, _| match method {
            "run.progress" => {
                let mut progress = running_progress_json(run.as_str());
                progress["lifecycle"] = json!(partition.lifecycle);
                progress["last"] = json!(true);
                Ok(progress)
            }
            "run.report" => Ok(serde_json::to_value(&partition).unwrap()),
            _ => panic!("unexpected RPC {method}"),
        },
    );
    query_forwarding_report(&env, &runtime, peer, "mixed", None).await
}

async fn query_forwarding_report(
    env: &TestEnv,
    runtime: &CrawlRuntime,
    peer: ScriptedPeer,
    crawl: &str,
    resume: Option<(u64, Result<(), &'static str>)>,
) -> Value {
    let (engine, dependencies, _) = build_test_engine(env, runtime, Arc::new(peer), 4478);
    let (network, dialer) = transport::in_memory();
    let request = async {
        let (mut writer, mut lines) = connect_and_hello(dialer).await;
        if let Some((bytes, expected)) = resume {
            let reply = send_rpc(
                &mut writer, &mut lines, "resume", "run.resume",
                json!({"run_id":crawl, "settings":{"crawl":{"forwarding":{"max_report_domain_bytes":bytes}}}}),
            ).await;
            match expected {
                Ok(()) => assert_eq!(reply["result"]["started_as"], "resumed", "{reply}"),
                Err(code) => assert_eq!(reply["error"]["data"]["code"], code, "{reply}"),
            }
        }
        let progress = send_rpc(
            &mut writer,
            &mut lines,
            "progress",
            "run.progress",
            json!({"run_id":crawl}),
        )
        .await;
        // A missing status is no proof of coverage. It is also no reason
        // to poll a finished Partition forever.
        assert_eq!(progress["result"]["last"], true, "{progress}");
        send_rpc(
            &mut writer,
            &mut lines,
            "2",
            "run.report",
            json!({"run_id":crawl}),
        )
        .await
    };
    let (served, reply) = tokio::join!(
        engine.run_attached(Network::InMemory(network), dependencies),
        request
    );
    served.unwrap();
    reply
}

pub(super) async fn report_from_store(
    env: &TestEnv,
    crawl: &PartitionedCrawlRecord,
    status: impl Fn() -> Result<Value, CallError> + Send + Sync + 'static,
    resume: Option<u64>,
) -> Value {
    save_crawl(env, crawl).await;
    query_forwarding_report(
        env,
        &CrawlRuntime::default(),
        forwarding_peer(status),
        crawl.crawl_id.as_str(),
        resume.map(|bytes| (bytes, Ok(()))),
    )
    .await
}

async fn save_crawl(env: &TestEnv, crawl: &PartitionedCrawlRecord) {
    let (owner, store) = inline_store_at(env.home().join("0.1").join(crate::store::STORE.file()));
    crate::store::save_record(&store, crawl.clone())
        .await
        .unwrap();
    owner.stop().await;
}

fn forwarding_peer(
    status: impl Fn() -> Result<Value, CallError> + Send + Sync + 'static,
) -> ScriptedPeer {
    forwarding_peer_by_run(move |_| status())
}

fn forwarding_peer_by_run(
    status: impl Fn(&str) -> Result<Value, CallError> + Send + Sync + 'static,
) -> ScriptedPeer {
    use goodfetch_protocol::run::{Lifecycle, RunUsage};
    ScriptedPeer::new(
        "other",
        move |method, request| {
            assert_eq!(method, crate::handoff::PEER_FORWARD_STATUS);
            status(request["run_id"].as_str().unwrap())
        },
        |method, payload| {
            let run = RunId::parse(payload["run_id"].as_str().unwrap()).unwrap();
            match method {
                "run.resume" => Ok(json!({
                    "run_id":run, "started_as":"resumed", "lifecycle":"running", "needs":"foxhound"
                })),
                "run.progress" => {
                    let mut progress = running_progress_json(run.as_str());
                    progress["lifecycle"] = json!("finished");
                    progress["last"] = json!(true);
                    Ok(progress)
                }
                "run.report" => {
                    let mut report = crate::aggregation::running_placeholder(
                        &run,
                        std::time::SystemTime::UNIX_EPOCH,
                        RunUsage::default(),
                    );
                    report.lifecycle = Lifecycle::Finished;
                    Ok(serde_json::to_value(report).unwrap())
                }
                _ => panic!("unexpected RPC {method}"),
            }
        },
    )
}

fn pending_crawl() -> PartitionedCrawlRecord {
    let mut crawl = registered_crawl(&State::new(CrawlRuntime::default()), "pending");
    crawl.report_domain_bytes = Some(17);
    crawl.incomplete_forwards.push(
        serde_json::from_value(json!({
            "code":"partition_forward_incomplete", "source_partition":0,
            "source_run_id":"pending-p0", "reason":"cancelled", "undelivered_count":4,
            "domains":["beta.test"], "message":"cannot deliver beta.test"
        }))
        .unwrap(),
    );
    crawl.forwarding_settlements.push(
        serde_json::from_value(json!({
            "source_partition":0, "source_run_id":"pending-p0", "revision":2,
            "recovered":false, "lost_domains":[false]
        }))
        .unwrap(),
    );
    crawl
}

fn recovered_status(revision: u64, pending: u64) -> Value {
    json!({"pending":pending, "settlement":{
        "source_partition":0, "source_run_id":"pending-p0", "revision":revision, "recovered":true
    }})
}

#[tokio::test]
async fn recovery_notice_cannot_clear_a_legacy_failure_of_unknown_origin() {
    let env = TestEnv::new();
    let (owner, store) = inline_store(&env);
    let lead = Arc::new(State::new(CrawlRuntime::default()));
    let mut crawl = pending_crawl();
    crawl.forwarding_settlements.clear();
    crate::store::save_record(&store, crawl.clone())
        .await
        .unwrap();
    lead.bind_store(store.clone());
    super::handoff::ForwardRecoveredHandler(lead)
        .handle(
            super::test_support::test_ext_ctx("part-0".to_owned(), LeadEpoch::new(1)),
            json!({"crawl_id":"pending", "settlement":recovered_status(3, 0)["settlement"]}),
        )
        .await
        .unwrap();
    let saved = crate::store::load_record(&store, &crawl.crawl_id)
        .await
        .unwrap();
    owner.stop().await;
    crawl
        .forwarding_settlements
        .push(serde_json::from_value(recovered_status(3, 0)["settlement"].clone()).unwrap());
    assert_eq!(saved, Some(crawl));
}

async fn deliver_worker_notice(env: &TestEnv, notice: Value) {
    let (owner, store) = inline_store_at(env.home().join("0.1").join(crate::store::STORE.file()));
    let lead = Arc::new(State::new(CrawlRuntime::default()));
    lead.bind_store(store);
    record_worker_notice(lead, notice).await;
    owner.stop().await;
}

async fn record_worker_notice(lead: Arc<State>, notice: Value) {
    let mut payload = json!({"crawl_id":"pending", "settlement":notice["settlement"]});
    let response = if let Some(record) = notice.get("incomplete") {
        payload["record"] = record.clone();
        super::handoff::ReportIncompleteForwardHandler(lead)
            .handle(
                super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                payload,
            )
            .await
    } else {
        super::handoff::ForwardRecoveredHandler(lead)
            .handle(
                super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                payload,
            )
            .await
    };
    assert_eq!(response.unwrap()["ok"], true);
}

#[rstest::rstest]
#[case::in_order(pending_status(1, 7), recovered_status(2, 0), 7)]
#[case::delayed_failure(recovered_status(2, 0), pending_status(1, 7), 4)]
#[tokio::test]
async fn an_older_notice_cannot_revive_links_beside_an_unclassified_failure(
    #[case] first: Value,
    #[case] second: Value,
    #[case] interim_count: u64,
) {
    let env = TestEnv::new();
    let mut crawl = pending_crawl();
    crawl.forwarding_settlements.clear();
    save_crawl(&env, &crawl).await;

    deliver_worker_notice(&env, first).await;
    let interim = report_after_reopen(&env, &crawl).await;
    assert_eq!(
        interim["result"]["error"]["details"]["undelivered_count"], interim_count,
        "{interim}"
    );
    deliver_worker_notice(&env, second).await;
    let durable = report_after_reopen(&env, &crawl).await;
    let details = &durable["result"]["error"]["details"];
    assert_eq!(details["undelivered_count"], 4, "{durable}");
    assert_eq!(details["domains"], json!(["beta.test"]));
    assert_eq!(details["undelivered_count_unknown"], true);
    assert!(details.get("causes").is_none());
}

async fn member_status(source: Arc<State>) -> Value {
    super::handoff::ForwardStatusHandler(source)
        .handle(
            super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
            json!({"run_id":"pending-p0"}),
        )
        .await
        .unwrap()
}

#[rstest::rstest]
#[case::prior_notice(64, true, json!(["beta.test"]), false, None, 4)]
#[case::lost_notices(64, false, json!(["beta.test"]), false, None, 4)]
#[case::zero_prior_notice(0, true, json!([]), true, None, 4)]
#[case::zero_lost_notices(0, false, json!([]), true, None, 4)]
#[case::with_refusal(64, false, json!(["beta.test"]), false, Some(1), 5)]
#[tokio::test]
async fn a_member_recovery_survives_polling_with_unclassified_losses(
    #[case] bytes: u64,
    #[case] prior_notice: bool,
    #[case] domains: Value,
    #[case] truncated: bool,
    #[case] refused: Option<u64>,
    #[case] expected: u64,
) {
    let env = TestEnv::new();
    let mut crawl = pending_crawl();
    crawl.forwarding_settlements.clear();
    crawl.report_domain_bytes = Some(64);
    let (writer, member) = inline_store(&env);
    crate::store::save_record(&member, crawl.clone())
        .await
        .unwrap();
    let source = Arc::new(State::new(CrawlRuntime::default()));
    source.bind_store(member);
    let mut pending = pending_status(1, 7);
    pending["incomplete"]["domains"] = json!(["later.test"]);
    record_worker_notice(Arc::clone(&source), pending.clone()).await;
    if let Some(count) = refused {
        record_worker_notice(Arc::clone(&source), refusal_status(count, 0)).await;
    }
    record_worker_notice(source, recovered_status(2, 0)).await;
    writer.stop().await;
    let (reader, member) = inline_store(&env);
    let reopened = Arc::new(State::new(CrawlRuntime::default()));
    reopened.bind_store(member);
    let status = member_status(reopened).await;
    reader.stop().await;
    // Earlier minors still see the failure in the original slot.
    assert_eq!(status["incomplete"]["undelivered_count"], 4);
    assert!(status.get("settlement").is_none());

    crawl.incomplete_forwards.clear();
    crawl.report_domain_bytes = Some(bytes);
    save_crawl(&env, &crawl).await;
    if prior_notice {
        deliver_worker_notice(&env, pending.clone()).await;
    }
    let poll = || {
        let reply = status.clone();
        forwarding_peer(move || Ok(reply.clone()))
    };
    let first =
        query_forwarding_report(&env, &CrawlRuntime::default(), poll(), "pending", None).await;
    let reopened = report_after_reopen(&env, &crawl).await;
    deliver_worker_notice(&env, pending).await;
    let delayed = report_after_reopen(&env, &crawl).await;
    let second =
        query_forwarding_report(&env, &CrawlRuntime::default(), poll(), "pending", None).await;
    let durable = report_after_reopen(&env, &crawl).await;
    deliver_worker_notice(&env, recovered_status(2, 0)).await;
    let direct = report_after_reopen(&env, &crawl).await;
    let control = &direct["result"]["error"]["details"];
    assert_eq!(control["undelivered_count"], expected, "{direct}");
    assert_eq!(control["undelivered_count_unknown"], true);
    assert_eq!(control["domains"], domains);
    assert_eq!(control["domains_truncated"] == true, truncated);
    assert_eq!(first["result"]["error"]["details"], *control, "{status}");
    assert_eq!(reopened["result"]["error"]["details"], *control);
    assert_eq!(delayed["result"]["error"]["details"], *control);
    assert_eq!(second["result"]["error"]["details"], *control);
    assert_eq!(durable["result"]["error"]["details"], *control);
}

#[rstest::rstest]
#[case::different_source(json!({"source_run_id":"other"}), false)]
#[case::zero_revision(json!({"revision":0}), false)]
#[case::deferred(json!({"deferred":"Recovered"}), false)]
#[case::ordinary_settlement(json!({}), true)]
#[tokio::test]
async fn contradictory_recovery_evidence_cannot_change_a_worker_balance(
    #[case] invalid: Value,
    #[case] ordinary: bool,
) {
    let env = TestEnv::new();
    let crawl = pending_crawl();
    let mut recovery = recovered_status(3, 0)["settlement"].clone();
    recovery
        .as_object_mut()
        .unwrap()
        .extend(invalid.as_object().unwrap().clone());
    let mut status =
        json!({"pending":0, "incomplete":pending_status(1,9)["incomplete"], "recovery":recovery});
    if ordinary {
        status["settlement"] = recovered_status(3, 0)["settlement"].clone();
    }
    let first = report_from_store(&env, &crawl, move || Ok(status.clone()), None).await;
    let reopened = report_after_reopen(&env, &crawl).await;
    assert_pending_report(&first, 4);
    assert_pending_report(&reopened, 4);
}

#[rstest::rstest]
#[case::status_first(None, false, 64, json!(["beta.test","later.test"]), false)]
#[case::same_revision(Some(1), false, 64, json!(["beta.test","later.test"]), false)]
#[case::older_revision(Some(2), false, 64, json!(["beta.test","later.test"]), false)]
#[case::interim_only(Some(1), true, 64, json!(["beta.test","later.test"]), false)]
#[case::tight_budget(Some(1), false, 17, json!(["beta.test"]), true)]
#[tokio::test]
async fn a_worker_status_preserves_an_independent_legacy_loss_across_recovery(
    #[case] prior_notice: Option<u64>,
    #[case] interim_only: bool,
    #[case] bytes: u64,
    #[case] domains: Value,
    #[case] truncated: bool,
) {
    let env = TestEnv::new();
    let mut crawl = pending_crawl();
    crawl.forwarding_settlements.clear();
    crawl.report_domain_bytes = Some(64);
    let (owner, store) = inline_store(&env);
    crate::store::save_record(&store, crawl.clone())
        .await
        .unwrap();
    let source = Arc::new(State::new(CrawlRuntime::default()));
    source.bind_store(store);
    let mut notice = pending_status(1, 1);
    notice["incomplete"]["domains"] = json!(["later.test"]);
    record_worker_notice(Arc::clone(&source), notice.clone()).await;
    let status = member_status(source).await;
    owner.stop().await;
    assert_eq!(status["settlement"]["unclassified"]["undelivered_count"], 4);

    crawl.incomplete_forwards.clear();
    crawl.report_domain_bytes = Some(bytes);
    let peer = if interim_only {
        forwarding_peer(add_waiting_member(
            &mut crawl,
            vec![status],
            json!({"pending":0}),
        ))
    } else {
        forwarding_peer(move || Ok(status.clone()))
    };
    save_crawl(&env, &crawl).await;
    if let Some(revision) = prior_notice {
        notice["settlement"]["revision"] = json!(revision);
        deliver_worker_notice(&env, notice).await;
    }
    let report =
        query_forwarding_report(&env, &CrawlRuntime::default(), peer, "pending", None).await;
    let details = &report["result"]["error"]["details"];
    assert_eq!(details["undelivered_count"], 4, "{report}");
    assert_eq!(details["undelivered_count_unknown"], true);
    assert_eq!(details["causes"][0]["undelivered_count"], 1);
    assert_ne!(details["causes"][0]["undelivered_count_unknown"], true);
    assert_eq!(details["causes"][1]["undelivered_count"], 3);
    assert_eq!(details["causes"][1]["undelivered_count_unknown"], true);
    assert_eq!(details["domains"], domains);
    assert_eq!(details["domains_truncated"] == true, truncated);

    deliver_worker_notice(&env, recovered_status(3, 0)).await;
    let reopened = report_after_reopen(&env, &crawl).await;
    let remaining = &reopened["result"]["error"]["details"];
    assert_eq!(remaining["undelivered_count"], 4, "{reopened}");
    assert_eq!(remaining["undelivered_count_unknown"], true);
    assert_eq!(remaining["domains"], json!(["beta.test"]));
    assert!(remaining.get("causes").is_none());
}

#[tokio::test]
async fn a_later_outbox_drain_preserves_an_unclassified_failure_after_reopen() {
    let env = TestEnv::new();
    let (owner, store) = inline_store(&env);
    let lead = Arc::new(State::new(CrawlRuntime::default()));
    let mut legacy = pending_crawl();
    legacy.forwarding_settlements.clear();
    crate::store::save_record(&store, legacy.clone())
        .await
        .unwrap();
    lead.bind_store(store.clone());

    let mut later = pending_crawl();
    later.forwarding_settlements[0].revision = 1;
    later.incomplete_forwards[0].undelivered_count = 1;
    later.incomplete_forwards[0].domains = vec!["later.test".to_owned()];
    later.incomplete_forwards[0].message = "One link remains".to_owned();
    super::handoff::ReportIncompleteForwardHandler(Arc::clone(&lead))
        .handle(
            super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
            json!({"crawl_id":"pending", "record":later.incomplete_forwards[0],
                "settlement":later.forwarding_settlements[0]}),
        )
        .await
        .unwrap();
    let mixed = crate::store::load_record(&store, &legacy.crawl_id)
        .await
        .unwrap()
        .unwrap();
    super::handoff::ForwardRecoveredHandler(lead)
        .handle(
            super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
            json!({"crawl_id":"pending", "settlement":recovered_status(2, 0)["settlement"]}),
        )
        .await
        .unwrap();
    owner.stop().await;
    let (reader, reopened) = inline_store(&env);
    let saved = crate::store::load_record(&reopened, &legacy.crawl_id)
        .await
        .unwrap()
        .unwrap();
    reader.stop().await;
    assert_eq!(saved.incomplete_forwards[0].undelivered_count, 4);
    assert_eq!(saved.forwarding_settlements[0].revision, 2);
    let reply = report_from_store(&env, &mixed, || Ok(json!({"pending":0})), None).await;
    let details = &reply["result"]["error"]["details"];
    assert_eq!(details["undelivered_count"], 4, "{reply}");
    assert_eq!(details["undelivered_count_unknown"], true);
    assert_eq!(details["domains_truncated"], true);
}

#[rstest::rstest]
#[case::unversioned(false, "incomplete")]
#[case::stale_typed_failure(true, "complete")]
#[tokio::test]
async fn a_drain_rejects_stale_pairs_but_cannot_disprove_unversioned_losses(
    #[case] stale: bool,
    #[case] completeness: &str,
) {
    let env = TestEnv::new();
    let mut crawl = pending_crawl();
    let mut live = crawl.incomplete_forwards.pop().unwrap();
    live.reason = crate::store::ForwardingIncompleteReason::NoLiveOwner;
    let mut status = json!({"pending":0,"incomplete":live});
    if stale {
        status["settlement"] = json!(crawl.forwarding_settlements[0]);
    }
    crawl.forwarding_settlements[0] =
        serde_json::from_value(recovered_status(3, 0)["settlement"].clone()).unwrap();
    let reply = report_from_store(&env, &crawl, move || Ok(status.clone()), None).await;
    assert_eq!(reply["result"]["completeness"], completeness, "{reply}");
    if !stale {
        let details = &reply["result"]["error"]["details"];
        assert_eq!(details["undelivered_count"], 4);
        assert_eq!(details["reason"], "no_live_owner");
    }
}

#[rstest::rstest]
#[case::worker_failure_in_refused("cancelled", "pending-p0", false, 4)]
#[case::other_source("forwarder_closed", "other-run", false, 4)]
#[case::two_refusal_slots("forwarder_closed", "pending-p0", true, 4)]
#[case::refusal_alongside_recovery("forwarder_closed", "pending-p0", false, 2)]
#[tokio::test]
async fn only_a_valid_refusal_can_accompany_a_committed_recovery(
    #[case] reason: &str,
    #[case] source: &str,
    #[case] duplicate: bool,
    #[case] count: u64,
) {
    let env = TestEnv::new();
    let crawl = pending_crawl();
    let mut status = recovered_status(3, 0);
    status["refused"] = json!(crawl.incomplete_forwards[0]);
    status["refused"]["reason"] = json!(reason);
    status["refused"]["source_run_id"] = json!(source);
    status["refused"]["undelivered_count"] = json!(2);
    if duplicate {
        status["incomplete"] = status["refused"].clone();
    }

    let reply = report_from_store(&env, &crawl, move || Ok(status.clone()), None).await;
    let path = env.home().join("0.1").join(crate::store::STORE.file());
    let (reader, reopened) = inline_store_at(path);
    let saved = crate::store::load_record(&reopened, &crawl.crawl_id)
        .await
        .unwrap()
        .unwrap();
    reader.stop().await;
    if count == 4 {
        assert_eq!(saved, crawl);
    } else {
        assert!(saved.forwarding_settlements[0].recovered);
    }
    assert_eq!(
        reply["result"]["error"]["details"]["undelivered_count"], count,
        "{reply}"
    );
}

#[tokio::test]
async fn overlapping_reports_do_not_assign_unclassified_links_to_a_known_cause() {
    let env = TestEnv::new();
    let mut crawl = pending_crawl();
    let mut legacy = crawl.incomplete_forwards[0].clone();
    legacy.reason = crate::store::ForwardingIncompleteReason::NoLiveOwner;
    crawl.incomplete_forwards[0].reason =
        crate::store::ForwardingIncompleteReason::OutboxSpillFailed;
    crawl.incomplete_forwards[0].undelivered_count = 1;
    crawl.forwarding_settlements[0]
        .lost
        .insert(crate::store::ForwardingIncompleteReason::Cancelled, 1);
    crawl.forwarding_settlements[0].lost_domains = vec![true];
    let reply = report_from_store(
        &env,
        &crawl,
        move || Ok(json!({"pending":0, "incomplete":legacy})),
        None,
    )
    .await;
    let details = &reply["result"]["error"]["details"];
    assert_eq!(details["undelivered_count_unknown"], true, "{reply}");
    assert_eq!(details["undelivered_count"], 4);
    let causes = details["causes"].as_array().unwrap();
    assert!(
        causes
            .iter()
            .any(|cause| cause["reason"] == "cancelled" && cause["undelivered_count"] == 1)
    );
    assert!(
        causes.iter().any(|cause| cause["reason"] == "no_live_owner"
            && cause["undelivered_count_unknown"] == true)
    );
}

fn refusal_status(count: u64, pending: u64) -> Value {
    let mut entry = pending_crawl().incomplete_forwards.pop().unwrap();
    entry.reason = crate::store::ForwardingIncompleteReason::ForwarderClosed;
    entry.undelivered_count = count;
    json!({"pending":pending, "incomplete":entry})
}

async fn report_after_reopen(env: &TestEnv, crawl: &PartitionedCrawlRecord) -> Value {
    query_forwarding_report(
        env,
        &CrawlRuntime::default(),
        forwarding_peer(|| Ok(json!({"pending":0}))),
        crawl.crawl_id.as_str(),
        None,
    )
    .await
}

#[tokio::test]
async fn refusals_reported_with_a_recovery_survive_reopening_the_lead_store() {
    let env = TestEnv::new();
    let crawl = pending_crawl();
    let mut status = recovered_status(3, 0);
    status["refused"] = refusal_status(2, 0)["incomplete"].clone();
    let first = report_from_store(&env, &crawl, move || Ok(status.clone()), None).await;
    assert_eq!(
        first["result"]["error"]["details"]["undelivered_count"], 2,
        "{first}"
    );

    let reopened = report_after_reopen(&env, &crawl).await;
    let result = &reopened["result"];
    assert_eq!(result["completeness"], "incomplete", "{reopened}");
    let details = &result["error"]["details"];
    assert_eq!(details["reason"], "forwarder_closed");
    assert_eq!(details["undelivered_count"], 2);
}

fn failed_worker_status(permanent: bool) -> Value {
    let crawl = pending_crawl();
    let mut status = json!({"pending":0, "incomplete":crawl.incomplete_forwards[0],
        "settlement":crawl.forwarding_settlements[0]});
    if permanent {
        status["settlement"]["lost"] = json!({"cancelled":4});
        status["settlement"]["lost_domains"] = json!([true]);
    }
    status
}

fn add_waiting_member(
    crawl: &mut PartitionedCrawlRecord,
    earlier: Vec<Value>,
    last: Value,
) -> impl Fn() -> Result<Value, CallError> + use<> {
    add_second_member(crawl);
    waiting_replies(earlier, last)
}

fn add_second_member(crawl: &mut PartitionedCrawlRecord) {
    crawl.map.slots.push(PartitionSlot {
        partition: 1,
        member: "second".to_owned(),
        run_id: RunId::parse("pending-p1").unwrap(),
        peer_address: "second:9671".to_owned(),
    });
}

fn waiting_replies(earlier: Vec<Value>, last: Value) -> impl Fn() -> Result<Value, CallError> {
    waiting_for_final_status(earlier, Ok(last))
}

fn waiting_for_final_status(
    earlier: Vec<Value>,
    last: Result<Value, CallError>,
) -> impl Fn() -> Result<Value, CallError> {
    // The progress RPC samples both members before the report starts.
    let mut replies = vec![Ok(json!({"pending":0})), Ok(json!({"pending":0}))];
    for status in earlier {
        replies.extend([Ok(status), Ok(json!({"pending":1}))]);
    }
    replies.extend([last, Ok(json!({"pending":0}))]);
    let replies = Mutex::new(replies.into_iter());
    move || replies.lock().next().unwrap()
}

fn pending_status(revision: u64, remaining: u64) -> Value {
    let mut status = failed_worker_status(false);
    status["settlement"]["revision"] = json!(revision);
    status["incomplete"]["undelivered_count"] = json!(remaining);
    status
}

async fn report_with_final_status(env: &TestEnv, last: Value) -> Value {
    query_forwarding_report(
        env,
        &CrawlRuntime::default(),
        forwarding_peer(waiting_replies(vec![], last)),
        "pending",
        None,
    )
    .await
}

fn assert_pending_report(reply: &Value, remaining: u64) {
    let details = &reply["result"]["error"]["details"];
    assert_eq!(details["undelivered_count"], remaining, "{reply}");
    assert_eq!(details["domains"], json!(["beta.test"]));
    assert_ne!(details["undelivered_count_unknown"], true);
}

#[rstest::rstest]
#[case::stale_recovery(recovered_status(3, 0), 4)]
#[case::contradictory_recovery(recovered_status(4, 0), 4)]
#[case::different_balance(pending_status(4, 2), 4)]
#[case::matching_confirmation(pending_status(4, 1), 1)]
#[tokio::test]
async fn only_a_matching_final_failure_can_confirm_a_pending_reduction_after_reopen(
    #[case] last: Value,
    #[case] remaining: u64,
) {
    let env = TestEnv::new();
    let mut crawl = pending_crawl();
    let status = add_waiting_member(&mut crawl, vec![pending_status(4, 1)], json!({"pending":0}));
    let first = report_from_store(&env, &crawl, status, None).await;
    assert_pending_report(&first, 4);

    let next = report_with_final_status(&env, last).await;
    let durable = report_after_reopen(&env, &crawl).await;
    assert_pending_report(&next, remaining);
    assert_pending_report(&durable, remaining);

    let recovered = report_with_final_status(&env, recovered_status(5, 0)).await;
    let reopened = report_after_reopen(&env, &crawl).await;
    assert_eq!(
        recovered["result"]["completeness"], "complete",
        "{recovered}"
    );
    assert_eq!(reopened["result"]["completeness"], "complete", "{reopened}");
}

fn permanent_losses() -> Value {
    let mut lost = failed_worker_status(true);
    lost["settlement"]["revision"] = json!(4);
    lost
}

#[rstest::rstest]
#[case::stale_then_new(vec![failed_worker_status(false), permanent_losses()], "incomplete")]
#[case::stale_only(vec![failed_worker_status(false)], "complete")]
#[case::new_only(vec![permanent_losses()], "incomplete")]
#[tokio::test]
async fn a_stale_pending_report_cannot_hide_new_losses_after_recovery(
    #[case] earlier: Vec<Value>,
    #[case] completeness: &str,
) {
    let env = TestEnv::new();
    let mut crawl = pending_crawl();
    crawl.incomplete_forwards.clear();
    crawl.forwarding_settlements[0] =
        serde_json::from_value(recovered_status(3, 0)["settlement"].clone()).unwrap();
    let status = add_waiting_member(&mut crawl, earlier, json!({"pending":0}));
    let first = report_from_store(&env, &crawl, status, None).await;
    let reopened = report_after_reopen(&env, &crawl).await;
    assert_eq!(first["result"]["completeness"], completeness, "{first}");
    assert_eq!(
        reopened["result"]["completeness"], completeness,
        "{reopened}"
    );
    if completeness == "incomplete" {
        assert_pending_report(&first, 4);
        assert_pending_report(&reopened, 4);
    }
}

#[tokio::test]
async fn a_concurrent_recovery_does_not_hide_later_permanent_losses() {
    assert_report_across_recovery(pending_crawl(), vec![permanent_losses()], 4).await;
}

#[tokio::test]
async fn a_concurrent_recovery_retires_only_the_earlier_pending_balance() {
    // Revision 2 reached the Lead through polling ahead of its notification.
    let mut crawl = pending_crawl();
    crawl.forwarding_settlements.clear();
    crawl.incomplete_forwards.clear();
    assert_report_across_recovery(crawl, vec![pending_status(4, 2), pending_status(5, 1)], 2).await;
}

async fn assert_report_across_recovery(
    crawl: PartitionedCrawlRecord,
    later: Vec<Value>,
    remaining: u64,
) {
    let env = TestEnv::new();
    let first =
        report_across_recovery(&env, crawl, vec![], failed_worker_status(false), later).await;
    let reopened = report_with_final_status(&env, recovered_status(3, 0)).await;
    assert_pending_report(&first, remaining);
    assert_pending_report(&reopened, remaining);
}

async fn report_across_recovery(
    env: &TestEnv,
    crawl: PartitionedCrawlRecord,
    earlier: Vec<Value>,
    concurrent: Value,
    later: Vec<Value>,
) -> Value {
    report_during_recovery(
        env,
        crawl,
        earlier,
        concurrent,
        later,
        RecoveryWriter::Local,
    )
    .await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RecoveryWriter {
    Local,
    Second,
    SecondWhilePollsFail,
    SecondWhileAllWritesFail,
}

async fn report_during_recovery(
    env: &TestEnv,
    mut crawl: PartitionedCrawlRecord,
    earlier: Vec<Value>,
    concurrent: Value,
    later: Vec<Value>,
    writer: RecoveryWriter,
) -> Value {
    add_second_member(&mut crawl);
    save_crawl(env, &crawl).await;
    let path = env.home().join("0.1").join(crate::store::STORE.file());
    let db = Connection::open(&path).unwrap();
    if matches!(
        writer,
        RecoveryWriter::SecondWhilePollsFail | RecoveryWriter::SecondWhileAllWritesFail
    ) {
        // Reject every poll carrying losses while leaving the second
        // writer's recovery free to commit, even if both race.
        db.execute_batch(
            "CREATE TRIGGER refuse_report BEFORE INSERT ON partitioned_crawls
             WHEN json_array_length(NEW.record_json, '$.incomplete_forwards') > 0
             BEGIN SELECT RAISE(ABORT, 'report refused'); END;",
        )
        .unwrap();
    }

    let observed = Arc::new(tokio::sync::Notify::new());
    let signal = Arc::clone(&observed);
    let (committed, ready) = watch::channel(false);
    let earlier = Mutex::new(earlier.into_iter());
    let replies = Mutex::new(later.into_iter());
    let offline = Mutex::new(false);
    let peer = forwarding_peer_by_run(move |run| match run {
        "pending-p0" if !*ready.borrow() => {
            if let Some(reply) = earlier.lock().next() {
                return Ok(reply);
            }
            // The previous round ended before this request. A delayed
            // notification can now be ordered precisely against that round.
            signal.notify_one();
            Ok(concurrent.clone())
        }
        "pending-p0" => {
            if let Some(status) = replies.lock().next() {
                return Ok(status);
            }
            if writer == RecoveryWriter::SecondWhilePollsFail {
                Connection::open(&path)
                    .unwrap()
                    .execute_batch("DROP TRIGGER refuse_report")
                    .unwrap();
            }
            *offline.lock() = true;
            Err(CallError::protocol(
                ProtocolFailure::InternalError,
                "offline",
            ))
        }
        // Keep polling until the first member actually disconnects.
        "pending-p1" => Ok(json!({"pending":u64::from(!*offline.lock())})),
        _ => panic!("unexpected source {run}"),
    });
    let (engine, dependencies, extensions) =
        build_test_engine(env, &CrawlRuntime::default(), Arc::new(peer), 4478);
    let (network, dialer) = transport::in_memory();
    let request = async {
        let (mut writer, mut lines) = connect_and_hello(dialer).await;
        send_rpc(
            &mut writer,
            &mut lines,
            "2",
            "run.report",
            json!({"run_id":"pending"}),
        )
        .await
    };
    let notice = async {
        observed.notified().await;
        if writer == RecoveryWriter::Local {
            let ack = extensions[crate::handoff::PEER_FORWARD_RECOVERED]
                .handle(
                    super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                    json!({"crawl_id":"pending", "settlement":recovered_status(3, 0)["settlement"]}),
                )
                .await
                .unwrap();
            assert_eq!(ack["ok"], true);
        } else {
            deliver_worker_notice(env, recovered_status(3, 0)).await;
        }
        committed.send(true).unwrap();
    };
    let (served, first, ()) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            request,
            notice
        )
    })
    .await
    .unwrap();
    served.unwrap();
    if writer == RecoveryWriter::SecondWhileAllWritesFail {
        db.execute_batch("DROP TRIGGER refuse_report").unwrap();
    }
    first
}

fn peak_with_refusal() -> Value {
    let mut peak = pending_status(2, 7);
    peak["refused"] = refusal_status(1, 0)["incomplete"].clone();
    peak
}

#[rstest::rstest]
#[case::before(RecoveryWriter::SecondWhilePollsFail, vec![], vec![peak_with_refusal(), permanent_losses()], permanent_losses(), 5, 5)]
#[case::between(RecoveryWriter::SecondWhilePollsFail, vec![peak_with_refusal()], vec![permanent_losses()], permanent_losses(), 5, 5)]
#[case::after(RecoveryWriter::SecondWhilePollsFail, vec![peak_with_refusal(), permanent_losses()], vec![], permanent_losses(), 5, 5)]
#[case::smaller_pending(RecoveryWriter::SecondWhilePollsFail, vec![peak_with_refusal(), pending_status(4, 2)], vec![], pending_status(4, 2), 3, 3)]
#[case::committed(RecoveryWriter::Second, vec![peak_with_refusal(), permanent_losses()], vec![], permanent_losses(), 12, 5)]
#[tokio::test]
async fn retry_orders_worker_results_against_the_durable_recovery(
    #[case] writer: RecoveryWriter,
    #[case] earlier: Vec<Value>,
    #[case] later: Vec<Value>,
    #[case] latest: Value,
    #[case] expected: u64,
    #[case] confirmed: u64,
) {
    let env = TestEnv::new();
    let mut crawl = pending_crawl();
    crawl.incomplete_forwards.clear();
    crawl.forwarding_settlements.clear();
    crawl.report_domain_bytes = Some(64);
    let first = report_during_recovery(
        &env,
        crawl.clone(),
        earlier,
        json!({"pending":1}),
        later,
        writer,
    )
    .await;
    let reopened = report_after_reopen(&env, &crawl).await;
    deliver_worker_notice(&env, pending_status(2, 7)).await;
    let stale = report_after_reopen(&env, &crawl).await;
    let last = report_with_final_status(&env, latest).await;
    let durable = report_after_reopen(&env, &crawl).await;
    assert_pending_report(&first, expected);
    assert_pending_report(&reopened, expected);
    assert_pending_report(&stale, expected);
    assert_pending_report(&last, confirmed);
    assert_pending_report(&durable, confirmed);
}

#[tokio::test]
async fn retry_keeps_the_new_loss_domains_after_the_old_peak_is_retired() {
    let env = TestEnv::new();
    let mut crawl = pending_crawl();
    crawl.incomplete_forwards.clear();
    crawl.forwarding_settlements.clear();
    let mut loss = permanent_losses();
    loss["incomplete"]["domains"] = json!(["gamma.test"]);
    let first = report_during_recovery(
        &env,
        crawl.clone(),
        vec![pending_status(2, 7), loss],
        json!({"pending":1}),
        vec![],
        RecoveryWriter::SecondWhilePollsFail,
    )
    .await;
    let reopened = report_after_reopen(&env, &crawl).await;
    let details = &first["result"]["error"]["details"];
    assert_eq!(details["undelivered_count"], 4, "{first}");
    assert_eq!(details["domains"], json!(["gamma.test"]));
    assert_ne!(details["domains_truncated"], true);
    assert_eq!(reopened["result"]["error"]["details"], *details);
}

#[tokio::test]
async fn retry_waits_for_confirmation_even_when_a_failed_outbox_counted_zero_rows() {
    let env = TestEnv::new();
    let crawl = pending_crawl();
    let mut empty = pending_status(4, 0);
    empty["incomplete"]["reason"] = json!("outbox_spill_failed");
    empty["incomplete"]["domains"] = json!([]);
    empty["settlement"]["lost_domains"] = json!([]);
    let first = report_during_recovery(
        &env,
        crawl.clone(),
        vec![],
        json!({"pending":1}),
        vec![empty, recovered_status(5, 0)],
        RecoveryWriter::SecondWhilePollsFail,
    )
    .await;
    let reopened = report_after_reopen(&env, &crawl).await;
    assert_eq!(first["result"]["completeness"], "incomplete", "{first}");
    assert_eq!(
        reopened["result"]["error"]["details"]["undelivered_count"], 0,
        "{reopened}"
    );
    let confirmed = report_with_final_status(&env, recovered_status(5, 0)).await;
    assert_eq!(
        confirmed["result"]["completeness"], "complete",
        "{confirmed}"
    );
}

#[rstest::rstest]
#[case::empty(vec![], "unverified")]
#[case::rejected(vec![permanent_losses()], "incomplete")]
#[tokio::test]
async fn the_final_report_uses_the_committed_row_even_when_the_registry_lags(
    #[case] later: Vec<Value>,
    #[case] completeness: &str,
) {
    let env = TestEnv::new();
    let crawl = pending_crawl();
    let first = report_during_recovery(
        &env,
        crawl.clone(),
        vec![],
        json!({"pending":1}),
        later,
        RecoveryWriter::SecondWhileAllWritesFail,
    )
    .await;
    let reopened = report_after_reopen(&env, &crawl).await;
    assert_eq!(first["result"]["completeness"], completeness, "{first}");
    if completeness == "incomplete" {
        assert_pending_report(&first, 4);
    }
    assert_eq!(reopened["result"]["completeness"], "complete", "{reopened}");
}

#[tokio::test]
async fn a_late_recovery_cannot_recreate_a_removed_crawl_on_retry() {
    let env = TestEnv::new();
    let mut crawl = pending_crawl();
    let replies = add_waiting_member(
        &mut crawl,
        vec![peak_with_refusal()],
        recovered_status(3, 0),
    );
    save_crawl(&env, &crawl).await;
    let path = env.home().join("0.1").join(crate::store::STORE.file());
    let db = Connection::open(&path).unwrap();
    db.execute_batch(REFUSE_REPORT).unwrap();
    let peer = forwarding_peer(move || {
        let reply = replies()?;
        if reply["settlement"]["revision"] == 3 {
            Connection::open(&path)
                .unwrap()
                .execute_batch("DROP TRIGGER refuse_report; DELETE FROM partitioned_crawls")
                .unwrap();
        }
        Ok(reply)
    });
    let report =
        query_forwarding_report(&env, &CrawlRuntime::default(), peer, "pending", None).await;
    assert_eq!(
        report["error"]["data"]["code"], "invalid_params",
        "{report}"
    );
    let (reader, reopened) =
        inline_store_at(env.home().join("0.1").join(crate::store::STORE.file()));
    assert_eq!(
        crate::store::load_record(&reopened, &crawl.crawl_id)
            .await
            .unwrap(),
        None
    );
    reader.stop().await;
}

#[rstest::rstest]
#[case::another_decrease(pending_status(6, 1), true)]
#[case::identical(pending_status(4, 2), false)]
#[tokio::test]
async fn a_failed_write_cannot_silently_discard_an_intermediate_balance(
    #[case] third: Value,
    #[case] ambiguous: bool,
) {
    let env = TestEnv::new();
    let mut crawl = pending_crawl();
    crawl.forwarding_settlements[0].revision = 1;
    let replies = add_waiting_member(
        &mut crawl,
        vec![pending_status(2, 7), pending_status(4, 2), third],
        json!({"pending":0}),
    );
    save_crawl(&env, &crawl).await;
    let path = env.home().join("0.1").join(crate::store::STORE.file());
    let db = Connection::open(path).unwrap();
    db.execute_batch(REFUSE_REPORT).unwrap();
    let first = tokio::time::timeout(
        Duration::from_secs(3),
        query_forwarding_report(
            &env,
            &CrawlRuntime::default(),
            forwarding_peer(replies),
            "pending",
            None,
        ),
    )
    .await
    .unwrap();
    db.execute_batch("DROP TRIGGER refuse_report").unwrap();
    if ambiguous {
        assert_eq!(first["error"]["data"]["code"], "internal_error", "{first}");
    } else {
        assert_pending_report(&first, 7);
    }
    assert_pending_report(&report_after_reopen(&env, &crawl).await, 4);
}

fn mixed_worker_status() -> Value {
    let mut latest = permanent_losses();
    latest["settlement"]["revision"] = json!(5);
    latest["incomplete"]["undelivered_count"] = json!(5);
    latest["incomplete"]["domains"] = json!(["gamma.test"]);
    latest
}

#[rstest::rstest]
#[case::smaller_pending(2, pending_status(5, 1), 4, false, Some((1, "beta.test")))]
#[case::drained(2, recovered_status(5, 0), 4, false, None)]
#[case::additional_losses(2, mixed_worker_status(), 8, true, Some((5, "gamma.test")))]
#[case::higher_peak(6, mixed_worker_status(), 10, true, Some((5, "gamma.test")))]
#[tokio::test]
async fn a_delayed_recovery_cannot_retire_a_balance_from_a_later_poll(
    #[case] middle: u64,
    #[case] latest: Value,
    #[case] expected: u64,
    #[case] truncated: bool,
    #[case] final_failure: Option<(u64, &str)>,
) {
    let env = TestEnv::new();
    let mut crawl = pending_crawl();
    crawl.forwarding_settlements.clear();
    crawl.incomplete_forwards.clear();
    let earlier = vec![
        pending_status(2, 4),
        pending_status(4, middle),
        latest.clone(),
    ];
    let first =
        report_across_recovery(&env, crawl.clone(), earlier, json!({"pending":1}), vec![]).await;
    let reopened = report_after_reopen(&env, &crawl).await;
    let stale = report_with_final_status(&env, recovered_status(3, 0)).await;
    assert_pending_report(&first, expected);
    assert_pending_report(&reopened, expected);
    assert_pending_report(&stale, expected);
    assert_eq!(
        reopened["result"]["error"]["details"]["domains_truncated"] == true,
        truncated
    );

    let confirmed = report_with_final_status(&env, latest).await;
    let durable = report_after_reopen(&env, &crawl).await;
    if let Some((count, domain)) = final_failure {
        let details = &confirmed["result"]["error"]["details"];
        assert_eq!(details["undelivered_count"], count, "{confirmed}");
        assert_eq!(details["domains"], json!([domain]));
        assert_ne!(details["undelivered_count_unknown"], true);
        assert_ne!(details["domains_truncated"], true);
        assert_eq!(durable["result"]["error"]["details"], *details);
    } else {
        assert_eq!(
            confirmed["result"]["completeness"], "complete",
            "{confirmed}"
        );
        assert_eq!(durable["result"]["completeness"], "complete", "{durable}");
    }
}

#[tokio::test]
async fn only_a_matching_notice_can_reduce_an_interim_peak_after_disconnect() {
    let env = TestEnv::new();
    let mut crawl = pending_crawl();
    add_second_member(&mut crawl);
    let status = waiting_for_final_status(
        vec![pending_status(4, 7), pending_status(5, 2)],
        Err(CallError::protocol(
            ProtocolFailure::InternalError,
            "offline",
        )),
    );
    let first = report_from_store(&env, &crawl, status, None).await;
    assert_pending_report(&first, 7);
    deliver_worker_notice(&env, recovered_status(3, 0)).await;
    assert_pending_report(&report_after_reopen(&env, &crawl).await, 7);
    assert_pending_report(
        &report_with_final_status(&env, pending_status(4, 7)).await,
        7,
    );
    deliver_worker_notice(&env, pending_status(5, 2)).await;
    assert_pending_report(&report_after_reopen(&env, &crawl).await, 2);
}

#[rstest::rstest]
#[case::first_write_refused(true, vec![pending_status(4, 7), pending_status(5, 2)], json!({"pending":0}))]
#[case::last_write_refused(false, vec![pending_status(4, 7)], pending_status(5, 2))]
#[tokio::test]
async fn a_refused_write_cannot_hide_a_pending_peak_or_confirm_a_reduction(
    #[case] refuse_first: bool,
    #[case] earlier: Vec<Value>,
    #[case] last: Value,
) {
    let env = TestEnv::new();
    let mut crawl = pending_crawl();
    let replies = add_waiting_member(&mut crawl, earlier, last);
    save_crawl(&env, &crawl).await;
    let path = env.home().join("0.1").join(crate::store::STORE.file());
    let db = Connection::open(&path).unwrap();
    if refuse_first {
        db.execute_batch(REFUSE_REPORT).unwrap();
    }
    let peer = forwarding_peer(move || {
        let reply = replies()?;
        if reply["settlement"]["revision"] == 5 {
            let change = if refuse_first {
                "DROP TRIGGER refuse_report"
            } else {
                REFUSE_REPORT
            };
            Connection::open(&path)
                .unwrap()
                .execute_batch(change)
                .unwrap();
        }
        Ok(reply)
    });
    let report =
        query_forwarding_report(&env, &CrawlRuntime::default(), peer, "pending", None).await;
    db.execute_batch("DROP TRIGGER IF EXISTS refuse_report")
        .unwrap();
    let reopened = report_after_reopen(&env, &crawl).await;
    assert_pending_report(&report, 7);
    assert_pending_report(&reopened, 7);
    let recovered = report_with_final_status(&env, recovered_status(6, 0)).await;
    assert_eq!(
        recovered["result"]["completeness"], "complete",
        "{recovered}"
    );
    let durable = report_after_reopen(&env, &crawl).await;
    assert_eq!(durable["result"]["completeness"], "complete", "{durable}");
}

#[tokio::test]
async fn repeated_write_failures_cannot_revive_links_settled_before_the_poll() {
    let env = TestEnv::new();
    let mut crawl = pending_crawl();
    crawl.incomplete_forwards.clear();
    crawl.forwarding_settlements[0] =
        serde_json::from_value(recovered_status(3, 0)["settlement"].clone()).unwrap();
    let mut stale = pending_status(2, 7);
    stale["refused"] = refusal_status(1, 0)["incomplete"].clone();
    let replies = add_waiting_member(
        &mut crawl,
        vec![stale, permanent_losses()],
        recovered_status(1, 0),
    );
    save_crawl(&env, &crawl).await;
    let path = env.home().join("0.1").join(crate::store::STORE.file());
    Connection::open(&path)
        .unwrap()
        .execute_batch(REFUSE_REPORT)
        .unwrap();
    let peer = forwarding_peer(move || {
        let reply = replies()?;
        if reply["settlement"]["revision"] == 1 {
            Connection::open(&path)
                .unwrap()
                .execute_batch("DROP TRIGGER refuse_report")
                .unwrap();
        }
        Ok(reply)
    });
    let report =
        query_forwarding_report(&env, &CrawlRuntime::default(), peer, "pending", None).await;
    let reopened = report_after_reopen(&env, &crawl).await;
    // One closed-router refusal and four later permanent losses.
    assert_pending_report(&report, 5);
    assert_pending_report(&reopened, 5);
}

#[rstest::rstest]
#[case::stale(3, 4)]
#[case::contradictory(4, 4)]
#[case::newer(5, 0)]
#[tokio::test]
async fn delayed_recovery_notices_respect_the_last_observed_failure(
    #[case] revision: u64,
    #[case] remaining: u64,
) {
    let env = TestEnv::new();
    let mut crawl = pending_crawl();
    add_second_member(&mut crawl);
    let status = waiting_for_final_status(
        vec![pending_status(4, 1)],
        Err(CallError::protocol(
            ProtocolFailure::InternalError,
            "offline",
        )),
    );
    let first = report_from_store(&env, &crawl, status, None).await;
    assert_pending_report(&first, 4);
    deliver_worker_notice(&env, recovered_status(revision, 0)).await;
    let reopened = report_after_reopen(&env, &crawl).await;
    if remaining == 0 {
        assert_eq!(reopened["result"]["completeness"], "complete", "{reopened}");
    } else {
        assert_pending_report(&reopened, remaining);
    }
}

#[tokio::test]
async fn larger_pending_balance_keeps_uncertainty_until_confirmed() {
    let env = TestEnv::new();
    let mut crawl = pending_crawl();
    crawl.forwarding_settlements[0].count_unknown = true;
    let status = add_waiting_member(&mut crawl, vec![pending_status(4, 7)], json!({"pending":0}));
    let first = report_from_store(&env, &crawl, status, None).await;
    let reopened = report_after_reopen(&env, &crawl).await;
    let details = &first["result"]["error"]["details"];
    assert_eq!(details["undelivered_count"], 7, "{first}");
    assert_eq!(details["undelivered_count_unknown"], true);
    assert_eq!(reopened["result"]["error"]["details"], *details);
    let confirmed = report_with_final_status(&env, pending_status(4, 7)).await;
    assert_pending_report(&confirmed, 7);
}

#[tokio::test]
async fn deferred_recovery_waits_for_matching_confirmation() {
    let env = TestEnv::new();
    let mut crawl = pending_crawl();
    let status = add_waiting_member(
        &mut crawl,
        vec![recovered_status(4, 0)],
        json!({"pending":0}),
    );
    let first = report_from_store(&env, &crawl, status, None).await;
    let stale = report_with_final_status(&env, recovered_status(3, 0)).await;
    assert_pending_report(&first, 4);
    assert_pending_report(&stale, 4);
    let confirmed = report_with_final_status(&env, recovered_status(4, 0)).await;
    assert_eq!(
        confirmed["result"]["completeness"], "complete",
        "{confirmed}"
    );
}

#[tokio::test]
async fn a_restored_source_reports_refusals_without_confirming_a_deferred_balance() {
    let env = TestEnv::new();
    let mut crawl = pending_crawl();
    let mut interim = pending_status(4, 1);
    interim["refused"] = refusal_status(2, 0)["incomplete"].clone();
    let status = add_waiting_member(&mut crawl, vec![interim], json!({"pending":0}));
    let first = report_from_store(&env, &crawl, status, None).await;
    assert_pending_report(&first, 6);

    let (owner, store) = inline_store_at(env.home().join("0.1").join(crate::store::STORE.file()));
    let source = Arc::new(State::new(CrawlRuntime::default()));
    source.bind_store(store);
    let reply = super::handoff::ForwardStatusHandler(source)
        .handle(
            super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
            json!({"run_id":"pending-p0"}),
        )
        .await
        .unwrap();
    owner.stop().await;
    assert_eq!(reply["incomplete"]["reason"], "forwarder_closed", "{reply}");
    assert_eq!(reply["incomplete"]["undelivered_count"], 2);
    assert!(reply.get("settlement").is_none());
}

#[tokio::test]
async fn registration_cannot_supply_a_deferred_forwarding_outcome() {
    let env = TestEnv::new();
    let (owner, store) = inline_store(&env);
    let state = Arc::new(State::new(CrawlRuntime::default()));
    state.bind_store(store);
    let mut payload = json!(pending_crawl());
    payload["forwarding_settlements"][0]["deferred"] = json!("Recovered");
    let reply = super::RegisterHandler(state)
        .handle(
            super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
            payload,
        )
        .await;
    owner.stop().await;
    assert_eq!(
        reply.unwrap_err().code(),
        ProtocolFailure::InvalidParams.name()
    );
}

#[rstest::rstest]
#[case::room_for_all(128, json!(["alpha.test", "beta.test", "gamma.test"]))]
#[case::room_for_two(27, json!(["beta.test", "gamma.test"]))]
#[tokio::test]
async fn retained_loss_domains_promote_overlaps_and_keep_new_names_in_source_order(
    #[case] bytes: u64,
    #[case] expected: Value,
) {
    let env = TestEnv::new();
    let mut crawl = pending_crawl();
    crawl.report_domain_bytes = Some(bytes);
    let mut lost = permanent_losses();
    lost["incomplete"]["domains"] = json!(["gamma.test", "beta.test", "alpha.test", "gamma.test"]);
    lost["settlement"]["lost_domains"] = json!([true, true, true, true]);
    let status = add_waiting_member(&mut crawl, vec![lost], json!({"pending":0}));
    let first = report_from_store(&env, &crawl, status, None).await;
    let reopened = report_after_reopen(&env, &crawl).await;
    let details = &first["result"]["error"]["details"];
    assert_eq!(details["undelivered_count"], 8, "{first}");
    assert_eq!(details["domains"], expected);
    assert_eq!(reopened["result"]["error"]["details"], *details);
}

#[rstest::rstest]
#[case::interim_only(None, false, 4)]
#[case::refused_commit(Some(4), true, 4)]
#[case::committed(Some(4), false, 1)]
#[case::stale_final(Some(3), false, 4)]
#[tokio::test]
async fn a_partial_drain_reduces_the_report_only_after_final_confirmation_and_commit(
    #[case] final_revision: Option<u64>,
    #[case] refuse_commit: bool,
    #[case] remaining: u64,
) {
    let env = TestEnv::new();
    let mut crawl = pending_crawl();
    // Three of the four links are pending. One can never be recovered.
    let worker = &mut crawl.forwarding_settlements[0];
    worker
        .lost
        .insert(crate::store::ForwardingIncompleteReason::Cancelled, 1);
    worker.lost_domains = vec![true];
    let mut drained = json!({
        "pending":0, "settlement":worker, "incomplete":crawl.incomplete_forwards[0]
    });
    drained["settlement"]["revision"] = json!(4);
    drained["incomplete"]["undelivered_count"] = json!(1);
    let last = if let Some(revision) = final_revision {
        let mut last = drained.clone();
        last["settlement"]["revision"] = json!(revision);
        last
    } else {
        json!({"pending":0})
    };
    let status = add_waiting_member(&mut crawl, vec![drained], last);
    let (owner, store) = inline_store_at(env.home().join("0.1").join(crate::store::STORE.file()));
    crate::store::save_record(&store, crawl.clone())
        .await
        .unwrap();
    if refuse_commit {
        refuse_forwarding_commit(&store).await;
    }
    owner.stop().await;

    let reply = query_forwarding_report(
        &env,
        &CrawlRuntime::default(),
        forwarding_peer(status),
        crawl.crawl_id.as_str(),
        None,
    )
    .await;
    let reopened = report_after_reopen(&env, &crawl).await;
    assert_eq!(
        reply["result"]["error"]["details"]["undelivered_count"], remaining,
        "{reply}"
    );
    assert_eq!(
        reopened["result"]["error"]["details"]["undelivered_count"], remaining,
        "{reopened}"
    );
}

#[rstest::rstest]
#[case::refusals_then_empty(refusal_status(5, 0), json!({"pending":0}), Some(5))]
#[case::pending_with_refusals(refusal_status(5, 1), refusal_status(2, 0), Some(5))]
#[case::permanent_loss_then_empty(failed_worker_status(true), json!({"pending":0}), Some(4))]
#[case::permanent_loss_then_contradiction(
    failed_worker_status(true),
    recovered_status(3, 0),
    Some(4)
)]
#[case::outbox_then_stale(failed_worker_status(false), recovered_status(1, 0), Some(4))]
#[case::outbox_then_drain(failed_worker_status(false), recovered_status(3, 0), None)]
#[case::unclassified_then_empty(
    json!({"pending":0, "incomplete":pending_crawl().incomplete_forwards[0]}),
    json!({"pending":0}),
    Some(4)
)]
#[tokio::test]
async fn waiting_for_another_member_retains_losses_until_a_confirmed_drain(
    #[case] first: Value,
    #[case] last: Value,
    #[case] remaining: Option<u64>,
) {
    let env = TestEnv::new();
    let mut crawl = registered_crawl(&State::new(CrawlRuntime::default()), "pending");
    crawl.report_domain_bytes = Some(0);
    let status = add_waiting_member(&mut crawl, vec![first], last);
    let reply = report_from_store(&env, &crawl, status, None).await;
    let result = &reply["result"];
    if let Some(count) = remaining {
        assert_eq!(
            result["error"]["details"]["undelivered_count"], count,
            "{reply}"
        );
        assert!(!result.to_string().contains("beta.test"));
        assert_eq!(result["error"]["details"]["domains_truncated"], true);
        let reopened = report_after_reopen(&env, &crawl).await;
        assert_eq!(
            reopened["result"]["error"]["details"]["undelivered_count"], count,
            "{reopened}"
        );
    } else {
        assert_eq!(result["completeness"], "complete", "{reply}");
        let path = env.home().join("0.1").join(crate::store::STORE.file());
        let (reader, reopened) = inline_store_at(path);
        let saved = crate::store::load_record(&reopened, &crawl.crawl_id)
            .await
            .unwrap()
            .unwrap();
        reader.stop().await;
        assert_eq!(saved.forwarding_settlements[0].revision, 3);
        assert!(saved.forwarding_settlements[0].recovered);
    }
}

#[tokio::test]
async fn interim_losses_survive_without_accepting_a_smaller_pending_balance() {
    let env = TestEnv::new();
    let mut crawl = pending_crawl();
    let mut lost = failed_worker_status(true);
    lost["settlement"]["revision"] = json!(3);
    let status = add_waiting_member(
        &mut crawl,
        vec![failed_worker_status(false), lost.clone()],
        json!({"pending":0}),
    );
    let reply = report_from_store(&env, &crawl, status, None).await;
    assert_eq!(
        reply["result"]["error"]["details"]["undelivered_count"], 8,
        "{reply}"
    );
    let reopened = report_after_reopen(&env, &crawl).await;
    assert_eq!(
        reopened["result"]["error"]["details"]["undelivered_count"], 8,
        "{reopened}"
    );
    let confirmed = waiting_replies(vec![lost.clone()], lost);
    let reply = query_forwarding_report(
        &env,
        &CrawlRuntime::default(),
        forwarding_peer(confirmed),
        crawl.crawl_id.as_str(),
        None,
    )
    .await;
    assert_eq!(
        reply["result"]["error"]["details"]["undelivered_count"], 4,
        "{reply}"
    );
}

#[tokio::test]
async fn pending_then_stale_observations_cannot_certify_recovery() {
    let env = TestEnv::new();
    let replies = Mutex::new(
        [
            json!({"pending":0}),
            recovered_status(3, 1),
            recovered_status(1, 0),
        ]
        .into_iter(),
    );
    let reply = report_from_store(
        &env,
        &pending_crawl(),
        move || Ok(replies.lock().next().unwrap()),
        None,
    )
    .await;
    assert_eq!(
        reply["result"]["error"]["details"]["undelivered_count"], 4,
        "{reply}"
    );
}

#[rstest::rstest]
#[case::narrowing(Some((0,Err("internal_error"))))]
#[case::recovery(None)]
#[tokio::test]
async fn refused_lead_commit_cannot_publish_recovery_or_leak_names(
    #[case] resume: Option<(u64, Result<(), &'static str>)>,
) {
    let env = TestEnv::new();
    let path = env.home().join("0.1").join(crate::store::STORE.file());
    let (owner, store) = inline_store_at(path.clone());
    let crawl = pending_crawl();
    crate::store::save_record(&store, crawl.clone())
        .await
        .unwrap();
    refuse_forwarding_commit(&store).await;
    owner.stop().await;
    let peer = forwarding_peer(move || {
        if resume.is_some() {
            return Err(CallError::protocol(
                ProtocolFailure::InternalError,
                "offline",
            ));
        }
        Ok(recovered_status(3, 0))
    });
    let reply =
        query_forwarding_report(&env, &CrawlRuntime::default(), peer, "pending", resume).await;
    assert_eq!(
        reply["result"]["error"]["details"]["undelivered_count"], 4,
        "{reply}"
    );
    if resume.is_some() {
        assert!(!reply.to_string().contains("beta.test"));
        assert_eq!(
            reply["result"]["error"]["details"]["domains_truncated"],
            true
        );
    }
    let (reader, reopened) = inline_store_at(path);
    assert_eq!(
        crate::store::load_record(&reopened, &crawl.crawl_id)
            .await
            .unwrap(),
        Some(crawl)
    );
    reader.stop().await;
}

#[rstest::rstest]
#[case::malformed(Some(json!({"pending":"none"})))]
#[case::unreachable(None)]
#[case::unrelated_settlement(Some(json!({"pending":0,"settlement":{
    "source_run_id":"other","source_partition":0,"revision":42,"recovered":true
}})))]
#[case::missing_failure(Some(json!({"pending":0,"settlement":{
    "source_run_id":"offline-p0","source_partition":0,"revision":42,"recovered":false
}})))]
#[tokio::test]
async fn unavailable_forwarding_status_cannot_certify_complete_coverage(
    #[case] status: Option<Value>,
) {
    let env = TestEnv::new();
    let crawl = registered_crawl(&State::new(CrawlRuntime::default()), "offline");
    let reply = report_from_store(
        &env,
        &crawl,
        move || {
            status
                .clone()
                .ok_or_else(|| CallError::protocol(ProtocolFailure::InternalError, "offline"))
        },
        None,
    )
    .await;
    assert_eq!(reply["result"]["completeness"], "unverified", "{reply}");
    assert!(reply["result"]["error"].is_null());
}

#[rstest::rstest]
#[case::earlier_peer(Some(ProtocolFailure::MethodNotFound))]
#[case::offline(Some(ProtocolFailure::InternalError))]
#[case::no_recovery(None)]
#[tokio::test]
async fn a_missing_recovery_cannot_retire_a_committed_failure(
    #[case] error: Option<ProtocolFailure>,
) {
    let env = TestEnv::new();
    let mut crawl = registered_crawl(&State::new(CrawlRuntime::default()), "offline");
    crawl.report_domain_bytes = Some(0);
    crawl.incomplete_forwards.push(
        serde_json::from_value(json!({
            "code":"partition_forward_incomplete", "source_partition":0,
            "source_run_id":crawl.map.slots[0].run_id, "reason":"cancelled",
            "undelivered_count":4, "domains":["beta.test"], "message":"cannot deliver beta.test"
        }))
        .unwrap(),
    );
    let reply = report_from_store(
        &env,
        &crawl,
        move || {
            if let Some(error) = error {
                return Err(CallError::protocol(error, "unavailable"));
            }
            Ok(json!({"pending":0}))
        },
        None,
    )
    .await;
    let result = &reply["result"];
    assert_eq!(result["completeness"], "incomplete", "{reply}");
    assert_eq!(result["error"]["details"]["undelivered_count"], 4);
    assert!(!result.to_string().contains("beta.test"));
}

#[rstest::rstest]
#[case::resume_enables_names(0, 64, &["beta.test"])]
#[case::resume_disables_names(64, 0, &[])]
#[tokio::test]
async fn resumed_report_uses_the_new_budget_in_the_lead_and_after_reopen(
    #[case] original: u64,
    #[case] bytes: u64,
    #[case] domains: &[&str],
) {
    let env = TestEnv::new();
    let mut crawl = registered_crawl(&State::new(CrawlRuntime::default()), "new-budget");
    crawl.report_domain_bytes = Some(original);
    let mut failure = json!({
        "code":"partition_forward_incomplete", "source_partition":0,
        "source_run_id":crawl.map.slots[0].run_id, "reason":"forwarder_closed",
        "undelivered_count":1, "domains":["beta.test"], "message":"refused"
    });
    if original > 0 {
        crawl
            .incomplete_forwards
            .push(serde_json::from_value(failure.clone()).unwrap());
    }
    failure["undelivered_count"] = json!(2);
    let reply = report_from_store(
        &env,
        &crawl,
        move || {
            Ok(json!({
                "pending":0, "incomplete":failure
            }))
        },
        Some(bytes),
    )
    .await;
    let details = &reply["result"]["error"]["details"];
    assert_eq!(details["undelivered_count"], 2, "{reply}");
    assert_eq!(details["domains"], json!(domains));
    let (owner, store) = inline_store_at(env.home().join("0.1").join(crate::store::STORE.file()));
    let reopened = crate::store::load_record(&store, &crawl.crawl_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reopened.report_domain_bytes, Some(bytes));
    if bytes == 0 {
        assert_eq!(
            reopened.incomplete_forwards[0].domains,
            Vec::<String>::new()
        );
        assert!(reopened.incomplete_forwards[0].domains_truncated);
    }
    owner.stop().await;
}

#[rstest::rstest]
#[case::forwarding_only(false, 26, &["beta.test", "gamma.test"])]
#[case::another_error(true, 13, &["beta.test"])]
#[case::disabled(false, 0, &[])]
#[tokio::test]
async fn run_report_combines_refusals_and_pending_links_after_restart(
    #[case] failed: bool,
    #[case] bytes: u64,
    #[case] keys: &[&str],
) {
    use goodfetch_protocol::foxhound::crawl::PARTITION_FORWARD_INCOMPLETE;

    let reply = report_after_forwarding_restart(failed, bytes).await;
    let result = &reply["result"];
    assert_eq!(result["completeness"], "incomplete", "{reply}");
    let error = &result["error"];
    let details = if failed {
        assert_eq!(error["code"], "handler_failed");
        assert_eq!(error["details"]["label"], "product");
        &error["details"]["partition_forward_incomplete"]
    } else {
        assert_eq!(error["code"], PARTITION_FORWARD_INCOMPLETE.name);
        &error["details"]
    };
    assert_eq!(details["undelivered_count"], 9);
    assert_eq!(details["domains"], json!(keys));
    assert_eq!(details["domains_truncated"], true);
    assert!(details.get("source_partition").is_none());
    let causes = details["causes"].as_array().unwrap();
    assert_eq!(causes.len(), 3);
    assert!(
        causes
            .iter()
            .any(|cause| cause["source_run_id"] == "mixed-p0"
                && cause["reason"] == "cancelled"
                && cause["undelivered_count"] == 2)
    );
    assert!(causes.iter().all(|cause| cause.get("domains").is_none()));
}

#[tokio::test]
async fn full_registration_supplies_the_report_budget_after_an_early_map_and_restart() {
    let env = TestEnv::new();
    let (owner, store) = inline_store(&env);
    let state = Arc::new(State::new(CrawlRuntime::default()));
    state.bind_store(store.clone());
    let early = registered_crawl(&state, "early-map");
    let mut registration = serde_json::to_value(&early).unwrap();
    registration["report_domain_bytes"] = json!(17);
    state
        .commit_registration(serde_json::from_value(registration).unwrap(), None, false)
        .await
        .unwrap();
    let restarted = Arc::new(State::new(CrawlRuntime::default()));
    restarted.bind_store(store);
    restarted.hydrate().await.unwrap();
    let loaded = restarted.get_known(&early.crawl_id).unwrap();
    assert_eq!(super::report_domain_bytes_for_record(&loaded), 17);
    owner.stop().await;
}

#[tokio::test]
async fn repeated_domains_across_sources_share_the_persisted_budget() {
    use goodfetch_protocol::foxhound::crawl::PARTITION_FORWARD_INCOMPLETE;

    use crate::store::{ForwardingIncompleteReason, ForwardingIncompleteRecord, load_record};

    let env = TestEnv::new();
    let (owner, store) = inline_store(&env);
    let state = Arc::new(State::new(CrawlRuntime::default()));
    state.bind_store(store.clone());
    let mut crawl = registered_crawl(&State::new(CrawlRuntime::default()), "copies");
    crawl.report_domain_bytes = Some(13);
    let id = crawl.crawl_id.clone();
    let failure = |source| ForwardingIncompleteRecord {
        code: PARTITION_FORWARD_INCOMPLETE.name.to_owned(),
        message: "refused".to_owned(),
        source_partition: source,
        source_run_id: RunId::parse(&format!("part-{source}")).unwrap(),
        undelivered_count: 7,
        domains: vec!["beta.test".to_owned()],
        domains_truncated: false,
        reason: ForwardingIncompleteReason::ForwarderClosed,
    };
    // Earlier peers can register a crawl with all the names already present.
    crawl.incomplete_forwards.extend((0..2).map(failure));
    let cached = state.cache_record(crawl);
    assert!(cached.incomplete_forwards[1].domains_truncated);
    persist_record(&state, &id).await.unwrap();
    for source in 2..5 {
        report_failure(&state, &id, failure(source)).await.unwrap();
    }
    let snapshots = load_record(&store, &id)
        .await
        .unwrap()
        .unwrap()
        .incomplete_forwards;
    assert_eq!(snapshots.len(), 5);
    assert!(snapshots.iter().all(|s| s.undelivered_count == 7));
    assert_eq!(snapshots[0].domains, ["beta.test"]);
    assert!(!snapshots[0].domains_truncated);
    assert!(
        snapshots[1..]
            .iter()
            .all(|s| s.domains.is_empty() && s.domains_truncated)
    );
    owner.stop().await;
}

#[tokio::test]
async fn delayed_refusals_do_not_erase_a_later_total_or_prevent_recovery() {
    use goodfetch_protocol::foxhound::crawl::PARTITION_FORWARD_INCOMPLETE;

    use crate::store::{ForwardingIncompleteReason, ForwardingIncompleteRecord, load_record};

    let env = TestEnv::new();
    let (owner, store) = inline_store(&env);
    let lead = Arc::new(State::new(CrawlRuntime::default()));
    lead.bind_store(store.clone());
    let crawl = registered_crawl(&lead, "replay");
    let id = &crawl.crawl_id;
    persist_record(&lead, id).await.unwrap();
    let earlier = ForwardingIncompleteRecord {
        code: PARTITION_FORWARD_INCOMPLETE.name.to_owned(),
        source_partition: 0,
        source_run_id: crawl.map.slots[0].run_id.clone(),
        reason: ForwardingIncompleteReason::ForwarderClosed,
        undelivered_count: 5,
        domains: vec!["beta.test".to_owned()],
        domains_truncated: false,
        message: "refused 5".to_owned(),
    };
    let total = ForwardingIncompleteRecord {
        undelivered_count: 8,
        domains: vec!["beta.test".to_owned(), "gamma.test".to_owned()],
        domains_truncated: true,
        message: "refused 8".to_owned(),
        ..earlier.clone()
    };
    let other = ForwardingIncompleteRecord {
        source_run_id: RunId::parse("other-run").unwrap(),
        ..earlier.clone()
    };
    let pending = ForwardingIncompleteRecord {
        reason: ForwardingIncompleteReason::Cancelled,
        message: "pending".to_owned(),
        ..earlier.clone()
    };
    let interrupted = ForwardingIncompleteRecord {
        reason: ForwardingIncompleteReason::NoLiveOwner,
        ..pending.clone()
    };
    let recovered = ForwardingIncompleteRecord {
        undelivered_count: 1,
        ..pending.clone()
    };
    report_failure(&lead, id, total.clone()).await.unwrap();
    report_failure(&lead, id, interrupted).await.unwrap();
    report_failure(&lead, id, pending).await.unwrap();
    report_failure(&lead, id, other.clone()).await.unwrap();
    report_failure(&lead, id, total.clone()).await.unwrap();
    report_failure(&lead, id, recovered.clone()).await.unwrap();
    report_failure(&lead, id, earlier).await.unwrap();
    let mut delayed = total.clone();
    delayed.domains_truncated = false;
    report_failure(&lead, id, delayed).await.unwrap();

    let committed = load_record(&store, id).await.unwrap().unwrap();
    assert_eq!(committed.incomplete_forwards, [total, recovered, other]);
    assert_eq!(lead.get_known(id), Some(committed));
    owner.stop().await;
}

#[tokio::test]
async fn stale_forwarders_preserve_other_reports_and_cannot_recreate_a_removed_crawl() {
    use goodfetch_protocol::foxhound::crawl::PARTITION_FORWARD_INCOMPLETE;

    use crate::store::{ForwardingIncompleteReason, ForwardingIncompleteRecord, load_record};

    let env = TestEnv::new();
    let (owner, store) = inline_store(&env);
    let lead = Arc::new(State::new(CrawlRuntime::default()));
    lead.bind_store(store.clone());
    let record = registered_crawl(&lead, "overlap");
    let id = &record.crawl_id;
    persist_record(&lead, id).await.unwrap();
    let other = Arc::new(State::new(CrawlRuntime::default()));
    other.bind_store(store.clone());
    other.hydrate().await.unwrap();
    let failure = |reason: ForwardingIncompleteReason| ForwardingIncompleteRecord {
        code: PARTITION_FORWARD_INCOMPLETE.name.to_owned(),
        message: reason.as_str().to_owned(),
        source_partition: 0,
        source_run_id: record.map.slots[0].run_id.clone(),
        undelivered_count: 1,
        domains: vec!["beta.test".to_owned()],
        domains_truncated: false,
        reason,
    };
    let first = failure(ForwardingIncompleteReason::NoLiveOwner);
    let second = failure(ForwardingIncompleteReason::ForwarderClosed);
    report_failure(&lead, id, first.clone()).await.unwrap();
    report_failure(&other, id, second.clone()).await.unwrap();
    let committed = load_record(&store, id).await.unwrap().unwrap();
    let cached = other.get_known(id).unwrap();
    assert!(lead.unregister(id, None).await.unwrap().deleted());
    let late = report_failure(&other, id, second.clone()).await;
    let after = load_record(&store, id).await.unwrap();
    owner.stop().await;

    assert_eq!(committed.incomplete_forwards, [first, second]);
    assert_eq!(cached, committed);
    assert_eq!(
        late.unwrap_err().code(),
        ProtocolFailure::InvalidParams.name()
    );
    assert_eq!(after, None);
}

/// A queued write picks up the newest fields when its turn arrives, and
/// a stale registry in another instance cannot overwrite a newer epoch.
#[tokio::test]
async fn persist_record_async_never_clobbers_newer_epoch_on_disk() {
    let env = TestEnv::new();
    let (owner, store) = inline_store(&env);
    let state = State::new(CrawlRuntime::default());
    state.bind_store(store.clone());

    let crawl_id = RunId::parse("h3-epoch-crawl").unwrap();
    let slot = |partition, member: &str, suffix: &str| PartitionSlot {
        partition,
        member: member.to_owned(),
        run_id: RunId::parse(&format!("h3-epoch-{suffix}")).unwrap(),
        peer_address: format!("{member}:9671"),
    };
    let slot_0 = slot(0, "lead", "p0");
    let slot_1 = slot(1, "worker-a", "p1");
    let slot_2 = slot(2, "worker-b", "p2");

    let record_e3 = PartitionedCrawlRecord {
        crawl_id: crawl_id.clone(),
        map: PartitionMap::new(3, vec![slot_0.clone(), slot_1.clone()]),
        created_at: 1,
        start_token: None,
        domain_keys: BTreeMap::new(),
        report_domain_bytes: None,
        start_params: None,
        known_domains: BTreeSet::from(["alpha.test".to_owned()]),
        departed: Vec::new(),
        incomplete_forwards: Vec::new(),
        forwarding_settlements: Vec::new(),
        report_budget_revision: 0,
    };
    state.cache_record(record_e3.clone());

    // Poll up to enqueueing without letting the inline writer take its turn.
    let mut queued = std::pin::pin!(persist_record(&state, &crawl_id));
    tokio::select! {
        biased;
        result = &mut queued => panic!("write ran before yielding: {result:?}"),
        () = std::future::ready(()) => {}
    }

    let mut map_e4 = PartitionMap::new(4, vec![slot_0, slot_1, slot_2.clone()]);
    map_e4
        .domain_overrides
        .insert("adopted.test".to_owned(), slot_2.partition);
    let record_e4 = PartitionedCrawlRecord {
        crawl_id: crawl_id.clone(),
        map: map_e4,
        created_at: 1,
        start_token: None,
        domain_keys: BTreeMap::new(),
        report_domain_bytes: None,
        start_params: None,
        known_domains: BTreeSet::from(["alpha.test".to_owned(), "adopted.test".to_owned()]),
        departed: vec![ArchivedPartition {
            partition: 9,
            member: "worker-old".to_owned(),
            run_id: RunId::parse("h3-epoch-p9").unwrap(),
            report: None,
            usage: goodfetch_protocol::run::RunUsage::default(),
            datasets: Vec::new(),
            records: BTreeMap::new(),
        }],
        incomplete_forwards: Vec::new(),
        forwarding_settlements: Vec::new(),
        report_budget_revision: 0,
    };
    state.cache_record(record_e4.clone());
    queued.await.unwrap();
    let persisted = crate::store::load_record(&store, &crawl_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(persisted, record_e4);
    assert!(persisted.map.slot(slot_2.partition).is_some());
    assert_eq!(persisted.departed.len(), 1);

    let fresh_state = State::new(CrawlRuntime::default());
    fresh_state.bind_store(store.clone());
    fresh_state.cache_record(record_e3);
    persist_record(&fresh_state, &crawl_id).await.unwrap();
    assert_eq!(
        crate::store::load_record(&store, &crawl_id).await.unwrap(),
        Some(record_e4),
        "SQLite BEGIN IMMEDIATE epoch guard must refuse regressing persisted epoch 4 to 3"
    );
    owner.stop().await;
}

/// Regression for MEDIUM #4 (edge 4): draining and committing a domain that was
/// marked `held_incoming` MUST also clear `invariants.held_incoming` so an
/// emptied Partition reaches `Lifecycle::Finished` instead of deadlocking in
/// `Lifecycle::Running`.
#[tokio::test]
async fn commit_drained_domain_clears_held_incoming_so_emptied_partition_finishes() {
    let crawl_id = RunId::parse("m4-held-crawl").unwrap();
    let source_run_id = RunId::parse("m4-held-p0").unwrap();
    let target_run_id = RunId::parse("m4-held-p1").unwrap();
    let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::ok("lead"));

    with_live_partition(
        LivePartitionSpec {
            seed: 44,
            crawl_id: crawl_id.clone(),
            partition: 0,
            member: "lead",
            run_id: source_run_id.clone(),
            map_epoch: 1,
            initial_seed_url: "https://moving.test/page-1",
            initial_held_domains: vec!["moving.test".to_owned()],
        },
        peer,
        move |mut session| async move {
            let raw = session
                .extension(PEER_DRAIN_DOMAINS)
                .handle(
                    session.peer_ctx("lead", LeadEpoch::new(1)),
                    serde_json::to_value(DrainDomainsRequest {
                        crawl_id,
                        source_run_id: source_run_id.clone(),
                        source_partition: 0,
                        map_epoch: 2,
                        moves: vec![drain_move(&source_run_id, &target_run_id)],
                        reconcile_withdrawn_target: false,
                    })
                    .unwrap(),
                )
                .await
                .unwrap();
            let resp: DrainDomainsResponse = serde_json::from_value(raw).unwrap();
            assert_eq!(resp.handed_off, vec!["moving.test".to_owned()]);

            let mut finished = false;
            for _ in 0..40_u32 {
                if !session.runtime.is_live(&source_run_id).await {
                    finished = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            if !finished {
                session.abort_run(&source_run_id).await;
            }
            assert!(
                finished,
                "emptied Partition stayed live because commit_drained_domain did not clear invariants.held_incoming"
            );
        },
    )
    .await;
}

/// Regression for MEDIUM #4 (edge 3): when `mark_draining_out_durable_if_live`
/// fails on a SQLite write error (nothing written to SQLite), rollback MUST
/// still clear in-memory `draining_out` and unfence `Admission` even if SQLite
/// `clear_draining_out_domains` also fails, so the surviving Partition resumes
/// crawling instead of deadlocking.
#[tokio::test]
async fn rollback_drained_domains_unfences_surviving_source_when_sqlite_write_fails() {
    let crawl_id = RunId::parse("m4-rollback-crawl").unwrap();
    let source_run_id = RunId::parse("m4-rollback-p0").unwrap();
    let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::ok("lead"));

    with_live_partition(
        LivePartitionSpec {
            seed: 45,
            crawl_id,
            partition: 0,
            member: "lead",
            run_id: source_run_id.clone(),
            map_epoch: 1,
            initial_seed_url: "https://stay.test/page-1",
            initial_held_domains: vec!["stay.test".to_owned()],
        },
        peer,
        move |mut session| async move {
            session
                .fence_and_admit(&source_run_id, "moving.test", "https://moving.test/page-1")
                .await;
            let _ = session
                .runtime
                .fence_and_drain_domains(&source_run_id, vec!["moving.test".to_owned()])
                .await
                .unwrap();
            {
                let db = Connection::open(&session.run_file).unwrap();
                db.execute_batch(
                    "DROP TABLE partition_domain_state; CREATE TABLE partition_domain_state (bad INT);",
                )
                .unwrap();
            }
            assert!(
                session
                    .runtime
                    .mark_draining_out_durable(&source_run_id, "moving.test".to_owned())
                    .await
                    .is_err()
            );
            assert!(
                session
                    .runtime
                    .rollback_drained_domains(&source_run_id, vec!["moving.test".to_owned()])
                    .await
                    .is_err()
            );

            let mut fetched = false;
            for _ in 0..40_u32 {
                if *session.moving_fetches.lock() > 0 {
                    fetched = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            session.abort_run(&source_run_id).await;
            assert!(
                fetched,
                "surviving source must unfence and resume fetching moving.test even when SQLite clear_draining_out_domains fails"
            );
        },
    )
    .await;
}

async fn poll_once_and_drop<F: Future>(future: F) {
    let mut future = std::pin::pin!(future);
    tokio::select! {
        biased;
        _ = &mut future => {}
        () = std::future::ready(()) => {}
    }
}

/// Regression for #5204: dropping `activate_domain`, `rollback_drained_domains`,
/// or `commit_drained_domain` futures after dispatch leaves the live Partition's
/// delivery actor and SQLite sentinels mutually consistent so unfenced domains
/// resume fetching and emptied Partitions finish cleanly.
#[tokio::test]
async fn dropped_fence_futures_keep_live_partition_delivery_and_completion_consistent() {
    let crawl_id = RunId::parse("b09-cancel-crawl").unwrap();
    let run_id = RunId::parse("b09-cancel-p0").unwrap();
    let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::ok("lead"));

    with_live_partition(
        LivePartitionSpec {
            seed: 5204,
            crawl_id: crawl_id.clone(),
            partition: 0,
            member: "lead",
            run_id: run_id.clone(),
            map_epoch: 1,
            initial_seed_url: "https://stay.test/page-1",
            initial_held_domains: vec!["stay.test".to_owned()],
        },
        Arc::clone(&peer),
        move |mut session| async move {
            // 1. Fence, drain, mark durable (dropped after first poll), then
            //    rollback (dropped after first poll): surviving Partition must
            //    lift both SQLite and actor fences and fetch moving.test.
            session
                .fence_and_admit(&run_id, "moving.test", "https://moving.test/page-1")
                .await;
            let _ = session
                .runtime
                .fence_and_drain_domains(&run_id, vec!["moving.test".to_owned()])
                .await
                .unwrap();
            poll_once_and_drop(
                session
                    .runtime
                    .mark_draining_out_durable(&run_id, "moving.test".to_owned()),
            )
            .await;
            let _ = session.runtime.seal_and_list_domains(&run_id).await.unwrap();
            let err = session
                .runtime
                .admit_forwarded(&run_id, vec![forwarded_seed("https://moving.test/fwd-1")])
                .await
                .expect_err("dropped mark_draining_out_durable must fence actor atomically");
            assert_eq!(err.code(), goodfetch_protocol::run::RUN_BUSY.name);

            poll_once_and_drop(
                session
                    .runtime
                    .rollback_drained_domains(&run_id, vec!["moving.test".to_owned()]),
            )
            .await;
            let fetched = session.wait_for_moving_fetch().await;
            assert!(
                fetched,
                "dropped rollback_drained_domains must still wake delivery to fetch moving.test"
            );

            // 2. Drop `commit_drained_domain` on the only remaining held domain
            //    (`stay.test`) after draining it: emptied Partition must finish.
            let _ = session
                .runtime
                .fence_and_drain_domains(&run_id, vec!["stay.test".to_owned()])
                .await
                .unwrap();
            session
                .runtime
                .mark_draining_out_durable(&run_id, "stay.test".to_owned())
                .await
                .unwrap();
            poll_once_and_drop(
                session
                    .runtime
                    .commit_drained_domain(&run_id, "stay.test".to_owned()),
            )
            .await;

            let finished = tokio::time::timeout(
                Duration::from_secs(5),
                send_rpc(
                    &mut session.writer,
                    &mut session.lines,
                    "report",
                    "run.report",
                    json!({ "run_id": run_id.as_str() }),
                ),
            )
            .await
            .is_ok();
            if !finished {
                session.abort_run(&run_id).await;
            }
            assert!(
                finished && !session.runtime.is_live(&run_id).await,
                "dropped commit_drained_domain must still wake delivery so emptied Partition finishes"
            );
        },
    )
    .await;
}

async fn list_domains_failure(state: Arc<State>) -> CallError {
    ListDomainsHandler(state)
        .handle(
            super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
            serde_json::to_value(ListDomainsRequest {
                crawl_id: RunId::parse("crawl-uninit").unwrap(),
                run_id: RunId::parse("crawl-uninit-p1").unwrap(),
            })
            .unwrap(),
        )
        .await
        .expect_err("a Worker that cannot read the Partition must not return empty domains")
}

#[tokio::test]
async fn list_domains_handler_fails_closed_before_host_handles_hydrated() {
    let err = list_domains_failure(Arc::new(State::new(CrawlRuntime::default()))).await;
    assert_eq!(err.code(), ProtocolFailure::InternalError.name());
    assert!(err.details().is_none());
    assert!(
        err.message().contains("unavailable"),
        "unexpected error message: {}",
        err.message()
    );
}

#[tokio::test]
async fn eager_post_wiring_binding_serves_peer_extensions_on_first_attempt_without_warmup() {
    use goodfetch_crawl::partition::DomainHandoffSnapshot;
    use goodfetch_protocol::home::RUNS;

    use crate::handoff::TransferredRefetchStop;

    let env = TestEnv::new();
    let per_major = env.home().join("0.1");
    let crawl_id = RunId::parse("eager-crawl").unwrap();
    let source_run_id = RunId::parse("eager-crawl-p0").unwrap();
    let target_run_id = RunId::parse("eager-crawl-p1").unwrap();
    let source_dir = per_major.join(RUNS).join(source_run_id.as_str());
    let target_dir = per_major.join(RUNS).join(target_run_id.as_str());
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::create_dir_all(&target_dir).unwrap();

    // Seed two real ended Partition run files on disk before the Engine boots.
    let init_ended_run_file = |path: &Path, domain: Option<&str>| {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE run (
                 id TEXT NOT NULL,
                 kind TEXT NOT NULL,
                 needs TEXT NOT NULL,
                 lifecycle TEXT NOT NULL,
                 epoch INTEGER NOT NULL
             );
             CREATE TABLE work_items (
                 id TEXT PRIMARY KEY,
                 url TEXT NOT NULL,
                 domain_key TEXT NOT NULL,
                 status TEXT NOT NULL,
                 request_json TEXT NOT NULL
             );
             CREATE TABLE visited (
                 identity TEXT NOT NULL PRIMARY KEY,
                 crawl_request TEXT NOT NULL,
                 last_seen_at INTEGER
             ) STRICT, WITHOUT ROWID;
             CREATE TABLE records (
                 dataset TEXT NOT NULL,
                 number INTEGER NOT NULL,
                 data TEXT NOT NULL,
                 work_item TEXT NOT NULL,
                 url TEXT NOT NULL,
                 committed_at INTEGER NOT NULL,
                 provenance TEXT NOT NULL,
                 PRIMARY KEY (dataset, number)
             );
             CREATE TABLE partition_domain_state (
                 domain_key TEXT NOT NULL,
                 area TEXT NOT NULL,
                 state_json TEXT NOT NULL,
                 PRIMARY KEY (domain_key, area)
             );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO run (id, kind, needs, lifecycle, epoch) VALUES ('r', 'crawl', 'foxhound', 'finished', 1)",
            [],
        )
        .unwrap();
        if let Some(domain) = domain {
            conn.execute(
                "INSERT INTO work_items (id, url, domain_key, status, request_json) VALUES ('w1', ?1, ?2, 'done', '{}')",
                rusqlite::params![format!("https://{domain}/1"), domain],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO visited (identity, crawl_request, last_seen_at) VALUES ('fp1', ?1, 1)",
                rusqlite::params![format!("handoff:{domain}")],
            )
            .unwrap();
        }
    };
    init_ended_run_file(&source_dir.join(RUN_FILE), Some("eager.test"));
    init_ended_run_file(&target_dir.join(RUN_FILE), None);

    let rpc_calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let rpc_calls_peer = Arc::clone(&rpc_calls);
    let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::new(
        "worker-a",
        |method, _| {
            if method == PEER_HANDOFF_DOMAIN {
                Ok(json!({ "accepted": true }))
            } else {
                Ok(json!({ "ok": true }))
            }
        },
        move |method, _| {
            rpc_calls_peer.lock().push(method.to_owned());
            Ok(Value::Null)
        },
    ));

    let runtime = CrawlRuntime::new(
        MemorySite::new(|_: &Url| Page::html("<html></html>")).tiers(),
        Sinks::new(),
    );
    let state = Arc::new(State::new(runtime.clone()));
    let (engine, dependencies) = super::tests::build_coordinator_test_engine(
        &env,
        &runtime,
        &state,
        Arc::clone(&peer),
        Clock::system(),
        88,
    );
    let (network, dialer) = transport::in_memory();

    let state_check = Arc::clone(&state);
    let crawl_check = crawl_id.clone();
    let source_check = source_run_id.clone();
    let target_check = target_run_id.clone();
    let driver = async move {
        // Open the raw in-memory transport pipe (ZERO bytes, ZERO `hello`,
        // ZERO Client RPCs) so `Engine::run_attached` runs startup wiring.
        let conn = dialer.connect().await;
        // Wait for Engine startup wiring (wire_group_handles + bind_group_hosts)
        // with ZERO Client RPCs.
        for _ in 0..100 {
            if state_check.hydrated.initialized() && state_check.handoff_handles().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            state_check.handoff_handles().is_some(),
            "GroupMembershipHook::bind_host must bind handles eagerly on Engine startup"
        );

        // 1. partition.list_domains succeeds on 1st attempt.
        let listed_raw = ListDomainsHandler(Arc::clone(&state_check))
            .handle(
                super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                serde_json::to_value(ListDomainsRequest {
                    crawl_id: crawl_check.clone(),
                    run_id: source_check.clone(),
                })
                .unwrap(),
            )
            .await
            .expect("partition.list_domains must succeed on 1st attempt");
        let listed: ListDomainsResponse = serde_json::from_value(listed_raw).unwrap();
        assert_eq!(listed.domains, vec!["eager.test".to_owned()]);

        // 2. partition.read_records succeeds on 1st attempt.
        let records_raw = ReadRecordsHandler(Arc::clone(&state_check))
            .handle(
                super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                serde_json::to_value(super::ReadRecordsRequest {
                    run_id: source_check.clone(),
                    dataset: "pages".to_owned(),
                    after: 0,
                    through: None,
                    wall: None,
                    limit: None,
                })
                .unwrap(),
            )
            .await
            .expect("partition.read_records must succeed on 1st attempt");
        let records: super::ReadRecordsResponse = serde_json::from_value(records_raw).unwrap();
        assert_eq!(records.records.len(), 0, "expected empty initial records");

        // 3. partition.drain_domains succeeds on 1st attempt.
        let drained_raw = DrainDomainsHandler(Arc::clone(&state_check))
            .handle(
                state_check.test_peer_context("lead", LeadEpoch::new(1)),
                serde_json::to_value(DrainDomainsRequest {
                    crawl_id: crawl_check.clone(),
                    source_run_id: source_check.clone(),
                    source_partition: 0,
                    map_epoch: 2,
                    moves: Vec::new(),
                    reconcile_withdrawn_target: false,
                })
                .unwrap(),
            )
            .await
            .expect("partition.drain_domains must succeed on 1st attempt");
        let drained: DrainDomainsResponse = serde_json::from_value(drained_raw).unwrap();
        assert_eq!(drained.handed_off, Vec::<String>::new());

        // 4. partition.handoff_domain (offline adopt with refetch_stops) succeeds on 1st attempt.
        let handoff_raw = HandoffDomainHandler(Arc::clone(&state_check))
            .handle(
                super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                serde_json::to_value(HandoffDomainRequest {
                    crawl_id: crawl_check,
                    from_member: "worker-b".to_owned(),
                    from_partition: 0,
                    to_member: "worker-a".to_owned(),
                    to_partition: 1,
                    to_run_id: target_check.clone(),
                    map_epoch: 2,
                    sender_run_epoch: 1,
                    snapshot: DomainHandoffSnapshot {
                        domain_key: "eager.test".to_owned(),
                        pending: Vec::new(),
                        seen_fingerprints: vec!["fp-eager".to_owned()],
                        domain_state: BTreeMap::new(),
                        useful_identities: Vec::new(),
                        scope_seeds: Vec::new(),
                    },
                    refetch_stops: vec![TransferredRefetchStop {
                        domain: "eager.test".to_owned(),
                        first_stopped_ms: 100,
                        last_run: target_check,
                        cause: "wall".to_owned(),
                        project_file: None,
                    }],
                    adopted: true,
                })
                .unwrap(),
            )
            .await
            .expect("partition.handoff_domain must succeed on 1st attempt");
        let handoff: HandoffDomainResponse = serde_json::from_value(handoff_raw).unwrap();
        assert!(handoff.acked, "expected acked handoff: {handoff:?}");

        // Dropping the transport connection shuts down the Engine with zero Client RPCs ever sent.
        drop((conn, dialer));
    };

    let (served, ()) = tokio::join!(
        engine.run_attached(Network::InMemory(network), dependencies),
        driver
    );
    served.unwrap();
    assert!(
        rpc_calls.lock().is_empty(),
        "expected zero run.progress warmup calls, got {:?}",
        *rpc_calls.lock()
    );
    assert!(
        state.peer().is_none() && state.handoff_handles().is_none(),
        "clear_runtime_handles must clear bound peer and runtime handles on Engine shutdown"
    );
}

#[tokio::test(start_paused = true)]
async fn explicit_partition_start_options_attaches_start_resume_for_interrupted_and_checkpoint() {
    with_state_admission_client(|mut client, state, map, _ctx| async move {
        let slot = &map.slots[0];
        let id = &slot.run_id;
        pause_after_first_request(&mut client, &map, "init").await;

        // 1. Interrupted Partition Run resumed via `crawl.start` (`start_prepared_partition`
        // -> `Started::Interrupted`): explicit `PartitionStartOptions::start_resume_attach`
        // carries ticket, domain_keys, durability, and run_folder without task-local state.
        client.prepare(slot, &map, "resume-interrupted").await;
        let mut interrupted_params = admission_params(id, "resume-interrupted");
        interrupted_params["settings"]["fetch"] = json!({ "tier": "http" });
        interrupted_params["settings"]["politeness"]["domain"]["delay"] = json!(10_000);
        interrupted_params["settings"]["crawl"] =
            json!({ "domain_keys": { "interrupted.test": "int-group" } });
        interrupted_params["settings"]["run_state"] = json!({ "durability": "fast" });
        let resumed = client.call("crawl.start", interrupted_params).await;
        assert_eq!(resumed["result"]["started_as"], "resumed", "{resumed}");
        let release_ok = client.release(id, "resume-interrupted").await;
        assert!(
            release_ok.is_ok(),
            "explicit start_resume_attach must propagate opening StartTicket on interrupted Run resume: {release_ok:?}"
        );
        let record = state.get_known(&RunId::parse("binding").unwrap()).unwrap();
        assert_eq!(
            state
                .domain_keys_for(&record, id, &serde_json::Map::new())
                .key("https://interrupted.test/page"),
            "int-group"
        );
        let durability = state
            .registry
            .read()
            .durability_policies
            .get(id)
            .copied()
            .unwrap();
        assert!(durability.persist_pending && !durability.sync_writes);

        // 2. Checkpoint-backed Partition start (`start_prepared_partition` ->
        // `start_from_checkpoint`): explicit `start_resume_attach` propagates ticket,
        // domain_keys, and durability through checkpoint resume too.
        let paused = client.call("run.pause", json!({ "run_id": id })).await;
        assert!(paused.get("result").is_some(), "run.pause failed: {paused}");
        let checkpoint = client.call("run.checkpoint", json!({ "run_id": id })).await;
        let checkpoint_path = checkpoint["result"]["location"]
            .as_str()
            .unwrap_or_else(|| panic!("run.checkpoint must return location: {checkpoint}"))
            .to_owned();

        client.prepare(slot, &map, "resume-checkpoint").await;
        let mut checkpoint_params = admission_params(id, "resume-checkpoint");
        checkpoint_params["checkpoint"] = json!(checkpoint_path);
        checkpoint_params["settings"]["fetch"] = json!({ "tier": "http" });
        checkpoint_params["settings"]["politeness"]["domain"]["delay"] = json!(10_000);
        checkpoint_params["settings"]["crawl"] =
            json!({ "domain_keys": { "checkpoint.test": "ckpt-group" } });
        checkpoint_params["settings"]["run_state"] = json!({ "durability": "off" });
        let from_ckpt = client.call("crawl.start", checkpoint_params).await;
        assert_eq!(from_ckpt["result"]["started_as"], "resumed", "{from_ckpt}");
        let ckpt_release = client.release(id, "resume-checkpoint").await;
        assert!(
            ckpt_release.is_ok(),
            "explicit start_resume_attach must propagate opening StartTicket on checkpoint start: {ckpt_release:?}"
        );
        let durability = state
            .registry
            .read()
            .durability_policies
            .get(id)
            .copied()
            .unwrap();
        assert!(!durability.persist_pending && !durability.sync_writes);

        // 3. Standalone `run.resume` must attach via standalone observer without
        // inheriting any opening StartTicket (even if a prior forwarder held one).
        let paused_again = client.call("run.pause", json!({ "run_id": id })).await;
        assert!(
            paused_again.get("result").is_some(),
            "second run.pause failed: {paused_again}"
        );
        let orphan_ticket = super::StartTicket {
            sender: "lead".to_owned(),
            epoch: LeadEpoch::new(1),
            token: "orphan-opening".to_owned(),
        };
        if let Some(prev) = state.registry.read().active_forwarders.get(id).cloned() {
            let clock = state.clock().unwrap();
            let orphan_gate = super::start_gate::PartitionStartGate::new(
                PreparedPartition {
                    crawl_id: RunId::parse("binding").unwrap(),
                    partition: 0,
                    run_id: id.clone(),
                    map: map.clone(),
                    initial_seeds: Vec::new(),
                    initial_held_domains: Vec::new(),
                },
                Some(orphan_ticket.clone()),
                clock.now() + super::PREPARED_TTL,
            );
            assert!(orphan_gate.take_prepared().is_some());
            let super::start_gate::AttachOutcome::Hold(waiter) =
                orphan_gate.attach_forwarder(clock.now()).unwrap()
            else {
                panic!("ticketed orphan gate must yield a waiter");
            };
            prev.set_start_waiter(waiter);
        }
        let standalone = client.call("run.resume", standalone_resume_params(id)).await;
        assert_eq!(standalone["result"]["started_as"], "resumed", "{standalone}");
        let active = state
            .registry
            .read()
            .active_forwarders
            .get(id)
            .cloned()
            .expect("standalone resume must attach a forwarder");
        assert!(
            active.start_waiter().is_none(),
            "standalone run.resume must never inherit an opening StartTicket"
        );
        let stale_release = client.release(id, "orphan-opening").await;
        assert!(
            stale_release.is_err(),
            "standalone run.resume must never expose an opening StartTicket to release_member: {stale_release:?}"
        );

        let _ = client.call("run.abort", json!({ "run_id": id })).await;
    })
    .await;
}

fn running_progress_json(run_id: &str) -> Value {
    json!({
        "run_id": run_id,
        "position": 1,
        "at": "2026-12-09T00:00:00Z",
        "lifecycle": "running",
        "writer": "live",
        "epoch": 1,
        "pauses": [],
        "last": false
    })
}

async fn run_on_member_added_fixture(
    crawl_id_str: &str,
    part_id_str: &str,
    peer: Arc<dyn GroupPeer>,
) -> (Arc<State>, RunId) {
    let Addition {
        state,
        crawl_id,
        owner,
        env: _env,
        ..
    } = start_member_addition(crawl_id_str, part_id_str, peer).await;
    owner.stop().await;
    (state, crawl_id)
}

struct Addition {
    state: Arc<State>,
    store: UserStore,
    crawl_id: RunId,
    owner: Arc<TaskOwner>,
    env: TestEnv,
    ctx: GroupMembershipContext,
}

async fn start_member_addition(
    crawl_id_str: &str,
    part_id_str: &str,
    peer: Arc<dyn GroupPeer>,
) -> Addition {
    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let version = ProductVersion::parse("0.1.0").unwrap();
    let run_index = RunIndex::of(
        env.home().join("0.1").join("run-index.sqlite"),
        &version,
        None,
        Arc::clone(&owner),
    );
    let state = Arc::new(State::new(CrawlRuntime::default()));
    let crawl_id = RunId::parse(crawl_id_str).unwrap();
    let store = UserStore::open(
        env.home().join("0.1").join(crate::store::STORE.file()),
        &crate::store::STORE,
        None,
        Arc::clone(&owner),
    );
    state.bind_store(store.clone());
    let start_params: CrawlStartParams = serde_json::from_value(json!({
        "seeds": [{ "url": "https://alpha.test/1", "label": "page" }]
    }))
    .unwrap();
    state.cache_record(PartitionedCrawlRecord {
        crawl_id: crawl_id.clone(),
        map: PartitionMap::new(
            1,
            vec![PartitionSlot {
                partition: 0,
                member: "worker-a".to_owned(),
                run_id: RunId::parse(part_id_str).unwrap(),
                peer_address: "worker-a:9671".to_owned(),
            }],
        ),
        created_at: 1,
        start_token: None,
        domain_keys: BTreeMap::new(),
        report_domain_bytes: None,
        start_params: Some(start_params),
        known_domains: BTreeSet::new(),
        departed: Vec::new(),
        incomplete_forwards: Vec::new(),
        forwarding_settlements: Vec::new(),
        report_budget_revision: 0,
    });
    let ctx = GroupMembershipContext {
        home: Home::new(env.home().to_path_buf()),
        product_version: version,
        peer,
        run_index,
        clock: Clock::system(),
        task_starter: goodfetch_engine::tasks::TaskStarter::clone(&owner),
    };
    let hook = PartitionMembershipHook(Arc::clone(&state));
    hook.on_member_added(
        "worker-b".to_owned(),
        "worker-b:9671".to_owned(),
        ctx.clone(),
    )
    .await;
    Addition {
        state,
        store,
        crawl_id,
        owner,
        env,
        ctx,
    }
}

#[rstest::rstest]
#[case::source("publish-p0", &["moving.test"], None, &["publish", "publish", "publish", "drain"])]
#[case::destination("publish-p1", &["moving.test"], None, &["publish", "publish", "publish", "drain"])]
#[case::no_moves("publish-p0", &[], None, &["publish", "publish", "publish"])]
#[case::negative_ack("publish-p0", &["moving.test"], Some(json!({"ok":false})), &["publish", "publish", "publish", "drain"])]
#[case::malformed_epoch("publish-p0", &["moving.test"], Some(json!({"ok":true,"map_epoch":"two"})), &["publish", "publish", "publish", "drain"])]
#[tokio::test(start_paused = true)]
async fn added_partition_waits_for_publication_before_drain(
    #[case] refusing_run: &'static str,
    #[case] domains: &'static [&'static str],
    #[case] refusal: Option<Value>,
    #[case] expected: &'static [&'static str],
) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&events);
    let peer = Arc::new(ScriptedPeer::new(
        "lead",
        move |method, payload| {
            assert_ne!(method, super::PEER_UNPREPARE_MEMBER);
            if method == PEER_LIST_DOMAINS {
                return Ok(json!({ "domains": domains }));
            }
            if method == super::PEER_PREPARE_MEMBER {
                assert_eq!(payload["initial_held_domains"], json!(domains));
            }
            if method == PEER_PUBLISH_MAP && payload["target_run_id"] == refusing_run {
                let map: PartitionMap = serde_json::from_value(payload["map"].clone()).unwrap();
                assert_eq!(map.map_epoch, 2);
                assert_eq!(map.slot(1).unwrap().run_id.as_str(), "publish-p1");
                let mut log = recorded.lock();
                log.push("publish");
                if log.len() <= 2 {
                    if let Some(reply) = &refusal {
                        return Ok(reply.clone());
                    }
                    return Err(CallError::protocol(
                        ProtocolFailure::InternalError,
                        "peer refused publication",
                    ));
                }
            }
            if method == PEER_DRAIN_DOMAINS {
                recorded.lock().push("drain");
                return Ok(json!({ "handed_off": ["moving.test"] }));
            }
            Ok(json!({ "ok": true, "map_epoch": 2 }))
        },
        |method, params| {
            assert_ne!(method, goodfetch_protocol::run::RUN_ABORT.name);
            if method == RUN_PROGRESS_READ.name {
                return Ok(running_progress_json(params["run_id"].as_str().unwrap()));
            }
            Ok(json!({ "ok": true }))
        },
    ));

    let Addition {
        state: _state,
        owner,
        env: _env,
        ..
    } = start_member_addition("publish", "publish-p0", peer).await;
    assert_eq!(events.lock().as_slice(), ["publish"]);
    tokio::time::sleep(Duration::from_secs(2)).await;
    owner.stop().await;
    assert_eq!(events.lock().as_slice(), expected);
}

fn moving_domain_peer(
    extension: impl Fn(&str, &Value) -> Result<Value, CallError> + Send + Sync + 'static,
) -> ScriptedPeer {
    ScriptedPeer::new(
        "lead",
        move |method, payload| {
            if method == PEER_LIST_DOMAINS {
                return Ok(json!({ "domains": ["moving.test"] }));
            }
            extension(method, payload)
        },
        |method, params| {
            if method == RUN_PROGRESS_READ.name {
                return Ok(running_progress_json(params["run_id"].as_str().unwrap()));
            }
            Ok(json!({ "ok": true }))
        },
    )
}

async fn restart_until_drain(
    env: &TestEnv,
    peer: Arc<dyn GroupPeer>,
    seed: u64,
    drain: &tokio::sync::Notify,
    repair: Option<&UserStore>,
) -> Result<(), tokio::time::error::Elapsed> {
    let (engine, dependencies, extensions) =
        build_test_engine(env, &CrawlRuntime::default(), peer, seed);
    let (network, dialer) = transport::in_memory();
    let wait = async {
        let _client = connect_and_hello(dialer).await;
        if let Some(store) = repair {
            repair_engine_store(store).await;
            // A peer touching a different crawl is the first caller after repair.
            extensions[crate::handoff::PEER_REMOVE_MEMBER_MAP]
                .handle(
                    super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                    json!({"crawl_id": "recover", "member": "absent", "from_removal_drain": true}),
                )
                .await
                .unwrap();
        }
        tokio::time::timeout(Duration::from_secs(3), drain.notified()).await
    };
    let (served, replay) = tokio::join!(
        engine.run_attached(Network::InMemory(network), dependencies),
        wait
    );
    served.unwrap();
    replay
}

#[tokio::test]
async fn withdrawing_an_unpublished_addition_leaves_the_original_run_open() {
    let published = Arc::new(Mutex::new(None));
    let observed = Arc::clone(&published);
    let peer: Arc<dyn GroupPeer> = Arc::new(moving_domain_peer(move |method, payload| {
        if method == PEER_PUBLISH_MAP {
            if payload["map"]["map_epoch"] == 2 {
                return Err(CallError::protocol(
                    ProtocolFailure::InternalError,
                    "offline",
                ));
            }
            if payload["target_run_id"] == "publish-p0" {
                *observed.lock() = Some(payload.clone());
            }
        }
        Ok(json!({ "ok": true, "handed_off": ["moving.test"] }))
    }));
    let Addition {
        state,
        crawl_id,
        owner,
        env: _env,
        ..
    } = start_member_addition("publish", "publish-p0", Arc::clone(&peer)).await;
    let removed = RemoveMemberMapHandler(state)
        .handle(
            super::test_support::test_ext_ctx_with_peer(
                "worker-b",
                LeadEpoch::new(1),
                Arc::clone(&peer),
            ),
            json!({
                "crawl_id": crawl_id,
                "member": "worker-b",
                "from_removal_drain": true,
                "moving_domains": ["moving.test"]
            }),
        )
        .await
        .unwrap();
    assert_eq!(removed["map"]["map_epoch"], 3);
    owner.stop().await;
    let request = published
        .lock()
        .take()
        .expect("Lead must publish to the surviving owner");
    let run_id = RunId::parse("publish-p0").unwrap();
    with_live_partition(
        LivePartitionSpec {
            seed: 4521,
            crawl_id,
            partition: 0,
            member: "worker-a",
            run_id: run_id.clone(),
            map_epoch: 1,
            initial_seed_url: "https://stay.test/page-1",
            initial_held_domains: vec!["stay.test".to_owned()],
        },
        Arc::new(ScriptedPeer::ok("worker-a")),
        move |mut session| async move {
            let handler = session.extension(PEER_PUBLISH_MAP);
            handler
                .handle(
                    super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                    request,
                )
                .await
                .unwrap();
            let admitted = session
                .runtime
                .admit_forwarded(&run_id, vec![forwarded_seed("https://moving.test/late")])
                .await;
            session.abort_run(&run_id).await;
            assert_eq!(admitted.unwrap(), 1);
        },
    )
    .await;
}

#[rstest::rstest]
#[case::publication(PEER_PUBLISH_MAP, &["publish-p0", "publish-p1", "publish-p0"], false)]
#[case::drain(PEER_DRAIN_DOMAINS, &["publish-p0"], false)]
#[case::peer_first_after_repair(PEER_PUBLISH_MAP, &["publish-p0", "publish-p1", "publish-p0"], true)]
#[tokio::test]
async fn restart_after_refused_addition_publishes_then_drains_the_original_source(
    #[case] refused: &'static str,
    #[case] expected: &'static [&'static str],
    #[case] damaged: bool,
) {
    let drained = Arc::new(tokio::sync::Notify::new());
    let signal = Arc::clone(&drained);
    let accepting = Arc::new(Mutex::new(false));
    let ready = Arc::clone(&accepting);
    let events = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&events);
    let peer: Arc<dyn GroupPeer> = Arc::new(moving_domain_peer(move |method, payload| {
        if !*ready.lock() && method == refused {
            return Err(CallError::protocol(
                ProtocolFailure::InternalError,
                "offline",
            ));
        }
        if method == PEER_PUBLISH_MAP && *ready.lock() {
            seen.lock()
                .push(payload["target_run_id"].as_str().unwrap().to_owned());
        }
        if method == PEER_DRAIN_DOMAINS {
            seen.lock()
                .push(payload["source_run_id"].as_str().unwrap().to_owned());
            assert_eq!(payload["moves"][0]["domain_key"], "moving.test");
            signal.notify_one();
            return Ok(json!({ "handed_off": ["moving.test"] }));
        }
        Ok(json!({ "ok": true, "map_epoch": 2 }))
    }));
    let Addition { owner, env, .. } =
        start_member_addition("publish", "publish-p0", Arc::clone(&peer)).await;
    owner.stop().await;
    assert!(events.lock().is_empty());
    *accepting.lock() = true;
    let replay = if damaged {
        let (owner, store) = damaged_engine_store(&env).await;
        let result = restart_until_drain(&env, peer, 4520, &drained, Some(&store)).await;
        owner.stop().await;
        result
    } else {
        restart_until_drain(&env, peer, 4520, &drained, None).await
    };
    assert_eq!(*events.lock(), expected);
    replay.expect("the Lead must retry the interrupted transfer after publication");
}

#[rstest::rstest]
#[case::unpublished(PEER_PUBLISH_MAP)]
#[case::unconfirmed_drain(PEER_DRAIN_DOMAINS)]
#[tokio::test]
async fn successive_additions_resume_in_source_order_after_restart(#[case] refused: &'static str) {
    // moving.test prefers E over B and B over A. B has no snapshot it can
    // send to E until A confirms its transfer to B.
    let ready = Arc::new(Mutex::new(false));
    let recovered = Arc::clone(&ready);
    let moves = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&moves);
    let done = Arc::new(tokio::sync::Notify::new());
    let signal = Arc::clone(&done);
    let peer = moving_domain_peer(move |method, payload| {
        let epoch = payload["map"]["map_epoch"]
            .as_u64()
            .or_else(|| payload["map_epoch"].as_u64());
        if method == refused && epoch == Some(2) && !*recovered.lock() {
            return Err(CallError::protocol(
                ProtocolFailure::InternalError,
                "offline",
            ));
        }
        if method == PEER_DRAIN_DOMAINS {
            let item = &payload["moves"][0];
            assert_eq!(item["domain_key"], "moving.test");
            seen.lock().push((
                item["from_member"].as_str().unwrap().to_owned(),
                item["to_member"].as_str().unwrap().to_owned(),
            ));
            if item["to_member"] == "worker-e" {
                signal.notify_one();
            }
            return Ok(json!({"handed_off":["moving.test"]}));
        }
        Ok(json!({"ok":true}))
    })
    .with_joining_worker();
    let peer: Arc<dyn GroupPeer> = Arc::new(peer);
    let Addition {
        state,
        owner,
        env,
        ctx,
        ..
    } = start_member_addition("publish", "publish-p0", Arc::clone(&peer)).await;
    PartitionMembershipHook(state)
        .on_member_added("worker-e".to_owned(), "worker-e:9671".to_owned(), ctx)
        .await;
    owner.stop().await;
    assert_eq!(*moves.lock(), Vec::<(String, String)>::new());
    *ready.lock() = true;
    let replay = restart_until_drain(&env, peer, 4523, &done, None).await;
    assert_eq!(
        *moves.lock(),
        [
            ("worker-a".to_owned(), "worker-b".to_owned()),
            ("worker-b".to_owned(), "worker-e".to_owned())
        ]
    );
    replay.expect("the second join must finish after recovery");
}

async fn start_competing_additions(peer: ScriptedPeer) -> Addition {
    let addition = start_member_addition(
        "publish",
        "publish-p0",
        Arc::new(peer.with_joining_worker()),
    )
    .await;
    PartitionMembershipHook(Arc::clone(&addition.state))
        .on_member_added(
            "worker-e".to_owned(),
            "worker-e:9671".to_owned(),
            addition.ctx.clone(),
        )
        .await;
    addition
}

#[tokio::test(start_paused = true)]
async fn unrelated_additions_can_proceed_while_a_deferred_member_leaves() {
    // D ranks below B and can join without disturbing the outstanding
    // transfer. E ranks above B but leaves before B can hand it the domain.
    let ready = Arc::new(Mutex::new(false));
    let recovered = Arc::clone(&ready);
    let events = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&events);
    let peer = moving_domain_peer(move |method, payload| {
        if method == super::PEER_PREPARE_MEMBER {
            let map: PartitionMap = serde_json::from_value(payload["map"].clone()).unwrap();
            let slot = map
                .slot_by_run(&serde_json::from_value(payload["run_id"].clone()).unwrap())
                .unwrap();
            recorded.lock().push(slot.member.clone());
        }
        if method == PEER_DRAIN_DOMAINS {
            if !*recovered.lock() {
                return Err(CallError::protocol(
                    ProtocolFailure::InternalError,
                    "offline",
                ));
            }
            recorded.lock().push("drained".to_owned());
            return Ok(json!({"handed_off":["moving.test"]}));
        }
        Ok(json!({"ok":true}))
    });
    let Addition {
        state,
        owner,
        ctx,
        env: _env,
        ..
    } = start_competing_additions(peer).await;
    let hook = PartitionMembershipHook(state);
    hook.on_member_added(
        "worker-d".to_owned(),
        "worker-d:9671".to_owned(),
        ctx.clone(),
    )
    .await;
    assert_eq!(*events.lock(), ["worker-b", "worker-d"]);
    hook.on_member_removed("worker-e".to_owned(), ctx).await;
    *ready.lock() = true;
    tokio::time::sleep(Duration::from_secs(2)).await;
    owner.stop().await;
    assert_eq!(*events.lock(), ["worker-b", "worker-d", "drained"]);
}

#[rstest::rstest]
#[case::unpublished(PEER_PUBLISH_MAP, 3)]
#[case::unconfirmed_drain(PEER_DRAIN_DOMAINS, 2)]
#[tokio::test(start_paused = true)]
async fn removing_a_source_retries_activation_until_the_snapshot_arrives(
    #[case] refused: &'static str,
    #[case] activation_epoch: u64,
) {
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&attempts);
    let peer = moving_domain_peer(move |method, payload| {
        if method == refused && (payload["map"]["map_epoch"] == 2 || payload["map_epoch"] == 2) {
            return Err(CallError::protocol(
                ProtocolFailure::InternalError,
                "no reply",
            ));
        }
        if method == PEER_ACTIVATE_DOMAIN {
            assert_eq!(payload["reconcile_withdrawn_source"], true);
            assert_eq!(payload["from_member"], "worker-a");
            assert_eq!(payload["from_partition"], 0);
            let mut replies = seen.lock();
            replies.push(("activate", payload["map_epoch"].as_u64().unwrap()));
            return Ok(json!({"ok":true, "activated":replies.len() > 1}));
        }
        if method == PEER_DRAIN_DOMAINS {
            let item = &payload["moves"][0];
            assert_eq!(item["from_member"], "worker-b");
            assert_eq!(item["to_member"], "worker-e");
            seen.lock()
                .push(("drain", item["map_epoch"].as_u64().unwrap()));
            return Ok(json!({"handed_off":["moving.test"]}));
        }
        Ok(json!({"ok":true}))
    });
    let Addition {
        state,
        owner,
        ctx,
        env: _env,
        ..
    } = start_competing_additions(peer).await;
    let hook = PartitionMembershipHook(state);
    hook.on_member_removed("worker-a".to_owned(), ctx).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    owner.stop().await;
    assert_eq!(
        *attempts.lock(),
        [
            ("activate", activation_epoch),
            ("activate", activation_epoch),
            ("drain", 4)
        ]
    );
}

#[rstest::rstest]
#[case::original_source("worker-a", 0, "worker-b", 1)]
#[case::previous_receiver("worker-b", 1, "worker-a", 0)]
#[tokio::test(start_paused = true)]
async fn losing_both_partitions_waits_for_adoption_on_the_surviving_owner(
    #[case] delivered: &'static str,
    #[case] source: u32,
    #[case] empty: &'static str,
    #[case] partition: u32,
) {
    // Rendezvous prefers E, then B, A and D. When A and B have both
    // left, only D can confirm the transfer. A lost reply can leave B with the only copy.
    let events = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&events);
    let peer = moving_domain_peer(move |method, payload| {
        if method == PEER_DRAIN_DOMAINS {
            let item = &payload["moves"][0];
            if item["from_member"] == "worker-a" {
                return Err(CallError::protocol(
                    ProtocolFailure::InternalError,
                    "offline",
                ));
            }
            assert_eq!(item["from_member"], "worker-d");
            assert_eq!(item["to_member"], "worker-e");
            recorded.lock().push("drain");
            return Ok(json!({"handed_off":["moving.test"]}));
        }
        if method == PEER_ACTIVATE_DOMAIN && payload["member"] == "worker-d" {
            assert_eq!(payload["target_run_id"], "publish-p2");
            let confirmed =
                payload["from_member"] == delivered && payload["from_partition"] == source;
            return Ok(json!({"ok":true, "activated":confirmed}));
        }
        Ok(json!({"ok":true}))
    });
    let Addition {
        state,
        owner,
        crawl_id,
        ctx,
        env: _env,
        ..
    } = start_competing_additions(peer).await;
    let hook = PartitionMembershipHook(Arc::clone(&state));
    hook.on_member_added(
        "worker-d".to_owned(),
        "worker-d:9671".to_owned(),
        ctx.clone(),
    )
    .await;
    hook.on_member_removed("worker-a".to_owned(), ctx.clone())
        .await;
    hook.on_member_removed("worker-b".to_owned(), ctx).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        events.lock().is_empty(),
        "the other Partition could still hold work"
    );
    let archive = crate::handoff::ArchivePartitionRequest {
        crawl_id,
        archived: ArchivedPartition {
            partition,
            member: empty.to_owned(),
            run_id: RunId::parse(&format!("publish-p{partition}")).unwrap(),
            report: None,
            usage: goodfetch_protocol::run::RunUsage::default(),
            datasets: Vec::new(),
            records: BTreeMap::new(),
        },
    };
    let archive_ctx = state.test_peer_context(empty, LeadEpoch::new(1));
    super::handoff::ArchivePartitionHandler(state)
        .handle(archive_ctx, serde_json::to_value(archive).unwrap())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    owner.stop().await;
    assert_eq!(*events.lock(), ["drain"]);
}

#[tokio::test(start_paused = true)]
async fn a_refused_deferred_join_is_retried_without_another_notification() {
    let ready = Arc::new(Mutex::new(false));
    let recovered = Arc::clone(&ready);
    let drains = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&drains);
    let peer = moving_domain_peer(move |method, payload| {
        if method == PEER_DRAIN_DOMAINS {
            if !*recovered.lock() {
                return Err(CallError::protocol(
                    ProtocolFailure::InternalError,
                    "offline",
                ));
            }
            observed.lock().push(
                payload["moves"][0]["to_member"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            );
            return Ok(json!({"handed_off":["moving.test"]}));
        }
        Ok(json!({"ok":true}))
    })
    .with_joining_worker();
    let Addition {
        state,
        owner,
        ctx,
        env: _env,
        store,
        ..
    } = start_member_addition("publish", "publish-p0", Arc::new(peer)).await;
    store
        .write(|db| {
            db.execute_batch(
                "CREATE TRIGGER refuse_join BEFORE INSERT ON partitioned_crawls
         BEGIN SELECT RAISE(ABORT, 'write refused'); END;",
            )
        })
        .await
        .unwrap();
    let join = PartitionMembershipHook(state).on_member_added(
        "worker-e".to_owned(),
        "worker-e:9671".to_owned(),
        ctx,
    );
    tokio::join!(join, async {
        tokio::time::sleep(Duration::from_millis(10)).await;
        store
            .write(|db| db.execute_batch("DROP TRIGGER refuse_join"))
            .await
            .unwrap();
    });
    *ready.lock() = true;
    tokio::time::sleep(Duration::from_secs(2)).await;
    owner.stop().await;
    assert_eq!(*drains.lock(), ["worker-b", "worker-e"]);
}

fn activation_for(handoff: &HandoffDomainRequest) -> ActivateDomainRequest {
    ActivateDomainRequest {
        crawl_id: handoff.crawl_id.clone(),
        from_member: handoff.from_member.clone(),
        from_partition: handoff.from_partition,
        target_run_id: handoff.to_run_id.clone(),
        member: handoff.to_member.clone(),
        domain_key: handoff.snapshot.domain_key.clone(),
        map_epoch: handoff.map_epoch,
        reconcile_withdrawn_source: false,
    }
}

async fn install_on_receiver(handler: &dyn PeerExtensionHandler, handoff: &HandoffDomainRequest) {
    let reply = handler
        .handle(
            super::test_support::test_ext_ctx(handoff.from_member.clone(), LeadEpoch::new(1)),
            serde_json::to_value(handoff).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(reply["acked"], true, "{reply}");
    assert_eq!(reply["already_activated"], false, "{reply}");
}

async fn receiver_activation(
    handler: &dyn PeerExtensionHandler,
    request: &ActivateDomainRequest,
) -> Result<Value, CallError> {
    handler
        .handle(
            super::test_support::test_ext_ctx(request.from_member.clone(), LeadEpoch::new(1)),
            serde_json::to_value(request).unwrap(),
        )
        .await
}

fn receiver_fixture(seed: u64) -> (LivePartitionSpec, HandoffDomainRequest) {
    let spec = LivePartitionSpec {
        seed,
        crawl_id: RunId::parse("adopted").unwrap(),
        partition: 0,
        member: "lead",
        run_id: RunId::parse("adopted-p0").unwrap(),
        map_epoch: 1,
        initial_seed_url: "https://stay.test/page-1",
        initial_held_domains: vec!["stay.test".to_owned()],
    };
    let mut handoff = empty_handoff_request(
        spec.crawl_id.clone(),
        spec.run_id.clone(),
        "moving.test",
        spec.map_epoch,
    );
    handoff.to_member = spec.member.to_owned();
    handoff.to_partition = spec.partition;
    handoff.from_partition = 1;
    (spec, handoff)
}

async fn change_receiver_lifecycle(session: &mut PartitionSession, run: &RunId, method: &str) {
    let reply = send_rpc(
        &mut session.writer,
        &mut session.lines,
        method,
        method,
        json!({ "run_id": run.as_str() }),
    )
    .await;
    assert!(reply.get("result").is_some(), "{method} failed: {reply}");
}

#[tokio::test]
async fn a_paused_receiver_declines_activation_until_its_hold_can_be_cleared() {
    let (spec, handoff) = receiver_fixture(4527);
    with_live_partition(
        spec,
        Arc::new(ScriptedPeer::ok("lead")),
        move |mut session| async move {
            install_on_receiver(session.extension(PEER_HANDOFF_DOMAIN).as_ref(), &handoff).await;
            let activate = session.extension(PEER_ACTIVATE_DOMAIN);
            let request = activation_for(&handoff);
            change_receiver_lifecycle(&mut session, &handoff.to_run_id, "run.pause").await;
            assert!(!session.runtime.is_live(&handoff.to_run_id).await);
            let paused = receiver_activation(activate.as_ref(), &request)
                .await
                .unwrap();
            assert_eq!(
                count_sentinel(
                    &session.run_file,
                    "moving.test",
                    "__goodfetch_held_incoming"
                ),
                1
            );
            // An empty offline adoption must not bypass a pending live hold.
            let mut offline = handoff.clone();
            offline.adopted = true;
            let retry = session
                .extension(PEER_HANDOFF_DOMAIN)
                .handle(
                    super::test_support::test_ext_ctx(
                        offline.from_member.clone(),
                        LeadEpoch::new(1),
                    ),
                    serde_json::to_value(offline).unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(retry["acked"], false, "{retry}");
            assert_eq!(paused["activated"], false, "{paused}");
            change_receiver_lifecycle(&mut session, &handoff.to_run_id, "run.resume").await;
            assert_eq!(
                count_sentinel(
                    &session.run_file,
                    "moving.test",
                    "__goodfetch_held_incoming"
                ),
                1
            );
            let live = receiver_activation(activate.as_ref(), &request)
                .await
                .unwrap();
            assert_eq!(live["activated"], true, "{live}");
            assert_eq!(
                count_sentinel(
                    &session.run_file,
                    "moving.test",
                    "__goodfetch_held_incoming"
                ),
                0
            );
            session.abort_run(&handoff.to_run_id).await;
        },
    )
    .await;
}

#[tokio::test]
async fn an_offline_receiver_confirms_only_the_installed_partition() {
    let (spec, mut handoff) = receiver_fixture(4528);
    handoff.adopted = true;
    handoff
        .snapshot
        .domain_state
        .insert("scope".to_owned(), json!({"limit": 1}));
    with_live_partition(
        spec,
        Arc::new(ScriptedPeer::ok("lead")),
        move |mut session| async move {
            change_receiver_lifecycle(&mut session, &handoff.to_run_id, "run.stop").await;
            assert!(!session.runtime.is_live(&handoff.to_run_id).await);
            install_on_receiver(session.extension(PEER_HANDOFF_DOMAIN).as_ref(), &handoff).await;
            assert_eq!(count_sentinel(&session.run_file, "moving.test", "scope"), 1);
            let activate = session.extension(PEER_ACTIVATE_DOMAIN);
            let mut request = activation_for(&handoff);
            request.from_partition = 2;
            let unrelated = receiver_activation(activate.as_ref(), &request)
                .await
                .unwrap();
            request.from_partition = 1;
            let installed = receiver_activation(activate.as_ref(), &request)
                .await
                .unwrap();
            assert_eq!(installed["activated"], true, "{installed}");
            assert_eq!(unrelated["activated"], false, "{unrelated}");
        },
    )
    .await;
}

async fn receive_adoption(
    session: &PartitionSession,
    env: &TestEnv,
    handoff: &HandoffDomainRequest,
) -> PartitionMap {
    let (owner, store) = inline_store(env);
    let state = Arc::new(State::new(session.runtime.clone()));
    state.bind_store(store.clone());
    let record = registered_crawl(&state, handoff.crawl_id.as_str());
    let map = record.map.clone();
    crate::store::save_record(&store, record).await.unwrap();
    install_on_receiver(
        &super::handoff::HandoffDomainHandler(Arc::clone(&state)),
        handoff,
    )
    .await;
    assert_eq!(
        count_sentinel(
            &session.run_file,
            "moving.test",
            "__goodfetch_held_incoming"
        ),
        1
    );
    let mut request = activation_for(handoff);
    let activate = super::handoff::ActivateDomainHandler(state);
    store
        .write(|db| {
            db.execute_batch(
                "CREATE TRIGGER refuse_activation BEFORE INSERT ON partition_activations
         BEGIN SELECT RAISE(ABORT, 'write refused'); END;",
            )
        })
        .await
        .unwrap();
    let failure = receiver_activation(&activate, &request).await.unwrap_err();
    assert_eq!(failure.code(), ProtocolFailure::InternalError.name());
    request.reconcile_withdrawn_source = true;
    assert_eq!(
        receiver_activation(&activate, &request).await.unwrap()["activated"],
        false
    );
    request.reconcile_withdrawn_source = false;
    store
        .write(|db| db.execute_batch("DROP TRIGGER refuse_activation"))
        .await
        .unwrap();
    assert_eq!(
        receiver_activation(&activate, &request).await.unwrap()["activated"],
        true
    );
    assert_eq!(
        count_sentinel(
            &session.run_file,
            "moving.test",
            "__goodfetch_held_incoming"
        ),
        0
    );
    drop(activate);
    owner.stop().await;
    map
}

#[tokio::test]
async fn a_receiver_recognizes_confirmed_adoption_after_restart() {
    let (spec, mut handoff) = receiver_fixture(4526);
    handoff.adopted = true;
    with_live_partition(
        spec,
        Arc::new(ScriptedPeer::ok("lead")),
        move |mut session| async move {
            let env = TestEnv::new();
            let map = receive_adoption(&session, &env, &handoff).await;
            change_receiver_lifecycle(&mut session, &handoff.to_run_id, "run.pause").await;
            change_receiver_lifecycle(&mut session, &handoff.to_run_id, "run.resume").await;
            let (owner, store) = inline_store(&env);
            let restarted = Arc::new(State::new(session.runtime.clone()));
            restarted.bind_store(store.clone());

            let mut request = activation_for(&handoff);
            let publication = PublishMapRequest {
                crawl_id: request.crawl_id.clone(),
                map,
                target_run_id: Some(request.target_run_id.clone()),
                hold_incoming_domains: vec![request.domain_key.clone()],
                hold_incoming_from: BTreeMap::from([(
                    request.domain_key.clone(),
                    request.from_member.clone(),
                )]),
            };
            super::handoff::PublishMapHandler(Arc::clone(&restarted))
                .handle(
                    super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                    serde_json::to_value(publication).unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                count_sentinel(
                    &session.run_file,
                    "moving.test",
                    "__goodfetch_held_incoming"
                ),
                0,
                "a delayed publication must not fence an already activated domain"
            );

            let receive = super::handoff::HandoffDomainHandler(Arc::clone(&restarted));
            let replay = receive
                .handle(
                    super::test_support::test_ext_ctx(
                        request.from_member.clone(),
                        LeadEpoch::new(1),
                    ),
                    serde_json::to_value(&handoff).unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(replay["already_activated"], true, "{replay}");
            let activate = super::handoff::ActivateDomainHandler(restarted);
            request.reconcile_withdrawn_source = true;
            let confirmed = receiver_activation(&activate, &request).await.unwrap();
            request.from_partition = 2;
            let unrelated = receiver_activation(&activate, &request).await.unwrap();
            request.from_partition = 1;
            crate::store::delete_record(&store, &request.crawl_id)
                .await
                .unwrap();
            let deleted = receiver_activation(&activate, &request).await.unwrap();
            owner.stop().await;
            assert_eq!(deleted["activated"], false);
            assert_eq!(unrelated["activated"], false);
            assert_eq!(confirmed["activated"], true);
            session.abort_run(&handoff.to_run_id).await;
        },
    )
    .await;
}

#[rstest::rstest]
#[case::same_transfer("worker-a", 0, true)]
#[case::other_member("worker-d", 0, false)]
#[case::other_partition("worker-a", 2, false)]
#[tokio::test]
async fn withdrawn_source_recognizes_only_its_own_later_activation(
    #[case] source: &'static str,
    #[case] partition: u32,
    #[case] expected: bool,
) {
    let crawl_id = RunId::parse("act-adopt").unwrap();
    let target_run_id = RunId::parse("act-adopt-p1").unwrap();
    with_live_partition(
        LivePartitionSpec {
            seed: 4525,
            crawl_id: crawl_id.clone(),
            partition: 1,
            member: "worker-b",
            run_id: target_run_id.clone(),
            map_epoch: 3,
            initial_seed_url: "https://stay.test/page-1",
            initial_held_domains: vec!["stay.test".to_owned(), "moving.test".to_owned()],
        },
        Arc::new(ScriptedPeer::ok("worker-b")),
        move |mut session| async move {
            let activate = session.extension(PEER_ACTIVATE_DOMAIN);
            let mut handoff =
                empty_handoff_request(crawl_id, target_run_id.clone(), "moving.test", 3);
            handoff.adopted = true;
            let receive = session.extension(PEER_HANDOFF_DOMAIN);
            install_on_receiver(receive.as_ref(), &handoff).await;
            let request = activation_for(&handoff);
            let adopted = activate
                .handle(
                    super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                    serde_json::to_value(&request).unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(adopted["activated"], true);
            handoff.map_epoch = 2;
            let stale = receive
                .handle(
                    super::test_support::test_ext_ctx(
                        request.from_member.clone(),
                        LeadEpoch::new(1),
                    ),
                    serde_json::to_value(&handoff).unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(stale["acked"], false, "{stale}");

            // A negative acknowledgement of pending work tells runs adopt
            // to exclude this live owner and reroute to another Partition.
            handoff
                .snapshot
                .pending
                .push(make_moving_handoff_item("https://moving.test/pending"));
            let superseded = receive
                .handle(
                    super::test_support::test_ext_ctx(
                        request.from_member.clone(),
                        LeadEpoch::new(1),
                    ),
                    serde_json::to_value(&handoff).unwrap(),
                )
                .await
                .unwrap_err();
            assert_eq!(superseded.code(), goodfetch_protocol::run::RUN_BUSY.name);
            assert!(superseded.retryable());
            assert_eq!(
                superseded.details().unwrap()["run_id"],
                target_run_id.as_str()
            );
            let delayed = receiver_activation(activate.as_ref(), &activation_for(&handoff))
                .await
                .unwrap();
            assert_eq!(delayed["activated"], false, "{delayed}");
            let probe = ActivateDomainRequest {
                from_member: source.to_owned(),
                from_partition: partition,
                map_epoch: 2,
                reconcile_withdrawn_source: true,
                ..request
            };
            let reply = activate
                .handle(
                    super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                    serde_json::to_value(probe).unwrap(),
                )
                .await
                .unwrap();
            session.abort_run(&target_run_id).await;
            assert_eq!(reply["activated"], expected);
        },
    )
    .await;
}

#[tokio::test]
async fn rebalance_for_added_member_lists_domains_on_first_attempt_without_warmup_calls() {
    let list_calls = Arc::new(Mutex::new(0_usize));
    let progress_calls = Arc::new(Mutex::new(0_usize));

    let list_calls_ext = Arc::clone(&list_calls);
    let progress_calls_rpc = Arc::clone(&progress_calls);

    let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::new(
        "lead",
        move |method, _| {
            if method != PEER_LIST_DOMAINS {
                return Ok(json!({ "ok": true }));
            }
            *list_calls_ext.lock() += 1;
            Ok(serde_json::to_value(ListDomainsResponse {
                domains: vec!["discovered.test".to_owned()],
            })
            .expect("invariant: ListDomainsResponse encodes"))
        },
        move |method, _| {
            if method == CRAWL_START.name {
                return Err(CallError::protocol(
                    ProtocolFailure::InternalError,
                    "stop after list_domains",
                ));
            }
            if method == RUN_PROGRESS_READ.name {
                *progress_calls_rpc.lock() += 1;
            }
            Ok(running_progress_json("m5-p0"))
        },
    ));

    let (state, crawl_id) = run_on_member_added_fixture("m5-crawl", "m5-p0", peer).await;

    assert_eq!(
        *list_calls.lock(),
        1,
        "rebalance_crawl_for_added_member must query partition.list_domains once without warmup retry"
    );
    let domains = state.known_domains_of(&crawl_id).await;
    assert!(
        domains.contains(&"discovered.test".to_owned()),
        "list_domains must record discovered.test on first attempt, got: {domains:?}"
    );
}

#[tokio::test]
async fn a_failed_member_registration_rolls_back_before_any_partition_is_prepared() {
    let env = TestEnv::new();
    let runtime = CrawlRuntime::default();
    let messages = Arc::new(Mutex::new(Vec::new()));
    let received = Arc::clone(&messages);
    let peer = ScriptedPeer::new(
        "lead",
        move |method, payload| {
            received.lock().push((method.to_owned(), payload.clone()));
            if method == super::PEER_REGISTER {
                return Err(CallError::protocol(
                    ProtocolFailure::InternalError,
                    "member could not persist the registration",
                ));
            }
            Ok(json!({ "ok": true }))
        },
        |_, _| Ok(json!({ "ok": true })),
    )
    .with_eligible(
        ["lead", "worker-a"]
            .into_iter()
            .map(|member| MemberRoute {
                member: member.to_owned(),
                peer_address: format!("{member}:9671"),
                advertise_url: None,
            })
            .collect(),
    );
    let (engine, dependencies, _) = build_test_engine(&env, &runtime, Arc::new(peer), 98);
    let (network, dialer) = transport::in_memory();
    let driver = async move {
        let (mut writer, mut lines) = connect_and_hello(dialer).await;
        send_rpc(
            &mut writer,
            &mut lines,
            "2",
            "crawl.start",
            json!({
                "run_id": "failed-registration",
                "partitions": 2,
                "project": {
                    "path": "/project/configuration.toml",
                    "settings": {"crawl": {"forwarding": {"max_report_domain_bytes": 17}}}
                },
                "seeds": [{ "url": "https://alpha.test/1", "label": "page" }],
                "extraction": { "formats": { "text": true } }
            }),
        )
        .await
    };

    let (served, response) = tokio::join!(
        engine.run_attached(Network::InMemory(network), dependencies),
        driver
    );

    served.unwrap();
    assert_eq!(
        response["error"]["data"]["code"], "internal_error",
        "{response}"
    );
    let messages = messages.lock();
    let [(register, sent), (unregister, removed)] = messages.as_slice() else {
        panic!("expected only registration and guarded removal, got {messages:?}");
    };
    assert_eq!(register, super::PEER_REGISTER);
    assert_eq!(unregister, super::PEER_UNREGISTER);
    assert_eq!(removed["crawl_id"], "failed-registration");
    assert!(sent["start_token"].is_string());
    assert_eq!(removed["expected_start_token"], sent["start_token"]);
    assert_eq!(removed["expected_created_at"], sent["created_at"]);
    assert_eq!(sent["report_domain_bytes"], 17);
    assert!(sent["start_params"]["settings"].get("crawl").is_none());
}

#[tokio::test]
async fn scale_up_unprepares_added_member_when_crawl_start_fails() {
    let unprepared = Arc::new(Mutex::new(Vec::<String>::new()));
    let unprepared_ext = Arc::clone(&unprepared);
    let saw_marker = Arc::new(Mutex::new(false));
    let saw_marker_rpc = Arc::clone(&saw_marker);

    let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::new(
        "lead",
        move |method, payload| {
            if method == super::PEER_PREPARE_MEMBER {
                return Ok(json!({ "ok": true, super::PREPARED_MARKER_CAPABILITY: true }));
            }
            if method == super::PEER_UNPREPARE_MEMBER {
                unprepared_ext
                    .lock()
                    .push(payload["run_id"].as_str().unwrap_or_default().to_owned());
                return Ok(json!({ "ok": true, "removed": true }));
            }
            if method == PEER_LIST_DOMAINS {
                return Ok(serde_json::to_value(ListDomainsResponse {
                    domains: vec!["alpha.test".to_owned()],
                })
                .expect("invariant: ListDomainsResponse encodes"));
            }
            Ok(json!({ "ok": true }))
        },
        move |method, payload| {
            if method == CRAWL_START.name {
                if payload["settings"]
                    .get(super::PARTITION_MEMBER_START_MARKER)
                    .and_then(Value::as_bool)
                    == Some(true)
                {
                    *saw_marker_rpc.lock() = true;
                }
                return Err(CallError::protocol(
                    ProtocolFailure::InternalError,
                    "simulated scale-up crawl.start failure",
                ));
            }
            Ok(running_progress_json("su-p0"))
        },
    ));

    let _ = run_on_member_added_fixture("su-crawl", "su-crawl-p0", peer).await;

    assert!(
        *saw_marker.lock(),
        "scale-up crawl.start must include PARTITION_MEMBER_START_MARKER"
    );
    assert_eq!(
        unprepared.lock().as_slice(),
        &["su-crawl-p1".to_owned()],
        "scale-up crawl.start failure must send partition.unprepare_member for the new Partition"
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "verifies fail-closed Phase 2 crawl.start (with marker and with registered partition run_id), valid marker stripping, and unaffected unpartitioned crawl.start against a real in-memory Engine"
)]
async fn phase2_crawl_start_fails_closed_when_prepared_missing_without_breaking_unpartitioned() {
    let env = TestEnv::new();
    let site = MemorySite::new(|_url: &Url| Page::html("<html><body>ok</body></html>"));
    let runtime = CrawlRuntime::new(site.tiers(), Sinks::new());
    let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::ok("worker-a"));
    let (engine, dependencies, extensions) =
        build_test_engine(&env, &runtime, Arc::clone(&peer), 99);
    let (network, dialer) = transport::in_memory();
    let home_dir = env.home().to_path_buf();

    let driver = async move {
        let (mut writer, mut lines) = connect_and_hello(dialer).await;

        let base_settings = || {
            json!({
                "crawl": { "scope": { "strategy": "all" } },
                "network": { "resolve": goodfetch_memory_site::resolve(["stay.test"]) },
                "politeness": { "sharing": "run", "domain": { "concurrency": 1, "delay": 0 } }
            })
        };

        // 1. Explicit Phase 2 marker with missing `prepared` MUST fail closed
        //    with retryable `run_busy` and never start an unpartitioned crawl.
        let mut marked_settings = base_settings();
        marked_settings
            .as_object_mut()
            .unwrap()
            .insert(super::PARTITION_MEMBER_START_MARKER.to_owned(), json!(true));
        let missing_marked = send_rpc(
            &mut writer,
            &mut lines,
            "2",
            "crawl.start",
            json!({
                "run_id": "missing-prep-p0",
                "seeds": [{ "url": "https://stay.test/1", "label": "page" }],
                "extraction": { "formats": { "text": true } },
                "settings": marked_settings,
            }),
        )
        .await;
        assert_eq!(
            missing_marked["error"]["data"]["code"],
            json!("run_busy"),
            "missing prepared with marker must fail closed with run_busy: {missing_marked}"
        );
        assert_eq!(
            missing_marked["error"]["data"]["retryable"],
            json!(true),
            "missing prepared failure must be retryable: {missing_marked}"
        );
        assert!(
            !home_dir.join("0.1/runs/missing-prep-p0").exists(),
            "failed-closed Phase 2 start must not create an unpartitioned run folder"
        );

        // 2. Registered Partition Run ID without `prepared` (even without
        //    marker) MUST also fail closed with `run_busy`.
        let reg_crawl = RunId::parse("reg-only").unwrap();
        let reg_part = RunId::parse("reg-only-p0").unwrap();
        let reg_map = PartitionMap::new(
            1,
            vec![PartitionSlot {
                partition: 0,
                member: "worker-a".to_owned(),
                run_id: reg_part.clone(),
                peer_address: "worker-a:9671".to_owned(),
            }],
        );
        let reg_handler = extensions
            .get(super::PEER_REGISTER)
            .cloned()
            .expect("register registered");
        let _ = reg_handler
            .handle(
                super::test_support::test_ext_ctx_with_peer(
                    "lead".to_owned(),
                    LeadEpoch::new(1),
                    peer,
                ),
                serde_json::to_value(PartitionedCrawlRecord {
                    crawl_id: reg_crawl,
                    map: reg_map,
                    created_at: 1,
                    start_token: None,
                    domain_keys: BTreeMap::new(),
                    report_domain_bytes: None,
                    start_params: None,
                    known_domains: BTreeSet::new(),
                    departed: Vec::new(),
                    incomplete_forwards: Vec::new(),
                    forwarding_settlements: Vec::new(),
                    report_budget_revision: 0,
                })
                .unwrap(),
            )
            .await
            .unwrap();
        let missing_known = send_rpc(
            &mut writer,
            &mut lines,
            "3",
            "crawl.start",
            json!({
                "run_id": reg_part.as_str(),
                "seeds": [{ "url": "https://stay.test/1", "label": "page" }],
                "extraction": { "formats": { "text": true } },
                "settings": base_settings(),
            }),
        )
        .await;
        assert_eq!(
            missing_known["error"]["data"]["code"],
            json!("run_busy"),
            "missing prepared for registered Partition run_id must fail closed: {missing_known}"
        );

        // 3. Valid prepared Partition WITH marker succeeds (marker stripped
        //    before settings validation).
        let valid_crawl = RunId::parse("valid-prep").unwrap();
        let valid_part = RunId::parse("valid-prep-p0").unwrap();
        let valid_map = PartitionMap::new(
            1,
            vec![PartitionSlot {
                partition: 0,
                member: "worker-a".to_owned(),
                run_id: valid_part.clone(),
                peer_address: "worker-a:9671".to_owned(),
            }],
        );
        let prep_handler = extensions
            .get(super::PEER_PREPARE_MEMBER)
            .cloned()
            .expect("prepare_member registered");
        let _ = prep_handler
            .handle(
                super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                serde_json::to_value(PreparedPartition {
                    crawl_id: valid_crawl,
                    partition: 0,
                    run_id: valid_part.clone(),
                    map: valid_map,
                    initial_seeds: vec![seed("https://stay.test/valid")],
                    initial_held_domains: Vec::new(),
                })
                .unwrap(),
            )
            .await
            .unwrap();
        let mut valid_settings = base_settings();
        valid_settings
            .as_object_mut()
            .unwrap()
            .insert(super::PARTITION_MEMBER_START_MARKER.to_owned(), json!(true));
        let valid_started = send_rpc(
            &mut writer,
            &mut lines,
            "4",
            "crawl.start",
            json!({
                "run_id": valid_part.as_str(),
                "seeds": [{ "url": "https://stay.test/valid", "label": "page" }],
                "extraction": { "formats": { "text": true } },
                "settings": valid_settings,
            }),
        )
        .await;
        assert!(
            valid_started.get("result").is_some(),
            "valid prepared start with marker must succeed: {valid_started}"
        );
        let _ = send_rpc(
            &mut writer,
            &mut lines,
            "4a",
            "run.abort",
            json!({ "run_id": valid_part.as_str() }),
        )
        .await;

        // 4. Ordinary unpartitioned crawl.start still succeeds normally.
        let unpart_started = send_rpc(
            &mut writer,
            &mut lines,
            "5",
            "crawl.start",
            json!({
                "run_id": "ordinary-unpartitioned",
                "seeds": [{ "url": "https://stay.test/plain", "label": "page" }],
                "extraction": { "formats": { "text": true } },
                "settings": base_settings(),
            }),
        )
        .await;
        assert!(
            unpart_started.get("result").is_some(),
            "ordinary unpartitioned crawl.start must succeed: {unpart_started}"
        );
        let _ = send_rpc(
            &mut writer,
            &mut lines,
            "5a",
            "run.abort",
            json!({ "run_id": "ordinary-unpartitioned" }),
        )
        .await;
    };

    let (served, ()) = tokio::join!(
        engine.run_attached(Network::InMemory(network), dependencies),
        driver
    );
    served.unwrap();
}

#[tokio::test]
async fn resolving_a_drained_owner_retries_a_refused_publication_without_advancing_again() {
    let fixture = ended_owner_resolve_fixture();
    *fixture.allow_drain.lock() = true;
    *fixture.allow_publish.lock() = false;
    let handler = ResolveForwardOwnerHandler(Arc::clone(&fixture.state));
    let resolve = || {
        handler.handle(
            fixture
                .state
                .test_peer_context("worker-a", LeadEpoch::new(1)),
            serde_json::to_value(ResolveForwardOwnerRequest {
                crawl_id: fixture.crawl_id.clone(),
                domain_key: "alpha.test".to_owned(),
                ended_partition: 1,
                known_map_epoch: 1,
            })
            .unwrap(),
        )
    };

    assert_eq!(
        resolve().await.unwrap_err().code(),
        ProtocolFailure::InternalError.name()
    );
    fixture.events.lock().clear();
    *fixture.allow_publish.lock() = true;
    let reply: ResolveForwardOwnerResponse =
        serde_json::from_value(resolve().await.unwrap()).unwrap();
    let map = reply.map.unwrap();

    assert_eq!(map.map_epoch, 2);
    assert_eq!(map.owner_of("alpha.test").partition, 0);
    let publications: Vec<_> = fixture
        .events
        .lock()
        .iter()
        .filter(|(method, _)| method == PEER_PUBLISH_MAP)
        .map(|(_, payload)| serde_json::from_value::<PublishMapRequest>(payload.clone()).unwrap())
        .collect();
    assert_eq!(publications.len(), map.slots.len());
    assert!(
        publications
            .iter()
            .all(|request| request.map == map && request.hold_incoming_domains.is_empty())
    );
    fixture.owner.stop().await;
}

/// Regression for #4478 (Disprove #208 #1): `admit_forwarded` must refuse
/// domains currently held incoming or draining out with retryable `RUN_BUSY`,
/// and admit them cleanly once unfenced or rolled back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admit_forwarded_refuses_held_incoming_and_draining_domains_with_run_busy() {
    let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::new(
        "lead",
        |_, _| Ok(json!({ "ok": true })),
        |_, _| Ok(json!({ "ok": true })),
    ));
    let crawl_id = RunId::parse("fence-admit-crawl").unwrap();
    let run_id = RunId::parse("fence-admit-p0").unwrap();
    let run_id_for_body = run_id.clone();

    with_live_partition(
        LivePartitionSpec {
            seed: 4478,
            crawl_id,
            partition: 0,
            member: "lead",
            run_id,
            map_epoch: 1,
            initial_seed_url: "https://stay.test/page-1",
            initial_held_domains: vec!["stay.test".to_owned()],
        },
        peer,
        move |mut session| async move {
            // 1. Initially held domain (`stay.test`) refuses forwarded links with RUN_BUSY.
            let initial_err = session
                .runtime
                .admit_forwarded(
                    &run_id_for_body,
                    vec![forwarded_seed("https://stay.test/fwd-1")],
                )
                .await
                .expect_err("initial held_incoming domain must refuse admit_forwarded");
            assert_eq!(initial_err.code(), goodfetch_protocol::run::RUN_BUSY.name);
            assert!(initial_err.retryable());

            // 2. Dynamically held domain (`held.test`) refuses until unfenced.
            session
                .runtime
                .hold_incoming_domains(&run_id_for_body, vec!["held.test".to_owned()])
                .await
                .unwrap();
            let held_err = session
                .runtime
                .admit_forwarded(
                    &run_id_for_body,
                    vec![forwarded_seed("https://held.test/fwd-1")],
                )
                .await
                .expect_err("held_incoming domain must refuse admit_forwarded");
            assert_eq!(held_err.code(), goodfetch_protocol::run::RUN_BUSY.name);
            assert!(held_err.retryable());

            session
                .runtime
                .unfence_domains(&run_id_for_body, vec!["held.test".to_owned()])
                .await
                .unwrap();
            let admitted = session
                .runtime
                .admit_forwarded(
                    &run_id_for_body,
                    vec![forwarded_seed("https://held.test/fwd-1")],
                )
                .await
                .expect("unfenced domain must accept admit_forwarded");
            assert_eq!(admitted, 1);

            // 3. Draining-out domain (`moving.test`) refuses until rolled back.
            session
                .fence_and_admit(
                    &run_id_for_body,
                    "moving.test",
                    "https://moving.test/page-1",
                )
                .await;
            let _ = session
                .runtime
                .fence_and_drain_domains(&run_id_for_body, vec!["moving.test".to_owned()])
                .await
                .unwrap();
            let draining_err = session
                .runtime
                .admit_forwarded(
                    &run_id_for_body,
                    vec![forwarded_seed("https://moving.test/fwd-2")],
                )
                .await
                .expect_err("draining_out domain must refuse admit_forwarded");
            assert_eq!(draining_err.code(), goodfetch_protocol::run::RUN_BUSY.name);
            assert!(draining_err.retryable());

            session
                .runtime
                .rollback_drained_domains(&run_id_for_body, vec!["moving.test".to_owned()])
                .await
                .unwrap();
            let admitted_after_rollback = session
                .runtime
                .admit_forwarded(
                    &run_id_for_body,
                    vec![forwarded_seed("https://moving.test/fwd-2")],
                )
                .await
                .expect("rolled-back domain must accept admit_forwarded");
            assert_eq!(admitted_after_rollback, 1);

            session.abort_run(&run_id_for_body).await;
        },
    )
    .await;
}

struct EndedOwnerResolveFixture {
    env: TestEnv,
    _peer: Arc<dyn GroupPeer>,
    owner: Arc<TaskOwner>,
    state: Arc<State>,
    crawl_id: RunId,
    allow_drain: Arc<Mutex<bool>>,
    allow_publish: Arc<Mutex<bool>>,
    events: Arc<Mutex<Vec<(String, Value)>>>,
}

fn ended_owner_resolve_fixture() -> EndedOwnerResolveFixture {
    let env = TestEnv::new();
    let (owner, store) = inline_store(&env);
    let version = ProductVersion::parse("0.1.0").unwrap();
    let state = Arc::new(State::new(CrawlRuntime::default()));

    let crawl_id = RunId::parse("ended-owner-order-crawl").unwrap();
    let p0_id = RunId::parse("ended-owner-order-p0").unwrap();
    let p1_id = RunId::parse("ended-owner-order-p1").unwrap();
    let mut map = PartitionMap::new(
        1,
        vec![
            PartitionSlot {
                partition: 0,
                member: "worker-a".to_owned(),
                run_id: p0_id.clone(),
                peer_address: "worker-a:9671".to_owned(),
            },
            PartitionSlot {
                partition: 1,
                member: "worker-b".to_owned(),
                run_id: p1_id,
                peer_address: "worker-b:9672".to_owned(),
            },
        ],
    );
    map.domain_overrides.insert("alpha.test".to_owned(), 1);
    state.cache_record(PartitionedCrawlRecord {
        known_domains: BTreeSet::from(["alpha.test".to_owned()]),
        ..PartitionedCrawlRecord::from_map(crawl_id.clone(), map, 1)
    });

    let allow_drain = Arc::new(Mutex::new(false));
    let allow_drain_peer = Arc::clone(&allow_drain);
    let allow_publish = Arc::new(Mutex::new(true));
    let publish_peer = Arc::clone(&allow_publish);
    let events = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let events_peer = Arc::clone(&events);
    let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::new(
        "lead",
        move |method, payload| {
            events_peer
                .lock()
                .push((method.to_owned(), payload.clone()));
            if method == PEER_PUBLISH_MAP && !*publish_peer.lock() {
                return Err(CallError::protocol(
                    ProtocolFailure::InternalError,
                    "peer refused publication",
                ));
            }
            if method == PEER_DRAIN_DOMAINS {
                let handed_off = if *allow_drain_peer.lock() {
                    vec!["alpha.test".to_owned()]
                } else {
                    Vec::new()
                };
                return Ok(serde_json::to_value(DrainDomainsResponse { handed_off }).unwrap());
            }
            Ok(json!({ "ok": true }))
        },
        move |method, params| {
            if method == RUN_PROGRESS_READ.name {
                let run_id = params["run_id"].as_str().unwrap_or_default();
                let mut progress = running_progress_json(run_id);
                if run_id != p0_id.as_str() {
                    progress["lifecycle"] = json!("finished");
                }
                return Ok(progress);
            }
            Ok(json!({ "ok": true }))
        },
    ));
    let run_index = RunIndex::of(
        env.home().join("0.1").join("run-index.sqlite"),
        &version,
        None,
        Arc::clone(&owner),
    );
    state.bind_host(GroupHostHandles::new(
        run_index,
        Clock::system(),
        TaskStarter::clone(&owner),
        Some(Arc::downgrade(&peer)),
        vec![store],
    ));
    EndedOwnerResolveFixture {
        env,
        _peer: peer,
        owner,
        state,
        crawl_id,
        allow_drain,
        allow_publish,
        events,
    }
}

#[tokio::test]
async fn an_ended_owner_is_not_replaced_until_the_new_map_is_durable() {
    let fixture = ended_owner_resolve_fixture();
    let id = &fixture.crawl_id;
    let store = UserStore::open(
        fixture.env.folder().join(crate::store::STORE.file()),
        &crate::store::STORE,
        None,
        Arc::clone(&fixture.owner),
    );
    store
        .write(|db| {
            db.execute_batch(
                "CREATE TRIGGER refuse_map BEFORE INSERT ON partitioned_crawls
         BEGIN SELECT RAISE(ABORT, 'write refused'); END;",
            )
        })
        .await
        .unwrap();
    *fixture.allow_drain.lock() = true;
    let handler = ResolveForwardOwnerHandler(Arc::clone(&fixture.state));
    let resolve = || {
        handler.handle(
            fixture
                .state
                .test_peer_context("worker-a", LeadEpoch::new(1)),
            serde_json::to_value(ResolveForwardOwnerRequest {
                crawl_id: id.clone(),
                domain_key: "alpha.test".to_owned(),
                ended_partition: 1,
                known_map_epoch: 1,
            })
            .unwrap(),
        )
    };
    assert_eq!(
        resolve().await.unwrap_err().code(),
        ProtocolFailure::InternalError.name()
    );
    assert!(
        fixture
            .events
            .lock()
            .iter()
            .all(|(m, _)| m != PEER_PUBLISH_MAP)
    );
    store
        .write(|db| db.execute_batch("DROP TRIGGER refuse_map"))
        .await
        .unwrap();
    let answer: ResolveForwardOwnerResponse =
        serde_json::from_value(resolve().await.unwrap()).unwrap();

    let saved = crate::store::load_record(&store, id)
        .await
        .unwrap()
        .expect("map was committed");
    assert_eq!(saved.map.map_epoch, 2);
    assert_eq!(answer.map, Some(saved.map));
    assert!(
        fixture
            .events
            .lock()
            .iter()
            .any(|(m, _)| m == PEER_PUBLISH_MAP)
    );
    fixture.owner.stop().await;
}

/// Regression for #4478 (Disprove #208 #1): `ResolveForwardOwnerHandler` must
/// drain the ended owner to the live target BEFORE committing/broadcasting
/// `new_map`, omit `map` on `handoff_unavailable` without bumping `map_epoch`
/// or broadcasting `publish_map`, and broadcast `publish_map` with empty
/// `hold_incoming_domains` only after the drain succeeds.
#[tokio::test]
async fn resolve_forward_owner_drains_before_publishing_map_and_omits_map_on_unavailable() {
    let EndedOwnerResolveFixture {
        env: _env,
        _peer: peer,
        owner,
        state,
        crawl_id,
        allow_drain,
        allow_publish: _allow_publish,
        events,
    } = ended_owner_resolve_fixture();
    let handler = ResolveForwardOwnerHandler(Arc::clone(&state));
    let req = ResolveForwardOwnerRequest {
        crawl_id: crawl_id.clone(),
        domain_key: "alpha.test".to_owned(),
        ended_partition: 1,
        known_map_epoch: 1,
    };

    let raw_fail = handler
        .handle(
            super::test_support::test_ext_ctx_with_peer(
                "worker-a".to_owned(),
                LeadEpoch::new(1),
                Arc::clone(&peer),
            ),
            serde_json::to_value(&req).unwrap(),
        )
        .await
        .unwrap();
    let resp_fail: ResolveForwardOwnerResponse = serde_json::from_value(raw_fail).unwrap();
    assert!(resp_fail.owner.is_none());
    assert!(resp_fail.map.is_none());
    assert_eq!(
        resp_fail.reason,
        Some(ResolveForwardOwnerReason::HandoffUnavailable)
    );
    assert_eq!(state.get_known(&crawl_id).unwrap().map.map_epoch, 1);
    assert!(events.lock().iter().all(|(m, _)| m != PEER_PUBLISH_MAP));

    events.lock().clear();
    *allow_drain.lock() = true;
    let raw_ok = handler
        .handle(
            super::test_support::test_ext_ctx_with_peer(
                "worker-a".to_owned(),
                LeadEpoch::new(1),
                Arc::clone(&peer),
            ),
            serde_json::to_value(&req).unwrap(),
        )
        .await
        .unwrap();
    let resp_ok: ResolveForwardOwnerResponse = serde_json::from_value(raw_ok).unwrap();
    assert_eq!(resp_ok.owner.as_ref().map(|s| s.partition), Some(0));
    assert!(resp_ok.reason.is_none());
    let published_map = resp_ok.map.expect("successful drain returns new map");
    assert_eq!(published_map.map_epoch, 2);
    assert_eq!(published_map.owner_of("alpha.test").partition, 0);

    let recorded = events.lock().clone();
    let first_drain_idx = recorded
        .iter()
        .position(|(m, _)| m == PEER_DRAIN_DOMAINS)
        .expect("drain_domains must be sent");
    let first_publish_idx = recorded
        .iter()
        .position(|(m, _)| m == PEER_PUBLISH_MAP)
        .expect("publish_map must be broadcast after drain succeeds");
    assert!(first_drain_idx < first_publish_idx);
    for (method, payload) in &recorded {
        if method == PEER_PUBLISH_MAP {
            let pub_req: PublishMapRequest = serde_json::from_value(payload.clone()).unwrap();
            assert_eq!(pub_req.hold_incoming_domains, Vec::<String>::new());
        }
    }

    owner.stop().await;
}

fn local_busy_map_and_item(
    local_run_id: &RunId,
    remote_run_id: RunId,
) -> (PartitionMap, RoutedCrawlRequest) {
    let mut map_e2 = PartitionMap::new(
        2,
        vec![
            PartitionSlot {
                partition: 0,
                member: "lead".to_owned(),
                run_id: local_run_id.clone(),
                peer_address: "lead:9671".to_owned(),
            },
            PartitionSlot {
                partition: 1,
                member: "worker-b".to_owned(),
                run_id: remote_run_id,
                peer_address: "worker-b:9672".to_owned(),
            },
        ],
    );
    map_e2.domain_overrides.insert("local.test".to_owned(), 0);
    let item = RoutedCrawlRequest {
        request: forwarded_seed("https://local.test/reclassified-1"),
        domain_key: "local.test".to_owned(),
        target_partition: 1,
        map_epoch: 1,
    };
    (map_e2, item)
}

/// The owner Partition of every forwarded link, reached as `member`. It
/// accepts each link once and records how many links a batch offered and how
/// many of them it did not hold yet.
pub(super) fn deduplicating_owner(
    member: &str,
    exchanges: Arc<Mutex<Vec<(usize, usize)>>>,
    reports: Arc<Mutex<Vec<Value>>>,
) -> Arc<dyn GroupPeer> {
    observing_owner(member, exchanges, reports).0
}

pub(super) fn observing_owner(
    member: &str,
    exchanges: Arc<Mutex<Vec<(usize, usize)>>>,
    reports: Arc<Mutex<Vec<Value>>>,
) -> (Arc<dyn GroupPeer>, tokio::sync::watch::Receiver<usize>) {
    use crate::forwarding::{ForwardLinksRequest, ForwardLinksResponse, PEER_FORWARD_LINKS};
    use crate::handoff::PEER_REPORT_INCOMPLETE_FORWARD;

    let (observed, acknowledgements) = tokio::sync::watch::channel(0);
    let held = Mutex::new(BTreeSet::new());
    let peer = ScriptedPeer::with_lead(
        member,
        move |method, payload| {
            assert_eq!(method, PEER_FORWARD_LINKS);
            let request: ForwardLinksRequest = serde_json::from_value(payload.clone()).unwrap();
            let offered = request.links.len();
            let mut held = held.lock();
            let before = held.len();
            held.extend(request.links.into_iter().map(|link| link.request.url));
            let accepted = held.len() - before;
            exchanges.lock().push((offered, accepted));
            observed.send_modify(|count| *count += 1);
            Ok(serde_json::to_value(ForwardLinksResponse {
                accepted,
                rerouted: 0,
                credits_granted: request.credits_requested,
                current_map_epoch: request.partition_map_epoch,
            })
            .unwrap())
        },
        move |method, payload| {
            assert!(matches!(
                method,
                PEER_REPORT_INCOMPLETE_FORWARD | crate::handoff::PEER_FORWARD_RECOVERED
            ));
            reports.lock().push(payload.clone());
            Ok(json!({ "ok": true }))
        },
        |_, _| unreachable!("forwarding uses only peer extensions"),
    );
    (Arc::new(peer), acknowledgements)
}

/// Leaves `links` durable in the forward outbox of `folder` the way a
/// replaced worker does, then has SQLite refuse to delete their second row.
/// The first row is deleted before the refusal, so a batch committed in part
/// would lose it.
pub(super) async fn durable_links_with_refused_delete(
    folder: &Path,
    owner: &goodfetch_engine::tasks::TaskStarter,
    predecessor: super::forwarder::PreparedForwarder,
    links: Vec<RoutedCrawlRequest>,
) -> tokio::sync::watch::Receiver<bool> {
    use goodfetch_crawl::partition::PartitionRouter as _;

    predecessor.router().forward(links);
    let mut exited = predecessor.handle().cancel_for_replacement();
    predecessor.spawn(None);
    exited.wait_for(|&done| done).await.unwrap();
    let path = folder.join(super::forwarder::outbox::FORWARD_OUTBOX_FILE);
    owner
        .blocking_threads()
        .run(move || {
            Connection::open(path)
                .unwrap()
                .execute_batch(
                    "CREATE TRIGGER refuse_delete BEFORE DELETE ON pending_forwards
                     WHEN OLD.seq = 2 BEGIN SELECT RAISE(ABORT, 'delete refused'); END;",
                )
                .unwrap();
        })
        .await;
    exited
}

/// The local Partition admits two recovered links whose outbox rows SQLite
/// then refuses to delete. They are delivered, so forwarding ends reporting
/// only the link still pending for another Partition, without offering it.
#[tokio::test]
async fn failed_outbox_delete_after_local_admission_reports_only_the_link_still_pending() {
    use super::forwarder::{
        DEFAULT_FORWARD_DELIVERY_DEADLINE, ForwardDurabilityPolicy, ForwarderTarget,
        prepare_forwarder,
    };
    use crate::handoff::ReportIncompleteForwardRequest;
    use crate::store::ForwardingIncompleteReason;
    use crate::sync::RwLock;
    use goodfetch_frontier::DomainKeys;
    use goodfetch_protocol::foxhound::crawl::PARTITION_FORWARD_INCOMPLETE;

    let crawl_id = RunId::parse("local-delete").unwrap();
    let run_id = RunId::parse("local-delete-p0").unwrap();
    with_live_partition(
        LivePartitionSpec {
            seed: 4480,
            crawl_id: crawl_id.clone(),
            partition: 0,
            member: "lead",
            run_id: run_id.clone(),
            map_epoch: 1,
            initial_seed_url: "https://stay.test/page-1",
            initial_held_domains: vec!["stay.test".to_owned()],
        },
        Arc::new(ScriptedPeer::ok("lead")),
        move |mut session| async move {
            let env = TestEnv::new();
            let owner = TaskOwner::root(BlockingPolicy::Inline);
            let (store_owner, store) = inline_store(&env);
            let state = Arc::new(State::new(session.runtime.clone()));
            state.bind_store(store.clone());
            let record = registered_crawl(&state, crawl_id.as_str());
            crate::store::save_record(&store, record).await.unwrap();
            let (mut map, local) =
                local_busy_map_and_item(&run_id, RunId::parse("local-delete-p1").unwrap());
            map.domain_overrides.insert("away.test".to_owned(), 1);
            let also_local = RoutedCrawlRequest {
                request: forwarded_seed("https://local.test/reclassified-2"),
                ..local.clone()
            };
            let away = RoutedCrawlRequest {
                request: forwarded_seed("https://away.test/page-1"),
                domain_key: "away.test".to_owned(),
                ..local.clone()
            };
            let exchanges = Arc::new(Mutex::new(Vec::new()));
            let reports = Arc::new(Mutex::new(Vec::new()));
            let peer = deduplicating_owner("lead", Arc::clone(&exchanges), Arc::clone(&reports));
            let prepare = || {
                prepare_forwarder(
                    ForwarderTarget {
                        crawl_id: crawl_id.clone(),
                        local_partition: 0,
                        local_run_id: run_id.clone(),
                        map: Arc::new(RwLock::new(Arc::new(map.clone()))),
                        domain_keys: Arc::new(DomainKeys::default()),
                        run_folder: Some(env.folder().to_path_buf()),
                        durability: ForwardDurabilityPolicy::default(),
                        delivery_deadline: DEFAULT_FORWARD_DELIVERY_DEADLINE,
                    },
                    Arc::clone(&state),
                    Arc::clone(&peer),
                    (*owner).clone(),
                    Clock::system(),
                )
            };
            let links = vec![local, also_local, away];
            let exited =
                durable_links_with_refused_delete(env.folder(), &owner, prepare(), links).await;
            let successor = prepare();
            let handle = Arc::clone(successor.handle());

            successor.spawn(Some(exited));
            owner.wait().await;

            let persisted = crate::store::load_record(&store, &crawl_id)
                .await
                .unwrap()
                .unwrap();
            session.abort_run(&run_id).await;
            store_owner.stop().await;
            assert_eq!(*exchanges.lock(), []);
            let failure = handle.status().incomplete.unwrap();
            assert_eq!(failure.code, PARTITION_FORWARD_INCOMPLETE.name);
            let reason = ForwardingIncompleteReason::OutboxSpillFailed;
            assert_eq!(failure.reason, reason);
            assert_eq!(failure.source_partition, 0);
            assert_eq!(failure.source_run_id, run_id);
            assert_eq!(failure.undelivered_count, 1);
            assert_eq!(failure.domains, ["away.test"]);
            let reports = reports.lock();
            assert_eq!(reports.len(), 1);
            let report: ReportIncompleteForwardRequest =
                serde_json::from_value(reports[0].clone()).unwrap();
            assert_eq!(report.crawl_id, crawl_id);
            assert_eq!(report.record, failure);
            assert_eq!(persisted.incomplete_forwards, [failure]);
        },
    )
    .await;
}

/// Regression for #4478 (Disprove #208 #1): when links reclassify onto
/// `local_partition` while that domain is temporarily fenced (`held_incoming`),
/// `admit_local_reclassified` receives `RUN_BUSY` and must retry until unfenced
/// instead of terminating with `no_live_owner`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_reclassified_run_busy_retries_until_unfenced() {
    use super::forwarder::outbox::ForwardOutbox;
    use super::forwarder::{
        DrainOutcome, ForwardDurabilityPolicy, ForwarderDrainContext, ForwarderTarget,
        drain_outbound_windows,
    };
    use crate::sync::RwLock;
    use goodfetch_frontier::DomainKeys;

    let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::ok("lead"));
    let crawl_id = RunId::parse("local-busy-crawl").unwrap();
    let local_run_id = RunId::parse("local-busy-p0").unwrap();
    let remote_run_id = RunId::parse("local-busy-p1").unwrap();
    let (crawl_for_body, local_for_body, peer_for_body) =
        (crawl_id.clone(), local_run_id.clone(), Arc::clone(&peer));

    with_live_partition(
        LivePartitionSpec {
            seed: 4479,
            crawl_id,
            partition: 0,
            member: "lead",
            run_id: local_run_id,
            map_epoch: 1,
            initial_seed_url: "https://stay.test/page-1",
            initial_held_domains: vec!["stay.test".to_owned(), "local.test".to_owned()],
        },
        peer,
        move |mut session| async move {
            let env = TestEnv::new();
            let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
            let (map_e2, item) = local_busy_map_and_item(&local_for_body, remote_run_id);
            let policy = ForwardDurabilityPolicy::default();
            let target = ForwarderTarget {
                crawl_id: crawl_for_body,
                local_partition: 0,
                local_run_id: local_for_body.clone(),
                map: Arc::new(RwLock::new(Arc::new(map_e2.clone()))),
                domain_keys: Arc::new(DomainKeys::default()),
                run_folder: Some(env.folder().to_path_buf()),
                durability: policy,
                delivery_deadline: Duration::from_secs(5),
            };
            let mut outbox = ForwardOutbox::new(
                target.run_folder.as_deref(),
                policy,
                owner.blocking_threads(),
            );
            let (handle, mut cancel_rx) =
                idle_forwarder(target.crawl_id.clone(), local_for_body.clone());
            let state = Arc::new(State::new(session.runtime.clone()));
            let (tx, mut rx) = tokio::sync::mpsc::channel(4);
            tx.send(vec![item]).await.unwrap();

            let (rt_unfence, id_unfence, clock) = (
                session.runtime.clone(),
                local_for_body.clone(),
                Clock::system(),
            );
            owner.spawn(async move {
                clock.sleep(Duration::from_millis(120)).await;
                rt_unfence
                    .unfence_domains(&id_unfence, vec!["local.test".to_owned()])
                    .await
                    .unwrap();
            });
            let starter = goodfetch_engine::tasks::TaskStarter::clone(&owner);
            let mut ctx = ForwarderDrainContext {
                target: &target,
                state: &state,
                runtime: &session.runtime,
                peer: &peer_for_body,
                clock: &clock,
                starter: &starter,
                handle: &handle,
                stop_rx: &mut cancel_rx,
            };
            let outcome = tokio::time::timeout(
                Duration::from_secs(5),
                drain_outbound_windows(&mut outbox, &mut rx, &mut ctx),
            )
            .await
            .expect("drain_outbound_windows must finish after unfence");
            owner.stop().await;

            assert_eq!(outcome, DrainOutcome::Drained);
            assert!(handle.status().incomplete.is_none());
            session.abort_run(&local_for_body).await;
        },
    )
    .await;
}

/// Regression for #4512 (Review #207 #1, Disprove #208 #4): once the bounded
/// member-addition reconciler exhausts `RECONCILE_MAX_ATTEMPTS` and exits while
/// `pending_added_handoffs` remains non-empty, a subsequent peer withdrawal via
/// `RemoveMemberMapHandler` or `on_member_removed` MUST respawn reconciliation
/// and clear the withdrawn-target pending handoff instead of stalling forever.
#[rstest::rstest]
#[case::on_member_removed(false)]
#[case::remove_member_map_handler(true)]
#[tokio::test(start_paused = true)]
async fn post_exhaustion_member_removal_respawns_added_handoff_reconciler(
    #[case] use_remove_handler: bool,
) {
    let env = TestEnv::new();
    let (owner, store) = inline_store(&env);
    let version = ProductVersion::parse("0.1.0").unwrap();
    let clock = Clock::system();
    let crawl_id = RunId::parse(if use_remove_handler {
        "reconcile-respawn-handler"
    } else {
        "reconcile-respawn-hook"
    })
    .unwrap();
    let p0 = RunId::parse(&format!("{crawl_id}-p0")).unwrap();
    let p1 = RunId::parse(&format!("{crawl_id}-p1")).unwrap();
    let map_e2 = PartitionMap::new(
        2,
        vec![
            PartitionSlot {
                partition: 0,
                member: "lead".to_owned(),
                run_id: p0.clone(),
                peer_address: "lead:9671".to_owned(),
            },
            PartitionSlot {
                partition: 1,
                member: "worker-b".to_owned(),
                run_id: p1.clone(),
                peer_address: "worker-b:9672".to_owned(),
            },
        ],
    );

    let withdrawn_drain_seen = Arc::new(Mutex::new(false));
    let withdrawn_drain_for_peer = Arc::clone(&withdrawn_drain_seen);
    let transient_drain_attempts = Arc::new(Mutex::new(0usize));
    let transient_drain_for_peer = Arc::clone(&transient_drain_attempts);
    let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::new(
        "lead",
        move |method, payload| {
            if method == PEER_DRAIN_DOMAINS {
                let req: DrainDomainsRequest = serde_json::from_value(payload.clone()).unwrap();
                if req.reconcile_withdrawn_target {
                    *withdrawn_drain_for_peer.lock() = true;
                    let domains: Vec<String> =
                        req.moves.into_iter().map(|m| m.domain_key).collect();
                    return Ok(serde_json::to_value(DrainDomainsResponse {
                        handed_off: domains,
                    })
                    .unwrap());
                }
                *transient_drain_for_peer.lock() += 1;
                return Err(CallError::protocol(
                    ProtocolFailure::InternalError,
                    "transient drain failure",
                ));
            }
            Ok(json!({ "ok": true }))
        },
        |method, params| {
            if method == RUN_PROGRESS_READ.name {
                let run_id = params["run_id"].as_str().unwrap_or_default();
                return Ok(running_progress_json(run_id));
            }
            Ok(json!({ "ok": true }))
        },
    ));

    let run_index = RunIndex::of(
        env.home().join("0.1").join("run-index.sqlite"),
        &version,
        None,
        Arc::clone(&owner),
    );
    let state = Arc::new(State::new(CrawlRuntime::default()));
    let ctx = GroupMembershipContext {
        peer: Arc::clone(&peer),
        home: Home::new(env.home().to_path_buf()),
        product_version: version.clone(),
        task_starter: goodfetch_engine::tasks::TaskStarter::clone(&owner),
        run_index: run_index.clone(),
        clock,
    };
    state.bind_store(store);
    state.remember_membership_context(&ctx).await.unwrap();
    state.cache_record(PartitionedCrawlRecord {
        crawl_id: crawl_id.clone(),
        map: map_e2,
        created_at: 100,
        start_token: None,
        domain_keys: BTreeMap::new(),
        report_domain_bytes: None,
        start_params: None,
        known_domains: BTreeSet::from(["alpha.test".to_owned()]),
        departed: Vec::new(),
        incomplete_forwards: Vec::new(),
        forwarding_settlements: Vec::new(),
        report_budget_revision: 0,
    });
    let pending_item = DomainMove {
        domain_key: "alpha.test".to_owned(),
        from_partition: 0,
        from_member: "lead".to_owned(),
        from_run_id: p0.clone(),
        to_partition: 1,
        to_member: "worker-b".to_owned(),
        to_run_id: p1.clone(),
        to_peer_address: "worker-b:9672".to_owned(),
        map_epoch: 2,
    };
    persist_record(&state, &crawl_id).await.unwrap();
    state
        .commit_known_record(&crawl_id, move |_, pending| {
            pending.domains.push(pending_item);
        })
        .await
        .unwrap();
    super::handoff::resume_publications(&state);
    assert!(
        state.reconcilers.lock().active.contains_key(&crawl_id),
        "resume_publications must spawn the added-handoff reconciler"
    );

    // Advance paused virtual time long enough for all 40 attempts to exhaust.
    for _ in 0..80 {
        tokio::time::advance(Duration::from_millis(300)).await;
        tokio::task::yield_now().await;
        if !state.reconcilers.lock().active.contains_key(&crawl_id) {
            break;
        }
    }
    assert!(
        !state.reconcilers.lock().active.contains_key(&crawl_id),
        "reconciler should have exited after exhausting RECONCILE_MAX_ATTEMPTS"
    );
    assert_eq!(
        *transient_drain_attempts.lock(),
        40,
        "reconciler should have executed all 40 transient drain attempts before retiring"
    );
    assert_eq!(
        state.pending_added_handoffs(&crawl_id).domains.len(),
        1,
        "exhausted pending handoff remains fenced until membership changes"
    );

    // Now withdraw `worker-b` via either `RemoveMemberMapHandler` or `on_member_removed`.
    if use_remove_handler {
        let handler = RemoveMemberMapHandler(Arc::clone(&state));
        handler
            .handle(
                state.test_peer_context("worker-b", LeadEpoch::new(1)),
                serde_json::to_value(RemoveMemberMapRequest {
                    crawl_id: crawl_id.clone(),
                    member: "worker-b".to_owned(),
                    moving_domains: vec!["alpha.test".to_owned()],
                    hold_by_member: BTreeMap::new(),
                    confirm_fenced: Vec::new(),
                    from_removal_drain: true,
                })
                .unwrap(),
            )
            .await
            .unwrap();
    } else {
        let hook = PartitionMembershipHook(Arc::clone(&state));
        hook.on_member_removed("worker-b".to_owned(), ctx).await;
    }

    // Advance virtual time so the respawned reconciler runs.
    for _ in 0..10 {
        tokio::time::advance(Duration::from_millis(100)).await;
        tokio::task::yield_now().await;
        if state.pending_added_handoffs(&crawl_id).is_empty() {
            break;
        }
    }
    assert!(
        *withdrawn_drain_seen.lock(),
        "post-exhaustion withdrawal (use_remove_handler={use_remove_handler}) must trigger withdrawn-target drain"
    );
    assert!(
        state.pending_added_handoffs(&crawl_id).is_empty(),
        "post-exhaustion withdrawal (use_remove_handler={use_remove_handler}) must clear pending_added_handoffs"
    );

    owner.stop().await;
}

/// Regression for #4512 (Disprove #208 #4): `try_finish_reconciler` must refuse
/// to retire an active reconciler when a concurrent wake bumped `seq` OR when
/// new `pending_added_handoffs` arrived between the sweep and retirement, so
/// newly queued handoffs are never stranded without a running reconciler.
#[tokio::test]
async fn try_finish_reconciler_refuses_retire_when_new_work_or_wake_arrives() {
    let state = Arc::new(State::new(CrawlRuntime::default()));
    let crawl_id = RunId::parse("reconcile-race-crawl").unwrap();
    let p0 = RunId::parse("reconcile-race-crawl-p0").unwrap();
    let p1 = RunId::parse("reconcile-race-crawl-p1").unwrap();
    let pending = DomainMove {
        domain_key: "beta.test".to_owned(),
        from_partition: 0,
        from_member: "lead".to_owned(),
        from_run_id: p0,
        to_partition: 1,
        to_member: "worker-b".to_owned(),
        to_run_id: p1,
        to_peer_address: "worker-b:9672".to_owned(),
        map_epoch: 2,
    };

    let (reconciler_id, rx) = state
        .ensure_reconciler_channel(&crawl_id)
        .expect("initial reconciler channel created");
    let super::ReconcileControl::Active(seq1) = *rx.borrow() else {
        panic!("expected Active initial state");
    };

    // Case 1: New pending handoff recorded BEFORE `ensure_reconciler_channel`
    // wakes the channel (`seq` is still `seq1`), non-exhausted retire MUST NOT
    // remove the active reconciler.
    state.cache_rebalance(
        &crawl_id,
        PendingRebalance {
            deferred: BTreeSet::new(),
            publication: None,
            domains: vec![pending.clone()],
        },
    );
    assert!(
        !state.try_finish_reconciler(&crawl_id, reconciler_id, seq1, false),
        "must not retire while new pending_added_handoffs exist"
    );
    assert!(state.reconcilers.lock().active.contains_key(&crawl_id));

    // Case 2: Concurrent `ensure_reconciler_channel` wakes the channel (`seq`
    // advances past `seq1`), both non-exhausted and exhausted retires at `seq1`
    // MUST return false so the running task loops again.
    assert!(state.ensure_reconciler_channel(&crawl_id).is_none());
    state.clear_pending_added_handoffs(&crawl_id);
    assert!(
        !state.try_finish_reconciler(&crawl_id, reconciler_id, seq1, false),
        "must not retire when seq advanced past observed_seq"
    );
    assert!(
        !state.try_finish_reconciler(&crawl_id, reconciler_id, seq1, true),
        "exhausted retire must also yield when concurrent wake advanced seq"
    );

    // Case 3: Once the reconciler observes the latest seq and pending is empty,
    // retirement succeeds cleanly and frees the slot for future spawns.
    let super::ReconcileControl::Active(seq2) = *rx.borrow() else {
        panic!("expected Active woken state");
    };
    assert_ne!(seq2, seq1);
    assert!(state.try_finish_reconciler(&crawl_id, reconciler_id, seq2, false));
    assert!(!state.reconcilers.lock().active.contains_key(&crawl_id));
}

/// Regression for #4512 (Disprove #208 #4): `ActivateDomainHandler` MUST NOT
/// unfence a withdrawn source when `!is_acked` (preserving `runs adopt` and
/// `NoConcurrentFetch`), MUST unfence once acked, and MUST NOT let an older
/// `map_epoch` activation lift a newer epoch's `held_incoming` fence.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "exercises unacked withdrawn-source refusal, acked activation, and newer-epoch held_incoming protection in one live Partition"
)]
async fn activate_domain_guards_unacked_withdrawn_source_and_newer_held_incoming() {
    let crawl_id = RunId::parse("act-guard-crawl").unwrap();
    let target_run_id = RunId::parse("act-guard-p1").unwrap();
    let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::ok("worker-b"));

    with_live_partition(
        LivePartitionSpec {
            seed: 4512,
            crawl_id: crawl_id.clone(),
            partition: 1,
            member: "worker-b",
            run_id: target_run_id.clone(),
            map_epoch: 2,
            initial_seed_url: "https://stay.test/page-1",
            initial_held_domains: vec!["stay.test".to_owned(), "moving.test".to_owned()],
        },
        peer,
        move |mut session| async move {
            let activate_handler = session.extension(PEER_ACTIVATE_DOMAIN);
            let handoff_handler = session.extension(PEER_HANDOFF_DOMAIN);
            let publish_handler = session.extension(PEER_PUBLISH_MAP);

            // 1. Withdrawn source with NO prior handoff ack MUST NOT unfence.
            let activate_withdrawn_req = serde_json::to_value(ActivateDomainRequest {
                crawl_id: crawl_id.clone(),
                from_member: "worker-a".to_owned(),
                from_partition: 0,
                target_run_id: target_run_id.clone(),
                member: "worker-b".to_owned(),
                domain_key: "moving.test".to_owned(),
                map_epoch: 2,
                reconcile_withdrawn_source: true,
            })
            .unwrap();
            let unacked_resp = activate_handler
                .handle(
                    super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                    activate_withdrawn_req.clone(),
                )
                .await
                .unwrap();
            assert_eq!(unacked_resp.get("ok"), Some(&json!(true)));
            assert_eq!(
                unacked_resp.get("activated"),
                Some(&json!(false)),
                "unacked withdrawn-source activation must return activated=false: {unacked_resp}"
            );
            let still_fenced = session
                .runtime
                .admit_forwarded(
                    &target_run_id,
                    vec![forwarded_seed("https://moving.test/fwd-1")],
                )
                .await
                .expect_err("moving.test must remain fenced when withdrawn source was never acked");
            assert_eq!(still_fenced.code(), goodfetch_protocol::run::RUN_BUSY.name);

            // 2. Once `PEER_HANDOFF_DOMAIN` is acked, withdrawn-source activation unfences.
            let ack: HandoffDomainResponse = serde_json::from_value(
                handoff_handler
                    .handle(
                        super::test_support::test_ext_ctx("worker-a".to_owned(), LeadEpoch::new(1)),
                        serde_json::to_value(empty_handoff_request(
                            crawl_id.clone(),
                            target_run_id.clone(),
                            "moving.test",
                            2,
                        ))
                        .unwrap(),
                    )
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert!(ack.acked);

            let acked_resp = activate_handler
                .handle(
                    super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                    activate_withdrawn_req,
                )
                .await
                .unwrap();
            assert_eq!(acked_resp.get("ok"), Some(&json!(true)));
            assert_eq!(acked_resp.get("activated"), Some(&json!(true)));
            assert_eq!(
                count_sentinel(
                    &session.run_file,
                    "moving.test",
                    "__goodfetch_held_incoming"
                ),
                0
            );
            let admitted = session
                .runtime
                .admit_forwarded(
                    &target_run_id,
                    vec![forwarded_seed("https://moving.test/fwd-2")],
                )
                .await
                .expect("acked withdrawn-source activation must unfence moving.test");
            assert_eq!(admitted, 1);

            // 3. A newer epoch `PublishMap` hold on `newer.test` at epoch 3 MUST NOT
            //    be lifted by a delayed activation for epoch 2.
            let map_e3 = PartitionMap::new(
                3,
                vec![PartitionSlot {
                    partition: 1,
                    member: "worker-b".to_owned(),
                    run_id: target_run_id.clone(),
                    peer_address: "worker-b:9671".to_owned(),
                }],
            );
            publish_handler
                .handle(
                    super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                    serde_json::to_value(PublishMapRequest {
                        crawl_id: crawl_id.clone(),
                        map: map_e3,
                        hold_incoming_domains: vec!["newer.test".to_owned()],
                        hold_incoming_from: BTreeMap::new(),
                        target_run_id: Some(target_run_id.clone()),
                    })
                    .unwrap(),
                )
                .await
                .unwrap();

            let _ = activate_handler
                .handle(
                    super::test_support::test_ext_ctx("worker-a".to_owned(), LeadEpoch::new(1)),
                    serde_json::to_value(ActivateDomainRequest {
                        crawl_id: crawl_id.clone(),
                        from_member: "worker-a".to_owned(),
                        from_partition: 0,
                        target_run_id: target_run_id.clone(),
                        member: "worker-b".to_owned(),
                        domain_key: "newer.test".to_owned(),
                        map_epoch: 2,
                        reconcile_withdrawn_source: false,
                    })
                    .unwrap(),
                )
                .await
                .unwrap();
            let newer_fenced = session
                .runtime
                .admit_forwarded(
                    &target_run_id,
                    vec![forwarded_seed("https://newer.test/fwd-1")],
                )
                .await
                .expect_err("delayed epoch-2 activation must NOT lift epoch-3 held_incoming fence");
            assert_eq!(newer_fenced.code(), goodfetch_protocol::run::RUN_BUSY.name);

            // Epoch-3 activation DOES lift the epoch-3 fence.
            let _ = activate_handler
                .handle(
                    super::test_support::test_ext_ctx("worker-c".to_owned(), LeadEpoch::new(1)),
                    serde_json::to_value(ActivateDomainRequest {
                        crawl_id,
                        from_member: "worker-c".to_owned(),
                        from_partition: 2,
                        target_run_id: target_run_id.clone(),
                        member: "worker-b".to_owned(),
                        domain_key: "newer.test".to_owned(),
                        map_epoch: 3,
                        reconcile_withdrawn_source: false,
                    })
                    .unwrap(),
                )
                .await
                .unwrap();
            let newer_admitted = session
                .runtime
                .admit_forwarded(
                    &target_run_id,
                    vec![forwarded_seed("https://newer.test/fwd-1")],
                )
                .await
                .expect("epoch-3 activation must unfence newer.test");
            assert_eq!(newer_admitted, 1);

            session.abort_run(&target_run_id).await;
        },
    )
    .await;
}

fn pending_activate_peer() -> Arc<dyn GroupPeer> {
    Arc::new(ScriptedPeer::new(
        "lead",
        |method, _| {
            if method == PEER_HANDOFF_DOMAIN {
                return Ok(serde_json::to_value(HandoffDomainResponse {
                    acked: true,
                    map_epoch: 2,
                    installed: 1,
                    already_activated: false,
                    already_acked: false,
                })
                .expect("invariant: HandoffDomainResponse encodes"));
            }
            if method == PEER_ACTIVATE_DOMAIN {
                return Err(CallError::protocol(
                    ProtocolFailure::InternalError,
                    "simulated target withdrawal before activate_domain",
                ));
            }
            Ok(json!({ "ok": true }))
        },
        |_, _| Ok(json!({ "ok": true })),
    ))
}

async fn call_drain_moving(
    session: &PartitionSession,
    crawl_id: &RunId,
    source_run_id: &RunId,
    target_run_id: &RunId,
    reconcile_withdrawn_target: bool,
) -> DrainDomainsResponse {
    let raw = session
        .extension(PEER_DRAIN_DOMAINS)
        .handle(
            session.peer_ctx("lead", LeadEpoch::new(1)),
            serde_json::to_value(DrainDomainsRequest {
                crawl_id: crawl_id.clone(),
                source_run_id: source_run_id.clone(),
                source_partition: 0,
                map_epoch: 2,
                moves: vec![drain_move(source_run_id, target_run_id)],
                reconcile_withdrawn_target,
            })
            .unwrap(),
        )
        .await
        .unwrap();
    serde_json::from_value(raw).unwrap()
}

async fn publish_single_slot_return_map(
    session: &PartitionSession,
    crawl_id: &RunId,
    source_run_id: &RunId,
    map_epoch: u64,
    from_member: &str,
) {
    let req = PublishMapRequest {
        crawl_id: crawl_id.clone(),
        map: PartitionMap::new(
            map_epoch,
            vec![PartitionSlot {
                partition: 0,
                member: "lead".to_owned(),
                run_id: source_run_id.clone(),
                peer_address: "lead:9671".to_owned(),
            }],
        ),
        hold_incoming_domains: vec!["moving.test".to_owned()],
        hold_incoming_from: BTreeMap::from([("moving.test".to_owned(), from_member.to_owned())]),
        target_run_id: Some(source_run_id.clone()),
    };
    session
        .extension(PEER_PUBLISH_MAP)
        .handle(
            super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
            serde_json::to_value(req).unwrap(),
        )
        .await
        .unwrap();
}

async fn activate_moving_from(
    session: &PartitionSession,
    crawl_id: &RunId,
    source_run_id: &RunId,
    from_member: &str,
    from_partition: u32,
    map_epoch: u64,
) {
    let req = ActivateDomainRequest {
        crawl_id: crawl_id.clone(),
        from_member: from_member.to_owned(),
        from_partition,
        target_run_id: source_run_id.clone(),
        member: "lead".to_owned(),
        domain_key: "moving.test".to_owned(),
        map_epoch,
        reconcile_withdrawn_source: false,
    };
    session
        .extension(PEER_ACTIVATE_DOMAIN)
        .handle(
            super::test_support::test_ext_ctx(from_member.to_owned(), LeadEpoch::new(1)),
            serde_json::to_value(req).unwrap(),
        )
        .await
        .unwrap();
}

/// Regression for #4512 (Disprove #208 #4): when `reconcile_withdrawn_target_moves`
/// runs `PendingActivate` cleanup at epoch 2 AFTER epoch 3 `PublishMap` re-fenced
/// the domain as `held_incoming` on the surviving source, `commit_drained_domain`
/// MUST clear epoch-2 `__goodfetch_draining_out` while preserving epoch-3's
/// `held_incoming` fence (both durable sentinel and live `Admission`/forwarding fence).
#[tokio::test]
async fn reconcile_withdrawn_target_pending_activate_preserves_newer_epoch_held_incoming() {
    let crawl_id = RunId::parse("reconcile-held-crawl").unwrap();
    let source_run_id = RunId::parse("reconcile-held-p0").unwrap();
    let target_run_id = RunId::parse("reconcile-held-p1").unwrap();

    with_live_partition(
        LivePartitionSpec {
            seed: 4513,
            crawl_id: crawl_id.clone(),
            partition: 0,
            member: "lead",
            run_id: source_run_id.clone(),
            map_epoch: 1,
            initial_seed_url: "https://stay.test/page-1",
            initial_held_domains: vec!["stay.test".to_owned()],
        },
        pending_activate_peer(),
        move |mut session| async move {
            session
                .fence_and_admit(&source_run_id, "moving.test", "https://moving.test/page-1")
                .await;

            // Step 1: Epoch-2 rebalance drains `moving.test` to `p1`, gets ack,
            // persists `__goodfetch_draining_out`, and records `PendingActivate`.
            let initial_drain =
                call_drain_moving(&session, &crawl_id, &source_run_id, &target_run_id, false).await;
            assert_eq!(initial_drain.handed_off, Vec::<String>::new());
            assert_eq!(
                count_sentinel(&session.run_file, "moving.test", "__goodfetch_draining_out"),
                1
            );

            // Step 2: `p1` withdraws at epoch 3; `PublishMap` fences `moving.test`
            // as `held_incoming` on `p0`, plus durable `__goodfetch_held_incoming`.
            publish_single_slot_return_map(&session, &crawl_id, &source_run_id, 3, "worker-b")
                .await;
            assert_eq!(
                count_sentinel(&session.run_file, "moving.test", "__goodfetch_held_incoming"),
                1,
                "a published hold must survive restart before the snapshot arrives"
            );

            // Step 3: Lead reconciles the withdrawn target for epoch 2.
            let reconciled =
                call_drain_moving(&session, &crawl_id, &source_run_id, &target_run_id, true).await;
            assert_eq!(reconciled.handed_off, vec!["moving.test".to_owned()]);
            assert_eq!(
                count_sentinel(&session.run_file, "moving.test", "__goodfetch_draining_out"),
                0,
                "epoch-2 draining_out sentinel must be cleared"
            );
            assert_eq!(
                count_sentinel(
                    &session.run_file,
                    "moving.test",
                    "__goodfetch_held_incoming"
                ),
                1,
                "epoch-3 durable __goodfetch_held_incoming sentinel must be preserved"
            );
            let surviving_pending: i64 = {
                let db = Connection::open(&session.run_file).unwrap();
                db.query_row(
                    "SELECT COUNT(*) FROM work_items WHERE domain_key = 'moving.test' AND status = 'pending'",
                    [],
                    |row| row.get(0),
                )
                .unwrap()
            };
            assert_eq!(
                surviving_pending, 0,
                "epoch-2 PendingActivate cleanup must commit-drain stale pre-epoch-2 pending rows before epoch-3 snapshot install"
            );
            let fenced_err = session
                .runtime
                .admit_forwarded(&source_run_id, vec![forwarded_seed("https://moving.test/fwd-e3")])
                .await
                .expect_err(
                    "epoch-3 held_incoming fence must survive epoch-2 PendingActivate cleanup",
                );
            assert_eq!(fenced_err.code(), goodfetch_protocol::run::RUN_BUSY.name);
            assert_eq!(*session.moving_fetches.lock(), 0);

            // Step 4: Epoch-3 activation lifts the preserved fence cleanly.
            activate_moving_from(&session, &crawl_id, &source_run_id, "worker-b", 1, 3).await;
            let admitted = session
                .runtime
                .admit_forwarded(&source_run_id, vec![forwarded_seed("https://moving.test/fwd-e3")])
                .await
                .expect("epoch-3 activation must unfence moving.test");
            assert_eq!(admitted, 1);

            session.abort_run(&source_run_id).await;
        },
    )
    .await;
}

/// Regression for #4512 (Disprove R2 #4a): when `A -> B` at epoch 2 reached
/// `PendingActivate`, `B` is withdrawn at epoch 3 returning `moving.test` to
/// `A`, and `runs adopt` installs & activates epoch 3 on `A` BEFORE delayed
/// epoch-2 `reconcile_withdrawn_target_moves` runs:
/// 1. Epoch-3 activation on `A` must clear stale epoch-2 `draining_out` so `A`
///    immediately crawls & accepts forwards for `moving.test`.
/// 2. Delayed epoch-2 `reconcile_withdrawn_target_moves` MUST NOT wipe `A`'s
///    live `work_items`, `visited`, `partition_domain_state`, or `refetch_stops`.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "verifies PendingActivate vs runs adopt race across SQLite work_items, domain_state, refetch_stops, and live fetching"
)]
async fn reconcile_withdrawn_target_pending_activate_does_not_wipe_readopted_live_domain() {
    use goodfetch_protocol::home::RUN_INDEX;

    let crawl_id = RunId::parse("reconcile-adopt-race-crawl").unwrap();
    let source_run_id = RunId::parse("reconcile-adopt-race-p0").unwrap();
    let target_run_id = RunId::parse("reconcile-adopt-race-p1").unwrap();

    with_live_partition(
        LivePartitionSpec {
            seed: 4514,
            crawl_id: crawl_id.clone(),
            partition: 0,
            member: "lead",
            run_id: source_run_id.clone(),
            map_epoch: 1,
            initial_seed_url: "https://stay.test/page-1",
            initial_held_domains: vec!["stay.test".to_owned()],
        },
        pending_activate_peer(),
        move |mut session| async move {
            let run_index_path = session
                .run_file
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join(RUN_INDEX);

            session
                .fence_and_admit(&source_run_id, "moving.test", "https://moving.test/page-1")
                .await;
            {
                let db = Connection::open(&session.run_file).unwrap();
                db.execute(
                    "INSERT OR REPLACE INTO partition_domain_state (domain_key, area, state_json)
                     VALUES ('moving.test', 'custom', '{\"v\":1}')",
                    [],
                )
                .unwrap();
            }
            crate::handoff::insert_transferred_refetch_stops_atomic(
                &run_index_path,
                &source_run_id,
                &[crate::handoff::TransferredRefetchStop {
                    domain: "moving.test".to_owned(),
                    first_stopped_ms: 1_700_000_000_000,
                    last_run: source_run_id.clone(),
                    cause: "wall".to_owned(),
                    project_file: None,
                }],
            )
            .unwrap();

            // Step 1: Epoch-2 rebalance reaches `PendingActivate`.
            let initial_drain =
                call_drain_moving(&session, &crawl_id, &source_run_id, &target_run_id, false).await;
            assert_eq!(initial_drain.handed_off, Vec::<String>::new());
            assert_eq!(
                count_sentinel(&session.run_file, "moving.test", "__goodfetch_draining_out"),
                1
            );

            // Step 2: `p1` withdraws at epoch 3 returning `moving.test` to `p0`.
            publish_single_slot_return_map(&session, &crawl_id, &source_run_id, 3, "worker-b")
                .await;

            // Step 3: `runs adopt` installs epoch-3 snapshot from `p1` back onto `p0`
            // and activates epoch 3 BEFORE epoch-2 `reconcile_withdrawn_target_moves` runs.
            let mut domain_state = BTreeMap::new();
            domain_state.insert("custom".to_owned(), json!({ "v": 2 }));
            let make_item = |url: &str| forwarded_link(url, 0);
            let adopt_raw = session
                .extension(PEER_HANDOFF_DOMAIN)
                .handle(
                    super::test_support::test_ext_ctx("worker-b".to_owned(), LeadEpoch::new(1)),
                    serde_json::to_value(HandoffDomainRequest {
                        crawl_id: crawl_id.clone(),
                        from_partition: 1,
                        from_member: "worker-b".to_owned(),
                        to_partition: 0,
                        to_run_id: source_run_id.clone(),
                        to_member: "lead".to_owned(),
                        map_epoch: 3,
                        sender_run_epoch: 1,
                        snapshot: DomainHandoffSnapshot {
                            domain_key: "moving.test".to_owned(),
                            seen_fingerprints: Vec::new(),
                            pending: vec![
                                make_item("https://moving.test/page-1"),
                                make_item("https://moving.test/page-2"),
                            ],
                            domain_state,
                            useful_identities: Vec::new(),
                            scope_seeds: vec![ScopeSeed {
                                host: "moving.test".to_owned(),
                                port: 0,
                                scheme: "https".to_owned(),
                                domain: "moving.test".to_owned(),
                            }],
                        },
                        refetch_stops: vec![crate::handoff::TransferredRefetchStop {
                            domain: "moving.test".to_owned(),
                            first_stopped_ms: 1_700_000_000_000,
                            last_run: target_run_id.clone(),
                            cause: "wall".to_owned(),
                            project_file: None,
                        }],
                        adopted: true,
                    })
                    .unwrap(),
                )
                .await
                .unwrap();
            let adopt_ack: HandoffDomainResponse = serde_json::from_value(adopt_raw).unwrap();
            assert!(adopt_ack.acked);

            activate_moving_from(&session, &crawl_id, &source_run_id, "worker-b", 1, 3).await;
            assert_eq!(
                count_sentinel(&session.run_file, "moving.test", "__goodfetch_draining_out"),
                0,
                "epoch-3 activation after runs adopt must clear stale epoch-2 draining_out sentinel"
            );
            assert_eq!(
                count_sentinel(
                    &session.run_file,
                    "moving.test",
                    "__goodfetch_held_incoming"
                ),
                0,
                "epoch-3 activation must clear held_incoming sentinel"
            );
            let fwd_admitted = session
                .runtime
                .admit_forwarded(&source_run_id, vec![forwarded_link("https://moving.test/page-3", 1)])
                .await
                .expect("epoch-3 activation must unblock admit_forwarded even before epoch-2 reconciler runs");
            assert_eq!(fwd_admitted, 1);

            // Step 4: Delayed epoch-2 `reconcile_withdrawn_target_moves` runs on `p0`.
            let reconciled =
                call_drain_moving(&session, &crawl_id, &source_run_id, &target_run_id, true).await;
            assert_eq!(reconciled.handed_off, vec!["moving.test".to_owned()]);

            for _ in 0..100 {
                if *session.moving_fetches.lock() >= 3 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(
                *session.moving_fetches.lock(),
                3,
                "all 3 moving.test URLs (page-1, page-2, page-3) must be fetched without epoch-2 cleanup wiping live work_items"
            );
            let custom_state: String = {
                let db = Connection::open(&session.run_file).unwrap();
                db.query_row(
                    "SELECT state_json FROM partition_domain_state WHERE domain_key = 'moving.test' AND area = 'custom'",
                    [],
                    |row| row.get(0),
                )
                .expect("custom partition_domain_state must survive delayed epoch-2 cleanup")
            };
            assert_eq!(
                serde_json::from_str::<Value>(&custom_state).unwrap(),
                json!({ "v": 2 })
            );
            let stop_count: i64 = {
                let idx_db = Connection::open(&run_index_path).unwrap();
                idx_db
                    .query_row(
                        "SELECT COUNT(*) FROM refetch_stops WHERE domain = 'moving.test' AND run_id = ?1",
                        [source_run_id.as_str()],
                        |row| row.get(0),
                    )
                    .unwrap()
            };
            assert_eq!(
                stop_count, 1,
                "adopted refetch_stop must survive delayed epoch-2 cleanup"
            );

            session.abort_run(&source_run_id).await;
        },
    )
    .await;
}

fn moving_handoff_item(url: &str) -> TransferredCrawlRequest {
    forwarded_link(url, 0)
}

async fn setup_pending_activate_moving(
    session: &PartitionSession,
    crawl_id: &RunId,
    source_run_id: &RunId,
    target_run_id: &RunId,
) {
    session
        .fence_and_admit(source_run_id, "moving.test", "https://moving.test/page-1")
        .await;
    let initial_drain =
        call_drain_moving(session, crawl_id, source_run_id, target_run_id, false).await;
    assert_eq!(initial_drain.handed_off, Vec::<String>::new());
    assert_eq!(
        count_sentinel(&session.run_file, "moving.test", "__goodfetch_draining_out"),
        1
    );
}

async fn adopt_activate_and_assert_fetched_moving(
    session: &PartitionSession,
    crawl_id: &RunId,
    source_run_id: &RunId,
    map_epoch: u64,
    (pending_urls, seen_urls, expected_urls): (&[&str], &[&str], &[&str]),
    reason: &str,
) {
    let seen_fingerprints = seen_urls
        .iter()
        .map(|url| {
            let parsed = Url::parse(url).unwrap();
            goodfetch_frontier::canonical_identity(
                &parsed,
                goodfetch_frontier::Declared {
                    method: &goodfetch_protocol::foxhound::frontier::HttpMethod::get(),
                    body: None,
                    key: None,
                    keeps_fragment: false,
                },
            )
        })
        .collect();
    let ack = install_moving_handoff_from(
        session,
        crawl_id,
        source_run_id,
        "worker-b",
        1,
        map_epoch,
        DomainHandoffSnapshot {
            domain_key: "moving.test".to_owned(),
            seen_fingerprints,
            pending: pending_urls
                .iter()
                .map(|url| moving_handoff_item(url))
                .collect(),
            domain_state: BTreeMap::new(),
            useful_identities: Vec::new(),
            scope_seeds: Vec::new(),
        },
    )
    .await;
    assert!(ack.acked);
    activate_moving_from(session, crawl_id, source_run_id, "worker-b", 1, map_epoch).await;

    for _ in 0..100 {
        if session.moving_fetched_urls.lock().len() >= expected_urls.len() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(60)).await;
    let expected: Vec<String> = expected_urls.iter().map(|u| (*u).to_owned()).collect();
    assert_eq!(
        session.moving_fetched_urls.lock().as_slice(),
        expected.as_slice(),
        "{reason}"
    );
}

/// Regression for #4512 (Disprove R3 #2a): if epoch-2 `A -> B` reached
/// `PendingActivate`, `B` withdraws at epoch 3 returning `moving.test` to `A`,
/// and the removal `PublishMap` (carrying `hold_incoming_domains: ["moving.test"]`)
/// is dropped before `reconcile_drain_batch` sends `PublishMap(epoch 3, hold: [])`
/// + `DrainDomains(epoch 2, reconcile_withdrawn_target: true)`:
/// 1. `A` MUST commit-drain stale epoch-2 pending `page-1` and MUST place/preserve
///    a `held_incoming` fence so `A` never unfences or fetches before `runs adopt`.
/// 2. After `runs adopt` delivers `B`'s epoch-3 snapshot (`pending: [page-2]`,
///    `seen_fingerprints: [fp(page-1)]`) and activates epoch 3, `A` fetches ONLY
///    `page-2` and never re-fetches `page-1`.
#[tokio::test]
async fn reconcile_withdrawn_target_pending_activate_keeps_hold_when_removal_publish_map_dropped() {
    let crawl_id = RunId::parse("reconcile-drop-pm-crawl").unwrap();
    let source_run_id = RunId::parse("reconcile-drop-pm-p0").unwrap();
    let target_run_id = RunId::parse("reconcile-drop-pm-p1").unwrap();

    with_live_partition(
        LivePartitionSpec {
            seed: 4521,
            crawl_id: crawl_id.clone(),
            partition: 0,
            member: "lead",
            run_id: source_run_id.clone(),
            map_epoch: 1,
            initial_seed_url: "https://stay.test/page-1",
            initial_held_domains: vec!["stay.test".to_owned()],
        },
        pending_activate_peer(),
        move |mut session| async move {
            setup_pending_activate_moving(&session, &crawl_id, &source_run_id, &target_run_id)
                .await;
            publish_single_slot_map_without_holds(&session, &crawl_id, &source_run_id, 3).await;

            let reconciled =
                call_drain_moving(&session, &crawl_id, &source_run_id, &target_run_id, true).await;
            assert_eq!(reconciled.handed_off, vec!["moving.test".to_owned()]);
            assert_eq!(
                count_sentinel(&session.run_file, "moving.test", "__goodfetch_draining_out"),
                0
            );
            let surviving_pending: i64 = {
                let db = Connection::open(&session.run_file).unwrap();
                db.query_row(
                    "SELECT COUNT(*) FROM work_items WHERE domain_key = 'moving.test' AND status = 'pending'",
                    [],
                    |row| row.get(0),
                )
                .unwrap()
            };
            assert_eq!(
                surviving_pending, 0,
                "stale pre-epoch-2 pending work_items must be drained before runs adopt"
            );
            let fenced_err = session
                .runtime
                .admit_forwarded(&source_run_id, vec![forwarded_seed("https://moving.test/fwd-e3")])
                .await
                .expect_err("source MUST stay fenced awaiting runs adopt even when removal PublishMap dropped");
            assert_eq!(fenced_err.code(), goodfetch_protocol::run::RUN_BUSY.name);
            tokio::time::sleep(Duration::from_millis(60)).await;
            assert_eq!(
                *session.moving_fetches.lock(),
                0,
                "NoConcurrentFetch: source MUST NOT fetch before runs adopt"
            );

            adopt_activate_and_assert_fetched_moving(
                &session,
                &crawl_id,
                &source_run_id,
                3,
                (
                    &["https://moving.test/page-2"],
                    &["https://moving.test/page-1"],
                    &["https://moving.test/page-2"],
                ),
                "source must fetch ONLY adopted page-2 and never re-fetch page-1",
            )
            .await;

            session.abort_run(&source_run_id).await;
        },
    )
    .await;
}

/// Regression for #4512 (Disprove R3 #2b, reconcile-before-adopt order with zero
/// dropped `PublishMap`s): epoch-2 `A -> B` reaches `PendingActivate`, `B` withdraws
/// at epoch 3 (`PublishMap(3, hold: ["moving.test"])` arrives), epoch-2 reconcile
/// runs BEFORE `runs adopt`, and then `runs adopt` delivers `B`'s snapshot
/// (`pending: [page-2]`, `seen_fingerprints: [fp(page-1)]`) and activates epoch 3.
/// `A` MUST NOT re-fetch `page-1`.
#[tokio::test]
async fn reconcile_withdrawn_target_pending_activate_does_not_double_fetch_reconcile_before_adopt()
{
    let crawl_id = RunId::parse("reconcile-2b-before-crawl").unwrap();
    let source_run_id = RunId::parse("reconcile-2b-before-p0").unwrap();
    let target_run_id = RunId::parse("reconcile-2b-before-p1").unwrap();

    with_live_partition(
        LivePartitionSpec {
            seed: 4522,
            crawl_id: crawl_id.clone(),
            partition: 0,
            member: "lead",
            run_id: source_run_id.clone(),
            map_epoch: 1,
            initial_seed_url: "https://stay.test/page-1",
            initial_held_domains: vec!["stay.test".to_owned()],
        },
        pending_activate_peer(),
        move |mut session| async move {
            setup_pending_activate_moving(&session, &crawl_id, &source_run_id, &target_run_id)
                .await;
            publish_single_slot_return_map(&session, &crawl_id, &source_run_id, 3, "worker-b")
                .await;

            let reconciled =
                call_drain_moving(&session, &crawl_id, &source_run_id, &target_run_id, true).await;
            assert_eq!(reconciled.handed_off, vec!["moving.test".to_owned()]);
            assert_eq!(*session.moving_fetches.lock(), 0);

            adopt_activate_and_assert_fetched_moving(
                &session,
                &crawl_id,
                &source_run_id,
                3,
                (
                    &["https://moving.test/page-2"],
                    &["https://moving.test/page-1"],
                    &["https://moving.test/page-2"],
                ),
                "reconcile-before-adopt must fetch ONLY page-2 and never double-fetch page-1",
            )
            .await;

            session.abort_run(&source_run_id).await;
        },
    )
    .await;
}

/// Regression for #4512 (Disprove R3 #2b, adopt-before-reconcile order): epoch-2
/// `A -> B` reaches `PendingActivate`, `B` withdraws at epoch 3
/// (`PublishMap(3, hold: ["moving.test"])` arrives), and `runs adopt` installs
/// `B`'s epoch-3 snapshot (`pending: [page-2]`, `seen_fingerprints: [fp(page-1)]`)
/// and activates epoch 3 BEFORE delayed epoch-2 `reconcile_withdrawn_target`
/// arrives. Installing `seen_fingerprints` MUST purge stale pending `page-1` so
/// `A` fetches ONLY `page-2`, preserves clean tally/visited, and delayed epoch-2
/// reconcile leaves epoch-3 state intact.
#[tokio::test]
async fn reconcile_withdrawn_target_pending_activate_does_not_double_fetch_adopt_before_reconcile()
{
    let crawl_id = RunId::parse("reconcile-2b-adopt-first-crawl").unwrap();
    let source_run_id = RunId::parse("reconcile-2b-adopt-first-p0").unwrap();
    let target_run_id = RunId::parse("reconcile-2b-adopt-first-p1").unwrap();
    let spec = LivePartitionSpec {
        seed: 4523,
        crawl_id: crawl_id.clone(),
        partition: 0,
        member: "lead",
        run_id: source_run_id.clone(),
        map_epoch: 1,
        initial_seed_url: "https://stay.test/page-1",
        initial_held_domains: vec!["stay.test".to_owned()],
    };

    with_live_partition(spec, pending_activate_peer(), move |mut session| async move {
        setup_pending_activate_moving(&session, &crawl_id, &source_run_id, &target_run_id).await;
        publish_single_slot_return_map(&session, &crawl_id, &source_run_id, 3, "worker-b").await;

        adopt_activate_and_assert_fetched_moving(
            &session,
            &crawl_id,
            &source_run_id,
            3,
            (
                &["https://moving.test/page-2"],
                &["https://moving.test/page-1"],
                &["https://moving.test/page-2"],
            ),
            "adopt-before-reconcile must purge stale pending page-1 and fetch ONLY page-2",
        )
        .await;

        let reconciled =
            call_drain_moving(&session, &crawl_id, &source_run_id, &target_run_id, true).await;
        assert_eq!(reconciled.handed_off, vec!["moving.test".to_owned()]);
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(
            session.moving_fetched_urls.lock().as_slice(),
            &["https://moving.test/page-2".to_owned()],
            "delayed epoch-2 reconcile after adopt+activate must not trigger any re-fetch"
        );

        let progress = send_rpc(
            &mut session.writer,
            &mut session.lines,
            "progress",
            RUN_PROGRESS_READ.name,
            json!({ "run_id": source_run_id.as_str() }),
        )
        .await;
        let requests = &progress["result"]["requests"];
        assert_eq!(
            requests["pending"], 1,
            "only held stay.test/page-1 may remain pending (stale moving.test/page-1 purged): {progress}"
        );
        let settled =
            requests["succeeded"].as_u64().unwrap_or(0) + requests["failed"].as_u64().unwrap_or(0);
        assert_eq!(
            settled, 1,
            "exactly moving.test/page-2 must be settled (zero double-fetch of page-1): {progress}"
        );
        assert_eq!(requests["fetching"], 0);
        assert_eq!(requests["handling"], 0);

        session.abort_run(&source_run_id).await;

        let page1_ident = goodfetch_frontier::canonical_identity(
            &Url::parse("https://moving.test/page-1").unwrap(),
            goodfetch_frontier::Declared {
                method: &goodfetch_protocol::foxhound::frontier::HttpMethod::get(),
                body: None,
                key: None,
                keeps_fragment: false,
            },
        );
        let db = Connection::open(&session.run_file).unwrap();
        let page1_visit_tag: String = db
            .query_row(
                "SELECT crawl_request FROM visited WHERE identity = ?1",
                [page1_ident.as_str()],
                |row| row.get(0),
            )
            .expect("seen page-1 fingerprint must be recorded under handoff:moving.test");
        assert_eq!(page1_visit_tag, "handoff:moving.test");
        let pending_moving: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM work_items WHERE domain_key = 'moving.test' AND status = 'pending'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(pending_moving, 0, "no pending moving.test work_items may remain");
    })
    .await;
}

/// Regression for #4512 (Disprove R2 #4b): in `reconcile_withdrawn_target_moves`'s
/// `None` branch (withdrawn target never acked epoch-2 handoff), a delayed
/// epoch-2 reconciliation MUST NOT lift a newer epoch's `held_incoming` fence
/// placed for a subsequent handoff/removal (e.g. epoch-5 `C` removal awaiting
/// `runs adopt`).
#[tokio::test]
async fn reconcile_withdrawn_target_unacked_preserves_newer_epoch_held_incoming() {
    let crawl_id = RunId::parse("reconcile-unacked-held-crawl").unwrap();
    let source_run_id = RunId::parse("reconcile-unacked-held-p0").unwrap();
    let target_b_run_id = RunId::parse("reconcile-unacked-held-p1").unwrap();
    let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::ok("lead"));

    with_live_partition(
        LivePartitionSpec {
            seed: 4515,
            crawl_id: crawl_id.clone(),
            partition: 0,
            member: "lead",
            run_id: source_run_id.clone(),
            map_epoch: 1,
            initial_seed_url: "https://stay.test/page-1",
            initial_held_domains: vec!["stay.test".to_owned()],
        },
        peer,
        move |mut session| async move {
            publish_single_slot_return_map(&session, &crawl_id, &source_run_id, 5, "worker-c")
                .await;

            let reconciled =
                call_drain_moving(&session, &crawl_id, &source_run_id, &target_b_run_id, true)
                    .await;
            assert_eq!(reconciled.handed_off, vec!["moving.test".to_owned()]);

            let fenced_err = session
                .runtime
                .admit_forwarded(
                    &source_run_id,
                    vec![forwarded_seed("https://moving.test/fwd-e5")],
                )
                .await
                .expect_err(
                    "stale epoch-2 unacked reconcile MUST NOT lift epoch-5 held_incoming fence",
                );
            assert_eq!(fenced_err.code(), goodfetch_protocol::run::RUN_BUSY.name);

            activate_moving_from(&session, &crawl_id, &source_run_id, "worker-c", 2, 5).await;
            let admitted = session
                .runtime
                .admit_forwarded(
                    &source_run_id,
                    vec![forwarded_seed("https://moving.test/fwd-e5")],
                )
                .await
                .expect("epoch-5 activation must unfence moving.test");
            assert_eq!(admitted, 1);

            session.abort_run(&source_run_id).await;
        },
    )
    .await;
}

fn make_moving_handoff_item(url: &str) -> TransferredCrawlRequest {
    forwarded_link(url, 0)
}

async fn install_moving_handoff_from(
    session: &PartitionSession,
    crawl_id: &RunId,
    target_run_id: &RunId,
    from_member: &str,
    from_partition: u32,
    map_epoch: u64,
    snapshot: DomainHandoffSnapshot,
) -> HandoffDomainResponse {
    let raw = session
        .extension(PEER_HANDOFF_DOMAIN)
        .handle(
            super::test_support::test_ext_ctx(from_member.to_owned(), LeadEpoch::new(1)),
            serde_json::to_value(HandoffDomainRequest {
                crawl_id: crawl_id.clone(),
                from_partition,
                from_member: from_member.to_owned(),
                to_partition: 0,
                to_run_id: target_run_id.clone(),
                to_member: "lead".to_owned(),
                map_epoch,
                sender_run_epoch: 1,
                snapshot,
                refetch_stops: Vec::new(),
                adopted: true,
            })
            .unwrap(),
        )
        .await
        .unwrap();
    serde_json::from_value(raw).unwrap()
}

async fn publish_single_slot_map_without_holds(
    session: &PartitionSession,
    crawl_id: &RunId,
    source_run_id: &RunId,
    map_epoch: u64,
) {
    let req = PublishMapRequest {
        crawl_id: crawl_id.clone(),
        map: PartitionMap::new(
            map_epoch,
            vec![PartitionSlot {
                partition: 0,
                member: "lead".to_owned(),
                run_id: source_run_id.clone(),
                peer_address: "lead:9671".to_owned(),
            }],
        ),
        hold_incoming_domains: Vec::new(),
        hold_incoming_from: BTreeMap::new(),
        target_run_id: None,
    };
    session
        .extension(PEER_PUBLISH_MAP)
        .handle(
            super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
            serde_json::to_value(req).unwrap(),
        )
        .await
        .unwrap();
}

async fn reconcile_unacked_withdrawn_move(
    session: &PartitionSession,
    crawl_id: &RunId,
    source_run_id: &RunId,
    to_member: &str,
    to_partition: u32,
    to_run_id: &RunId,
    map_epoch: u64,
) -> DrainDomainsResponse {
    let raw = session
        .extension(PEER_DRAIN_DOMAINS)
        .handle(
            session.peer_ctx("lead", LeadEpoch::new(1)),
            serde_json::to_value(DrainDomainsRequest {
                crawl_id: crawl_id.clone(),
                source_run_id: source_run_id.clone(),
                source_partition: 0,
                map_epoch,
                moves: vec![DomainMove {
                    domain_key: "moving.test".to_owned(),
                    from_partition: 0,
                    from_member: "lead".to_owned(),
                    from_run_id: source_run_id.clone(),
                    to_partition,
                    to_member: to_member.to_owned(),
                    to_run_id: to_run_id.clone(),
                    to_peer_address: format!("{to_member}:9671"),
                    map_epoch,
                }],
                reconcile_withdrawn_target: true,
            })
            .unwrap(),
        )
        .await
        .unwrap();
    serde_json::from_value(raw).unwrap()
}

async fn place_unactivated_worker_b_epoch2_fence(
    session: &PartitionSession,
    crawl_id: &RunId,
    source_run_id: &RunId,
    snapshot_installed: bool,
) {
    if snapshot_installed {
        let ack = install_moving_handoff_from(
            session,
            crawl_id,
            source_run_id,
            "worker-b",
            1,
            2,
            DomainHandoffSnapshot {
                domain_key: "moving.test".to_owned(),
                seen_fingerprints: Vec::new(),
                pending: vec![make_moving_handoff_item("https://moving.test/from-b")],
                domain_state: BTreeMap::new(),
                useful_identities: Vec::new(),
                scope_seeds: Vec::new(),
            },
        )
        .await;
        assert!(ack.acked);
    } else {
        publish_single_slot_return_map(session, crawl_id, source_run_id, 2, "worker-b").await;
    }
}

/// Regression for #4512 (Disprove R3 #1a): in `reconcile_withdrawn_target_moves`'s
/// `None` branch, a fence with `fence.map_epoch <= map_epoch` can never belong
/// to `withdrawn_member`'s later withdrawal (it belongs to an earlier unactivated
/// incoming handoff, e.g. epoch 2 `worker-b -> lead`). Even when epoch-4
/// `on_member_removed("worker-c")`'s `PublishMap` drops and `reconcile_drain_batch`
/// follows up with `PublishMap(epoch 4, hold_incoming_domains: [])` +
/// `DrainDomains(map_epoch: 3, reconcile_withdrawn_target: true)`, `lead` MUST
/// NEVER lift `worker-b`'s epoch-2 fence.
#[rstest::rstest]
#[case::publish_map_hold(false)]
#[case::snapshot_installed(true)]
#[tokio::test]
async fn reconcile_withdrawn_target_unacked_never_lifts_older_epoch_fence(
    #[case] snapshot_installed: bool,
) {
    let crawl_id = RunId::parse("reconcile-r3-1a-crawl").unwrap();
    let source_run_id = RunId::parse("reconcile-r3-1a-p0").unwrap();
    let withdrawn_c_run_id = RunId::parse("reconcile-r3-1a-p2").unwrap();
    let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::ok("lead"));

    with_live_partition(
        LivePartitionSpec {
            seed: if snapshot_installed { 4521 } else { 4520 },
            crawl_id: crawl_id.clone(),
            partition: 0,
            member: "lead",
            run_id: source_run_id.clone(),
            map_epoch: 1,
            initial_seed_url: "https://stay.test/page-1",
            initial_held_domains: vec!["stay.test".to_owned()],
        },
        peer,
        move |mut session| async move {
            // Step 1: Epoch 2 `worker-b -> lead` places an unactivated fence.
            place_unactivated_worker_b_epoch2_fence(
                &session,
                &crawl_id,
                &source_run_id,
                snapshot_installed,
            )
            .await;

            // Step 2: Epoch 3 `worker-c` joined (unacked) and withdrew at epoch 4;
            // `on_member_removed`'s hold PublishMap dropped, so `reconcile_drain_batch`
            // sends bare PublishMap(epoch 4) + epoch-3 withdrawn-target reconcile.
            publish_single_slot_map_without_holds(&session, &crawl_id, &source_run_id, 4).await;
            let reconciled = reconcile_unacked_withdrawn_move(
                &session,
                &crawl_id,
                &source_run_id,
                "worker-c",
                2,
                &withdrawn_c_run_id,
                3,
            )
            .await;
            assert_eq!(reconciled.handed_off, vec!["moving.test".to_owned()]);

            // Epoch-2 fence from `worker-b` MUST remain intact.
            let fenced_err = session
                .runtime
                .admit_forwarded(&source_run_id, vec![forwarded_seed("https://moving.test/fwd-e4")])
                .await
                .expect_err(
                    "epoch-3 withdrawn-target reconcile MUST NOT lift older epoch-2 held_incoming fence",
                );
            assert_eq!(fenced_err.code(), goodfetch_protocol::run::RUN_BUSY.name);
            assert_eq!(*session.moving_fetches.lock(), 0);
            if snapshot_installed {
                assert_eq!(
                    count_sentinel(&session.run_file, "moving.test", "__goodfetch_held_incoming"),
                    1,
                    "epoch-2 durable __goodfetch_held_incoming sentinel must survive"
                );
            }

            // Step 3: `worker-b`'s epoch-2 activation lifts its fence cleanly.
            activate_moving_from(&session, &crawl_id, &source_run_id, "worker-b", 1, 2).await;
            let admitted = session
                .runtime
                .admit_forwarded(
                    &source_run_id,
                    vec![forwarded_seed("https://moving.test/fwd-after-b")],
                )
                .await
                .expect("epoch-2 activation from worker-b must unfence moving.test");
            assert_eq!(admitted, 1);

            session.abort_run(&source_run_id).await;
        },
    )
    .await;
}

/// Regression for #4512 (Disprove R3 #1b): when epoch-2 `worker-b -> lead`
/// placed an unactivated `held_incoming` fence (with or without an installed
/// snapshot) and epoch-4 `on_member_removed("worker-c")`'s `PublishMap` arrives
/// with `hold_incoming_from: {"moving.test": "worker-c"}`, `record_held_incoming_fences`
/// MUST preserve the prior unactivated source & `snapshot_installed` provenance so
/// epoch-3 `reconcile_withdrawn_target_moves` (`None` branch for `worker-c`) does
/// NOT overwrite and lift `worker-b`'s unactivated fence.
#[rstest::rstest]
#[case::prior_publish_map_hold(false)]
#[case::prior_snapshot_installed(true)]
#[tokio::test]
async fn reconcile_withdrawn_target_unacked_preserves_prior_unactivated_source_provenance(
    #[case] prior_snapshot_installed: bool,
) {
    let crawl_id = RunId::parse("reconcile-r3-1b-crawl").unwrap();
    let source_run_id = RunId::parse("reconcile-r3-1b-p0").unwrap();
    let withdrawn_c_run_id = RunId::parse("reconcile-r3-1b-p2").unwrap();
    let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::ok("lead"));

    with_live_partition(
        LivePartitionSpec {
            seed: if prior_snapshot_installed { 4523 } else { 4522 },
            crawl_id: crawl_id.clone(),
            partition: 0,
            member: "lead",
            run_id: source_run_id.clone(),
            map_epoch: 1,
            initial_seed_url: "https://stay.test/page-1",
            initial_held_domains: vec!["stay.test".to_owned()],
        },
        peer,
        move |mut session| async move {
            // Step 1: Epoch 2 `worker-b -> lead` places an unactivated fence.
            place_unactivated_worker_b_epoch2_fence(
                &session,
                &crawl_id,
                &source_run_id,
                prior_snapshot_installed,
            )
            .await;

            // Step 2: Epoch 4 `worker-c` withdrawal PublishMap arrives with
            // `hold_incoming_from: {"moving.test": "worker-c"}`.
            publish_single_slot_return_map(&session, &crawl_id, &source_run_id, 4, "worker-c")
                .await;

            // Step 3: Epoch 3 withdrawn-target reconcile (`None` branch for `worker-c`)
            // MUST NOT lift the fence because `worker-b`'s prior unactivated fence is
            // still pending activation.
            let reconciled = reconcile_unacked_withdrawn_move(
                &session,
                &crawl_id,
                &source_run_id,
                "worker-c",
                2,
                &withdrawn_c_run_id,
                3,
            )
            .await;
            assert_eq!(reconciled.handed_off, vec!["moving.test".to_owned()]);

            let fenced_err = session
                .runtime
                .admit_forwarded(&source_run_id, vec![forwarded_seed("https://moving.test/fwd-e4")])
                .await
                .expect_err(
                    "epoch-4 PublishMap from worker-c MUST NOT erase prior unactivated epoch-2 worker-b provenance",
                );
            assert_eq!(fenced_err.code(), goodfetch_protocol::run::RUN_BUSY.name);
            assert_eq!(*session.moving_fetches.lock(), 0);
            if prior_snapshot_installed {
                assert_eq!(
                    count_sentinel(&session.run_file, "moving.test", "__goodfetch_held_incoming"),
                    1,
                    "epoch-2 durable __goodfetch_held_incoming sentinel must survive"
                );
            }

            session.abort_run(&source_run_id).await;
        },
    )
    .await;
}

/// Positive control for #4512: when `worker-c` is the sole unactivated
/// `PublishMap` source at epoch 4 (`> map_epoch = 3`) with no snapshot installed,
/// epoch-3 `reconcile_withdrawn_target_moves` (`None` branch) lifts the fence cleanly.
#[tokio::test]
async fn reconcile_withdrawn_target_unacked_lifts_sole_withdrawn_source_hold() {
    let crawl_id = RunId::parse("reconcile-r3-1pos-crawl").unwrap();
    let source_run_id = RunId::parse("reconcile-r3-1pos-p0").unwrap();
    let withdrawn_c_run_id = RunId::parse("reconcile-r3-1pos-p2").unwrap();
    let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::ok("lead"));

    with_live_partition(
        LivePartitionSpec {
            seed: 4524,
            crawl_id: crawl_id.clone(),
            partition: 0,
            member: "lead",
            run_id: source_run_id.clone(),
            map_epoch: 1,
            initial_seed_url: "https://stay.test/page-1",
            initial_held_domains: vec!["stay.test".to_owned()],
        },
        peer,
        move |mut session| async move {
            publish_single_slot_return_map(&session, &crawl_id, &source_run_id, 4, "worker-c")
                .await;
            let reconciled = reconcile_unacked_withdrawn_move(
                &session,
                &crawl_id,
                &source_run_id,
                "worker-c",
                2,
                &withdrawn_c_run_id,
                3,
            )
            .await;
            assert_eq!(reconciled.handed_off, vec!["moving.test".to_owned()]);

            let admitted = session
                .runtime
                .admit_forwarded(
                    &source_run_id,
                    vec![forwarded_seed("https://moving.test/fwd-sole")],
                )
                .await
                .expect("sole withdrawn-target PublishMap hold must be lifted");
            assert_eq!(admitted, 1);

            session.abort_run(&source_run_id).await;
        },
    )
    .await;
}

/// Regression for #4512 (Disprove #208 #4): if a concurrent map epoch bump or
/// crawl removal beats `rebalance_crawl_for_added_member` after `new_slot` was
/// already prepared and started on the added member, Lead MUST send best-effort
/// `run.abort` + `partition.unprepare_member` so `new_slot` is never orphaned
/// running outside the committed `PartitionMap` (while never aborting a slot
/// that was already committed for that same `(member, run_id)`).
#[derive(Clone, Copy)]
enum OrphanedSlotRaceKind {
    EpochBumpDifferentMember,
    CrawlRemoved,
    AlreadyPresentSameSlot,
    CommitRefused,
}

#[rstest::rstest]
#[case::epoch_bump_different_member(OrphanedSlotRaceKind::EpochBumpDifferentMember)]
#[case::crawl_removed(OrphanedSlotRaceKind::CrawlRemoved)]
#[case::already_present_same_slot(OrphanedSlotRaceKind::AlreadyPresentSameSlot)]
#[case::commit_refused(OrphanedSlotRaceKind::CommitRefused)]
#[tokio::test]
async fn rebalance_added_member_aborts_and_unprepares_orphaned_slot(
    #[case] kind: OrphanedSlotRaceKind,
) {
    use goodfetch_protocol::run::RUN_ABORT;

    let env = TestEnv::new();
    let (owner, store) = inline_store(&env);
    let version = ProductVersion::parse("0.1.0").unwrap();
    let clock = Clock::system();
    let crawl_id = RunId::parse("orphan-rebal").unwrap();
    let p0 = RunId::parse("orphan-rebal-p0").unwrap();
    let p1 = RunId::parse("orphan-rebal-p1").unwrap();
    let p2 = RunId::parse("orphan-rebal-p2").unwrap();
    let map_e1 = PartitionMap::new(
        1,
        vec![
            PartitionSlot {
                partition: 0,
                member: "lead".to_owned(),
                run_id: p0.clone(),
                peer_address: "lead:9671".to_owned(),
            },
            PartitionSlot {
                partition: 1,
                member: "worker-a".to_owned(),
                run_id: p1.clone(),
                peer_address: "worker-a:9671".to_owned(),
            },
        ],
    );
    let start_params: CrawlStartParams = serde_json::from_value(json!({
        "seeds": [{ "url": "https://alpha.test/1", "label": "page" }]
    }))
    .unwrap();

    let state = Arc::new(State::new(CrawlRuntime::default()));
    if matches!(kind, OrphanedSlotRaceKind::CommitRefused) {
        store
            .write(|db| {
                db.execute_batch(
                    "CREATE TRIGGER refuse_add BEFORE INSERT ON partitioned_crawls
             BEGIN SELECT RAISE(ABORT, 'write refused'); END;",
                )
            })
            .await
            .unwrap();
    }
    state.bind_store(store);
    state.cache_record(PartitionedCrawlRecord {
        crawl_id: crawl_id.clone(),
        map: map_e1.clone(),
        created_at: 100,
        start_token: None,
        domain_keys: BTreeMap::new(),
        report_domain_bytes: None,
        start_params: Some(start_params),
        known_domains: BTreeSet::from(["alpha.test".to_owned()]),
        departed: Vec::new(),
        incomplete_forwards: Vec::new(),
        forwarding_settlements: Vec::new(),
        report_budget_revision: 0,
    });

    let aborted = Arc::new(Mutex::new(Vec::<String>::new()));
    let unprepared = Arc::new(Mutex::new(Vec::<String>::new()));
    let published = Arc::new(Mutex::new(Vec::<u64>::new()));

    let state_for_race = Arc::clone(&state);
    let crawl_for_race = crawl_id.clone();
    let map_e1_for_race = map_e1.clone();
    let p2_for_race = p2.clone();
    let aborted_rpc = Arc::clone(&aborted);
    let unprepared_ext = Arc::clone(&unprepared);
    let published_ext = Arc::clone(&published);

    let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::new(
        "lead",
        move |method, payload| {
            if method == PEER_LIST_DOMAINS {
                return Ok(serde_json::to_value(ListDomainsResponse {
                    domains: vec!["alpha.test".to_owned()],
                })
                .unwrap());
            }
            if method == super::PEER_PREPARE_MEMBER {
                return Ok(json!({ "ok": true, "prepared_marker": true }));
            }
            if method == super::PEER_UNPREPARE_MEMBER {
                unprepared_ext
                    .lock()
                    .push(payload["run_id"].as_str().unwrap_or_default().to_owned());
                return Ok(json!({ "ok": true, "removed": true }));
            }
            if method == PEER_PUBLISH_MAP {
                if let Some(epoch) = payload["map"]["map_epoch"].as_u64() {
                    published_ext.lock().push(epoch);
                }
                return Ok(json!({ "ok": true }));
            }
            Ok(json!({ "ok": true }))
        },
        move |method, params| {
            if method == RUN_PROGRESS_READ.name {
                let run_id = params["run_id"].as_str().unwrap_or_default();
                return Ok(running_progress_json(run_id));
            }
            if method == CRAWL_START.name {
                // Simulate a concurrent state change right as `new_slot`
                // finishes starting on `worker-b`, before Lead commits.
                match kind {
                    OrphanedSlotRaceKind::CommitRefused => {}
                    OrphanedSlotRaceKind::EpochBumpDifferentMember => {
                        let mut slots = map_e1_for_race.slots.clone();
                        slots.push(PartitionSlot {
                            partition: 2,
                            member: "worker-c".to_owned(),
                            run_id: p2_for_race.clone(),
                            peer_address: "worker-c:9673".to_owned(),
                        });
                        let mut current = state_for_race.get_known(&crawl_for_race).unwrap();
                        current.map = PartitionMap::new(2, slots);
                        state_for_race.cache_record(current);
                    }
                    OrphanedSlotRaceKind::CrawlRemoved => {
                        let _ = state_for_race.remove_crawl_metadata(&crawl_for_race, None);
                    }
                    OrphanedSlotRaceKind::AlreadyPresentSameSlot => {
                        let mut slots = map_e1_for_race.slots.clone();
                        slots.push(PartitionSlot {
                            partition: 2,
                            member: "worker-b".to_owned(),
                            run_id: p2_for_race.clone(),
                            peer_address: "worker-b:9672".to_owned(),
                        });
                        let mut current = state_for_race.get_known(&crawl_for_race).unwrap();
                        current.map = PartitionMap::new(2, slots);
                        state_for_race.cache_record(current);
                    }
                }
                return Ok(json!({ "ok": true }));
            }
            if method == RUN_ABORT.name {
                aborted_rpc
                    .lock()
                    .push(params["run_id"].as_str().unwrap_or_default().to_owned());
                return Ok(json!({ "ok": true }));
            }
            Ok(json!({ "ok": true }))
        },
    ));

    let run_index = RunIndex::of(
        env.home().join("0.1").join("run-index.sqlite"),
        &version,
        None,
        Arc::clone(&owner),
    );
    let ctx = GroupMembershipContext {
        peer: Arc::clone(&peer),
        home: Home::new(env.home().to_path_buf()),
        product_version: version,
        task_starter: goodfetch_engine::tasks::TaskStarter::clone(&owner),
        run_index,
        clock,
    };
    let hook = PartitionMembershipHook(Arc::clone(&state));
    hook.on_member_added("worker-b".to_owned(), "worker-b:9672".to_owned(), ctx)
        .await;

    assert!(
        published.lock().is_empty(),
        "stale rebalance must not publish map after conflict"
    );
    match kind {
        OrphanedSlotRaceKind::CommitRefused => {
            assert_eq!(aborted.lock().as_slice(), [p2.as_str()]);
            assert_eq!(unprepared.lock().as_slice(), [p2.as_str()]);
            assert_eq!(state.get_known(&crawl_id).unwrap().map, map_e1);
        }
        OrphanedSlotRaceKind::EpochBumpDifferentMember => {
            assert_eq!(
                aborted.lock().as_slice(),
                &[p2.as_str().to_owned()],
                "orphaned new_slot must be aborted on concurrent epoch bump"
            );
            assert_eq!(
                unprepared.lock().as_slice(),
                &[p2.as_str().to_owned()],
                "orphaned new_slot must be unprepared on concurrent epoch bump"
            );
            let rec = state.get_known(&crawl_id).unwrap();
            assert_eq!(rec.map.map_epoch, 2);
            assert_eq!(rec.map.slot(2).unwrap().member, "worker-c");
        }
        OrphanedSlotRaceKind::CrawlRemoved => {
            assert_eq!(
                aborted.lock().as_slice(),
                &[p2.as_str().to_owned()],
                "orphaned new_slot must be aborted on concurrent crawl removal"
            );
            assert_eq!(
                unprepared.lock().as_slice(),
                &[p2.as_str().to_owned()],
                "orphaned new_slot must be unprepared on concurrent crawl removal"
            );
            assert!(state.get_known(&crawl_id).is_none());
        }
        OrphanedSlotRaceKind::AlreadyPresentSameSlot => {
            assert!(
                aborted.lock().is_empty(),
                "already-committed (member, run_id) slot must NOT be aborted"
            );
            assert!(
                unprepared.lock().is_empty(),
                "already-committed (member, run_id) slot must NOT be unprepared"
            );
        }
    }
    owner.stop().await;
}

/// Regression for R4 Case 1 (B1): `State::unregister` checks live admission
/// state atomically on the `UserStore` writer before executing SQLite `DELETE`,
/// so a concurrent `PEER_PREPARE_MEMBER` arriving after `PEER_UNREGISTER`
/// queues never diverges SQLite and in-memory state.
#[tokio::test(start_paused = true)]
async fn unregister_toctou_with_concurrent_prepare_never_diverges_sqlite_and_memory() {
    use std::task::{Context, Poll, Waker};

    let env = TestEnv::new();
    let map = admission_map();
    let slot = &map.slots[0];
    let id = &slot.run_id;

    let (unreg_res, member_report, ledger) =
        run_member_engine_in(&env, "lead", 1010, None, |mut client| {
            let map = map.clone();
            let slot = slot.clone();
            let id = id.clone();
            async move {
                let limit = client
                    .call(
                        "usage.set",
                        json!({
                            "scope": "partitioned_crawl",
                            "scope_id": "binding",
                            "usage_kind": "requests",
                            "amount": 2
                        }),
                    )
                    .await;
                assert!(limit.get("result").is_some(), "{limit}");

                let mut initial = PartitionedCrawlRecord::from_map(
                    RunId::parse("binding").unwrap(),
                    map.clone(),
                    42,
                );
                initial.start_token = Some("attempt-1".to_owned());
                client.extensions[super::PEER_REGISTER]
                    .handle(
                        super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                        serde_json::to_value(&initial).unwrap(),
                    )
                    .await
                    .unwrap();

                let mut unreg_fut = client.extensions[super::PEER_UNREGISTER].handle(
                    super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                    json!({
                        "crawl_id": "binding",
                        "expected_created_at": 42,
                        "expected_start_token": "attempt-1"
                    }),
                );
                let mut cx = Context::from_waker(Waker::noop());
                assert!(
                    matches!(unreg_fut.as_mut().poll(&mut cx), Poll::Pending),
                    "PEER_UNREGISTER must yield on the UserStore writer"
                );

                // Replacement attempt prepares while PEER_UNREGISTER is queued.
                client.prepare(&slot, &map, "attempt-2").await;

                let unreg_res = unreg_fut.await.unwrap();
                let started = client
                    .call("crawl.start", admission_params(&id, "attempt-2"))
                    .await;
                assert_eq!(started["result"]["started_as"], "new", "{started}");
                client.release(&id, "attempt-2").await.unwrap();
                let report = client.call("run.report", json!({ "run_id": id })).await;
                let ledger = client.call("usage.list", json!({})).await;
                (unreg_res, report, ledger)
            }
        })
        .await;

    assert_eq!(unreg_res["removed"], false, "{unreg_res}");
    assert_eq!(
        member_report["result"]["usage"]["requests"], 2,
        "{member_report}"
    );
    assert_eq!(ledger["result"]["limits"][0]["charged"], 2, "{ledger}");
    assert!(
        has_binding(&env).await,
        "SQLite must retain `binding` when PEER_UNREGISTER returned removed=false"
    );
    let reopened_report =
        read_crawl_report(&env, Arc::new(ScriptedPeer::ok("lead")), id.as_str()).await;
    assert_eq!(
        reopened_report["result"]["usage"]["requests"], 2,
        "cold reopen run.report must preserve charged replacement usage: {reopened_report}"
    );

    // Verify `registry.unregistering` fence directly blocks concurrent
    // `insert_prepared` (retryable RUN_BUSY) and `take_prepared` (None).
    let fence_state = State::new(CrawlRuntime::default());
    let crawl_id = RunId::parse("binding").unwrap();
    let prep = PreparedPartition {
        crawl_id: crawl_id.clone(),
        partition: 0,
        run_id: id.clone(),
        map: map.clone(),
        initial_seeds: Vec::new(),
        initial_held_domains: Vec::new(),
    };
    fence_state
        .insert_prepared(prep.clone(), None, None)
        .expect("prepare before unregistering succeeds");
    fence_state.registry.write().unregistering = Some(crawl_id);
    let busy = fence_state
        .insert_prepared(prep, None, None)
        .expect_err("insert_prepared must fail with RUN_BUSY while unregistering");
    assert_eq!(busy.code(), goodfetch_protocol::run::RUN_BUSY.name);
    assert!(busy.retryable());
    assert!(
        fence_state.take_prepared(id, None).is_none(),
        "take_prepared must return None while crawl is unregistering"
    );
}

/// Regression for R4 Case 2 (Ghost leak + A2): retiring individual attempts in
/// `RegistrationAttempts::Multiple` reclaims a double failed start with delayed
/// worker unregister cleanly without leaking a ghost record, while still
/// protecting a committed Start 2 and unconditionally rejecting forged
/// `expected_start_token: "superseded"` guards.
#[tokio::test(start_paused = true)]
async fn double_failed_start_with_delayed_worker_unregister_leaves_no_ghost_and_rejects_superseded_guard()
 {
    let lead = TestEnv::new();
    let (peer, mut a_rx, mut b_rx) = two_worker_topology();
    let b_unreg1_held = Arc::new(tokio::sync::Notify::new());
    let release_b_unreg1 = Arc::new(tokio::sync::Notify::new());

    let worker_a = run_member_engine("worker-a", 1021, None, |mut client| async move {
        serve_member_calls(&mut client, &mut a_rx).await;
    });

    let worker_b = {
        let b_unreg1_held = Arc::clone(&b_unreg1_held);
        let release_b_unreg1 = Arc::clone(&release_b_unreg1);
        run_member_engine("worker-b", 1022, None, move |mut client| async move {
            let mut failed_first_prepare = false;
            let mut held_unreg1: Option<MemberCall> = None;
            let mut held_once = false;
            let mut delayed_removed = None;
            loop {
                tokio::select! {
                    call = b_rx.recv() => {
                        let Some(call) = call else { break; };
                        if !failed_first_prepare && call.method == super::PEER_PREPARE_MEMBER {
                            failed_first_prepare = true;
                            let limit = client
                                .call(
                                    "usage.set",
                                    json!({
                                        "scope": "partitioned_crawl",
                                        "scope_id": "binding",
                                        "usage_kind": "requests",
                                        "amount": 0
                                    }),
                                )
                                .await;
                            assert!(limit.get("result").is_some(), "{limit}");
                            call.answer
                                .send(Err(CallError::new(
                                    &goodfetch_protocol::group::GROUP_MEMBER_UNREACHABLE,
                                    "transient link drop on Start 1 prepare",
                                    &(),
                                )))
                                .unwrap();
                            continue;
                        }
                        if !held_once && call.method == super::PEER_UNREGISTER {
                            held_once = true;
                            held_unreg1 = Some(call);
                            b_unreg1_held.notify_one();
                            continue;
                        }
                        let resp = member_answer(&mut client, &call.method, call.params).await;
                        call.answer.send(resp).unwrap();
                    }
                    () = release_b_unreg1.notified(), if held_unreg1.is_some() => {
                        let held = held_unreg1.take().unwrap();
                        let resp = member_answer(&mut client, &held.method, held.params).await;
                        delayed_removed = resp.as_ref().ok().and_then(|v| v["removed"].as_bool());
                        held.answer.send(resp).unwrap();
                    }
                }
            }
            delayed_removed
        })
    };

    let coordinator = async move {
        let (engine, mut dependencies, _) =
            build_test_engine(&lead, &CrawlRuntime::default(), peer, 1023);
        dependencies.clock = Clock::paused(lead.start_time());
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let (mut writer, mut lines) = connect_and_hello(dialer).await;
            let params = partitioned_start_params(0);
            write_rpc(&mut writer, "start1", "crawl.start", params.clone()).await;
            b_unreg1_held.notified().await;

            write_rpc(&mut writer, "start2", "crawl.start", params).await;
            let start2 = read_rpc_id(&mut lines, "start2").await;
            assert_eq!(start2["error"]["data"]["code"], "limit_reached", "{start2}");

            release_b_unreg1.notify_one();
            let start1 = read_rpc_id(&mut lines, "start1").await;
            assert_eq!(
                start1["error"]["data"]["code"], "group_member_unreachable",
                "{start1}"
            );
        };
        let (served, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            driver
        );
        served.unwrap();
        has_binding(&lead).await
    };

    let (saved_lead, (saved_a, ()), (saved_b, delayed_removed)) =
        tokio::join!(coordinator, worker_a, worker_b);
    assert_eq!(
        delayed_removed,
        Some(true),
        "retiring the final failed attempt on worker-b must delete and return removed=true"
    );
    assert!(
        !saved_lead && !saved_a && !saved_b,
        "double failed start with 0 usage must leave no ghost record: lead={saved_lead} a={saved_a} b={saved_b}"
    );

    // Part B (A2 + positive control): forged `expected_start_token: "superseded"`
    // is rejected on both Single("superseded") and Multiple records, and when
    // Start 2 commits, Start 1's delayed unregister leaves Start 2 intact across
    // cold SQLite reload.
    let guard_env = TestEnv::new();
    let map = admission_map();
    let binding_id = RunId::parse("binding").unwrap();
    run_member_engine_in(&guard_env, "lead", 1024, None, |client| {
        let map = map.clone();
        let binding_id = binding_id.clone();
        async move {
            let mut forged_single = PartitionedCrawlRecord::from_map(
                RunId::parse("forged-single").unwrap(),
                map.clone(),
                10,
            );
            forged_single.start_token = Some("superseded".to_owned());
            client.extensions[super::PEER_REGISTER]
                .handle(
                    super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                    serde_json::to_value(&forged_single).unwrap(),
                )
                .await
                .unwrap();
            let forged_single_res = client.extensions[super::PEER_UNREGISTER]
                .handle(
                    super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                    json!({
                        "crawl_id": "forged-single",
                        "expected_created_at": 10,
                        "expected_start_token": "superseded"
                    }),
                )
                .await
                .unwrap();
            assert_eq!(
                forged_single_res["removed"], false,
                "forged superseded guard must be rejected on Single record: {forged_single_res}"
            );

            // Two attempts on `binding`; Start 2 commits (never unregisters).
            let mut r1 = PartitionedCrawlRecord::from_map(binding_id.clone(), map.clone(), 42);
            r1.start_token = Some("t1".to_owned());
            client.extensions[super::PEER_REGISTER]
                .handle(
                    super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                    serde_json::to_value(&r1).unwrap(),
                )
                .await
                .unwrap();
            let mut r2 = PartitionedCrawlRecord::from_map(binding_id, map, 43);
            r2.start_token = Some("t2".to_owned());
            client.extensions[super::PEER_REGISTER]
                .handle(
                    super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                    serde_json::to_value(&r2).unwrap(),
                )
                .await
                .unwrap();
            let forged_multi_res = client.extensions[super::PEER_UNREGISTER]
                .handle(
                    super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                    json!({
                        "crawl_id": "binding",
                        "expected_created_at": 42,
                        "expected_start_token": "superseded"
                    }),
                )
                .await
                .unwrap();
            assert_eq!(
                forged_multi_res["removed"], false,
                "forged superseded guard must be rejected on Multiple record: {forged_multi_res}"
            );
            // Keep the attached RPC connection alive for all peer-extension
            // calls above (Edition 2024 disjoint capture would otherwise drop
            // `client.writer` early and stop the engine before the final call).
            drop(client);
        }
    })
    .await;

    // Cold reload: delayed Start 1 unregister retires only t1 (`removed: false`),
    // preserving committed Start 2 in SQLite.
    run_member_engine_in(&guard_env, "lead", 1025, None, |client| async move {
        let stale = client.extensions[super::PEER_UNREGISTER]
            .handle(
                super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                json!({
                    "crawl_id": "binding",
                    "expected_created_at": 42,
                    "expected_start_token": "t1"
                }),
            )
            .await
            .unwrap();
        assert_eq!(
            stale["removed"], false,
            "delayed Start 1 unregister must preserve committed Start 2 after cold reload: {stale}"
        );
        drop(client);
    })
    .await;
    assert!(has_crawl(&guard_env, "forged-single").await);
    assert!(has_crawl(&guard_env, "binding").await);
}

/// Regression for R4 Case 3 (B2 Dir A + Dir B): standalone `run.resume` racing
/// an opening `PartitionStartGate` never inherits `StartTicket`, survives
/// failed-start cleanup, and finishes cleanly; `ForwarderFor::Start` refuses
/// to displace a newer `StandaloneResume` forwarder.
#[tokio::test]
async fn concurrent_run_resume_never_steals_opening_ticket_and_is_not_displaced_by_start() {
    with_state_admission_client_policy(
        BlockingPolicy::Threads,
        |mut client, state, map, ctx| async move {
            let slot = &map.slots[0];
            let id = &slot.run_id;

            // Pause after request #1 completes on real clock with short politeness delay.
            client.prepare(slot, &map, "init").await;
            let mut init_params = admission_params(id, "init");
            init_params["settings"]["fetch"] = json!({ "tier": "http" });
            init_params["settings"]["politeness"]["domain"]["delay"] = json!(1_500);
            let started = client.call("crawl.start", init_params).await;
            assert_eq!(started["result"]["started_as"], "new", "{started}");
            client.release(id, "init").await.unwrap();
            client.fetched.notified().await;
            let mut progress_params = json!({ "run_id": id });
            let mut first_completed = false;
            for _ in 0..32 {
                let progress = client.call("run.progress", progress_params.clone()).await;
                let done = progress["result"]["requests"]["succeeded"]
                    .as_u64()
                    .unwrap_or(0)
                    + progress["result"]["requests"]["failed"]
                        .as_u64()
                        .unwrap_or(0);
                if done == 1 {
                    first_completed = true;
                    break;
                }
                assert_eq!(
                    progress["result"]["last"], false,
                    "crawl ended before request #1 completed: {progress}"
                );
                progress_params["after"] = progress["result"]["position"].clone();
            }
            assert!(first_completed, "request #1 must complete before run.pause");
            let paused = client.call("run.pause", json!({ "run_id": id })).await;
            assert_eq!(paused["result"]["stop_reason"]["kind"], "pause", "{paused}");
            assert_eq!(paused["result"]["usage"]["requests"], 1, "{paused}");

            let seq_before_resume = state.forwarder_seq();
            client.prepare(slot, &map, "t1").await;
            write_rpc(
                &mut client.writer,
                "raced_resume",
                "run.resume",
                json!({
                    "run_id": id,
                    "settings": {
                        "fetch": { "tier": "http" },
                        "crawl": { "domain_keys": { "b2.test": "cleared-guard" } },
                        "network": { "resolve": goodfetch_memory_site::resolve(["moving.test"]) },
                        "politeness": { "sharing": "run", "domain": { "concurrency": 1, "delay": 0 } }
                    }
                }),
            )
            .await;

            let mut cleared_guard = false;
            for _ in 0..50_000 {
                if state
                    .registry
                    .read()
                    .domain_keys
                    .get(id)
                    .is_some_and(|dk| dk.key("b2.test") == "cleared-guard")
                {
                    cleared_guard = true;
                    break;
                }
                tokio::task::yield_now().await;
            }
            assert!(cleared_guard, "run.resume never cleared build_run_ops_guard");
            assert!(
                state.live_folder(id).await.is_none(),
                "test must catch run.resume before runs().resume opens the Run"
            );

            let (_, ticket, mut opening) = state
                .take_prepared(id, Some("t1"))
                .expect("t1 still prepared when run.resume cleared guard");
            let ticket = ticket.expect("ticketed start");
            let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::ok("lead"));
            let (_router, h_start) = attach_ticketed_opening_forwarder(
                &state,
                id,
                &map,
                &peer,
                &ctx,
                &ticket,
                &mut opening,
            );

            let resume_reply = read_rpc_id(&mut client.lines, "raced_resume").await;
            assert_eq!(resume_reply["result"]["lifecycle"], "running", "{resume_reply}");

            let h_resume = state
                .registry
                .read()
                .active_forwarders
                .get(id)
                .cloned()
                .expect("run.resume must attach H_resume");
            assert!(
                !Arc::ptr_eq(&h_resume, &h_start),
                "StandaloneResume must replace H_start with its own handle"
            );
            assert!(
                h_resume.start_waiter().is_none(),
                "standalone run.resume must NEVER steal crawl.start's StartTicket"
            );
            assert!(
                h_resume.attached_seq() > seq_before_resume,
                "StandaloneResume must advance forwarder_seq past seq_before_resume"
            );

            state.cleanup_failed_partition_start(id, &h_start, Some(&ticket), &[]);
            drop(opening);

            // Direction B: ForwarderFor::Start carrying max_replaceable_seq < H_resume.attached_seq()
            // must refuse (return None) and leave H_resume intact and running.
            let dir_b_ticket = super::StartTicket {
                sender: "lead".to_owned(),
                epoch: LeadEpoch::new(1),
                token: "dir-b".to_owned(),
            };
            state
                .insert_prepared(
                    PreparedPartition {
                        crawl_id: RunId::parse("binding").unwrap(),
                        partition: 0,
                        run_id: id.clone(),
                        map: map.clone(),
                        initial_seeds: Vec::new(),
                        initial_held_domains: Vec::new(),
                    },
                    Some(dir_b_ticket.clone()),
                    None,
                )
                .unwrap();
            let (_, _, dir_b_opening) = state.take_prepared(id, Some("dir-b")).unwrap();
            let displaced = state.attach_forwarder(
                super::forwarder::ForwarderTarget {
                    crawl_id: RunId::parse("binding").unwrap(),
                    local_partition: 0,
                    local_run_id: id.clone(),
                    map: state.live_map_handle(&RunId::parse("binding").unwrap(), map.clone()),
                    domain_keys: Arc::new(goodfetch_frontier::DomainKeys::default()),
                    run_folder: None,
                    durability: super::forwarder::ForwardDurabilityPolicy::default(),
                    delivery_deadline: super::forwarder::DEFAULT_FORWARD_DELIVERY_DEADLINE,
                },
                peer,
                &ctx,
                &super::ForwarderFor::Start {
                    ticket: Some(dir_b_ticket),
                    max_replaceable_seq: seq_before_resume,
                },
            );
            assert!(
                displaced.is_none(),
                "ForwarderFor::Start must refuse to displace newer StandaloneResume forwarder"
            );
            drop(dir_b_opening);
            assert!(
                state
                    .registry
                    .read()
                    .active_forwarders
                    .get(id)
                    .is_some_and(|current| Arc::ptr_eq(current, &h_resume)),
                "H_resume must remain active after refused ForwarderFor::Start and drop"
            );

            let fwd = client.extensions[super::PEER_FORWARD_STATUS]
                .handle(super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)), json!({ "run_id": id }))
                .await;
            assert!(fwd.is_ok(), "failed start cleanup must preserve H_resume: {fwd:?}");
            let report = client.call("run.report", json!({ "run_id": id })).await;
            assert_eq!(report["result"]["lifecycle"], "finished", "{report}");
            assert_eq!(report["result"]["usage"]["requests"], 2, "{report}");
        },
    )
    .await;
}

/// Regression for R4 Case 4 (B3): a non-slot Group member starting a
/// pre-existing named crawl learns `existed: true` from Lead's
/// `RegisterHandler` and never sends `run.abort` to an older unticketed peer on
/// `GROUP_MEMBER_UNREACHABLE`.
#[tokio::test(start_paused = true)]
async fn non_slot_member_start_on_preexisting_crawl_never_aborts_older_peer_and_learns_existed_from_lead()
 {
    let lead_env = TestEnv::new();
    let worker_c_env = TestEnv::new();
    let (a_tx, mut a_rx) = tokio::sync::mpsc::channel(16);
    let (b_tx, mut b_rx) = tokio::sync::mpsc::channel(16);
    let (lead_ext_tx, mut lead_ext_rx) = tokio::sync::mpsc::channel::<MemberCall>(16);

    let routes = vec![
        MemberRoute {
            member: "worker-a".to_owned(),
            peer_address: "worker-a:9671".to_owned(),
            advertise_url: None,
        },
        MemberRoute {
            member: "worker-b".to_owned(),
            peer_address: "worker-b:9671".to_owned(),
            advertise_url: None,
        },
    ];
    let mut lead_peer_inner = ScriptedPeer::ok("lead").with_eligible(routes.clone());
    lead_peer_inner.workers = BTreeMap::from([
        ("worker-a".to_owned(), a_tx.clone()),
        ("worker-b".to_owned(), b_tx.clone()),
    ]);
    let lead_peer: Arc<dyn GroupPeer> = Arc::new(lead_peer_inner);

    let mut worker_c_peer_inner = ScriptedPeer::ok("worker-c").with_eligible(routes);
    worker_c_peer_inner.is_lead = false;
    worker_c_peer_inner.lead_channel = Some(lead_ext_tx);
    worker_c_peer_inner.workers =
        BTreeMap::from([("worker-a".to_owned(), a_tx), ("worker-b".to_owned(), b_tx)]);
    let worker_c_peer: Arc<dyn GroupPeer> = Arc::new(worker_c_peer_inner);

    let b_first_fetched = Arc::new(tokio::sync::Notify::new());
    let pre_existing_live = Arc::new(tokio::sync::Notify::new());
    let worker_c_done = Arc::new(tokio::sync::Notify::new());
    let lead_register_reply = Arc::new(Mutex::new(None::<Value>));

    let worker_a = run_member_engine("worker-a", 1051, None, |mut client| async move {
        serve_member_calls(&mut client, &mut a_rx).await;
    });

    let worker_b = {
        let b_first_fetched = Arc::clone(&b_first_fetched);
        run_member_engine(
            "worker-b",
            1052,
            Some(Arc::clone(&b_first_fetched)),
            move |mut client| async move {
                let mut start_count = 0_usize;
                let mut saw_abort = false;
                while let Some(MemberCall {
                    method,
                    mut params,
                    answer,
                }) = b_rx.recv().await
                {
                    if method == super::PEER_PREPARE_MEMBER {
                        params.as_object_mut().unwrap().remove("admission");
                        if start_count >= 1 {
                            answer
                                .send(Ok(json!({ "ok": true, "prepared_marker": true })))
                                .unwrap();
                            continue;
                        }
                    }
                    if method == goodfetch_protocol::run::RUN_ABORT.name {
                        saw_abort = true;
                    }
                    if method == CRAWL_START.name {
                        start_count += 1;
                        if start_count == 2 {
                            answer
                                .send(Err(CallError::new(
                                    &goodfetch_protocol::group::GROUP_MEMBER_UNREACHABLE,
                                    "link dropped on non-slot start to pre-existing older peer",
                                    &(),
                                )))
                                .unwrap();
                            continue;
                        }
                    }
                    let resp = member_answer(&mut client, &method, params).await;
                    answer.send(resp).unwrap();
                }
                let report = client
                    .call("run.report", json!({ "run_id": "binding-p1" }))
                    .await;
                (saw_abort, report)
            },
        )
    };

    let lead_node = {
        let b_first_fetched = Arc::clone(&b_first_fetched);
        let pre_existing_live = Arc::clone(&pre_existing_live);
        let worker_c_done = Arc::clone(&worker_c_done);
        let lead_register_reply = Arc::clone(&lead_register_reply);
        async move {
            let (engine, mut dependencies, extensions) =
                build_test_engine(&lead_env, &CrawlRuntime::default(), lead_peer, 1053);
            dependencies.clock = Clock::paused(lead_env.start_time());
            let (network, dialer) = transport::in_memory();
            let driver = async {
                let (mut writer, mut lines) = connect_and_hello(dialer).await;
                let start1 = send_rpc(
                    &mut writer,
                    &mut lines,
                    "start1",
                    "crawl.start",
                    partitioned_start_params(10_000),
                )
                .await;
                assert_eq!(start1["result"]["run_id"], "binding", "{start1}");
                b_first_fetched.notified().await;
                pre_existing_live.notify_one();

                loop {
                    tokio::select! {
                        call = lead_ext_rx.recv() => {
                            let Some(call) = call else { break; };
                            let resp = extensions[call.method.as_str()]
                                .handle(super::test_support::test_ext_ctx("worker-c".to_owned(), LeadEpoch::new(1)), call.params)
                                .await;
                            if call.method == super::PEER_REGISTER {
                                *lead_register_reply.lock() = resp.as_ref().ok().cloned();
                            }
                            call.answer.send(resp).unwrap();
                        }
                        () = worker_c_done.notified() => break,
                    }
                }
            };
            let (served, ()) = tokio::join!(
                engine.run_attached(Network::InMemory(network), dependencies),
                driver
            );
            served.unwrap();
        }
    };

    let worker_c_node = {
        let pre_existing_live = Arc::clone(&pre_existing_live);
        let worker_c_done = Arc::clone(&worker_c_done);
        async move {
            pre_existing_live.notified().await;
            let (engine, mut dependencies, _) =
                build_test_engine(&worker_c_env, &CrawlRuntime::default(), worker_c_peer, 1054);
            dependencies.clock = Clock::paused(worker_c_env.start_time());
            let (network, dialer) = transport::in_memory();
            let driver = async {
                let (mut writer, mut lines) = connect_and_hello(dialer).await;
                let start_c = send_rpc(
                    &mut writer,
                    &mut lines,
                    "start_c",
                    "crawl.start",
                    partitioned_start_params(10_000),
                )
                .await;
                worker_c_done.notify_one();
                start_c
            };
            let (served, start_c) = tokio::join!(
                engine.run_attached(Network::InMemory(network), dependencies),
                driver
            );
            served.unwrap();
            start_c
        }
    };

    let ((), start_c, (_, ()), (_, (saw_abort_b, report_b))) =
        tokio::join!(lead_node, worker_c_node, worker_a, worker_b);

    let lead_reply = lead_register_reply.lock().clone();
    assert_eq!(
        lead_reply.as_ref().and_then(|v| v["existed"].as_bool()),
        Some(true),
        "Lead RegisterHandler must report existed=true to non-slot member: {lead_reply:?}"
    );
    assert_eq!(
        start_c["error"]["data"]["code"], "group_member_unreachable",
        "{start_c}"
    );
    assert_eq!(start_c["error"]["data"]["run_id"], "binding", "{start_c}");
    assert_eq!(start_c["error"]["data"]["retryable"], false, "{start_c}");
    assert!(
        !saw_abort_b,
        "non-slot member start on pre-existing crawl must never abort older peer: {start_c}"
    );
    assert_eq!(
        report_b["result"]["usage"]["requests"], 2,
        "pre-existing crawl on older peer must complete both requests: {report_b}"
    );

    // Older Lead compatibility (ADR 0055): a non-Lead receiving `{"ok": true}`
    // without `"existed"` on a caller-supplied `run_id` fails closed to
    // `existed = true` and sends zero `PEER_UNREGISTER` calls on rollback.
    let older_lead_env = TestEnv::new();
    let unregisters = Arc::new(Mutex::new(Vec::<String>::new()));
    let unreg_lead = Arc::clone(&unregisters);
    let unreg_member = Arc::clone(&unregisters);
    let mut older_lead_peer = ScriptedPeer::with_lead(
        "worker-c",
        move |method, payload| {
            if method == super::PEER_PREPARE_MEMBER {
                return Err(super::start_conflict(
                    RunId::parse(payload["run_id"].as_str().unwrap()).unwrap(),
                    "busy on older-lead check",
                ));
            }
            if method == super::PEER_UNREGISTER {
                unreg_member
                    .lock()
                    .push(payload["crawl_id"].as_str().unwrap_or_default().to_owned());
            }
            Ok(json!({ "ok": true }))
        },
        move |method, payload| {
            if method == super::PEER_UNREGISTER {
                unreg_lead
                    .lock()
                    .push(payload["crawl_id"].as_str().unwrap_or_default().to_owned());
            }
            // Older Lead replies without `"existed"`.
            Ok(json!({ "ok": true }))
        },
        |_, _| Ok(json!({ "ok": true })),
    )
    .with_eligible(vec![
        MemberRoute {
            member: "worker-a".to_owned(),
            peer_address: "worker-a:9671".to_owned(),
            advertise_url: None,
        },
        MemberRoute {
            member: "worker-b".to_owned(),
            peer_address: "worker-b:9671".to_owned(),
            advertise_url: None,
        },
    ]);
    older_lead_peer.is_lead = false;
    let (engine, mut dependencies, _) = build_test_engine(
        &older_lead_env,
        &CrawlRuntime::default(),
        Arc::new(older_lead_peer),
        1055,
    );
    dependencies.clock = Clock::paused(older_lead_env.start_time());
    let (network, dialer) = transport::in_memory();
    let driver = async {
        let (mut writer, mut lines) = connect_and_hello(dialer).await;
        send_rpc(
            &mut writer,
            &mut lines,
            "older_lead_start",
            "crawl.start",
            partitioned_start_params(0),
        )
        .await
    };
    let (served, older_reply) = tokio::join!(
        engine.run_attached(Network::InMemory(network), dependencies),
        driver
    );
    served.unwrap();
    assert_eq!(
        older_reply["error"]["data"]["code"], "run_busy",
        "{older_reply}"
    );
    assert!(
        unregisters.lock().is_empty(),
        "older Lead omitting `existed` must fail closed and send zero PEER_UNREGISTER calls: {:?}",
        *unregisters.lock()
    );
}

/// Regression for R4 Case 5 (B3b): a superseded fresh start with a
/// caller-supplied `run_id` never sends `run.abort` on `Unavailable` to an
/// older peer that may already be running a winning replacement start.
#[tokio::test(start_paused = true)]
async fn superseded_named_start_never_aborts_winning_replacement_on_older_peer() {
    let lead = TestEnv::new();
    let (peer, mut a_rx, mut b_rx) = two_worker_topology();
    let b_start1_held = Arc::new(tokio::sync::Notify::new());
    let b_start2_fetched = Arc::new(tokio::sync::Notify::new());
    let release_b_start1_err = Arc::new(tokio::sync::Notify::new());

    let worker_a = run_member_engine("worker-a", 1061, None, |mut client| async move {
        let mut saw_first_start = false;
        while let Some(MemberCall {
            method,
            params,
            answer,
        }) = a_rx.recv().await
        {
            let resp = member_answer(&mut client, &method, params).await;
            if method == CRAWL_START.name && !saw_first_start {
                saw_first_start = true;
                let _ = client
                    .call("run.pause", json!({ "run_id": "binding-p0" }))
                    .await;
            }
            answer.send(resp).unwrap();
        }
    });

    let worker_b = {
        let b_start1_held = Arc::clone(&b_start1_held);
        let b_start2_fetched = Arc::clone(&b_start2_fetched);
        let release_b_start1_err = Arc::clone(&release_b_start1_err);
        run_member_engine(
            "worker-b",
            1062,
            Some(Arc::clone(&b_start2_fetched)),
            move |mut client| async move {
                let mut held_start1: Option<MemberCall> = None;
                let mut held_once = false;
                let mut saw_abort = false;
                loop {
                    tokio::select! {
                        call = b_rx.recv() => {
                            let Some(call) = call else { break; };
                            if call.method == super::PEER_PREPARE_MEMBER {
                                let mut params = call.params;
                                params.as_object_mut().unwrap().remove("admission");
                                let resp = member_answer(&mut client, &call.method, params).await;
                                call.answer.send(resp).unwrap();
                                continue;
                            }
                            if !held_once && call.method == CRAWL_START.name {
                                held_once = true;
                                held_start1 = Some(call);
                                b_start1_held.notify_one();
                                continue;
                            }
                            if call.method == goodfetch_protocol::run::RUN_ABORT.name {
                                saw_abort = true;
                            }
                            let resp = member_answer(&mut client, &call.method, call.params).await;
                            call.answer.send(resp).unwrap();
                        }
                        () = release_b_start1_err.notified(), if held_start1.is_some() => {
                            let held = held_start1.take().unwrap();
                            held.answer
                                .send(Err(CallError::new(
                                    &goodfetch_protocol::group::GROUP_MEMBER_UNREACHABLE,
                                    "Start 1 crawl.start dropped before delivery and timed out",
                                    &(),
                                )))
                                .unwrap();
                        }
                    }
                }
                let report = client
                    .call("run.report", json!({ "run_id": "binding-p1" }))
                    .await;
                (saw_abort, report)
            },
        )
    };

    let coordinator = async move {
        let (engine, mut dependencies, _) =
            build_test_engine(&lead, &CrawlRuntime::default(), peer, 1063);
        dependencies.clock = Clock::paused(lead.start_time());
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let (mut writer, mut lines) = connect_and_hello(dialer).await;
            let params = partitioned_start_params(10_000);
            write_rpc(&mut writer, "start1", "crawl.start", params.clone()).await;
            b_start1_held.notified().await;

            write_rpc(&mut writer, "start2", "crawl.start", params).await;
            let start2 = read_rpc_id(&mut lines, "start2").await;
            assert_eq!(start2["result"]["run_id"], "binding", "{start2}");
            b_start2_fetched.notified().await;

            release_b_start1_err.notify_one();
            let start1 = read_rpc_id(&mut lines, "start1").await;
            assert_eq!(
                start1["error"]["data"]["code"], "group_member_unreachable",
                "{start1}"
            );
            assert_eq!(start1["error"]["data"]["retryable"], false, "{start1}");
        };
        let (served, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            driver
        );
        served.unwrap();
    };

    let ((), (_, ()), (_, (saw_abort_b, report_b))) = tokio::join!(coordinator, worker_a, worker_b);
    assert!(
        !saw_abort_b,
        "superseded named Start 1 must never send run.abort to winning Start 2 on older peer"
    );
    assert_eq!(
        report_b["result"]["usage"]["requests"], 2,
        "winning Start 2 must finish both requests: {report_b}"
    );
}

/// Regression for R4 Case 6 (B4 + A3): unticketed `GateState::OpeningCancellable`
/// transitions to `OpeningUnheldLaunched` on `attach_forwarder` so post-attach
/// `unprepare_member(None)` returns `removed: false` and `crawl.start` returns
/// `Ok(new)` instead of misclassifying a live Run as `RUN_BUSY`; unsettled
/// `OpeningPartition::drop` reclaims its cancellable forwarder from
/// `active_forwarders` and `active_protected_crawls`.
#[tokio::test]
async fn unticketed_opening_unprepare_cancels_only_before_launch_and_drop_reclaims_cancellable_forwarder()
 {
    with_state_admission_client_policy(
        BlockingPolicy::Threads,
        |mut client, state, map, ctx| async move {
            let slot = &map.slots[0];
            let id = &slot.run_id;
            let limit = client
                .call(
                    "usage.set",
                    json!({
                        "scope": "partitioned_crawl",
                        "scope_id": "binding",
                        "usage_kind": "requests",
                        "amount": 2
                    }),
                )
                .await;
            assert!(limit.get("result").is_some(), "{limit}");

            // Part A (B4 post-attach): unticketed prepare -> crawl.start attaches
            // forwarder (transitions to UnheldLaunched) -> unprepare(None) arrives
            // while start_partition is opening on the blocking pool.
            let prepared = PreparedPartition {
                crawl_id: RunId::parse("binding").unwrap(),
                partition: slot.partition,
                run_id: id.clone(),
                map: map.clone(),
                initial_seeds: vec![
                    seed("https://moving.test/first"),
                    seed("https://moving.test/second"),
                ],
                initial_held_domains: Vec::new(),
            };
            client.extensions[super::PEER_PREPARE_MEMBER]
                .handle(
                    super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                    serde_json::to_value(super::PrepareMemberRequest {
                        prepared,
                        admission: None,
                    })
                    .unwrap(),
                )
                .await
                .unwrap();

            let mut params = admission_params(id, "unused");
            params["settings"][super::PARTITION_MEMBER_START_MARKER] = json!(true);
            params["settings"]["politeness"]["domain"]["delay"] = json!(0);
            write_rpc(&mut client.writer, "unticketed_start", "crawl.start", params).await;

            let mut saw_attached = false;
            for _ in 0..10_000 {
                if client.extensions[super::PEER_FORWARD_STATUS]
                    .handle(super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)), json!({ "run_id": id }))
                    .await
                    .is_ok()
                {
                    saw_attached = true;
                    break;
                }
                tokio::task::yield_now().await;
            }
            assert!(saw_attached, "unticketed start never attached its forwarder");

            let unprep = client.extensions[super::PEER_UNPREPARE_MEMBER]
                .handle(super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)), json!({ "run_id": id }))
                .await
                .unwrap();
            let start_reply = read_rpc_id(&mut client.lines, "unticketed_start").await;
            let report = client.call("run.report", json!({ "run_id": id })).await;
            let ledger = client.call("usage.list", json!({})).await;

            assert_eq!(
                unprep["removed"], false,
                "post-attach unticketed unprepare must return removed=false: {unprep}"
            );
            assert_eq!(
                start_reply["result"]["started_as"], "new",
                "live unticketed Run must return Ok(new), never RUN_BUSY: {start_reply}"
            );
            assert_eq!(report["result"]["usage"]["requests"], 2, "{report}");
            assert_eq!(ledger["result"]["limits"][0]["charged"], 2, "{ledger}");

            // Part B (B4 pre-attach): unticketed unprepare arriving BEFORE
            // `attach_forwarder` cancels cleanly (removed=true), blocks
            // `attach_forwarder`, and leaves 0 requests / 0 extra charges.
            let pre_id = &map.slots[1].run_id;
            let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::ok("lead"));
            let pre_prepared = PreparedPartition {
                crawl_id: RunId::parse("binding").unwrap(),
                partition: map.slots[1].partition,
                run_id: pre_id.clone(),
                map: map.clone(),
                initial_seeds: vec![seed("https://moving.test/first")],
                initial_held_domains: Vec::new(),
            };
            client.extensions[super::PEER_PREPARE_MEMBER]
                .handle(
                    super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                    serde_json::to_value(super::PrepareMemberRequest {
                        prepared: pre_prepared,
                        admission: None,
                    })
                    .unwrap(),
                )
                .await
                .unwrap();
            let (_, pre_ticket, pre_opening) = state.take_prepared(pre_id, None).unwrap();
            assert!(pre_ticket.is_none());
            let pre_unprep = client.extensions[super::PEER_UNPREPARE_MEMBER]
                .handle(
                    super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                    json!({ "run_id": pre_id }),
                )
                .await
                .unwrap();
            assert_eq!(
                pre_unprep["removed"], true,
                "pre-attach unticketed unprepare must cancel and return removed=true: {pre_unprep}"
            );
            let pre_attach = state.attach_forwarder(
                super::forwarder::ForwarderTarget {
                    crawl_id: RunId::parse("binding").unwrap(),
                    local_partition: 1,
                    local_run_id: pre_id.clone(),
                    map: state.live_map_handle(&RunId::parse("binding").unwrap(), map.clone()),
                    domain_keys: Arc::new(goodfetch_frontier::DomainKeys::default()),
                    run_folder: None,
                    durability: super::forwarder::ForwardDurabilityPolicy::default(),
                    delivery_deadline: super::forwarder::DEFAULT_FORWARD_DELIVERY_DEADLINE,
                },
                Arc::clone(&peer),
                &ctx,
                &super::ForwarderFor::Start {
                    ticket: None,
                    max_replaceable_seq: state.forwarder_seq(),
                },
            );
            assert!(
                pre_attach.is_none(),
                "attach_forwarder must refuse cancelled pre-attach unticketed Opening"
            );
            assert!(!pre_opening.admitted(state.monotonic_now()));
            assert!(!state.registry.read().prepared.contains_key(pre_id));

            // Part C (A3): dropping an unsettled ticketed OpeningPartition after
            // `attach_forwarder` removes its forwarder from `active_forwarders`,
            // stops the forwarder task (`is_finished()`), releases
            // `active_protected_crawls`, and allows immediate `t + 0ms` retry.
            state.registry.write().active_forwarders.clear();
            client.prepare(&map.slots[1], &map, "a3-drop").await;
            let (_, ticket, mut opening) = state.take_prepared(pre_id, Some("a3-drop")).unwrap();
            let ticket = ticket.expect("ticketed start");
            let (_router, handle) = state
                .attach_forwarder(
                    super::forwarder::ForwarderTarget {
                        crawl_id: RunId::parse("binding").unwrap(),
                        local_partition: 1,
                        local_run_id: pre_id.clone(),
                        map: state.live_map_handle(&RunId::parse("binding").unwrap(), map.clone()),
                        domain_keys: Arc::new(goodfetch_frontier::DomainKeys::default()),
                        run_folder: None,
                        durability: super::forwarder::ForwardDurabilityPolicy::default(),
                        delivery_deadline: super::forwarder::DEFAULT_FORWARD_DELIVERY_DEADLINE,
                    },
                    peer,
                    &ctx,
                    &super::ForwarderFor::Start {
                        ticket: Some(ticket.clone()),
                        max_replaceable_seq: state.forwarder_seq(),
                    },
                )
                .expect("ticketed Opening attaches forwarder");
            opening.record_attached(&handle);
            let decision_rx = handle
                .start_waiter()
                .expect("ticketed start attaches StartWaiter")
                .subscribe_decision();
            drop(opening);

            assert!(
                !state.registry.read().active_forwarders.contains_key(pre_id),
                "unsettled OpeningPartition::drop must remove cancellable handle from active_forwarders"
            );
            assert!(
                !state
                    .active_protected_crawls()
                    .contains(&RunId::parse("binding").unwrap()),
                "unsettled OpeningPartition::drop must release active_protected_crawls protection"
            );
            assert!(!state.registry.read().prepared.contains_key(pre_id));
            assert_eq!(
                *decision_rx.borrow(),
                super::start_gate::GateDecision::Cancelled
            );
            assert!(!state.release_start(pre_id, &ticket));
            for _ in 0..1_000 {
                if handle.is_finished() {
                    break;
                }
                tokio::task::yield_now().await;
            }
            assert!(
                handle.is_finished(),
                "unsettled OpeningPartition::drop must stop the spawned forwarder task"
            );
            client.prepare(&map.slots[1], &map, "a3-retry").await;
        },
    )
    .await;
}

fn two_worker_routes() -> Vec<MemberRoute> {
    vec![
        MemberRoute {
            member: "worker-a".to_owned(),
            peer_address: "worker-a:9671".to_owned(),
            advertise_url: None,
        },
        MemberRoute {
            member: "worker-b".to_owned(),
            peer_address: "worker-b:9671".to_owned(),
            advertise_url: None,
        },
    ]
}

async fn serve_extension_until_done(
    extensions: BTreeMap<&'static str, Arc<dyn PeerExtensionHandler>>,
    sender: &str,
    rx: &mut tokio::sync::mpsc::Receiver<MemberCall>,
    done: &tokio::sync::Notify,
) {
    loop {
        tokio::select! {
            call = rx.recv() => {
                let Some(call) = call else { break; };
                let resp = extensions[call.method.as_str()]
                    .handle(super::test_support::test_ext_ctx(sender.to_owned(), LeadEpoch::new(1)), call.params)
                    .await;
                let _ = call.answer.send(resp);
            }
            () = done.notified() => break,
        }
    }
}

/// Regression for R4b Defect 1: overlapping failed starts on a real Lead (where
/// `call_lead_extension` dispatches locally to Lead's own `RegisterHandler`)
/// must broadcast each attempt's own `start_token` (never `"superseded"`),
/// retire each failed attempt on `LaunchFailure::Rejected`, and leave zero
/// ghost records across Lead, `worker-a`, and `worker-b`.
#[tokio::test(start_paused = true)]
async fn overlapping_double_failed_start_on_real_lead_leaves_no_ghost_across_three_members() {
    let lead_env = TestEnv::new();
    let (a_tx, mut a_rx) = tokio::sync::mpsc::channel(32);
    let (b_tx, mut b_rx) = tokio::sync::mpsc::channel(32);
    let (lead_self_tx, mut lead_self_rx) = tokio::sync::mpsc::channel::<MemberCall>(32);

    let mut lead_peer = ScriptedPeer::ok("lead").with_eligible(two_worker_routes());
    lead_peer.is_lead = true;
    lead_peer.lead_channel = Some(lead_self_tx);
    lead_peer.workers =
        BTreeMap::from([("worker-a".to_owned(), a_tx), ("worker-b".to_owned(), b_tx)]);
    let lead_peer: Arc<dyn GroupPeer> = Arc::new(lead_peer);

    let b_prep1_held = Arc::new(tokio::sync::Notify::new());
    let release_b_prep1 = Arc::new(tokio::sync::Notify::new());

    let worker_a = run_member_engine("worker-a", 2011, None, |mut client| async move {
        serve_member_calls(&mut client, &mut a_rx).await;
    });

    let worker_b = {
        let b_prep1_held = Arc::clone(&b_prep1_held);
        let release_b_prep1 = Arc::clone(&release_b_prep1);
        run_member_engine("worker-b", 2012, None, move |mut client| async move {
            let mut prep_count = 0_usize;
            let mut held_prep1: Option<MemberCall> = None;
            loop {
                tokio::select! {
                    call = b_rx.recv() => {
                        let Some(call) = call else { break; };
                        if call.method == super::PEER_PREPARE_MEMBER {
                            prep_count += 1;
                            if prep_count == 1 {
                                held_prep1 = Some(call);
                                b_prep1_held.notify_one();
                                continue;
                            }
                            let _ = call.answer.send(Err(CallError::new(
                                &goodfetch_protocol::group::GROUP_MEMBER_UNREACHABLE,
                                "worker-b unreachable on second prepare",
                                &(),
                            )));
                            continue;
                        }
                        let resp = member_answer(&mut client, &call.method, call.params).await;
                        let _ = call.answer.send(resp);
                    }
                    () = release_b_prep1.notified(), if held_prep1.is_some() => {
                        let held = held_prep1.take().unwrap();
                        let _ = held.answer.send(Err(CallError::new(
                            &goodfetch_protocol::group::GROUP_MEMBER_UNREACHABLE,
                            "worker-b unreachable on first prepare",
                            &(),
                        )));
                    }
                }
            }
        })
    };

    let coordinator = async move {
        let (engine, mut dependencies, extensions) =
            build_test_engine(&lead_env, &CrawlRuntime::default(), lead_peer, 2013);
        dependencies.clock = Clock::paused(lead_env.start_time());
        let (network, dialer) = transport::in_memory();
        let done = Arc::new(tokio::sync::Notify::new());
        let lead_self_srv =
            serve_extension_until_done(extensions, "lead", &mut lead_self_rx, &done);
        let driver = async {
            let (mut writer, mut lines) = connect_and_hello(dialer).await;
            let params = partitioned_start_params(0);
            write_rpc(&mut writer, "start1", "crawl.start", params.clone()).await;
            b_prep1_held.notified().await;

            write_rpc(&mut writer, "start2", "crawl.start", params).await;
            let start2 = read_rpc_id(&mut lines, "start2").await;
            assert_eq!(start2["error"]["data"]["code"], "run_busy", "{start2}");

            release_b_prep1.notify_one();
            let start1 = read_rpc_id(&mut lines, "start1").await;
            assert_eq!(
                start1["error"]["data"]["code"], "group_member_unreachable",
                "{start1}"
            );
            done.notify_one();
        };
        let (served, (), ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            driver,
            lead_self_srv
        );
        served.unwrap();
        has_binding(&lead_env).await
    };

    let (saved_lead, (saved_a, ()), (saved_b, ())) = tokio::join!(coordinator, worker_a, worker_b);
    assert!(
        !saved_lead && !saved_a && !saved_b,
        "overlapping failed starts with 0 usage must leave no ghost record: lead={saved_lead} a={saved_a} b={saved_b}"
    );
}

/// Regression for R4b Defect 1: when a non-Lead (`worker-a`) runs a failed
/// Start 2 while Start 1's `PEER_UNREGISTER` to `worker-a` is still in flight,
/// retiring Start 2 and then delivering Start 1's delayed unregister must leave
/// zero ghost records across Lead, `worker-a`, and `worker-b`.
#[tokio::test(start_paused = true)]
async fn delayed_worker_unregister_with_non_lead_failed_start_leaves_no_ghost_across_three_members()
{
    let lead_env = TestEnv::new();
    let worker_a_env = TestEnv::new();
    let (a_tx, mut a_rx) = tokio::sync::mpsc::channel(32);
    let (b_tx, mut b_rx) = tokio::sync::mpsc::channel(32);
    let (lead_ext_tx, mut lead_ext_rx) = tokio::sync::mpsc::channel::<MemberCall>(32);

    let mut lead_peer = ScriptedPeer::ok("lead").with_eligible(two_worker_routes());
    lead_peer.is_lead = true;
    lead_peer.workers = BTreeMap::from([
        ("worker-a".to_owned(), a_tx),
        ("worker-b".to_owned(), b_tx.clone()),
    ]);
    let lead_peer: Arc<dyn GroupPeer> = Arc::new(lead_peer);

    let mut worker_a_peer = ScriptedPeer::ok("worker-a").with_eligible(two_worker_routes());
    worker_a_peer.is_lead = false;
    worker_a_peer.lead_channel = Some(lead_ext_tx);
    worker_a_peer.workers = BTreeMap::from([("worker-b".to_owned(), b_tx)]);
    let worker_a_peer: Arc<dyn GroupPeer> = Arc::new(worker_a_peer);

    let a_unreg1_held = Arc::new(tokio::sync::Notify::new());
    let release_a_unreg1 = Arc::new(tokio::sync::Notify::new());
    let start2_done = Arc::new(tokio::sync::Notify::new());
    let start1_done = Arc::new(tokio::sync::Notify::new());

    let worker_b = run_member_engine("worker-b", 2021, None, |mut client| async move {
        while let Some(call) = b_rx.recv().await {
            if call.method == super::PEER_PREPARE_MEMBER {
                let _ = call.answer.send(Err(CallError::new(
                    &goodfetch_protocol::group::GROUP_MEMBER_UNREACHABLE,
                    "worker-b unreachable on prepare",
                    &(),
                )));
                continue;
            }
            let resp = member_answer(&mut client, &call.method, call.params).await;
            let _ = call.answer.send(resp);
        }
    });

    let worker_a_node = {
        let a_unreg1_held = Arc::clone(&a_unreg1_held);
        let release_a_unreg1 = Arc::clone(&release_a_unreg1);
        let start2_done = Arc::clone(&start2_done);
        let start1_done = Arc::clone(&start1_done);
        async move {
            let (engine, mut dependencies, extensions) =
                build_test_engine(&worker_a_env, &CrawlRuntime::default(), worker_a_peer, 2022);
            dependencies.clock = Clock::paused(worker_a_env.start_time());
            let (network, dialer) = transport::in_memory();
            let ext_srv = async {
                let mut held_unreg: Option<MemberCall> = None;
                let mut held_once = false;
                loop {
                    tokio::select! {
                        call = a_rx.recv() => {
                            let Some(call) = call else { break; };
                            if !held_once && call.method == super::PEER_UNREGISTER {
                                held_once = true;
                                held_unreg = Some(call);
                                a_unreg1_held.notify_one();
                                continue;
                            }
                            let resp = extensions[call.method.as_str()]
                                .handle(super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)), call.params)
                                .await;
                            let _ = call.answer.send(resp);
                        }
                        () = release_a_unreg1.notified(), if held_unreg.is_some() => {
                            let held = held_unreg.take().unwrap();
                            let resp = extensions[held.method.as_str()]
                                .handle(super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)), held.params)
                                .await;
                            let _ = held.answer.send(resp);
                        }
                    }
                }
            };
            let driver = async {
                let (mut writer, mut lines) = connect_and_hello(dialer).await;
                a_unreg1_held.notified().await;
                let start2 = send_rpc(
                    &mut writer,
                    &mut lines,
                    "start2_on_a",
                    "crawl.start",
                    partitioned_start_params(0),
                )
                .await;
                assert_eq!(
                    start2["error"]["data"]["code"], "group_member_unreachable",
                    "{start2}"
                );
                release_a_unreg1.notify_one();
                start2_done.notify_one();
                start1_done.notified().await;
            };
            let (served, (), ()) = tokio::join!(
                engine.run_attached(Network::InMemory(network), dependencies),
                driver,
                ext_srv
            );
            served.unwrap();
            has_binding(&worker_a_env).await
        }
    };

    let lead_node = async move {
        let (engine, mut dependencies, extensions) =
            build_test_engine(&lead_env, &CrawlRuntime::default(), lead_peer, 2023);
        dependencies.clock = Clock::paused(lead_env.start_time());
        let (network, dialer) = transport::in_memory();
        let done_srv = Arc::new(tokio::sync::Notify::new());
        let lead_srv =
            serve_extension_until_done(extensions, "worker-a", &mut lead_ext_rx, &done_srv);
        let driver = async {
            let (mut writer, mut lines) = connect_and_hello(dialer).await;
            let start1 = send_rpc(
                &mut writer,
                &mut lines,
                "start1_on_lead",
                "crawl.start",
                partitioned_start_params(0),
            )
            .await;
            assert_eq!(
                start1["error"]["data"]["code"], "group_member_unreachable",
                "{start1}"
            );
            start2_done.notified().await;
            start1_done.notify_one();
            done_srv.notify_one();
        };
        let (served, (), ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            driver,
            lead_srv
        );
        served.unwrap();
        has_binding(&lead_env).await
    };

    let (saved_lead, saved_a, (saved_b, ())) = tokio::join!(lead_node, worker_a_node, worker_b);
    assert!(
        !saved_lead && !saved_a && !saved_b,
        "non-Lead Start 2 with delayed worker-a unregister must leave no ghost: lead={saved_lead} a={saved_a} b={saved_b}"
    );
}

type UnregisterLog = Arc<Mutex<Vec<String>>>;

fn recording_unregister_peer() -> (Arc<dyn GroupPeer>, UnregisterLog, UnregisterLog) {
    let lead_unreg_sent = Arc::new(Mutex::new(Vec::<String>::new()));
    let worker_unreg_sent = Arc::new(Mutex::new(Vec::<String>::new()));
    let lead_rec = Arc::clone(&lead_unreg_sent);
    let worker_rec = Arc::clone(&worker_unreg_sent);
    let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::with_lead(
        "lead",
        move |method, payload| {
            if method == super::PEER_UNREGISTER {
                worker_rec.lock().push(
                    payload["expected_start_token"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                );
            }
            Ok(json!({ "ok": true, "removed": false }))
        },
        move |method, payload| {
            if method == super::PEER_UNREGISTER {
                lead_rec.lock().push(
                    payload["expected_start_token"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                );
            }
            Ok(json!({ "ok": true, "removed": false }))
        },
        |_, _| Ok(json!({ "ok": true })),
    ));
    (peer, lead_unreg_sent, worker_unreg_sent)
}

/// Regression for R4b Defect 1: `unregister_failed_start` must still fan out
/// guarded `PEER_UNREGISTER` to Lead and remote slot members when local
/// `State::unregister` retires one attempt from `RegistrationAttempts::Multiple`.
#[tokio::test(start_paused = true)]
async fn unregister_failed_start_fans_out_when_local_attempt_retired() {
    let env = TestEnv::new();
    let map = admission_map();
    let crawl_id = RunId::parse("retire-fanout").unwrap();

    let (owner, store) = inline_store(&env);
    let state = Arc::new(State::new(CrawlRuntime::default()));
    state.bind_store(store);

    let mut r1 = PartitionedCrawlRecord::from_map(crawl_id.clone(), map.clone(), 100);
    r1.start_token = Some("t1".to_owned());
    let mut r2 = PartitionedCrawlRecord::from_map(crawl_id, map, 101);
    r2.start_token = Some("t2".to_owned());
    state
        .commit_registration(r1.clone(), Some("lead".to_owned()), false)
        .await
        .unwrap();
    state
        .commit_registration(r2, Some("lead".to_owned()), false)
        .await
        .unwrap();

    let (peer, lead_unreg_sent, worker_unreg_sent) = recording_unregister_peer();
    super::unregister_failed_start(&state, &peer, &r1).await;
    let worker_calls = worker_unreg_sent.lock().clone();
    let lead_calls = lead_unreg_sent.lock().clone();
    owner.stop().await;

    assert_eq!(lead_calls, vec!["t1".to_owned()]);
    assert_eq!(worker_calls, vec!["t1".to_owned()]);
}

/// Regression for R4b Defect 1: `unregister_failed_start` must still fan out
/// guarded `PEER_UNREGISTER` to Lead and remote slot members when the crawl is
/// absent locally (`Missing`).
#[tokio::test(start_paused = true)]
async fn unregister_failed_start_fans_out_when_local_attempt_missing() {
    let env = TestEnv::new();
    let map = admission_map();
    let crawl_id = RunId::parse("missing-fanout").unwrap();

    let (owner, store) = inline_store(&env);
    let state = Arc::new(State::new(CrawlRuntime::default()));
    state.bind_store(store);

    let mut r1 = PartitionedCrawlRecord::from_map(crawl_id, map, 100);
    r1.start_token = Some("t1".to_owned());

    let (peer, lead_unreg_sent, worker_unreg_sent) = recording_unregister_peer();
    super::unregister_failed_start(&state, &peer, &r1).await;
    let worker_calls = worker_unreg_sent.lock().clone();
    let lead_calls = lead_unreg_sent.lock().clone();
    owner.stop().await;

    assert_eq!(lead_calls, vec!["t1".to_owned()]);
    assert_eq!(worker_calls, vec!["t1".to_owned()]);
}

/// Regression for R4b Defect 1: if a non-Lead registers on Lead first and then
/// fails its own local `commit_registration` (SQLite error), Lead's accepted
/// registration must be rolled back via guarded `PEER_UNREGISTER`.
#[tokio::test(start_paused = true)]
async fn non_lead_local_commit_failure_rolls_back_registration_on_lead() {
    let lead_env = TestEnv::new();
    let worker_c_env = TestEnv::new();
    let (lead_ext_tx, mut lead_ext_rx) = tokio::sync::mpsc::channel::<MemberCall>(16);

    let mut worker_c_peer = ScriptedPeer::ok("worker-c").with_eligible(two_worker_routes());
    worker_c_peer.is_lead = false;
    worker_c_peer.lead_channel = Some(lead_ext_tx);

    let done = Arc::new(tokio::sync::Notify::new());
    let done_lead = Arc::clone(&done);

    let lead_node = async move {
        let (engine, mut dependencies, extensions) = build_test_engine(
            &lead_env,
            &CrawlRuntime::default(),
            Arc::new(ScriptedPeer::ok("lead")),
            2051,
        );
        dependencies.clock = Clock::paused(lead_env.start_time());
        let (network, dialer) = transport::in_memory();
        let driver = async move {
            let (mut writer, mut lines) = connect_and_hello(dialer).await;
            let _ = send_rpc(&mut writer, &mut lines, "u", "usage.list", json!({})).await;
            serve_extension_until_done(extensions, "worker-c", &mut lead_ext_rx, &done_lead).await;
        };
        let (served, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            driver
        );
        served.unwrap();
        has_binding(&lead_env).await
    };

    let worker_c_node = async move {
        let runtime = CrawlRuntime::default();
        let state = Arc::new(State::new(runtime.clone()));
        let composition = Composition::default()
            .with(goodfetch_engine::contribution())
            .with(goodfetch_frontier::contribution())
            .with(goodfetch_session_pool::contribution())
            .with(goodfetch_dataset::contribution(goodfetch_crawl::url_of))
            .with(goodfetch_crawl::contribution_with(&runtime))
            .with(super::contribution_for_state(&state));
        let identity = Identity {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("0.1.0").unwrap(),
            channel: Channel::CratesIo,
        };
        let engine = Engine::new(identity, &composition)
            .unwrap()
            .with_group_peer(Arc::new(worker_c_peer));
        let dependencies = Dependencies {
            home: Home::new(worker_c_env.home().to_path_buf()),
            clock: Clock::paused(worker_c_env.start_time()),
            entropy: Entropy::seeded(2052),
            blocking: BlockingPolicy::Inline,
            run_state_location: RunStateLocation::default(),
            run_state: RunStateOptions::default(),
            politeness: PolitenessOptions::default(),
            environment: BTreeMap::new(),
            keychain: Keychain::absent(),
        };
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let (mut writer, mut lines) = connect_and_hello(dialer).await;
            let _ = send_rpc(&mut writer, &mut lines, "u", "usage.list", json!({})).await;
            let store = state.bound_store().unwrap();
            store
                .write(|db| {
                    db.execute_batch(
                        "CREATE TRIGGER fail_local_insert BEFORE INSERT ON partitioned_crawls
                         BEGIN SELECT RAISE(ABORT, 'worker-c local disk full'); END;",
                    )
                })
                .await
                .unwrap();

            let reply = send_rpc(
                &mut writer,
                &mut lines,
                "start_c_fail_local",
                "crawl.start",
                partitioned_start_params(0),
            )
            .await;
            assert_eq!(reply["error"]["data"]["code"], "internal_error", "{reply}");
            done.notify_one();
        };
        let (served, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            driver
        );
        served.unwrap();
    };

    let (saved_lead, ()) = tokio::join!(lead_node, worker_c_node);
    assert!(
        !saved_lead,
        "non-Lead local commit_registration failure must roll back Lead registration"
    );
}

async fn attach_ticketed_start_forwarder(
    client: &AdmissionClient,
    state: &Arc<State>,
    map: &PartitionMap,
    ctx: &CallContext,
    token: &str,
) -> (
    super::StartTicket,
    super::OpeningPartition,
    Arc<super::forwarder::ForwarderHandle>,
) {
    let slot = &map.slots[0];
    let id = &slot.run_id;
    client.prepare(slot, map, token).await;
    let (_, ticket, mut opening) = state.take_prepared(id, Some(token)).unwrap();
    let ticket = ticket.expect("ticketed");
    let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::ok("lead"));
    let (_router, h_start) = state
        .attach_forwarder(
            super::forwarder::ForwarderTarget {
                crawl_id: RunId::parse("binding").unwrap(),
                local_partition: 0,
                local_run_id: id.clone(),
                map: state.live_map_handle(&RunId::parse("binding").unwrap(), map.clone()),
                domain_keys: Arc::new(goodfetch_frontier::DomainKeys::default()),
                run_folder: None,
                durability: super::forwarder::ForwardDurabilityPolicy::default(),
                delivery_deadline: super::forwarder::DEFAULT_FORWARD_DELIVERY_DEADLINE,
            },
            peer,
            ctx,
            &super::ForwarderFor::Start {
                ticket: Some(ticket.clone()),
                max_replaceable_seq: state.forwarder_seq(),
            },
        )
        .unwrap();
    opening.record_attached(&h_start);
    (ticket, opening, h_start)
}

/// Regression for R4b Defect 2: `cleanup_failed_partition_start` must preserve
/// concurrent `run.resume`'s cached `domain_keys`, `durability_policies`,
/// `run_folders`, `draining_out_epochs`, and pre-existing rebalance
/// `held_incoming_fences` when `start_partition` fails while `H_start` is still
/// in `active_forwarders`.
#[tokio::test]
async fn cleanup_failed_partition_start_preserves_resume_domain_keys_and_preexisting_fences() {
    with_state_admission_client_policy(
        BlockingPolicy::Threads,
        |client, state, map, ctx| async move {
            let id = &map.slots[0].run_id;

            let record = state.get_known(&RunId::parse("binding").unwrap()).unwrap();
            let mut override_settings = serde_json::Map::new();
            override_settings.insert(
                "crawl".to_owned(),
                json!({ "domain_keys": { "override.test": "resume-group" } }),
            );
            let dk = state.domain_keys_for(&record, id, &override_settings);
            assert_eq!(dk.key("override.test"), "resume-group");
            let pre_policy = super::forwarder::ForwardDurabilityPolicy {
                report_domain_bytes: 99,
                ..super::forwarder::ForwardDurabilityPolicy::default()
            };
            state.set_durability_policy(id.clone(), pre_policy);
            state.set_run_folder(id.clone(), PathBuf::from("/tmp/existing-resume-folder"));
            state.record_held_incoming_fences(
                id,
                2,
                [("rebalanced.test".to_owned(), Some("worker-b".to_owned()))],
                false,
            );
            state.record_draining_out_epochs(id, 2, ["draining.test".to_owned()]);

            let (ticket, opening, h_start) =
                attach_ticketed_start_forwarder(&client, &state, &map, &ctx, "lose-start")
                    .await;
            let inserted = state.record_held_incoming_fences(
                id,
                2,
                [
                    ("init-only.test".to_owned(), None),
                    ("rebalanced.test".to_owned(), None),
                ],
                false,
            );
            assert_eq!(
                inserted
                    .iter()
                    .map(|(domain, _)| domain.as_str())
                    .collect::<Vec<_>>(),
                vec!["init-only.test"]
            );

            state.cleanup_failed_partition_start(id, &h_start, Some(&ticket), &inserted);
            drop(opening);

            let surviving_dk = state.domain_keys_for(&record, id, &serde_json::Map::new());
            assert_eq!(
                surviving_dk.key("override.test"),
                "resume-group",
                "cleanup_failed_partition_start must preserve concurrent run.resume domain_keys"
            );
            assert_eq!(
                state.registry.read().durability_policies.get(id).copied(),
                Some(pre_policy),
                "cleanup_failed_partition_start must preserve pre-existing durability_policies"
            );
            assert_eq!(
                state.run_folder(id),
                Some(PathBuf::from("/tmp/existing-resume-folder")),
                "cleanup_failed_partition_start must preserve pre-existing run_folders"
            );
            assert!(
                !state.has_newer_held_incoming(id, "init-only.test", 0),
                "cleanup_failed_partition_start must remove held_incoming_fences newly inserted by this start"
            );
            assert!(
                state.has_newer_held_incoming(id, "rebalanced.test", 0),
                "cleanup_failed_partition_start must preserve pre-existing held_incoming_fences"
            );
            assert!(
                state.has_newer_draining_out(id, "draining.test", 0),
                "cleanup_failed_partition_start must preserve pre-existing draining_out_epochs"
            );
        },
    )
    .await;
}

async fn wait_flag(rx: &mut tokio::sync::watch::Receiver<bool>) {
    let _ = rx.wait_for(|&ready| ready).await;
}

/// Regression for R4c Defect 1a: when a non-Lead's `PEER_REGISTER` reply from
/// Lead is lost after Lead committed `t1` and a concurrent failed start `t2`
/// overwrote the non-Lead's local store with `Single(t2)`, the non-Lead must
/// still roll back `t1` directly on Lead so zero ghosts remain once both
/// failed starts unwind.
#[tokio::test(start_paused = true)]
async fn non_lead_lost_register_reply_with_concurrent_failed_start_leaves_no_ghost_on_lead() {
    let lead_env = TestEnv::new();
    let first_worker_env = TestEnv::new();
    let second_worker_env = TestEnv::new();

    let (first_ext_tx, mut first_ext_rx) = tokio::sync::mpsc::channel::<MemberCall>(32);
    let (second_ext_tx, mut second_ext_rx) = tokio::sync::mpsc::channel::<MemberCall>(32);
    let (lead_from_first_tx, mut lead_from_first_rx) = tokio::sync::mpsc::channel::<MemberCall>(32);
    let (lead_from_second_tx, mut lead_from_second_rx) =
        tokio::sync::mpsc::channel::<MemberCall>(32);

    let mut first_worker_peer = ScriptedPeer::ok("worker-a").with_eligible(two_worker_routes());
    first_worker_peer.is_lead = false;
    first_worker_peer.lead_channel = Some(lead_from_first_tx);
    first_worker_peer.workers = BTreeMap::from([("worker-b".to_owned(), second_ext_tx)]);

    let mut second_worker_peer = ScriptedPeer::ok("worker-b").with_eligible(two_worker_routes());
    second_worker_peer.is_lead = false;
    second_worker_peer.lead_channel = Some(lead_from_second_tx);
    second_worker_peer.workers = BTreeMap::from([("worker-a".to_owned(), first_ext_tx)]);

    let (lead_committed_t1_tx, mut lead_committed_t1_rx) = tokio::sync::watch::channel(false);
    let (first_committed_t2_tx, mut first_committed_t2_rx) = tokio::sync::watch::channel(false);
    let (first_start1_done_tx, mut first_start1_done_rx) = tokio::sync::watch::channel(false);
    let (done_tx, done_rx) = tokio::sync::watch::channel(false);

    let lead_node = {
        let mut lead_done_rx = done_rx.clone();
        async move {
            let (engine, mut dependencies, extensions) = build_test_engine(
                &lead_env,
                &CrawlRuntime::default(),
                Arc::new(ScriptedPeer::ok("lead")),
                3101,
            );
            dependencies.clock = Clock::paused(lead_env.start_time());
            let (network, dialer) = transport::in_memory();
            let driver = async {
                let (mut writer, mut lines) = connect_and_hello(dialer).await;
                let _ = send_rpc(&mut writer, &mut lines, "u", "usage.list", json!({})).await;
                let mut held_first_reply: Option<
                    tokio::sync::oneshot::Sender<Result<Value, CallError>>,
                > = None;
                let mut dropped_once = false;
                loop {
                    tokio::select! {
                        call = lead_from_first_rx.recv() => {
                            let Some(call) = call else { break; };
                            let resp = extensions[call.method.as_str()]
                                .handle(super::test_support::test_ext_ctx("worker-a".to_owned(), LeadEpoch::new(1)), call.params)
                                .await;
                            if !dropped_once && call.method == super::PEER_REGISTER {
                                dropped_once = true;
                                assert!(resp.is_ok(), "Lead must commit t1: {resp:?}");
                                held_first_reply = Some(call.answer);
                                let _ = lead_committed_t1_tx.send(true);
                            } else {
                                let _ = call.answer.send(resp);
                            }
                        }
                        call = lead_from_second_rx.recv() => {
                            let Some(call) = call else { break; };
                            let resp = extensions[call.method.as_str()]
                                .handle(super::test_support::test_ext_ctx("worker-b".to_owned(), LeadEpoch::new(1)), call.params)
                                .await;
                            let _ = call.answer.send(resp);
                        }
                        () = wait_flag(&mut first_committed_t2_rx), if held_first_reply.is_some() => {
                            let answer = held_first_reply.take().unwrap();
                            let _ = answer.send(Err(CallError::new(
                                &goodfetch_protocol::group::GROUP_MEMBER_UNREACHABLE,
                                "reply lost after Lead committed t1",
                                &(),
                            )));
                        }
                        () = wait_flag(&mut lead_done_rx) => break,
                    }
                }
            };
            let (served, ()) = tokio::join!(
                engine.run_attached(Network::InMemory(network), dependencies),
                driver
            );
            served.unwrap();
            has_binding(&lead_env).await
        }
    };

    let first_worker_node = {
        let mut server_done_rx = done_rx.clone();
        let mut driver_done_rx = done_rx.clone();
        async move {
            let (engine, mut dependencies, extensions) = build_test_engine(
                &first_worker_env,
                &CrawlRuntime::default(),
                Arc::new(first_worker_peer),
                3102,
            );
            dependencies.clock = Clock::paused(first_worker_env.start_time());
            let (network, dialer) = transport::in_memory();
            let ext_srv = async {
                loop {
                    tokio::select! {
                        call = first_ext_rx.recv() => {
                            let Some(call) = call else { break; };
                            if call.method == super::PEER_PREPARE_MEMBER {
                                wait_flag(&mut first_start1_done_rx).await;
                                let _ = call.answer.send(Err(CallError::new(
                                    &goodfetch_protocol::group::GROUP_MEMBER_UNREACHABLE,
                                    "worker-a unreachable on t2 prepare",
                                    &(),
                                )));
                                continue;
                            }
                            let is_reg = call.method == super::PEER_REGISTER;
                            let resp = extensions[call.method.as_str()]
                                .handle(super::test_support::test_ext_ctx("worker-b".to_owned(), LeadEpoch::new(1)), call.params)
                                .await;
                            let _ = call.answer.send(resp);
                            if is_reg {
                                let _ = first_committed_t2_tx.send(true);
                            }
                        }
                        () = wait_flag(&mut server_done_rx) => break,
                    }
                }
            };
            let driver = async {
                let (mut writer, mut lines) = connect_and_hello(dialer).await;
                let s1 = send_rpc(
                    &mut writer,
                    &mut lines,
                    "s1_a",
                    "crawl.start",
                    partitioned_start_params(0),
                )
                .await;
                assert_eq!(
                    s1["error"]["data"]["code"], "group_member_unreachable",
                    "{s1}"
                );
                let _ = first_start1_done_tx.send(true);
                wait_flag(&mut driver_done_rx).await;
            };
            let (served, (), ()) = tokio::join!(
                engine.run_attached(Network::InMemory(network), dependencies),
                driver,
                ext_srv
            );
            served.unwrap();
            has_binding(&first_worker_env).await
        }
    };

    let second_worker_node = {
        let mut peer_done_rx = done_rx.clone();
        async move {
            let (engine, mut dependencies, extensions) = build_test_engine(
                &second_worker_env,
                &CrawlRuntime::default(),
                Arc::new(second_worker_peer),
                3103,
            );
            dependencies.clock = Clock::paused(second_worker_env.start_time());
            let (network, dialer) = transport::in_memory();
            let ext_srv = async {
                loop {
                    tokio::select! {
                        call = second_ext_rx.recv() => {
                            let Some(call) = call else { break; };
                            let resp = extensions[call.method.as_str()]
                                .handle(super::test_support::test_ext_ctx("worker-a".to_owned(), LeadEpoch::new(1)), call.params)
                                .await;
                            let _ = call.answer.send(resp);
                        }
                        () = wait_flag(&mut peer_done_rx) => break,
                    }
                }
            };
            let driver = async {
                let (mut writer, mut lines) = connect_and_hello(dialer).await;
                wait_flag(&mut lead_committed_t1_rx).await;
                let s2 = send_rpc(
                    &mut writer,
                    &mut lines,
                    "s2_b",
                    "crawl.start",
                    partitioned_start_params(0),
                )
                .await;
                assert_eq!(
                    s2["error"]["data"]["code"], "group_member_unreachable",
                    "{s2}"
                );
                let _ = done_tx.send(true);
            };
            let (served, (), ()) = tokio::join!(
                engine.run_attached(Network::InMemory(network), dependencies),
                driver,
                ext_srv
            );
            served.unwrap();
            has_binding(&second_worker_env).await
        }
    };

    let (saved_lead, saved_a, saved_b) =
        tokio::join!(lead_node, first_worker_node, second_worker_node);
    assert!(
        !saved_lead && !saved_a && !saved_b,
        "lost PEER_REGISTER reply plus concurrent failed start must leave 0 ghosts: lead={saved_lead} a={saved_a} b={saved_b}"
    );
}

/// Regression for R4c Defect 1b: when Lead already holds a `map_epoch > 1`
/// crawl `"binding"` and a duplicate failed `crawl.start(run_id: "binding")`
/// selects new remote slots `[worker-a, worker-c]`, Lead's local `Protected`
/// outcome must preserve Lead's epoch-2 record while still sending guarded
/// `PEER_UNREGISTER` to remote slots so zero ghost records leak.
#[tokio::test(start_paused = true)]
async fn duplicate_failed_start_on_rebalanced_lead_leaves_no_ghost_on_new_slot_peers() {
    let lead_env = TestEnv::new();
    let (a_tx, mut a_rx) = tokio::sync::mpsc::channel(32);
    let (c_tx, mut c_rx) = tokio::sync::mpsc::channel(32);
    let (lead_self_tx, mut lead_self_rx) = tokio::sync::mpsc::channel::<MemberCall>(32);

    let routes = vec![
        MemberRoute {
            member: "worker-a".to_owned(),
            peer_address: "worker-a:9671".to_owned(),
            advertise_url: None,
        },
        MemberRoute {
            member: "worker-c".to_owned(),
            peer_address: "worker-c:9671".to_owned(),
            advertise_url: None,
        },
    ];
    let mut lead_peer = ScriptedPeer::ok("lead").with_eligible(routes);
    lead_peer.is_lead = true;
    lead_peer.lead_channel = Some(lead_self_tx);
    lead_peer.workers =
        BTreeMap::from([("worker-a".to_owned(), a_tx), ("worker-c".to_owned(), c_tx)]);
    let lead_peer: Arc<dyn GroupPeer> = Arc::new(lead_peer);

    let worker_a = run_member_engine("worker-a", 3201, None, |mut client| async move {
        while let Some(call) = a_rx.recv().await {
            if call.method == super::PEER_PREPARE_MEMBER {
                let _ = call.answer.send(Err(CallError::new(
                    &goodfetch_protocol::group::GROUP_MEMBER_UNREACHABLE,
                    "worker-a prepare refused",
                    &(),
                )));
                continue;
            }
            let resp = member_answer(&mut client, &call.method, call.params).await;
            let _ = call.answer.send(resp);
        }
    });

    let worker_c = run_member_engine("worker-c", 3202, None, |mut client| async move {
        serve_member_calls(&mut client, &mut c_rx).await;
    });

    let lead_node = async move {
        let runtime = CrawlRuntime::default();
        let state = Arc::new(State::new(runtime.clone()));
        let composition = Composition::default()
            .with(goodfetch_engine::contribution())
            .with(goodfetch_frontier::contribution())
            .with(goodfetch_session_pool::contribution())
            .with(goodfetch_dataset::contribution(goodfetch_crawl::url_of))
            .with(goodfetch_crawl::contribution_with(&runtime))
            .with(super::contribution_for_state(&state));
        let extensions = composition.peer_extensions();
        let identity = Identity {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("0.1.0").unwrap(),
            channel: Channel::CratesIo,
        };
        let engine = Engine::new(identity, &composition)
            .unwrap()
            .with_group_peer(lead_peer);
        let dependencies = Dependencies {
            home: Home::new(lead_env.home().to_path_buf()),
            clock: Clock::paused(lead_env.start_time()),
            entropy: Entropy::seeded(3203),
            blocking: BlockingPolicy::Inline,
            run_state_location: RunStateLocation::default(),
            run_state: RunStateOptions::default(),
            politeness: PolitenessOptions::default(),
            environment: BTreeMap::new(),
            keychain: Keychain::absent(),
        };
        let (network, dialer) = transport::in_memory();
        let done = Arc::new(tokio::sync::Notify::new());
        let lead_srv = serve_extension_until_done(extensions, "lead", &mut lead_self_rx, &done);
        let driver = async {
            let (mut writer, mut lines) = connect_and_hello(dialer).await;
            let _ = send_rpc(&mut writer, &mut lines, "u", "usage.list", json!({})).await;
            let preexisting_map = PartitionMap::new(
                2,
                vec![
                    PartitionSlot {
                        partition: 0,
                        member: "worker-a".to_owned(),
                        run_id: RunId::parse("binding-p0").unwrap(),
                        peer_address: "worker-a:9671".to_owned(),
                    },
                    PartitionSlot {
                        partition: 1,
                        member: "worker-b".to_owned(),
                        run_id: RunId::parse("binding-p1").unwrap(),
                        peer_address: "worker-b:9671".to_owned(),
                    },
                ],
            );
            let mut preexisting = PartitionedCrawlRecord::from_map(
                RunId::parse("binding").unwrap(),
                preexisting_map,
                10,
            );
            preexisting.start_token = Some("preexisting-tok".to_owned());
            state
                .commit_registration(preexisting, Some("lead".to_owned()), false)
                .await
                .unwrap();

            let dup = send_rpc(
                &mut writer,
                &mut lines,
                "dup_start",
                "crawl.start",
                partitioned_start_params(0),
            )
            .await;
            assert_eq!(
                dup["error"]["data"]["code"], "group_member_unreachable",
                "{dup}"
            );
            done.notify_one();
        };
        let (served, (), ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            driver,
            lead_srv
        );
        served.unwrap();
        has_binding(&lead_env).await
    };

    let (saved_lead, (saved_a, ()), (saved_c, ())) = tokio::join!(lead_node, worker_a, worker_c);
    assert!(
        saved_lead,
        "pre-existing epoch-2 crawl on Lead must survive"
    );
    assert!(
        !saved_a && !saved_c,
        "remote slots must not retain ghosts after Lead local Protected: worker-a={saved_a} worker-c={saved_c}"
    );
}

/// Regression for R4c Defect 3: a concurrent same-epoch `PublishMap` call to
/// `record_held_incoming_fences` must bump the fence revision so
/// `cleanup_failed_partition_start` preserves the concurrent rebalance's fence
/// while still removing untouched fences inserted by the failed start.
#[tokio::test(start_paused = true)]
async fn cleanup_failed_partition_start_preserves_same_epoch_concurrent_rebalance_fence() {
    with_state_admission_client_policy(
        BlockingPolicy::Inline,
        |client, state, map, ctx| async move {
            let id = &map.slots[0].run_id;
            let (ticket, opening, h_start) =
                attach_ticketed_start_forwarder(&client, &state, &map, &ctx, "c2-tok")
                    .await;

            let inserted = state.record_held_incoming_fences(
                id,
                2,
                [
                    ("same-epoch-rebalance.test".to_owned(), None),
                    ("untouched-init.test".to_owned(), None),
                ],
                false,
            );
            // Concurrent same-epoch PublishMap updates `same-epoch-rebalance.test`
            // with `from_member = Some("worker-b"), snapshot_installed = false`.
            let _ = state.record_held_incoming_fences(
                id,
                2,
                [("same-epoch-rebalance.test".to_owned(), Some("worker-b".to_owned()))],
                false,
            );

            state.cleanup_failed_partition_start(id, &h_start, Some(&ticket), &inserted);
            drop(opening);

            assert!(
                state.has_newer_held_incoming(id, "same-epoch-rebalance.test", 0),
                "cleanup_failed_partition_start must preserve concurrent same-epoch PublishMap fence"
            );
            assert!(
                !state.has_newer_held_incoming(id, "untouched-init.test", 0),
                "cleanup_failed_partition_start must still remove untouched initial hold"
            );
        },
    )
    .await;
}

/// Regression for R4c Defect 4: if Leadership transfers between `peer.is_lead()`
/// and `call_lead_extension(PEER_REGISTER)` to an older Lead omitting `"existed"`
/// on a caller-supplied `run_id`, the `is_lead` branch must fail closed and
/// send zero `PEER_UNREGISTER` calls on rollback.
#[tokio::test(start_paused = true)]
async fn deposed_lead_calling_older_lead_omitting_existed_sends_zero_unregisters() {
    let env = TestEnv::new();
    let unregisters = Arc::new(Mutex::new(Vec::<String>::new()));
    let unreg_l = Arc::clone(&unregisters);
    let unreg_m = Arc::clone(&unregisters);
    let mut peer = ScriptedPeer::with_lead(
        "old-lead",
        move |method, payload| {
            if method == super::PEER_UNREGISTER {
                unreg_m
                    .lock()
                    .push(format!("member:{}", payload["crawl_id"]));
            }
            if method == super::PEER_PREPARE_MEMBER {
                return Err(super::start_conflict(
                    RunId::parse(payload["run_id"].as_str().unwrap()).unwrap(),
                    "prepare rejected",
                ));
            }
            Ok(json!({ "ok": true }))
        },
        move |method, payload| {
            if method == super::PEER_UNREGISTER {
                unreg_l.lock().push(format!("lead:{}", payload["crawl_id"]));
            }
            // Newly elected older Lead omits `"existed"`.
            Ok(json!({ "ok": true }))
        },
        |_, _| Ok(json!({ "ok": true })),
    )
    .with_eligible(two_worker_routes());
    peer.is_lead = true;

    let (engine, mut dependencies, _) =
        build_test_engine(&env, &CrawlRuntime::default(), Arc::new(peer), 3311);
    dependencies.clock = Clock::paused(env.start_time());
    let (network, dialer) = transport::in_memory();
    let driver = async {
        let (mut writer, mut lines) = connect_and_hello(dialer).await;
        send_rpc(
            &mut writer,
            &mut lines,
            "start",
            "crawl.start",
            partitioned_start_params(0),
        )
        .await
    };
    let (served, reply) = tokio::join!(
        engine.run_attached(Network::InMemory(network), dependencies),
        driver
    );
    served.unwrap();
    assert_eq!(reply["error"]["data"]["code"], "run_busy", "{reply}");
    assert!(
        unregisters.lock().is_empty(),
        "deposed Lead contacting older Lead omitting `existed` must send 0 PEER_UNREGISTER calls: {:?}",
        *unregisters.lock()
    );
}

fn build_test_engine_with_state(
    env: &TestEnv,
    state: &Arc<State>,
    runtime: &CrawlRuntime,
    peer: Arc<dyn GroupPeer>,
    seed: u64,
) -> (Engine, Dependencies) {
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_frontier::contribution())
        .with(goodfetch_session_pool::contribution())
        .with(goodfetch_dataset::contribution(goodfetch_crawl::url_of))
        .with(goodfetch_crawl::contribution_with(runtime))
        .with(super::contribution_for_state(state));
    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse("0.1.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let engine = Engine::new(identity, &composition)
        .unwrap()
        .with_group_peer(peer);
    let dependencies = Dependencies {
        home: Home::new(env.home().to_path_buf()),
        clock: Clock::paused(env.start_time()),
        entropy: Entropy::seeded(seed),
        blocking: BlockingPolicy::Inline,
        run_state_location: RunStateLocation::default(),
        run_state: RunStateOptions::default(),
        politeness: PolitenessOptions::default(),
        environment: BTreeMap::new(),
        keychain: Keychain::absent(),
    };
    (engine, dependencies)
}

fn preexisting_epoch2_binding() -> PartitionedCrawlRecord {
    let map = PartitionMap::new(
        2,
        vec![
            PartitionSlot {
                partition: 0,
                member: "worker-a".to_owned(),
                run_id: RunId::parse("binding-p0").unwrap(),
                peer_address: "worker-a:9671".to_owned(),
            },
            PartitionSlot {
                partition: 1,
                member: "worker-b".to_owned(),
                run_id: RunId::parse("binding-p1").unwrap(),
                peer_address: "worker-b:9671".to_owned(),
            },
        ],
    );
    let mut record = PartitionedCrawlRecord::from_map(RunId::parse("binding").unwrap(), map, 10);
    record.start_token = Some("preexisting-epoch2".to_owned());
    record
}

/// Regression for R4d Defect 1a: if a non-Lead's local failed-start unregister
/// returns `Protected` (e.g. a pre-existing epoch-2 record) and `peer.is_lead()`
/// returns `Err` during rollback, `unregister_local_and_lead` must fail safe
/// and still send guarded `PEER_UNREGISTER` to Lead so zero ghosts leak.
#[tokio::test(start_paused = true)]
async fn non_lead_is_lead_err_with_local_protected_still_unregisters_lead() {
    let lead_env = TestEnv::new();
    let worker_a_env = TestEnv::new();
    let (lead_tx, mut lead_rx) = tokio::sync::mpsc::channel::<MemberCall>(32);
    let (b_tx, mut b_rx) = tokio::sync::mpsc::channel::<MemberCall>(32);

    let is_lead_calls = Arc::new(crate::sync::AtomicU64::new(0));
    let calls_ref = Arc::clone(&is_lead_calls);
    let mut worker_a_peer = ScriptedPeer::ok("worker-a").with_eligible(two_worker_routes());
    worker_a_peer.is_lead = false;
    worker_a_peer.lead_channel = Some(lead_tx);
    worker_a_peer.workers = BTreeMap::from([("worker-b".to_owned(), b_tx)]);
    worker_a_peer.on_is_lead = Some(Arc::new(move || {
        if calls_ref.fetch_add(1, crate::sync::Ordering::SeqCst) == 0 {
            Ok(false)
        } else {
            Err(CallError::new(
                &goodfetch_protocol::group::GROUP_MEMBER_UNREACHABLE,
                "transient is_lead read failure during rollback",
                &(),
            ))
        }
    }));

    let done = Arc::new(tokio::sync::Notify::new());
    let done_lead = Arc::clone(&done);

    let worker_b = run_member_engine("worker-b", 4101, None, |mut client| async move {
        while let Some(call) = b_rx.recv().await {
            if call.method == super::PEER_PREPARE_MEMBER {
                let _ = call.answer.send(Err(CallError::new(
                    &goodfetch_protocol::group::GROUP_MEMBER_UNREACHABLE,
                    "worker-b prepare failed",
                    &(),
                )));
                continue;
            }
            let resp = member_answer(&mut client, &call.method, call.params).await;
            let _ = call.answer.send(resp);
        }
    });

    let lead_node = async move {
        let (engine, mut dependencies, extensions) = build_test_engine(
            &lead_env,
            &CrawlRuntime::default(),
            Arc::new(ScriptedPeer::ok("lead")),
            4102,
        );
        dependencies.clock = Clock::paused(lead_env.start_time());
        let (network, dialer) = transport::in_memory();
        let driver = async move {
            let (mut writer, mut lines) = connect_and_hello(dialer).await;
            let _ = send_rpc(&mut writer, &mut lines, "u", "usage.list", json!({})).await;
            serve_extension_until_done(extensions, "worker-a", &mut lead_rx, &done_lead).await;
        };
        let (served, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            driver
        );
        served.unwrap();
        has_binding(&lead_env).await
    };

    let worker_a_node = async move {
        let runtime = CrawlRuntime::default();
        let state = Arc::new(State::new(runtime.clone()));
        let (engine, dependencies) = build_test_engine_with_state(
            &worker_a_env,
            &state,
            &runtime,
            Arc::new(worker_a_peer),
            4103,
        );
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let (mut writer, mut lines) = connect_and_hello(dialer).await;
            let _ = send_rpc(&mut writer, &mut lines, "u", "usage.list", json!({})).await;
            state
                .commit_registration(
                    preexisting_epoch2_binding(),
                    Some("worker-a".to_owned()),
                    false,
                )
                .await
                .unwrap();
            let reply = send_rpc(
                &mut writer,
                &mut lines,
                "start_a",
                "crawl.start",
                partitioned_start_params(0),
            )
            .await;
            assert_eq!(
                reply["error"]["data"]["code"], "group_member_unreachable",
                "{reply}"
            );
            done.notify_one();
        };
        let (served, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            driver
        );
        served.unwrap();
        has_binding(&worker_a_env).await
    };

    let (saved_lead, saved_a, (saved_b, ())) = tokio::join!(lead_node, worker_a_node, worker_b);
    assert!(
        saved_a,
        "worker-a local Protected epoch-2 record must survive"
    );
    assert!(!saved_b, "worker-b must not retain a ghost record");
    assert!(
        !saved_lead,
        "non-Lead transient is_lead() Err during Protected rollback must still unregister Lead"
    );
}

/// Regression for R4d Defect 1b: if a deposed Lead whose local store holds a
/// `Protected` record fails `call_lead_extension(PEER_REGISTER)` after a new
/// Lead committed the attempt (lost reply), rollback must still send guarded
/// `PEER_UNREGISTER` to the new Lead whether `peer.is_lead()` subsequently
/// returns `Err` or a stale `Ok(true)`.
#[rstest::rstest]
#[case::transient_is_lead_err(None)]
#[case::stale_is_lead_true(Some(true))]
#[tokio::test(start_paused = true)]
async fn deposed_lead_register_err_with_local_protected_still_unregisters_new_lead(
    #[case] second_is_lead: Option<bool>,
) {
    let old_lead_env = TestEnv::new();
    let new_lead_env = TestEnv::new();
    let (lead_tx, mut lead_rx) = tokio::sync::mpsc::channel::<MemberCall>(32);

    let is_lead_calls = Arc::new(crate::sync::AtomicU64::new(0));
    let calls_ref = Arc::clone(&is_lead_calls);
    let mut old_lead_peer = ScriptedPeer::ok("old-lead").with_eligible(two_worker_routes());
    old_lead_peer.is_lead = true;
    old_lead_peer.lead_channel = Some(lead_tx);
    old_lead_peer.on_is_lead = Some(Arc::new(move || {
        if calls_ref.fetch_add(1, crate::sync::Ordering::SeqCst) == 0 {
            Ok(true)
        } else {
            match second_is_lead {
                Some(v) => Ok(v),
                None => Err(CallError::new(
                    &goodfetch_protocol::group::GROUP_MEMBER_UNREACHABLE,
                    "transient is_lead Err",
                    &(),
                )),
            }
        }
    }));

    let done = Arc::new(tokio::sync::Notify::new());
    let done_new_lead = Arc::clone(&done);

    let new_lead_node = async move {
        let (engine, mut dependencies, extensions) = build_test_engine(
            &new_lead_env,
            &CrawlRuntime::default(),
            Arc::new(ScriptedPeer::ok("new-lead")),
            4111,
        );
        dependencies.clock = Clock::paused(new_lead_env.start_time());
        let (network, dialer) = transport::in_memory();
        let driver = async move {
            let (mut writer, mut lines) = connect_and_hello(dialer).await;
            let _ = send_rpc(&mut writer, &mut lines, "u", "usage.list", json!({})).await;
            let mut dropped_once = false;
            loop {
                tokio::select! {
                    call = lead_rx.recv() => {
                        let Some(call) = call else { break; };
                        let resp = extensions[call.method.as_str()]
                            .handle(super::test_support::test_ext_ctx("old-lead".to_owned(), LeadEpoch::new(2)), call.params)
                            .await;
                        if !dropped_once && call.method == super::PEER_REGISTER {
                            dropped_once = true;
                            assert!(resp.is_ok(), "new-lead must commit t1: {resp:?}");
                            let _ = call.answer.send(Err(CallError::new(
                                &goodfetch_protocol::group::GROUP_MEMBER_UNREACHABLE,
                                "lost reply after new-lead commit",
                                &(),
                            )));
                        } else {
                            let _ = call.answer.send(resp);
                        }
                    }
                    () = done_new_lead.notified() => break,
                }
            }
        };
        let (served, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            driver
        );
        served.unwrap();
        has_binding(&new_lead_env).await
    };

    let old_lead_node = async move {
        let runtime = CrawlRuntime::default();
        let state = Arc::new(State::new(runtime.clone()));
        let (engine, dependencies) = build_test_engine_with_state(
            &old_lead_env,
            &state,
            &runtime,
            Arc::new(old_lead_peer),
            4112,
        );
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let (mut writer, mut lines) = connect_and_hello(dialer).await;
            let _ = send_rpc(&mut writer, &mut lines, "u", "usage.list", json!({})).await;
            state
                .commit_registration(
                    preexisting_epoch2_binding(),
                    Some("old-lead".to_owned()),
                    false,
                )
                .await
                .unwrap();
            let reply = send_rpc(
                &mut writer,
                &mut lines,
                "start_old_lead",
                "crawl.start",
                partitioned_start_params(0),
            )
            .await;
            assert_eq!(
                reply["error"]["data"]["code"], "group_member_unreachable",
                "second_is_lead={second_is_lead:?}: {reply}"
            );
            done.notify_one();
        };
        let (served, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            driver
        );
        served.unwrap();
        has_binding(&old_lead_env).await
    };

    let (saved_new, saved_old) = tokio::join!(new_lead_node, old_lead_node);
    assert!(
        saved_old,
        "second_is_lead={second_is_lead:?}: old-lead Protected record must survive"
    );
    assert!(
        !saved_new,
        "second_is_lead={second_is_lead:?}: deposed Lead failed PEER_REGISTER with local Protected must still unregister new-lead"
    );
}

/// Regression for R4d Defect 2a: when `active_forwarders[part_run_id]` has been
/// replaced by a concurrent `StandaloneResume` (`matches == false`),
/// `cleanup_failed_partition_start` must still remove untouched
/// `inserted_revision` fences while preserving concurrently updated fences and
/// the replacement forwarder.
#[tokio::test(start_paused = true)]
async fn cleanup_failed_partition_start_cleans_unmodified_fences_when_forwarder_replaced() {
    with_state_admission_client_policy(
        BlockingPolicy::Inline,
        |client, state, map, ctx| async move {
            let id = &map.slots[0].run_id;
            let (ticket, opening, h_start) =
                attach_ticketed_start_forwarder(&client, &state, &map, &ctx, "r4d-unmatched")
                    .await;
            let inserted = state.record_held_incoming_fences(
                id,
                2,
                [
                    ("orphan-on-unmatched.test".to_owned(), None),
                    ("rebalanced-on-unmatched.test".to_owned(), None),
                ],
                false,
            );
            assert_eq!(inserted.len(), 2);

            // Concurrent same-epoch PublishMap updates `rebalanced-on-unmatched.test`.
            let _ = state.record_held_incoming_fences(
                id,
                2,
                [(
                    "rebalanced-on-unmatched.test".to_owned(),
                    Some("worker-b".to_owned()),
                )],
                false,
            );

            // Concurrent StandaloneResume replaces `active_forwarders[id]`.
            let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::ok("lead"));
            let (_resumed_router, h_resume) = state
                .attach_forwarder(
                    super::forwarder::ForwarderTarget {
                        crawl_id: RunId::parse("binding").unwrap(),
                        local_partition: 0,
                        local_run_id: id.clone(),
                        map: state.live_map_handle(&RunId::parse("binding").unwrap(), map.clone()),
                        domain_keys: Arc::new(goodfetch_frontier::DomainKeys::default()),
                        run_folder: None,
                        durability: super::forwarder::ForwardDurabilityPolicy::default(),
                        delivery_deadline: super::forwarder::DEFAULT_FORWARD_DELIVERY_DEADLINE,
                    },
                    peer,
                    &ctx,
                    &super::ForwarderFor::StandaloneResume,
                )
                .unwrap();

            state.cleanup_failed_partition_start(id, &h_start, Some(&ticket), &inserted);
            drop(opening);

            let reg = state.registry.read();
            assert!(
                !reg.handoffs
                    .has_newer_held_incoming(id, "orphan-on-unmatched.test", 0),
                "cleanup_failed_partition_start must remove untouched initial hold even when active_forwarders was replaced"
            );
            assert!(
                reg.handoffs
                    .has_newer_held_incoming(id, "rebalanced-on-unmatched.test", 0),
                "cleanup_failed_partition_start must preserve concurrently updated same-epoch fence"
            );
            let active = reg
                .active_forwarders
                .get(id)
                .cloned()
                .expect("StandaloneResume replacement forwarder must remain attached");
            drop(reg);
            assert!(Arc::ptr_eq(&active, &h_resume));
            for _ in 0..1_000 {
                if h_start.is_finished() {
                    break;
                }
                tokio::task::yield_now().await;
            }
            assert!(!h_resume.is_finished(), "replacement forwarder must stay live");
            assert!(h_start.is_finished(), "failed start forwarder must be stopped");
        },
    )
    .await;
}

async fn prepare_slot_with_held_domains(
    client: &AdmissionClient,
    slot: &PartitionSlot,
    map: &PartitionMap,
    admission: Option<&str>,
    initial_held_domains: &[&str],
) {
    let prepared = PreparedPartition {
        crawl_id: RunId::parse("binding").unwrap(),
        partition: slot.partition,
        run_id: slot.run_id.clone(),
        map: map.clone(),
        initial_seeds: vec![seed("https://moving.test/first")],
        initial_held_domains: initial_held_domains
            .iter()
            .map(|domain| (*domain).to_owned())
            .collect(),
    };
    client.extensions[super::PEER_PREPARE_MEMBER]
        .handle(
            super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
            serde_json::to_value(super::PrepareMemberRequest {
                prepared,
                admission: admission.map(str::to_owned),
            })
            .unwrap(),
        )
        .await
        .unwrap();
}

fn prepared_start_params(run_id: &RunId) -> CrawlStartParams {
    let mut params: CrawlStartParams =
        serde_json::from_value(admission_params(run_id, "unused")).unwrap();
    params.settings.remove(super::PARTITION_MEMBER_START_MARKER);
    params
}

async fn poll_until_held_fence_present<F, T>(
    fut: &mut Pin<Box<F>>,
    state: &State,
    run_id: &RunId,
    domain: &str,
) where
    F: Future<Output = T>,
    T: std::fmt::Debug,
{
    for _ in 0..1_000 {
        if state.has_newer_held_incoming(run_id, domain, 0) {
            return;
        }
        let finished = std::future::poll_fn(|cx| match fut.as_mut().poll(cx) {
            std::task::Poll::Ready(out) => std::task::Poll::Ready(Some(out)),
            std::task::Poll::Pending => std::task::Poll::Ready(None),
        })
        .await;
        assert!(
            finished.is_none(),
            "start_prepared_partition completed before inserting held fence `{domain}`: {finished:?}"
        );
        if state.has_newer_held_incoming(run_id, domain, 0) {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("start_prepared_partition never inserted held fence `{domain}`");
}

/// Regression for R4d Defect 2b: when `start_prepared_partition` has inserted
/// `initial_held_domains`, both a cancelled opening (`!opening.admitted`) and
/// a dropped unsettled ticketed opening (`OpeningPartition::drop`) must clean
/// up untouched `inserted_revision` fences while preserving concurrently
/// updated fences; dropping an unticketed `UnheldLaunched` opening preserves
/// its fences because the Partition already launched unheld.
#[tokio::test(start_paused = true)]
async fn cancelled_and_dropped_opening_clean_unmodified_initial_held_fences() {
    with_state_admission_client_policy(
        BlockingPolicy::Inline,
        |client, state, map, ctx| async move {

            // Subcase A: `!opening.admitted` (cancelled by PEER_UNPREPARE_MEMBER
            // while `start_partition` is in flight).
            let slot0 = &map.slots[0];
            let id0 = &slot0.run_id;
            prepare_slot_with_held_domains(
                &client,
                slot0,
                &map,
                Some("cancel-open-tok"),
                &["cancelled-open.test", "rebalanced-open.test"],
            )
            .await;
            let (prepared0, ticket0, opening0) =
                state.take_prepared(id0, Some("cancel-open-tok")).unwrap();
            let mut fut0 = Box::pin(super::start_prepared_partition(
                Arc::clone(&state),
                prepared0,
                ticket0,
                opening0,
                prepared_start_params(id0),
                ctx.clone(),
            ));
            poll_until_held_fence_present(&mut fut0, &state, id0, "cancelled-open.test").await;

            // Cancel while opening and simulate concurrent same-epoch PublishMap on `rebalanced-open.test`.
            let unprep = client.extensions[super::PEER_UNPREPARE_MEMBER]
                .handle(
                    super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                    json!({ "run_id": id0, "admission": "cancel-open-tok" }),
                )
                .await
                .unwrap();
            assert_eq!(unprep["removed"], true, "{unprep}");
            let _ = state.record_held_incoming_fences(
                id0,
                map.map_epoch,
                [(
                    "rebalanced-open.test".to_owned(),
                    Some("worker-b".to_owned()),
                )],
                false,
            );

            let err = fut0
                .await
                .expect_err("cancelled opening must fail with RUN_BUSY");
            assert_eq!(err.code(), "run_busy", "{err}");
            assert!(
                !state.has_newer_held_incoming(id0, "cancelled-open.test", 0),
                "!opening.admitted must remove untouched initial held fence"
            );
            assert!(
                state.has_newer_held_incoming(id0, "rebalanced-open.test", 0),
                "!opening.admitted must preserve concurrently updated same-epoch fence"
            );

            // Subcase B: unsettled ticketed `OpeningPartition::drop` (future
            // dropped mid-`start_partition`).
            let slot1 = &map.slots[1];
            let id1 = &slot1.run_id;
            prepare_slot_with_held_domains(
                &client,
                slot1,
                &map,
                Some("drop-open-tok"),
                &["dropped-open.test", "rebalanced-drop.test"],
            )
            .await;
            let (prepared1, ticket1, opening1) =
                state.take_prepared(id1, Some("drop-open-tok")).unwrap();
            let mut fut1 = Box::pin(super::start_prepared_partition(
                Arc::clone(&state),
                prepared1,
                ticket1,
                opening1,
                prepared_start_params(id1),
                ctx.clone(),
            ));
            poll_until_held_fence_present(&mut fut1, &state, id1, "dropped-open.test").await;
            let _ = state.record_held_incoming_fences(
                id1,
                map.map_epoch,
                [(
                    "rebalanced-drop.test".to_owned(),
                    Some("worker-b".to_owned()),
                )],
                false,
            );
            drop(fut1);
            assert!(
                !state.has_newer_held_incoming(id1, "dropped-open.test", 0),
                "OpeningPartition::drop must remove untouched initial held fence on cancellable opening"
            );
            assert!(
                state.has_newer_held_incoming(id1, "rebalanced-drop.test", 0),
                "OpeningPartition::drop must preserve concurrently updated same-epoch fence"
            );

            // Subcase C: unticketed `UnheldLaunched` opening preserves its
            // initial held fence on drop because the Partition launched unheld.
            prepare_slot_with_held_domains(
                &client,
                slot1,
                &map,
                None,
                &["unheld-live.test"],
            )
            .await;
            let (prepared2, ticket2, opening2) = state.take_prepared(id1, None).unwrap();
            assert!(ticket2.is_none());
            let mut fut2 = Box::pin(super::start_prepared_partition(
                Arc::clone(&state),
                prepared2,
                ticket2,
                opening2,
                prepared_start_params(id1),
                ctx,
            ));
            poll_until_held_fence_present(&mut fut2, &state, id1, "unheld-live.test").await;
            drop(fut2);
            assert!(
                state.has_newer_held_incoming(id1, "unheld-live.test", 0),
                "dropped UnheldLaunched opening must preserve its initial held fence"
            );
        },
    )
    .await;
}

/// Regression for #5203: `ForwardLinksHandler` must preserve `headers`,
/// `secret_headers` (placeholder only), declared `key`, `depth`, and `is_seed`
/// end-to-end across local admission and stale-epoch rerouting, enforcing
/// `same_hostname` Scope and `crawl.max_depth` without widening `scope_seeds`
/// for non-seed off-site links.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end #5203 test exercises forwarding, Scope, max_depth, declared key dedup, runtime seed widening, and epoch rerouting on one live Partition"
)]
async fn forward_links_preserves_headers_secret_headers_key_depth_scope_and_reroutes_whole() {
    use crate::forwarding::{
        ForwardEnvelope, ForwardLinksRequest, ForwardLinksResponse, PEER_FORWARD_LINKS,
    };
    use goodfetch_protocol::page::request::SecretHeader;

    let env = TestEnv::new();
    let crawl_id = RunId::parse("fwd-whole-5203").unwrap();
    let run_id = RunId::parse("fwd-whole-5203-p0").unwrap();
    let remote_run_id = RunId::parse("fwd-whole-5203-p1").unwrap();
    let rerouted_requests = Arc::new(Mutex::new(Vec::<ForwardLinksRequest>::new()));
    let rerouted_peer = Arc::clone(&rerouted_requests);
    let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::new(
        "lead",
        move |method, payload| {
            if method == PEER_FORWARD_LINKS {
                let req: ForwardLinksRequest = serde_json::from_value(payload.clone()).unwrap();
                let count = req.links.len();
                let epoch = req.partition_map_epoch;
                rerouted_peer.lock().push(req);
                return Ok(serde_json::to_value(ForwardLinksResponse {
                    accepted: count,
                    rerouted: 0,
                    credits_granted: u32::try_from(count).unwrap(),
                    current_map_epoch: epoch,
                })
                .unwrap());
            }
            Ok(json!({ "ok": true }))
        },
        |_, _| Ok(json!({ "ok": true })),
    ));
    let site = MemorySite::new(|_url: &Url| Page::html("<html><body>ok</body></html>"));
    let runtime = CrawlRuntime::new(site.tiers(), Sinks::new());
    let (engine, mut dependencies, extensions) =
        build_test_engine(&env, &runtime, Arc::clone(&peer), 5203);
    dependencies
        .environment
        .insert("TEST_API_TOKEN".into(), "super-secret-5203".into());
    let (network, dialer) = transport::in_memory();
    let run_file = env
        .home()
        .join("0.1")
        .join("runs")
        .join(run_id.as_str())
        .join(RUN_FILE);

    let driver = async move {
        let (mut writer, mut lines) = connect_and_hello(dialer).await;
        let mut map = PartitionMap::new(
            2,
            vec![
                PartitionSlot {
                    partition: 0,
                    member: "lead".to_owned(),
                    run_id: run_id.clone(),
                    peer_address: "lead:9671".to_owned(),
                },
                PartitionSlot {
                    partition: 1,
                    member: "worker-b".to_owned(),
                    run_id: remote_run_id,
                    peer_address: "worker-b:9671".to_owned(),
                },
            ],
        );
        map.domain_overrides.insert("stay.test".to_owned(), 0);
        map.domain_overrides.insert("added.test".to_owned(), 0);
        map.domain_overrides.insert("evil.test".to_owned(), 0);
        map.domain_overrides.insert("moved.test".to_owned(), 1);
        let prepared = PreparedPartition {
            crawl_id: crawl_id.clone(),
            partition: 0,
            run_id: run_id.clone(),
            map: map.clone(),
            initial_seeds: vec![seed("https://stay.test/seed")],
            initial_held_domains: vec!["keepalive.test".to_owned()],
        };
        extensions[super::PEER_PREPARE_MEMBER]
            .handle(
                super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                serde_json::to_value(prepared).unwrap(),
            )
            .await
            .unwrap();
        let start = send_rpc(
            &mut writer,
            &mut lines,
            "2",
            "crawl.start",
            json!({
                "run_id": run_id.as_str(),
                "detached": true,
                "seeds": [{ "url": "https://stay.test/seed", "label": "page" }],
                "extraction": { "formats": { "text": true } },
                "settings": {
                    "crawl": { "max_depth": 1 },
                    "secrets": {
                        "placeholders": {
                            "api_token": {
                                "reference": "env:TEST_API_TOKEN",
                                "domains": ["stay.test", "added.test"]
                            }
                        }
                    },
                    "network": {
                        "resolve": goodfetch_memory_site::resolve([
                            "stay.test",
                            "added.test",
                            "evil.test",
                            "moved.test"
                        ])
                    },
                    "politeness": {
                        "sharing": "run",
                        "domain": { "concurrency": 1, "delay": 0 }
                    }
                }
            }),
        )
        .await;
        assert!(start.get("result").is_some(), "crawl.start failed: {start}");
        extensions[super::PEER_REGISTER]
            .handle(
                super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                serde_json::to_value(PartitionedCrawlRecord::from_map(
                    crawl_id.clone(),
                    map.clone(),
                    1_700_000_000_000,
                ))
                .unwrap(),
            )
            .await
            .unwrap();
        extensions[PEER_PUBLISH_MAP]
            .handle(
                super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                serde_json::to_value(PublishMapRequest {
                    crawl_id: crawl_id.clone(),
                    map,
                    hold_incoming_domains: Vec::new(),
                    hold_incoming_from: BTreeMap::new(),
                    target_run_id: Some(run_id.clone()),
                })
                .unwrap(),
            )
            .await
            .unwrap();

        let headers = BTreeMap::from([("x-trace".to_owned(), "trace-5203".to_owned())]);
        let secret_headers = BTreeMap::from([(
            "Authorization".to_owned(),
            SecretHeader::Value {
                placeholder: "api_token".to_owned(),
                prefix: Some("Bearer ".to_owned()),
            },
        )]);
        let mut rich_item = forwarded_link("https://stay.test/item-1", 1);
        rich_item.headers.clone_from(&headers);
        rich_item.secret_headers.clone_from(&secret_headers);
        rich_item.key = Some("decl-k-5203".to_owned());

        let mut dup_by_key = forwarded_link("https://stay.test/item-2-dup", 1);
        dup_by_key.key = Some("decl-k-5203".to_owned());

        let local_batch = ForwardLinksRequest {
            partitioned_crawl_id: crawl_id.clone(),
            target_partition: 0,
            target_run_id: run_id.clone(),
            sender_partition: 1,
            sender_run_epoch: 1,
            partition_map_epoch: 2,
            credits_requested: 8,
            links: vec![
                ForwardEnvelope {
                    request: forwarded_link("https://evil.test/off-site", 1),
                    domain_key: "evil.test".to_owned(),
                },
                ForwardEnvelope {
                    request: forwarded_link("https://stay.test/too-deep", 2),
                    domain_key: "stay.test".to_owned(),
                },
                ForwardEnvelope {
                    request: rich_item,
                    domain_key: "stay.test".to_owned(),
                },
                ForwardEnvelope {
                    request: dup_by_key,
                    domain_key: "stay.test".to_owned(),
                },
                ForwardEnvelope {
                    request: forwarded_seed("https://added.test/seed"),
                    domain_key: "added.test".to_owned(),
                },
                ForwardEnvelope {
                    request: forwarded_link("https://added.test/child", 1),
                    domain_key: "added.test".to_owned(),
                },
            ],
        };
        let raw_resp = extensions[PEER_FORWARD_LINKS]
            .handle(
                super::test_support::test_ext_ctx("worker-b".to_owned(), LeadEpoch::new(1)),
                serde_json::to_value(&local_batch).unwrap(),
            )
            .await
            .unwrap();
        let resp: ForwardLinksResponse = serde_json::from_value(raw_resp).unwrap();
        assert_eq!(
            resp.accepted, 6,
            "all 6 requests enter Run-state admission (3 admitted, 3 refused by Frontier): {resp:?}"
        );
        assert_eq!(resp.rerouted, 0);

        // Stale epoch-1 request for `moved.test` must reroute whole to worker-b under epoch 2.
        let mut moved_req = forwarded_link("https://moved.test/reroute-1", 1);
        moved_req.headers.clone_from(&headers);
        moved_req.secret_headers.clone_from(&secret_headers);
        moved_req.key = Some("moved-key-5203".to_owned());
        let stale_batch = ForwardLinksRequest {
            partitioned_crawl_id: crawl_id.clone(),
            target_partition: 0,
            target_run_id: run_id.clone(),
            sender_partition: 1,
            sender_run_epoch: 1,
            partition_map_epoch: 1,
            credits_requested: 4,
            links: vec![ForwardEnvelope {
                request: moved_req.clone(),
                domain_key: "moved.test".to_owned(),
            }],
        };
        let reroute_raw = extensions[PEER_FORWARD_LINKS]
            .handle(
                super::test_support::test_ext_ctx_with_peer(
                    "worker-b",
                    LeadEpoch::new(1),
                    Arc::clone(&peer),
                ),
                serde_json::to_value(&stale_batch).unwrap(),
            )
            .await
            .unwrap();
        let reroute_resp: ForwardLinksResponse = serde_json::from_value(reroute_raw).unwrap();
        assert_eq!(reroute_resp.accepted, 0);
        assert_eq!(reroute_resp.rerouted, 1);

        let captured = rerouted_requests.lock().clone();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].target_partition, 1);
        assert_eq!(captured[0].partition_map_epoch, 2);
        assert_eq!(captured[0].links.len(), 1);
        assert_eq!(captured[0].links[0].request, moved_req);

        // Wait for local admitted URLs to finish, then inspect SQLite state.
        let _ = send_rpc(
            &mut writer,
            &mut lines,
            "3",
            "run.abort",
            json!({ "run_id": run_id.as_str() }),
        )
        .await;
        let conn = Connection::open(&run_file).unwrap();
        let rows: BTreeMap<String, (u32, Option<String>, Option<String>)> = conn
            .prepare("SELECT url, depth, headers, secret_headers FROM work_items")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?))))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(!rows.contains_key("https://evil.test/off-site"));
        assert!(!rows.contains_key("https://stay.test/too-deep"));
        assert!(!rows.contains_key("https://stay.test/item-2-dup"));
        let (depth, hdr_json, sec_json) = rows.get("https://stay.test/item-1").unwrap();
        assert_eq!(*depth, 1);
        assert_eq!(
            serde_json::from_str::<BTreeMap<String, String>>(hdr_json.as_deref().unwrap()).unwrap(),
            headers
        );
        let sec_raw = sec_json.as_deref().unwrap();
        assert!(!sec_raw.contains("super-secret-5203"));
        assert_eq!(
            serde_json::from_str::<BTreeMap<String, SecretHeader>>(sec_raw).unwrap(),
            secret_headers
        );
        assert_eq!(rows.get("https://added.test/seed").unwrap().0, 0);
        assert_eq!(rows.get("https://added.test/child").unwrap().0, 1);

        let scope_hosts: BTreeSet<String> = conn
            .prepare("SELECT host FROM scope_seeds")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(scope_hosts.contains("stay.test"));
        assert!(scope_hosts.contains("added.test"));
        assert!(!scope_hosts.contains("evil.test"));
    };

    let (served, ()) = tokio::join!(
        engine.run_attached(Network::InMemory(network), dependencies),
        driver
    );
    served.unwrap();
}

/// Regression for #5203: live domain handoff preserves pending `headers`,
/// `secret_headers`, `attempts` / `retried_from` retry budget (`crawl.retry.max`),
/// and `scope_seeds` so Scope and retry limits hold identically after handoff.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end #5203 handoff test checks retry budget exhaustion, header/secret_header persistence, and post-handoff non-seed Scope admission"
)]
async fn domain_handoff_preserves_headers_secret_headers_retry_budget_and_scope_seeds() {
    use goodfetch_protocol::page::request::SecretHeader;

    let env = TestEnv::new();
    let crawl_id = RunId::parse("handoff-whole-5203").unwrap();
    let target_run_id = RunId::parse("handoff-whole-5203-p0").unwrap();
    let retry_fetches = Arc::new(Mutex::new(0_usize));
    let retry_fetches_site = Arc::clone(&retry_fetches);
    let retry_fetch_notify = Arc::new(tokio::sync::Notify::new());
    let retry_fetch_notify_site = Arc::clone(&retry_fetch_notify);
    let site = MemorySite::new(move |url: &Url| {
        if url.as_str() == "https://moving.test/retry-me" {
            *retry_fetches_site.lock() += 1;
            retry_fetch_notify_site.notify_waiters();
            return Page::new(500, "text/plain", "boom");
        }
        Page::html("<html><body>ok</body></html>")
    });
    let runtime = CrawlRuntime::new(site.tiers(), Sinks::new());
    let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::ok("lead"));
    let (engine, mut dependencies, extensions) =
        build_test_engine(&env, &runtime, Arc::clone(&peer), 5204);
    dependencies
        .environment
        .insert("TEST_API_TOKEN".into(), "handoff-secret-5203".into());
    let (network, dialer) = transport::in_memory();
    let run_file = env
        .home()
        .join("0.1")
        .join("runs")
        .join(target_run_id.as_str())
        .join(RUN_FILE);

    let driver = async move {
        let (mut writer, mut lines) = connect_and_hello(dialer).await;
        let map = PartitionMap::new(
            1,
            vec![PartitionSlot {
                partition: 0,
                member: "lead".to_owned(),
                run_id: target_run_id.clone(),
                peer_address: "lead:9671".to_owned(),
            }],
        );
        let prepared = PreparedPartition {
            crawl_id: crawl_id.clone(),
            partition: 0,
            run_id: target_run_id.clone(),
            map,
            initial_seeds: vec![seed("https://stay.test/seed")],
            initial_held_domains: vec!["moving.test".to_owned(), "keepalive.test".to_owned()],
        };
        extensions[super::PEER_PREPARE_MEMBER]
            .handle(
                super::test_support::test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                serde_json::to_value(prepared).unwrap(),
            )
            .await
            .unwrap();
        let start = send_rpc(
            &mut writer,
            &mut lines,
            "2",
            "crawl.start",
            json!({
                "run_id": target_run_id.as_str(),
                "detached": true,
                "seeds": [{ "url": "https://stay.test/seed", "label": "page" }],
                "extraction": { "formats": { "text": true } },
                "settings": {
                    "crawl": { "retry": { "max": 2 } },
                    "secrets": {
                        "placeholders": {
                            "api_token": {
                                "reference": "env:TEST_API_TOKEN",
                                "domains": ["moving.test"]
                            }
                        }
                    },
                    "network": {
                        "resolve": goodfetch_memory_site::resolve([
                            "stay.test",
                            "moving.test",
                            "stranger.test"
                        ])
                    },
                    "politeness": {
                        "sharing": "run",
                        "domain": { "concurrency": 1, "delay": 0 }
                    }
                }
            }),
        )
        .await;
        assert!(start.get("result").is_some(), "crawl.start failed: {start}");

        let headers = BTreeMap::from([("x-handoff".to_owned(), "kept-5203".to_owned())]);
        let secret_headers = BTreeMap::from([(
            "Authorization".to_owned(),
            SecretHeader::Value {
                placeholder: "api_token".to_owned(),
                prefix: Some("Bearer ".to_owned()),
            },
        )]);
        let mut pending_req = forwarded_link("https://moving.test/retry-me", 1);
        pending_req.headers.clone_from(&headers);
        pending_req.secret_headers.clone_from(&secret_headers);
        pending_req.attempts = 2;
        pending_req.retried_from = 0;

        let ack_raw = extensions[PEER_HANDOFF_DOMAIN]
            .handle(
                super::test_support::test_ext_ctx("worker-b".to_owned(), LeadEpoch::new(1)),
                serde_json::to_value(HandoffDomainRequest {
                    crawl_id: crawl_id.clone(),
                    from_partition: 1,
                    from_member: "worker-b".to_owned(),
                    to_partition: 0,
                    to_run_id: target_run_id.clone(),
                    to_member: "lead".to_owned(),
                    map_epoch: 2,
                    sender_run_epoch: 1,
                    snapshot: DomainHandoffSnapshot {
                        domain_key: "moving.test".to_owned(),
                        pending: vec![pending_req],
                        seen_fingerprints: Vec::new(),
                        domain_state: BTreeMap::new(),
                        useful_identities: Vec::new(),
                        scope_seeds: vec![ScopeSeed {
                            host: "moving.test".to_owned(),
                            port: 0,
                            scheme: "https".to_owned(),
                            domain: "moving.test".to_owned(),
                        }],
                    },
                    refetch_stops: Vec::new(),
                    adopted: false,
                })
                .unwrap(),
            )
            .await
            .unwrap();
        let ack: HandoffDomainResponse = serde_json::from_value(ack_raw).unwrap();
        assert!(ack.acked);

        let _ = extensions[PEER_ACTIVATE_DOMAIN]
            .handle(
                super::test_support::test_ext_ctx("worker-b".to_owned(), LeadEpoch::new(1)),
                serde_json::to_value(ActivateDomainRequest {
                    crawl_id,
                    from_member: "worker-b".to_owned(),
                    from_partition: 1,
                    target_run_id: target_run_id.clone(),
                    member: "lead".to_owned(),
                    domain_key: "moving.test".to_owned(),
                    map_epoch: 2,
                    reconcile_withdrawn_source: false,
                })
                .unwrap(),
            )
            .await
            .unwrap();

        // Wait for the handed-off item to be fetched and settle as `failed`
        // without wall-clock sleeps (notify on fetch, then flush & check).
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let notified = retry_fetch_notify.notified();
                if *retry_fetches.lock() > 0 {
                    break;
                }
                notified.await;
            }
            loop {
                let _ = runtime.flush_run_state(&target_run_id).await;
                let status: Option<String> = Connection::open(&run_file).ok().and_then(|c| {
                    c.query_row(
                        "SELECT status FROM work_items WHERE url = 'https://moving.test/retry-me'",
                        [],
                        |r| r.get(0),
                    )
                    .ok()
                });
                if status.as_deref() == Some("failed") {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("handed-off item must settle as failed within 5s");
        assert_eq!(
            *retry_fetches.lock(),
            1,
            "handed-off attempts=2 with crawl.retry.max=2 must execute only 1 final attempt, not 3 fresh retries"
        );

        // Post-handoff non-seed links on moving.test are in scope; stranger.test is out of scope.
        let moving_admitted = runtime
            .admit_forwarded(
                &target_run_id,
                vec![forwarded_link("https://moving.test/child", 1)],
            )
            .await
            .unwrap();
        assert_eq!(moving_admitted, 1);
        let _ = runtime
            .admit_forwarded(
                &target_run_id,
                vec![forwarded_link("https://stranger.test/off", 1)],
            )
            .await
            .unwrap();

        let _ = send_rpc(
            &mut writer,
            &mut lines,
            "3",
            "run.abort",
            json!({ "run_id": target_run_id.as_str() }),
        )
        .await;
        let conn = Connection::open(&run_file).unwrap();
        let child_present: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM work_items WHERE url = 'https://moving.test/child'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            child_present, 1,
            "handed-off scope_seeds must admit non-seed child on moving.test"
        );
        let stranger_present: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM work_items WHERE url = 'https://stranger.test/off'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            stranger_present, 0,
            "off-site non-seed link stranger.test/off must be refused as out_of_scope"
        );
        let (status, attempts, hdr_json, sec_json): (String, u32, Option<String>, Option<String>) =
            conn.query_row(
                "SELECT status, attempts, headers, secret_headers FROM work_items WHERE url = 'https://moving.test/retry-me'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(status, "failed");
        assert_eq!(attempts, 3);
        assert_eq!(
            serde_json::from_str::<BTreeMap<String, String>>(hdr_json.as_deref().unwrap()).unwrap(),
            headers
        );
        let sec_raw = sec_json.as_deref().unwrap();
        assert!(!sec_raw.contains("handoff-secret-5203"));
        assert_eq!(
            serde_json::from_str::<BTreeMap<String, SecretHeader>>(sec_raw).unwrap(),
            secret_headers
        );
    };

    let (served, ()) = tokio::join!(
        engine.run_attached(Network::InMemory(network), dependencies),
        driver
    );
    served.unwrap();
}
