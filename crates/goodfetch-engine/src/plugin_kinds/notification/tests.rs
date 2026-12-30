//! Unit tests for [`SdkNotificationChannel`] uncertain-call reporting
//! (`UncertainReporter` on deadline expiry, in-flight Connection drop, and
//! in-flight future drop, ADRs 0027 and 0104).
#![expect(
    clippy::disallowed_methods,
    reason = "tests run on the paused Clock (ADR 0059)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "test recorder uses std::sync::Mutex only for synchronous pushes, never across an `.await`, outside loom (ADR 0060)"
)]

use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use futures_util::future::BoxFuture;
use goodfetch_protocol::effect::UncertainReason;
use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject};
use goodfetch_protocol::notifications::NotificationEvent;
use goodfetch_protocol::plugin::notification::{
    NOTIFICATION_HANDLER_FAILED, NotificationSendParams,
};
use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_PLUGIN};
use serde_json::Map;

use super::{NotificationDriver, NotificationSendFailure, SdkNotificationChannel};
use crate::call_error::CallError;
use crate::client::{Client, Outgoing};
use crate::clock::Clock;
use crate::deadline::Deadline;
use crate::plugin_host::instance::{UncertainCall, UncertainReporter};
use crate::plugin_kinds::{Accounts, Failure, PluginCall};
use crate::wire::Received;

#[derive(Debug, Default)]
struct RecordedUncertain(Mutex<Vec<UncertainCall>>);

impl RecordedUncertain {
    fn snapshot(&self) -> Vec<UncertainCall> {
        self.0.lock().unwrap().clone()
    }
}

impl UncertainReporter for RecordedUncertain {
    fn report(&self, call: UncertainCall) {
        self.0.lock().unwrap().push(call);
    }
}

struct NoopAccounts;

impl Accounts for NoopAccounts {
    fn call_starts<'call>(
        &'call self,
        _call: &'call PluginCall<'call>,
    ) -> BoxFuture<'call, Result<(), CallError>> {
        Box::pin(async { Ok(()) })
    }

    fn call_ended<'call>(
        &'call self,
        _call: &'call PluginCall<'call>,
    ) -> BoxFuture<'call, Result<(), CallError>> {
        Box::pin(async { Ok(()) })
    }
}

fn sample_params() -> NotificationSendParams {
    NotificationSendParams {
        event_id: "evt_sdk_uncertain_1".to_owned(),
        event: NotificationEvent::RUN_FAILED,
        text: "Run failed".to_owned(),
        link: None,
        handler: None,
    }
}

/// When an SDK `notification.send` handler does not answer before its deadline,
/// `SdkNotificationChannel::send_under` sends `$/cancel`, reports `UncertainCall`
/// to the attached `UncertainReporter` once, and returns `Uncertain(DeadlineExceeded)`.
///
/// Covers: `story:11-269`, `setting:notifications.channels`
#[test]
fn sdk_notification_deadline_expiry_reports_uncertain_and_cancels() {
    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(UNIX_EPOCH + Duration::from_hours(490_000));
        let (client, mut outgoing) = Client::new();
        let channel = SdkNotificationChannel::new(
            "custom_sdk".to_owned(),
            "custom_sdk".to_owned(),
            client,
            clock,
        );
        let deadline = Deadline::given(&TIMEOUT_PLUGIN, 500, SettingsLayer::Default);
        let uncertain = Arc::new(RecordedUncertain::default());
        let driver =
            NotificationDriver::new("custom_sdk", &channel, &NoopAccounts, &clock, &deadline)
                .with_uncertain(Arc::clone(&uncertain) as Arc<dyn UncertainReporter>);

        let params = sample_params();
        let send_fut = driver.send(&params);
        tokio::pin!(send_fut);

        let (sent_id, _reply) = tokio::select! {
            biased;
            res = &mut send_fut => panic!("expected request before completion, got {res:?}"),
            req = outgoing.recv() => match req {
                Some(Outgoing::Request { id, method, reply, .. }) => {
                    assert_eq!(method, "notification.send");
                    (id, reply)
                }
                _ => panic!("expected Outgoing::Request"),
            }
        };

        tokio::time::advance(Duration::from_secs(1)).await;
        let outcome = send_fut.await;

        assert!(
            matches!(
                outcome,
                Err(NotificationSendFailure::Uncertain(
                    Failure::DeadlineExceeded(_)
                ))
            ),
            "expected Uncertain(DeadlineExceeded), got {outcome:?}"
        );
        match outgoing.try_recv() {
            Ok(Outgoing::Cancel(cancel_id)) => assert_eq!(cancel_id, sent_id),
            _ => panic!("expected Outgoing::Cancel({sent_id:?})"),
        }
        let reported = uncertain.snapshot();
        assert_eq!(
            reported.len(),
            1,
            "expected exactly 1 UncertainCall: {reported:?}"
        );
        assert_eq!(reported[0].plugin, "custom_sdk");
        assert_eq!(reported[0].call_id, sent_id);
        assert_eq!(reported[0].method, "notification.send");
        assert_eq!(reported[0].reason, UncertainReason::Interrupted);
    });
}

