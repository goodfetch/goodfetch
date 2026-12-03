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

use super::bounds::Bounds;
use super::freshness::{CacheRequest, ResponseHead, Stored};
use super::partition::{Keeper, PUBLIC};
use super::scope::{DomainList, EntryScope, WallAllowance};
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
/// Reverse JSON-RPC method for `ResponseCache::drop_unapproved_for_saved_identity`.
pub const CACHE_DROP_UNAPPROVED_METHOD: &str = "$/cache_drop_unapproved";

/// Maximum raw request or response body size transferred across a Browser host
/// reverse cache RPC frame (8 MiB raw base64-encodes to ~10.7 MiB, leaving
/// headroom under [`crate::framing::MAX_MESSAGE_BYTES`]).
pub const MAX_REMOTE_BODY_BYTES: usize = 8 * 1024 * 1024;

/// Headroom reserved for the JSON-RPC envelope around `params` or `result`.
const FRAME_ENVELOPE_HEADROOM: usize = 4096;

/// Link-derived security and resource scope enforced by [`handle_remote_request`]
/// for every reverse `$/cache_*` request arriving from a Browser host (ADRs 0046,
/// 0048, and 0052).
#[derive(Clone, Debug)]
pub struct RemoteCacheScope {
    /// The driving Run's ID; wire `run_id` fields are validated against or
    /// replaced with this value.
    pub run_id: RunId,
    /// The driving Run's person partition (`CALLER` or user); overrides wire `person`.
    pub person: String,
    /// The driving Run's `cache.max_size` and `cache.max_age_ceiling` bounds.
    pub bounds: Bounds,
    /// The driving Run's Wall allowance; overrides wire `allowance`.
    pub allowance: WallAllowance,
    /// The driving Run's `consent.domains` allowlist, used for `$/cache_drop_unapproved`.
    pub consent: DomainList,
    /// The Saved identity name this link is permitted to access, if any.
    pub allowed_saved_identity: Option<String>,
}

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
            | CACHE_DROP_UNAPPROVED_METHOD
    )
}

