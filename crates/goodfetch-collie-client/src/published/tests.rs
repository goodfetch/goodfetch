//! The copy each other reader of the Subscription gets of the failure that
//! ended it (ADR 0078): the same error as the last reader's, so a close's
//! own failure stays the runtime's, never one the engine answered. And the
//! readers whose own calls ended, each let go of a Subscription others read.
//! Covers: story:11-19

use std::collections::BTreeMap;
use std::future::poll_fn;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use goodfetch_protocol::connection::{
    CallCancelledDetails, CancelledBy, ClosedValue, EngineInstance,
};
use goodfetch_protocol::error_code::ErrorCode;
use goodfetch_protocol::events::{EVENTS, LastRead, Position};
use goodfetch_protocol::run::RunId;
use goodfetch_rpc_client::call_bounds::CallBounds;
use serde_json::{Map, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, duplex};
use tokio::runtime::Handle;
use tokio_util::task::TaskTracker;

use super::{Interest, Membership, Published, Received, SubscriptionCursor, Taken, copied};
use crate::error::Error;
use crate::handler::Streams;
use crate::listener_queue::ListenerQueue;
use crate::redirect::RedirectSlot;
use crate::rpc;
use crate::sync::Mutex;
use crate::transport::Link;

#[test]
fn only_a_redirected_event_restores_the_primary_retry_after_an_empty_disconnect() {
    let mut cursor = SubscriptionCursor::default();
    let primary = || Some(EngineInstance::new("primary"));
    let target = EngineInstance::new("member");
    let events = json!({"id": 2, "events": [
        {"position": 6, "event": "session.page", "data": {}},
        {"position": 7, "event": "session.page", "data": {}}
    ]});
    let closed = Error::closed();
    assert!(!cursor.retry_on_primary(&Error::answered(closed.to_error_object())));
    assert!(cursor.retry_on_primary(&closed));

    cursor.read_batch(events.clone(), None, primary).unwrap();
    cursor
        .read_batch(json!({"id": 3, "events": []}), Some(&target), primary)
        .unwrap();
    assert!(!cursor.retry_on_primary(&closed));
    assert_eq!(
        cursor.after(),
        Some(&LastRead {
            engine_instance: EngineInstance::new("primary"),
            position: Position(7),
        })
    );

    let mut resumed = SubscriptionCursor::default();
    assert!(resumed.retry_on_primary(&closed));
    resumed.read_batch(events, Some(&target), primary).unwrap();
    assert_eq!(
        resumed.after(),
        Some(&LastRead {
            engine_instance: target,
            position: Position(7),
        })
    );
    assert!(resumed.retry_on_primary(&closed));
    assert!(resumed.retry_on_primary(&closed));
    assert!(!resumed.retry_on_primary(&closed));
}

#[test]
fn a_copy_of_the_closes_cancellation_is_the_runtimes_as_the_original() {
    let copy = copied(&Error::cancelled_by_close());

    assert_eq!(
        (copy.code(), copy.is_answer(), copy.is_ended_by_close()),
        (ErrorCode::CALL_CANCELLED, false, true)
    );
    assert_eq!(
        copy.details::<CallCancelledDetails>(),
        Some(CallCancelledDetails {
            by: CancelledBy::Program,
            closed: Some(ClosedValue::Connection),
            person: None,
        })
    );
}

#[test]
fn readers_that_finished_together_all_end_while_another_still_reads() {
    goodfetch_test_support::runtime().block_on(async {
        let (client, _engine) = duplex(1024);
        let published = published_over(client);
        let (_reading, mut open) = join(&published);
        let (first, mut first_taken) = join(&published);
        let (dropped, _) = join(&published);
        let (last, mut last_taken) = join(&published);

        // The Subscription's task runs only once this test waits, so it
        // finds all three at once, one of them already gone.
        first.finish();
        dropped.finish();
        drop(dropped);
        last.finish();
        let ends = tokio::time::timeout(Duration::from_secs(1), async {
            let first = poll_fn(|context| first_taken.poll_recv(context)).await;
            let last = poll_fn(|context| last_taken.poll_recv(context)).await;
            (first, last)
        })
        .await
        .expect("each finished reader is let go");

        assert!(matches!(ends, (None, None)), "{ends:?}");
        let still_open = poll_fn(|context| Poll::Ready(open.poll_recv(context))).await;
        assert!(still_open.is_pending(), "{still_open:?}");
    });
}

