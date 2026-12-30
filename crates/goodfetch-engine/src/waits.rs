//! Derived wait durations for the engine (ADR 0059).
//!
//! Every duration the engine waits on is a catalog setting or a pure function
//! of one, so tests of the binary can shorten waits through settings without a
//! test-only clock control while production keeps each wait's exact default
//! when its setting is at the catalog default.

use std::time::Duration;

use goodfetch_protocol::audit::AUDIT_RETENTION;
use goodfetch_protocol::browser_cache::MAX_UNUSED_AGE;
use goodfetch_protocol::catalog::Setting;
use goodfetch_protocol::connection::TIMEOUT_HELLO;
use goodfetch_protocol::governor::SAMPLE_INTERVAL;
use goodfetch_protocol::page::identity::SAVED_IDENTITY_MAX_UNUSED_AGE;
use goodfetch_protocol::politeness::POLITENESS_DEGRADED_MAX;
use goodfetch_protocol::run::durability::RUN_STATE_COMMIT_INTERVAL;
use goodfetch_protocol::secrets::TIMEOUT_SECRET;
use goodfetch_protocol::settings::{
    TIMEOUT_CLOSE, TIMEOUT_FIRST_BYTE, TIMEOUT_LAUNCH, TIMEOUT_PLUGIN,
};

/// Reads the millisecond default of a non-null `ValueKind::Duration` catalog
/// [`Setting`].
#[must_use]
pub fn catalog_duration(setting: &Setting) -> Duration {
    let millis = (setting.default)()
        .as_u64()
        .expect("invariant: catalog Duration setting has a millisecond default");
    Duration::from_millis(millis)
}

/// Reads the optional millisecond default of a clearable `ValueKind::Duration`
/// catalog [`Setting`].
#[must_use]
pub fn catalog_optional_duration(setting: &Setting) -> Option<Duration> {
    (setting.default)().as_u64().map(Duration::from_millis)
}

/// Clamps `duration` to at least 1 ms so a `0 ms` setting never turns a sleep
/// or backoff loop into a zero-duration spin or inverts `initial <= max`.
#[must_use]
pub fn at_least_one_ms(duration: Duration) -> Duration {
    duration.max(Duration::from_millis(1))
}

/// Computes `now + wait` without panicking when `wait` exceeds what
/// `tokio::time::Instant` can represent (for example `u64::MAX` ms).
#[must_use]
pub fn saturating_deadline(now: tokio::time::Instant, mut wait: Duration) -> tokio::time::Instant {
    while !wait.is_zero() {
        if let Some(deadline) = now.checked_add(wait) {
            return deadline;
        }
        wait /= 2;
    }
    now
}

/// Divides `base` by `divisor`, clamping to at least 1 ms so a shortened
/// setting never turns a sleep loop into a zero-duration spin.
fn divide(base: Duration, divisor: u32) -> Duration {
    at_least_one_ms(base / divisor)
}

/// The catalog settings that engine waits derive from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaitInputs {
    /// `timeout.hello` (default 5 s).
    pub timeout_hello: Duration,
    /// `timeout.close` (default 30 s).
    pub timeout_close: Duration,
    /// `timeout.launch` (default 30 s).
    pub timeout_launch: Duration,
    /// `timeout.secret` (default 30 s).
    pub timeout_secret: Duration,
    /// `timeout.plugin` (default 30 s).
    pub timeout_plugin: Duration,
    /// `timeout.first_byte` (default 30 s).
    pub timeout_first_byte: Duration,
    /// `browser_cache.max_unused_age` (default `Some(30 d)`).
    pub max_unused_age: Option<Duration>,
    /// `saved_identity.max_unused_age` (default `Some(30 d)`).
    pub saved_identity_max_unused_age: Option<Duration>,
    /// `audit.retention` (default `None`).
    pub audit_retention: Option<Duration>,
    /// `governor.sample_interval` (default 1 s).
    pub governor_sample_interval: Duration,
    /// `politeness.degraded_max` (default 10 min).
    pub politeness_degraded_max: Duration,
    /// `run_state.commit_interval` (default 5 s).
    pub run_state_commit_interval: Duration,
}

