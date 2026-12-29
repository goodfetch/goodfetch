//! An uncapped peer can keep reading requests without ever answering them.

use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use goodfetch_protocol::connection::{DeadlineExceededDetails, HelloResult, WaitedFor};
use goodfetch_protocol::engine::ENGINE_INFO;
use goodfetch_protocol::error_code::ErrorCode;
use goodfetch_protocol::page::PAGE_GOTO;
use goodfetch_protocol::settings::{RunOrigin, SettingsLayer};
use goodfetch_rpc_client::call_bounds::CallBounds;
use goodfetch_rpc_client::in_flight::InFlightCap;
use goodfetch_rpc_client::write_queue::{self, QueuedLines, Unwritten};
use rstest::rstest;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::sync::oneshot;
use tokio_util::task::TaskTracker;

use super::admission::{Admission, Commands, Inbox};
use super::{
    CallFailure, Calls, Command, Deadline, DispatchEvidence, Outgoing, OutgoingParams, start,
};
use crate::handler::Streams;
use crate::transport::Link;

#[test]
fn abandoning_an_uncapped_call_releases_its_waiter_without_a_reply() {
    goodfetch_test_support::runtime().block_on(async {
        let (client, peer) = tokio::io::duplex(8192);
        let (reader, writer) = tokio::io::split(client);
        let mut lines = BufReader::new(peer).lines();
        let tracker = TaskTracker::new();
        let settings = json!({"connection": {"max_pending_calls": 1}});
        let sender = start(
            Link::new(reader, writer),
            &tokio::runtime::Handle::current(),
            &tracker,
            Streams::new(None, BTreeMap::new()),
            CallBounds::from_settings_map(settings.as_object().unwrap()).unwrap(),
            None,
        );

        for _ in 0..3 {
            let (reply, replied) = oneshot::channel();
            let call = Outgoing {
                method: ENGINE_INFO.name.into(),
                params: OutgoingParams::Owned(json!({})),
                timeout: None,
                reply,
                notified: None,
                on_sent: None,
                dispatched: None,
                streams_itself: false,
                resend: true,
            };
            let id = sender.call_noted(call, false);
            let admitted = id.get().expect("the preceding call released its place");
            let request: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(request["method"], ENGINE_INFO.name);
            assert_eq!(request["id"], admitted);
            sender.cancel_call(&id);
            assert!(
                tokio::time::timeout(Duration::from_secs(1), replied)
                    .await
                    .expect("an abandoned call waited for the peer")
                    .is_err()
            );
        }

        sender.close();
        tracker.close();
        tracker.wait().await;
        assert!(lines.next_line().await.unwrap().is_none());
    });
}

#[test]
fn frame_replace_line_keeps_unwritten_byte_count_exact() {
    let queued = Unwritten::default();
    let writer = Unwritten::default();

    let mut frame = queued.charge(vec![b'a'; 100]);
    assert_eq!(queued.bytes(), 100);

    // Shrinking (e.g. `"timeout": 1000` -> `"timeout": 600` or `"timeout": 1`).
    frame.replace_line(vec![b'b'; 96]);
    assert_eq!(queued.bytes(), 96);

    // Growing.
    frame.replace_line(vec![b'c'; 110]);
    assert_eq!(queued.bytes(), 110);

    // Equal length.
    frame.replace_line(vec![b'd'; 110]);
    assert_eq!(queued.bytes(), 110);

    // Transfer to writer and adjust after dispatch.
    frame.dispatch(&writer);
    assert_eq!((queued.bytes(), writer.bytes()), (0, 110));

    frame.replace_line(vec![b'e'; 105]);
    assert_eq!((queued.bytes(), writer.bytes()), (0, 105));

    drop(frame);
    assert_eq!((queued.bytes(), writer.bytes()), (0, 0));
}

fn engine_info_outgoing(
    index: u64,
    reply: oneshot::Sender<Result<Value, CallFailure>>,
) -> Outgoing {
    Outgoing {
        method: ENGINE_INFO.name.into(),
        params: OutgoingParams::Owned(json!({"index": index})),
        timeout: None,
        reply,
        notified: None,
        on_sent: None,
        dispatched: None,
        streams_itself: false,
        resend: true,
    }
}

