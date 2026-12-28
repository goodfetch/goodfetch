//! The Politeness store against a real Valkey (ADRs 0053 and 0059, Linux):
//! its Permits are leases that expire unless renewed, its rates are GCRA,
//! a Permit given back wakes the key's waiters through pub/sub, and every
//! time its scripts read is the server's. Each test runs its own server,
//! under a namespace of its own.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::audit::AuditLog;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::dns::HostMapping;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::metrics::{METER, Metrics};
use goodfetch_engine::politeness::store::{
    HeartbeatParams, LAYOUT_MAJOR, Lease, Pace, PolitenessStore, StoreError, TakeShared,
};
use goodfetch_engine::politeness::{
    Ending, Holder, KeyState, MemoryTables, PermitRule, Politeness, PolitenessOptions,
    RunPoliteness, RunPolitenessParts, SharedPoliteness, SharedPolitenessParts, SharedRule, Step,
    Taken, Verdict,
};
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::secrets::{Carried, Keychain, Secrets};
use goodfetch_engine::settings::{Layers, Values, resolve};
use goodfetch_engine::sync::{AtomicU64, Ordering};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_engine::transport::{self, Network};
use goodfetch_engine::{
    CallContext, CallError, Channel, Composition, Contribution, Dependencies, Engine, Handler,
    Identity,
};
use goodfetch_protocol::catalog::{
    Operation, OperationClass, OperationKind, PROTOCOL_VERSION, Product, Reach, Stability,
    schema_of,
};
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::politeness::store::PolitenessStoreConfiguration;
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::settings::SettingsLayer;
use goodfetch_test_support::{CapturedLog, TestEnv, Toxiproxy, Valkey, model_trace};
#[cfg(target_os = "linux")]
use goodfetch_test_support::{ValkeyCluster, ValkeySentinel};
use opentelemetry::metrics::MeterProvider as _;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use prometheus::Encoder as _;
use proptest::prelude::*;
use rstest::rstest;
use rusqlite::Connection;
use secrecy::SecretString;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tracing_subscriber::layer::SubscriberExt as _;

const LONG_LEASE: Duration = Duration::from_secs(30);

/// The store at `valkey`'s server, under `namespace`.
fn server(valkey: &Valkey, namespace: &str) -> PolitenessStoreConfiguration {
    PolitenessStoreConfiguration::read(&json!({
        "namespace": namespace,
        "addressing": { "kind": "server", "url": valkey.url() },
    }))
    .unwrap()
}

/// Makes `valkey` ask every client for `password`, as its operator would.
#[expect(
    clippy::disallowed_methods,
    reason = "the test sets the server's password through a client of its own, outside the Simulation (ADR 0060)"
)]
async fn require_password(valkey: &Valkey, password: &str) {
    let client = redis::Client::open(valkey.url()).unwrap();
    let mut connection = client.get_multiplexed_async_connection().await.unwrap();
    redis::cmd("CONFIG")
        .arg("SET")
        .arg("requirepass")
        .arg(password)
        .exec_async(&mut connection)
        .await
        .unwrap();
}

/// Deletes a key's shared state hash in `valkey` to simulate remote TTL expiry.
#[expect(
    clippy::disallowed_methods,
    reason = "the test deletes the key's remote state hash through a client of its own to simulate TTL expiry, outside the Simulation (ADR 0060)"
)]
async fn delete_remote_state(valkey: &Valkey, namespace: &str, key: &str) {
    let client = redis::Client::open(valkey.url()).unwrap();
    let mut connection = client.get_multiplexed_async_connection().await.unwrap();
    let state_key = format!("{namespace}:politeness:{LAYOUT_MAJOR}:{{{key}}}:state");
    let deleted: i64 = redis::cmd("DEL")
        .arg(&state_key)
        .query_async(&mut connection)
        .await
        .unwrap();
    assert_eq!(deleted, 1, "expected remote state hash key {state_key}");
}

/// Polls Valkey until `{namespace}:politeness:{LAYOUT_MAJOR}:{{{key}}}:delegation`
/// has expired (`PTTL == -2` or `0`), asserting the key has an expiration (`PTTL != -1`).
#[expect(
    clippy::disallowed_methods,
    reason = "the test checks key PTTL directly against its Valkey container instead of sleeping blindly (ADR 0060)"
)]
async fn wait_for_delegation_expired(
    valkey_url: &str,
    namespace: &str,
    key: &str,
    timeout: Duration,
) {
    let client = redis::Client::open(valkey_url).unwrap();
    let mut connection = client.get_multiplexed_async_connection().await.unwrap();
    let del_key = format!("{namespace}:politeness:{LAYOUT_MAJOR}:{{{key}}}:delegation");
    tokio::time::timeout(timeout, async {
        loop {
            let pttl: i64 = redis::cmd("PTTL")
                .arg(&del_key)
                .query_async(&mut connection)
                .await
                .unwrap();
            assert_ne!(pttl, -1, "delegation key has no expiration");
            if pttl == -2 || pttl == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for delegation key {del_key} to expire"));
}

/// Polls Valkey's `{namespace}:politeness:{LAYOUT_MAJOR}:{{{key}}}:engines`
/// hash (`heartbeat.lua` 8-field CSV: fields 5=granted, 6=acked, 0-indexed)
/// until every listed `(engine_id, share)` has converged to `granted == share`
/// and `acked == share`.
#[expect(
    clippy::disallowed_methods,
    reason = "the test reads the `:engines` hash directly from its Valkey container to synchronize share convergence without blind sleep (ADR 0060)"
)]
async fn wait_for_converged_shares(
    valkey_url: &str,
    namespace: &str,
    key: &str,
    expected: &[(&str, u64)],
    timeout: Duration,
) {
    let client = redis::Client::open(valkey_url).unwrap();
    let mut connection = client.get_multiplexed_async_connection().await.unwrap();
    let engines_key = format!("{namespace}:politeness:{LAYOUT_MAJOR}:{{{key}}}:engines");
    tokio::time::timeout(timeout, async {
        loop {
            let entries: HashMap<String, String> = redis::cmd("HGETALL")
                .arg(&engines_key)
                .query_async(&mut connection)
                .await
                .unwrap();
            let converged = expected.iter().all(|(engine_id, want)| {
                entries.get(*engine_id).is_some_and(|raw| {
                    let parts: Vec<u64> = raw
                        .split(',')
                        .filter_map(|part| part.parse::<u64>().ok())
                        .collect();
                    parts.len() == 8 && parts[5] == *want && parts[6] == *want
                })
            });
            if converged {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!("timed out waiting for {engines_key} shares to converge to {expected:?}")
    });
}

/// Polls Valkey's server `TIME` and `:engines` hash until `engine_id`'s
/// `stale_at` (field 1, 0-indexed) has been reached (`now >= stale_at`).
#[expect(
    clippy::disallowed_methods,
    reason = "the test reads Valkey TIME and `:engines` directly to synchronize stale-engine reservation without blind sleep (ADR 0060)"
)]
async fn wait_for_engine_stale(
    valkey_url: &str,
    namespace: &str,
    key: &str,
    engine_id: &str,
    timeout: Duration,
) {
    let client = redis::Client::open(valkey_url).unwrap();
    let mut connection = client.get_multiplexed_async_connection().await.unwrap();
    let engines_key = format!("{namespace}:politeness:{LAYOUT_MAJOR}:{{{key}}}:engines");
    tokio::time::timeout(timeout, async {
        loop {
            let (secs, micros): (u64, u64) = redis::cmd("TIME")
                .query_async(&mut connection)
                .await
                .unwrap();
            let now_ms = secs * 1_000 + micros / 1_000;
            let raw: Option<String> = redis::cmd("HGET")
                .arg(&engines_key)
                .arg(engine_id)
                .query_async(&mut connection)
                .await
                .unwrap();
            if let Some(raw) = raw {
                let parts: Vec<u64> = raw
                    .split(',')
                    .filter_map(|part| part.parse::<u64>().ok())
                    .collect();
                if parts.len() == 8 && now_ms >= parts[1] {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!("timed out waiting for {engine_id} in {engines_key} to become stale")
    });
}

/// Creates one Toxiproxy listener on `ip` with an ephemeral port, retrying
/// across `free_loopback_port_for_proxy()` TOCTOU races.
fn proxy_on_retrying(
    toxiproxy: &Toxiproxy,
    base_name: &str,
    upstream: SocketAddr,
    ip: IpAddr,
) -> (u16, String) {
    for attempt in 0..8 {
        let port = free_loopback_port_for_proxy();
        let name = if attempt == 0 {
            base_name.to_owned()
        } else {
            format!("{base_name}-{attempt}")
        };
        let listen = SocketAddr::new(ip, port);
        if toxiproxy.proxy_on(&name, upstream, listen).is_ok() {
            return (port, name);
        }
    }
    panic!("failed to bind Toxiproxy proxy `{base_name}` on {ip} after 8 attempts");
}

/// Creates two Toxiproxy listeners sharing one port on distinct loopback IPs,
/// retrying across `free_loopback_port_for_proxy()` TOCTOU races.
fn proxy_pair_on_shared_port(
    toxiproxy: &Toxiproxy,
    upstream: SocketAddr,
    base_a: &str,
    ip_a: IpAddr,
    base_b: &str,
    ip_b: IpAddr,
) -> (u16, String, String) {
    for attempt in 0..8 {
        let port = free_loopback_port_for_proxy();
        let name_a = if attempt == 0 {
            base_a.to_owned()
        } else {
            format!("{base_a}-{attempt}")
        };
        let name_b = if attempt == 0 {
            base_b.to_owned()
        } else {
            format!("{base_b}-{attempt}")
        };
        let addr_a = SocketAddr::new(ip_a, port);
        let addr_b = SocketAddr::new(ip_b, port);
        if toxiproxy.proxy_on(&name_a, upstream, addr_a).is_ok()
            && toxiproxy.proxy_on(&name_b, upstream, addr_b).is_ok()
        {
            return (port, name_a, name_b);
        }
    }
    panic!("failed to bind Toxiproxy pair `{base_a}`/`{base_b}` on a shared port after 8 attempts");
}

/// A store that asks for a password is reached with the password its
/// Secret reference resolves to; without it, or with another, the store
/// refuses the engine, which is told apart from a store out of reach.
///
/// Covers: `setting:politeness.store`
#[test]
fn a_store_asking_for_a_password_is_reached_with_it_only() {
    let env = TestEnv::new();
    let valkey = Valkey::start(&env);
    goodfetch_test_support::real_time_runtime().block_on(async {
        require_password(&valkey, "the-store-password").await;
        let configuration = server(&valkey, "test");

        let without = PolitenessStore::connect(&configuration, None).await;
        let another =
            PolitenessStore::connect(&configuration, Some(&SecretString::from("another"))).await;
        let store = PolitenessStore::connect(
            &configuration,
            Some(&SecretString::from("the-store-password")),
        )
        .await
        .unwrap();
        let lease = store.take("example.com", "a", 1, LONG_LEASE).await.unwrap();

        assert!(
            matches!(without, Err(StoreError::Refused(_))),
            "{without:?}"
        );
        assert!(
            matches!(another, Err(StoreError::Refused(_))),
            "{another:?}"
        );
        assert_eq!(lease, Lease::Granted { in_flight: 1 });
    });
}

/// A `rediss://` store is spoken to in TLS only: the engine's first bytes
/// are a TLS handshake, never a command or its password in clear, and a
/// server that does not answer the handshake leaves the store out of reach.
///
/// Covers: `setting:politeness.store`
#[test]
fn a_tls_store_is_spoken_to_in_tls_only() {
    goodfetch_test_support::real_time_runtime().block_on(async {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let configuration = PolitenessStoreConfiguration::read(&json!({
            "namespace": "test",
            "addressing": { "kind": "server", "url": format!("rediss://127.0.0.1:{port}") },
        }))
        .unwrap();
        let password = SecretString::from("the-store-password");
        let first_bytes = async {
            let (mut socket, _peer) = listener.accept().await.unwrap();
            let mut bytes = [0; 3];
            socket.read_exact(&mut bytes).await.unwrap();
            bytes
        };

        let (connected, bytes) = tokio::join!(
            PolitenessStore::connect(&configuration, Some(&password)),
            first_bytes,
        );

        assert_eq!(bytes[0], 0x16, "a TLS handshake record, read {bytes:?}");
        assert!(
            matches!(connected, Err(StoreError::Unreachable(_))),
            "{connected:?}"
        );
    });
}

/// A key admits Permits up to its cap across every holder, and room given
/// back is room another holder takes.
/// Covers: `story:3-83`
#[test]
fn a_full_key_refuses_a_permit_until_one_is_given_back() {
    let env = TestEnv::new();
    let valkey = Valkey::start(&env);
    goodfetch_test_support::real_time_runtime().block_on(async {
        let store = PolitenessStore::connect(&server(&valkey, "test"), None)
            .await
            .unwrap();

        let first = store.take("example.com", "a", 1, LONG_LEASE).await.unwrap();
        let second = store.take("example.com", "b", 1, LONG_LEASE).await.unwrap();
        store.give_back("example.com", "a").await.unwrap();
        let third = store.take("example.com", "b", 1, LONG_LEASE).await.unwrap();

        assert_eq!(first, Lease::Granted { in_flight: 1 });
        assert_eq!(second, Lease::Full { in_flight: 1 });
        assert_eq!(third, Lease::Granted { in_flight: 1 });
    });
}

/// A lease renewed while its request lasts keeps its room; one left to
/// expire frees it for another holder, and can no longer be renewed.
/// Covers: `story:3-83`
#[test]
fn a_lease_holds_while_renewed_and_frees_its_room_when_it_expires() {
    let env = TestEnv::new();
    let valkey = Valkey::start(&env);
    goodfetch_test_support::real_time_runtime().block_on(async {
        let store = PolitenessStore::connect(&server(&valkey, "test"), None)
            .await
            .unwrap();
        let lease = Duration::from_millis(1_000);

        store.take("example.com", "a", 1, lease).await.unwrap();
        let mut renewed = Vec::new();
        for _ in 0..3 {
            tokio::time::sleep(Duration::from_millis(400)).await;
            renewed.push(store.renew("example.com", "a", lease).await.unwrap());
        }
        let while_renewed = store.take("example.com", "b", 1, lease).await.unwrap();
        let once_expired = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let taken = store.take("example.com", "b", 1, lease).await.unwrap();
                if matches!(taken, Lease::Granted { .. }) {
                    return taken;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("lease expired and freed room within 5s");
        let renewed_late = store.renew("example.com", "a", lease).await.unwrap();

        assert_eq!(renewed, [true, true, true]);
        assert_eq!(while_renewed, Lease::Full { in_flight: 1 });
        assert_eq!(once_expired, Lease::Granted { in_flight: 1 });
        assert!(!renewed_late);
    });
}

/// GCRA spaces a key's starts by its interval, every engine's together, and
/// tells a refused start how long to sleep; a burst admits that many more
/// at once.
/// Covers: `story:3-83`
#[test]
fn a_paced_key_admits_one_start_per_interval_and_names_the_wait() {
    let env = TestEnv::new();
    let valkey = Valkey::start(&env);
    goodfetch_test_support::real_time_runtime().block_on(async {
        let store = PolitenessStore::connect(&server(&valkey, "test"), None)
            .await
            .unwrap();
        let interval = Duration::from_millis(1_500);

        let first = store.pace("example.com", interval, 0).await.unwrap();
        let second = store.pace("example.com", interval, 0).await.unwrap();
        let Pace::Wait(wait) = second else {
            panic!("a second start within the interval waits, got {second:?}");
        };
        tokio::time::sleep(wait + Duration::from_millis(25)).await;
        let after_the_wait = store.pace("example.com", interval, 0).await.unwrap();
        let burst = [
            store.pace("example.org", interval, 1).await.unwrap(),
            store.pace("example.org", interval, 1).await.unwrap(),
            store.pace("example.org", interval, 1).await.unwrap(),
        ];

        assert_eq!(first, Pace::Now);
        assert!(
            wait > Duration::from_millis(300) && wait <= interval,
            "the wait is what is left of the interval, got {wait:?}"
        );
        assert_eq!(after_the_wait, Pace::Now);
        assert!(matches!(burst, [Pace::Now, Pace::Now, Pace::Wait(_)]));
    });
}

/// A Permit given back wakes whoever listens on its key, and only its key.
/// Covers: `story:3-83`
#[test]
fn a_permit_given_back_wakes_the_keys_waiters() {
    let env = TestEnv::new();
    let valkey = Valkey::start(&env);
    goodfetch_test_support::real_time_runtime().block_on(async {
        let store = PolitenessStore::connect(&server(&valkey, "test"), None)
            .await
            .unwrap();
        let mut wakes = store.wakes("example.com").await.unwrap();
        let mut other_wakes = store.wakes("example.org").await.unwrap();

        store.take("example.com", "a", 1, LONG_LEASE).await.unwrap();
        store.give_back("example.com", "a").await.unwrap();
        let woken = tokio::time::timeout(Duration::from_secs(5), wakes.next()).await;
        let other_woken =
            tokio::time::timeout(Duration::from_millis(200), other_wakes.next()).await;

        assert_eq!(woken.ok(), Some(Some(())));
        assert!(other_woken.is_err(), "another key's waiters sleep on");
    });
}

/// Two namespaces on one server share nothing.
/// Covers: `story:3-83`
#[test]
fn a_namespace_shares_nothing_with_another() {
    let env = TestEnv::new();
    let valkey = Valkey::start(&env);
    goodfetch_test_support::real_time_runtime().block_on(async {
        let first = PolitenessStore::connect(&server(&valkey, "first"), None)
            .await
            .unwrap();
        let second = PolitenessStore::connect(&server(&valkey, "second"), None)
            .await
            .unwrap();

        first.take("example.com", "a", 1, LONG_LEASE).await.unwrap();
        let elsewhere = second
            .take("example.com", "b", 1, LONG_LEASE)
            .await
            .unwrap();

        assert_eq!(elsewhere, Lease::Granted { in_flight: 1 });
    });
}

/// Permits send no script: each script is loaded once, when the store
/// connects, and every call after is an `EVALSHA` (ADR 0140's
/// `E6.script_sends`).
/// Covers: `story:3-83`
#[test]
fn permits_call_scripts_loaded_once_by_their_digest() {
    let env = TestEnv::new();
    let valkey = Valkey::start(&env);
    let loaded = goodfetch_test_support::real_time_runtime().block_on(async {
        let store = PolitenessStore::connect(&server(&valkey, "test"), None)
            .await
            .unwrap();
        let loaded = calls(&valkey, "script");
        for holder in ["a", "b", "c"] {
            store
                .take("example.com", holder, 8, LONG_LEASE)
                .await
                .unwrap();
            store
                .pace("example.com", Duration::from_millis(1), 8)
                .await
                .unwrap();
            store
                .renew("example.com", holder, LONG_LEASE)
                .await
                .unwrap();
            store.give_back("example.com", holder).await.unwrap();
        }
        loaded
    });

    assert_eq!(calls(&valkey, "script"), loaded);
    assert_eq!(calls(&valkey, "eval"), 0);
    assert_eq!(calls(&valkey, "evalsha"), 12);
}

/// How many times the server ran `command`, from its `INFO commandstats`.
fn calls(valkey: &Valkey, command: &str) -> u64 {
    let stats = valkey.info("commandstats");
    let prefix = format!("cmdstat_{command}:calls=");
    stats
        .lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .map_or(0, |rest| rest.split(',').next().unwrap().parse().unwrap())
}

/// Delegating cap rule with shared learned ceiling state, modeling both
/// domain and cloud-browser provider limits (stories 3-66 and 3-83).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct SharedCeiling {
    ceiling: Option<u64>,
}

#[derive(Default)]
struct CeilingMap(HashMap<String, SharedCeiling>);

impl KeyState for SharedCeiling {
    type Key = str;
    type Reads = ();
    type Writes = ();

    const DELEGATES: bool = true;
    const STORE_PART: Option<&'static str> = Some("test_ceiling");

    fn load(_: &Connection, _: &str, (): ()) -> rusqlite::Result<Self> {
        Ok(Self::default())
    }

    fn save(&self, _: &Connection, _: &str, (): &()) -> rusqlite::Result<()> {
        Ok(())
    }

    fn load_from(tables: &MemoryTables, key: &str, (): ()) -> Self {
        tables
            .get::<CeilingMap>()
            .and_then(|map| map.0.get(key).copied())
            .unwrap_or_default()
    }

    fn save_to(&self, tables: &mut MemoryTables, key: &str, (): &()) {
        tables
            .get_mut::<CeilingMap>()
            .0
            .insert(key.to_owned(), *self);
    }

    fn forget(tables: &mut MemoryTables, key: &str) {
        tables.get_mut::<CeilingMap>().0.remove(key);
    }

    fn store_key(key: &str) -> Option<&str> {
        Some(key)
    }

    fn encode_store(&self) -> Option<Vec<u8>> {
        serde_json::to_vec(self).ok()
    }

    fn load_store(bytes: Option<&[u8]>, (): ()) -> Option<Self> {
        Some(
            bytes
                .and_then(|bytes| serde_json::from_slice(bytes).ok())
                .unwrap_or_default(),
        )
    }

    fn encode_store_from(tables: &MemoryTables, key: &str) -> Option<Vec<u8>> {
        tables
            .get::<CeilingMap>()
            .and_then(|map| map.0.get(key))
            .and_then(|state| serde_json::to_vec(state).ok())
    }

    fn decode_store_into(tables: &mut MemoryTables, key: &str, bytes: &[u8]) {
        if let Ok(state) = serde_json::from_slice::<Self>(bytes) {
            tables
                .get_mut::<CeilingMap>()
                .0
                .insert(key.to_owned(), state);
        }
    }
}

struct CeilingRule {
    cap: u64,
    rate: Option<(Duration, u32)>,
}

impl PermitRule for CeilingRule {
    type State = SharedCeiling;

    fn concurrency(&self) -> Option<u64> {
        Some(self.cap)
    }

    fn effective_cap(&self, state: &SharedCeiling) -> Option<u64> {
        Some(state.ceiling.map_or(self.cap, |c| self.cap.min(c)))
    }

    fn store_pace(&self) -> Option<(Duration, u32)> {
        self.rate
    }

    fn reads(&self, _: Step) {}

    fn admit(&self, state: &SharedCeiling, in_flight: u64, _: SystemTime) -> Verdict {
        let cap = state.ceiling.map_or(self.cap, |c| self.cap.min(c));
        if in_flight < cap {
            Verdict::Go
        } else {
            Verdict::Busy
        }
    }

    fn started(&self, _: &mut SharedCeiling, _: SystemTime) {}

    fn ended(
        &self,
        state: &mut SharedCeiling,
        in_flight: u64,
        ending: Ending,
        _: SystemTime,
    ) -> (Option<SystemTime>, ()) {
        if matches!(ending, Ending::TooManyRequests(_)) {
            let tried = in_flight.saturating_add(1);
            let base = state.ceiling.map_or(tried, |c| c.min(tried));
            state.ceiling = Some((base / 2).max(1));
        }
        (None, ())
    }
}

fn ceiling_rule(cap: u64) -> SharedRule {
    SharedRule::new(CeilingRule { cap, rate: None })
}

fn test_holder(env: &TestEnv, run_id: &str, delegates: bool) -> Holder {
    Holder {
        run_id: run_id.to_owned(),
        epoch: 1,
        run_folder: env.folder().join(run_id),
        delegates,
    }
}

fn layer_values(layer: SettingsLayer, value: Value) -> Values {
    let Value::Object(map) = value else {
        panic!("settings layer must be a JSON object");
    };
    Values::read(layer, &map, Product::Collie).unwrap()
}

/// With a store configured, a `shared` key one engine uses is served from
/// that engine's Delegation in memory: 0 store round trips per attempt
/// (`E6.transactions = 0`), 0 script sends (`E6.script_sends = 0`), and
/// 0 opens (`E6.opens = 0`).
///
/// Covers: `story:3-83`, `format:politeness-store`
#[test]
fn delegated_key_is_served_from_memory_with_zero_store_round_trips() {
    let env = TestEnv::new();
    let valkey = Valkey::start(&env);
    goodfetch_test_support::real_time_runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let work = CountedWork::default();
        let options = PolitenessOptions {
            work: work.clone(),
            ..PolitenessOptions::default()
        };
        let store = PolitenessStore::connect(&server(&valkey, "deleg"), None)
            .await
            .unwrap();
        let politeness = Politeness::open_store(
            store,
            &options,
            "engine-a".to_owned(),
            Clock::system(),
            &owner,
        )
        .await
        .unwrap();
        let holder = test_holder(&env, "run-1", true);
        let rule = ceiling_rule(4);
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);

        let evalsha_before = calls(&valkey, "evalsha");
        let scripts_before = calls(&valkey, "script");
        for _ in 0..10 {
            let Taken::Granted(permit) = politeness
                .take("example.com", &holder, rule.clone(), now)
                .await
                .unwrap()
            else {
                panic!("delegated take should grant");
            };
            politeness
                .give_back(permit, rule.clone(), Ending::Done, now)
                .await
                .unwrap();
        }
        let evalsha_after = calls(&valkey, "evalsha");

        // Only 1 EVALSHA for taking the Delegation itself; all 10 Permits
        // (take + give_back) cost 0 store round trips.
        assert_eq!(evalsha_after - evalsha_before, 1);
        assert_eq!(calls(&valkey, "script"), scripts_before);
        assert_eq!(calls(&valkey, "eval"), 0);
        assert_eq!(work.read(Row::PolitenessTransactions), 0);
        assert_eq!(work.read(Row::PolitenessDelegations), 1);
        assert_eq!(work.read(Row::PolitenessOpens), 0);
        assert_eq!(work.read(Row::PolitenessScriptSends), 0);

        owner.cancel();
        owner.wait().await;
    });
}

async fn open_store_pair(
    valkey: &Valkey,
    namespace: &str,
    work_a: &CountedWork,
    work_b: &CountedWork,
    owner: &TaskOwner,
) -> (Politeness, Politeness) {
    let store_a = PolitenessStore::connect(&server(valkey, namespace), None)
        .await
        .unwrap();
    let store_b = PolitenessStore::connect(&server(valkey, namespace), None)
        .await
        .unwrap();
    let a = Politeness::open_store(
        store_a,
        &PolitenessOptions {
            work: work_a.clone(),
            ..PolitenessOptions::default()
        },
        "engine-a".to_owned(),
        Clock::system(),
        owner,
    )
    .await
    .unwrap();
    let b = Politeness::open_store(
        store_b,
        &PolitenessOptions {
            work: work_b.clone(),
            ..PolitenessOptions::default()
        },
        "engine-b".to_owned(),
        Clock::system(),
        owner,
    )
    .await
    .unwrap();
    (a, b)
}

/// When a second engine needs a key another engine holds a Delegation for,
/// the store recalls the Delegation through the pub/sub wakes channel;
/// both engines then share Permits through the store within the cap and
/// within 3 store round trips per attempt, and return to Delegation once
/// one engine uses the key alone.
///
/// Covers: `story:3-83`
#[test]
fn second_engine_recalls_delegation_through_pubsub_and_shares_permits() {
    let env = TestEnv::new();
    let valkey = Valkey::start(&env);
    goodfetch_test_support::real_time_runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let work_a = CountedWork::default();
        let work_b = CountedWork::default();
        let (a, b) = open_store_pair(&valkey, "recall", &work_a, &work_b, &owner).await;
        let holder_a = test_holder(&env, "run-a", true);
        let holder_b = test_holder(&env, "run-b", true);
        let rule = ceiling_rule(1);
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);

        let Taken::Granted(permit_a) = a
            .take("example.com", &holder_a, rule.clone(), now)
            .await
            .unwrap()
        else {
            panic!("engine A should take delegated permit");
        };
        assert_eq!(work_a.read(Row::PolitenessTransactions), 0);

        let mut wakes_b = b.wakes();
        assert_eq!(
            b.take("example.com", &holder_b, rule.clone(), now)
                .await
                .unwrap(),
            Taken::Wait(None)
        );
        let woken = tokio::time::timeout(Duration::from_secs(5), wakes_b.recv())
            .await
            .expect("recall wake arrives")
            .unwrap();
        assert_eq!(woken.key, "example.com");
        assert_eq!(
            b.take("example.com", &holder_b, rule.clone(), now)
                .await
                .unwrap(),
            Taken::Wait(None)
        );

        a.give_back(permit_a, rule.clone(), Ending::Done, now)
            .await
            .unwrap();
        a.stop_waiting(&holder_a, now).await.unwrap();
        let woken_after_return = tokio::time::timeout(Duration::from_secs(5), wakes_b.recv())
            .await
            .expect("return wake arrives")
            .unwrap();
        assert_eq!(woken_after_return.key, "example.com");

        let tx_before = work_b.read(Row::PolitenessTransactions);
        let Taken::Granted(permit_b) = b
            .take("example.com", &holder_b, rule.clone(), now)
            .await
            .unwrap()
        else {
            panic!("engine B should take permit after A returned it");
        };
        b.give_back(permit_b, rule.clone(), Ending::Done, now)
            .await
            .unwrap();
        let tx_for_shared_attempt = work_b.read(Row::PolitenessTransactions) - tx_before;
        assert!(
            tx_for_shared_attempt <= 3,
            "shared attempt must stay within E6.shared_transactions cap of 3, got {tx_for_shared_attempt}"
        );

        let delegs_before = work_b.read(Row::PolitenessDelegations);
        let Taken::Granted(permit_b2) = b
            .take("example.com", &holder_b, rule.clone(), now)
            .await
            .unwrap()
        else {
            panic!("engine B should re-acquire Delegation when alone");
        };
        b.give_back(permit_b2, rule.clone(), Ending::Done, now)
            .await
            .unwrap();
        assert_eq!(work_b.read(Row::PolitenessDelegations), delegs_before + 1);

        owner.cancel();
        owner.wait().await;
    });
}

