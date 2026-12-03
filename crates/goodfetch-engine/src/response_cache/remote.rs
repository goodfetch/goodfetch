//! Remote Response cache transport for Browser hosts (ADRs 0022 and 0046).
//!
//! A listening Browser host runs in an ephemeral profile folder that is wiped
//! when its Session ends, whereas the user's Response cache lives on the
//! driving engine. When a Browser host connection is attached, Response cache
//! lookups, revalidations, stores and session forgets cross the Browser host
//! link as internal `$/cache_*` JSON-RPC requests so cached entries persist
//! across Runs and across ephemeral Browser host processes.

use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use data_encoding::BASE64;
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::run::RunId;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::freshness::{CacheRequest, ResponseHead, Stored};
use super::partition::Keeper;
use super::scope::{EntryScope, WallAllowance};
use super::{Entry, Hit, Lookup, Partition, ResponseCache, Stale};

/// Reverse JSON-RPC method for `ResponseCache::lookup_scoped`.
pub const CACHE_LOOKUP_METHOD: &str = "$/cache_lookup";
/// Reverse JSON-RPC method for `ResponseCache::replayed_scoped`.
pub const CACHE_REPLAY_METHOD: &str = "$/cache_replay";
/// Reverse JSON-RPC method for `ResponseCache::revalidated`.
pub const CACHE_REVALIDATE_METHOD: &str = "$/cache_revalidate";
/// Reverse JSON-RPC method for `ResponseCache::store_scoped`.
pub const CACHE_STORE_METHOD: &str = "$/cache_store";
/// Reverse JSON-RPC method for `ResponseCache::store_replayed_scoped`.
pub const CACHE_STORE_REPLAYED_METHOD: &str = "$/cache_store_replayed";
/// Reverse JSON-RPC method for `ResponseCache::forget_session`.
pub const CACHE_FORGET_SESSION_METHOD: &str = "$/cache_forget_session";

/// Returns whether `method` is one of the internal Browser-host Response cache
/// reverse RPC methods.
#[must_use]
pub fn is_cache_method(method: &str) -> bool {
    matches!(
        method,
        CACHE_LOOKUP_METHOD
            | CACHE_REPLAY_METHOD
            | CACHE_REVALIDATE_METHOD
            | CACHE_STORE_METHOD
            | CACHE_STORE_REPLAYED_METHOD
            | CACHE_FORGET_SESSION_METHOD
    )
}

/// Decoupled reverse JSON-RPC transport used by a Browser host's
/// [`ResponseCache`] to query and update the driving engine's Response cache
/// without creating a module dependency cycle on `rpc` or `client`.
pub(crate) trait RemoteCacheTransport: Send + Sync + std::fmt::Debug {
    fn call<'a>(
        &'a self,
        method: &'static str,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Option<Value>> + Send + 'a>>;
}

fn encode_time(at: SystemTime) -> (u64, u32) {
    let dur = at.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
    (dur.as_secs(), dur.subsec_nanos())
}

fn decode_time((secs, nanos): (u64, u32)) -> SystemTime {
    UNIX_EPOCH + Duration::new(secs, nanos)
}

#[derive(Serialize, Deserialize)]
enum WireKeeper {
    SavedIdentity(String),
    Session { run_id: String, session_id: String },
}

#[derive(Serialize, Deserialize)]
struct WirePartition {
    keeper: Option<WireKeeper>,
    person: String,
    country: String,
    language: String,
    device: String,
}

impl WirePartition {
    fn from_partition(partition: &Partition) -> Self {
        Self {
            keeper: partition.keeper.as_ref().map(|k| match k {
                Keeper::SavedIdentity(name) => WireKeeper::SavedIdentity(name.clone()),
                Keeper::Session { run_id, session_id } => WireKeeper::Session {
                    run_id: run_id.as_str().to_owned(),
                    session_id: session_id.0.clone(),
                },
            }),
            person: partition.person.clone(),
            country: partition.country.clone(),
            language: partition.language.clone(),
            device: partition.device.clone(),
        }
    }