#[test]
fn late_timer_expires_unsent_at_dispatch_time_without_writing_or_consuming_cap() {
    goodfetch_test_support::runtime().block_on(async {
        let (writes, mut lines) = write_queue::write_queue();
        let admission = Admission::new_with_last_id(
            CallBounds::from_settings_map(&serde_json::Map::new()).unwrap(),
            &writes,
            0,
        );
        let (commands, mut inbox) =
            admission.mailbox(Arc::new(OnceLock::new()), tokio::runtime::Handle::current());
        let mut calls = Calls::new(writes, admission);
        let streams = Streams::new(None, BTreeMap::new());

        assert!(calls.command(Some(Command::Greeted {
            cap: NonZeroU64::new(1),
            timeouts: Vec::new(),
        })));

        let (reply1, _replied1) = oneshot::channel();
        let id1 = commands
            .submit(engine_info_outgoing(1, reply1), None, false)
            .get()
            .unwrap();
        assert!(calls.command(inbox.recv().await));
        let sent1 = lines.next().await.expect("first call written");
        let parsed1: Value = serde_json::from_slice(sent1.line()).unwrap();
        assert_eq!(parsed1["id"], id1);

        let (reply2, replied2) = oneshot::channel();
        commands.submit(
            Outgoing {
                method: PAGE_GOTO.name.into(),
                params: OutgoingParams::Owned(json!({"index": 2, "timeout": 500})),
                timeout: Some(Deadline::ExplicitEngine {
                    setting: "timeout.navigation",
                    after: Duration::from_millis(500),
                }),
                reply: reply2,
                notified: None,
                on_sent: None,
                dispatched: None,
                streams_itself: false,
                resend: true,
            },
            None,
            true,
        );
        assert!(calls.command(inbox.recv().await));

        let (reply3, _replied3) = oneshot::channel();
        let id3 = commands
            .submit(engine_info_outgoing(3, reply3), None, false)
            .get()
            .unwrap();
        assert!(calls.command(inbox.recv().await));

        // Advance past call 2's 500 ms deadline WITHOUT polling `calls.next_expired()`.
        tokio::time::advance(Duration::from_millis(550)).await;

        // Answering call 1 triggers `drain()` -> `dispatch(held, true)` before the
        // timer callback runs. Call 2 must fail unsent and call 3 must take its place.
        let answer1 = json!({"jsonrpc": "2.0", "id": id1, "result": {}}).to_string();
        calls.answer(&answer1, &streams);

        let err2 = replied2.await.unwrap().unwrap_err().error;
        let details: DeadlineExceededDetails = err2.details().unwrap();
        assert_eq!(
            (
                err2.code(),
                details.waited_for,
                details.limit.key.as_str(),
                details.limit.value,
                details.limit.layer,
                details.limit.origin,
            ),
            (
                ErrorCode::DEADLINE_EXCEEDED,
                WaitedFor::CALLS_IN_FLIGHT,
                "timeout.navigation",
                json!(500),
                SettingsLayer::Run,
                Some(RunOrigin::Argument),
            )
        );
        assert!(details.elapsed >= 550, "elapsed={}", details.elapsed);

        let sent_next = lines.next().await.expect("call 3 dispatched immediately");
        let parsed_next: Value = serde_json::from_slice(sent_next.line()).unwrap();
        assert_eq!(parsed_next["id"], id3);
        assert_eq!(parsed_next["params"]["index"], 3);
    });
}