/// With `politeness.delegation: false`, every Permit goes straight to the
/// store and no Delegation is acquired.
///
/// Covers: `story:3-83`
#[test]
fn politeness_delegation_false_keeps_per_permit_store_calls() {
    let env = TestEnv::new();
    let valkey = Valkey::start(&env);
    goodfetch_test_support::real_time_runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let work = CountedWork::default();
        let store = PolitenessStore::connect(&server(&valkey, "nodeleg"), None)
            .await
            .unwrap();
        let politeness = Politeness::open_store(
            store,
            &PolitenessOptions {
                work: work.clone(),
                ..PolitenessOptions::default()
            },
            "engine-a".to_owned(),
            Clock::system(),
            &owner,
        )
        .await
        .unwrap();
        let holder = test_holder(&env, "run-1", false);
        let rule = ceiling_rule(2);
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);

        let Taken::Granted(permit) = politeness
            .take("example.com", &holder, rule.clone(), now)
            .await
            .unwrap()
        else {
            panic!("undelegated take should grant");
        };
        politeness
            .give_back(permit, rule.clone(), Ending::Done, now)
            .await
            .unwrap();

        assert_eq!(work.read(Row::PolitenessDelegations), 0);
        assert!(work.read(Row::PolitenessTransactions) >= 2);
        assert!(work.read(Row::PolitenessTransactions) <= 3);

        owner.cancel();
        owner.wait().await;
    });
}

/// A Delegation in the store expires unless the engine's heartbeat renews
/// it: a live engine keeps renewing its Delegation past the TTL, while an
/// engine that stops heartbeating loses it so another engine can take over.
///
/// Covers: `story:3-83`
#[test]
fn delegation_expires_without_heartbeat_and_another_engine_takes_over() {
    let env = TestEnv::new();
    let valkey = Valkey::start(&env);
    goodfetch_test_support::real_time_runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let dead_ttl = Duration::from_millis(600);
        let live_ttl = Duration::from_millis(1_200);
        let options = PolitenessOptions {
            store_delegation_ttl: live_ttl,
            store_permit_lease: Duration::from_secs(5),
            ..PolitenessOptions::default()
        };
        let store_a = PolitenessStore::connect(&server(&valkey, "expiry"), None)
            .await
            .unwrap();
        let store_b = PolitenessStore::connect(&server(&valkey, "expiry"), None)
            .await
            .unwrap();

        let acquired = store_a
            .delegate("example.com", "dead-engine", dead_ttl)
            .await
            .unwrap();
        assert!(matches!(
            acquired,
            goodfetch_engine::politeness::store::DelegationAcquire::Granted { .. }
        ));

        let blocked = store_b
            .delegate("example.com", "engine-b", dead_ttl)
            .await
            .unwrap();
        assert!(matches!(
            blocked,
            goodfetch_engine::politeness::store::DelegationAcquire::HeldByOther { .. }
        ));

        wait_for_delegation_expired(
            &valkey.url(),
            "expiry",
            "example.com",
            Duration::from_secs(5),
        )
        .await;
        let b = Politeness::open_store(
            store_b.clone(),
            &options,
            "engine-b".to_owned(),
            Clock::system(),
            &owner,
        )
        .await
        .unwrap();
        let holder_b = test_holder(&env, "run-b", true);
        let rule = ceiling_rule(2);
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let Taken::Granted(permit) = b
            .take("example.com", &holder_b, rule.clone(), now)
            .await
            .unwrap()
        else {
            panic!("engine B should take over after expiry");
        };

        tokio::time::sleep(Duration::from_millis(1_500)).await;
        let still_held = store_a
            .delegate("example.com", "other-engine", live_ttl)
            .await
            .unwrap();
        assert!(
            matches!(
                still_held,
                goodfetch_engine::politeness::store::DelegationAcquire::HeldByOther { ref holder }
                    if holder == "engine-b"
            ),
            "expected heartbeat to keep engine-b's Delegation live, got {still_held:?}"
        );

        b.give_back(permit, rule, Ending::Done, now).await.unwrap();
        owner.cancel();
        owner.wait().await;
    });
}

fn shared_politeness_for(
    env: &TestEnv,
    file_name: &str,
    engine: &'static str,
    secrets: Secrets,
    owner: &TaskOwner,
) -> Arc<SharedPoliteness> {
    Arc::new(SharedPoliteness::new(SharedPolitenessParts {
        path: env.home().join(file_name),
        options: PolitenessOptions::default(),
        tables: Vec::new(),
        holder_gone: |_, _| false,
        engine: engine.to_owned(),
        clock: Clock::system(),
        secrets,
        owner: owner.part(engine),
    }))
}

fn run_politeness_for(env: &TestEnv, shared: Arc<SharedPoliteness>, id: &str) -> RunPoliteness {
    RunPoliteness::new(RunPolitenessParts {
        shared,
        run_id: id.to_owned(),
        epoch: 1,
        folder: env.folder().join(id),
        admits: false,
        on_storage_failures: Box::new(|_, _| {}),
        on_store_degraded: None,
        owner: goodfetch_engine::sync::StateOwner::new(|| {}),
    })
}

fn precedence_settings(url: &str, sharing: Option<&str>) -> goodfetch_engine::settings::Resolved {
    let user_configuration = layer_values(
        SettingsLayer::UserConfiguration,
        json!({
            "politeness": {
                "store": {
                    "namespace": "precedence",
                    "addressing": { "kind": "server", "url": url },
                    "password": "env:TEST_VALKEY_PW",
                },
                "delegation": false,
            }
        }),
    );
    let run = sharing.map_or_else(Values::default, |sharing| {
        layer_values(
            SettingsLayer::Run,
            json!({ "politeness": { "sharing": sharing } }),
        )
    });
    resolve(
        &Layers {
            user_configuration,
            run,
            ..Layers::default()
        },
        Product::Collie,
        Product::Collie,
    )
    .unwrap()
}

fn secrets_with_env(env: &TestEnv, owner: &Arc<TaskOwner>, name: &str, value: &str) -> Secrets {
    let mut variables = BTreeMap::new();
    variables.insert(OsString::from(name), OsString::from(value));
    let home = Home::new(env.home().to_path_buf());
    let audit = Arc::new(AuditLog::of(&home, None, Arc::clone(owner)));
    Secrets::new(
        Carried {
            environment: variables,
            keychain: Keychain::absent(),
            home,
            entropy: Entropy::from_os().unwrap(),
        },
        audit,
        Arc::clone(owner),
        Clock::system(),
    )
}

/// With `politeness.store` configured (including a password resolved from a
/// Secret reference), `politeness.sharing: shared` uses the store,
/// `per_daemon` uses the per-user file, and `run` stays in memory.
///
/// Covers: `story:3-83`, `setting:politeness.store`
#[test]
fn store_precedence_routes_shared_to_store_per_daemon_to_file_and_run_to_memory() {
    let env = TestEnv::new();
    let valkey = Valkey::start(&env);
    goodfetch_test_support::real_time_runtime().block_on(async {
        require_password(&valkey, "secret-store-pw").await;
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let secrets = secrets_with_env(&env, &owner, "TEST_VALKEY_PW", "secret-store-pw");
        let shared_a = shared_politeness_for(
            &env,
            "politeness-a.sqlite",
            "eng-a",
            secrets.clone(),
            &owner,
        );
        let shared_b = shared_politeness_for(&env, "politeness-b.sqlite", "eng-b", secrets, &owner);
        let shared_settings = precedence_settings(&valkey.url(), None);
        let per_daemon_settings = precedence_settings(&valkey.url(), Some("per_daemon"));
        let run_settings = precedence_settings(&valkey.url(), Some("run"));

        let (pol_a, holder_a) = run_politeness_for(&env, Arc::clone(&shared_a), "r-a")
            .open(&shared_settings)
            .await
            .unwrap();
        let (pol_b, holder_b) = run_politeness_for(&env, Arc::clone(&shared_b), "r-b")
            .open(&shared_settings)
            .await
            .unwrap();
        let rule = ceiling_rule(1);
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let Taken::Granted(permit_a) = pol_a
            .take("shared.example", &holder_a, rule.clone(), now)
            .await
            .unwrap()
        else {
            panic!("engine A should take shared permit");
        };
        assert_eq!(
            pol_b
                .take("shared.example", &holder_b, rule.clone(), now)
                .await
                .unwrap(),
            Taken::Wait(None)
        );
        assert!(!env.home().join("politeness-a.sqlite").exists());
        assert!(!env.home().join("politeness-b.sqlite").exists());

        let (pol_pd, holder_pd) = run_politeness_for(&env, Arc::clone(&shared_b), "r-pd")
            .open(&per_daemon_settings)
            .await
            .unwrap();
        let Taken::Granted(permit_pd) = pol_pd
            .take("shared.example", &holder_pd, rule.clone(), now)
            .await
            .unwrap()
        else {
            panic!("per_daemon should ignore the store and use its own file");
        };
        assert!(env.home().join("politeness-b.sqlite").exists());

        let (pol_run, holder_run) = run_politeness_for(&env, shared_a, "r-run")
            .open(&run_settings)
            .await
            .unwrap();
        assert!(pol_run.held_in_memory());
        let Taken::Granted(permit_run) = pol_run
            .take("shared.example", &holder_run, rule.clone(), now)
            .await
            .unwrap()
        else {
            panic!("run sharing should be isolated in memory");
        };
        assert!(!env.home().join("politeness-a.sqlite").exists());

        pol_a
            .give_back(permit_a, rule.clone(), Ending::Done, now)
            .await
            .unwrap();
        pol_pd
            .give_back(permit_pd, rule.clone(), Ending::Done, now)
            .await
            .unwrap();
        pol_run
            .give_back(permit_run, rule, Ending::Done, now)
            .await
            .unwrap();
        drop((pol_a, pol_b, pol_pd, pol_run, shared_b));
        owner.cancel();
        owner.wait().await;
    });
}

/// Another namespace opening on the same engine cannot reset the number
/// of Permits in flight under a key's Delegation.
///
/// Covers: `story:3-83`, `setting:politeness.delegation`
#[test]
fn opening_another_store_preserves_the_delegated_permit_limit() {
    let env = TestEnv::new();
    let valkey = Valkey::start(&env);
    goodfetch_test_support::real_time_runtime().block_on(async {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let secrets = secrets_with_env(&env, &owner, "UNUSED_STORE_PW", "unused");
        let shared = shared_politeness_for(&env, "politeness.sqlite", "engine", secrets, &owner);
        let settings = |namespace: &str| {
            let layers = Layers {
                user_configuration: layer_values(
                    SettingsLayer::UserConfiguration,
                    json!({ "politeness": { "store": server(&valkey, namespace) } }),
                ),
                ..Layers::default()
            };
            resolve(&layers, Product::Collie, Product::Collie).unwrap()
        };
        let current = settings("current");
        let first = run_politeness_for(&env, Arc::clone(&shared), "first");
        let other = run_politeness_for(&env, Arc::clone(&shared), "other");
        let second = run_politeness_for(&env, shared, "second");
        let (store, holder) = first.open(&current).await.unwrap();
        assert!(holder.delegates);
        let rule = ceiling_rule(1);
        let now = env.start_time();
        let Taken::Granted(permit) = store
            .take("shared.example", &holder, rule.clone(), now)
            .await
            .unwrap()
        else {
            panic!("the first Run gets the only Permit");
        };

        other.open(&settings("other")).await.unwrap();
        let (reopened, next) = second.open(&current).await.unwrap();
        assert!(next.delegates);
        let attempt = reopened
            .take("shared.example", &next, rule.clone(), now)
            .await
            .unwrap();
        store
            .give_back(permit, rule, Ending::Done, now)
            .await
            .unwrap();
        owner.stop().await;
        assert_eq!(attempt, Taken::Wait(None));
    });
}

/// A cloud-browser provider's learned ceiling after a vendor refusal (429)
/// is written to the Politeness store and respected account-wide by another
/// engine on another machine.
///
/// Covers: `story:3-66`, `story:3-83`
#[test]
fn provider_ceiling_learned_from_refusal_is_shared_across_engines_through_the_store() {
    let env = TestEnv::new();
    let valkey = Valkey::start(&env);
    goodfetch_test_support::real_time_runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let store_a = PolitenessStore::connect(&server(&valkey, "provider"), None)
            .await
            .unwrap();
        let store_b = PolitenessStore::connect(&server(&valkey, "provider"), None)
            .await
            .unwrap();
        let a = Politeness::open_store(
            store_a,
            &PolitenessOptions::default(),
            "engine-a".to_owned(),
            Clock::system(),
            &owner,
        )
        .await
        .unwrap();
        let b = Politeness::open_store(
            store_b,
            &PolitenessOptions::default(),
            "engine-b".to_owned(),
            Clock::system(),
            &owner,
        )
        .await
        .unwrap();
        let holder_a = test_holder(&env, "run-a", false);
        let holder_b = test_holder(&env, "run-b", false);
        let rule = ceiling_rule(4);
        let provider_key = "provider cloud-vendor acct-1";
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);

        let Taken::Granted(p1) = a
            .take(provider_key, &holder_a, rule.clone(), now)
            .await
            .unwrap()
        else {
            panic!("p1 granted");
        };
        let Taken::Granted(p2) = a
            .take(provider_key, &holder_a, rule.clone(), now)
            .await
            .unwrap()
        else {
            panic!("p2 granted");
        };
        a.give_back(p2, rule.clone(), Ending::TooManyRequests(None), now)
            .await
            .unwrap();

        let b_wait = b
            .take(provider_key, &holder_b, rule.clone(), now)
            .await
            .unwrap();
        assert_eq!(b_wait, Taken::Wait(None));

        a.give_back(p1, rule.clone(), Ending::Done, now)
            .await
            .unwrap();
        let Taken::Granted(pb1) = b
            .take(provider_key, &holder_b, rule.clone(), now)
            .await
            .unwrap()
        else {
            panic!("pb1 granted");
        };
        let pb2 = b
            .take(provider_key, &holder_b, rule.clone(), now)
            .await
            .unwrap();
        assert_eq!(pb2, Taken::Wait(None));

        b.give_back(pb1, rule, Ending::Done, now).await.unwrap();
        owner.cancel();
        owner.wait().await;
    });
}