fn fits_wire_frame(value: &impl Serialize) -> bool {
    struct ByteCounter(usize);

    impl std::io::Write for ByteCounter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(buf.len());
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut counter = ByteCounter(0);
    serde_json::to_writer(&mut counter, value).is_ok()
        && counter.0 < crate::framing::MAX_MESSAGE_BYTES.saturating_sub(FRAME_ENVELOPE_HEADROOM)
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

fn decode_time((secs, nanos): (u64, u32)) -> Option<SystemTime> {
    if nanos >= 1_000_000_000 {
        return None;
    }
    let at = UNIX_EPOCH.checked_add(Duration::new(secs, nanos))?;
    jiff::Timestamp::try_from(at).ok()?;
    Some(at)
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

    fn into_partition_scoped(
        self,
        scope: &RemoteCacheScope,
        translate_session: &impl Fn(&str) -> Option<SessionId>,
    ) -> Option<Partition> {
        let keeper = match self.keeper {
            None => None,
            Some(WireKeeper::SavedIdentity(name)) => {
                if scope.allowed_saved_identity.as_deref() != Some(name.as_str()) {
                    return None;
                }
                Some(Keeper::SavedIdentity(name))
            }
            Some(WireKeeper::Session { run_id, session_id }) => {
                if RunId::parse(&run_id).ok()? != scope.run_id {
                    return None;
                }
                Some(Keeper::Session {
                    run_id: scope.run_id.clone(),
                    session_id: translate_session(&session_id)?,
                })
            }
        };
        Some(Partition {
            keeper,
            person: scope.person.clone(),
            country: self.country,
            language: self.language,
            device: self.device,
        })
    }

    fn into_partition_unscoped(self) -> Option<Partition> {
        let keeper = match self.keeper {
            None => None,
            Some(WireKeeper::SavedIdentity(name)) => Some(Keeper::SavedIdentity(name)),
            Some(WireKeeper::Session { run_id, session_id }) => Some(Keeper::Session {
                run_id: RunId::parse(&run_id).ok()?,
                session_id: SessionId(session_id),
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
        if body.len() > MAX_REMOTE_BODY_BYTES {
            return None;
        }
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
        if body.len() > MAX_REMOTE_BODY_BYTES {
            return None;
        }
        let run_id = match self.run_id {
            Some(raw) => Some(RunId::parse(&raw).ok()?),
            None => None,
        };
        Some(Hit {
            head: self.head.into(),
            body: Bytes::from(body),
            fetched_at: decode_time(self.fetched_at)?,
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

    fn into_stale_scoped(
        self,
        scope: &RemoteCacheScope,
        translate_session: &impl Fn(&str) -> Option<SessionId>,
    ) -> Option<Stale> {
        let e = self.entry;
        let partition = e
            .partition
            .into_partition_scoped(scope, translate_session)?;
        let keeper_partition = partition.keeper.as_ref().and_then(Keeper::partition);
        if e.kept_in != PUBLIC && keeper_partition.as_deref() != Some(e.kept_in.as_str()) {
            return None;
        }
        let run_id = match e.run_id {
            Some(raw) => Some(RunId::parse(&raw).ok()?),
            None => None,
        };
        Some(Stale {
            conditions: self.conditions,
            entry: Box::new(Entry {
                partition,
                kept_in: e.kept_in,
                vary_key: e.vary_key,
                replay_key: e.replay_key,
                stored: Stored {
                    method: e.stored.method,
                    url: e.stored.url,
                    request_headers: e.stored.request_headers,
                    head: e.stored.head.into(),
                    fetched_at: decode_time(e.stored.fetched_at)?,
                },
                body_sha256: e.body_sha256,
                body_size: e.body_size,
                run_id,
                scope: e.scope.into(),
            }),
        })
    }

    fn into_stale_unscoped(self) -> Option<Stale> {
        let e = self.entry;
        let run_id = match e.run_id {
            Some(raw) => Some(RunId::parse(&raw).ok()?),
            None => None,
        };
        Some(Stale {
            conditions: self.conditions,
            entry: Box::new(Entry {
                partition: e.partition.into_partition_unscoped()?,
                kept_in: e.kept_in,
                vary_key: e.vary_key,
                replay_key: e.replay_key,
                stored: Stored {
                    method: e.stored.method,
                    url: e.stored.url,
                    request_headers: e.stored.request_headers,
                    head: e.stored.head.into(),
                    fetched_at: decode_time(e.stored.fetched_at)?,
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

#[derive(Serialize, Deserialize)]
struct DropUnapprovedParams {
    name: String,
}

pub(super) async fn remote_lookup(
    transport: &dyn RemoteCacheTransport,
    partition: &Partition,
    request: &CacheRequest,
    allowance: &WallAllowance,
    refetch: bool,
    now: SystemTime,
) -> Lookup {
    if request.body_raw().len() > MAX_REMOTE_BODY_BYTES {
        return Lookup::Miss;
    }
    let params = LookupParams {
        partition: WirePartition::from_partition(partition),
        request: WireRequest::from_request(request),
        allowance: WireAllowance::from(allowance),
        refetch,
        now: encode_time(now),
    };
    if !fits_wire_frame(&params) {
        return Lookup::Miss;
    }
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
            .into_stale_unscoped()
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
    if request.body_raw().len() > MAX_REMOTE_BODY_BYTES {
        return None;
    }
    let params = LookupParams {
        partition: WirePartition::from_partition(partition),
        request: WireRequest::from_request(request),
        allowance: WireAllowance::from(allowance),
        refetch,
        now: encode_time(now),
    };
    if !fits_wire_frame(&params) {
        return None;
    }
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
    if request.body_raw().len() > MAX_REMOTE_BODY_BYTES {
        return None;
    }
    let params = RevalidateParams {
        stale: WireStale::from_stale(stale),
        request: WireRequest::from_request(request),
        head: WireHead::from(head),
        now: encode_time(now),
    };
    if !fits_wire_frame(&params) {
        return None;
    }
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
    if request.body_raw().len() > MAX_REMOTE_BODY_BYTES || body.len() > MAX_REMOTE_BODY_BYTES {
        return false;
    }
    let params = StoreParams {
        partition: WirePartition::from_partition(partition),
        request: WireRequest::from_request(request),
        head: WireHead::from(head),
        body_b64: BASE64.encode(body),
        scope: WireScope::from(scope),
        run_id: run_id.map(|r| r.as_str().to_owned()),
        now: encode_time(now),
    };
    if !fits_wire_frame(&params) {
        return false;
    }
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

pub(super) async fn remote_drop_unapproved(
    transport: &dyn RemoteCacheTransport,
    name: &str,
) -> u64 {
    let params = DropUnapprovedParams {
        name: name.to_owned(),
    };
    let Ok(value) = serde_json::to_value(&params) else {
        return 0;
    };
    let Some(reply) = transport.call(CACHE_DROP_UNAPPROVED_METHOD, value).await else {
        return 0;
    };
    reply.as_u64().unwrap_or(0)
}

async fn handle_remote_lookup(
    cache: &ResponseCache,
    scope: &RemoteCacheScope,
    params: Value,
    translate_session: &impl Fn(&str) -> Option<SessionId>,
) -> Option<Value> {
    let p: LookupParams = serde_json::from_value(params).ok()?;
    let partition = p
        .partition
        .into_partition_scoped(scope, translate_session)?;
    let request = p.request.into_request()?;
    let now = decode_time(p.now)?;
    let looked = cache
        .lookup_scoped(&partition, &request, &scope.allowance, p.refetch, now)
        .await;
    let wire = match looked {
        Lookup::Fresh(hit) if hit.body.len() <= MAX_REMOTE_BODY_BYTES => {
            let wire = WireLookup::Fresh(WireHit::from(hit));
            if fits_wire_frame(&wire) {
                wire
            } else {
                WireLookup::Miss
            }
        }
        Lookup::Miss | Lookup::Fresh(_) => WireLookup::Miss,
        Lookup::Stale(stale) => {
            let wire = WireLookup::Stale(Box::new(WireStale::from_stale(&stale)));
            if fits_wire_frame(&wire) {
                wire
            } else {
                WireLookup::Miss
            }
        }
    };
    serde_json::to_value(wire).ok()
}

async fn handle_remote_store(
    cache: &ResponseCache,
    scope: &RemoteCacheScope,
    method: &str,
    params: Value,
    translate_session: &impl Fn(&str) -> Option<SessionId>,
) -> Option<Value> {
    let p: StoreParams = serde_json::from_value(params).ok()?;
    let partition = p
        .partition
        .into_partition_scoped(scope, translate_session)?;
    let request = p.request.into_request()?;
    let head = ResponseHead::from(p.head);
    let body = Bytes::from(BASE64.decode(p.body_b64.as_bytes()).ok()?);
    if body.len() > MAX_REMOTE_BODY_BYTES {
        return Some(Value::Bool(false));
    }
    let entry_scope = EntryScope::from(p.scope);
    if let Some(raw) = p.run_id
        && RunId::parse(&raw).ok()? != scope.run_id
    {
        return None;
    }
    let now = decode_time(p.now)?;
    let stored = if method == CACHE_STORE_METHOD {
        cache
            .store_scoped(
                &partition,
                &request,
                &head,
                body,
                &entry_scope,
                Some(&scope.run_id),
                now,
            )
            .await
    } else {
        cache
            .store_replayed_scoped(
                &partition,
                &request,
                &head,
                body,
                &entry_scope,
                Some(&scope.run_id),
                now,
            )
            .await
    };
    Some(Value::Bool(stored))
}

/// Serves one reverse `$/cache_*` request from a Browser host against this
/// driving engine's local [`ResponseCache`], enforcing `scope` and translating
/// any remote Session ID via `translate_session`.
///
/// # Cancel safety
///
/// Dropping the future cancels waiting on the underlying cache store operation;
/// any write already handed to the cache writer may still commit, while read
/// lookups simply discard their result.
pub async fn handle_remote_request(
    cache: &ResponseCache,
    scope: &RemoteCacheScope,
    method: &str,
    params: Value,
    translate_session: impl Fn(&str) -> Option<SessionId>,
) -> Option<Value> {
    let cache = cache.bounded(scope.bounds);
    match method {
        CACHE_LOOKUP_METHOD => {
            handle_remote_lookup(&cache, scope, params, &translate_session).await
        }
        CACHE_REPLAY_METHOD => {
            let p: LookupParams = serde_json::from_value(params).ok()?;
            let partition = p
                .partition
                .into_partition_scoped(scope, &translate_session)?;
            let request = p.request.into_request()?;
            let now = decode_time(p.now)?;
            let hit = cache
                .replayed_scoped(&partition, &request, &scope.allowance, p.refetch, now)
                .await
                .filter(|h| h.body.len() <= MAX_REMOTE_BODY_BYTES)
                .map(WireHit::from)
                .filter(fits_wire_frame);
            serde_json::to_value(hit).ok()
        }
        CACHE_REVALIDATE_METHOD => {
            let p: RevalidateParams = serde_json::from_value(params).ok()?;
            let stale = p.stale.into_stale_scoped(scope, &translate_session)?;
            let request = p.request.into_request()?;
            let head = ResponseHead::from(p.head);
            let now = decode_time(p.now)?;
            let hit = cache
                .revalidated(stale, &request, &head, now)
                .await
                .filter(|h| h.body.len() <= MAX_REMOTE_BODY_BYTES)
                .map(WireHit::from)
                .filter(fits_wire_frame);
            serde_json::to_value(hit).ok()
        }
        CACHE_STORE_METHOD | CACHE_STORE_REPLAYED_METHOD => {
            handle_remote_store(&cache, scope, method, params, &translate_session).await
        }
        CACHE_FORGET_SESSION_METHOD => {
            let p: ForgetSessionParams = serde_json::from_value(params).ok()?;
            if RunId::parse(&p.run_id).ok()? != scope.run_id {
                return None;
            }
            let session_id = translate_session(&p.session_id)?;
            let _ = cache.forget_session(&scope.run_id, &session_id).await;
            Some(serde_json::json!({}))
        }
        CACHE_DROP_UNAPPROVED_METHOD => {
            let p: DropUnapprovedParams = serde_json::from_value(params).ok()?;
            if scope.allowed_saved_identity.as_deref() != Some(p.name.as_str()) {
                return None;
            }
            let dropped = cache
                .drop_unapproved_for_saved_identity(
                    &scope.person,
                    &p.name,
                    &scope.consent,
                    &scope.allowance,
                )
                .await
                .unwrap_or(0);
            Some(Value::from(dropped))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::tasks::TaskOwner;
    use goodfetch_counted_work::CountedWork;

    #[derive(Debug)]
    struct CountingTransport(crate::sync::Mutex<usize>);

    impl RemoteCacheTransport for CountingTransport {
        fn call<'a>(
            &'a self,
            _method: &'static str,
            _params: Value,
        ) -> Pin<Box<dyn Future<Output = Option<Value>> + Send + 'a>> {
            *self.0.lock() += 1;
            Box::pin(async { Some(Value::Bool(true)) })
        }
    }

    #[test]
    fn decode_time_rejects_invalid_nanos_overflow_and_out_of_rfc3339() {
        // nanos >= 1_000_000_000 must be rejected without panicking.
        assert!(decode_time((0, 1_000_000_000)).is_none());
        assert!(decode_time((100, u32::MAX)).is_none());
        // Overflow past SystemTime range must be rejected without panicking.
        assert!(decode_time((u64::MAX, 0)).is_none());
        // Year > 9999 (valid SystemTime on 64-bit Linux, outside RFC 3339) must be rejected.
        assert!(decode_time((300_000_000_000, 0)).is_none());
        // Valid timestamp succeeds.
        let valid = decode_time((1_700_000_000, 123_456_789));
        assert!(valid.is_some());
    }

    fn test_scope(run_id: RunId, max_size: u64) -> RemoteCacheScope {
        RemoteCacheScope {
            run_id,
            person: "caller".to_owned(),
            bounds: Bounds {
                max_size,
                max_age_ceiling: Duration::from_secs(3600),
            },
            allowance: WallAllowance::default(),
            consent: DomainList::default(),
            allowed_saved_identity: Some("alice".to_owned()),
        }
    }

    fn test_store_params(
        keeper: Option<WireKeeper>,
        run_id: &RunId,
        body: &[u8],
        now: (u64, u32),
    ) -> Value {
        let req = CacheRequest::from_wire(
            "GET".to_owned(),
            "https://example.com/data".to_owned(),
            Vec::new(),
            Bytes::new(),
        );
        let head = ResponseHead {
            status: 200,
            headers: vec![("cache-control".to_owned(), "max-age=60".to_owned())],
        };
        serde_json::to_value(StoreParams {
            partition: WirePartition {
                keeper,
                person: "forged".to_owned(),
                country: String::new(),
                language: String::new(),
                device: String::new(),
            },
            request: WireRequest::from_request(&req),
            head: WireHead::from(&head),
            body_b64: BASE64.encode(body),
            scope: WireScope::from(&EntryScope::default()),
            run_id: Some(run_id.as_str().to_owned()),
            now,
        })
        .expect("serialize")
    }

    fn test_revalidate_params(kept_in: &str, run_id: &RunId, now: (u64, u32)) -> Value {
        let req = CacheRequest::from_wire(
            "GET".to_owned(),
            "https://example.com/data".to_owned(),
            Vec::new(),
            Bytes::new(),
        );
        let head = ResponseHead {
            status: 200,
            headers: vec![("cache-control".to_owned(), "max-age=60".to_owned())],
        };
        serde_json::to_value(RevalidateParams {
            stale: WireStale {
                conditions: Vec::new(),
                entry: WireEntry {
                    partition: WirePartition {
                        keeper: None,
                        person: "caller".to_owned(),
                        country: String::new(),
                        language: String::new(),
                        device: String::new(),
                    },
                    kept_in: kept_in.to_owned(),
                    vary_key: String::new(),
                    replay_key: String::new(),
                    stored: WireStored {
                        method: "GET".to_owned(),
                        url: "https://example.com/data".to_owned(),
                        request_headers: Vec::new(),
                        head: WireHead::from(&head),
                        fetched_at: now,
                    },
                    body_sha256: String::new(),
                    body_size: 2,
                    run_id: Some(run_id.as_str().to_owned()),
                    scope: WireScope::from(&EntryScope::default()),
                },
            },
            request: WireRequest::from_request(&req),
            head: WireHead::from(&ResponseHead {
                status: 304,
                headers: Vec::new(),
            }),
            now,
        })
        .expect("serialize")
    }

    #[test]
    fn remote_cache_scope_enforces_run_saved_identity_kept_in_and_bounds() {
        goodfetch_test_support::runtime().block_on(async {
            let dir = tempfile::tempdir().expect("tempdir");
            let owner = Arc::new(TaskOwner::root(crate::tasks::BlockingPolicy::Threads));
            let cache = ResponseCache::of(
                dir.path().to_path_buf(),
                None,
                Arc::clone(&owner),
                CountedWork::default(),
            );
            let run_a = RunId::parse("run_a").expect("valid run id");
            let run_b = RunId::parse("run_b").expect("valid run id");
            let scope = test_scope(run_a.clone(), 16);
            let now = encode_time(UNIX_EPOCH + Duration::from_secs(1_700_000_000));

            // 1. Out-of-scope SavedIdentity is rejected.
            let bad_identity = test_store_params(
                Some(WireKeeper::SavedIdentity("bob".to_owned())),
                &run_a,
                b"ok",
                now,
            );
            assert!(
                handle_remote_request(&cache, &scope, CACHE_STORE_METHOD, bad_identity, |_| None)
                    .await
                    .is_none()
            );

            // 2. Out-of-scope run_id is rejected.
            let bad_run = test_store_params(None, &run_b, b"ok", now);
            assert!(
                handle_remote_request(&cache, &scope, CACHE_STORE_METHOD, bad_run, |_| None)
                    .await
                    .is_none()
            );

            // 3. Unknown session_id is rejected on forget_session.
            let bad_forget = serde_json::to_value(ForgetSessionParams {
                run_id: run_a.as_str().to_owned(),
                session_id: "unknown-session".to_owned(),
            })
            .expect("serialize");
            assert!(
                handle_remote_request(
                    &cache,
                    &scope,
                    CACHE_FORGET_SESSION_METHOD,
                    bad_forget,
                    |_| None,
                )
                .await
                .is_none()
            );

            // 4. Forged kept_in on revalidate is rejected.
            let bad_reval = test_revalidate_params("victim-identity", &run_a, now);
            assert!(
                handle_remote_request(
                    &cache,
                    &scope,
                    CACHE_REVALIDATE_METHOD,
                    bad_reval,
                    |_| None,
                )
                .await
                .is_none()
            );

            // 5. Bounds (max_size = 16) are enforced on store.
            let too_big_for_bounds = test_store_params(None, &run_a, &[b'x'; 32], now);
            let reply = handle_remote_request(
                &cache,
                &scope,
                CACHE_STORE_METHOD,
                too_big_for_bounds,
                |_| None,
            )
            .await;
            assert_eq!(reply, Some(Value::Bool(false)));

            owner.stop().await;
        });
    }

    #[test]
    fn remote_cache_caps_oversized_bodies_cleanly() {
        goodfetch_test_support::runtime().block_on(async {
            let transport = CountingTransport(crate::sync::Mutex::new(0));
            let partition = Partition {
                keeper: None,
                person: "caller".to_owned(),
                country: String::new(),
                language: String::new(),
                device: String::new(),
            };
            let req = CacheRequest::from_wire(
                "GET".to_owned(),
                "https://example.com/big".to_owned(),
                Vec::new(),
                Bytes::new(),
            );
            let head = ResponseHead {
                status: 200,
                headers: vec![("cache-control".to_owned(), "max-age=60".to_owned())],
            };
            let oversized = Bytes::from(vec![b'a'; MAX_REMOTE_BODY_BYTES + 1]);
            let stored = remote_store(
                &transport,
                CACHE_STORE_METHOD,
                &partition,
                &req,
                &head,
                &oversized,
                &EntryScope::default(),
                None,
                UNIX_EPOCH + Duration::from_secs(1_700_000_000),
            )
            .await;
            assert!(!stored);
            assert_eq!(
                *transport.0.lock(),
                0,
                "oversized body must be skipped before calling remote transport"
            );

            let oversized_req = CacheRequest::from_wire(
                "POST".to_owned(),
                "https://example.com/big".to_owned(),
                Vec::new(),
                oversized,
            );
            let looked = remote_lookup(
                &transport,
                &partition,
                &oversized_req,
                &WallAllowance::default(),
                false,
                UNIX_EPOCH + Duration::from_secs(1_700_000_000),
            )
            .await;
            assert!(matches!(looked, Lookup::Miss));
            assert_eq!(
                *transport.0.lock(),
                0,
                "oversized request body must miss before calling remote transport"
            );
        });
    }
}