impl WaitInputs {
    /// Every input at its catalog default.
    #[must_use]
    pub fn catalog_defaults() -> Self {
        Self {
            timeout_hello: catalog_duration(&TIMEOUT_HELLO),
            timeout_close: catalog_duration(&TIMEOUT_CLOSE),
            timeout_launch: catalog_duration(&TIMEOUT_LAUNCH),
            timeout_secret: catalog_duration(&TIMEOUT_SECRET),
            timeout_plugin: catalog_duration(&TIMEOUT_PLUGIN),
            timeout_first_byte: catalog_duration(&TIMEOUT_FIRST_BYTE),
            max_unused_age: catalog_optional_duration(&MAX_UNUSED_AGE),
            saved_identity_max_unused_age: catalog_optional_duration(
                &SAVED_IDENTITY_MAX_UNUSED_AGE,
            ),
            audit_retention: catalog_optional_duration(&AUDIT_RETENTION),
            governor_sample_interval: catalog_duration(&SAMPLE_INTERVAL),
            politeness_degraded_max: catalog_duration(&POLITENESS_DEGRADED_MAX),
            run_state_commit_interval: catalog_duration(&RUN_STATE_COMMIT_INTERVAL),
        }
    }
}

/// Every derived wait duration in `goodfetch-engine`, computed purely from
/// [`WaitInputs`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Waits {
    /// Short SQLite busy timeout (Run index, Politeness file, offline Effect
    /// reconciliation): `timeout.hello` (default 5 s).
    pub store_busy_short: Duration,
    /// Standard SQLite busy timeout (Accounts, Audit, Known certificates,
    /// Usage ledger, Response cache, Saved identities, User stores):
    /// `timeout.hello * 2` (default 10 s).
    pub store_busy: Duration,
    /// Run-state WAL switch timeout: `run_state.commit_interval` (default 5 s).
    pub run_state_switch: Duration,
    /// WAL checkpointer `RESTART` busy wait: `run_state.commit_interval / 500`
    /// (default 10 ms).
    pub wal_restart_wait: Duration,
    /// Daemon stop grace after answering `daemon.stop`: `timeout.close / 6`
    /// (default 5 s).
    pub daemon_stop_grace: Duration,
    /// First accept retry backoff on transient accept errors:
    /// `governor.sample_interval / 100` (default 10 ms).
    pub daemon_first_accept_wait: Duration,
    /// Maximum accept retry backoff: `governor.sample_interval` (default 1 s).
    pub daemon_longest_accept_wait: Duration,
    /// Forwarder `hello` deadline: `timeout.hello` (default 5 s).
    pub forward_hello_deadline: Duration,
    /// HTTP/ops listener header read timeout: `timeout.hello` (default 5 s).
    pub listener_header_read_timeout: Duration,
    /// Listener accept-error pause (ops, HTTP listener, peer link):
    /// `governor.sample_interval` (default 1 s).
    pub listener_accept_pause: Duration,
    /// HTTP listener shutdown grace: `timeout.close / 15` (default 2 s).
    pub http_shutdown_grace: Duration,
    /// Connection linger after refusal/error reply (RPC, Live view):
    /// `timeout.close / 15` (default 2 s).
    pub connection_linger: Duration,
    /// Live-view capture start/stop timeout: `timeout.launch / 3`
    /// (default 10 s).
    pub live_view_start_within: Duration,
    /// Audit log periodic pruning cadence: `min(audit.retention, 24 h)`,
    /// independent of `browser_cache.max_unused_age` (default 24 h).
    pub audit_prune_every: Duration,
    /// Saved identity periodic expiry sweep cadence:
    /// `min(saved_identity.max_unused_age, 24 h)` (default 24 h).
    pub saved_identity_sweep_every: Duration,
    /// Task owner warning delay while draining on stop: `timeout.close / 3`
    /// (default 10 s).
    pub task_stop_told_after: Duration,
    /// Analysis CPU pool worker idle keep-alive: `timeout.close / 3`
    /// (default 10 s).
    pub cpu_pool_keep_alive: Duration,
    /// Run report/reader poll interval while another engine owns the writer:
    /// `governor.sample_interval` (default 1 s).
    pub run_poll: Duration,
    /// Total backoff budget across writer-lock retries:
    /// `governor.sample_interval` (default 1 s).
    pub run_lock_retry_total: Duration,
    /// Effect hold re-check interval: `governor.sample_interval` (default 1 s).
    pub effect_hold_check: Duration,
    /// Secret provider retry initial wait: `timeout.secret / 150`
    /// (default 200 ms).
    pub secret_first_wait: Duration,
    /// Secret provider retry maximum wait: `timeout.secret / 6` (default 5 s).
    pub secret_longest_wait: Duration,
    /// Plugin forward-proxy handshake timeout: `timeout.plugin / 3`
    /// (default 10 s).
    pub plugin_proxy_handshake_timeout: Duration,
    /// Plugin resource sample polling interval: `governor.sample_interval / 20`
    /// (default 50 ms).
    pub plugin_resource_poll: Duration,
    /// Plugin heartbeat (`$/ping`) interval: `timeout.plugin / 6` (default 5 s,
    /// matching `goodfetch_protocol::plugin::PING_INTERVAL` at the catalog
    /// default; ADRs 0033 and 0059).
    pub plugin_ping_interval: Duration,
    /// Plugin crash restart initial backoff: `timeout.plugin / 30`
    /// (default 1 s).
    pub plugin_backoff_initial: Duration,
    /// Plugin crash restart maximum backoff: `timeout.plugin` (default 30 s).
    pub plugin_backoff_max: Duration,
    /// Checkpoint storage retry base backoff: `timeout.first_byte / 300`
    /// (default 100 ms).
    pub checkpoint_base_backoff: Duration,
    /// Checkpoint storage retry max backoff: `timeout.first_byte / 6`
    /// (default 5 s).
    pub checkpoint_max_backoff: Duration,
    /// Checkpoint storage per-request timeout: `timeout.first_byte * 2`
    /// (default 60 s).
    pub checkpoint_request_timeout: Duration,
    /// Cookie-expiry notification retry backoff: `governor.sample_interval * 60`
    /// (default 60 s).
    pub cookie_expiry_retry_backoff: Duration,
    /// Non-lead Group member re-check interval for cookie-expiry scheduling:
    /// `governor.sample_interval * 30` (default 30 s).
    pub group_lead_recheck: Duration,
    /// Upper bound between cross-process Saved identity rescans:
    /// `governor.sample_interval * 3600` (default 1 h).
    pub cross_process_rescan: Duration,
    /// Politeness quiet recovery window: `politeness.degraded_max / 60`
    /// (default 10 s).
    pub politeness_recovery: Duration,
    /// Politeness dead-holder reclaim re-check interval:
    /// `politeness.degraded_max / 20` (default 30 s).
    pub politeness_reclaim_check: Duration,
    /// Politeness woken-waiter reservation grace:
    /// `politeness.degraded_max / 300` (default 2 s).
    pub politeness_wake_grace: Duration,
    /// Politeness store delegation TTL: `politeness.degraded_max / 40`
    /// (default 15 s).
    pub politeness_delegation_ttl: Duration,
    /// Politeness store permit lease: `politeness.degraded_max / 20`
    /// (default 30 s).
    pub politeness_permit_lease: Duration,
    /// Politeness store heartbeat TTL: `politeness.degraded_max / 40`
    /// (default 15 s).
    pub politeness_heartbeat_ttl: Duration,
    /// Politeness store degraded ceiling: `politeness.degraded_max`
    /// (default 600 s).
    pub politeness_degraded_max: Duration,
    /// Politeness store reported request timeout: `timeout.first_byte`
    /// (default 30 s).
    pub politeness_request_timeout: Duration,
    /// Politeness store reconnect initial backoff:
    /// `politeness.degraded_max / 6000` (default 100 ms).
    pub politeness_reconnect_initial: Duration,
    /// Politeness store reconnect maximum backoff:
    /// `politeness.degraded_max / 120` (default 5 s).
    pub politeness_reconnect_max: Duration,
    /// Politeness store command timeout: `timeout.hello` (default 5 s).
    pub politeness_command_timeout: Duration,
    /// Politeness store actor tick floor: `politeness.degraded_max / 40_000`
    /// (default 15 ms).
    pub politeness_store_tick_min: Duration,
    /// Politeness store actor tick ceiling: `politeness.degraded_max / 12_000`
    /// (default 50 ms).
    pub politeness_store_tick_max: Duration,
    /// Group peer redirect read/write timeout: `timeout.hello` (default 5 s).
    pub peer_redirect_timeout: Duration,
    /// Group peer redirect heartbeat TTL: `timeout.hello` (default 5 s).
    pub peer_redirect_heartbeat_ttl: Duration,
    /// Group peer redirect heartbeat minimum interval:
    /// `governor.sample_interval / 4` (default 250 ms).
    pub peer_redirect_heartbeat_min: Duration,
    /// Group peer opening/handshake timeout: `timeout.hello * 2`
    /// (default 10 s).
    pub peer_opening_timeout: Duration,
    /// Group peer feed/erasure/headroom retry interval:
    /// `governor.sample_interval / 4` (default 250 ms).
    pub peer_feed_retry: Duration,
    /// Group peer confirmation/control-state retry interval:
    /// `governor.sample_interval / 5` (default 200 ms).
    pub peer_control_retry: Duration,
    /// Group peer certificate renewal minimum retry floor:
    /// `governor.sample_interval` (default 1 s).
    pub peer_renewal_retry_min: Duration,
}

