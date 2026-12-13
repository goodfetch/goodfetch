//! Deterministic benchmark scenarios for `goodfetch-notification` (ADR 0071):
//! deterministic event-ID generation, run-tag selector matching, quarantine
//! message formatting, and GCRA per-destination rate-limit turn scheduling.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use goodfetch_engine::clock::Clock;
use goodfetch_engine::plugin_host::instance::QuarantineEvent;
use goodfetch_notification::channels::matches_runs;
use goodfetch_notification::dispatch::deterministic_event_id;
use goodfetch_notification::message::EventId;
use goodfetch_notification::plugin_quarantine;
use goodfetch_notification::rate_limit::RateLimit;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::run::RunId;

pub(crate) fn event_ids_and_matching(repeats: usize) -> usize {
    let tags = vec![
        "prod".to_owned(),
        "eu-west".to_owned(),
        "nightly".to_owned(),
    ];
    let selectors = [Some("prod"), Some("staging"), Some("nightly"), None];
    let run_id = RunId::parse("run_01jdq8x2y50000000000000000").expect("invariant: valid RunId");
    let occurred_at = UNIX_EPOCH + Duration::from_hours(491_001);
    let mut checksum = 0usize;

    for idx in 0..repeats {
        let idx_str = idx.to_string();
        let event_id = deterministic_event_id("run", &["bench", &idx_str], "run_failed");
        let parsed = EventId::new(event_id.as_str()).expect("invariant: generated ID validates");
        checksum += parsed.as_str().len();
        if matches_runs(selectors[idx % selectors.len()], &tags) {
            checksum += 1;
        }
        if idx % 10 == 0 {
            let msg = plugin_quarantine::message(&QuarantineEvent {
                plugin: "demo-plugin".to_owned(),
                run_id: Some(run_id.clone()),
                product: Product::Collie,
                crashes: 3,
                reason: "plugin_crashed".to_owned(),
                occurred_at,
            });
            checksum += msg.title.len() + msg.text.len();
        }
    }
    assert!(checksum > 0, "notification helpers must produce output");
    checksum
}

#[expect(
    clippy::disallowed_methods,
    reason = "benchmark drives RateLimit on deterministic paused Clock (ADR 0059)"
)]
pub(crate) fn rate_limit_turns(destinations: usize) -> usize {
    let runtime = goodfetch_runtime::current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .expect("invariant: current-thread paused runtime builds");
    runtime.block_on(async move {
        let limiter = RateLimit::new(Clock::paused(SystemTime::UNIX_EPOCH));
        let mut granted = 0usize;
        for idx in 0..destinations {
            let dest = format!("webhook://dest-{}.example/hook", idx % 25);
            limiter.wait_turn(&dest).await;
            granted += 1;
        }
        assert_eq!(granted, destinations);
        granted
    })
}