/// Against a real 3-primary Valkey Cluster container on Linux, every
/// Politeness key carries one `{<key>}` hash tag so scripts run on one
/// Cluster slot across keys hashing to different slots, with leases, GCRA
/// pacing and Delegations.
///
/// Covers: `story:3-83`
#[cfg(target_os = "linux")]
#[test]
fn cluster_store_shares_permits_rates_and_delegations_across_slots() {
    let env = TestEnv::new();
    let cluster = ValkeyCluster::start(&env);
    goodfetch_test_support::real_time_runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let config = PolitenessStoreConfiguration::read(&json!({
            "namespace": "cluster-test",
            "addressing": { "kind": "cluster", "nodes": cluster.urls() },
        }))
        .unwrap();
        let store_a = PolitenessStore::connect(&config, None).await.unwrap();
        let store_b = PolitenessStore::connect(&config, None).await.unwrap();

        for key in [
            "alpha.example",
            "beta.example",
            "gamma.example",
            "delta.example",
        ] {
            let g1 = store_a.take(key, "h1", 1, LONG_LEASE).await.unwrap();
            let g2 = store_b.take(key, "h2", 1, LONG_LEASE).await.unwrap();
            assert_eq!(g1, Lease::Granted { in_flight: 1 });
            assert_eq!(g2, Lease::Full { in_flight: 1 });
            store_a.give_back(key, "h1").await.unwrap();
            let p1 = store_a
                .pace(key, Duration::from_millis(200), 0)
                .await
                .unwrap();
            let p2 = store_b
                .pace(key, Duration::from_millis(200), 0)
                .await
                .unwrap();
            assert_eq!(p1, Pace::Now);
            assert!(matches!(p2, Pace::Wait(_)));
        }

        let a = Politeness::open_store(
            store_a,
            &PolitenessOptions::default(),
            "cluster-a".to_owned(),
            Clock::system(),
            &owner,
        )
        .await
        .unwrap();
        let b = Politeness::open_store(
            store_b,
            &PolitenessOptions::default(),
            "cluster-b".to_owned(),
            Clock::system(),
            &owner,
        )
        .await
        .unwrap();
        let holder_a = test_holder(&env, "cr-a", true);
        let holder_b = test_holder(&env, "cr-b", true);
        let rule = ceiling_rule(1);
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);

        let Taken::Granted(pa) = a
            .take("cluster-site.example", &holder_a, rule.clone(), now)
            .await
            .unwrap()
        else {
            panic!("cluster delegated take granted");
        };
        let mut wakes_b = b.wakes();
        assert_eq!(
            b.take("cluster-site.example", &holder_b, rule.clone(), now)
                .await
                .unwrap(),
            Taken::Wait(None)
        );
        let woken = tokio::time::timeout(Duration::from_secs(5), wakes_b.recv())
            .await
            .expect("cluster recall wake arrives")
            .unwrap();
        assert_eq!(woken.key, "cluster-site.example");

        a.give_back(pa, rule.clone(), Ending::Done, now)
            .await
            .unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), wakes_b.recv()).await;
        let Taken::Granted(pb) = b
            .take("cluster-site.example", &holder_b, rule.clone(), now)
            .await
            .unwrap()
        else {
            panic!("cluster shared take granted after give_back");
        };
        b.give_back(pb, rule, Ending::Done, now).await.unwrap();

        owner.cancel();
        owner.wait().await;
    });
}

fn test_metering() -> (Metrics, prometheus::Registry, SdkMeterProvider) {
    let registry = prometheus::Registry::new();
    let exporter = opentelemetry_prometheus::exporter()
        .with_registry(registry.clone())
        .without_target_info()
        .scope_info_enabled(false)
        .build()
        .unwrap();
    let provider = SdkMeterProvider::builder().with_reader(exporter).build();
    let metrics = Metrics::new(&provider.meter(METER));
    (metrics, registry, provider)
}

fn render_prometheus(registry: &prometheus::Registry) -> String {
    let mut bytes = Vec::new();
    prometheus::TextEncoder::new()
        .encode(&registry.gather(), &mut bytes)
        .unwrap();
    String::from_utf8(bytes).unwrap()
}

fn store_degraded_gauge(registry: &prometheus::Registry) -> Option<f64> {
    render_prometheus(registry).lines().find_map(|line| {
        line.strip_prefix("goodfetch_politeness_store_degraded ")
            .and_then(|value| value.trim().parse::<f64>().ok())
    })
}

#[expect(
    clippy::disallowed_types,
    reason = "integration test reserves one free loopback port so two Toxiproxy proxies share a port on distinct loopback addresses (ADR 0060)"
)]
fn free_loopback_port_for_proxy() -> u16 {
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.local_addr().unwrap().port()
}

/// Granted degraded shares are computed solely by the Valkey Lua script
/// (`heartbeat.lua`), never a Rust copy (ADR 0053): property-tested against a
/// real Valkey container over random engine counts, caps, heartbeats, shrinks,
/// leaves, and stale-engine reservations.
#[derive(Clone, Debug)]
enum ShareOp {
    Heartbeat {
        engine: usize,
        timeout_ms: u64,
        cap: u64,
    },
    Leave {
        engine: usize,
    },
}

struct ObservedShare {
    cap: u64,
    timeout_ms: u64,
    granted: u64,
    counted_reserved: u64,
}

async fn run_granted_shares_prop_case(
    store: &PolitenessStore,
    key: &str,
    engine_count: usize,
    base_cap: u64,
    ops: Vec<ShareOp>,
) {
    let mut active: BTreeMap<usize, ObservedShare> = BTreeMap::new();
    let mut high_water_cap: u64 = 0;
    for op in ops {
        match op {
            ShareOp::Heartbeat {
                engine,
                timeout_ms,
                cap,
            } => {
                let idx = engine % engine_count;
                let eng_id = format!("e-{idx}");
                let reported_cap = cap.max(base_cap);
                let acked_share = active.get(&idx).map_or(0, |o| o.granted);
                let ack = store
                    .heartbeat(&HeartbeatParams {
                        key,
                        engine_id: &eng_id,
                        heartbeat_ttl: Duration::from_secs(30),
                        degraded_max: Duration::from_secs(60),
                        timeout: Duration::from_millis(timeout_ms),
                        cap: Some(reported_cap),
                        acked_share,
                        permit_lease: Duration::from_secs(30),
                        in_flight_tokens: &[],
                    })
                    .await
                    .unwrap();

                let other_reserved: u64 = active
                    .iter()
                    .filter(|(k, _)| **k != idx)
                    .map(|(_, o)| o.counted_reserved)
                    .sum();
                let expected_max_cap = active
                    .iter()
                    .filter(|(k, _)| **k != idx)
                    .map(|(_, o)| o.cap)
                    .fold(reported_cap, u64::max);
                let expected_max_timeout = active
                    .iter()
                    .filter(|(k, _)| **k != idx)
                    .map(|(_, o)| o.timeout_ms)
                    .fold(timeout_ms, u64::max);
                let expected_live =
                    u64::try_from(active.keys().filter(|k| **k != idx).count() + 1).unwrap();

                assert_eq!(ack.max_cap, expected_max_cap);
                assert_eq!(ack.max_timeout_ms, expected_max_timeout);
                assert_eq!(ack.live_engines, expected_live);
                assert!(ack.granted_share >= 1, "share must be >= 1, got {ack:?}");
                if ack.granted_share > 1 {
                    assert!(
                        ack.granted_share + other_reserved <= ack.max_cap,
                        "non-minimum share {} + other {} exceeded cap {}",
                        ack.granted_share,
                        other_reserved,
                        ack.max_cap
                    );
                    assert!(
                        ack.granted_share <= ack.max_cap / ack.live_engines,
                        "share {} exceeded cap {} / live {}",
                        ack.granted_share,
                        ack.max_cap,
                        ack.live_engines
                    );
                }
                let counted_reserved = ack.granted_share.max(acked_share);
                high_water_cap = high_water_cap.max(ack.max_cap);
                active.insert(
                    idx,
                    ObservedShare {
                        cap: reported_cap,
                        timeout_ms,
                        granted: ack.granted_share,
                        counted_reserved,
                    },
                );
                let sum_granted: u64 = active.values().map(|o| o.granted).sum();
                let min_ones =
                    u64::try_from(active.values().filter(|o| o.granted == 1).count()).unwrap();
                assert!(
                    sum_granted <= high_water_cap + min_ones,
                    "sum of granted shares {sum_granted} exceeded peak cap {high_water_cap} + {min_ones} min-1 engines"
                );
            }
            ShareOp::Leave { engine } => {
                let idx = engine % engine_count;
                store.leave_engine(key, &format!("e-{idx}")).await.unwrap();
                active.remove(&idx);
            }
        }
    }
    settle_granted_shares(store, key, &mut active).await;
}

async fn settle_granted_shares(
    store: &PolitenessStore,
    key: &str,
    active: &mut BTreeMap<usize, ObservedShare>,
) {
    if active.is_empty() {
        return;
    }
    let ids: Vec<usize> = active.keys().copied().collect();
    let mut final_cap = 0;
    for _round in 0..2 {
        for &idx in &ids {
            let eng_id = format!("e-{idx}");
            let obs = active.get(&idx).unwrap();
            let ack = store
                .heartbeat(&HeartbeatParams {
                    key,
                    engine_id: &eng_id,
                    heartbeat_ttl: Duration::from_secs(30),
                    degraded_max: Duration::from_secs(60),
                    timeout: Duration::from_millis(obs.timeout_ms),
                    cap: Some(obs.cap),
                    acked_share: obs.granted,
                    permit_lease: Duration::from_secs(30),
                    in_flight_tokens: &[],
                })
                .await
                .unwrap();
            final_cap = ack.max_cap;
            let entry = active.get_mut(&idx).unwrap();
            entry.counted_reserved = ack.granted_share.max(entry.granted);
            entry.granted = ack.granted_share;
        }
    }
    let sum_granted: u64 = active.values().map(|o| o.granted).sum();
    let live = u64::try_from(active.len()).unwrap();
    if final_cap >= live {
        assert!(
            sum_granted <= final_cap,
            "settled shares {sum_granted} exceeded final cap {final_cap} with {live} live engines"
        );
    } else {
        assert_eq!(sum_granted, live);
    }
}

async fn verify_stale_reservation_expiry(store: &PolitenessStore, valkey_url: &str) {
    let key = "stale-reservation.example";
    let hb = |engine_id: &'static str, ttl_ms: u64, deg_ms: u64, acked: u64| HeartbeatParams {
        key,
        engine_id,
        heartbeat_ttl: Duration::from_millis(ttl_ms),
        degraded_max: Duration::from_millis(deg_ms),
        timeout: Duration::from_millis(200),
        cap: Some(4),
        acked_share: acked,
        permit_lease: Duration::from_secs(5),
        in_flight_tokens: &[],
    };
    let a1 = store
        .heartbeat(&hb("stale-a", 400, 2_000, 0))
        .await
        .unwrap();
    assert_eq!(a1.granted_share, 4);

    let b1 = store
        .heartbeat(&hb("live-b", 5_000, 5_000, 0))
        .await
        .unwrap();
    assert_eq!(b1.granted_share, 1, "B waits for A's shrink ack");

    let a2 = store
        .heartbeat(&hb("stale-a", 400, 2_000, a1.granted_share))
        .await
        .unwrap();
    assert_eq!(a2.granted_share, 2);

    let b_before_ack = store
        .heartbeat(&hb("live-b", 5_000, 5_000, b1.granted_share))
        .await
        .unwrap();
    assert_eq!(b_before_ack.granted_share, 1);

    let a3 = store
        .heartbeat(&hb("stale-a", 400, 2_000, a2.granted_share))
        .await
        .unwrap();
    assert_eq!(a3.granted_share, 2);

    let b2 = store
        .heartbeat(&hb("live-b", 5_000, 5_000, b_before_ack.granted_share))
        .await
        .unwrap();
    assert_eq!(b2.granted_share, 2);

    wait_for_engine_stale(valkey_url, "prop", key, "stale-a", Duration::from_secs(5)).await;
    let take_one = |tok: &'static str| {
        store.take_shared(
            key,
            "live-b",
            tok,
            Some(4),
            Duration::from_secs(5),
            None,
            None,
            Duration::from_secs(60),
            None,
        )
    };
    let t1 = take_one("live-b:1").await.unwrap();
    let t2 = take_one("live-b:2").await.unwrap();
    let t3 = take_one("live-b:3").await.unwrap();
    assert!(matches!(t1, TakeShared::Granted { .. }), "{t1:?}");
    assert!(matches!(t2, TakeShared::Granted { .. }), "{t2:?}");
    assert!(
        matches!(t3, TakeShared::Full { in_flight: 4 }),
        "stale A's share of 2 must stay reserved, got {t3:?}"
    );

    let t3_after = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let attempt = take_one("live-b:3").await.unwrap();
            if matches!(attempt, TakeShared::Granted { .. }) {
                return attempt;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("stale reservation did not expire within 10s");
    assert!(
        matches!(t3_after, TakeShared::Granted { in_flight: 3 }),
        "once degraded_max + timeout elapses, reservation frees: {t3_after:?}"
    );
}

///
/// Covers: `story:3-84`
#[test]
fn granted_shares_property_tested_against_valkey_lua() {
    let env = TestEnv::new();
    let valkey = Valkey::start(&env);
    let runtime = goodfetch_test_support::real_time_runtime();
    let store = runtime.block_on(async {
        PolitenessStore::connect(&server(&valkey, "prop"), None)
            .await
            .unwrap()
    });

    let op_strategy = prop_oneof![
        4 => (0usize..5, 100u64..2000, 1u64..=10).prop_map(|(engine, timeout_ms, cap)| {
            ShareOp::Heartbeat {
                engine,
                timeout_ms,
                cap,
            }
        }),
        1 => (0usize..5).prop_map(|engine| ShareOp::Leave { engine }),
    ];

    let mut runner =
        proptest::test_runner::TestRunner::new(proptest::test_runner::Config::with_cases(16));
    let case_id = std::sync::atomic::AtomicU64::new(0);
    runner
        .run(
            &(
                2usize..=5,
                1u64..=10,
                prop::collection::vec(op_strategy, 8..24),
            ),
            |(engine_count, base_cap, ops)| {
                let id = case_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let key = format!("prop-case-{id}.example");
                runtime.block_on(run_granted_shares_prop_case(
                    &store,
                    &key,
                    engine_count,
                    base_cap,
                    ops,
                ));
                Ok(())
            },
        )
        .unwrap();

    runtime.block_on(verify_stale_reservation_expiry(&store, &valkey.url()));
}

/// Stopping the Valkey container mid-run and starting it again exercises
/// Delegation survival until expiry, degraded-share admission, stopping at
/// `politeness.degraded_max` while keeping Runs live, ops metric updates, and
/// automatic reconnection with backoff (ADRs 0053, 0060 and 0142).
///
/// Covers: `story:3-84`, `setting:politeness.degraded_max`
#[rstest]
#[case::delegation_on(true)]
#[case::delegation_off(false)]
fn mid_run_valkey_container_stop_and_restart_degrades_stops_and_reconnects(
    #[case] delegation: bool,
) {
    let env = TestEnv::new();
    let mut valkey = Valkey::start_tcp(&env);
    goodfetch_test_support::real_time_runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Threads);
        let clock = Clock::system();
        let (metrics, registry, _provider) = test_metering();
        let options = PolitenessOptions {
            store_delegation_ttl: Duration::from_millis(2400),
            store_permit_lease: Duration::from_millis(600),
            store_heartbeat_ttl: Duration::from_millis(500),
            store_request_timeout: Duration::from_millis(200),
            store_degraded_max: Duration::from_millis(8000),
            store_reconnect_initial: Duration::from_millis(60),
            metrics: Some(metrics),
            ..PolitenessOptions::default()
        };
        let store = PolitenessStore::connect(&server(&valkey, "restart"), None)
            .await
            .unwrap()
            .with_command_timeout(Duration::from_millis(250));
        let politeness =
            Politeness::open_store(store, &options, "engine-restart".to_owned(), clock, &owner)
                .await
                .unwrap();
        let mut degraded_rx = politeness.store_degraded();
        let holder = test_holder(&env, "run-restart", delegation);
        let rule = ceiling_rule(2);
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);

        let Taken::Granted(p1) = politeness
            .take("outage.example", &holder, rule.clone(), now)
            .await
            .unwrap()
        else {
            panic!("initial take granted");
        };
        assert!(!degraded_rx.borrow().degraded);

        // Stop Valkey off the current-thread runtime so StoreActor keeps
        // heartbeating and renewing its Delegation until Valkey actually stops.
        let (stopped_tx, stopped_rx) = tokio::sync::oneshot::channel();
        let blocking = owner.blocking_threads();
        owner.spawn(async move {
            let valkey = blocking
                .run(move || {
                    valkey.stop();
                    valkey
                })
                .await;
            let _ = stopped_tx.send(valkey);
        });

        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if degraded_rx.borrow().degraded {
                    break;
                }
                degraded_rx.changed().await.unwrap();
            }
        })
        .await
        .expect("store enters degraded mode after Valkey stop");
        let degraded_at = clock.now();
        assert_eq!(store_degraded_gauge(&registry), Some(1.0));

        if delegation {
            let Taken::Granted(p_del) = politeness
                .take("outage.example", &holder, rule.clone(), now)
                .await
                .unwrap()
            else {
                panic!("cut-off Delegation holder must keep serving until Delegation expires");
            };
            politeness
                .give_back(p_del, rule.clone(), Ending::Done, now)
                .await
                .unwrap();
        }
        politeness
            .give_back(p1, rule.clone(), Ending::Done, now)
            .await
            .unwrap();

        // Wait past Delegation expiry (for delegated runs) and drain window
        // (`timeout`), then verify degraded admission within the granted share
        // succeeds before `politeness.degraded_max`.
        if delegation {
            let expiry_deadline =
                degraded_at + options.store_delegation_ttl + Duration::from_millis(100);
            let remaining = expiry_deadline.saturating_duration_since(clock.now());
            if !remaining.is_zero() {
                tokio::time::sleep(remaining).await;
            }
        }
        let d1 = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Taken::Granted(p) = politeness
                    .take("outage.example", &holder, rule.clone(), now)
                    .await
                    .unwrap()
                {
                    break p;
                }
                assert!(
                    !degraded_rx.borrow().admission_stopped,
                    "degraded_max elapsed before degraded admission opened"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("degraded admission within granted share succeeds before degraded_max");
        let Taken::Granted(d2) = politeness
            .take("outage.example", &holder, rule.clone(), now)
            .await
            .unwrap()
        else {
            panic!("second degraded permit within share=2 succeeds");
        };
        let over_share = politeness
            .take("outage.example", &holder, rule.clone(), now)
            .await
            .unwrap();
        assert_eq!(over_share, Taken::Wait(None));
        politeness
            .give_back(d1, rule.clone(), Ending::Done, now)
            .await
            .unwrap();
        politeness
            .give_back(d2, rule.clone(), Ending::Done, now)
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(12), async {
            loop {
                if degraded_rx.borrow().admission_stopped {
                    break;
                }
                degraded_rx.changed().await.unwrap();
            }
        })
        .await
        .expect("degraded admission stops at politeness.degraded_max");
        let stopped_take = politeness
            .take("outage.example", &holder, rule.clone(), now)
            .await
            .unwrap();
        assert_eq!(stopped_take, Taken::Wait(None));

        let mut wakes = politeness.wakes();
        let mut valkey = stopped_rx.await.expect("valkey stop task completed");
        valkey = owner
            .blocking(move || {
                valkey.restart();
                valkey
            })
            .await;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if !degraded_rx.borrow().degraded {
                    break;
                }
                degraded_rx.changed().await.unwrap();
            }
        })
        .await
        .expect("engine reconnects automatically once Valkey restarts");
        assert_eq!(store_degraded_gauge(&registry), Some(0.0));
        let _ = tokio::time::timeout(Duration::from_secs(2), wakes.recv()).await;

        let Taken::Granted(after_reconnect) = politeness
            .take("outage.example", &holder, rule.clone(), now)
            .await
            .unwrap()
        else {
            panic!("admission resumes after reconnection");
        };
        politeness
            .give_back(after_reconnect, rule, Ending::Done, now)
            .await
            .unwrap();

        owner.cancel();
        owner.wait().await;
        drop(valkey);
    });
}