impl Waits {
    /// Derives every engine wait duration from `inputs`.
    #[must_use]
    pub fn from_inputs(inputs: WaitInputs) -> Self {
        Self {
            store_busy_short: store_busy_short(inputs.timeout_hello),
            store_busy: store_busy(inputs.timeout_hello),
            run_state_switch: run_state_switch(inputs.run_state_commit_interval),
            wal_restart_wait: wal_restart_wait(inputs.run_state_commit_interval),
            daemon_stop_grace: daemon_stop_grace(inputs.timeout_close),
            daemon_first_accept_wait: daemon_first_accept_wait(inputs.governor_sample_interval),
            daemon_longest_accept_wait: daemon_longest_accept_wait(inputs.governor_sample_interval),
            forward_hello_deadline: forward_hello_deadline(inputs.timeout_hello),
            listener_header_read_timeout: listener_header_read_timeout(inputs.timeout_hello),
            listener_accept_pause: listener_accept_pause(inputs.governor_sample_interval),
            http_shutdown_grace: http_shutdown_grace(inputs.timeout_close),
            connection_linger: connection_linger(inputs.timeout_close),
            live_view_start_within: live_view_start_within(inputs.timeout_launch),
            audit_prune_every: audit_prune_every(inputs.audit_retention),
            saved_identity_sweep_every: saved_identity_sweep_every(
                inputs.saved_identity_max_unused_age,
            ),
            task_stop_told_after: task_stop_told_after(inputs.timeout_close),
            cpu_pool_keep_alive: cpu_pool_keep_alive(inputs.timeout_close),
            run_poll: run_poll(inputs.governor_sample_interval),
            run_lock_retry_total: run_lock_retry_total(inputs.governor_sample_interval),
            effect_hold_check: effect_hold_check(inputs.governor_sample_interval),
            secret_first_wait: secret_first_wait(inputs.timeout_secret),
            secret_longest_wait: secret_longest_wait(inputs.timeout_secret),
            plugin_proxy_handshake_timeout: plugin_proxy_handshake_timeout(inputs.timeout_plugin),
            plugin_resource_poll: plugin_resource_poll(inputs.governor_sample_interval),
            plugin_ping_interval: plugin_ping_interval(inputs.timeout_plugin),
            plugin_backoff_initial: plugin_backoff_initial(inputs.timeout_plugin),
            plugin_backoff_max: plugin_backoff_max(inputs.timeout_plugin),
            checkpoint_base_backoff: checkpoint_base_backoff(inputs.timeout_first_byte),
            checkpoint_max_backoff: checkpoint_max_backoff(inputs.timeout_first_byte),
            checkpoint_request_timeout: checkpoint_request_timeout(inputs.timeout_first_byte),
            cookie_expiry_retry_backoff: cookie_expiry_retry_backoff(
                inputs.governor_sample_interval,
            ),
            group_lead_recheck: group_lead_recheck(inputs.governor_sample_interval),
            cross_process_rescan: cross_process_rescan(inputs.governor_sample_interval),
            politeness_recovery: politeness_recovery(inputs.politeness_degraded_max),
            politeness_reclaim_check: politeness_reclaim_check(inputs.politeness_degraded_max),
            politeness_wake_grace: politeness_wake_grace(inputs.politeness_degraded_max),
            politeness_delegation_ttl: politeness_delegation_ttl(inputs.politeness_degraded_max),
            politeness_permit_lease: politeness_permit_lease(inputs.politeness_degraded_max),
            politeness_heartbeat_ttl: politeness_heartbeat_ttl(inputs.politeness_degraded_max),
            politeness_degraded_max: at_least_one_ms(inputs.politeness_degraded_max),
            politeness_request_timeout: at_least_one_ms(inputs.timeout_first_byte),
            politeness_reconnect_initial: politeness_reconnect_initial(
                inputs.politeness_degraded_max,
            ),
            politeness_reconnect_max: politeness_reconnect_max(inputs.politeness_degraded_max),
            politeness_command_timeout: politeness_command_timeout(inputs.timeout_hello),
            politeness_store_tick_min: politeness_store_tick_min(inputs.politeness_degraded_max),
            politeness_store_tick_max: politeness_store_tick_max(inputs.politeness_degraded_max),
            peer_redirect_timeout: peer_redirect_timeout(inputs.timeout_hello),
            peer_redirect_heartbeat_ttl: peer_redirect_heartbeat_ttl(inputs.timeout_hello),
            peer_redirect_heartbeat_min: peer_redirect_heartbeat_min(
                inputs.governor_sample_interval,
            ),
            peer_opening_timeout: peer_opening_timeout(inputs.timeout_hello),
            peer_feed_retry: peer_feed_retry(inputs.governor_sample_interval),
            peer_control_retry: peer_control_retry(inputs.governor_sample_interval),
            peer_renewal_retry_min: peer_renewal_retry_min(inputs.governor_sample_interval),
        }
    }