#[test]
fn subscription_end_during_drain_delivers_held_events_then_lost_once() {
    goodfetch_test_support::runtime().block_on(async {
        let (client, engine) = duplex(16_384);
        let (engine_read, mut engine_write) = tokio::io::split(engine);
        let mut engine_lines = BufReader::new(engine_read).lines();

        let (reader, writer) = tokio::io::split(client);
        let (handle, tasks) = (Handle::current(), TaskTracker::new());
        let sender = rpc::start(
            Link::new(reader, writer),
            &handle,
            &tasks,
            Streams::new(None, BTreeMap::new()),
            CallBounds::from_settings_map(&Map::new()).expect("the default bounds"),
            None,
        );
        let published = Published::new(
            sender.clone(),
            RedirectSlot::new(),
            Arc::new(Mutex::new(None)),
            handle,
            tasks.clone(),
            ListenerQueue::new(2).expect("bound of 2"),
        );

        let run_1 = RunId::parse("01ke6p4ym0j8x3v5wq2rtbn7hc").unwrap();
        let (_mem_a, mut stalled_a) = published.join(
            Some(run_1.clone()),
            Interest {
                event: "session.page",
                field: "session_id",
                id: json!("session-a"),
            },
        );
        let (_mem_b, mut fast_b) = published.join(
            Some(run_1),
            Interest {
                event: "session.page",
                field: "session_id",
                id: json!("session-b"),
            },
        );

        let subscribe_line = engine_lines
            .next_line()
            .await
            .expect("subscribe read")
            .expect("subscribe line");
        let subscribe_req: serde_json::Value = serde_json::from_str(&subscribe_line).unwrap();
        let subscribe_id = subscribe_req["id"].as_i64().unwrap();

        // Push 4 events to stalled A (2 held, 2 lost) and 2 events to fast B.
        let batch_line = format!(
            "{}\n",
            json!({
                "jsonrpc": "2.0",
                "method": EVENTS,
                "params": {
                    "id": subscribe_id,
                    "events": [
                        {"position": 1, "event": "session.page", "data": {"session_id": "session-a", "seq": 1}},
                        {"position": 2, "event": "session.page", "data": {"session_id": "session-a", "seq": 2}},
                        {"position": 3, "event": "session.page", "data": {"session_id": "session-a", "seq": 3}},
                        {"position": 4, "event": "session.page", "data": {"session_id": "session-a", "seq": 4}},
                        {"position": 5, "event": "session.page", "data": {"session_id": "session-b", "seq": 10}},
                        {"position": 6, "event": "session.page", "data": {"session_id": "session-b", "seq": 11}},
                    ],
                },
            })
        );
        engine_write.write_all(batch_line.as_bytes()).await.unwrap();

        // Fast B drains both of its events while A remains stalled.
        let b1 = poll_fn(|cx| fast_b.poll_recv(cx)).await;
        let b2 = poll_fn(|cx| fast_b.poll_recv(cx)).await;
        assert!(matches!(b1, Some(Taken::Event(ref v)) if v["seq"] == 10));
        assert!(matches!(b2, Some(Taken::Event(ref v)) if v["seq"] == 11));

        // End `events.subscribe` while A still holds both buffered events and has lost 2.
        let end_line = format!(
            "{}\n",
            json!({
                "jsonrpc": "2.0",
                "id": subscribe_id,
                "result": {},
            })
        );
        engine_write.write_all(end_line.as_bytes()).await.unwrap();
        engine_write.flush().await.unwrap();

        // Fast B observes the clean Subscription end.
        let b_end = poll_fn(|cx| fast_b.poll_recv(cx)).await;
        assert!(matches!(b_end, Some(Taken::Ended(None))), "{b_end:?}");

        // Now unblock A: it must drain BOTH held events first, then yield Taken::Lost(2) once,
        // then end (None).
        let a1 = poll_fn(|cx| stalled_a.poll_recv(cx)).await;
        let a2 = poll_fn(|cx| stalled_a.poll_recv(cx)).await;
        let a_lost = poll_fn(|cx| stalled_a.poll_recv(cx)).await;
        let a_done = poll_fn(|cx| stalled_a.poll_recv(cx)).await;
        assert!(matches!(a1, Some(Taken::Event(ref v)) if v["seq"] == 1), "{a1:?}");
        assert!(matches!(a2, Some(Taken::Event(ref v)) if v["seq"] == 2), "{a2:?}");
        assert!(matches!(a_lost, Some(Taken::Lost(2))), "{a_lost:?}");
        assert!(a_done.is_none(), "{a_done:?}");

        // Confirm ListenerEventsLost error created from Taken::Lost is nonretryable.
        let lost_error = Error::listener_events_lost("session.page", 2);
        assert_eq!(lost_error.code(), ErrorCode::LISTENER_EVENTS_LOST);
        assert!(!lost_error.retryable());

        sender.close();
        tasks.close();
        tasks.wait().await;
    });
}