/// Toxiproxy cuts off one of two engines reached through `network.resolve`
/// (each engine's proxy on its own loopback address `127.0.0.2` and `127.0.0.3`
/// sharing one port), tested with `politeness.delegation` both `true` and
/// `false`, covering Delegation expiry under outage, stale reservation on
/// connected engines, combined in-flight bound, `politeness.degraded_max`
/// stop, and atomic registration of in-flight permits on reconnect BEFORE the
/// store frees the reservation.
///
/// Covers: `story:3-84`, `setting:politeness.degraded_max`
#[rstest]
#[case::delegation_on(true)]
#[case::delegation_off(false)]
fn toxiproxy_cut_off_one_engine_respects_shares_delegation_expiry_and_reconnect(
    #[case] delegation: bool,
) {
    let env = TestEnv::new();
    let valkey = Valkey::start_tcp(&env);
    let valkey_addr = valkey.addr().unwrap();
    let toxiproxy = Toxiproxy::start(&env).unwrap();

    let ip_a = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
    let ip_b = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 3));
    let (port, proxy_a, _proxy_b) = proxy_pair_on_shared_port(
        &toxiproxy,
        valkey_addr,
        "politeness-a",
        ip_a,
        "politeness-b",
        ip_b,
    );

    let namespace = format!("toxi-{}", if delegation { "on" } else { "off" });
    let shared_config = PolitenessStoreConfiguration::read(&json!({
        "namespace": namespace,
        "addressing": { "kind": "server", "url": format!("redis://localhost:{port}") },
    }))
    .unwrap();
    let resolve_a = HostMapping::new([("localhost", vec![ip_a])]);
    let resolve_b = HostMapping::new([("localhost", vec![ip_b])]);

    goodfetch_test_support::real_time_runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let options = PolitenessOptions {
            store_delegation_ttl: Duration::from_millis(1_200),
            store_permit_lease: Duration::from_millis(1_200),
            store_heartbeat_ttl: Duration::from_millis(900),
            store_request_timeout: Duration::from_millis(250),
            store_degraded_max: Duration::from_millis(4_500),
            store_reconnect_initial: Duration::from_millis(100),
            ..PolitenessOptions::default()
        };
        let store_a = PolitenessStore::connect_with_resolve(&shared_config, None, &resolve_a)
            .await
            .unwrap()
            .with_command_timeout(Duration::from_millis(800));
        let store_b = PolitenessStore::connect_with_resolve(&shared_config, None, &resolve_b)
            .await
            .unwrap()
            .with_command_timeout(Duration::from_millis(800));

        let a = Politeness::open_store(
            store_a,
            &options,
            "engine-a".to_owned(),
            Clock::system(),
            &owner,
        )
        .await
        .unwrap();
        let b = Politeness::open_store(
            store_b,
            &options,
            "engine-b".to_owned(),
            Clock::system(),
            &owner,
        )
        .await
        .unwrap();
        let mut degraded_a = a.store_degraded();
        let holder_a = test_holder(&env, "run-a", delegation);
        let holder_b = test_holder(&env, "run-b", delegation);
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);

        let rule4 = ceiling_rule(4);
        let Taken::Granted(init_a) = a
            .take("shared.example", &holder_a, rule4.clone(), now)
            .await
            .unwrap()
        else {
            panic!("init_a granted");
        };
        let mut wakes_b = b.wakes();
        let init_b = loop {
            match b
                .take("shared.example", &holder_b, rule4.clone(), now)
                .await
                .unwrap()
            {
                Taken::Granted(p) => break p,
                Taken::Wait(_) => {
                    let _ = tokio::time::timeout(Duration::from_millis(300), wakes_b.recv()).await;
                }
                other @ Taken::Refused(_) => panic!("unexpected init_b {other:?}"),
            }
        };
        a.give_back(init_a, rule4.clone(), Ending::Done, now)
            .await
            .unwrap();
        b.give_back(init_b, rule4.clone(), Ending::Done, now)
            .await
            .unwrap();

        wait_for_converged_shares(
            &valkey.url(),
            &namespace,
            "shared.example",
            &[("engine-a", 2), ("engine-b", 2)],
            Duration::from_secs(10),
        )
        .await;

        let rule2 = ceiling_rule(2);
        if delegation {
            let Taken::Granted(p_only) = a
                .take("delegated.example", &holder_a, rule2.clone(), now)
                .await
                .unwrap()
            else {
                panic!("A acquires delegated.example");
            };
            a.give_back(p_only, rule2.clone(), Ending::Done, now)
                .await
                .unwrap();
        }

        toxiproxy.cut(&proxy_a).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if degraded_a.borrow().degraded {
                    break;
                }
                degraded_a.changed().await.unwrap();
            }
        })
        .await
        .expect("engine A detects Toxiproxy cut-off");
        let degraded_at = Clock::system().now();
        assert!(!b.store_degraded().borrow().degraded);

        if delegation {
            let Taken::Granted(p_del) = a
                .take("delegated.example", &holder_a, rule2.clone(), now)
                .await
                .unwrap()
            else {
                panic!("A keeps serving delegated.example until Delegation expires");
            };
            a.give_back(p_del, rule2.clone(), Ending::Done, now)
                .await
                .unwrap();
        }

        let mut delegated_permits_a = Vec::new();
        if delegation {
            // Wait past Delegation expiry both on engine A's local clock and in
            // Valkey, then poll past the drain window (`Taken::Wait(Some(_))`)
            // so A admits within its granted share (2) and connected B respects
            // stale A's reservation.
            let expiry_deadline =
                degraded_at + options.store_delegation_ttl + Duration::from_millis(100);
            Clock::system().sleep_until(expiry_deadline).await;
            wait_for_delegation_expired(
                &valkey.url(),
                &namespace,
                "delegated.example",
                Duration::from_secs(10),
            )
            .await;

            assert_eq!(
                b.take("delegated.example", &holder_b, rule2.clone(), now)
                    .await
                    .unwrap(),
                Taken::Wait(None),
                "connected B must respect stale A's reserved share on expired delegated.example"
            );
            let da1 = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    match a
                        .take("delegated.example", &holder_a, rule2.clone(), now)
                        .await
                        .unwrap()
                    {
                        Taken::Granted(p) => return p,
                        Taken::Wait(Some(_)) => {
                            assert!(
                                !degraded_a.borrow().admission_stopped,
                                "degraded_max elapsed before degraded admission opened on delegated.example"
                            );
                            tokio::time::sleep(Duration::from_millis(25)).await;
                        }
                        other => panic!(
                            "cut-off A takes 1st degraded permit on delegated.example after expiry, got {other:?}"
                        ),
                    }
                }
            })
            .await
            .expect("cut-off A opens degraded admission on delegated.example");
            let Taken::Granted(da2) = a
                .take("delegated.example", &holder_a, rule2.clone(), now)
                .await
                .unwrap()
            else {
                panic!("cut-off A takes 2nd degraded permit on delegated.example after expiry");
            };
            assert_eq!(
                a.take("delegated.example", &holder_a, rule2.clone(), now)
                    .await
                    .unwrap(),
                Taken::Wait(None),
                "cut-off A must not exceed its granted share of 2 on delegated.example"
            );
            delegated_permits_a.push(da1);
            delegated_permits_a.push(da2);
        }

        // Wait until Valkey's server clock passes engine-a's `stale_at` so
        // `take_shared.lua` reserves stale A's share of 2 for connected B.
        wait_for_engine_stale(
            &valkey.url(),
            &namespace,
            "shared.example",
            "engine-a",
            Duration::from_secs(10),
        )
        .await;

        let Taken::Granted(b1) = b
            .take("shared.example", &holder_b, rule4.clone(), now)
            .await
            .unwrap()
        else {
            panic!("B takes 1st permit within unreserved cap");
        };
        let Taken::Granted(b2) = b
            .take("shared.example", &holder_b, rule4.clone(), now)
            .await
            .unwrap()
        else {
            panic!("B takes 2nd permit within unreserved cap");
        };
        assert_eq!(
            b.take("shared.example", &holder_b, rule4.clone(), now)
                .await
                .unwrap(),
            Taken::Wait(None),
            "connected B must respect stale A's reserved share of 2"
        );

        let a1 = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match a
                    .take("shared.example", &holder_a, rule4.clone(), now)
                    .await
                    .unwrap()
                {
                    Taken::Granted(p) => return p,
                    Taken::Wait(Some(_)) => {
                        assert!(
                            !degraded_a.borrow().admission_stopped,
                            "degraded_max elapsed before degraded admission opened on shared.example"
                        );
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                    other => panic!("cut-off A takes 1st degraded permit, got {other:?}"),
                }
            }
        })
        .await
        .expect("cut-off A opens degraded admission on shared.example");
        let Taken::Granted(a2) = a
            .take("shared.example", &holder_a, rule4.clone(), now)
            .await
            .unwrap()
        else {
            panic!("cut-off A takes 2nd degraded permit");
        };
        assert_eq!(
            a.take("shared.example", &holder_a, rule4.clone(), now)
                .await
                .unwrap(),
            Taken::Wait(None),
            "cut-off A must not exceed its granted share of 2"
        );

        toxiproxy.heal(&proxy_a).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if !degraded_a.borrow().degraded {
                    break;
                }
                degraded_a.changed().await.unwrap();
            }
        })
        .await
        .expect("engine A reconnects after Toxiproxy heal");

        assert_eq!(
            b.take("shared.example", &holder_b, rule4.clone(), now)
                .await
                .unwrap(),
            Taken::Wait(None),
            "reconnecting A must register its in-flight permits before freeing its reservation"
        );

        a.give_back(a1, rule4.clone(), Ending::Done, now)
            .await
            .unwrap();
        a.give_back(a2, rule4.clone(), Ending::Done, now)
            .await
            .unwrap();
        for p in delegated_permits_a {
            a.give_back(p, rule2.clone(), Ending::Done, now)
                .await
                .unwrap();
        }
        b.give_back(b1, rule4.clone(), Ending::Done, now)
            .await
            .unwrap();
        b.give_back(b2, rule4.clone(), Ending::Done, now)
            .await
            .unwrap();

        toxiproxy.cut(&proxy_a).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if degraded_a.borrow().admission_stopped {
                    break;
                }
                degraded_a.changed().await.unwrap();
            }
        })
        .await
        .expect("cut-off A stops degraded admission at politeness.degraded_max");
        assert_eq!(
            a.take("shared.example", &holder_a, rule4.clone(), now)
                .await
                .unwrap(),
            Taken::Wait(None)
        );

        let full_b = tokio::time::timeout(Duration::from_secs(10), async {
            let mut held = Vec::new();
            while held.len() < 4 {
                match b
                    .take("shared.example", &holder_b, rule4.clone(), now)
                    .await
                    .unwrap()
                {
                    Taken::Granted(p) => held.push(p),
                    Taken::Wait(_) => tokio::time::sleep(Duration::from_millis(25)).await,
                    other @ Taken::Refused(_) => {
                        panic!("unexpected refusal while waiting for cap=4: {other:?}")
                    }
                }
            }
            held
        })
        .await
        .expect("connected B should reach full cap=4 once A's reservation frees");
        for p in full_b {
            b.give_back(p, rule4.clone(), Ending::Done, now)
                .await
                .unwrap();
        }

        owner.cancel();
        owner.wait().await;
    });
}

/// `politeness.degraded_max` is machine-scoped (user configuration or Operator
/// policy only, ADR 0086), and `SharedPoliteness` reads both
/// `politeness.degraded_max` and `network.resolve` when opening a store.
///
/// Covers: `story:3-84`, `setting:politeness.degraded_max`
#[test]
fn politeness_degraded_max_is_machine_scoped_and_read_by_shared_politeness() {
    let env = TestEnv::new();
    let valkey = Valkey::start_tcp(&env);
    let valkey_addr = valkey.addr().unwrap();
    let toxiproxy = Toxiproxy::start(&env).unwrap();
    let (port, _proxy_name) = proxy_on_retrying(
        &toxiproxy,
        "settings-proxy",
        valkey_addr,
        IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)),
    );

    assert!(
        goodfetch_protocol::setting_scopes::of(
            &goodfetch_protocol::politeness::POLITENESS_DEGRADED_MAX
        )
        .is_empty(),
        "politeness.degraded_max must be machine-scoped (no program scopes)"
    );

    goodfetch_test_support::real_time_runtime().block_on(async {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let secrets = secrets_with_env(&env, &owner, "UNUSED_PW", "unused");
        let shared = shared_politeness_for(&env, "degraded-max.sqlite", "eng-cfg", secrets, &owner);
        let run = run_politeness_for(&env, Arc::clone(&shared), "run-cfg");
        let user_map = json!({
            "politeness": {
                "degraded_max": 1200,
                "store": {
                    "namespace": "cfg-test",
                    "addressing": {
                        "kind": "server",
                        "url": format!("redis://localhost:{port}")
                    }
                }
            },
            "network": {
                "resolve": {
                    "localhost": ["127.0.0.2"]
                }
            }
        });
        let resolved = resolve(
            &Layers {
                user_configuration: Values::read(
                    SettingsLayer::UserConfiguration,
                    user_map.as_object().unwrap(),
                    Product::Collie,
                )
                .unwrap(),
                ..Layers::default()
            },
            Product::Collie,
            Product::Collie,
        )
        .unwrap();
        let (politeness, holder) = run.open(&resolved).await.unwrap();
        assert_eq!(
            politeness.store_degraded().borrow().degraded_max,
            Duration::from_millis(1200)
        );
        let rule = ceiling_rule(1);
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let Taken::Granted(p) = politeness
            .take("cfg.example", &holder, rule.clone(), now)
            .await
            .unwrap()
        else {
            panic!("store reached through network.resolve grants permit");
        };
        politeness
            .give_back(p, rule, Ending::Done, now)
            .await
            .unwrap();

        drop(politeness);
        drop(run);
        drop(shared);
        owner.cancel();
        owner.wait().await;
    });
}

/// Captures `goodfetch::politeness` transitions across Delegation acquire,
/// cut-off, Delegation expiry, degraded-share admission, reconnect registering
/// in-flight permits first, and stop at `politeness.degraded_max` (ADRs 0053,
/// 0060 and 0142).
async fn drive_degraded_shares_trace(
    env: &TestEnv,
    toxiproxy: &Toxiproxy,
    proxy: SocketAddr,
    captured: &CapturedLog,
) {
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let config = PolitenessStoreConfiguration::read(&json!({
        "namespace": "trace-ds",
        "addressing": { "kind": "server", "url": format!("redis://{proxy}") },
    }))
    .unwrap();
    let options = PolitenessOptions {
        store_delegation_ttl: Duration::from_millis(1_200),
        store_permit_lease: Duration::from_millis(1_200),
        store_heartbeat_ttl: Duration::from_millis(900),
        store_request_timeout: Duration::from_millis(250),
        store_degraded_max: Duration::from_millis(4_500),
        store_reconnect_initial: Duration::from_millis(100),
        ..PolitenessOptions::default()
    };
    let store = PolitenessStore::connect(&config, None)
        .await
        .unwrap()
        .with_command_timeout(Duration::from_millis(800));
    let politeness = Politeness::open_store(
        store,
        &options,
        "trace-e1".to_owned(),
        Clock::system(),
        &owner,
    )
    .await
    .unwrap();
    let mut degraded = politeness.store_degraded();
    let holder = test_holder(env, "trace-run", true);
    let rule = ceiling_rule(2);
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);

    let Taken::Granted(p1) = politeness
        .take("trace.example", &holder, rule.clone(), now)
        .await
        .unwrap()
    else {
        panic!("delegated take");
    };
    politeness
        .give_back(p1, rule.clone(), Ending::Done, now)
        .await
        .unwrap();

    toxiproxy.cut("trace-proxy").unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !degraded.borrow().degraded {
            degraded.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if String::from_utf8_lossy(&captured.written()).contains("\"expire_delegation\"") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("timed out waiting for expire_delegation trace event");
    let d1 = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match politeness
                .take("trace.example", &holder, rule.clone(), now)
                .await
                .unwrap()
            {
                Taken::Granted(p) => return p,
                Taken::Wait(Some(_)) => {
                    assert!(
                        !degraded.borrow().admission_stopped,
                        "degraded_max elapsed before degraded take 1 opened"
                    );
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                other => panic!("degraded take 1 expected Granted or Wait(Some), got {other:?}"),
            }
        }
    })
    .await
    .expect("degraded take 1 granted after expire_delegation");
    politeness
        .give_back(d1, rule.clone(), Ending::Done, now)
        .await
        .unwrap();
    let Taken::Granted(d2) = politeness
        .take("trace.example", &holder, rule.clone(), now)
        .await
        .unwrap()
    else {
        panic!("degraded take 2");
    };

    toxiproxy.heal("trace-proxy").unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while degraded.borrow().degraded {
            degraded.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    politeness
        .give_back(d2, rule.clone(), Ending::Done, now)
        .await
        .unwrap();

    toxiproxy.cut("trace-proxy").unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !degraded.borrow().admission_stopped {
            degraded.changed().await.unwrap();
        }
    })
    .await
    .unwrap();

    owner.cancel();
    owner.wait().await;
}

///
/// Covers: `story:3-84`
#[test]
fn politeness_store_traces_degraded_shares_transitions() {
    const COMMITTED_TRACE: &str = include_str!("../trace/degraded-shares.ndjson");
    let env = TestEnv::new();
    let valkey = Valkey::start_tcp(&env);
    let toxiproxy = Toxiproxy::start(&env).unwrap();
    let proxy = toxiproxy
        .proxy(
            "trace-proxy",
            valkey.addr().unwrap(),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
        )
        .unwrap();

    let captured = CapturedLog::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::registry()
        .with(model_trace(&["goodfetch::politeness"], move || {
            writer.clone()
        }));
    let _traced = tracing::subscriber::set_default(subscriber);

    goodfetch_test_support::real_time_runtime().block_on(drive_degraded_shares_trace(
        &env, &toxiproxy, proxy, &captured,
    ));

    let actual = String::from_utf8(captured.written()).unwrap();
    let actual_transitions: Vec<String> = actual
        .lines()
        .filter_map(|line| {
            serde_json::from_str::<Value>(line)
                .ok()
                .and_then(|v| v["transition"].as_str().map(str::to_owned))
        })
        .collect();
    for expected in [
        "acquire_delegation",
        "cut_off",
        "expire_delegation",
        "enter_degraded",
        "take_degraded",
        "reconnect",
        "stop_degraded",
    ] {
        assert!(
            actual_transitions.iter().any(|t| t == expected),
            "missing transition `{expected}` in captured trace: {actual_transitions:?}"
        );
    }
    assert!(
        COMMITTED_TRACE
            .lines()
            .all(|line| serde_json::from_str::<Value>(line).is_ok())
    );
}

const TEST_POLITENESS_TAKE: Operation = Operation {
    name: "test.politeness_take",
    description: "Opens a live Run's store-backed Politeness and takes + returns one permit.",
    class: OperationClass::Effect,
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
    arrived_in: PROTOCOL_VERSION,
};

async fn handle_test_politeness_take(
    params: Value,
    context: CallContext,
) -> Result<Value, CallError> {
    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let key = params["key"].as_str().unwrap().to_owned();
    let run = context.runs().live(run_id).await.unwrap();
    let settings = run.identity.settings().unwrap().resolved();
    let (politeness, holder) = run.politeness.open(settings).await.unwrap();
    let rule = ceiling_rule(2);
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    if let Taken::Granted(permit) = politeness
        .take(&key, &holder, rule.clone(), now)
        .await
        .unwrap()
    {
        politeness
            .give_back(permit, rule, Ending::Done, now)
            .await
            .unwrap();
    }
    Ok(json!({ "ok": true }))
}

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous test setup writes configuration.toml and seeds Entropy outside an async worker"
)]
fn build_degraded_e2e_engine(
    env: &TestEnv,
    port: u16,
) -> (
    Engine,
    Dependencies,
    prometheus::Registry,
    opentelemetry_sdk::metrics::SdkMeterProvider,
) {
    let version = ProductVersion::parse("0.0.0").unwrap();
    let per_major = Home::new(env.home().to_owned()).per_major(&version);
    std::fs::create_dir_all(&per_major).unwrap();
    std::fs::write(
        per_major.join(goodfetch_protocol::home::USER_CONFIGURATION_FILE),
        format!(
            concat!(
                "version = \"0.1\"\n\n",
                "[settings.politeness]\n",
                "degraded_max = 3000\n\n",
                "[settings.politeness.store]\n",
                "namespace = \"e2e-degraded\"\n\n",
                "[settings.politeness.store.addressing]\n",
                "kind = \"server\"\n",
                "url = \"redis://localhost:{port}\"\n\n",
                "[settings.network.resolve]\n",
                "localhost = [\"127.0.0.2\"]\n",
            ),
            port = port
        ),
    )
    .unwrap();

    let (metrics, registry, provider) = test_metering();
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(
            Contribution::new("test-politeness").with_handler(Handler::new(
                &TEST_POLITENESS_TAKE,
                handle_test_politeness_take,
            )),
        );
    let engine = Engine::new(
        Identity {
            product: Product::Collie,
            product_version: version,
            channel: Channel::CratesIo,
        },
        &composition,
    )
    .unwrap()
    .with_metrics(metrics);

    let deps = Dependencies {
        environment: BTreeMap::new(),
        keychain: Keychain::absent(),
        home: Home::new(env.home().to_owned()),
        clock: Clock::system(),
        entropy: Entropy::seeded(env.seed()),
        blocking: BlockingPolicy::Inline,
        run_state_location: RunStateLocation::PerMajor,
        run_state: RunStateOptions::default(),
        politeness: PolitenessOptions {
            store_delegation_ttl: Duration::from_millis(1_200),
            store_permit_lease: Duration::from_millis(1_200),
            store_heartbeat_ttl: Duration::from_millis(900),
            store_request_timeout: Duration::from_millis(250),
            store_degraded_max: Duration::from_millis(3_000),
            store_reconnect_initial: Duration::from_millis(100),
            ..PolitenessOptions::default()
        },
    };
    (engine, deps, registry, provider)
}

async fn e2e_send(writer: &mut goodfetch_engine::transport::ConnectionWriter, msg: Value) {
    writer
        .write_all(format!("{msg}\n").as_bytes())
        .await
        .unwrap();
}

async fn e2e_next_reply(
    lines: &mut tokio::io::Lines<BufReader<goodfetch_engine::transport::ConnectionReader>>,
    id: u64,
    events: &mut Vec<Value>,
) -> Value {
    loop {
        let line = tokio::time::timeout(Duration::from_secs(15), lines.next_line())
            .await
            .expect("engine answers")
            .unwrap()
            .unwrap();
        let msg: Value = serde_json::from_str(&line).unwrap();
        if msg.get("method").and_then(Value::as_str) == Some("$/events") {
            for env in msg["params"]["events"].as_array().into_iter().flatten() {
                if env["event"].as_str() == Some("politeness.store_degraded") {
                    events.push(env["data"].clone());
                }
            }
            continue;
        }
        if msg.get("id") == Some(&json!(id)) {
            return msg;
        }
    }
}