    /// Every derived wait duration at the catalog's defaults.
    #[must_use]
    pub fn catalog_defaults() -> Self {
        Self::from_inputs(WaitInputs::catalog_defaults())
    }
}

impl Default for Waits {
    fn default() -> Self {
        Self::catalog_defaults()
    }
}

/// Short SQLite busy timeout derived from `timeout.hello` (default 5 s).
#[must_use]
pub fn store_busy_short(timeout_hello: Duration) -> Duration {
    at_least_one_ms(timeout_hello)
}

/// Standard SQLite busy timeout derived from `timeout.hello` (default 10 s).
#[must_use]
pub fn store_busy(timeout_hello: Duration) -> Duration {
    at_least_one_ms(timeout_hello.saturating_mul(2))
}

/// WAL mode switch poll pause derived from the switch `timeout` (5 ms at 5 s).
#[must_use]
pub fn wal_switch_pause(timeout: Duration) -> Duration {
    divide(timeout, 1000)
}

/// Run-state WAL switch timeout derived from `run_state.commit_interval`
/// (default 5 s).
#[must_use]
pub fn run_state_switch(commit_interval: Duration) -> Duration {
    at_least_one_ms(commit_interval)
}

/// WAL checkpointer `RESTART` busy wait derived from
/// `run_state.commit_interval` (default 10 ms).
#[must_use]
pub fn wal_restart_wait(commit_interval: Duration) -> Duration {
    divide(commit_interval, 500)
}