#[test]
fn relinked_expires_late_held_call_with_waited_for_hello_before_clearing_holding() {
    goodfetch_test_support::runtime().block_on(async {
        let (writes1, _lines1) = write_queue::write_queue();
        let admission = Admission::new_with_last_id(
            CallBounds::from_settings_map(&serde_json::Map::new()).unwrap(),
            &writes1,
            0,
        );
        let (commands, mut inbox) =
            admission.mailbox(Arc::new(OnceLock::new()), tokio::runtime::Handle::current());
        let mut calls = Calls::new(writes1, admission);

        // Enter Holding state (as after a dropped link).
        calls.hold();

        let (reply_expired, replied_expired) = oneshot::channel();
        commands.submit(
            Outgoing {
                method: PAGE_GOTO.name.into(),
                params: OutgoingParams::Owned(json!({"index": 1, "timeout": 200})),
                timeout: Some(Deadline::ExplicitEngine {
                    setting: "timeout.navigation",
                    after: Duration::from_millis(200),
                }),
                reply: reply_expired,
                notified: None,
                on_sent: None,
                dispatched: None,
                streams_itself: false,
                resend: true,
            },
            None,
            true,
        );
        let cmd1 = inbox.recv().await;
        assert!(calls.command(cmd1));

        let (reply_fresh, _replied_fresh) = oneshot::channel();
        let id_fresh = commands
            .submit(
                Outgoing {
                    method: ENGINE_INFO.name.into(),
                    params: OutgoingParams::Owned(json!({"index": 2})),
                    timeout: None,
                    reply: reply_fresh,
                    notified: None,
                    on_sent: None,
                    dispatched: None,
                    streams_itself: false,
                    resend: true,
                },
                None,
                false,
            )
            .get()
            .unwrap();
        let cmd2 = inbox.recv().await;
        assert!(calls.command(cmd2));

        // Advance past call 1's 200 ms deadline WITHOUT polling `calls.next_expired()`.
        tokio::time::advance(Duration::from_millis(250)).await;

        let (writes2, mut lines2) = write_queue::write_queue();
        let said: HelloResult = serde_json::from_value(json!({
            "protocol_version": "0.1",
            "product": "collie",
            "product_version": "0.1.0",
            "engine_instance": "engine-2",
            "max_calls_in_flight": 1,
            "timeouts": [{
                "key": "timeout.navigation",
                "value": 900,
                "layer": "default",
            }],
        }))
        .unwrap();
        calls.relinked(writes2, said);

        let err1 = replied_expired.await.unwrap().unwrap_err().error;
        let details: DeadlineExceededDetails = err1.details().unwrap();
        assert_eq!(
            (
                err1.code(),
                details.waited_for,
                details.limit.key.as_str(),
                details.limit.value,
            ),
            (
                ErrorCode::DEADLINE_EXCEEDED,
                WaitedFor::HELLO,
                "timeout.navigation",
                json!(200),
            )
        );
        assert!(details.elapsed >= 250, "elapsed={}", details.elapsed);

        let sent = lines2
            .next()
            .await
            .expect("fresh call dispatched on link 2");
        let parsed: Value = serde_json::from_slice(sent.line()).unwrap();
        assert_eq!(parsed["id"], id_fresh);
    });
}

#[test]
fn resend_false_suppresses_again_replay_for_idempotent_calls() {
    let stop_line = br#"{"jsonrpc":"2.0","id":1,"method":"run.stop","params":{"run_id":"r1"}}"#;
    assert!(
        super::again::Again::of("run.stop", stop_line, false, true).is_some(),
        "ordinary run.stop remains eligible for reconnect resend"
    );
    assert!(
        super::again::Again::of("run.stop", stop_line, false, false).is_none(),
        "resend=false must suppress reconnect resend on run.stop"
    );
    let start_line = br#"{"jsonrpc":"2.0","id":2,"method":"run.start","params":{"run_id":"r2"}}"#;
    assert!(
        super::again::Again::of("run.start", start_line, false, true).is_some(),
        "ordinary run.start remains eligible for reconnect resend"
    );
    assert!(
        super::again::Again::of("run.start", start_line, false, false).is_none(),
        "resend=false must suppress reconnect resend on run.start"
    );
}

#[test]
fn an_uncapped_link_does_not_accumulate_abandoned_request_ids() {
    let mut calls = InFlightCap::on_link(None);
    calls.sent(1);
    calls.sent(2);
    calls.sent(3);

    // A late reply can only free a place the link kept for its id.
    assert!(!calls.answered(1));
    assert!(!calls.answered(2));
    assert!(!calls.answered(3));
}