    fn into_partition(self, translate_session: &impl Fn(&str) -> SessionId) -> Option<Partition> {
        let keeper = match self.keeper {
            None => None,
            Some(WireKeeper::SavedIdentity(name)) => Some(Keeper::SavedIdentity(name)),
            Some(WireKeeper::Session { run_id, session_id }) => Some(Keeper::Session {
                run_id: RunId::parse(&run_id).ok()?,
                session_id: translate_session(&session_id),
            }),
        };
        Some(Partition {
            keeper,
            person: self.person,
            country: self.country,
            language: self.language,
            device: self.device,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct WireRequest {
    method: String,
    url: String,
    headers: Vec<(String, String)>,
    body_b64: String,
}

impl WireRequest {
    fn from_request(req: &CacheRequest) -> Self {
        Self {
            method: req.method.clone(),
            url: req.url.clone(),
            headers: req.headers_raw().to_vec(),
            body_b64: BASE64.encode(req.body_raw()),
        }
    }

    fn into_request(self) -> Option<CacheRequest> {
        let body = BASE64.decode(self.body_b64.as_bytes()).ok()?;
        Some(CacheRequest::from_wire(
            self.method,
            self.url,
            self.headers,
            Bytes::from(body),
        ))
    }
}

#[derive(Serialize, Deserialize)]
struct WireHead {
    status: u16,
    headers: Vec<(String, String)>,
}

impl From<&ResponseHead> for WireHead {
    fn from(head: &ResponseHead) -> Self {
        Self {
            status: head.status,
            headers: head.headers.clone(),
        }
    }
}

impl From<WireHead> for ResponseHead {
    fn from(head: WireHead) -> Self {
        Self {
            status: head.status,
            headers: head.headers,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct WireAllowance {
    wall: Vec<String>,
    refetch: Vec<String>,
    denied: Vec<String>,
}

impl From<&WallAllowance> for WireAllowance {
    fn from(a: &WallAllowance) -> Self {
        let (wall, refetch, denied) = a.domain_lists();
        Self {
            wall: wall.to_vec(),
            refetch: refetch.to_vec(),
            denied: denied.to_vec(),
        }
    }
}

impl From<WireAllowance> for WallAllowance {
    fn from(a: WireAllowance) -> Self {
        Self::from_domain_lists(a.wall, a.refetch, a.denied)
    }
}

#[derive(Serialize, Deserialize)]
struct WireScope {
    wall_domain: Option<String>,
    wall_refetch: bool,
    consent_domain: Option<String>,
}

impl From<&EntryScope> for WireScope {
    fn from(s: &EntryScope) -> Self {
        Self {
            wall_domain: s.wall_domain.clone(),
            wall_refetch: s.wall_refetch,
            consent_domain: s.consent_domain.clone(),
        }
    }
}

impl From<WireScope> for EntryScope {
    fn from(s: WireScope) -> Self {
        Self {
            wall_domain: s.wall_domain,
            wall_refetch: s.wall_refetch,
            consent_domain: s.consent_domain,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct WireHit {
    head: WireHead,
    body_b64: String,
    fetched_at: (u64, u32),
    run_id: Option<String>,
}

impl From<Hit> for WireHit {
    fn from(hit: Hit) -> Self {
        Self {
            head: WireHead::from(&hit.head),
            body_b64: BASE64.encode(&hit.body),
            fetched_at: encode_time(hit.fetched_at),
            run_id: hit.run_id.map(|r| r.as_str().to_owned()),
        }
    }
}

impl WireHit {
    fn into_hit(self) -> Option<Hit> {
        let body = BASE64.decode(self.body_b64.as_bytes()).ok()?;
        let run_id = match self.run_id {
            Some(raw) => Some(RunId::parse(&raw).ok()?),
            None => None,
        };
        Some(Hit {
            head: self.head.into(),
            body: Bytes::from(body),
            fetched_at: decode_time(self.fetched_at),
            run_id,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct WireStored {
    method: String,
    url: String,
    request_headers: Vec<(String, String)>,
    head: WireHead,
    fetched_at: (u64, u32),
}

#[derive(Serialize, Deserialize)]
struct WireEntry {
    partition: WirePartition,
    kept_in: String,
    vary_key: String,
    replay_key: String,
    stored: WireStored,
    body_sha256: String,
    body_size: u64,
    run_id: Option<String>,
    scope: WireScope,
}

#[derive(Serialize, Deserialize)]
struct WireStale {
    conditions: Vec<(String, String)>,
    entry: WireEntry,
}

impl WireStale {
    fn from_stale(stale: &Stale) -> Self {
        let e = &stale.entry;
        Self {
            conditions: stale.conditions.clone(),
            entry: WireEntry {
                partition: WirePartition::from_partition(&e.partition),
                kept_in: e.kept_in.clone(),
                vary_key: e.vary_key.clone(),
                replay_key: e.replay_key.clone(),
                stored: WireStored {
                    method: e.stored.method.clone(),
                    url: e.stored.url.clone(),
                    request_headers: e.stored.request_headers.clone(),
                    head: WireHead::from(&e.stored.head),
                    fetched_at: encode_time(e.stored.fetched_at),
                },
                body_sha256: e.body_sha256.clone(),
                body_size: e.body_size,
                run_id: e.run_id.as_ref().map(|r| r.as_str().to_owned()),
                scope: WireScope::from(&e.scope),
            },
        }
    }

    fn into_stale(self, translate_session: &impl Fn(&str) -> SessionId) -> Option<Stale> {
        let e = self.entry;
        let run_id = match e.run_id {
            Some(raw) => Some(RunId::parse(&raw).ok()?),
            None => None,
        };
        Some(Stale {
            conditions: self.conditions,
            entry: Box::new(Entry {
                partition: e.partition.into_partition(translate_session)?,
                kept_in: e.kept_in,
                vary_key: e.vary_key,
                replay_key: e.replay_key,
                stored: Stored {
                    method: e.stored.method,
                    url: e.stored.url,
                    request_headers: e.stored.request_headers,
                    head: e.stored.head.into(),
                    fetched_at: decode_time(e.stored.fetched_at),
                },
                body_sha256: e.body_sha256,
                body_size: e.body_size,
                run_id,
                scope: e.scope.into(),
            }),
        })
    }
}

#[derive(Serialize, Deserialize)]
enum WireLookup {
    Miss,
    Fresh(WireHit),
    Stale(Box<WireStale>),
}

#[derive(Serialize, Deserialize)]
struct LookupParams {
    partition: WirePartition,
    request: WireRequest,
    allowance: WireAllowance,
    refetch: bool,
    now: (u64, u32),
}

#[derive(Serialize, Deserialize)]
struct RevalidateParams {
    stale: WireStale,
    request: WireRequest,
    head: WireHead,
    now: (u64, u32),
}

#[derive(Serialize, Deserialize)]
struct StoreParams {
    partition: WirePartition,
    request: WireRequest,
    head: WireHead,
    body_b64: String,
    scope: WireScope,
    run_id: Option<String>,
    now: (u64, u32),
}

#[derive(Serialize, Deserialize)]
struct ForgetSessionParams {
    run_id: String,
    session_id: String,
}

pub(super) async fn remote_lookup(
    transport: &dyn RemoteCacheTransport,
    partition: &Partition,
    request: &CacheRequest,
    allowance: &WallAllowance,
    refetch: bool,
    now: SystemTime,
) -> Lookup {
    let params = LookupParams {
        partition: WirePartition::from_partition(partition),
        request: WireRequest::from_request(request),
        allowance: WireAllowance::from(allowance),
        refetch,
        now: encode_time(now),
    };
    let Ok(value) = serde_json::to_value(&params) else {
        return Lookup::Miss;
    };
    let Some(reply) = transport.call(CACHE_LOOKUP_METHOD, value).await else {
        return Lookup::Miss;
    };
    let Ok(wire) = serde_json::from_value::<WireLookup>(reply) else {
        return Lookup::Miss;
    };
    match wire {
        WireLookup::Miss => Lookup::Miss,
        WireLookup::Fresh(hit) => hit.into_hit().map_or(Lookup::Miss, Lookup::Fresh),
        WireLookup::Stale(stale) => stale
            .into_stale(&|sid| SessionId(sid.to_owned()))
            .map_or(Lookup::Miss, Lookup::Stale),
    }
}

pub(super) async fn remote_replay(
    transport: &dyn RemoteCacheTransport,
    partition: &Partition,
    request: &CacheRequest,
    allowance: &WallAllowance,
    refetch: bool,
    now: SystemTime,
) -> Option<Hit> {
    let params = LookupParams {
        partition: WirePartition::from_partition(partition),
        request: WireRequest::from_request(request),
        allowance: WireAllowance::from(allowance),
        refetch,
        now: encode_time(now),
    };
    let value = serde_json::to_value(&params).ok()?;
    let reply = transport.call(CACHE_REPLAY_METHOD, value).await?;
    let wire = serde_json::from_value::<Option<WireHit>>(reply).ok()??;
    wire.into_hit()
}

pub(super) async fn remote_revalidate(
    transport: &dyn RemoteCacheTransport,
    stale: &Stale,
    request: &CacheRequest,
    head: &ResponseHead,
    now: SystemTime,
) -> Option<Hit> {
    let params = RevalidateParams {
        stale: WireStale::from_stale(stale),
        request: WireRequest::from_request(request),
        head: WireHead::from(head),
        now: encode_time(now),
    };
    let value = serde_json::to_value(&params).ok()?;
    let reply = transport.call(CACHE_REVALIDATE_METHOD, value).await?;
    let wire = serde_json::from_value::<Option<WireHit>>(reply).ok()??;
    wire.into_hit()
}

#[expect(
    clippy::too_many_arguments,
    reason = "mirrors ResponseCache::store_scoped arguments across the Browser host link"
)]
pub(super) async fn remote_store(
    transport: &dyn RemoteCacheTransport,
    method: &'static str,
    partition: &Partition,
    request: &CacheRequest,
    head: &ResponseHead,
    body: &Bytes,
    scope: &EntryScope,
    run_id: Option<&RunId>,
    now: SystemTime,
) -> bool {
    let params = StoreParams {
        partition: WirePartition::from_partition(partition),
        request: WireRequest::from_request(request),
        head: WireHead::from(head),
        body_b64: BASE64.encode(body),
        scope: WireScope::from(scope),
        run_id: run_id.map(|r| r.as_str().to_owned()),
        now: encode_time(now),
    };
    let Ok(value) = serde_json::to_value(&params) else {
        return false;
    };
    let Some(reply) = transport.call(method, value).await else {
        return false;
    };
    reply.as_bool().unwrap_or(false)
}

pub(super) async fn remote_forget_session(
    transport: &dyn RemoteCacheTransport,
    run_id: &RunId,
    session_id: &SessionId,
) {
    let params = ForgetSessionParams {
        run_id: run_id.as_str().to_owned(),
        session_id: session_id.0.clone(),
    };
    if let Ok(value) = serde_json::to_value(&params) {
        let _ = transport.call(CACHE_FORGET_SESSION_METHOD, value).await;
    }
}

/// Serves one reverse `$/cache_*` request from a Browser host against this
/// driving engine's local [`ResponseCache`], translating any remote Session ID
/// via `translate_session`.
pub async fn handle_remote_request(
    cache: &ResponseCache,
    method: &str,
    params: Value,
    translate_session: impl Fn(&str) -> SessionId,
) -> Option<Value> {
    match method {
        CACHE_LOOKUP_METHOD => {
            let p: LookupParams = serde_json::from_value(params).ok()?;
            let partition = p.partition.into_partition(&translate_session)?;
            let request = p.request.into_request()?;
            let allowance = WallAllowance::from(p.allowance);
            let looked = cache
                .lookup_scoped(
                    &partition,
                    &request,
                    &allowance,
                    p.refetch,
                    decode_time(p.now),
                )
                .await;
            let wire = match looked {
                Lookup::Miss => WireLookup::Miss,
                Lookup::Fresh(hit) => WireLookup::Fresh(WireHit::from(hit)),
                Lookup::Stale(stale) => WireLookup::Stale(Box::new(WireStale::from_stale(&stale))),
            };
            serde_json::to_value(wire).ok()
        }
        CACHE_REPLAY_METHOD => {
            let p: LookupParams = serde_json::from_value(params).ok()?;
            let partition = p.partition.into_partition(&translate_session)?;
            let request = p.request.into_request()?;
            let allowance = WallAllowance::from(p.allowance);
            let hit = cache
                .replayed_scoped(
                    &partition,
                    &request,
                    &allowance,
                    p.refetch,
                    decode_time(p.now),
                )
                .await
                .map(WireHit::from);
            serde_json::to_value(hit).ok()
        }
        CACHE_REVALIDATE_METHOD => {
            let p: RevalidateParams = serde_json::from_value(params).ok()?;
            let stale = p.stale.into_stale(&translate_session)?;
            let request = p.request.into_request()?;
            let head = ResponseHead::from(p.head);
            let hit = cache
                .revalidated(stale, &request, &head, decode_time(p.now))
                .await
                .map(WireHit::from);
            serde_json::to_value(hit).ok()
        }
        CACHE_STORE_METHOD | CACHE_STORE_REPLAYED_METHOD => {
            let p: StoreParams = serde_json::from_value(params).ok()?;
            let partition = p.partition.into_partition(&translate_session)?;
            let request = p.request.into_request()?;
            let head = ResponseHead::from(p.head);
            let body = Bytes::from(BASE64.decode(p.body_b64.as_bytes()).ok()?);
            let scope = EntryScope::from(p.scope);
            let run_id = match p.run_id {
                Some(raw) => Some(RunId::parse(&raw).ok()?),
                None => None,
            };
            let stored = if method == CACHE_STORE_METHOD {
                cache
                    .store_scoped(
                        &partition,
                        &request,
                        &head,
                        body,
                        &scope,
                        run_id.as_ref(),
                        decode_time(p.now),
                    )
                    .await
            } else {
                cache
                    .store_replayed_scoped(
                        &partition,
                        &request,
                        &head,
                        body,
                        &scope,
                        run_id.as_ref(),
                        decode_time(p.now),
                    )
                    .await
            };
            Some(Value::Bool(stored))
        }
        CACHE_FORGET_SESSION_METHOD => {
            let p: ForgetSessionParams = serde_json::from_value(params).ok()?;
            let run_id = RunId::parse(&p.run_id).ok()?;
            let session_id = translate_session(&p.session_id);
            let _ = cache.forget_session(&run_id, &session_id).await;
            Some(serde_json::json!({}))
        }
        _ => None,
    }
}