/// Daemon stop grace derived from `timeout.close` (default 5 s).
#[must_use]
pub fn daemon_stop_grace(timeout_close: Duration) -> Duration {
    divide(timeout_close, 6)
}

/// Daemon initial accept retry wait derived from `governor.sample_interval`
/// (default 10 ms).
#[must_use]
pub fn daemon_first_accept_wait(sample_interval: Duration) -> Duration {
    divide(sample_interval, 100)
}

/// Daemon maximum accept retry wait derived from `governor.sample_interval`
/// (default 1 s).
#[must_use]
pub fn daemon_longest_accept_wait(sample_interval: Duration) -> Duration {
    at_least_one_ms(sample_interval)
}

/// Forwarder `hello` deadline derived from `timeout.hello` (default 5 s).
#[must_use]
pub fn forward_hello_deadline(timeout_hello: Duration) -> Duration {
    at_least_one_ms(timeout_hello)
}

/// Listener header read timeout derived from `timeout.hello` (default 5 s).
#[must_use]
pub fn listener_header_read_timeout(timeout_hello: Duration) -> Duration {
    at_least_one_ms(timeout_hello)
}

/// Listener accept-error pause derived from `governor.sample_interval`
/// (default 1 s).
#[must_use]
pub fn listener_accept_pause(sample_interval: Duration) -> Duration {
    at_least_one_ms(sample_interval)
}

