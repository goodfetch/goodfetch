//! Multi-Daemon shared `Politeness` pacing under `turmoil` DST (ADRs 0053,
//! 0060, and 0086; spec `#4191` / `#4231`): multiple independent Daemon hosts
//! coordinate permits for one domain key (`shop.test`) through a shared
//! `Politeness` coordinator (`goodfetch_engine::politeness::Politeness`) over
//! `transport` (`goodfetch_simulation::{listen, connect}`) while issuing
//! requests to a simulated third-party origin host (`site`).
//!
//! Under network partitions, Daemon restarts, deterministic outbound packet
//! `drop` at the `transport` seam, link latency, and forward/backward
//! `jump_wall` perturbations at the `Clock` seam (selectable by `T3` Swarm
//! Testing), the scenario checks on physical simulation time (`sim_elapsed`,
//! which `jump_wall` cannot fool) that:
//! - active in-flight concurrency across all Daemons and at the third-party
//!   origin never exceeds `MAX_CONCURRENCY`,
//! - physical send starts across all Daemons never fall closer together than
//!   `CRAWL_DELAY`, and
//! - once faults stop, every Daemon makes bounded progress and replays
//!   identically from the same seed.

use std::collections::{BTreeMap, HashMap};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::politeness::{
    Ending, Hold, Holder, KeyState, MemoryTables, Permit, PermitRule, Politeness,
    PolitenessOptions, SharedRule, Step, Taken, Verdict, milliseconds, moment,
};
use goodfetch_simulation::turmoil;
use goodfetch_simulation::{Fault, Host, Injection, Simulation, connect, listen};
use goodfetch_test_support::{
    CapturedLog, FaultPlan, FaultPlanAction, FaultPlanGenerator, FaultPlanStep, ObservationLog,
    Operation, Record, Replay, TestEnv, check_determinism, proptest_config_for,
    subscriber_writing_to,
};
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest_state_machine::ReferenceStateMachine;
use rusqlite::Connection;
use serde::Serialize;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::time::Instant;

/// The scenario's name, which `just simulate` takes.
const SCENARIO: &str = "politeness";
/// The version of its Fault plan generator.
const GENERATOR_VERSION: u32 = 1;
const STORE: &str = "store";
const SITE: &str = "site";
const DRIVER: &str = "driver";
const DAEMONS: [&str; 3] = ["daemon-a", "daemon-b", "daemon-c"];
const STORE_PORT: u16 = 7100;
const SITE_PORT: u16 = 7200;
const DOMAIN_KEY: &str = "shop.test";

/// Third-party origin concurrency cap shared across all Daemons.
const MAX_CONCURRENCY: u64 = 2;
/// Minimum spacing between consecutive request sends to the origin (ms).
const CRAWL_DELAY_MS: u64 = 100;
/// Maximum permitted `TAKE -> GRANTED` round-trip time (after TCP connect)
/// before a Daemon treats the grant as stale and releases it without hitting
/// the site.
const MAX_GRANT_RTT_MS: u64 = 100;
/// Simulated origin request processing time (ms).
const REQUEST_DURATION_MS: u64 = 40;
/// Lease TTL held by the coordinator for each granted permit (strictly greater
/// than `REQUEST_DURATION_MS + MAX_GRANT_RTT_MS` so crashed or packet-dropped
/// holders cannot cause overlap).
const LEASE_TTL_MS: u64 = 300;
/// RPC timeout for coordinator/site round trips so dropped packets or
/// partitions fail closed quickly and trigger reconnect.
const RPC_TIMEOUT_MS: u64 = 180;
/// Target completed requests per Daemon before the driver finishes.
const REQUESTS_PER_DAEMON: usize = 3;
/// Maximum simulated runtime allowed for bounded liveness after faults settle.
const LIVENESS_BUDGET_MS: u64 = 9_500;

/// Per-key pure state stored in `Politeness`'s `MemoryTables` by `SitePaceRule`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SiteKeyState {
    last_granted_ms: Option<i64>,
}

#[derive(Default)]
struct SiteKeys(HashMap<String, SiteKeyState>);

impl KeyState for SiteKeyState {
    type Key = str;
    type Reads = ();
    type Writes = bool;

    fn load(_connection: &Connection, _key: &str, _reads: ()) -> rusqlite::Result<Self> {
        Ok(Self::default())
    }

    fn save(&self, _connection: &Connection, _key: &str, _wrote: &bool) -> rusqlite::Result<()> {
        Ok(())
    }

    fn load_from(tables: &MemoryTables, key: &str, _reads: ()) -> Self {
        tables
            .get::<SiteKeys>()
            .and_then(|keys| keys.0.get(key).copied())
            .unwrap_or_default()
    }

    fn save_to(&self, tables: &mut MemoryTables, key: &str, wrote: &bool) {
        if *wrote {
            tables.get_mut::<SiteKeys>().0.insert(key.to_owned(), *self);
        }
    }
}

/// Shared domain pacing rule enforcing both `max_concurrency` and
/// `min_grant_spacing` across all sharing Daemons via `Politeness`.
#[derive(Clone, Copy, Debug)]
struct SitePaceRule {
    max_concurrency: u64,
    min_grant_spacing_ms: i64,
}

impl PermitRule for SitePaceRule {
    type State = SiteKeyState;

