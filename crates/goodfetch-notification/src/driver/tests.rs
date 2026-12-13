//! The driver through its interface, on the paused `Clock`, with a
//! scripted channel and the Run's run file: retries on the schedule,
//! `Retry-After`, permanent failures, resumes of the Run and the rate limit
//! under concurrent events.
#![expect(
    clippy::disallowed_methods,
    reason = "tests run on the test Clock (ADR 0059)"
)]

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use futures_util::future::join_all;
use goodfetch_counted_work::CountedWork;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::mask::{Mask, Masks, Reach, Redaction};
use goodfetch_engine::run_state::{RunState, RunStateOptions};
use goodfetch_engine::run_trace::{NotificationFailure, RunTrace};
use goodfetch_engine::secrets::PartyText;
use goodfetch_engine::sync::AsyncMutex as Mutex;
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::home::RUN_TRACE_NOTIFICATIONS;
use goodfetch_protocol::notifications::NotificationEvent;
use goodfetch_test_support::TestEnv;
use rstest::rstest;
use secrecy::SecretString;

use super::{Channel, Driver};
use crate::failure::Failure;
use crate::ledger::{Entry, Ledger, TABLES};
use crate::message::{EventId, Message};
use crate::rate_limit::RateLimit;

/// What the scripted channel's party answers one send.
#[derive(Debug)]
enum Answer {
    Fail(Failure),
    /// No answer ever: the send is in flight until it is dropped.
    Hang,
}

/// A channel whose party answers as scripted, then takes every message,
/// and which notes the second of each send.
struct Scripted {
    name: &'static str,
    clock: Clock,
    answers: Mutex<VecDeque<Answer>>,
    sent: Mutex<Vec<u64>>,
}

impl Scripted {
    fn new(clock: Clock, answers: impl IntoIterator<Item = Answer>) -> Self {
        Self::named("ops", clock, answers)
    }

    fn named(name: &'static str, clock: Clock, answers: impl IntoIterator<Item = Answer>) -> Self {
        Self {
            name,
            clock,
            answers: Mutex::new(answers.into_iter().collect()),
            sent: Mutex::new(Vec::new()),
        }
    }

    /// The second, from the start, of each send.
    async fn sent(&self) -> Vec<u64> {
        self.sent.lock().await.clone()
    }
}

impl Channel for Scripted {
    type Failure = Failure;

    fn name(&self) -> &'static str {
        self.name
    }

    fn destination(&self) -> &'static str {
        "hooks.example"
    }

    async fn send(&self, _: &Message) -> Result<(), Failure> {
        let second = self.clock.wall().duration_since(UNIX_EPOCH).unwrap();
        self.sent.lock().await.push(second.as_secs());
        let answer = self.answers.lock().await.pop_front();
        match answer {
            None => Ok(()),
            Some(Answer::Fail(failure)) => Err(failure),
            Some(Answer::Hang) => std::future::pending().await,
        }
    }

    fn map_failure(&self, failure: Failure) -> Failure {
        failure
    }
}

/// A Run's run file, opened by each engine that holds the Run in turn.
struct Run {
    env: TestEnv,
    owner: Arc<TaskOwner>,
    rate_limit: Arc<RateLimit>,
    clock: Clock,
}

impl Run {
    fn new(clock: Clock) -> Self {
        Self {
            env: TestEnv::in_memory(),
            owner: Arc::new(TaskOwner::root(BlockingPolicy::Inline)),
            rate_limit: Arc::new(RateLimit::new(clock)),
            clock,
        }
    }

    /// The driver of the engine that holds the Run at `epoch`.
    async fn driver(&self, epoch: u64) -> Driver {
        let state = RunState::open(
            self.env.folder().join("run.sqlite"),
            &RunStateOptions::default(),
            vec![TABLES],
            epoch,
            &self.owner,
        )
        .await
        .unwrap();
        Driver::new(Ledger::new(state), Arc::clone(&self.rate_limit), self.clock)
    }