/// HTTP listener shutdown grace derived from `timeout.close` (default 2 s).
#[must_use]
pub fn http_shutdown_grace(timeout_close: Duration) -> Duration {
    divide(timeout_close, 15)
}

/// Connection linger after refusal/error reply derived from `timeout.close`
/// (default 2 s).
#[must_use]
pub fn connection_linger(timeout_close: Duration) -> Duration {
    divide(timeout_close, 15)
}

/// Live-view capture start/stop timeout derived from `timeout.launch`
/// (default 10 s).
#[must_use]
pub fn live_view_start_within(timeout_launch: Duration) -> Duration {
    divide(timeout_launch, 3)
}

/// Default `browser_cache.max_unused_age` read from the catalog (30 days).
#[must_use]
pub fn browser_cache_default_max_unused_age() -> Duration {
    catalog_duration(&MAX_UNUSED_AGE)
}

/// Browser cache automatic clean-up cadence derived from
/// `browser_cache.max_unused_age` (default 24 h at 30 days).
#[must_use]
pub fn browser_cache_clean_up_cadence(max_unused_age: Duration) -> Duration {
    divide(max_unused_age, 30)
}

/// Audit log periodic pruning cadence derived from `audit.retention`
/// independently of `browser_cache.max_unused_age` (default 24 h; caps at
/// 24 h regardless of browser cache age and scales down when
/// `audit.retention` is shorter than one day) (#4945).
#[must_use]
pub fn audit_prune_every(audit_retention: Option<Duration>) -> Duration {
    let daily = Duration::from_hours(24);
    audit_retention.map_or(daily, |retention| at_least_one_ms(retention.min(daily)))
}

/// Saved identity periodic expiry sweep cadence derived from
/// `saved_identity.max_unused_age` (default 24 h; caps at 24 h and scales
/// down when `saved_identity.max_unused_age` is shorter than one day)
/// (ADRs 0059 and 0098; #1047).
#[must_use]
pub fn saved_identity_sweep_every(max_unused_age: Option<Duration>) -> Duration {
    let daily = Duration::from_hours(24);
    max_unused_age.map_or(daily, |age| at_least_one_ms(age.min(daily)))
}

/// Task owner drain warning delay derived from `timeout.close` (default 10 s).
#[must_use]
pub fn task_stop_told_after(timeout_close: Duration) -> Duration {
    divide(timeout_close, 3)
}

/// Analysis CPU pool worker idle keep-alive derived from `timeout.close`
/// (default 10 s).
#[must_use]
pub fn cpu_pool_keep_alive(timeout_close: Duration) -> Duration {
    divide(timeout_close, 3)
}

/// Run report and reader polling interval derived from
/// `governor.sample_interval` (default 1 s).
#[must_use]
pub fn run_poll(sample_interval: Duration) -> Duration {
    at_least_one_ms(sample_interval)
}

