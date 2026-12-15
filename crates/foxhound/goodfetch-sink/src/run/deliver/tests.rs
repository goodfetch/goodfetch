//! A busy destination after staging is a finish failure. Retrying must
//! preserve the failure streak, even when there are no new Records.
#![expect(
    clippy::disallowed_methods,
    reason = "use a paused Clock and hold a write transaction on the test destination"
)]

use std::path::Path;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::tasks::BlockingPolicy;
use goodfetch_protocol::foxhound::sink::WriteMode;
use goodfetch_test_support::TestEnv;

use super::*;
use crate::schedule::{PAUSE_AFTER, PauseReason, SinkNotificationEvent};
use crate::sqlite::SqliteSink;

fn replacement(path: &Path, run_epoch: u64, clock: Clock) -> Arc<Mutex<Driver<BuiltInSink>>> {
    let db = Connection::open(path).unwrap();
    db.busy_timeout(Duration::ZERO).unwrap();
    let sink = SqliteSink::new(db, "records").with_mode(WriteMode::Replace);
    let run = RunCopy {
        run_id: "swap".to_owned(),
        run_epoch,
    };
    let mut driver =
        Driver::new("mine", BuiltInSink::Sqlite(sink), run, Vec::new()).with_clock(clock);
    driver.probe().unwrap();
    Arc::new(Mutex::new(driver))
}

async fn last_pass(
    driver: &Arc<Mutex<Driver<BuiltInSink>>>,
    owner: &TaskOwner,
) -> Option<PassOutput> {
    let run = Connection::open_in_memory().unwrap();
    let status = driver.lock().deliver_pass(&run, true).unwrap();
    conclude(driver, "mine", status, true, owner, FinishFence::None).await
}

#[tokio::test(start_paused = true)]
async fn a_busy_swap_retries_then_pauses_without_a_false_recovery() {
    let env = TestEnv::new();
    let path = env.folder().join("busy.sqlite");
    let clock = Clock::paused(SystemTime::UNIX_EPOCH);
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let driver = replacement(&path, 1, clock);
    let blocker = Connection::open(&path).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();

    let first = last_pass(&driver, &owner).await.unwrap();
    assert!(matches!(first.next, Next::Retry(wait) if wait == Duration::from_secs(5)));
    assert_eq!(first.state_row.status, SinkStatus::Behind);
    assert_eq!(first.notifications.len(), 1);
    assert_eq!(first.notifications[0].event, SinkNotificationEvent::Behind);
    clock.sleep(Duration::from_secs(5)).await;
    let second = last_pass(&driver, &owner).await.unwrap();
    assert!(matches!(second.next, Next::Retry(wait) if wait == Duration::from_mins(5)));
    assert_eq!(second.notifications, []);

    clock.sleep(PAUSE_AFTER).await;
    let paused = last_pass(&driver, &owner).await.unwrap();
    assert!(matches!(paused.next, Next::Stop));
    assert_eq!(paused.state_row.status, SinkStatus::Failed);
    assert_eq!(
        paused.state_row.paused_reason,
        Some(PauseReason::ThreeDaysFailing)
    );
    assert_eq!(paused.notifications.len(), 1);
    assert_eq!(paused.notifications[0].event, SinkNotificationEvent::Paused);
    owner.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_newer_swap_prevents_the_older_copy_from_publishing_a_report() {
    let env = TestEnv::new();
    let path = env.folder().join("fenced.sqlite");
    let clock = Clock::paused(SystemTime::UNIX_EPOCH);
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let old = replacement(&path, 1, clock);
    let new = replacement(&path, 2, clock);
    let output = last_pass(&new, &owner).await.unwrap();
    assert_eq!(output.state_row.status, SinkStatus::Complete);
    assert!(last_pass(&old, &owner).await.is_none());
    owner.stop().await;
}