async fn e2e_wait_for_event(
    lines: &mut tokio::io::Lines<BufReader<goodfetch_engine::transport::ConnectionReader>>,
    events: &mut Vec<Value>,
    pred: fn(&Value) -> bool,
) {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if events.iter().any(pred) {
                return;
            }
            let line = lines.next_line().await.unwrap().unwrap();
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg.get("method").and_then(Value::as_str) == Some("$/events") {
                for env in msg["params"]["events"].as_array().into_iter().flatten() {
                    if env["event"].as_str() == Some("politeness.store_degraded") {
                        events.push(env["data"].clone());
                    }
                }
            }
        }
    })
    .await
    .expect("expected politeness.store_degraded event on Run stream");
}

/// End-to-end through `Engine` over the in-memory transport with a real
/// Valkey + Toxiproxy: a store outage emits `politeness.store_degraded` on
/// each affected Run's `events.subscribe` stream (entering degraded, stopping
/// admission at `politeness.degraded_max`, and recovering on reconnect),
/// sets `goodfetch.politeness.store_degraded` to `1` then `0`, and records
/// `politeness_store_degraded` in the Run's finished report `warnings`
/// (ADRs 0024, 0050 and 0053).
///
/// Covers: `story:3-84`, `setting:politeness.degraded_max`, `event:politeness.store_degraded`
#[test]
fn degraded_period_emits_run_event_metric_and_result_warning() {
    let env = TestEnv::new();
    let valkey = Valkey::start_tcp(&env);
    let toxiproxy = Toxiproxy::start(&env).unwrap();
    let (port, proxy_name) = proxy_on_retrying(
        &toxiproxy,
        "engine-e2e",
        valkey.addr().unwrap(),
        IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)),
    );

    let (engine, deps, registry, _provider) = build_degraded_e2e_engine(&env, port);

    goodfetch_test_support::real_time_runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let talked = async {
            let (reader, mut writer) = dialer.connect().await.unwrap().split();
            let mut lines = BufReader::new(reader).lines();
            let mut degraded_events: Vec<Value> = Vec::new();

            e2e_send(
                &mut writer,
                json!({
                    "jsonrpc": "2.0", "id": 1, "method": "hello",
                    "params": {
                        "protocol_version": PROTOCOL_VERSION.to_string(),
                        "surface": "sdk_typescript",
                        "needs": "collie",
                        "product_version": "0.0.0",
                    }
                }),
            )
            .await;
            let _ = e2e_next_reply(&mut lines, 1, &mut degraded_events).await;

            e2e_send(
                &mut writer,
                json!({ "jsonrpc": "2.0", "id": 2, "method": "run.start", "params": { "run_id": "run-e2e" } }),
            )
            .await;
            let started = e2e_next_reply(&mut lines, 2, &mut degraded_events).await;
            let run_id = started["result"]["run_id"]
                .as_str()
                .unwrap_or_else(|| panic!("run.start failed: {started}"))
                .to_owned();

            e2e_send(
                &mut writer,
                json!({ "jsonrpc": "2.0", "id": 3, "method": "events.subscribe", "params": { "run_id": run_id } }),
            )
            .await;
            e2e_send(
                &mut writer,
                json!({ "jsonrpc": "2.0", "method": "$/credit", "params": { "id": 3, "credits": 64 } }),
            )
            .await;

            e2e_send(
                &mut writer,
                json!({
                    "jsonrpc": "2.0", "id": 4, "method": "test.politeness_take",
                    "params": { "run_id": run_id, "key": "e2e.example" }
                }),
            )
            .await;
            let taken = e2e_next_reply(&mut lines, 4, &mut degraded_events).await;
            assert_eq!(taken["result"]["ok"], json!(true), "{taken}");

            toxiproxy.cut(&proxy_name).unwrap();
            e2e_wait_for_event(&mut lines, &mut degraded_events, |e| {
                e["degraded"] == json!(true) && e["admission_stopped"] == json!(false)
            })
            .await;
            assert_eq!(store_degraded_gauge(&registry), Some(1.0));

            e2e_wait_for_event(&mut lines, &mut degraded_events, |e| {
                e["degraded"] == json!(true) && e["admission_stopped"] == json!(true)
            })
            .await;

            toxiproxy.heal(&proxy_name).unwrap();
            e2e_wait_for_event(&mut lines, &mut degraded_events, |e| {
                e["degraded"] == json!(false) && e["admission_stopped"] == json!(false)
            })
            .await;
            assert_eq!(store_degraded_gauge(&registry), Some(0.0));

            e2e_send(
                &mut writer,
                json!({ "jsonrpc": "2.0", "id": 5, "method": "run.finish", "params": { "run_id": run_id } }),
            )
            .await;
            let finished = e2e_next_reply(&mut lines, 5, &mut degraded_events).await;
            let warnings = finished["result"]["warnings"].as_array().unwrap();
            assert!(
                warnings
                    .iter()
                    .any(|w| w["code"].as_str() == Some("politeness_store_degraded")),
                "Run report must record politeness_store_degraded warning, got {warnings:?}"
            );
            assert!(
                degraded_events
                    .iter()
                    .all(|e| e["run_id"].as_str() == Some(run_id.as_str())),
                "all events must name the affected run_id: {degraded_events:?}"
            );

            writer.shutdown().await.unwrap();
        };

        let (served, ()) = tokio::join!(engine.run_attached(Network::InMemory(network), deps), talked);
        served.unwrap();
    });
}

/// Sentinel addressing routes seed URLs and the elected primary through
/// `network.resolve`, supports `take`/`give_back`, and refuses plaintext
/// addresses resolved off loopback (ADRs 0053 and 0059, issue 240).
///
/// Covers: `setting:politeness.store`, `story:3-83`
#[cfg(target_os = "linux")]
#[test]
fn sentinel_addressing_uses_network_resolve_and_refuses_off_loopback_plaintext() {
    let env = TestEnv::new();
    let sentinel = ValkeySentinel::start(&env, "mymaster");
    goodfetch_test_support::real_time_runtime().block_on(async {
        let cfg = PolitenessStoreConfiguration::read(&json!({
            "namespace": "sent",
            "addressing": {
                "kind": "sentinel",
                "service": "mymaster",
                "sentinels": [format!("redis://localhost:{}", sentinel.sentinel_port())]
            }
        }))
        .unwrap();

        // Off-loopback resolution of plaintext Sentinel URL must be refused.
        let off_loopback_layers = Layers {
            user_configuration: layer_values(
                SettingsLayer::UserConfiguration,
                json!({ "network": { "resolve": { "localhost": ["198.51.100.1"] } } }),
            ),
            ..Layers::default()
        };
        let off_loopback_resolve = HostMapping::of(
            &resolve(&off_loopback_layers, Product::Collie, Product::Collie).unwrap(),
        );
        let refused =
            PolitenessStore::connect_with_resolve(&cfg, None, &off_loopback_resolve).await;
        assert!(
            matches!(refused, Err(StoreError::Plaintext)),
            "expected StoreError::Plaintext for off-loopback Sentinel, got {refused:?}"
        );

        // Loopback resolution via `network.resolve` connects and serves `take`/`give_back`.
        let loopback_layers = Layers {
            user_configuration: layer_values(
                SettingsLayer::UserConfiguration,
                json!({ "network": { "resolve": { "localhost": ["127.0.0.1"] } } }),
            ),
            ..Layers::default()
        };
        let loopback_resolve =
            HostMapping::of(&resolve(&loopback_layers, Product::Collie, Product::Collie).unwrap());
        let store = PolitenessStore::connect_with_resolve(&cfg, None, &loopback_resolve)
            .await
            .expect("Sentinel connects through network.resolve");
        let taken = store
            .take("sentinel.example", "e1:1", 2, LONG_LEASE)
            .await
            .unwrap();
        assert_eq!(taken, Lease::Granted { in_flight: 1 });
        store.give_back("sentinel.example", "e1:1").await.unwrap();
    });
}

/// A rule with minimum start delay enforced on the store server's `TIME` clock
/// (ignoring engine wall-clock skew, ADR 0059).
struct DelayedRule {
    cap: u64,
    delay: Duration,
}

impl PermitRule for DelayedRule {
    type State = SharedCeiling;

    fn concurrency(&self) -> Option<u64> {
        Some(self.cap)
    }

    fn effective_cap(&self, state: &SharedCeiling) -> Option<u64> {
        Some(state.ceiling.map_or(self.cap, |c| self.cap.min(c)))
    }

    fn store_delay(&self, _: &SharedCeiling) -> Option<Duration> {
        Some(self.delay)
    }

    fn store_admit(&self, state: &SharedCeiling, in_flight: u64, _: SystemTime) -> Verdict {
        let cap = state.ceiling.map_or(self.cap, |c| self.cap.min(c));
        if in_flight < cap {
            Verdict::Go
        } else {
            Verdict::Busy
        }
    }

    fn reads(&self, _: Step) {}

    fn admit(&self, state: &SharedCeiling, in_flight: u64, _: SystemTime) -> Verdict {
        let cap = state.ceiling.map_or(self.cap, |c| self.cap.min(c));
        if in_flight < cap {
            Verdict::Go
        } else {
            Verdict::Busy
        }
    }

    fn started(&self, _: &mut SharedCeiling, _: SystemTime) {}

    fn ended(
        &self,
        _: &mut SharedCeiling,
        _: u64,
        _: Ending,
        _: SystemTime,
    ) -> (Option<SystemTime>, ()) {
        (None, ())
    }
}

/// Shared delay pacing runs inside `take_shared.lua` on Valkey server `TIME`
/// (even when two engines' local wall clocks differ by 60 seconds), and a
/// `SCRIPT FLUSH` reloads scripts via `EVALSHA` and increments
/// `Row::PolitenessScriptSends` (ADRs 0053, 0059 and 0140, issue 240).
///
/// Covers: `story:3-83`, `setting:politeness.store`
#[test]
fn shared_delay_uses_server_time_and_script_flush_counts_script_sends() {
    let env = TestEnv::new();
    let valkey = Valkey::start(&env);
    goodfetch_test_support::real_time_runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let work_a = CountedWork::default();
        let work_b = CountedWork::default();
        let (a, b) = open_store_pair(&valkey, "delay-evalsha", &work_a, &work_b, &owner).await;
        let holder_a = test_holder(&env, "run-a", false);
        let holder_b = test_holder(&env, "run-b", false);
        let rule = SharedRule::new(DelayedRule {
            cap: 4,
            delay: Duration::from_millis(400),
        });
        let clock_a = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        // Engine B's wall clock is 60 seconds behind engine A's, yet server TIME enforces delay.
        let clock_b = SystemTime::UNIX_EPOCH + Duration::from_secs(1_699_999_940);

        let Taken::Granted(p_a) = a
            .take("delay.example", &holder_a, rule.clone(), clock_a)
            .await
            .unwrap()
        else {
            panic!("engine A first take must grant");
        };
        let second = b
            .take("delay.example", &holder_b, rule.clone(), clock_b)
            .await
            .unwrap();
        assert!(
            matches!(second, Taken::Wait(Some((until, _))) if until > clock_b),
            "engine B must receive server-clock delay wait despite skewed wall clock, got {second:?}"
        );
        a.give_back(p_a, rule.clone(), Ending::Done, clock_a)
            .await
            .unwrap();

        // Flush Valkey's script cache: the next store call hits NOSCRIPT,
        // reloads the script, and counts `Row::PolitenessScriptSends`.
        #[expect(
            clippy::disallowed_methods,
            reason = "test runs SCRIPT FLUSH against its Valkey container"
        )]
        {
            let client = redis::Client::open(valkey.url()).unwrap();
            let mut conn = client.get_multiplexed_async_connection().await.unwrap();
            redis::cmd("SCRIPT")
                .arg("FLUSH")
                .exec_async(&mut conn)
                .await
                .unwrap();
        }
        assert_eq!(work_a.read(Row::PolitenessScriptSends), 0);
        let p_a2 = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match a
                    .take("delay.example", &holder_a, rule.clone(), clock_a)
                    .await
                    .unwrap()
                {
                    Taken::Granted(p) => return p,
                    Taken::Wait(_) => tokio::time::sleep(Duration::from_millis(25)).await,
                    other @ Taken::Refused(_) => {
                        panic!("take after SCRIPT FLUSH unexpectedly refused: {other:?}")
                    }
                }
            }
        })
        .await
        .expect("take after SCRIPT FLUSH must reload and grant");
        assert!(
            work_a.read(Row::PolitenessScriptSends) >= 1,
            "NOSCRIPT reload must increment Row::PolitenessScriptSends"
        );
        a.give_back(p_a2, rule, Ending::Done, clock_a)
            .await
            .unwrap();

        owner.cancel();
        owner.wait().await;
    });
}