/// Dropping an in-flight `SdkNotificationChannel::send_under` future reports
/// `UncertainCall` immediately to the attached `UncertainReporter`.
///
/// Covers: `story:11-269`, `setting:notifications.channels`
#[test]
fn sdk_notification_in_flight_drop_reports_uncertain_once() {
    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(UNIX_EPOCH + Duration::from_hours(490_000));
        let (client, mut outgoing) = Client::new();
        let channel = SdkNotificationChannel::new(
            "custom_sdk".to_owned(),
            "custom_sdk".to_owned(),
            client,
            clock,
        );
        let deadline = Deadline::given(&TIMEOUT_PLUGIN, 5_000, SettingsLayer::Default);
        let uncertain = Arc::new(RecordedUncertain::default());
        let driver =
            NotificationDriver::new("custom_sdk", &channel, &NoopAccounts, &clock, &deadline)
                .with_uncertain(Arc::clone(&uncertain) as Arc<dyn UncertainReporter>);

        let params = sample_params();
        let sent_id = {
            let send_fut = driver.send(&params);
            tokio::pin!(send_fut);
            let (sent_id, _reply) = tokio::select! {
                biased;
                res = &mut send_fut => panic!("expected request before completion, got {res:?}"),
                req = outgoing.recv() => match req {
                    Some(Outgoing::Request { id, reply, .. }) => (id, reply),
                    _ => panic!("expected Outgoing::Request"),
                }
            };
            assert!(
                uncertain.snapshot().is_empty(),
                "must not report uncertain while still waiting"
            );
            sent_id
            // `send_fut` is dropped here while in flight.
        };

        let reported = uncertain.snapshot();
        assert_eq!(
            reported.len(),
            1,
            "expected 1 UncertainCall on drop: {reported:?}"
        );
        assert_eq!(reported[0].plugin, "custom_sdk");
        assert_eq!(reported[0].call_id, sent_id);
        assert_eq!(reported[0].method, "notification.send");
        assert_eq!(reported[0].reason, UncertainReason::Interrupted);
    });
}