    fn paces(&self) -> bool {
        true
    }

    fn concurrency(&self) -> Option<u64> {
        Some(self.max_concurrency)
    }

    fn reads(&self, _step: Step) {}

    fn admit(&self, state: &SiteKeyState, in_flight: u64, now: SystemTime) -> Verdict {
        if in_flight >= self.max_concurrency {
            return Verdict::Busy;
        }
        let now_ms = milliseconds(now);
        if let Some(last_ms) = state.last_granted_ms {
            let ready_ms = last_ms.saturating_add(self.min_grant_spacing_ms);
            if ready_ms > now_ms {
                return Verdict::Until(moment(ready_ms), Hold::Delay);
            }
        }
        Verdict::Go
    }

    fn started(&self, state: &mut SiteKeyState, now: SystemTime) -> bool {
        state.last_granted_ms = Some(milliseconds(now));
        true
    }

    fn ended(
        &self,
        _state: &mut SiteKeyState,
        _in_flight: u64,
        _ending: Ending,
        _now: SystemTime,
    ) -> (Option<SystemTime>, bool) {
        (None, false)
    }
}

/// Deterministic event recorded on the physical simulation timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum PolitenessEvent {
    DaemonBoot { daemon: String, boot: u64 },
    SendStart { daemon: String, request: usize },
    SendEnd { daemon: String, request: usize },
    SiteEnter { daemon: String, request: usize },
    SiteLeave { daemon: String, request: usize },
    StaleGrantDropped { daemon: String },
    WallJumpClamped { host: String, skew_ms: i64 },
    DaemonSkewObserved { daemon: String, skew_ms: i64 },
}

/// Physical-time safety & progress metrics gathered during one Simulation run.
#[derive(Default)]
struct Tracker {
    boots: BTreeMap<String, u64>,
    completed: BTreeMap<String, usize>,
    send_starts_ms: Vec<(u64, String, usize)>,
    in_flight_sends: u64,
    max_in_flight_sends: u64,
    site_in_flight: u64,
    max_site_in_flight: u64,
    wall_jumps_clamped: u64,
    daemon_skew_observed: u64,
    log: ObservationLog<PolitenessEvent>,
}

impl Tracker {
    fn physical_ms() -> u64 {
        let elapsed = turmoil::sim_elapsed().unwrap_or_default();
        u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
    }

    fn push(&mut self, who: &str, event: PolitenessEvent) {
        let at = Self::physical_ms();
        self.log
            .push(Record::new(who, Operation::Other(event)).at(at));
    }
}

type Shared<T> = Arc<goodfetch_engine::sync::Mutex<T>>;

fn shared<T>(value: T) -> Shared<T> {
    Arc::new(goodfetch_engine::sync::Mutex::new(value))
}

fn lock<T>(shared: &Shared<T>) -> goodfetch_engine::sync::MutexGuard<'_, T> {
    shared.lock()
}

struct PolitenessRun {
    log: ObservationLog<PolitenessEvent>,
    tracing: Vec<u8>,
    completed: BTreeMap<String, usize>,
    send_starts_ms: Vec<(u64, String, usize)>,
    max_in_flight_sends: u64,
    max_site_in_flight: u64,
    dropped_packets: u64,
    wall_jumps_clamped: u64,
    daemon_skew_observed: u64,
    wall_offsets: BTreeMap<String, i64>,
}

struct WallSample {
    guarded_wall: SystemTime,
    mono: Instant,
    raw_offset_ms: i64,
}

#[derive(Clone)]
struct StoreContext {
    clock: goodfetch_engine::clock::Clock,
    wall_sample: Shared<WallSample>,
    tracker: Shared<Tracker>,
    politeness: Politeness,
    pace_rule: SharedRule,
    active_leases: Shared<BTreeMap<u64, (Permit, Instant)>>,
    next_lease_id: Shared<u64>,
}

impl StoreContext {
    /// Reads `clock.wall()` for `Politeness` pacing and clamps forward or
    /// backward wall-clock jumps against monotonic elapsed time so `jump_wall`
    /// perturbations cannot compress crawl delay or stall admission.
    fn guarded_wall_now(&self) -> SystemTime {
        let raw_wall = self.clock.wall();
        let now_mono = self.clock.now();
        let mut sample = lock(&self.wall_sample);
        let mono_step = now_mono.duration_since(sample.mono);
        let expected_wall = sample.guarded_wall + mono_step;
        let skew_ms = milliseconds(raw_wall).saturating_sub(milliseconds(expected_wall));
        if skew_ms != sample.raw_offset_ms {
            sample.raw_offset_ms = skew_ms;
            let mut state = lock(&self.tracker);
            state.wall_jumps_clamped += 1;
            state.push(
                STORE,
                PolitenessEvent::WallJumpClamped {
                    host: STORE.to_owned(),
                    skew_ms,
                },
            );
            tracing::warn!(host = STORE, skew_ms, "wall_jump_clamped");
        }
        sample.guarded_wall = expected_wall;
        sample.mono = now_mono;
        expected_wall
    }

