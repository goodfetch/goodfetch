//! On-demand high-rate CDP event-storm benchmark (10,000 to 50,000 events/s,
//! Spec #4662 / ticket #4699).
//!
//! Exercises two regimes over an in-memory CDP pipe:
//! 1. Sustained high-rate event delivery to a fast subscriber (verifying zero
//!    drops and reporting achieved events/s).
//! 2. Concurrent fast + stalled lagging subscriber past the 4,096-event
//!    bounded queue cap (`EVENTS`), verifying the slow subscriber terminates
//!    cleanly with [`SubscriptionEnd::FellBehind`] while the fast subscriber
//!    receives every event without blocking.
//!
//! Kept as an `[[example]]` rather than a `[[bench]]` so `xtask perf` never
//! runs high-rate wall-clock stress loops under Valgrind and fast PR merge
//! gates remain unaffected.
#![expect(
    clippy::cast_precision_loss,
    clippy::disallowed_methods,
    clippy::print_stdout,
    reason = "on-demand CDP event-storm benchmark uses wall-clock timing, f64 rate summaries, local tasks, and prints JSON summary to stdout (ADR 0071)"
)]

use std::time::{Duration, Instant};

use goodfetch_cdp::generated::runtime::ExecutionContextDestroyedEvent;
use goodfetch_cdp::{Connection, SessionId, SubscriptionEnd};
use goodfetch_counted_work::CountedWork;
use serde_json::json;
use tokio::io::AsyncWriteExt as _;

const SESSION_ID: &str = "STORM-SESSION-1";
const MIN_LAG_EVENTS: usize = 6_000;

struct Config {
    rate_per_sec: u64,
    events: usize,
}

fn parse_args() -> Config {
    let mut rate_per_sec = 25_000_u64;
    let mut events = 25_000_usize;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--smoke" => {
                rate_per_sec = 50_000;
                events = 6_000;
            }
            "--rate" => {
                let raw = args.next().expect("--rate requires an integer value");
                rate_per_sec = raw.parse().expect("--rate must be a positive integer");
            }
            "--events" => {
                let raw = args.next().expect("--events requires an integer value");
                events = raw.parse().expect("--events must be a positive integer");
            }
            other => panic!("unknown argument: {other}"),
        }
    }
    assert!(rate_per_sec > 0, "--rate must be > 0");
    assert!(events > 0, "--events must be > 0");
    Config {
        rate_per_sec,
        events,
    }
}

fn build_event_frame(index: usize) -> Vec<u8> {
    format!(
        "{{\"method\":\"Runtime.executionContextDestroyed\",\"sessionId\":\"{SESSION_ID}\",\"params\":{{\"executionContextId\":{index},\"executionContextUniqueId\":\"storm-{index}\"}}}}\0"
    )
    .into_bytes()
}

async fn pace_write_storm(
    mut writer: tokio::io::DuplexStream,
    events: usize,
    rate_per_sec: u64,
) -> Duration {
    let started = Instant::now();
    // Write in 1 ms pacing slices to hit 10k-50k events/s accurately without
    // per-event timer syscall overhead.
    let batch_size = ((rate_per_sec / 1_000).max(1) as usize).min(events);
    let mut sent = 0usize;
    let mut chunk = Vec::with_capacity(batch_size * 140);
    while sent < events {
        let take = (events - sent).min(batch_size);
        chunk.clear();
        for offset in 0..take {
            let frame = build_event_frame(sent + offset + 1);
            chunk.extend_from_slice(&frame);
        }
        writer
            .write_all(&chunk)
            .await
            .expect("invariant: duplex storm write succeeds");
        sent += take;

        let target_elapsed = Duration::from_secs_f64(sent as f64 / rate_per_sec as f64);
        if let Some(remaining) = target_elapsed.checked_sub(started.elapsed())
            && remaining >= Duration::from_millis(1)
        {
            tokio::time::sleep(remaining).await;
        }
    }
    let _ = writer.shutdown().await;
    started.elapsed()
}