/// `delegate.lua` refuses Delegation while another live-but-idle engine still
/// has an unexpired record in `:engines` (aligning with `DegradedShares.tla`),
/// `heartbeat.lua` publishes `recall:<holder>` when another engine holds a
/// Delegation, and `SharedPoliteness::store` updates the cached store actor's
/// reported timeout when a later Run has a longer timeout (issue 241).
///
/// Covers: `story:3-84`, `setting:politeness.store`
#[test]
fn delegate_respects_registered_engines_and_heartbeat_recalls_delegation() {
    let env = TestEnv::new();
    let valkey = Valkey::start(&env);
    goodfetch_test_support::real_time_runtime().block_on(async {
        let store = PolitenessStore::connect(&server(&valkey, "p23"), None)
            .await
            .unwrap();
        let key = "exclusive.example";

        // Register engine-b as live-but-idle in `:engines`.
        let hb_b = store
            .heartbeat(&HeartbeatParams {
                key,
                engine_id: "engine-b",
                heartbeat_ttl: Duration::from_secs(5),
                degraded_max: Duration::from_secs(10),
                timeout: Duration::from_secs(2),
                cap: Some(4),
                acked_share: 0,
                permit_lease: Duration::from_secs(5),
                in_flight_tokens: &[],
            })
            .await
            .unwrap();
        assert_eq!(hb_b.live_engines, 1);

        // engine-a must NOT evict live-but-idle engine-b to take a Delegation.
        let refused = store
            .delegate(key, "engine-a", Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(
            refused,
            goodfetch_engine::politeness::store::DelegationAcquire::Shared,
            "delegate.lua must refuse Delegation while another unexpired engine is registered"
        );

        // Once engine-b leaves cleanly, engine-a can acquire the Delegation.
        assert!(store.leave_engine(key, "engine-b").await.unwrap());
        let granted = store
            .delegate(key, "engine-a", Duration::from_secs(5))
            .await
            .unwrap();
        assert!(
            matches!(
                granted,
                goodfetch_engine::politeness::store::DelegationAcquire::Granted { .. }
            ),
            "expected Delegation granted after leave_engine, got {granted:?}"
        );

        // While engine-a holds Delegation, engine-b's heartbeat returns
        // live_engines == 0 AND publishes `recall:engine-a` on `:wakes`.
        let (mut subs, mut events) = store.open_wake_bus().await.unwrap();
        let _ch = subs.subscribe(key).await.unwrap();
        let blocked_hb = store
            .heartbeat(&HeartbeatParams {
                key,
                engine_id: "engine-b",
                heartbeat_ttl: Duration::from_secs(5),
                degraded_max: Duration::from_secs(10),
                timeout: Duration::from_secs(2),
                cap: Some(4),
                acked_share: 0,
                permit_lease: Duration::from_secs(5),
                in_flight_tokens: &["engine-b:1".to_owned()],
            })
            .await
            .unwrap();
        assert_eq!(blocked_hb.live_engines, 0);
        let (_, wake) = tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .expect("heartbeat must publish recall when another engine holds Delegation")
            .unwrap();
        assert_eq!(
            wake,
            goodfetch_engine::politeness::store::WakeEvent::Recall {
                holder: "engine-a".to_owned()
            }
        );
    });
}

/// `SharedPoliteness::store` updates the cached store actor's reported timeout
/// when a later Run sets a longer navigation/`first_byte`/action timeout (issue 241).
///
/// Covers: `story:3-84`, `setting:politeness.store`
#[test]
fn shared_politeness_cache_hit_raises_reported_timeout() {
    let env = TestEnv::new();
    let valkey = Valkey::start(&env);
    goodfetch_test_support::real_time_runtime().block_on(async {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let secrets = secrets_with_env(&env, &owner, "UNUSED_TIMEOUT_PW", "unused");
        let shared = Arc::new(SharedPoliteness::new(SharedPolitenessParts {
            path: env.folder().join("politeness.sqlite"),
            options: PolitenessOptions {
                store_heartbeat_ttl: Duration::from_millis(200),
                store_delegation_ttl: Duration::from_millis(400),
                store_permit_lease: Duration::from_millis(400),
                ..PolitenessOptions::default()
            },
            tables: Vec::new(),
            holder_gone: |_, _| false,
            engine: "shared-timeout-engine".to_owned(),
            clock: Clock::system(),
            secrets,
            owner: owner.child(),
        }));
        let short_layers = Layers {
            user_configuration: layer_values(
                SettingsLayer::UserConfiguration,
                json!({
                    "politeness": {
                        "sharing": "shared",
                        "store": {
                            "namespace": "p23-timeout",
                            "addressing": { "kind": "server", "url": valkey.url() }
                        }
                    },
                    "timeout": { "navigation": 5000 }
                }),
            ),
            ..Layers::default()
        };
        let short_resolved = resolve(&short_layers, Product::Collie, Product::Collie).unwrap();
        let long_layers = Layers {
            user_configuration: layer_values(
                SettingsLayer::UserConfiguration,
                json!({
                    "politeness": {
                        "sharing": "shared",
                        "store": {
                            "namespace": "p23-timeout",
                            "addressing": { "kind": "server", "url": valkey.url() }
                        }
                    },
                    "timeout": { "navigation": 90000 }
                }),
            ),
            ..Layers::default()
        };
        let long_resolved = resolve(&long_layers, Product::Collie, Product::Collie).unwrap();

        let run1 = run_politeness_for(&env, Arc::clone(&shared), "r-short");
        let (p1, mut holder1) = run1.open(&short_resolved).await.unwrap();
        holder1.delegates = false;
        let Taken::Granted(perm1) = p1
            .take("timeout.example", &holder1, ceiling_rule(4), now)
            .await
            .unwrap()
        else {
            panic!("run1 take grants");
        };
        p1.give_back(perm1, ceiling_rule(4), Ending::Done, now)
            .await
            .unwrap();

        let run2 = run_politeness_for(&env, Arc::clone(&shared), "r-long");
        let (_p2, _holder2) = run2.open(&long_resolved).await.unwrap();
        // Poll until a periodic heartbeat reports the raised 90s timeout.
        let check_store = PolitenessStore::connect(&server(&valkey, "p23-timeout"), None)
            .await
            .unwrap();
        let observer_hb = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let hb = check_store
                    .heartbeat(&HeartbeatParams {
                        key: "timeout.example",
                        engine_id: "observer",
                        heartbeat_ttl: Duration::from_secs(5),
                        degraded_max: Duration::from_secs(10),
                        timeout: Duration::from_secs(1),
                        cap: Some(4),
                        acked_share: 0,
                        permit_lease: Duration::from_secs(5),
                        in_flight_tokens: &[],
                    })
                    .await
                    .unwrap();
                if hb.max_timeout_ms == 90_000 {
                    return hb;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("cache-hit Run with 90s timeout must raise StoreActor's reported timeout");
        assert_eq!(
            observer_hb.max_timeout_ms, 90_000,
            "cache-hit Run with 90s timeout must raise StoreActor's reported timeout"
        );

        owner.cancel();
        owner.wait().await;
    });
}

/// Reads one RESP2 array command from `reader`, returning `None` on EOF.
async fn read_resp_array(
    reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
) -> Option<Vec<Vec<u8>>> {
    let mut header = String::new();
    let n = reader.read_line(&mut header).await.ok()?;
    if n == 0 {
        return None;
    }
    let count: usize = header.trim().strip_prefix('*')?.parse().ok()?;
    let mut parts = Vec::with_capacity(count);
    for _ in 0..count {
        let mut len_line = String::new();
        reader.read_line(&mut len_line).await.ok()?;
        let len: usize = len_line.trim().strip_prefix('$')?.parse().ok()?;
        let mut buf = vec![0u8; len + 2];
        reader.read_exact(&mut buf).await.ok()?;
        buf.truncate(len);
        parts.push(buf);
    }
    Some(parts)
}

/// Formats a RESP2 `CLUSTER SLOTS` reply advertising `[0..=16383]` on `127.0.0.1:port`.
fn resp_single_shard_slots(port: u16) -> Vec<u8> {
    format!("*1\r\n*3\r\n:0\r\n:16383\r\n*2\r\n$9\r\n127.0.0.1\r\n:{port}\r\n").into_bytes()
}

#[derive(Default)]
struct StoreNode {
    connections: AtomicU64,
    connected: tokio::sync::Notify,
    loaded_scripts: tokio::sync::Mutex<std::collections::HashSet<String>>,
}

/// Runs a minimal loopback RESP2 cluster node for testing `MOVED` -> `NOSCRIPT`
/// recovery. When `redirect_to` is `Some(port)`, `EVALSHA`/`EVAL` answer
/// `-MOVED 0 127.0.0.1:<port>`; otherwise the node serves scripts from its own
/// SHA1 cache (answering `-NOSCRIPT` on unknown `EVALSHA` and caching on
/// `SCRIPT LOAD` / `EVAL`, matching Valkey).
async fn serve_fake_cluster_node(
    listener: tokio::net::TcpListener,
    advertised_seed_port: u16,
    redirect_to: Option<u16>,
    node: Arc<StoreNode>,
    owner: TaskOwner,
) {
    let token = owner.token().clone();
    loop {
        let accepted = tokio::select! {
            () = token.cancelled() => break,
            res = listener.accept() => res,
        };
        let Ok((socket, _)) = accepted else {
            break;
        };
        node.connections.fetch_add(1, Ordering::Relaxed);
        node.connected.notify_one();
        let node = Arc::clone(&node);
        let conn_token = token.clone();
        owner.spawn(async move {
            let (read_half, mut write_half) = socket.into_split();
            let mut reader = BufReader::new(read_half);
            loop {
                let cmd = tokio::select! {
                    () = conn_token.cancelled() => break,
                    cmd = read_resp_array(&mut reader) => cmd,
                };
                let Some(args) = cmd else {
                    break;
                };
                let verb = args
                    .first()
                    .map(|b| String::from_utf8_lossy(b).to_ascii_uppercase())
                    .unwrap_or_default();
                let reply: Vec<u8> = match verb.as_str() {
                    "PING" => b"+PONG\r\n".to_vec(),
                    "CLUSTER" => resp_single_shard_slots(advertised_seed_port),
                    "SCRIPT" => {
                        let sub = args
                            .get(1)
                            .map(|b| String::from_utf8_lossy(b).to_ascii_uppercase())
                            .unwrap_or_default();
                        if sub == "LOAD" {
                            let source = args
                                .get(2)
                                .map(|b| String::from_utf8_lossy(b).into_owned())
                                .unwrap_or_default();
                            let sha = redis::Script::new(&source).get_hash().to_owned();
                            node.loaded_scripts.lock().await.insert(sha.clone());
                            format!("${}\r\n{sha}\r\n", sha.len()).into_bytes()
                        } else {
                            b"+OK\r\n".to_vec()
                        }
                    }
                    "EVALSHA" => {
                        if let Some(target_port) = redirect_to {
                            format!("-MOVED 0 127.0.0.1:{target_port}\r\n").into_bytes()
                        } else {
                            let sha = args
                                .get(1)
                                .map(|b| String::from_utf8_lossy(b).into_owned())
                                .unwrap_or_default();
                            if node.loaded_scripts.lock().await.contains(&sha) {
                                b"*2\r\n:1\r\n:1\r\n".to_vec()
                            } else {
                                b"-NOSCRIPT No matching script. Please use EVAL.\r\n".to_vec()
                            }
                        }
                    }
                    "EVAL" => {
                        if let Some(target_port) = redirect_to {
                            format!("-MOVED 0 127.0.0.1:{target_port}\r\n").into_bytes()
                        } else {
                            let source = args
                                .get(1)
                                .map(|b| String::from_utf8_lossy(b).into_owned())
                                .unwrap_or_default();
                            let sha = redis::Script::new(&source).get_hash().to_owned();
                            node.loaded_scripts.lock().await.insert(sha);
                            b"*2\r\n:1\r\n:1\r\n".to_vec()
                        }
                    }
                    _ => b"+OK\r\n".to_vec(),
                };
                if write_half.write_all(&reply).await.is_err() {
                    break;
                }
            }
        });
    }
    owner.stop().await;
}

async fn loopback_store(
    owner: &TaskOwner,
) -> (goodfetch_engine::settings::Resolved, Arc<StoreNode>) {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let node = Arc::new(StoreNode::default());
    owner.spawn(serve_fake_cluster_node(
        listener,
        address.port(),
        None,
        Arc::clone(&node),
        owner.child(),
    ));
    (
        precedence_settings(&format!("redis://{address}"), None),
        node,
    )
}

fn password_resolutions(env: &TestEnv, owner: &Arc<TaskOwner>) -> usize {
    AuditLog::of(
        &Home::new(env.home().to_path_buf()),
        None,
        Arc::clone(owner),
    )
    .export()
    .unwrap()
    .iter()
    .filter(|entry| entry.entry.details["reference"] == "env:TEST_VALKEY_PW")
    .count()
}

/// Two Runs opening the same store concurrently resolve its password once
/// and share its command and wake connections.
///
/// Covers: `story:3-83`
#[test]
fn runs_opening_the_same_store_at_once_share_one_connection() {
    const PASSWORD: &str = "fake-store-password";
    let env = TestEnv::new();
    goodfetch_test_support::real_time_runtime().block_on(async {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let (settings, node) = loopback_store(&owner).await;
        let secrets = secrets_with_env(&env, &owner, "TEST_VALKEY_PW", PASSWORD);
        let shared = shared_politeness_for(&env, "politeness.sqlite", "engine", secrets, &owner);
        let first = run_politeness_for(&env, Arc::clone(&shared), "first");
        let second = run_politeness_for(&env, shared, "second");
        let opening = first.open(&settings);
        let joining = second.open(&settings);
        tokio::pin!(opening, joining);

        assert!(futures_util::poll!(&mut opening).is_pending());
        assert!(futures_util::poll!(&mut joining).is_pending());
        tokio::try_join!(opening, joining).unwrap();

        let resolutions = password_resolutions(&env, &owner);
        assert_eq!(resolutions, 1, "both Runs share one password resolution");
        assert_eq!(node.connections.load(Ordering::Relaxed), 2);
        owner.stop().await;
    });
}

/// A Run can hand off its store handle even if a different store finishes
/// opening later. The next Run still shares the live connections.
///
/// Covers: `story:3-83`
#[rstest]
#[case::previous_finishes_first(false)]
#[case::previous_finishes_last(true)]
fn runs_reuse_a_live_store_in_either_opening_order(#[case] previous_finishes_last: bool) {
    let env = TestEnv::new();
    goodfetch_test_support::real_time_runtime().block_on(async {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let (previous, previous_node) = loopback_store(&owner).await;
        let (current, current_node) = loopback_store(&owner).await;
        let secrets = secrets_with_env(&env, &owner, "TEST_VALKEY_PW", "fake-store-password");
        let shared = shared_politeness_for(&env, "politeness.sqlite", "engine", secrets, &owner);
        let old = run_politeness_for(&env, Arc::clone(&shared), "old");
        let first = run_politeness_for(&env, Arc::clone(&shared), "first");
        let second = run_politeness_for(&env, shared, "second");

        // Stop driving the previous open at its first socket until its turn to finish.
        let opening = old.open(&previous);
        tokio::pin!(opening);
        tokio::select! {
            biased;
            () = previous_node.connected.notified() => {}
            result = &mut opening => panic!("previous store finished before accepting: {result:?}"),
        }
        assert_eq!(password_resolutions(&env, &owner), 1);
        let live = if previous_finishes_last {
            let live = first.open(&current).await.unwrap();
            opening.await.unwrap();
            live
        } else {
            opening.await.unwrap();
            first.open(&current).await.unwrap()
        };
        drop(first);
        second.open(&current).await.unwrap();

        let observed = (
            password_resolutions(&env, &owner),
            current_node.connections.load(Ordering::Relaxed),
            previous_node.connections.load(Ordering::Relaxed),
        );
        drop(live);
        owner.stop().await;
        assert_eq!(
            observed,
            (2, 2, 2),
            "passwords, current sockets, previous sockets"
        );
    });
}

/// After all Runs have dropped their handles, only the last store opened
/// stays connected for the next Run.
///
/// Covers: `story:3-83`
#[test]
fn only_the_latest_store_stays_connected_between_runs() {
    let env = TestEnv::new();
    goodfetch_test_support::real_time_runtime().block_on(async {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let (previous, previous_node) = loopback_store(&owner).await;
        let (current, current_node) = loopback_store(&owner).await;
        let secrets = secrets_with_env(&env, &owner, "TEST_VALKEY_PW", "fake-store-password");
        let shared = shared_politeness_for(&env, "politeness.sqlite", "engine", secrets, &owner);
        let run = |id| run_politeness_for(&env, Arc::clone(&shared), id);

        run("first").open(&previous).await.unwrap();
        run("second").open(&current).await.unwrap();
        run("third").open(&current).await.unwrap();
        run("fourth").open(&previous).await.unwrap();

        assert_eq!(current_node.connections.load(Ordering::Relaxed), 2);
        assert_eq!(previous_node.connections.load(Ordering::Relaxed), 4);
        owner.stop().await;
    });
}

/// When a Cluster `EVALSHA` is redirected via `MOVED` to a shard that was
/// absent from the client's cached `CLUSTER SLOTS` view (and therefore skipped
/// by `AllNodes` `SCRIPT LOAD`), `PolitenessStore` falls back to key-routed
/// `EVAL`, populates that shard's script cache, counts one
/// `Row::PolitenessScriptSends`, and serves subsequent calls via `EVALSHA`
/// without returning `StoreError::Unrecognized(Server(NoScript))` (ADRs 0053
/// and 0140).
///
/// Covers: `story:3-83`
#[test]
fn cluster_store_recovers_from_noscript_after_moved_redirect_without_stale_script_load() {
    goodfetch_test_support::real_time_runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let seed_listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let target_listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let seed_port = seed_listener.local_addr().unwrap().port();
        let target_port = target_listener.local_addr().unwrap().port();

        let target = Arc::new(StoreNode::default());

        let seed_owner = owner.child();
        let target_owner = owner.child();
        owner.spawn(serve_fake_cluster_node(
            seed_listener,
            seed_port,
            Some(target_port),
            Arc::new(StoreNode::default()),
            seed_owner,
        ));
        owner.spawn(serve_fake_cluster_node(
            target_listener,
            seed_port,
            None,
            Arc::clone(&target),
            target_owner,
        ));

        let config = PolitenessStoreConfiguration::read(&json!({
            "namespace": "cluster-moved-noscript",
            "addressing": {
                "kind": "cluster",
                "nodes": [format!("redis://127.0.0.1:{seed_port}")],
            },
        }))
        .unwrap();
        let work = CountedWork::default();
        let store = PolitenessStore::connect(&config, None)
            .await
            .unwrap()
            .with_work(work.clone());

        assert!(
            target.loaded_scripts.lock().await.is_empty(),
            "target shard omitted from stale CLUSTER SLOTS must start with an empty script cache"
        );

        let first = store
            .take("redirected.example", "h1", 1, LONG_LEASE)
            .await
            .expect("MOVED + NOSCRIPT must recover via key-routed EVAL");
        assert_eq!(first, Lease::Granted { in_flight: 1 });
        assert_eq!(
            work.read(Row::PolitenessScriptSends),
            1,
            "NOSCRIPT fallback must count exactly one Row::PolitenessScriptSends"
        );
        assert_eq!(
            target.loaded_scripts.lock().await.len(),
            1,
            "EVAL fallback must populate the target shard's script cache"
        );

        let second = store
            .take("redirected.example", "h2", 2, LONG_LEASE)
            .await
            .expect("second call must hit the cached script via EVALSHA");
        assert_eq!(second, Lease::Granted { in_flight: 1 });
        assert_eq!(
            work.read(Row::PolitenessScriptSends),
            1,
            "cached EVALSHA hit must not increment Row::PolitenessScriptSends again"
        );

        owner.cancel();
        owner.wait().await;
    });
}

/// Picks one Politeness key per primary slot range of a 3-primary Valkey Cluster.
#[cfg(target_os = "linux")]
#[expect(
    clippy::disallowed_methods,
    reason = "test inspects CLUSTER SLOTS and CLUSTER KEYSLOT on its Valkey Cluster container"
)]
async fn find_keys_across_cluster_primaries(seed_url: &str, namespace: &str) -> Vec<String> {
    let seed_client = redis::Client::open(seed_url).unwrap();
    let mut seed_conn = seed_client
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let raw_slots: redis::Value = redis::cmd("CLUSTER")
        .arg("SLOTS")
        .query_async(&mut seed_conn)
        .await
        .unwrap();
    let redis::Value::Array(ranges) = raw_slots else {
        panic!("expected CLUSTER SLOTS array, got {raw_slots:?}");
    };
    let mut slot_ranges: Vec<(u16, u16)> = ranges
        .iter()
        .map(|entry| {
            let redis::Value::Array(items) = entry else {
                panic!("expected slot range array");
            };
            let redis::Value::Int(start) = items[0] else {
                panic!("expected slot range start");
            };
            let redis::Value::Int(end) = items[1] else {
                panic!("expected slot range end");
            };
            (u16::try_from(start).unwrap(), u16::try_from(end).unwrap())
        })
        .collect();
    slot_ranges.sort_unstable();
    assert_eq!(slot_ranges.len(), 3, "expected 3 cluster primaries");

    let mut chosen: Vec<Option<String>> = vec![None; 3];
    for candidate_idx in 0u32..1000 {
        let key = format!("shard-{candidate_idx}.example");
        let tagged = format!("{namespace}:politeness:0:{{{key}}}:permits");
        let slot: u16 = redis::cmd("CLUSTER")
            .arg("KEYSLOT")
            .arg(&tagged)
            .query_async(&mut seed_conn)
            .await
            .unwrap();
        for (shard_idx, (start, end)) in slot_ranges.iter().enumerate() {
            if chosen[shard_idx].is_none() && (*start..=*end).contains(&slot) {
                chosen[shard_idx] = Some(key.clone());
            }
        }
        if chosen.iter().all(Option::is_some) {
            break;
        }
    }
    chosen
        .into_iter()
        .map(|k| k.expect("found key for every primary slot range"))
        .collect()
}

/// Flushes the Lua script cache on every primary in a Valkey Cluster container.
#[cfg(target_os = "linux")]
#[expect(
    clippy::disallowed_methods,
    reason = "test runs SCRIPT FLUSH against each primary in its Valkey Cluster container"
)]
async fn flush_cluster_scripts(urls: &[String]) {
    for url in urls {
        let client = redis::Client::open(url.as_str()).unwrap();
        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        redis::cmd("SCRIPT")
            .arg("FLUSH")
            .exec_async(&mut conn)
            .await
            .unwrap();
    }
}

/// Against a real 3-primary Valkey Cluster container on Linux, flushing the
/// script cache across every primary recovers cleanly across keys hashing to
/// all three primaries with zero `NoScript` errors, increments
/// `Row::PolitenessScriptSends` during recovery, and returns to zero
/// additional script sends once each primary caches the scripts again (ADRs
/// 0053 and 0140).
///
/// Covers: `story:3-83`
#[cfg(target_os = "linux")]
#[test]
fn cluster_store_recovers_across_all_primaries_after_script_flush() {
    let env = TestEnv::new();
    let cluster = ValkeyCluster::start(&env);
    goodfetch_test_support::real_time_runtime().block_on(async {
        let urls = cluster.urls();
        let config = PolitenessStoreConfiguration::read(&json!({
            "namespace": "cluster-flush-test",
            "addressing": { "kind": "cluster", "nodes": &urls },
        }))
        .unwrap();
        let work = CountedWork::default();
        let store = PolitenessStore::connect(&config, None)
            .await
            .unwrap()
            .with_work(work.clone());

        let keys_per_primary =
            find_keys_across_cluster_primaries(&urls[0], "cluster-flush-test").await;

        // Warm-up pass: allows startup-gossip EVAL recovery if secondary
        // primaries missed initial SCRIPT LOAD during connect.
        for key in &keys_per_primary {
            let lease = store.take(key, "warmup", 1, LONG_LEASE).await.unwrap();
            assert_eq!(lease, Lease::Granted { in_flight: 1 });
            store.give_back(key, "warmup").await.unwrap();
        }

        // Steady state after warm-up: zero additional script sends across all 3 primaries.
        let sends_before_steady = work.read(Row::PolitenessScriptSends);
        for key in &keys_per_primary {
            let lease = store.take(key, "steady", 1, LONG_LEASE).await.unwrap();
            assert_eq!(lease, Lease::Granted { in_flight: 1 });
            store.give_back(key, "steady").await.unwrap();
        }
        assert_eq!(
            work.read(Row::PolitenessScriptSends),
            sends_before_steady,
            "steady-state Cluster EVALSHA calls must send zero additional scripts"
        );

        let sends_before_flush = work.read(Row::PolitenessScriptSends);
        flush_cluster_scripts(&urls).await;

        // First pass after SCRIPT FLUSH: every primary recovers with zero NoScript errors.
        for key in &keys_per_primary {
            let lease = store.take(key, "after-flush", 1, LONG_LEASE).await.unwrap();
            assert_eq!(lease, Lease::Granted { in_flight: 1 });
            assert!(store.renew(key, "after-flush", LONG_LEASE).await.unwrap());
            store.give_back(key, "after-flush").await.unwrap();
            let paced = store
                .pace(key, Duration::from_millis(200), 0)
                .await
                .unwrap();
            assert_eq!(paced, Pace::Now);
        }
        let sends_after_recovery = work.read(Row::PolitenessScriptSends);
        let expected_sends = u64::try_from(keys_per_primary.len()).unwrap() * 4;
        assert_eq!(
            sends_after_recovery - sends_before_flush,
            expected_sends,
            "NOSCRIPT recovery across all 3 flushed primaries x 4 scripts must count exact Row::PolitenessScriptSends delta"
        );

        // Second pass on all 3 primaries: scripts are cached again, so zero new sends.
        for key in &keys_per_primary {
            let lease = store.take(key, "cached-again", 1, LONG_LEASE).await.unwrap();
            assert_eq!(lease, Lease::Granted { in_flight: 1 });
            assert!(store.renew(key, "cached-again", LONG_LEASE).await.unwrap());
            store.give_back(key, "cached-again").await.unwrap();
            let paced = store
                .pace(key, Duration::from_millis(200), 0)
                .await
                .unwrap();
            assert!(matches!(paced, Pace::Wait(_) | Pace::Now));
        }
        assert_eq!(
            work.read(Row::PolitenessScriptSends),
            sends_after_recovery,
            "post-recovery EVALSHA calls must hit cached scripts on every primary with zero extra sends"
        );
    });
}

/// Non-delegated `Politeness::record_ending` hydrates pre-existing remote store
/// state before applying `ended_store` and saving, so an engine without a
/// Delegation for a redirected/rewritten answering domain never clobbers a
/// longer remote `ready_at` or lowered `ceiling` (Spec #4754 / #4851).
#[test]
fn non_delegated_record_ending_preserves_preexisting_remote_ready_at_and_ceiling() {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    struct ReadyCeiling {
        ready_at_ms: Option<u64>,
        ceiling: Option<u64>,
    }

    #[derive(Default)]
    struct ReadyCeilingMap(std::collections::HashMap<String, ReadyCeiling>);

    impl KeyState for ReadyCeiling {
        type Key = str;
        type Reads = ();
        type Writes = ();
        const DELEGATES: bool = true;
        const STORE_PART: Option<&'static str> = Some("ready_ceiling");

        fn load(_: &rusqlite::Connection, _: &str, (): ()) -> rusqlite::Result<Self> {
            Ok(Self::default())
        }
        fn save(&self, _: &rusqlite::Connection, _: &str, (): &()) -> rusqlite::Result<()> {
            Ok(())
        }
        fn load_from(tables: &MemoryTables, key: &str, (): ()) -> Self {
            tables
                .get::<ReadyCeilingMap>()
                .and_then(|map| map.0.get(key))
                .copied()
                .unwrap_or_default()
        }
        fn save_to(&self, tables: &mut MemoryTables, key: &str, (): &()) {
            tables
                .get_mut::<ReadyCeilingMap>()
                .0
                .insert(key.to_owned(), *self);
        }
        fn forget(tables: &mut MemoryTables, key: &str) {
            tables.get_mut::<ReadyCeilingMap>().0.remove(key);
        }
        fn store_key(key: &str) -> Option<&str> {
            Some(key)
        }
        fn encode_store(&self) -> Option<Vec<u8>> {
            serde_json::to_vec(self).ok()
        }
        fn load_store(bytes: Option<&[u8]>, (): ()) -> Option<Self> {
            Some(
                bytes
                    .and_then(|bytes| serde_json::from_slice(bytes).ok())
                    .unwrap_or_default(),
            )
        }
        fn encode_store_from(tables: &MemoryTables, key: &str) -> Option<Vec<u8>> {
            tables
                .get::<ReadyCeilingMap>()
                .and_then(|map| map.0.get(key))
                .and_then(|state| serde_json::to_vec(state).ok())
        }
        fn decode_store_into(tables: &mut MemoryTables, key: &str, bytes: &[u8]) {
            if let Ok(state) = serde_json::from_slice::<Self>(bytes) {
                tables
                    .get_mut::<ReadyCeilingMap>()
                    .0
                    .insert(key.to_owned(), state);
            }
        }
    }

    struct ReadyCeilingRule;
    impl PermitRule for ReadyCeilingRule {
        type State = ReadyCeiling;
        fn concurrency(&self) -> Option<u64> {
            Some(8)
        }
        fn effective_cap(&self, state: &ReadyCeiling) -> Option<u64> {
            Some(state.ceiling.map_or(8, |c| 8_u64.min(c)))
        }
        fn reads(&self, _: Step) {}
        fn admit(&self, _: &ReadyCeiling, _: u64, _: SystemTime) -> Verdict {
            Verdict::Go
        }
        fn started(&self, _: &mut ReadyCeiling, _: SystemTime) {}
        fn ended(
            &self,
            state: &mut ReadyCeiling,
            _: u64,
            ending: Ending,
            _: SystemTime,
        ) -> (Option<SystemTime>, ()) {
            if let Ending::TooManyRequests(asked) = ending {
                let asked_ms = asked
                    .and_then(|at| at.duration_since(SystemTime::UNIX_EPOCH).ok())
                    .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
                state.ready_at_ms = match (state.ready_at_ms, asked_ms) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                };
                let base = state.ceiling.unwrap_or(8);
                state.ceiling = Some((base / 2).max(1));
            }
            let ready = state
                .ready_at_ms
                .map(|ms| SystemTime::UNIX_EPOCH + Duration::from_millis(ms));
            (ready, ())
        }
    }

    let env = TestEnv::new();
    let valkey = Valkey::start(&env);
    goodfetch_test_support::real_time_runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let cfg = server(&valkey, "record-ending-hydrate");
        let store_b = PolitenessStore::connect(&cfg, None).await.unwrap();
        let store_a = PolitenessStore::connect(&cfg, None).await.unwrap();
        let politeness_a = Politeness::open_store(
            store_a,
            &PolitenessOptions::default(),
            "engine-a".to_owned(),
            Clock::system(),
            &owner,
        )
        .await
        .unwrap();

        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let remote_hold = now + Duration::from_mins(20);
        let remote_hold_ms = u64::try_from(
            remote_hold
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap();
        let pre_existing = ReadyCeiling {
            ready_at_ms: Some(remote_hold_ms),
            ceiling: Some(2),
        };
        store_b
            .save_state(
                "answering.test",
                Duration::from_secs(600),
                "ready_ceiling",
                &serde_json::to_vec(&pre_existing).unwrap(),
            )
            .await
            .unwrap();

        // Engine A holds no Delegation for `answering.test` and records a much
        // shorter 2s Retry-After: it must hydrate remote state first, preserving
        // the 20m `ready_at` and lowering ceiling from 2 -> 1 (not resetting to 4).
        let rule = SharedRule::new(ReadyCeilingRule);
        let returned = politeness_a
            .record_ending(
                "answering.test",
                rule.clone(),
                Ending::TooManyRequests(Some(now + Duration::from_secs(2))),
                now,
            )
            .await
            .unwrap();
        assert_eq!(returned, Some(remote_hold));

        let saved_bytes = store_b
            .load_state("answering.test", "ready_ceiling")
            .await
            .unwrap()
            .expect("merged state must be saved in store");
        let saved: ReadyCeiling = serde_json::from_slice(&saved_bytes).unwrap();
        assert_eq!(saved.ready_at_ms, Some(remote_hold_ms));
        assert_eq!(saved.ceiling, Some(1));

        // Now expire/delete the remote state in Valkey while Engine A still has
        // stale `ready_at = 20m, ceiling = 1` cached in `self.tables`. Recording
        // a fresh 5s Retry-After must clear the stale local entry on `Ok(None)`
        // rather than reusing the expired 20m hold and ceiling 1 (F6, #4851).
        delete_remote_state(&valkey, "record-ending-hydrate", "answering.test").await;
        assert!(
            store_b
                .load_state("answering.test", "ready_ceiling")
                .await
                .unwrap()
                .is_none(),
            "remote state must be absent after expiry/deletion"
        );

        let short_hold = now + Duration::from_secs(5);
        let short_hold_ms = u64::try_from(
            short_hold
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap();
        let returned_after_expiry = politeness_a
            .record_ending(
                "answering.test",
                rule,
                Ending::TooManyRequests(Some(short_hold)),
                now,
            )
            .await
            .unwrap();
        assert_eq!(
            returned_after_expiry,
            Some(short_hold),
            "expired remote state must clear stale local 20m hold"
        );
        let saved_after_expiry = store_b
            .load_state("answering.test", "ready_ceiling")
            .await
            .unwrap()
            .expect("fresh state must be saved after expiry");
        let saved_fresh: ReadyCeiling = serde_json::from_slice(&saved_after_expiry).unwrap();
        assert_eq!(saved_fresh.ready_at_ms, Some(short_hold_ms));
        assert_eq!(
            saved_fresh.ceiling,
            Some(4),
            "expired remote state must reset ceiling from default 8 -> 4 instead of keeping stale 1"
        );

        owner.stop().await;
    });
}