/// Total writer-lock retry backoff budget derived from
/// `governor.sample_interval` (default 1 s).
#[must_use]
pub fn run_lock_retry_total(sample_interval: Duration) -> Duration {
    at_least_one_ms(sample_interval)
}

/// Effect hold re-check interval derived from `governor.sample_interval`
/// (default 1 s).
#[must_use]
pub fn effect_hold_check(sample_interval: Duration) -> Duration {
    at_least_one_ms(sample_interval)
}

/// Secret provider retry initial wait derived from `timeout.secret`
/// (default 200 ms).
#[must_use]
pub fn secret_first_wait(timeout_secret: Duration) -> Duration {
    divide(timeout_secret, 150)
}

/// Secret provider retry maximum wait derived from `timeout.secret`
/// (default 5 s).
#[must_use]
pub fn secret_longest_wait(timeout_secret: Duration) -> Duration {
    divide(timeout_secret, 6)
}

/// Plugin proxy handshake timeout derived from `timeout.plugin` (default 10 s).
#[must_use]
pub fn plugin_proxy_handshake_timeout(timeout_plugin: Duration) -> Duration {
    divide(timeout_plugin, 3)
}

/// Plugin resource poll interval derived from `governor.sample_interval`
/// (default 50 ms).
#[must_use]
pub fn plugin_resource_poll(sample_interval: Duration) -> Duration {
    divide(sample_interval, 20)
}

/// Plugin heartbeat (`$/ping`) interval derived from `timeout.plugin`
/// (default 5 s, matching `goodfetch_protocol::plugin::PING_INTERVAL`).
#[must_use]
pub fn plugin_ping_interval(timeout_plugin: Duration) -> Duration {
    divide(timeout_plugin, 6)
}

/// Plugin crash restart initial backoff derived from `timeout.plugin`
/// (default 1 s).
#[must_use]
pub fn plugin_backoff_initial(timeout_plugin: Duration) -> Duration {
    divide(timeout_plugin, 30)
}

/// Plugin crash restart maximum backoff derived from `timeout.plugin`
/// (default 30 s).
#[must_use]
pub fn plugin_backoff_max(timeout_plugin: Duration) -> Duration {
    at_least_one_ms(timeout_plugin)
}

/// Checkpoint storage retry base backoff derived from `timeout.first_byte`
/// (default 100 ms).
#[must_use]
pub fn checkpoint_base_backoff(timeout_first_byte: Duration) -> Duration {
    divide(timeout_first_byte, 300)
}

/// Checkpoint storage retry max backoff derived from `timeout.first_byte`
/// (default 5 s).
#[must_use]
pub fn checkpoint_max_backoff(timeout_first_byte: Duration) -> Duration {
    divide(timeout_first_byte, 6)
}

/// Checkpoint storage per-request timeout derived from `timeout.first_byte`
/// (default 60 s).
#[must_use]
pub fn checkpoint_request_timeout(timeout_first_byte: Duration) -> Duration {
    at_least_one_ms(timeout_first_byte.saturating_mul(2))
}

/// Cookie-expiry notification retry backoff derived from
/// `governor.sample_interval` (default 60 s).
#[must_use]
pub fn cookie_expiry_retry_backoff(sample_interval: Duration) -> Duration {
    at_least_one_ms(sample_interval.saturating_mul(60))
}

/// Non-lead Group member re-check interval derived from
/// `governor.sample_interval` (default 30 s).
#[must_use]
pub fn group_lead_recheck(sample_interval: Duration) -> Duration {
    at_least_one_ms(sample_interval.saturating_mul(30))
}

/// Cross-process Saved identity rescan ceiling derived from
/// `governor.sample_interval` (default 1 h).
#[must_use]
pub fn cross_process_rescan(sample_interval: Duration) -> Duration {
    at_least_one_ms(sample_interval.saturating_mul(3600))
}

/// Politeness quiet recovery window derived from `politeness.degraded_max`
/// (default 10 s).
#[must_use]
pub fn politeness_recovery(degraded_max: Duration) -> Duration {
    divide(degraded_max, 60)
}