/// Dropping the Connection reply channel while an SDK `notification.send` call
/// is in flight reports `UncertainCall` and returns `Uncertain`.
///
/// Covers: `story:11-269`, `setting:notifications.channels`
#[test]
fn sdk_notification_in_flight_connection_drop_reports_uncertain() {
    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(UNIX_EPOCH + Duration::from_hours(490_000));
        let (client, mut outgoing) = Client::new();
        let channel = SdkNotificationChannel::new(
            "custom_sdk".to_owned(),
            "custom_sdk".to_owned(),
            client,
            clock,
        );
        let deadline = Deadline::given(&TIMEOUT_PLUGIN, 5_000, SettingsLayer::Default);
        let uncertain = Arc::new(RecordedUncertain::default());
        let driver =
            NotificationDriver::new("custom_sdk", &channel, &NoopAccounts, &clock, &deadline)
                .with_uncertain(Arc::clone(&uncertain) as Arc<dyn UncertainReporter>);

        let params = sample_params();
        let responder = tokio::spawn(async move {
            let Some(Outgoing::Request { id, reply, .. }) = outgoing.recv().await else {
                panic!("expected Outgoing::Request");
            };
            drop(reply);
            id
        });

        let outcome = driver.send(&params).await;
        let sent_id = responder.await.unwrap();

        assert!(
            matches!(outcome, Err(NotificationSendFailure::Uncertain(_))),
            "in-flight disconnect must be Uncertain, got {outcome:?}"
        );
        let reported = uncertain.snapshot();
        assert_eq!(reported.len(), 1);
        assert_eq!(reported[0].call_id, sent_id);
        assert_eq!(reported[0].reason, UncertainReason::Interrupted);
    });
}