#[test]
fn admission_dispatch_and_cancel_form_strict_total_order_for_dispatch_evidence() {
    goodfetch_test_support::runtime().block_on(async {
        let (writes, mut lines) = write_queue::write_queue();
        let admission = Admission::new_with_last_id(
            CallBounds::from_settings_map(&serde_json::Map::new()).unwrap(),
            &writes,
            0,
        );
        let (commands, mut inbox) =
            admission.mailbox(Arc::new(OnceLock::new()), tokio::runtime::Handle::current());

        // Case 1: cancel withdraws before Admission::dispatch -> evidence stays false,
        // Admission::dispatch finds no queued entry, zero frames written.
        let evidence_unsent = DispatchEvidence::new();
        let (reply1, _replied1) = oneshot::channel();
        let call_id1 = commands.submit(
            Outgoing {
                method: ENGINE_INFO.name.into(),
                params: OutgoingParams::Owned(json!({"case": "unsent"})),
                timeout: None,
                reply: reply1,
                notified: None,
                on_sent: None,
                dispatched: Some(evidence_unsent.clone()),
                streams_itself: false,
                resend: false,
            },
            None,
            false,
        );
        let ticket1 = call_id1.0.expect("admitted call 1");
        assert!(!evidence_unsent.is_dispatched());
        commands.cancel(ticket1);
        assert!(admission.dispatch(ticket1.id).is_none());
        assert!(!evidence_unsent.is_dispatched());

        // Case 2: Admission::dispatch runs first -> evidence flips synchronously under
        // the admission mutex, and remains true even after cancel and Permit::drop.
        let evidence_sent = DispatchEvidence::new();
        let (reply2, _replied2) = oneshot::channel();
        let call_id2 = commands.submit(
            Outgoing {
                method: ENGINE_INFO.name.into(),
                params: OutgoingParams::Owned(json!({"case": "sent"})),
                timeout: None,
                reply: reply2,
                notified: None,
                on_sent: None,
                dispatched: Some(evidence_sent.clone()),
                streams_itself: false,
                resend: false,
            },
            None,
            false,
        );
        let ticket2 = call_id2.0.expect("admitted call 2");
        assert!(!evidence_sent.is_dispatched());
        let cmd2 = inbox.recv().await.expect("call 2 command");
        let frames = admission
            .dispatch(ticket2.id)
            .expect("call 2 transitions queued -> sent");
        assert!(evidence_sent.is_dispatched());
        assert!(writes.send_frame(frames.line).is_ok());
        drop(cmd2); // runs Permit::drop
        commands.cancel(ticket2);
        assert!(evidence_sent.is_dispatched());

        let sent = lines.next().await.expect("only call 2 written");
        let parsed: Value = serde_json::from_slice(sent.line()).unwrap();
        assert_eq!(parsed["id"], ticket2.id);
        assert_eq!(parsed["params"]["case"], "sent");
    });
}

fn greeted_calls_fixture() -> (Calls, Commands, Inbox, QueuedLines) {
    let (writes, lines) = write_queue::write_queue();
    let admission = Admission::new_with_last_id(
        CallBounds::from_settings_map(&serde_json::Map::new()).unwrap(),
        &writes,
        0,
    );
    let (commands, inbox) =
        admission.mailbox(Arc::new(OnceLock::new()), tokio::runtime::Handle::current());
    let mut calls = Calls::new(writes, admission);

    let nav_default = goodfetch_protocol::settings::SettingLimit {
        key: "timeout.navigation".to_owned(),
        value: json!(300),
        layer: SettingsLayer::Default,
        origin: None,
    };
    assert!(calls.command(Some(Command::Greeted {
        cap: NonZeroU64::new(4),
        timeouts: vec![nav_default],
    })));
    (calls, commands, inbox, lines)
}

