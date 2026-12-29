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
use goodfetch_rpc_client::write_queue::{self, Unwritten};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::sync::oneshot;
use tokio_util::task::TaskTracker;

use super::admission::Admission;
use super::{Calls, Command, Deadline, Outgoing, OutgoingParams, start};
use crate::handler::Streams;
use crate::run::DispatchEvidence;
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
    reply: oneshot::Sender<Result<Value, crate::Error>>,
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
        let (commands, mut inbox) = admission.mailbox(Arc::new(OnceLock::new()));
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

        let err2 = replied2.await.unwrap().unwrap_err();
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
        let (commands, mut inbox) = admission.mailbox(Arc::new(OnceLock::new()));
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

        let err1 = replied_expired.await.unwrap().unwrap_err();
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
        let (commands, mut inbox) = admission.mailbox(Arc::new(OnceLock::new()));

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