    async fn reclaim_expired(&self, now_mono: Instant, now_wall: SystemTime) {
        let expired: Vec<u64> = lock(&self.active_leases)
            .iter()
            .filter_map(|(id, (_, expires_at))| (*expires_at <= now_mono).then_some(*id))
            .collect();
        for id in expired {
            let removed = lock(&self.active_leases).remove(&id);
            if let Some((permit, _)) = removed {
                let _ = self
                    .politeness
                    .give_back(permit, self.pace_rule.clone(), Ending::Done, now_wall)
                    .await;
            }
        }
    }
}

async fn handle_store_connection(
    connection: goodfetch_engine::transport::Connection,
    ctx: StoreContext,
) {
    let (reader, mut writer) = connection.split();
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let mut parts = line.split_whitespace();
        match parts.next() {
            Some("TAKE") => {
                let daemon = parts.next().unwrap_or("unknown");
                let now_wall = ctx.guarded_wall_now();
                if let Some(daemon_wall_ms) = parts.next().and_then(|raw| raw.parse::<i64>().ok()) {
                    let skew_ms = daemon_wall_ms.saturating_sub(milliseconds(now_wall));
                    if skew_ms.abs() >= 500 {
                        let mut state = lock(&ctx.tracker);
                        state.daemon_skew_observed += 1;
                        state.push(
                            STORE,
                            PolitenessEvent::DaemonSkewObserved {
                                daemon: daemon.to_owned(),
                                skew_ms,
                            },
                        );
                    }
                }
                ctx.reclaim_expired(ctx.clock.now(), now_wall).await;
                let holder = Holder {
                    run_id: daemon.to_owned(),
                    epoch: 1,
                    run_folder: PathBuf::from(daemon),
                    delegates: false,
                };
                let reply = match ctx
                    .politeness
                    .take(DOMAIN_KEY, &holder, ctx.pace_rule.clone(), now_wall)
                    .await
                {
                    Ok(Taken::Granted(permit)) => {
                        let id = {
                            let mut next = lock(&ctx.next_lease_id);
                            let id = *next;
                            *next += 1;
                            id
                        };
                        lock(&ctx.active_leases).insert(
                            id,
                            (
                                permit,
                                ctx.clock.now() + Duration::from_millis(LEASE_TTL_MS),
                            ),
                        );
                        tracing::info!(daemon = %daemon, lease = id, "permit_granted");
                        format!("GRANTED {id}\n")
                    }
                    Ok(Taken::Wait(Some((until, _)))) => {
                        let wait_ms = until
                            .duration_since(now_wall)
                            .unwrap_or_default()
                            .as_millis()
                            .max(1);
                        format!("WAIT {wait_ms}\n")
                    }
                    Ok(Taken::Wait(None) | Taken::Refused(_)) | Err(_) => "BUSY\n".to_owned(),
                };
                if writer.write_all(reply.as_bytes()).await.is_err() {
                    break;
                }
            }
            Some("GIVE_BACK") => {
                if let Some(id) = parts.next().and_then(|raw| raw.parse::<u64>().ok()) {
                    let removed = lock(&ctx.active_leases).remove(&id);
                    if let Some((permit, _)) = removed {
                        let now_wall = ctx.guarded_wall_now();
                        let _ = ctx
                            .politeness
                            .give_back(permit, ctx.pace_rule.clone(), Ending::Done, now_wall)
                            .await;
                        tracing::info!(lease = id, "permit_returned");
                    }
                }
                if writer.write_all(b"OK\n").await.is_err() {
                    break;
                }
            }
            _ => break,
        }
    }
}

/// Shared Politeness coordinator host: serves `TAKE <daemon> <wall_ms>` and
/// `GIVE_BACK <lease_id>` over `transport`, enforcing concurrency and crawl
/// delay through `goodfetch_engine::politeness::Politeness` using skew-guarded
/// `clock.wall()` readings (rejecting forward/backward `jump_wall` skew on
/// both the coordinator and Daemons), with automatic lease expiry reclaim when
/// a holder crashes, partitions, or drops a `GIVE_BACK` packet.
async fn serve_store(host: Host, tracker: Shared<Tracker>) -> turmoil::Result {
    let clock = *host.clock();
    let politeness = Politeness::in_memory(&PolitenessOptions::default(), host.owner())
        .map_err(|error| error.to_string())?;
    let ctx = StoreContext {
        clock,
        wall_sample: shared(WallSample {
            guarded_wall: clock.wall(),
            mono: clock.now(),
            raw_offset_ms: 0,
        }),
        tracker,
        politeness,
        pace_rule: SharedRule::new(SitePaceRule {
            max_concurrency: MAX_CONCURRENCY,
            min_grant_spacing_ms: i64::try_from(CRAWL_DELAY_MS + MAX_GRANT_RTT_MS)
                .expect("invariant: pacing fits in i64"),
        }),
        active_leases: shared(BTreeMap::new()),
        next_lease_id: shared(1),
    };

    // Background lease reclaimer running on the coordinator's monotonic clock.
    {
        let reclaimer = ctx.clone();
        host.owner().spawn(async move {
            loop {
                reclaimer.clock.sleep(Duration::from_millis(20)).await;
                let now_wall = reclaimer.guarded_wall_now();
                reclaimer
                    .reclaim_expired(reclaimer.clock.now(), now_wall)
                    .await;
            }
        });
    }

    let network = listen(host.owner(), STORE_PORT).await?;
    let (mut listener, _) = network
        .listen_at(SocketAddr::from((Ipv4Addr::UNSPECIFIED, STORE_PORT)))
        .await?;

    loop {
        let connection = listener.accept().await?;
        host.owner()
            .spawn(handle_store_connection(connection, ctx.clone()));
    }
}