#[test]
fn inbox_wait_expiry_fails_unsent_before_dispatch() {
    goodfetch_test_support::runtime().block_on(async {
        let (mut calls, commands, mut inbox, _lines) = greeted_calls_fixture();

        // Explicit, hello.timeouts default, and KeptBy::Client calls whose deadlines elapse
        // while waiting in the actor inbox fail unsent even when a slot is free, without
        // crossing Admission::dispatch or writing a wire frame.
        let ev_explicit = DispatchEvidence::new();
        let (reply_explicit, replied_explicit) = oneshot::channel();
        commands.submit(
            Outgoing {
                method: PAGE_GOTO.name.into(),
                params: OutgoingParams::Owned(json!({"case": "inbox_explicit", "timeout": 200})),
                timeout: Some(Deadline::ExplicitEngine {
                    setting: "timeout.navigation",
                    after: Duration::from_millis(200),
                }),
                reply: reply_explicit,
                notified: None,
                on_sent: None,
                dispatched: Some(ev_explicit.clone()),
                streams_itself: false,
                resend: false,
            },
            None,
            true,
        );

        let ev_default = DispatchEvidence::new();
        let (reply_default, replied_default) = oneshot::channel();
        commands.submit(
            Outgoing {
                method: PAGE_GOTO.name.into(),
                params: OutgoingParams::Owned(json!({"case": "inbox_default"})),
                timeout: Some(Deadline::ResolvedSetting("timeout.navigation")),
                reply: reply_default,
                notified: None,
                on_sent: None,
                dispatched: Some(ev_default.clone()),
                streams_itself: false,
                resend: false,
            },
            None,
            true,
        );

        let ev_client = DispatchEvidence::new();
        let (reply_client, replied_client) = oneshot::channel();
        commands.submit(
            Outgoing {
                method: ENGINE_INFO.name.into(),
                params: OutgoingParams::Owned(json!({"case": "inbox_client"})),
                timeout: Some(Deadline::Client(Duration::from_millis(150))),
                reply: reply_client,
                notified: None,
                on_sent: None,
                dispatched: Some(ev_client.clone()),
                streams_itself: false,
                resend: false,
            },
            None,
            false,
        );

        tokio::time::advance(Duration::from_millis(350)).await;
        for _ in 0..3 {
            assert!(calls.command(inbox.recv().await));
        }

        for (label, replied, evidence, expected_key, expected_val) in [
            (
                "explicit",
                replied_explicit,
                &ev_explicit,
                "timeout.navigation",
                json!(200),
            ),
            (
                "default",
                replied_default,
                &ev_default,
                "timeout.navigation",
                json!(300),
            ),
            ("client", replied_client, &ev_client, "timeout", json!(150)),
        ] {
            assert!(
                !evidence.is_dispatched(),
                "{label}: inbox-expired call must never cross Admission::dispatch"
            );
            let err = replied
                .await
                .unwrap()
                .expect_err("inbox-expired call must fail")
                .error;
            let details: DeadlineExceededDetails = err.details().unwrap();
            assert_eq!(
                (
                    err.code(),
                    details.waited_for,
                    details.limit.key.as_str(),
                    details.limit.value,
                ),
                (
                    ErrorCode::DEADLINE_EXCEEDED,
                    WaitedFor::CALLS_IN_FLIGHT,
                    expected_key,
                    expected_val,
                ),
                "{label}"
            );
            assert!(
                details.elapsed >= 350,
                "{label}: elapsed={}",
                details.elapsed
            );
        }
    });
}

#[rstest]
#[case::subtracts_whole_ms(
    "sub",
    500,
    Duration::from_millis(500),
    Duration::from_millis(200),
    300
)]
#[case::floors_at_one_ms(
    "floor",
    500,
    Duration::from_millis(500),
    Duration::from_micros(499_600),
    1
)]
#[case::sub_ms_skips_rewrite(
    "sub_ms",
    2,
    Duration::from_micros(1_500),
    Duration::from_micros(600),
    2
)]
fn immediate_dispatch_after_inbox_wait_adjusts_wire_timeout(
    #[case] label: &str,
    #[case] wire_timeout_ms: u64,
    #[case] after: Duration,
    #[case] inbox_wait: Duration,
    #[case] expected_wire_timeout_ms: u64,
) {
    goodfetch_test_support::runtime().block_on(async {
        let (mut calls, commands, mut inbox, mut lines) = greeted_calls_fixture();
        let (reply_tx, _reply_rx) = oneshot::channel();
        commands.submit(
            Outgoing {
                method: PAGE_GOTO.name.into(),
                params: OutgoingParams::Owned(json!({"case": label, "timeout": wire_timeout_ms})),
                timeout: Some(Deadline::ExplicitEngine {
                    setting: "timeout.navigation",
                    after,
                }),
                reply: reply_tx,
                notified: None,
                on_sent: None,
                dispatched: None,
                streams_itself: false,
                resend: true,
            },
            None,
            true,
        );
        tokio::time::advance(inbox_wait).await;
        assert!(calls.command(inbox.recv().await));
        let sent = lines.next().await.expect("call written");
        let parsed: Value = serde_json::from_slice(sent.line()).unwrap();
        assert_eq!(parsed["params"]["case"], label);
        assert_eq!(parsed["params"]["timeout"], expected_wire_timeout_ms);
    });
}