#[test]
fn published_keys_subscriptions_by_optional_run_id() {
    goodfetch_test_support::runtime().block_on(async {
        let (client, engine) = duplex(16_384);
        let (engine_read, _engine_write) = tokio::io::split(engine);
        let mut engine_lines = BufReader::new(engine_read).lines();

        let (reader, writer) = tokio::io::split(client);
        let (handle, tasks) = (Handle::current(), TaskTracker::new());
        let sender = rpc::start(
            Link::new(reader, writer),
            &handle,
            &tasks,
            Streams::new(None, BTreeMap::new()),
            CallBounds::from_settings_map(&Map::new()).expect("the default bounds"),
            None,
        );
        let published = Published::new(
            sender.clone(),
            RedirectSlot::new(),
            Arc::new(Mutex::new(None)),
            handle,
            tasks.clone(),
            ListenerQueue::DEFAULT,
        );

        let (_m_global, _) = published.join(
            None,
            Interest {
                event: "needs_you.changed",
                field: "kind",
                id: json!("approval"),
            },
        );
        let run_a = RunId::parse("01ke6p4ym0j8x3v5wq2rtbn7ha").unwrap();
        let run_b = RunId::parse("01ke6p4ym0j8x3v5wq2rtbn7hb").unwrap();
        let (_m_run_a1, _) = published.join(
            Some(run_a.clone()),
            Interest {
                event: "session.page",
                field: "session_id",
                id: json!("s1"),
            },
        );
        // Second reader on the same Run shares run-a's Subscription (no extra events.subscribe).
        let (_m_run_a2, _) = published.join(
            Some(run_a.clone()),
            Interest {
                event: "session.page",
                field: "session_id",
                id: json!("s2"),
            },
        );
        let (_m_run_b, _) = published.join(
            Some(run_b.clone()),
            Interest {
                event: "session.page",
                field: "session_id",
                id: json!("s3"),
            },
        );

        let mut subscribes = Vec::new();
        while subscribes.len() < 3 {
            let line = engine_lines.next_line().await.unwrap().unwrap();
            let msg: serde_json::Value = serde_json::from_str(&line).unwrap();
            if msg["method"] == "events.subscribe" {
                subscribes.push(msg["params"].clone());
            }
        }
        assert_eq!(
            subscribes,
            vec![
                json!({}),
                json!({"run_id": run_a.as_str()}),
                json!({"run_id": run_b.as_str()})
            ]
        );

        published.close();
        sender.close();
        tasks.close();
        tasks.wait().await;
    });
}

/// The published events of a Connection over `io`, whose engine says nothing.
fn published_over(io: tokio::io::DuplexStream) -> Published {
    let (reader, writer) = tokio::io::split(io);
    let (handle, tasks) = (Handle::current(), TaskTracker::new());
    let sender = rpc::start(
        Link::new(reader, writer),
        &handle,
        &tasks,
        Streams::new(None, BTreeMap::new()),
        CallBounds::from_settings_map(&Map::new()).expect("the default bounds"),
        None,
    );
    Published::new(
        sender,
        RedirectSlot::new(),
        Arc::new(Mutex::new(None)),
        handle,
        tasks,
        ListenerQueue::DEFAULT,
    )
}

/// Joins a reader of one Session's pages.
fn join(published: &Published) -> (Membership, Received) {
    published.join(
        Some(RunId::parse("01ke6p4ym0j8x3v5wq2rtbn7hc").unwrap()),
        Interest {
            event: "session.page",
            field: "session_id",
            id: json!("session-1"),
        },
    )
}