async fn run_sustained_fast(config: &Config) -> serde_json::Value {
    let (client_read, browser_write) = tokio::io::duplex(512 * 1024);
    let (_browser_read, client_write) = tokio::io::duplex(4 * 1024);
    let (connection, driver) =
        Connection::new(client_read, client_write, CountedWork::default(), None);
    let session = SessionId(SESSION_ID.to_owned());
    let mut fast = connection.subscribe(Some(&session));

    let driver_task = tokio::spawn(driver.run());
    let started = Instant::now();
    let writer_task = tokio::spawn(pace_write_storm(
        browser_write,
        config.events,
        config.rate_per_sec,
    ));

    let mut received = 0usize;
    while let Some(event) = fast.next().await {
        if event.read::<ExecutionContextDestroyedEvent>().is_some() {
            received += 1;
        }
    }
    let elapsed = started.elapsed();
    let write_elapsed = writer_task.await.expect("invariant: storm writer finishes");
    let ended = fast.ended();
    drop(connection);
    let _ = driver_task.await;

    assert_eq!(
        received, config.events,
        "fast subscriber dropped events during storm"
    );
    assert_eq!(
        ended,
        Some(SubscriptionEnd::Disconnected),
        "fast subscriber ended unexpectedly: {ended:?}"
    );

    let achieved_rate = received as f64 / elapsed.as_secs_f64().max(1e-9);
    json!({
        "target_rate_per_sec": config.rate_per_sec,
        "events": config.events,
        "received": received,
        "write_ms": write_elapsed.as_secs_f64() * 1_000.0,
        "total_ms": elapsed.as_secs_f64() * 1_000.0,
        "achieved_events_per_sec": achieved_rate,
    })
}

async fn run_lagging_backpressure(config: &Config) -> serde_json::Value {
    let storm_events = config.events.max(MIN_LAG_EVENTS);
    let (client_read, browser_write) = tokio::io::duplex(512 * 1024);
    let (_browser_read, client_write) = tokio::io::duplex(4 * 1024);
    let (connection, driver) =
        Connection::new(client_read, client_write, CountedWork::default(), None);
    let session = SessionId(SESSION_ID.to_owned());

    let mut fast = connection.subscribe(Some(&session));
    let mut slow = connection.subscribe(Some(&session));

    let driver_task = tokio::spawn(driver.run());
    let started = Instant::now();
    let writer_task = tokio::spawn(pace_write_storm(
        browser_write,
        storm_events,
        config.rate_per_sec,
    ));

    let mut fast_received = 0usize;
    while let Some(event) = fast.next().await {
        if event.read::<ExecutionContextDestroyedEvent>().is_some() {
            fast_received += 1;
        }
    }
    let fast_ended = fast.ended();
    let _ = writer_task.await.expect("invariant: storm writer finishes");

    // Now drain the stalled slow subscriber and verify it terminated cleanly
    // with SubscriptionEnd::FellBehind.
    let mut slow_drained = 0usize;
    while slow.next().await.is_some() {
        slow_drained += 1;
    }
    let slow_ended = slow.ended();
    let elapsed = started.elapsed();

    drop(connection);
    let _ = driver_task.await;

    assert_eq!(
        fast_received, storm_events,
        "fast subscriber must receive every event while slow subscriber stalls"
    );
    assert_eq!(fast_ended, Some(SubscriptionEnd::Disconnected));
    assert_eq!(
        slow_ended,
        Some(SubscriptionEnd::FellBehind),
        "lagging subscriber must terminate with SubscriptionEnd::FellBehind, got {slow_ended:?}"
    );
    assert!(
        slow_drained <= 4_096,
        "lagging subscriber buffered more than EVENTS=4096 events: {slow_drained}"
    );

    json!({
        "storm_events": storm_events,
        "fast_received": fast_received,
        "slow_drained_before_end": slow_drained,
        "slow_ended": format!("{slow_ended:?}"),
        "elapsed_ms": elapsed.as_secs_f64() * 1_000.0,
    })
}

fn main() {
    let config = parse_args();
    let runtime = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("invariant: multi-thread bench runtime starts");
    let report = runtime.block_on(async move {
        let sustained = run_sustained_fast(&config).await;
        let backpressure = run_lagging_backpressure(&config).await;
        json!({
            "benchmark": "cdp-event-storm",
            "sustained_fast": sustained,
            "lagging_backpressure": backpressure,
        })
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&report).expect("invariant: JSON report serializes")
    );
}