/// Simulated third-party origin host: processes each `FETCH <daemon> <req>`
/// request for `REQUEST_DURATION_MS` and tracks physical simultaneous
/// concurrency.
async fn serve_site(host: Host, tracker: Shared<Tracker>) -> turmoil::Result {
    let clock = *host.clock();
    let network = listen(host.owner(), SITE_PORT).await?;
    let (mut listener, _) = network
        .listen_at(SocketAddr::from((Ipv4Addr::UNSPECIFIED, SITE_PORT)))
        .await?;

    loop {
        let connection = listener.accept().await?;
        let tracker = Arc::clone(&tracker);
        host.owner().spawn(async move {
            let (reader, mut writer) = connection.split();
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut parts = line.split_whitespace();
                if parts.next() != Some("FETCH") {
                    break;
                }
                let daemon = parts.next().unwrap_or("unknown").to_owned();
                let request = parts
                    .next()
                    .and_then(|raw| raw.parse::<usize>().ok())
                    .unwrap_or(0);
                {
                    let mut state = lock(&tracker);
                    state.site_in_flight += 1;
                    state.max_site_in_flight = state.max_site_in_flight.max(state.site_in_flight);
                    state.push(
                        SITE,
                        PolitenessEvent::SiteEnter {
                            daemon: daemon.clone(),
                            request,
                        },
                    );
                }

                clock
                    .sleep(Duration::from_millis(REQUEST_DURATION_MS))
                    .await;

                {
                    let mut state = lock(&tracker);
                    state.site_in_flight = state.site_in_flight.saturating_sub(1);
                    state.push(SITE, PolitenessEvent::SiteLeave { daemon, request });
                }

                if writer
                    .write_all(format!("OK {request}\n").as_bytes())
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
    }
}

/// RAII guard decrementing `in_flight_sends` if a Daemon host crashes mid-fetch
/// (ensuring clean accounting when turmoil drops the host's runtime).
struct InFlightSendGuard {
    tracker: Shared<Tracker>,
    daemon: String,
    request: usize,
    armed: bool,
}

impl Drop for InFlightSendGuard {
    fn drop(&mut self) {
        if self.armed {
            let mut state = lock(&self.tracker);
            state.in_flight_sends = state.in_flight_sends.saturating_sub(1);
            state.push(
                &self.daemon,
                PolitenessEvent::SendEnd {
                    daemon: self.daemon.clone(),
                    request: self.request,
                },
            );
        }
    }
}

async fn execute_granted_fetch(
    owner: &goodfetch_engine::tasks::TaskOwner,
    clock: goodfetch_engine::clock::Clock,
    name: &'static str,
    tracker: &Shared<Tracker>,
    lease_id: u64,
    rtt: Duration,
    request_index: usize,
) {
    if rtt > Duration::from_millis(MAX_GRANT_RTT_MS) {
        // Grant arrived too late after pacing reservation: drop it without
        // touching the origin so crawl delay stays bounded.
        lock(tracker).push(
            name,
            PolitenessEvent::StaleGrantDropped {
                daemon: name.to_owned(),
            },
        );
        let _ = release_permit(owner, lease_id).await;
        clock.sleep(Duration::from_millis(20)).await;
        return;
    }

    {
        let mut state = lock(tracker);
        let now_ms = Tracker::physical_ms();
        state
            .send_starts_ms
            .push((now_ms, name.to_owned(), request_index));
        state.in_flight_sends += 1;
        state.max_in_flight_sends = state.max_in_flight_sends.max(state.in_flight_sends);
        state.push(
            name,
            PolitenessEvent::SendStart {
                daemon: name.to_owned(),
                request: request_index,
            },
        );
    }
    let mut guard = InFlightSendGuard {
        tracker: Arc::clone(tracker),
        daemon: name.to_owned(),
        request: request_index,
        armed: true,
    };

    let fetch_ok = send_fetch(owner, name, request_index).await.is_ok();
    if !fetch_ok {
        // Wait out origin processing before releasing the permit so a dropped
        // reply cannot cause overlap on retry.
        clock
            .sleep(Duration::from_millis(REQUEST_DURATION_MS))
            .await;
    }

    guard.armed = false;
    {
        let mut state = lock(tracker);
        state.in_flight_sends = state.in_flight_sends.saturating_sub(1);
        state.push(
            name,
            PolitenessEvent::SendEnd {
                daemon: name.to_owned(),
                request: request_index,
            },
        );
        if fetch_ok {
            let count = state.completed.entry(name.to_owned()).or_insert(0);
            *count += 1;
        }
    }

    let _ = release_permit(owner, lease_id).await;
    if !fetch_ok {
        clock.sleep(Duration::from_millis(25)).await;
    }
}

/// One Daemon host: acquires shared permits from `STORE`, validates grant
/// freshness on its own monotonic clock (so delayed replies or `jump_wall`
/// cannot compress crawl delay), sends to `SITE`, and returns permits.
async fn run_daemon(
    mut host: Host,
    name: &'static str,
    tracker: Shared<Tracker>,
) -> turmoil::Result {
    let clock = *host.clock();
    let boot = {
        let mut state = lock(&tracker);
        let entry = state.boots.entry(name.to_owned()).or_insert(0);
        *entry += 1;
        let boot = *entry;
        state.push(
            name,
            PolitenessEvent::DaemonBoot {
                daemon: name.to_owned(),
                boot,
            },
        );
        boot
    };
    tracing::info!(daemon = %name, boot, wall_ms = milliseconds(clock.wall()), "daemon_booted");

    // Stagger initial polls deterministically from this boot's Entropy.
    let initial_jitter = host.entropy().next_u64() % 25;
    clock.sleep(Duration::from_millis(initial_jitter)).await;

    loop {
        let done = lock(&tracker).completed.get(name).copied().unwrap_or(0);
        if done >= REQUESTS_PER_DAEMON {
            clock.sleep(Duration::from_millis(50)).await;
            continue;
        }

        match request_permit(host.owner(), &clock, name).await {
            Ok((PermitReply::Granted(lease_id), rtt)) => {
                execute_granted_fetch(host.owner(), clock, name, &tracker, lease_id, rtt, done)
                    .await;
            }
            Ok((PermitReply::Wait(wait_ms), _)) => {
                // Sleep strictly on monotonic time (`clock.sleep`) so wall-clock
                // jumps never compress the retry delay.
                clock
                    .sleep(Duration::from_millis(wait_ms.clamp(5, 250)))
                    .await;
            }
            Ok((PermitReply::Busy, _)) => {
                let jitter = 15 + (host.entropy().next_u64() % 20);
                clock.sleep(Duration::from_millis(jitter)).await;
            }
            Err(()) => {
                // Store unreachable or packet dropped: fail closed (never hit
                // the origin without a permit) and retry after monotonic backoff.
                let jitter = 25 + (host.entropy().next_u64() % 25);
                clock.sleep(Duration::from_millis(jitter)).await;
            }
        }
    }
}

enum PermitReply {
    Granted(u64),
    Wait(u64),
    Busy,
}

async fn request_permit(
    owner: &goodfetch_engine::tasks::TaskOwner,
    clock: &goodfetch_engine::clock::Clock,
    daemon: &str,
) -> Result<(PermitReply, Duration), ()> {
    let conn = tokio::time::timeout(
        Duration::from_millis(RPC_TIMEOUT_MS),
        connect(owner, (STORE, STORE_PORT)),
    )
    .await
    .map_err(|_| ())?
    .map_err(|_| ())?;
    let (reader, mut writer) = conn.split();
    let rpc_started = clock.now();
    let daemon_wall_ms = milliseconds(clock.wall());
    writer
        .write_all(format!("TAKE {daemon} {daemon_wall_ms}\n").as_bytes())
        .await
        .map_err(|_| ())?;
    let mut lines = BufReader::new(reader).lines();
    let line = tokio::time::timeout(Duration::from_millis(RPC_TIMEOUT_MS), lines.next_line())
        .await
        .map_err(|_| ())?
        .map_err(|_| ())?
        .ok_or(())?;
    let rtt = clock.now().duration_since(rpc_started);
    let mut parts = line.split_whitespace();
    let reply = match parts.next() {
        Some("GRANTED") => parts
            .next()
            .and_then(|id| id.parse::<u64>().ok())
            .map(PermitReply::Granted)
            .ok_or(())?,
        Some("WAIT") => parts
            .next()
            .and_then(|ms| ms.parse::<u64>().ok())
            .map(PermitReply::Wait)
            .ok_or(())?,
        Some("BUSY") => PermitReply::Busy,
        _ => return Err(()),
    };
    Ok((reply, rtt))
}

async fn release_permit(
    owner: &goodfetch_engine::tasks::TaskOwner,
    lease_id: u64,
) -> Result<(), ()> {
    let conn = tokio::time::timeout(
        Duration::from_millis(RPC_TIMEOUT_MS),
        connect(owner, (STORE, STORE_PORT)),
    )
    .await
    .map_err(|_| ())?
    .map_err(|_| ())?;
    let (reader, mut writer) = conn.split();
    writer
        .write_all(format!("GIVE_BACK {lease_id}\n").as_bytes())
        .await
        .map_err(|_| ())?;
    let mut lines = BufReader::new(reader).lines();
    let _ = tokio::time::timeout(Duration::from_millis(RPC_TIMEOUT_MS), lines.next_line()).await;
    Ok(())
}

async fn send_fetch(
    owner: &goodfetch_engine::tasks::TaskOwner,
    daemon: &str,
    request: usize,
) -> Result<(), ()> {
    let conn = tokio::time::timeout(
        Duration::from_millis(RPC_TIMEOUT_MS),
        connect(owner, (SITE, SITE_PORT)),
    )
    .await
    .map_err(|_| ())?
    .map_err(|_| ())?;
    let (reader, mut writer) = conn.split();
    writer
        .write_all(format!("FETCH {daemon} {request}\n").as_bytes())
        .await
        .map_err(|_| ())?;
    let mut lines = BufReader::new(reader).lines();
    let line = tokio::time::timeout(
        Duration::from_millis(RPC_TIMEOUT_MS + REQUEST_DURATION_MS),
        lines.next_line(),
    )
    .await
    .map_err(|_| ())?
    .map_err(|_| ())?
    .ok_or(())?;
    if line == format!("OK {request}") {
        Ok(())
    } else {
        Err(())
    }
}

/// Runs the multi-Daemon shared Politeness simulation and checks all safety
/// and liveness invariants.
fn run_politeness_sim(
    seed: u64,
    start: SystemTime,
    injections: Vec<Injection>,
    swarm: bool,
) -> Result<PolitenessRun, String> {
    let tracker = shared(Tracker::default());
    let captured = CapturedLog::default();
    let writer = captured.clone();
    let subscriber = subscriber_writing_to(
        move || start + turmoil::sim_elapsed().unwrap_or_default(),
        move || writer.clone(),
    );

    let (dropped_packets, wall_offsets) = tracing::subscriber::with_default(subscriber, || {
        let mut simulation = if swarm {
            Simulation::new_swarm(seed, start)
        } else {
            Simulation::new(seed, start)
        };
        let store_tracker = Arc::clone(&tracker);
        simulation.host(STORE, move |host| {
            serve_store(host, Arc::clone(&store_tracker))
        });
        let site_tracker = Arc::clone(&tracker);
        simulation.host(SITE, move |host| {
            serve_site(host, Arc::clone(&site_tracker))
        });

        for &daemon in &DAEMONS {
            let daemon_tracker = Arc::clone(&tracker);
            simulation.host(daemon, move |host| {
                run_daemon(host, daemon, Arc::clone(&daemon_tracker))
            });
        }

        let driver_tracker = Arc::clone(&tracker);
        simulation.client(DRIVER, move |host| async move {
            let clock = *host.clock();
            let deadline = clock.now() + Duration::from_millis(LIVENESS_BUDGET_MS);
            loop {
                let all_done = {
                    let state = lock(&driver_tracker);
                    DAEMONS.iter().all(|d| {
                        state.completed.get(*d).copied().unwrap_or(0) >= REQUESTS_PER_DAEMON
                    })
                };
                if all_done {
                    return Ok(());
                }
                if clock.now() >= deadline {
                    let snapshot = lock(&driver_tracker).completed.clone();
                    return Err(format!(
                        "bounded liveness exceeded ({LIVENESS_BUDGET_MS}ms): completed={snapshot:?}"
                    )
                    .into());
                }
                clock.sleep(Duration::from_millis(25)).await;
            }
        });

        simulation
            .run_injecting(injections)
            .map_err(|error| error.to_string())?;

        let mut offsets = BTreeMap::new();
        for host_name in [STORE, SITE, DAEMONS[0], DAEMONS[1], DAEMONS[2]] {
            if let Some(offset) = simulation.wall_offset_millis(host_name) {
                offsets.insert(host_name.to_owned(), offset);
            }
        }
        Ok::<_, String>((simulation.dropped_packets(), offsets))
    })?;

    let Ok(mutex) = Arc::try_unwrap(tracker) else {
        panic!("invariant: simulation finished with tracker");
    };
    let mut state = mutex.lock();
    let run = PolitenessRun {
        log: std::mem::take(&mut state.log),
        tracing: captured.written(),
        completed: std::mem::take(&mut state.completed),
        send_starts_ms: std::mem::take(&mut state.send_starts_ms),
        max_in_flight_sends: state.max_in_flight_sends,
        max_site_in_flight: state.max_site_in_flight,
        dropped_packets,
        wall_jumps_clamped: state.wall_jumps_clamped,
        daemon_skew_observed: state.daemon_skew_observed,
        wall_offsets,
    };
    drop(state);
    verify_politeness_invariants(&run)?;
    Ok(run)
}

/// Checks concurrency and crawl-delay invariants on physical simulation time.
fn verify_politeness_invariants(run: &PolitenessRun) -> Result<(), String> {
    if run.max_in_flight_sends > MAX_CONCURRENCY {
        return Err(format!(
            "multi-Daemon concurrency exceeded across sends: max={} > cap={MAX_CONCURRENCY}",
            run.max_in_flight_sends
        ));
    }
    if run.max_site_in_flight > MAX_CONCURRENCY {
        return Err(format!(
            "third-party origin concurrency exceeded: max={} > cap={MAX_CONCURRENCY}",
            run.max_site_in_flight
        ));
    }
    for pair in run.send_starts_ms.windows(2) {
        let (prev_ms, ref prev_d, prev_req) = pair[0];
        let (next_ms, ref next_d, next_req) = pair[1];
        let gap = next_ms.saturating_sub(prev_ms);
        if gap < CRAWL_DELAY_MS {
            return Err(format!(
                "crawl delay violated between {prev_d}#{prev_req} ({prev_ms}ms) and {next_d}#{next_req} ({next_ms}ms): gap={gap}ms < {CRAWL_DELAY_MS}ms"
            ));
        }
    }
    for daemon in DAEMONS {
        let count = run.completed.get(daemon).copied().unwrap_or(0);
        if count < REQUESTS_PER_DAEMON {
            return Err(format!(
                "daemon {daemon} completed only {count}/{REQUESTS_PER_DAEMON} requests"
            ));
        }
    }
    Ok(())
}

/// Reference state machine generating multi-Daemon Politeness fault plans
/// covering partitions/heals, restarts, latency, deterministic packet drops,
/// and forward/backward wall-clock jumps. Every partition is healed before
/// faults finish so bounded liveness remains checkable.
struct PolitenessFaults;

#[derive(Clone, Debug, Default)]
struct FaultState {
    now_ms: u64,
    partitioned: BTreeMap<(String, String), bool>,
}

impl ReferenceStateMachine for PolitenessFaults {
    type State = FaultState;
    type Transition = FaultPlanStep;

    fn init_state() -> BoxedStrategy<FaultState> {
        Just(FaultState::default()).boxed()
    }

    fn transitions(state: &FaultState) -> BoxedStrategy<FaultPlanStep> {
        let now = state.now_ms;
        let active_partitions: Vec<(String, String)> = state
            .partitioned
            .iter()
            .filter_map(|(edge, &is_part)| is_part.then_some(edge.clone()))
            .collect();

        let daemon_strategy = prop::sample::select(DAEMONS.to_vec());
        let peer_strategy = prop::sample::select(vec![STORE, SITE]);
        let jump_target = prop::sample::select(vec![STORE, DAEMONS[0], DAEMONS[1], DAEMONS[2]]);

        let restart = daemon_strategy
            .clone()
            .prop_map(|host| (host.to_owned(), FaultPlanAction::Restart));
        let partition =
            (daemon_strategy.clone(), peer_strategy.clone()).prop_map(|(host, peer)| {
                (
                    host.to_owned(),
                    FaultPlanAction::Partition {
                        peer: peer.to_owned(),
                    },
                )
            });
        let latency = (
            daemon_strategy.clone(),
            peer_strategy.clone(),
            0_u64..35_u64,
        )
            .prop_map(|(host, peer, milliseconds)| {
                (
                    host.to_owned(),
                    FaultPlanAction::Latency {
                        peer: peer.to_owned(),
                        milliseconds,
                    },
                )
            });
        let drop_from_daemon = (daemon_strategy.clone(), peer_strategy).prop_map(|(host, peer)| {
            (
                host.to_owned(),
                FaultPlanAction::Drop {
                    peer: peer.to_owned(),
                },
            )
        });
        let drop_from_store = daemon_strategy.prop_map(|peer| {
            (
                STORE.to_owned(),
                FaultPlanAction::Drop {
                    peer: peer.to_owned(),
                },
            )
        });
        let jump_wall = (jump_target, -6_000_i64..=6_000_i64).prop_map(|(host, milliseconds)| {
            (host.to_owned(), FaultPlanAction::JumpWall { milliseconds })
        });

        let action = if active_partitions.is_empty() {
            prop_oneof![
                restart,
                partition,
                latency,
                drop_from_daemon,
                drop_from_store,
                jump_wall,
            ]
            .boxed()
        } else {
            let heal = prop::sample::select(active_partitions)
                .prop_map(|(host, peer)| (host, FaultPlanAction::Heal { peer }));
            prop_oneof![
                3 => heal,
                1 => restart,
                1 => latency,
                1 => drop_from_daemon,
                1 => drop_from_store,
                1 => jump_wall,
            ]
            .boxed()
        };

        (10_u64..120_u64, action)
            .prop_map(move |(after, (host, action))| FaultPlanStep {
                at: now + after,
                host,
                action,
            })
            .boxed()
    }

    fn apply(mut state: FaultState, step: &FaultPlanStep) -> FaultState {
        state.now_ms = step.at;
        match &step.action {
            FaultPlanAction::Partition { peer } => {
                state
                    .partitioned
                    .insert((step.host.clone(), peer.clone()), true);
            }
            FaultPlanAction::Heal { peer } => {
                state
                    .partitioned
                    .insert((step.host.clone(), peer.clone()), false);
            }
            _ => {}
        }
        state
    }

    fn preconditions(state: &FaultState, step: &FaultPlanStep) -> bool {
        step.at >= state.now_ms
    }
}

/// Converts a `FaultPlan` into `Simulation` injections, automatically healing
/// any open partition after the plan's final step so bounded liveness holds.
fn plan_injections(plan: &FaultPlan) -> Result<Vec<Injection>, String> {
    let mut out = Vec::with_capacity(plan.steps.len());
    let mut open_partitions: BTreeMap<(String, String), bool> = BTreeMap::new();
    let mut last_at_ms = 0_u64;

    for step in &plan.steps {
        last_at_ms = last_at_ms.max(step.at);
        let fault = match &step.action {
            FaultPlanAction::Crash => Fault::Crash,
            FaultPlanAction::Restart => Fault::Restart,
            FaultPlanAction::Partition { peer } => {
                open_partitions.insert((step.host.clone(), peer.clone()), true);
                Fault::Partition { peer: peer.clone() }
            }
            FaultPlanAction::Heal { peer } => {
                open_partitions.insert((step.host.clone(), peer.clone()), false);
                Fault::Heal { peer: peer.clone() }
            }
            FaultPlanAction::Latency { peer, milliseconds } => Fault::Latency {
                peer: peer.clone(),
                delay: Duration::from_millis(*milliseconds),
            },
            FaultPlanAction::Drop { peer } => Fault::Drop { peer: peer.clone() },
            FaultPlanAction::JumpWall { milliseconds } => Fault::JumpWall {
                delta_millis: *milliseconds,
            },
            other @ FaultPlanAction::Operation(_) => {
                return Err(format!("politeness scenario injects no {other:?}"));
            }
        };
        out.push(Injection {
            at: Duration::from_millis(step.at),
            host: step.host.clone(),
            fault,
        });
    }

    let heal_at = Duration::from_millis(last_at_ms + 150);
    for ((host, peer), is_open) in open_partitions {
        if is_open {
            out.push(Injection {
                at: heal_at,
                host,
                fault: Fault::Heal { peer },
            });
        }
    }
    Ok(out)
}

fn generator(env: &TestEnv) -> FaultPlanGenerator {
    let committed = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/it/simulation/fixtures/fault_plans")
        .join(SCENARIO);
    FaultPlanGenerator::new(env, SCENARIO, GENERATOR_VERSION)
        .with_committed_plans(&committed)
        .with_config(Config {
            failure_persistence: None,
            ..proptest_config_for(env.suite(), Simulation::fault_plan_seed(env.seed()))
        })
}

fn seeds(env: &TestEnv) -> Vec<u64> {
    #[expect(
        clippy::disallowed_methods,
        reason = "a test draws its Simulations' seeds from its own (ADR 0060)"
    )]
    let mut entropy = Entropy::seeded(env.seed());
    (0..4).map(|_| entropy.next_u64()).collect()
}