/// When a store Delegation expires locally during an outage (ADR 0053), the
/// coordinator retains `MemoryTables` state (so learned halving/backoff keeps
/// bounding degraded admission) and promotes in-flight delegated Permits into
/// `degraded_permits` so their subsequent `give_back` settles locally, wakes
/// local waiters, and frees room without contacting the unreachable store
/// (#5110).
///
/// Covers: `story:3-84`
#[test]
fn degraded_delegation_expiry_preserves_rule_state_and_settles_promoted_permit_locally() {
    let env = TestEnv::new();
    let valkey = Valkey::start_tcp(&env);
    let toxiproxy = Toxiproxy::start(&env).unwrap();
    let proxy = toxiproxy
        .proxy(
            "degraded-expiry-proxy",
            valkey.addr().unwrap(),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
        )
        .unwrap();

    goodfetch_test_support::real_time_runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let config = PolitenessStoreConfiguration::read(&json!({
            "namespace": "degraded-expiry",
            "addressing": { "kind": "server", "url": format!("redis://{proxy}") },
        }))
        .unwrap();
        let options = PolitenessOptions {
            store_delegation_ttl: Duration::from_millis(1_200),
            store_permit_lease: Duration::from_millis(1_200),
            store_heartbeat_ttl: Duration::from_millis(900),
            store_request_timeout: Duration::from_millis(200),
            store_degraded_max: Duration::from_millis(6_000),
            store_reconnect_initial: Duration::from_millis(100),
            ..PolitenessOptions::default()
        };
        let store = PolitenessStore::connect(&config, None)
            .await
            .unwrap()
            .with_command_timeout(Duration::from_millis(800));
        let politeness = Politeness::open_store(
            store,
            &options,
            "engine-a".to_owned(),
            Clock::system(),
            &owner,
        )
        .await
        .unwrap();
        let mut degraded = politeness.store_degraded();
        let mut wakes = politeness.wakes();
        let holder = test_holder(&env, "run-a", true);
        let waiter = test_holder(&env, "run-waiter", true);
        let rule = ceiling_rule(4);
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);

        // Acquire a live Delegation at cap 4 and learn a halved ceiling of 2
        // via 429 while keeping `p1` in flight across the outage and expiry.
        let mut held = Vec::new();
        for _ in 0..4 {
            let Taken::Granted(permit) = politeness
                .take("halved.example", &holder, rule.clone(), now)
                .await
                .unwrap()
            else {
                panic!("delegated take within cap 4 must grant");
            };
            held.push(permit);
        }
        let p4 = held.pop().unwrap();
        let p3 = held.pop().unwrap();
        let p2 = held.pop().unwrap();
        let p1 = held.pop().unwrap();
        politeness
            .give_back(p4, rule.clone(), Ending::TooManyRequests(None), now)
            .await
            .unwrap();
        politeness
            .give_back(p3, rule.clone(), Ending::Done, now)
            .await
            .unwrap();
        politeness
            .give_back(p2, rule.clone(), Ending::Done, now)
            .await
            .unwrap();

        // Cut off Valkey while `p1` is still in flight and ceiling == 2.
        toxiproxy.cut("degraded-expiry-proxy").unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while !degraded.borrow().degraded {
                degraded.changed().await.unwrap();
            }
        })
        .await
        .expect("engine enters degraded mode on Toxiproxy cut");
        let degraded_at = Clock::system().now();

        // Wait past local Delegation expiry; `p1` must promote into
        // `degraded_permits` and `MemoryTables` must retain `ceiling == 2`.
        Clock::system()
            .sleep_until(degraded_at + options.store_delegation_ttl + Duration::from_millis(100))
            .await;

        let d2 = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match politeness
                    .take("halved.example", &holder, rule.clone(), now)
                    .await
                    .unwrap()
                {
                    Taken::Granted(permit) => return permit,
                    Taken::Wait(Some(_)) => {
                        assert!(
                            !degraded.borrow().admission_stopped,
                            "degraded_max elapsed before degraded admission opened"
                        );
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                    other => panic!("expected degraded grant for slot 2/2, got {other:?}"),
                }
            }
        })
        .await
        .expect("degraded slot 2/2 granted after expiry + drain");

        // With `p1` (promoted) + `d2` (degraded) = 2 in flight and preserved
        // `ceiling == 2` (NOT forgotten back to 4), a 3rd take must wait.
        assert_eq!(
            politeness
                .take("halved.example", &waiter, rule.clone(), now)
                .await
                .unwrap(),
            Taken::Wait(None),
            "preserved MemoryTables ceiling=2 must block a 3rd permit while promoted p1 + d2 are in flight"
        );

        // Returning the promoted delegated permit `p1` while still cut off
        // must settle locally via `degraded_permits`, wake `run-waiter`, and
        // free its slot for a new degraded take.
        politeness
            .give_back(p1, rule.clone(), Ending::Done, now)
            .await
            .unwrap();
        let woken = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let wake = wakes.recv().await.unwrap();
                if wake.key == "halved.example" && wake.run_id == "run-waiter" {
                    return wake;
                }
            }
        })
        .await
        .expect("local degraded give_back wakes waiting Run");
        assert_eq!(woken.run_id, "run-waiter");

        let Taken::Granted(d3) = politeness
            .take("halved.example", &waiter, rule.clone(), now)
            .await
            .unwrap()
        else {
            panic!("waiter must take the slot freed by promoted permit p1");
        };
        politeness
            .give_back(d2, rule.clone(), Ending::Done, now)
            .await
            .unwrap();
        politeness
            .give_back(d3, rule, Ending::Done, now)
            .await
            .unwrap();

        owner.cancel();
        owner.wait().await;
    });
}

/// If `release_delegation` encounters `StoreError::Unreachable` (for example
/// when `stop_waiting` triggers an idle Delegation release right as the store
/// link cuts off), the live Delegation stays intact in the coordinator while
/// the actor enters degraded mode, so subsequent takes within the Delegation's
/// remaining TTL still grant immediately without waiting for degraded drain
/// (#5110).
///
/// Covers: `story:3-84`
#[test]
fn unreachable_release_delegation_keeps_live_delegation_intact_while_entering_degraded() {
    let env = TestEnv::new();
    let valkey = Valkey::start_tcp(&env);
    let toxiproxy = Toxiproxy::start(&env).unwrap();
    let proxy = toxiproxy
        .proxy(
            "release-unreachable-proxy",
            valkey.addr().unwrap(),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
        )
        .unwrap();

    goodfetch_test_support::real_time_runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let config = PolitenessStoreConfiguration::read(&json!({
            "namespace": "release-unreachable",
            "addressing": { "kind": "server", "url": format!("redis://{proxy}") },
        }))
        .unwrap();
        let work = CountedWork::default();
        let options = PolitenessOptions {
            work: work.clone(),
            store_delegation_ttl: Duration::from_secs(5),
            store_permit_lease: Duration::from_secs(5),
            store_heartbeat_ttl: Duration::from_secs(4),
            // Long request timeout guarantees degraded fallback would return
            // `Taken::Wait(Some(_))` if the Delegation had been dropped.
            store_request_timeout: Duration::from_secs(2),
            store_degraded_max: Duration::from_secs(10),
            store_reconnect_initial: Duration::from_secs(2),
            ..PolitenessOptions::default()
        };
        let store = PolitenessStore::connect(&config, None)
            .await
            .unwrap()
            .with_command_timeout(Duration::from_millis(500));
        let politeness = Politeness::open_store(
            store,
            &options,
            "engine-a".to_owned(),
            Clock::system(),
            &owner,
        )
        .await
        .unwrap();
        let holder = test_holder(&env, "run-a", true);
        let rule = ceiling_rule(2);
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);

        let Taken::Granted(p1) = politeness
            .take("keep-live.example", &holder, rule.clone(), now)
            .await
            .unwrap()
        else {
            panic!("initial delegated take must grant");
        };
        politeness
            .give_back(p1, rule.clone(), Ending::Done, now)
            .await
            .unwrap();
        assert_eq!(work.read(Row::PolitenessRunTransactions), 0);

        // Partition Valkey without closing existing TCP sockets so pub/sub does
        // not synchronously EOF into degraded mode before `stop_waiting` drives
        // `release_delegation` into `StoreError::Unreachable`.
        toxiproxy.partition("release-unreachable-proxy").unwrap();
        politeness.stop_waiting(&holder, now).await.unwrap();
        assert_eq!(
            work.read(Row::PolitenessRunTransactions),
            1,
            "stop_waiting must execute release_delegation rather than skipping while already degraded"
        );
        let degraded = politeness.store_degraded().borrow().clone();
        assert!(
            degraded.degraded,
            "unreachable release_delegation must transition actor into degraded mode"
        );
        assert_eq!(
            degraded.reason.as_deref(),
            Some("the Politeness store is unreachable"),
            "degradation must come from release_delegation's StoreError::Unreachable, not a pub/sub drop"
        );

        // The live Delegation must still be intact and serve immediately rather
        // than falling into degraded drain (`Taken::Wait(Some(_))`).
        let Taken::Granted(p2) = politeness
            .take("keep-live.example", &holder, rule.clone(), now)
            .await
            .unwrap()
        else {
            panic!("live Delegation preserved across unreachable release must grant immediately");
        };
        politeness
            .give_back(p2, rule, Ending::Done, now)
            .await
            .unwrap();

        owner.cancel();
        owner.wait().await;
    });
}

/// Cross-adapter Delegation parity suite (Spec #5108 / #5111, ADR 0129):
/// exercises the shared `DelegationCoordinator` invariants identically through
/// the public `Politeness` interface on both the SQLite file adapter
/// (`Politeness::open`) and the Valkey/Redis store adapter
/// (`Politeness::open_store`).
mod delegation_parity {
    use std::collections::HashMap;
    use std::time::{Duration, SystemTime};

    use goodfetch_counted_work::{CountedWork, Row};
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::politeness::store::PolitenessStore;
    use goodfetch_engine::politeness::{
        Ending, Hold, Holder, KeyState, MemoryTables, Permit, PermitRule, Politeness,
        PolitenessOptions, PolitenessTables, SharedRule, Step, Taken, Verdict, Wake,
    };
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::home::POLITENESS_FILE;
    use goodfetch_test_support::{TestEnv, Valkey};
    use rstest::rstest;
    use rusqlite::{Connection, OptionalExtension as _};
    use tokio::sync::broadcast;

    use super::server;

    #[derive(Clone, Copy, Debug)]
    enum ParityAdapter {
        File,
        Store,
    }

    const PARITY_TABLES: PolitenessTables = PolitenessTables {
        name: "test-delegation-parity",
        statements: &[
            "CREATE TABLE IF NOT EXISTS test_delegation_parity (key TEXT NOT NULL PRIMARY KEY, last_start_ms INTEGER, ready_at_ms INTEGER, note INTEGER, crawl_delay_ms INTEGER) STRICT",
        ],
        prepared: &[
            "SELECT last_start_ms, ready_at_ms, note, crawl_delay_ms FROM test_delegation_parity WHERE key = ?1",
            "INSERT OR REPLACE INTO test_delegation_parity (key, last_start_ms, ready_at_ms, note, crawl_delay_ms) VALUES (?1, ?2, ?3, ?4, ?5)",
        ],
    };

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    struct ParityState {
        last_start_ms: Option<i64>,
        ready_at_ms: Option<i64>,
        note: Option<i64>,
        crawl_delay_ms: Option<i64>,
    }

    #[derive(Clone, Copy, Debug, Default)]
    struct ParityWrites {
        state: bool,
        asked: bool,
    }

    impl ParityWrites {
        const NONE: Self = Self {
            state: false,
            asked: false,
        };
        const STATE: Self = Self {
            state: true,
            asked: false,
        };
        const ASKED: Self = Self {
            state: true,
            asked: true,
        };
    }

    #[derive(Default)]
    struct ParityMap(HashMap<String, ParityState>);

    impl KeyState for ParityState {
        type Key = str;
        type Reads = ();
        type Writes = ParityWrites;

        const DELEGATES: bool = true;
        const STORE_PART: Option<&'static str> = Some("parity_state");

        fn load(connection: &Connection, key: &str, (): ()) -> rusqlite::Result<Self> {
            Ok(connection
                .prepare_cached(
                    "SELECT last_start_ms, ready_at_ms, note, crawl_delay_ms FROM test_delegation_parity WHERE key = ?1",
                )?
                .query_row([key], |row| {
                    Ok(Self {
                        last_start_ms: row.get(0)?,
                        ready_at_ms: row.get(1)?,
                        note: row.get(2)?,
                        crawl_delay_ms: row.get(3)?,
                    })
                })
                .optional()?
                .unwrap_or_default())
        }

        fn save(
            &self,
            connection: &Connection,
            key: &str,
            writes: &ParityWrites,
        ) -> rusqlite::Result<()> {
            if writes.state || writes.asked {
                connection
                    .prepare_cached(
                        "INSERT OR REPLACE INTO test_delegation_parity (key, last_start_ms, ready_at_ms, note, crawl_delay_ms) VALUES (?1, ?2, ?3, ?4, ?5)",
                    )?
                    .execute((
                        key,
                        self.last_start_ms,
                        self.ready_at_ms,
                        self.note,
                        self.crawl_delay_ms,
                    ))?;
            }
            Ok(())
        }

        fn load_from(tables: &MemoryTables, key: &str, (): ()) -> Self {
            tables
                .get::<ParityMap>()
                .and_then(|map| map.0.get(key).copied())
                .unwrap_or_default()
        }

        fn save_to(&self, tables: &mut MemoryTables, key: &str, writes: &ParityWrites) {
            if writes.state || writes.asked {
                tables
                    .get_mut::<ParityMap>()
                    .0
                    .insert(key.to_owned(), *self);
            }
        }

        fn delegated_under(key: &str) -> Option<&str> {
            Some(key)
        }

        fn asked(writes: &ParityWrites) -> bool {
            writes.asked
        }

        fn delegate(
            connection: &Connection,
            key: &str,
            tables: &mut MemoryTables,
        ) -> rusqlite::Result<()> {
            let state = Self::load(connection, key, ())?;
            if state != Self::default() {
                tables
                    .get_mut::<ParityMap>()
                    .0
                    .insert(key.to_owned(), state);
            }
            Ok(())
        }

        fn write_back(
            tables: &MemoryTables,
            key: &str,
            connection: &Connection,
        ) -> rusqlite::Result<()> {
            if let Some(state) = tables.get::<ParityMap>().and_then(|map| map.0.get(key)) {
                state.save(connection, key, &ParityWrites::STATE)?;
            }
            Ok(())
        }

        fn forget(tables: &mut MemoryTables, key: &str) {
            tables.get_mut::<ParityMap>().0.remove(key);
        }

        fn store_key(key: &str) -> Option<&str> {
            Some(key)
        }

        fn encode_store(&self) -> Option<Vec<u8>> {
            (*self != Self::default()).then(|| serde_json::to_vec(self).unwrap())
        }

        fn load_store(bytes: Option<&[u8]>, (): ()) -> Option<Self> {
            Some(
                bytes
                    .and_then(|raw| serde_json::from_slice(raw).ok())
                    .unwrap_or_default(),
            )
        }

        fn encode_store_from(tables: &MemoryTables, key: &str) -> Option<Vec<u8>> {
            tables
                .get::<ParityMap>()
                .and_then(|map| map.0.get(key))
                .and_then(Self::encode_store)
        }

        fn decode_store_into(tables: &mut MemoryTables, key: &str, bytes: &[u8]) {
            if let Ok(state) = serde_json::from_slice::<Self>(bytes) {
                tables
                    .get_mut::<ParityMap>()
                    .0
                    .insert(key.to_owned(), state);
            }
        }
    }

    struct ParityRule {
        cap: u64,
        delay: Duration,
    }

    impl PermitRule for ParityRule {
        type State = ParityState;

        fn concurrency(&self) -> Option<u64> {
            Some(self.cap)
        }

        fn reads(&self, _: Step) {}

        fn admit(&self, state: &ParityState, in_flight: u64, now: SystemTime) -> Verdict {
            if let Some(ready_ms) = state.ready_at_ms {
                let ready = from_ms(ready_ms);
                if ready > now {
                    return Verdict::Until(ready, Hold::BackOff);
                }
            }
            if !self.delay.is_zero()
                && let Some(last_ms) = state.last_start_ms
            {
                let ready = from_ms(last_ms) + self.delay;
                if ready > now {
                    return Verdict::Until(ready, Hold::Delay);
                }
            }
            if in_flight >= self.cap {
                Verdict::Busy
            } else {
                Verdict::Go
            }
        }

        fn started(&self, state: &mut ParityState, now: SystemTime) -> ParityWrites {
            state.last_start_ms = Some(to_ms(now));
            ParityWrites::STATE
        }

        fn ended(
            &self,
            state: &mut ParityState,
            _: u64,
            ending: Ending,
            _: SystemTime,
        ) -> (Option<SystemTime>, ParityWrites) {
            let asked_until = match ending {
                Ending::Done | Ending::BackOff(None) | Ending::TooManyRequests(None) => None,
                Ending::BackOff(Some(until))
                | Ending::TooManyRequests(Some(until))
                | Ending::Until(until) => Some(until),
            };
            let Some(until) = asked_until else {
                return (None, ParityWrites::NONE);
            };
            let until_ms = to_ms(until);
            let merged = state
                .ready_at_ms
                .map_or(until_ms, |prev| prev.max(until_ms));
            state.ready_at_ms = Some(merged);
            (Some(from_ms(merged)), ParityWrites::ASKED)
        }
    }

    fn parity_rule(cap: u64, delay: Duration) -> SharedRule {
        SharedRule::new(ParityRule { cap, delay })
    }