#[test]
fn inbox_wait_counts_toward_in_flight_client_timeout() {
    goodfetch_test_support::runtime().block_on(async {
        let (mut calls, commands, mut inbox, mut lines) = greeted_calls_fixture();
        let (reply_inflight, replied_inflight) = oneshot::channel();
        commands.submit(
            Outgoing {
                method: ENGINE_INFO.name.into(),
                params: OutgoingParams::Owned(json!({"case": "client_inflight"})),
                timeout: Some(Deadline::Client(Duration::from_millis(500))),
                reply: reply_inflight,
                notified: None,
                on_sent: None,
                dispatched: None,
                streams_itself: false,
                resend: true,
            },
            None,
            false,
        );
        tokio::time::advance(Duration::from_millis(200)).await;
        assert!(calls.command(inbox.recv().await));
        let sent_inflight = lines.next().await.expect("client-timed call written");
        let parsed_inflight: Value = serde_json::from_slice(sent_inflight.line()).unwrap();
        assert_eq!(parsed_inflight["params"]["case"], "client_inflight");

        tokio::time::advance(Duration::from_millis(300)).await;
        let expired_ticket = calls
            .deadlines
            .next_expired()
            .await
            .expect("KeptBy::Client timer expires 300ms after 200ms inbox wait");
        calls.expire(expired_ticket);
        let err_inflight = replied_inflight
            .await
            .unwrap()
            .expect_err("in-flight client timeout must fire at 500ms total")
            .error;
        assert_eq!(err_inflight.code(), ErrorCode::DEADLINE_EXCEEDED);
    });
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "unit test verifies Commands::submit from a non-Tokio OS thread"
)]
fn non_tokio_thread_timed_submit_expires_in_inbox_while_relinking() {
    goodfetch_test_support::runtime().block_on(async {
        let (mut calls, commands, mut inbox, _lines) = greeted_calls_fixture();
        let commands = Arc::new(commands);
        let commands_bg = Arc::clone(&commands);
        let (reply_bg, replied_bg) = oneshot::channel();
        std::thread::spawn(move || {
            commands_bg.submit(
                Outgoing {
                    method: PAGE_GOTO.name.into(),
                    params: OutgoingParams::Owned(json!({"case": "non_tokio", "timeout": 200})),
                    timeout: Some(Deadline::ExplicitEngine {
                        setting: "timeout.navigation",
                        after: Duration::from_millis(200),
                    }),
                    reply: reply_bg,
                    notified: None,
                    on_sent: None,
                    dispatched: None,
                    streams_itself: false,
                    resend: true,
                },
                None,
                true,
            );
        })
        .join()
        .expect("non-Tokio thread submit must not panic");

        calls.hold();
        tokio::time::advance(Duration::from_millis(250)).await;
        assert!(calls.command(inbox.recv().await));
        let err_bg = replied_bg
            .await
            .unwrap()
            .expect_err("non-Tokio timed call expired in inbox while holding")
            .error;
        let bg_details: DeadlineExceededDetails = err_bg.details().unwrap();
        assert_eq!(
            (err_bg.code(), bg_details.waited_for),
            (ErrorCode::DEADLINE_EXCEEDED, WaitedFor::HELLO)
        );
        assert!(bg_details.elapsed >= 250, "elapsed={}", bg_details.elapsed);
    });
}