fn scripted_faults() -> Vec<Injection> {
    vec![
        Injection {
            at: Duration::from_millis(15),
            host: DAEMONS[0].to_owned(),
            fault: Fault::JumpWall {
                delta_millis: 5_000,
            },
        },
        Injection {
            at: Duration::from_millis(40),
            host: STORE.to_owned(),
            fault: Fault::Drop {
                peer: DAEMONS[0].to_owned(),
            },
        },
        Injection {
            at: Duration::from_millis(90),
            host: DAEMONS[1].to_owned(),
            fault: Fault::Partition {
                peer: STORE.to_owned(),
            },
        },
        Injection {
            at: Duration::from_millis(140),
            host: DAEMONS[2].to_owned(),
            fault: Fault::JumpWall {
                delta_millis: -7_500,
            },
        },
        Injection {
            at: Duration::from_millis(180),
            host: DAEMONS[0].to_owned(),
            fault: Fault::Drop {
                peer: SITE.to_owned(),
            },
        },
        Injection {
            at: Duration::from_millis(220),
            host: DAEMONS[2].to_owned(),
            fault: Fault::Restart,
        },
        Injection {
            at: Duration::from_millis(260),
            host: STORE.to_owned(),
            fault: Fault::JumpWall {
                delta_millis: -3_000,
            },
        },
        Injection {
            at: Duration::from_millis(320),
            host: DAEMONS[1].to_owned(),
            fault: Fault::Heal {
                peer: STORE.to_owned(),
            },
        },
    ]
}