    fn at(seconds: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000 + seconds)
    }

    fn to_ms(moment: SystemTime) -> i64 {
        i64::try_from(
            moment
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap()
    }

    fn from_ms(ms: i64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_millis(u64::try_from(ms).unwrap())
    }

    fn parity_holder(env: &TestEnv, run_id: &str, delegates: bool) -> Holder {
        Holder {
            run_id: run_id.to_owned(),
            epoch: 1,
            run_folder: env.folder().join(run_id),
            delegates,
        }
    }

    fn granted(taken: Taken) -> Permit {
        match taken {
            Taken::Granted(permit) => permit,
            other => panic!("expected Taken::Granted, got {other:?}"),
        }
    }

    async fn read_state(politeness: &Politeness, key: &str) -> ParityState {
        politeness
            .change::<ParityState, _, _, _>(key.to_owned(), (), |state| {
                (*state, ParityWrites::NONE)
            })
            .await
            .unwrap()
    }

    async fn wait_for_wake(wakes: &mut broadcast::Receiver<Wake>, run_id: &str, key: &str) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let wake = wakes.recv().await.unwrap();
                if wake.run_id == run_id && wake.key == key {
                    return;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for wake {run_id}@{key}"));
    }

    async fn open_engine(
        adapter: ParityAdapter,
        env: &TestEnv,
        valkey: Option<&Valkey>,
        namespace: &str,
        engine_name: &str,
        work: &CountedWork,
        owner: &TaskOwner,
    ) -> Politeness {
        let options = PolitenessOptions {
            work: work.clone(),
            ..PolitenessOptions::default()
        };
        match adapter {
            ParityAdapter::File => Politeness::open(
                env.home().join(POLITENESS_FILE),
                &options,
                vec![PARITY_TABLES],
                |_, _| false,
                engine_name.to_owned(),
                owner,
            )
            .await
            .unwrap(),
            ParityAdapter::Store => {
                let config = server(valkey.unwrap(), namespace);
                let store = PolitenessStore::connect(&config, None).await.unwrap();
                Politeness::open_store(
                    store,
                    &options,
                    engine_name.to_owned(),
                    Clock::system(),
                    owner,
                )
                .await
                .unwrap()
            }
        }
    }

    /// Mixed `politeness.delegation: true` and `politeness.delegation: false`
    /// Runs on one Engine share the live Delegation's cap and delay in memory
    /// with zero backing-store Permit transactions (`E6.transactions == 0`).
    #[rstest]
    #[case::file(ParityAdapter::File)]
    #[case::store(ParityAdapter::Store)]
    fn mixed_delegating_and_non_delegating_runs_share_live_delegation_cap_and_delay(
        #[case] adapter: ParityAdapter,
    ) {
        let env = TestEnv::new();
        let valkey = matches!(adapter, ParityAdapter::Store).then(|| Valkey::start(&env));
        goodfetch_test_support::real_time_runtime().block_on(async {
            let owner = TaskOwner::root(BlockingPolicy::Inline);
            let work = CountedWork::default();
            let engine = open_engine(
                adapter,
                &env,
                valkey.as_ref(),
                "parity-mixed",
                "engine-a",
                &work,
                &owner,
            )
            .await;
            let mut wakes = engine.wakes();
            let delegating = parity_holder(&env, "run-delegating", true);
            let non_delegating = parity_holder(&env, "run-non-delegating", false);
            let delay = Duration::from_secs(10);
            let rule = parity_rule(2, delay);

            let p1 = granted(
                engine
                    .take("mixed.test", &delegating, rule.clone(), at(0))
                    .await
                    .unwrap(),
            );
            assert_eq!(work.read(Row::PolitenessDelegations), 1);
            assert_eq!(work.read(Row::PolitenessTransactions), 0);

            // Non-delegating Run joins the live Delegation: obeys the 10s delay
            // from `p1`'s start with zero backing-store Permit transactions.
            let delayed = engine
                .take("mixed.test", &non_delegating, rule.clone(), at(1))
                .await
                .unwrap();
            assert_eq!(delayed, Taken::Wait(Some((at(0) + delay, Hold::Delay))));
            assert_eq!(work.read(Row::PolitenessTransactions), 0);

            // Once delay elapses, non-delegating Run takes slot 2/2 in memory.
            let p2 = granted(
                engine
                    .take("mixed.test", &non_delegating, rule.clone(), at(10))
                    .await
                    .unwrap(),
            );
            assert_eq!(work.read(Row::PolitenessTransactions), 0);

            // Past delay again, cap 2 holds the non-delegating Run as Busy.
            let at_cap = engine
                .take("mixed.test", &non_delegating, rule.clone(), at(20))
                .await
                .unwrap();
            assert_eq!(at_cap, Taken::Wait(None));
            assert_eq!(work.read(Row::PolitenessTransactions), 0);

            // Giving back `p1` wakes the non-delegating Run locally and frees slot 2/2.
            engine
                .give_back(p1, rule.clone(), Ending::Done, at(21))
                .await
                .unwrap();
            wait_for_wake(&mut wakes, "run-non-delegating", "mixed.test").await;
            let p3 = granted(
                engine
                    .take("mixed.test", &non_delegating, rule.clone(), at(21))
                    .await
                    .unwrap(),
            );
            engine
                .give_back(p2, rule.clone(), Ending::Done, at(22))
                .await
                .unwrap();
            engine
                .give_back(p3, rule, Ending::Done, at(22))
                .await
                .unwrap();

            assert_eq!(work.read(Row::PolitenessDelegations), 1);
            assert_eq!(work.read(Row::PolitenessTransactions), 0);

            drop(engine);
            owner.stop().await;
        });
    }

    /// Delegated `Politeness::record_ending` leaves `in_flight` unchanged,
    /// incurs zero transactions for `Ending::Done`, and immediately writes
    /// non-`Done` site asks on `E6.origin_transactions` so another Engine
    /// observes the hold while the Delegation stays live.
    #[rstest]
    #[case::file(ParityAdapter::File)]
    #[case::store(ParityAdapter::Store)]
    fn delegated_record_ending_persists_non_done_immediately_without_decrementing_in_flight(
        #[case] adapter: ParityAdapter,
    ) {
        let env = TestEnv::new();
        let valkey = matches!(adapter, ParityAdapter::Store).then(|| Valkey::start(&env));
        goodfetch_test_support::real_time_runtime().block_on(async {
            let owner = TaskOwner::root(BlockingPolicy::Inline);
            let work_a = CountedWork::default();
            let work_b = CountedWork::default();
            let engine_a = open_engine(
                adapter,
                &env,
                valkey.as_ref(),
                "parity-record-ending",
                "engine-a",
                &work_a,
                &owner,
            )
            .await;
            let engine_b = open_engine(
                adapter,
                &env,
                valkey.as_ref(),
                "parity-record-ending",
                "engine-b",
                &work_b,
                &owner,
            )
            .await;
            let run_a = parity_holder(&env, "run-a", true);
            let rule = parity_rule(1, Duration::ZERO);

            let p1 = granted(
                engine_a
                    .take("ending.test", &run_a, rule.clone(), at(0))
                    .await
                    .unwrap(),
            );
            assert_eq!(work_a.read(Row::PolitenessDelegations), 1);
            assert_eq!(work_a.read(Row::PolitenessTransactions), 0);
            assert_eq!(work_a.read(Row::PolitenessOriginTransactions), 0);

            // `Ending::Done` writes nothing and does not decrement `in_flight`.
            let done_ready = engine_a
                .record_ending("ending.test", rule.clone(), Ending::Done, at(1))
                .await
                .unwrap();
            assert_eq!(done_ready, None);
            assert_eq!(work_a.read(Row::PolitenessOriginTransactions), 0);
            assert_eq!(work_a.read(Row::PolitenessTransactions), 0);
            assert_eq!(
                engine_a
                    .take_beside("ending.test", &run_a, rule.clone(), at(1))
                    .await
                    .unwrap(),
                Taken::Wait(None),
                "Done record_ending must not decrement in_flight"
            );
            assert_eq!(read_state(&engine_b, "ending.test").await.ready_at_ms, None);

            // Non-`Done` updates in-memory state, persists immediately on
            // `E6.origin_transactions`, keeps `in_flight == 1`, and is visible
            // to Engine B while Engine A's Delegation remains live.
            let hold_until = at(60);
            let hold_ready = engine_a
                .record_ending(
                    "ending.test",
                    rule.clone(),
                    Ending::TooManyRequests(Some(hold_until)),
                    at(2),
                )
                .await
                .unwrap();
            assert_eq!(hold_ready, Some(hold_until));
            assert_eq!(work_a.read(Row::PolitenessOriginTransactions), 1);
            assert_eq!(work_a.read(Row::PolitenessTransactions), 0);

            assert_eq!(
                engine_a
                    .take_beside("ending.test", &run_a, rule.clone(), at(3))
                    .await
                    .unwrap(),
                Taken::Wait(Some((hold_until, Hold::BackOff))),
                "in-memory Delegation state must reflect recorded hold"
            );
            assert_eq!(
                engine_a
                    .take_beside("ending.test", &run_a, rule.clone(), at(61))
                    .await
                    .unwrap(),
                Taken::Wait(None),
                "non-Done record_ending must not decrement in_flight"
            );
            assert_eq!(
                read_state(&engine_b, "ending.test").await.ready_at_ms,
                Some(to_ms(hold_until)),
                "Engine B must observe persisted hold while Engine A's Delegation stays live"
            );

            // Engine A's Delegation is still live: returning `p1` and taking a
            // fresh Permit after the hold both incur zero Permit transactions.
            engine_a
                .give_back(p1, rule.clone(), Ending::Done, at(61))
                .await
                .unwrap();
            let p2 = granted(
                engine_a
                    .take("ending.test", &run_a, rule.clone(), at(62))
                    .await
                    .unwrap(),
            );
            engine_a
                .give_back(p2, rule, Ending::Done, at(63))
                .await
                .unwrap();
            assert_eq!(work_a.read(Row::PolitenessDelegations), 1);
            assert_eq!(work_a.read(Row::PolitenessTransactions), 0);
            assert_eq!(work_a.read(Row::PolitenessOriginTransactions), 1);

            drop(engine_a);
            drop(engine_b);
            owner.stop().await;
        });
    }

    /// `Politeness::stop_waiting` with an in-flight delegated Permit and a
    /// local waiter withdraws the waiter without releasing the Delegation
    /// early; the final `give_back` releases the now-idle Delegation, writes
    /// its state back, emits no wake for the stopped Run, and lets Engine B
    /// delegate cleanly.
    #[rstest]
    #[case::file(ParityAdapter::File)]
    #[case::store(ParityAdapter::Store)]
    fn stop_waiting_defers_idle_delegation_release_until_final_permit_returns(
        #[case] adapter: ParityAdapter,
    ) {
        let env = TestEnv::new();
        let valkey = matches!(adapter, ParityAdapter::Store).then(|| Valkey::start(&env));
        goodfetch_test_support::real_time_runtime().block_on(async {
            let owner = TaskOwner::root(BlockingPolicy::Inline);
            let work_a = CountedWork::default();
            let work_b = CountedWork::default();
            let engine_a = open_engine(
                adapter,
                &env,
                valkey.as_ref(),
                "parity-stop-waiting",
                "engine-a",
                &work_a,
                &owner,
            )
            .await;
            let engine_b = open_engine(
                adapter,
                &env,
                valkey.as_ref(),
                "parity-stop-waiting",
                "engine-b",
                &work_b,
                &owner,
            )
            .await;
            let mut wakes_a = engine_a.wakes();
            let run_a = parity_holder(&env, "run-a", true);
            let run_b = parity_holder(&env, "run-b", true);
            let rule = parity_rule(1, Duration::ZERO);

            let p1 = granted(
                engine_a
                    .take("stop.test", &run_a, rule.clone(), at(0))
                    .await
                    .unwrap(),
            );
            // Store non-ask state only in Engine A's delegated memory.
            engine_a
                .change::<ParityState, _, _, _>("stop.test", (), |state| {
                    state.note = Some(42);
                    ((), ParityWrites::STATE)
                })
                .await
                .unwrap();
            assert_eq!(read_state(&engine_b, "stop.test").await.note, None);

            // Register `run-a` as a local waiter while `p1` is still in flight.
            assert_eq!(
                engine_a
                    .take("stop.test", &run_a, rule.clone(), at(1))
                    .await
                    .unwrap(),
                Taken::Wait(None)
            );

            // Stopping `run-a` withdraws its waiter without releasing the
            // Delegation early while `p1` remains in flight.
            engine_a.stop_waiting(&run_a, at(2)).await.unwrap();
            assert_eq!(
                read_state(&engine_b, "stop.test").await.note,
                None,
                "delegated state must not be written back early while p1 is still in flight"
            );
            assert_eq!(
                read_state(&engine_a, "stop.test").await.note,
                Some(42),
                "live Delegation must remain intact in Engine A's memory"
            );

            // Final `give_back` releases the now-idle Delegation, writes state
            // back to the backing store, and emits no wake for stopped `run-a`.
            engine_a
                .give_back(p1, rule.clone(), Ending::Done, at(3))
                .await
                .unwrap();
            assert!(
                wakes_a.try_recv().is_err(),
                "stopped Run must not receive a wake when its final Permit returns"
            );
            assert_eq!(work_a.read(Row::PolitenessTransactions), 0);

            let persisted = read_state(&engine_b, "stop.test").await;
            assert_eq!(persisted.note, Some(42));
            assert_eq!(persisted.last_start_ms, Some(to_ms(at(0))));

            // Engine B can now acquire a clean Delegation with zero Permit tx.
            let tx_before_b_take = work_b.read(Row::PolitenessTransactions);
            let pb = granted(
                engine_b
                    .take("stop.test", &run_b, rule.clone(), at(4))
                    .await
                    .unwrap(),
            );
            engine_b
                .give_back(pb, rule, Ending::Done, at(5))
                .await
                .unwrap();
            assert_eq!(work_b.read(Row::PolitenessDelegations), 1);
            assert_eq!(work_b.read(Row::PolitenessTransactions), tx_before_b_take);

            drop(engine_a);
            drop(engine_b);
            owner.stop().await;
        });
    }

    /// Delegated `Politeness::change` keeps non-ask updates strictly in memory
    /// (`E6.transactions == 0`, `E6.origin_transactions == 0`, invisible to
    /// Engine B) and immediately writes `KeyState::asked == true` updates on
    /// `E6.origin_transactions` so Engine B sees them while the Delegation
    /// stays live.
    #[rstest]
    #[case::file(ParityAdapter::File)]
    #[case::store(ParityAdapter::Store)]
    fn delegated_change_keeps_non_ask_in_memory_and_persists_asked_immediately(
        #[case] adapter: ParityAdapter,
    ) {
        let env = TestEnv::new();
        let valkey = matches!(adapter, ParityAdapter::Store).then(|| Valkey::start(&env));
        goodfetch_test_support::real_time_runtime().block_on(async {
            let owner = TaskOwner::root(BlockingPolicy::Inline);
            let work_a = CountedWork::default();
            let work_b = CountedWork::default();
            let engine_a = open_engine(
                adapter,
                &env,
                valkey.as_ref(),
                "parity-change",
                "engine-a",
                &work_a,
                &owner,
            )
            .await;
            let engine_b = open_engine(
                adapter,
                &env,
                valkey.as_ref(),
                "parity-change",
                "engine-b",
                &work_b,
                &owner,
            )
            .await;
            let run_a = parity_holder(&env, "run-a", true);
            let rule = parity_rule(2, Duration::ZERO);

            let p1 = granted(
                engine_a
                    .take("change.test", &run_a, rule.clone(), at(0))
                    .await
                    .unwrap(),
            );
            assert_eq!(work_a.read(Row::PolitenessDelegations), 1);
            assert_eq!(work_a.read(Row::PolitenessTransactions), 0);
            assert_eq!(work_a.read(Row::PolitenessOriginTransactions), 0);

            // Non-ask write stays in memory with zero backing-store transactions.
            engine_a
                .change::<ParityState, _, _, _>("change.test", (), |state| {
                    state.note = Some(7);
                    ((), ParityWrites::STATE)
                })
                .await
                .unwrap();
            assert_eq!(work_a.read(Row::PolitenessTransactions), 0);
            assert_eq!(work_a.read(Row::PolitenessOriginTransactions), 0);
            assert_eq!(read_state(&engine_a, "change.test").await.note, Some(7));
            assert_eq!(read_state(&engine_b, "change.test").await.note, None);

            // `KeyState::asked == true` writes back immediately on
            // `E6.origin_transactions`, visible to Engine B while live.
            engine_a
                .change::<ParityState, _, _, _>("change.test", (), |state| {
                    state.crawl_delay_ms = Some(5_000);
                    ((), ParityWrites::ASKED)
                })
                .await
                .unwrap();
            assert_eq!(work_a.read(Row::PolitenessTransactions), 0);
            assert_eq!(work_a.read(Row::PolitenessOriginTransactions), 1);
            assert_eq!(
                read_state(&engine_b, "change.test").await.crawl_delay_ms,
                Some(5_000),
                "asked write must be visible to Engine B immediately while Delegation stays live"
            );

            // Engine A's Delegation remains live across both changes.
            let p2 = granted(
                engine_a
                    .take("change.test", &run_a, rule.clone(), at(1))
                    .await
                    .unwrap(),
            );
            engine_a
                .give_back(p1, rule.clone(), Ending::Done, at(2))
                .await
                .unwrap();
            engine_a
                .give_back(p2, rule, Ending::Done, at(2))
                .await
                .unwrap();
            assert_eq!(work_a.read(Row::PolitenessDelegations), 1);
            assert_eq!(work_a.read(Row::PolitenessTransactions), 0);
            assert_eq!(work_a.read(Row::PolitenessOriginTransactions), 1);

            drop(engine_a);
            drop(engine_b);
            owner.stop().await;
        });
    }

    /// Recalling a live Delegation with an in-flight Permit promotes that
    /// Permit so its subsequent `give_back` hits the backing store
    /// (`E6.transactions += 1`) and wakes Engine B; once Engine B returns and
    /// stops waiting, Engine A's next shared `give_back` marks the key
    /// unshared so its following `take` re-acquires a Delegation
    /// (`E6.delegations == 2`, zero Permit transactions).
    #[rstest]
    #[case::file(ParityAdapter::File)]
    #[case::store(ParityAdapter::Store)]
    fn recall_promotes_in_flight_permit_and_redelegates_once_engine_is_alone(
        #[case] adapter: ParityAdapter,
    ) {
        let env = TestEnv::new();
        let valkey = matches!(adapter, ParityAdapter::Store).then(|| Valkey::start(&env));
        goodfetch_test_support::real_time_runtime().block_on(async {
            let owner = TaskOwner::root(BlockingPolicy::Inline);
            let work_a = CountedWork::default();
            let work_b = CountedWork::default();
            let engine_a = open_engine(
                adapter,
                &env,
                valkey.as_ref(),
                "parity-recall",
                "engine-a",
                &work_a,
                &owner,
            )
            .await;
            let engine_b = open_engine(
                adapter,
                &env,
                valkey.as_ref(),
                "parity-recall",
                "engine-b",
                &work_b,
                &owner,
            )
            .await;
            let mut wakes_b = engine_b.wakes();
            let run_a = parity_holder(&env, "run-a", true);
            let run_b = parity_holder(&env, "run-b", true);
            let rule = parity_rule(1, Duration::ZERO);

            // Engine A acquires Delegation and holds `p1` in flight.
            let p1 = granted(
                engine_a
                    .take("recall.test", &run_a, rule.clone(), at(0))
                    .await
                    .unwrap(),
            );
            assert_eq!(work_a.read(Row::PolitenessDelegations), 1);
            assert_eq!(work_a.read(Row::PolitenessTransactions), 0);

            // Engine B recalls the live Delegation; promoted `p1` still blocks cap 1.
            assert_eq!(
                engine_b
                    .take("recall.test", &run_b, rule.clone(), at(1))
                    .await
                    .unwrap(),
                Taken::Wait(None)
            );
            wait_for_wake(&mut wakes_b, "run-b", "recall.test").await;
            assert_eq!(
                engine_b
                    .take("recall.test", &run_b, rule.clone(), at(1))
                    .await
                    .unwrap(),
                Taken::Wait(None),
                "promoted in-flight Permit must continue holding cap 1 in backing store"
            );

            // Returning promoted `p1` hits the backing store and wakes Engine B.
            let tx_before_promoted_give_back = work_a.read(Row::PolitenessTransactions);
            assert_eq!(tx_before_promoted_give_back, 0);
            engine_a
                .give_back(p1, rule.clone(), Ending::Done, at(2))
                .await
                .unwrap();
            assert_eq!(
                work_a.read(Row::PolitenessTransactions),
                tx_before_promoted_give_back + 1,
                "promoted Permit give_back must hit the backing store"
            );
            wait_for_wake(&mut wakes_b, "run-b", "recall.test").await;

            // Engine B takes, returns, and stops waiting so Engine A is alone again.
            let pb = granted(
                engine_b
                    .take("recall.test", &run_b, rule.clone(), at(2))
                    .await
                    .unwrap(),
            );
            engine_b
                .give_back(pb, rule.clone(), Ending::Done, at(3))
                .await
                .unwrap();
            engine_b.stop_waiting(&run_b, at(3)).await.unwrap();

            // Engine A's next take is still shared; its give_back sees Engine A
            // alone and clears `shared`.
            let p2 = granted(
                engine_a
                    .take("recall.test", &run_a, rule.clone(), at(4))
                    .await
                    .unwrap(),
            );
            assert_eq!(work_a.read(Row::PolitenessDelegations), 1);
            engine_a
                .give_back(p2, rule.clone(), Ending::Done, at(5))
                .await
                .unwrap();
            let tx_after_shared_give_back = work_a.read(Row::PolitenessTransactions);
            assert!(
                tx_after_shared_give_back > 1,
                "contested take + give_back must run against the backing store"
            );

            // Subsequent take re-acquires a Delegation (`E6.delegations == 2`)
            // and serves both take and give_back with zero Permit transactions.
            let p3 = granted(
                engine_a
                    .take("recall.test", &run_a, rule.clone(), at(6))
                    .await
                    .unwrap(),
            );
            engine_a
                .give_back(p3, rule, Ending::Done, at(7))
                .await
                .unwrap();
            assert_eq!(work_a.read(Row::PolitenessDelegations), 2);
            assert_eq!(
                work_a.read(Row::PolitenessTransactions),
                tx_after_shared_give_back,
                "re-delegated take and give_back must incur zero Permit transactions"
            );

            drop(engine_a);
            drop(engine_b);
            owner.stop().await;
        });
    }
}