    /// A driver wired to a [`RunTrace`] rooted at this Run's folder.
    async fn traced_driver(&self, epoch: u64, mask: Mask) -> Driver {
        let trace = RunTrace::new(
            Arc::clone(&self.owner),
            self.env.folder(),
            mask,
            CountedWork::default(),
            false,
        );
        self.driver(epoch).await.with_trace(trace)
    }

    /// Reads all [`NotificationFailure`] lines written to `trace/notifications.jsonl`.
    fn trace_failures(&self) -> Vec<NotificationFailure> {
        let path = self.env.folder().join(RUN_TRACE_NOTIFICATIONS);
        let Ok(raw) = std::fs::read_to_string(path) else {
            return Vec::new();
        };
        raw.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// Stops the engine that holds the Run, its run file's writer with it.
    async fn stop(&mut self, driver: Driver) {
        drop(driver);
        self.owner.wait().await;
        self.owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    }
}

fn message(event: &str) -> Message {
    Message {
        event_id: EventId::new(event).unwrap(),
        event: NotificationEvent::RUN_FAILED,
        run_id: None,
        schedule_id: None,
        product: Product::Collie,
        title: "A Run failed".to_owned(),
        text: "The Run stopped on an error.".to_owned(),
        link: None,
        occurred_at: UNIX_EPOCH,
    }
}

/// Covers: story:11-268
/// Covers: story:11-270
#[test]
fn a_transient_failure_is_sent_again_on_the_schedule_then_fails_in_the_ledger() {
    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(UNIX_EPOCH);
        let run = Run::new(clock);
        let driver = run.driver(1).await;
        let failures = (0..10).map(|_| Answer::Fail(Failure::ServerError));
        let channel = Scripted::new(clock, failures);

        let held = driver.deliver(&channel, &message("evt-1")).await.unwrap();

        let failed = Entry::Failed {
            attempt: 9,
            failure: "server_error".to_owned(),
        };
        assert_eq!(held, failed);
        // Immediately, then 5 s, 5 min, 30 min, 2 h, 5 h, 10 h, 14 h, 20 h
        // and 24 h after each failed attempt.
        assert_eq!(
            channel.sent().await,
            [
                0, 5, 305, 2_105, 9_305, 27_305, 63_305, 113_705, 185_705, 272_105
            ]
        );
        let entry = driver.ledger.entry(&message("evt-1").event_id, "ops").await;
        assert_eq!(entry.unwrap(), Some(failed));
    });
}

/// Covers: story:11-270
#[rstest]
#[case::unreachable(Failure::Unreachable, true)]
#[case::timeout(Failure::Timeout, true)]
#[case::rate_limited(Failure::RateLimited { retry_after: None }, true)]
#[case::server_error(Failure::ServerError, true)]
#[case::unrecognized(Failure::Unrecognized(PartyText::new("I'm a teapot")), true)]
#[case::unauthorized(Failure::Unauthorized, false)]
#[case::gone(Failure::Gone, false)]
#[case::rejected(Failure::Rejected, false)]
fn a_transient_failure_is_sent_again_and_a_permanent_one_fails_at_once(
    #[case] failure: Failure,
    #[case] transient: bool,
) {
    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(UNIX_EPOCH);
        let run = Run::new(clock);
        let driver = run.driver(1).await;
        let name = failure.name();
        let channel = Scripted::new(clock, [Answer::Fail(failure)]);

        let held = driver.deliver(&channel, &message("evt-1")).await.unwrap();

        if transient {
            assert_eq!(held, Entry::Delivered { attempt: 1 });
            assert_eq!(channel.sent().await, [0, 5]);
        } else {
            let failed = Entry::Failed {
                attempt: 0,
                failure: name.to_owned(),
            };
            assert_eq!(held, failed);
            assert_eq!(channel.sent().await, [0]);
        }
    });
}