/// Politeness dead-holder reclaim check interval derived from
/// `politeness.degraded_max` (default 30 s).
#[must_use]
pub fn politeness_reclaim_check(degraded_max: Duration) -> Duration {
    divide(degraded_max, 20)
}

/// Politeness woken-waiter grace window derived from `politeness.degraded_max`
/// (default 2 s).
#[must_use]
pub fn politeness_wake_grace(degraded_max: Duration) -> Duration {
    divide(degraded_max, 300)
}

/// Politeness store delegation TTL derived from `politeness.degraded_max`
/// (default 15 s).
#[must_use]
pub fn politeness_delegation_ttl(degraded_max: Duration) -> Duration {
    divide(degraded_max, 40)
}

/// Politeness store permit lease derived from `politeness.degraded_max`
/// (default 30 s).
#[must_use]
pub fn politeness_permit_lease(degraded_max: Duration) -> Duration {
    divide(degraded_max, 20)
}

/// Politeness store heartbeat TTL derived from `politeness.degraded_max`
/// (default 15 s).
#[must_use]
pub fn politeness_heartbeat_ttl(degraded_max: Duration) -> Duration {
    divide(degraded_max, 40)
}

/// Politeness store reconnect initial backoff derived from
/// `politeness.degraded_max` (default 100 ms).
#[must_use]
pub fn politeness_reconnect_initial(degraded_max: Duration) -> Duration {
    divide(degraded_max, 6000)
}

/// Politeness store reconnect max backoff derived from
/// `politeness.degraded_max` (default 5 s).
#[must_use]
pub fn politeness_reconnect_max(degraded_max: Duration) -> Duration {
    divide(degraded_max, 120)
}

/// Politeness store command timeout derived from `timeout.hello` (default 5 s).
#[must_use]
pub fn politeness_command_timeout(timeout_hello: Duration) -> Duration {
    at_least_one_ms(timeout_hello)
}

/// Politeness store actor tick floor derived from `politeness.degraded_max`
/// (default 15 ms).
#[must_use]
pub fn politeness_store_tick_min(degraded_max: Duration) -> Duration {
    divide(degraded_max, 40_000)
}

/// Politeness store actor tick ceiling derived from `politeness.degraded_max`
/// (default 50 ms).
#[must_use]
pub fn politeness_store_tick_max(degraded_max: Duration) -> Duration {
    divide(degraded_max, 12_000)
}

/// Group peer redirect read/write timeout derived from `timeout.hello`
/// (default 5 s).
#[must_use]
pub fn peer_redirect_timeout(timeout_hello: Duration) -> Duration {
    at_least_one_ms(timeout_hello)
}

/// Group peer redirect heartbeat TTL derived from `timeout.hello`
/// (default 5 s).
#[must_use]
pub fn peer_redirect_heartbeat_ttl(timeout_hello: Duration) -> Duration {
    at_least_one_ms(timeout_hello)
}

/// Group peer redirect heartbeat minimum interval derived from
/// `governor.sample_interval` (default 250 ms).
#[must_use]
pub fn peer_redirect_heartbeat_min(sample_interval: Duration) -> Duration {
    divide(sample_interval, 4)
}

/// Group peer opening timeout derived from `timeout.hello` (default 10 s).
#[must_use]
pub fn peer_opening_timeout(timeout_hello: Duration) -> Duration {
    at_least_one_ms(timeout_hello.saturating_mul(2))
}

/// Group peer feed/erasure/headroom retry interval derived from
/// `governor.sample_interval` (default 250 ms).
#[must_use]
pub fn peer_feed_retry(sample_interval: Duration) -> Duration {
    divide(sample_interval, 4)
}

/// Group peer control-state/confirmation retry interval derived from
/// `governor.sample_interval` (default 200 ms).
#[must_use]
pub fn peer_control_retry(sample_interval: Duration) -> Duration {
    divide(sample_interval, 5)
}

/// Group peer certificate renewal minimum retry floor derived from
/// `governor.sample_interval` (default 1 s).
#[must_use]
pub fn peer_renewal_retry_min(sample_interval: Duration) -> Duration {
    at_least_one_ms(sample_interval)
}

#[cfg(test)]
mod tests;