#[test]
fn run_moved_failure_propagates_first_dispatched_timeout_and_client_expiry() {
    goodfetch_test_support::runtime().block_on(async {
        let (writes, mut lines) = write_queue::write_queue();
        let admission = Admission::new_with_last_id(
            CallBounds::from_settings_map(&serde_json::Map::new()).unwrap(),
            &writes,
            0,
        );
        let (commands, mut inbox) =
            admission.mailbox(Arc::new(OnceLock::new()), tokio::runtime::Handle::current());
        let mut calls = Calls::new(writes, admission);
        let streams = Streams::new(None, BTreeMap::new());
        assert!(calls.command(Some(Command::Greeted {
            cap: NonZeroU64::new(1),
            timeouts: Vec::new(),
        })));

        // Occupy the single in-flight slot so call 2 queues and reduces its explicit timeout.
        let (r1, _rx1) = oneshot::channel();
        let id1 = commands
            .submit(engine_info_outgoing(1, r1), None, false)
            .get()
            .unwrap();
        assert!(calls.command(inbox.recv().await));
        let _ = lines.next().await.expect("call 1 sent");

        let (r2, rx2) = oneshot::channel();
        let id2 = commands
            .submit(
                Outgoing {
                    method: PAGE_GOTO.name.into(),
                    params: OutgoingParams::Owned(json!({"page": "p1", "timeout": 1_000})),
                    timeout: Some(Deadline::ExplicitEngine {
                        setting: "timeout.navigation",
                        after: Duration::from_millis(1_000),
                    }),
                    reply: r2,
                    notified: None,
                    on_sent: None,
                    dispatched: None,
                    streams_itself: false,
                    resend: true,
                },
                None,
                true,
            )
            .get()
            .unwrap();
        assert!(calls.command(inbox.recv().await));

        tokio::time::advance(Duration::from_millis(400)).await;
        calls.answer(
            &json!({"jsonrpc": "2.0", "id": id1, "result": {}}).to_string(),
            &streams,
        );
        let sent2 = lines.next().await.expect("call 2 dispatched");
        let parsed2: Value = serde_json::from_slice(sent2.line()).unwrap();
        assert_eq!(parsed2["params"]["timeout"], 600);

        calls.answer(
            &json!({
                "jsonrpc": "2.0",
                "id": id2,
                "error": {
                    "code": -32000,
                    "message": "moved",
                    "data": { "code": "run_moved", "retryable": true, "details": { "run_id": "r1", "advertise_url": "ws://127.0.0.1:9999" } }
                }
            })
            .to_string(),
            &streams,
        );
        let fail2 = rx2.await.unwrap().expect_err("run_moved failure");
        assert_eq!(fail2.error.code(), ErrorCode::RUN_MOVED);
        assert_eq!(fail2.first_dispatched_timeout_ms, Some(600));
        assert!(fail2.client_expires_at.is_none());

        // Client-kept deadline propagates `client_expires_at`.
        let (r3, rx3) = oneshot::channel();
        let id3 = commands
            .submit(
                Outgoing {
                    method: ENGINE_INFO.name.into(),
                    params: OutgoingParams::Owned(json!({})),
                    timeout: Some(Deadline::Client(Duration::from_millis(300))),
                    reply: r3,
                    notified: None,
                    on_sent: None,
                    dispatched: None,
                    streams_itself: false,
                    resend: true,
                },
                None,
                false,
            )
            .get()
            .unwrap();
        assert!(calls.command(inbox.recv().await));
        let _ = lines.next().await.expect("call 3 sent");
        calls.answer(
            &json!({
                "jsonrpc": "2.0",
                "id": id3,
                "error": {
                    "code": -32000,
                    "message": "moved",
                    "data": { "code": "run_moved", "retryable": true, "details": { "run_id": "r1", "advertise_url": "ws://127.0.0.1:9999" } }
                }
            })
            .to_string(),
            &streams,
        );
        let fail3 = rx3.await.unwrap().expect_err("run_moved client failure");
        assert_eq!(fail3.error.code(), ErrorCode::RUN_MOVED);
        assert_eq!(fail3.first_dispatched_timeout_ms, None);
        assert!(fail3.client_expires_at.is_some());
    });
}