/// Covers: story:11-270
#[rstest]
#[case::longer_than_the_schedule(60, 60)]
#[case::shorter_than_the_schedule(2, 5)]
#[case::longer_than_a_day(48 * 3600, 24 * 3600)]
fn retry_after_holds_the_next_attempt_back_for_up_to_a_day(
    #[case] retry_after: u64,
    #[case] next_second: u64,
) {
    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(UNIX_EPOCH);
        let run = Run::new(clock);
        let driver = run.driver(1).await;
        let limited = Failure::RateLimited {
            retry_after: Some(Duration::from_secs(retry_after)),
        };
        let channel = Scripted::new(clock, [Answer::Fail(limited)]);

        let held = driver.deliver(&channel, &message("evt-1")).await.unwrap();

        assert_eq!(held, Entry::Delivered { attempt: 1 });
        assert_eq!(channel.sent().await, [0, next_second]);
    });
}

/// Covers: story:11-268
#[test]
fn a_delivered_event_is_not_sent_again_after_the_run_resumes() {
    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(UNIX_EPOCH);
        let mut run = Run::new(clock);
        let channel = Scripted::new(clock, []);
        let driver = run.driver(1).await;
        driver.deliver(&channel, &message("evt-1")).await.unwrap();
        run.stop(driver).await;

        let resumed = run.driver(2).await;
        let held = resumed.deliver(&channel, &message("evt-1")).await.unwrap();

        assert_eq!(held, Entry::Delivered { attempt: 0 });
        assert_eq!(channel.sent().await, [0]);
    });
}

/// Covers: story:11-268
#[test]
fn an_attempt_in_flight_when_the_run_stopped_is_never_sent_again() {
    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(UNIX_EPOCH);
        let mut run = Run::new(clock);
        let channel = Scripted::new(clock, [Answer::Hang]);
        let driver = run.driver(1).await;
        let event = message("evt-1");
        tokio::time::timeout(Duration::from_secs(10), driver.deliver(&channel, &event))
            .await
            .unwrap_err();
        run.stop(driver).await;

        let resumed = run.driver(2).await;
        let held = resumed.deliver(&channel, &message("evt-1")).await.unwrap();

        assert_eq!(held, Entry::Uncertain { attempt: 0 });
        assert_eq!(channel.sent().await, [0]);
    });
}

/// Covers: story:11-268
#[test]
fn an_attempt_waiting_when_the_run_stopped_is_sent_when_due_after_it_resumes() {
    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(UNIX_EPOCH);
        let mut run = Run::new(clock);
        let channel = Scripted::new(clock, [Answer::Fail(Failure::Timeout)]);
        let driver = run.driver(1).await;
        let event = message("evt-1");
        tokio::time::timeout(Duration::from_secs(2), driver.deliver(&channel, &event))
            .await
            .unwrap_err();
        run.stop(driver).await;

        let resumed = run.driver(2).await;
        let held = resumed.deliver(&channel, &message("evt-1")).await.unwrap();

        assert_eq!(held, Entry::Delivered { attempt: 1 });
        assert_eq!(channel.sent().await, [0, 5]);
    });
}

/// Covers: story:11-270
#[test]
fn concurrent_events_to_one_destination_are_spaced_by_the_rate_limit() {
    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(UNIX_EPOCH);
        let run = Run::new(clock);
        let driver = run.driver(1).await;
        let channel = Scripted::new(clock, []);
        let messages: Vec<Message> = (0..8).map(|n| message(&format!("evt-{n}"))).collect();

        let held = join_all(messages.iter().map(|m| driver.deliver(&channel, m))).await;

        for entry in held {
            assert_eq!(entry.unwrap(), Entry::Delivered { attempt: 0 });
        }
        let mut sent = channel.sent().await;
        sent.sort_unstable();
        assert_eq!(sent, [0, 0, 0, 0, 0, 1, 2, 3]);
    });
}