#[test]
fn multi_daemon_shared_politeness_respects_concurrency_and_delay_under_faults() {
    let env = TestEnv::new();
    let run = run_politeness_sim(env.seed(), env.start_time(), scripted_faults(), false)
        .unwrap_or_else(|error| panic!("multi-Daemon politeness scenario failed: {error}"));

    assert!(
        run.dropped_packets >= 1,
        "expected transport packet drops to fire, got {}",
        run.dropped_packets
    );
    assert_eq!(run.wall_offsets.get(DAEMONS[0]), Some(&5_000));
    assert_eq!(run.wall_offsets.get(DAEMONS[2]), Some(&-7_500));
    assert_eq!(run.wall_offsets.get(STORE), Some(&-3_000));
    assert!(
        run.wall_jumps_clamped >= 1,
        "expected STORE jump_wall to hit guarded clock.wall() pacing path, got {}",
        run.wall_jumps_clamped
    );
    assert!(
        run.daemon_skew_observed >= 1,
        "expected Daemon jump_wall skew to be observed on TAKE RPCs, got {}",
        run.daemon_skew_observed
    );
    assert!(
        run.send_starts_ms.len() >= DAEMONS.len() * REQUESTS_PER_DAEMON,
        "expected every Daemon to send at least {REQUESTS_PER_DAEMON} requests"
    );
}

#[test]
fn multi_daemon_politeness_replays_deterministically_under_drop_and_jump_wall() {
    let env = TestEnv::new();
    let checked = check_determinism(seeds(&env), |seed| {
        let run = run_politeness_sim(seed, env.start_time(), scripted_faults(), false)
            .unwrap_or_else(|error| panic!("seed {seed} failed: {error}"));
        Replay::new(&run.log, &run.tracing)
    });

    assert_eq!(checked, Ok(()));
}

#[test]
fn politeness_fault_plans() {
    let env = TestEnv::new();
    let swarm = env.swarm_t3();

    let checked = generator(&env).check::<PolitenessFaults, _>(1..10, |plan| {
        let injections = plan_injections(plan)?;
        run_politeness_sim(plan.seed, env.start_time(), injections, swarm).map(|_| ())
    });

    if let Err(failure) = checked {
        panic!("{failure}");
    }
}