/// Clean delivery, clean answered handler errors, and pre-send closed
/// Connections never report `UncertainCall`.
///
/// Covers: `story:11-269`, `setting:notifications.channels`
#[test]
fn sdk_notification_clean_outcomes_report_no_uncertain() {
    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(UNIX_EPOCH + Duration::from_hours(490_000));
        let deadline = Deadline::given(&TIMEOUT_PLUGIN, 5_000, SettingsLayer::Default);
        let uncertain = Arc::new(RecordedUncertain::default());
        let params = sample_params();

        // 1. Clean success.
        let (client, mut outgoing) = Client::new();
        let channel = SdkNotificationChannel::new(
            "custom_sdk".to_owned(),
            "custom_sdk".to_owned(),
            client,
            clock,
        );
        let driver =
            NotificationDriver::new("custom_sdk", &channel, &NoopAccounts, &clock, &deadline)
                .with_uncertain(Arc::clone(&uncertain) as Arc<dyn UncertainReporter>);
        let ok_task = tokio::spawn(async move {
            let Some(Outgoing::Request { reply, .. }) = outgoing.recv().await else {
                panic!("expected Outgoing::Request");
            };
            let _ = reply.send(Ok(Received::of_json(r#"{"delivered":true}"#.to_owned())));
        });
        driver.send(&params).await.expect("clean delivery succeeds");
        ok_task.await.unwrap();

        // 2. Clean answered handler error.
        let (client, mut outgoing) = Client::new();
        let channel = SdkNotificationChannel::new(
            "custom_sdk".to_owned(),
            "custom_sdk".to_owned(),
            client,
            clock,
        );
        let driver =
            NotificationDriver::new("custom_sdk", &channel, &NoopAccounts, &clock, &deadline)
                .with_uncertain(Arc::clone(&uncertain) as Arc<dyn UncertainReporter>);
        let err_task = tokio::spawn(async move {
            let Some(Outgoing::Request { reply, .. }) = outgoing.recv().await else {
                panic!("expected Outgoing::Request");
            };
            let _ = reply.send(Err(ErrorObject {
                code: -32000,
                message: "handler rejected".to_owned(),
                data: ErrorData {
                    code: NOTIFICATION_HANDLER_FAILED.name.to_owned(),
                    retryable: false,
                    details: Map::new(),
                },
            }));
        });
        let err_outcome = driver.send(&params).await;
        err_task.await.unwrap();
        assert!(
            matches!(err_outcome, Err(NotificationSendFailure::Failed(_))),
            "answered error must be Failed, got {err_outcome:?}"
        );

        // 3. Connection already closed before send_raw.
        let (client, outgoing) = Client::new();
        drop(outgoing);
        let channel = SdkNotificationChannel::new(
            "custom_sdk".to_owned(),
            "custom_sdk".to_owned(),
            client,
            clock,
        );
        let driver =
            NotificationDriver::new("custom_sdk", &channel, &NoopAccounts, &clock, &deadline)
                .with_uncertain(Arc::clone(&uncertain) as Arc<dyn UncertainReporter>);
        let closed_outcome = driver.send(&params).await;
        assert!(
            matches!(closed_outcome, Err(NotificationSendFailure::Failed(_))),
            "pre-send unavailable must be Failed, got {closed_outcome:?}"
        );

        assert!(
            uncertain.snapshot().is_empty(),
            "clean outcomes must never report UncertainCall: {:?}",
            uncertain.snapshot()
        );
    });
}

#[test]
fn notification_driver_records_handler_failure_on_sdk_exception_and_malformed() {
    use std::sync::Mutex;

    struct RecordingAccounts {
        recorded: Arc<Mutex<Vec<crate::run_trace::HandlerFailureEntry>>>,
    }

    impl Accounts for RecordingAccounts {
        fn call_starts<'call>(
            &'call self,
            _call: &'call PluginCall<'call>,
        ) -> BoxFuture<'call, Result<(), CallError>> {
            Box::pin(async { Ok(()) })
        }

        fn call_ended<'call>(
            &'call self,
            _call: &'call PluginCall<'call>,
        ) -> BoxFuture<'call, Result<(), CallError>> {
            Box::pin(async { Ok(()) })
        }

        fn record_handler_failure<'call>(
            &'call self,
            entry: crate::run_trace::HandlerFailureEntry,
        ) -> BoxFuture<'call, ()> {
            self.recorded.lock().unwrap().push(entry);
            Box::pin(async {})
        }
    }

    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::system();
        let deadline = Deadline::of_resolved(None, &TIMEOUT_PLUGIN);
        let params = sample_params();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let accounts = RecordingAccounts {
            recorded: Arc::clone(&recorded),
        };

        // 1. Answered exception.
        let (client, mut outgoing) = Client::new();
        let channel =
            SdkNotificationChannel::new("pager".to_owned(), "pager".to_owned(), client, clock);
        let driver = NotificationDriver::new("pager", &channel, &accounts, &clock, &deadline);
        let err_task = tokio::spawn(async move {
            let Some(Outgoing::Request { reply, .. }) = outgoing.recv().await else {
                panic!("expected Outgoing::Request");
            };
            let mut details = Map::new();
            details.insert(
                "exception_type".to_owned(),
                serde_json::Value::from("WebhookError"),
            );
            details.insert(
                "exception_message".to_owned(),
                serde_json::Value::from("500 from pager"),
            );
            let _ = reply.send(Err(ErrorObject {
                code: -32000,
                message: "500 from pager".to_owned(),
                data: ErrorData {
                    code: NOTIFICATION_HANDLER_FAILED.name.to_owned(),
                    retryable: false,
                    details,
                },
            }));
        });
        let _ = driver.send(&params).await.unwrap_err();
        err_task.await.unwrap();

        // 2. Malformed answer (`delivered: false`).
        let (client, mut outgoing) = Client::new();
        let channel =
            SdkNotificationChannel::new("pager".to_owned(), "pager".to_owned(), client, clock);
        let driver = NotificationDriver::new("pager", &channel, &accounts, &clock, &deadline);
        let bad_task = tokio::spawn(async move {
            let Some(Outgoing::Request { reply, .. }) = outgoing.recv().await else {
                panic!("expected Outgoing::Request");
            };
            let _ = reply.send(Ok(Received::of_json(r#"{"delivered":false}"#.to_owned())));
        });
        let _ = driver.send(&params).await.unwrap_err();
        bad_task.await.unwrap();

        let entries = recorded.lock().unwrap();
        assert_eq!(entries.len(), 2, "{entries:?}");
        assert_eq!(entries[0].name.as_deref(), Some("pager"));
        assert_eq!(
            entries[0].operation.as_deref(),
            Some(goodfetch_protocol::plugin::notification::NOTIFICATION_SEND)
        );
        assert_eq!(entries[0].exception.exception_type, "WebhookError");
        assert_eq!(entries[0].exception.message, "500 from pager");
        assert_eq!(entries[1].exception.exception_type, "MalformedAnswer");
    });
}