/// Covers: story:11-270
#[rstest]
#[case::unreachable(Failure::Unreachable, "unreachable", true)]
#[case::timeout(Failure::Timeout, "timeout", true)]
#[case::rate_limited(Failure::RateLimited { retry_after: None }, "rate_limited", true)]
#[case::server_error(Failure::ServerError, "server_error", true)]
#[case::unrecognized(
    Failure::Unrecognized(PartyText::new("raw-party-error-body")),
    "unrecognized",
    true
)]
#[case::unauthorized(Failure::Unauthorized, "unauthorized", false)]
#[case::gone(Failure::Gone, "gone", false)]
#[case::rejected(Failure::Rejected, "rejected", false)]
fn each_delivery_failure_name_is_counted_once_in_the_run_trace_next_to_the_ledger(
    #[case] failure: Failure,
    #[case] expected_name: &str,
    #[case] transient: bool,
) {
    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(UNIX_EPOCH);
        let mut run = Run::new(clock);
        let mask = Masks::new().for_run(Redaction::On);
        let driver = run.traced_driver(1, mask.clone()).await;
        let channel = Scripted::new(clock, [Answer::Fail(failure)]);

        let held = driver.deliver(&channel, &message("evt-1")).await.unwrap();

        if transient {
            assert_eq!(held, Entry::Delivered { attempt: 1 });
        } else {
            assert_eq!(
                held,
                Entry::Failed {
                    attempt: 0,
                    failure: expected_name.to_owned(),
                }
            );
            // Resuming the Run must not recount an already-settled permanent failure.
            run.stop(driver).await;
            let resumed = run.traced_driver(2, mask).await;
            let reheld = resumed.deliver(&channel, &message("evt-1")).await.unwrap();
            assert_eq!(reheld, held);
            run.stop(resumed).await;
        }

        let raw = std::fs::read_to_string(run.env.folder().join(RUN_TRACE_NOTIFICATIONS)).unwrap();
        assert!(
            !raw.contains("raw-party-error-body"),
            "party error text must never appear in trace/notifications.jsonl: {raw}"
        );
        let recorded = run.trace_failures();
        assert_eq!(
            recorded,
            vec![NotificationFailure {
                channel: "ops".to_owned(),
                failure: expected_name.to_owned(),
                event_id: "evt-1".to_owned(),
                event: "run_failed".to_owned(),
                attempt: 0,
                transient,
                occurred_at: UNIX_EPOCH,
            }]
        );
    });
}

/// Covers: story:11-270
#[test]
fn multi_attempt_and_multi_channel_failures_are_each_counted_with_channel_and_attempt() {
    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(UNIX_EPOCH);
        let run = Run::new(clock);
        let driver = run
            .traced_driver(1, Masks::new().for_run(Redaction::On))
            .await;
        let ops = Scripted::named(
            "ops",
            clock,
            [
                Answer::Fail(Failure::Timeout),
                Answer::Fail(Failure::RateLimited { retry_after: None }),
                Answer::Fail(Failure::ServerError),
            ],
        );
        let billing = Scripted::named("billing", clock, [Answer::Fail(Failure::Rejected)]);

        let ops_outcome = driver.deliver(&ops, &message("evt-multi")).await.unwrap();
        let billing_outcome = driver
            .deliver(&billing, &message("evt-multi"))
            .await
            .unwrap();

        assert_eq!(ops_outcome, Entry::Delivered { attempt: 3 });
        assert_eq!(
            billing_outcome,
            Entry::Failed {
                attempt: 0,
                failure: "rejected".to_owned(),
            }
        );

        let recorded = run.trace_failures();
        assert_eq!(recorded.len(), 4);
        assert_eq!(
            recorded[0],
            NotificationFailure {
                channel: "ops".to_owned(),
                failure: "timeout".to_owned(),
                event_id: "evt-multi".to_owned(),
                event: "run_failed".to_owned(),
                attempt: 0,
                transient: true,
                occurred_at: UNIX_EPOCH,
            }
        );
        assert_eq!(
            recorded[1],
            NotificationFailure {
                channel: "ops".to_owned(),
                failure: "rate_limited".to_owned(),
                event_id: "evt-multi".to_owned(),
                event: "run_failed".to_owned(),
                attempt: 1,
                transient: true,
                occurred_at: UNIX_EPOCH + Duration::from_secs(5),
            }
        );
        assert_eq!(
            recorded[2],
            NotificationFailure {
                channel: "ops".to_owned(),
                failure: "server_error".to_owned(),
                event_id: "evt-multi".to_owned(),
                event: "run_failed".to_owned(),
                attempt: 2,
                transient: true,
                occurred_at: UNIX_EPOCH + Duration::from_secs(305),
            }
        );
        assert_eq!(
            recorded[3],
            NotificationFailure {
                channel: "billing".to_owned(),
                failure: "rejected".to_owned(),
                event_id: "evt-multi".to_owned(),
                event: "run_failed".to_owned(),
                attempt: 0,
                transient: false,
                occurred_at: UNIX_EPOCH + Duration::from_secs(2_105),
            }
        );
    });
}

/// Covers: story:11-270
#[test]
fn first_attempt_delivery_and_uncertain_attempts_write_no_notification_trace_file() {
    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(UNIX_EPOCH);
        let run = Run::new(clock);
        let driver = run
            .traced_driver(1, Masks::new().for_run(Redaction::On))
            .await;
        let ok_channel = Scripted::named("ok", clock, []);
        let uncertain_channel = Scripted::named("uncertain", clock, [Answer::Fail(Failure::Uncertain)]);

        assert_eq!(
            driver.deliver(&ok_channel, &message("evt-ok")).await.unwrap(),
            Entry::Delivered { attempt: 0 }
        );
        assert_eq!(
            driver
                .deliver(&uncertain_channel, &message("evt-uncertain"))
                .await
                .unwrap(),
            Entry::Uncertain { attempt: 0 }
        );
        assert!(
            !run.env.folder().join(RUN_TRACE_NOTIFICATIONS).exists(),
            "first-attempt deliveries and uncertain outcomes must not open trace/notifications.jsonl"
        );
    });
}

/// Covers: story:11-270
#[test]
fn trace_failure_logging_masks_secrets_and_ignores_trace_io_errors() {
    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(UNIX_EPOCH);
        let run = Run::new(clock);
        let mask = Masks::new().for_run(Redaction::On);
        mask.join(
            "hook.secret",
            &SecretString::from("s3cr3t-value"),
            Reach::Value,
        );
        let driver = run.traced_driver(1, mask).await;
        let channel = Scripted::named("ops-s3cr3t-value", clock, [Answer::Fail(Failure::Gone)]);

        let held = driver
            .deliver(&channel, &message("evt-mask"))
            .await
            .unwrap();
        assert_eq!(
            held,
            Entry::Failed {
                attempt: 0,
                failure: "gone".to_owned(),
            }
        );
        let recorded = run.trace_failures();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].channel, "ops-%hook.secret%");
        assert_eq!(recorded[0].failure, "gone");

        // Block trace file creation by placing a directory at trace/notifications.jsonl:
        // delivery must still succeed and settle in the ledger.
        let io_run = Run::new(clock);
        let blocked = io_run.env.folder().join(RUN_TRACE_NOTIFICATIONS);
        std::fs::create_dir_all(&blocked).unwrap();
        let io_driver = io_run
            .traced_driver(1, Masks::new().for_run(Redaction::On))
            .await;
        let io_channel = Scripted::new(clock, [Answer::Fail(Failure::ServerError)]);
        let io_held = io_driver
            .deliver(&io_channel, &message("evt-io"))
            .await
            .unwrap();
        assert_eq!(io_held, Entry::Delivered { attempt: 1 });
    });
}
