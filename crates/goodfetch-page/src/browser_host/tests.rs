//! Unit tests for the Browser host transport link, routing table, and
//! guard behavior.

mod harness;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::governor::HostGovernor;
use goodfetch_engine::runs::Ending;
use goodfetch_engine::wire;
use goodfetch_protocol::connection::{CALL_CANCELLED, CANCEL, CancelParams};
use goodfetch_protocol::events::EVENTS;
use goodfetch_protocol::governor::WorkKind;
use goodfetch_protocol::jsonrpc::RequestId;
use goodfetch_protocol::page::lend::{CDP_ENDPOINT_CLOSE, PAGE_LEND};
use goodfetch_protocol::page::route::ROUTE_HANDLE;
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::run::{RUN_START, Tags};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::page_value::PageOpening;
use crate::sessions::lifecycle::SessionState;

use super::calls::{Outbound, TransportGeneration};
use super::offline::{HostKind, OFFLINE_PAUSE_REASON};
use super::remote_sessions::RemoteState;
use super::translation::RouteKey;
use super::{BrowserHostLink, RemoteSessions};
use harness::*;

#[test]
fn settle_cancelled_call_returns_none_when_reply_tx_dropped_while_transport_present() {
    run_with_context(|run, context| async move {
        let (_remote, link, outgoing, _outgoing_rx) = test_link_with_channel(&run, &context, 4);
        let (reply_tx, mut reply_rx) = oneshot::channel();
        drop(reply_tx);

        let settled = link
            .settle_cancelled_call(&RequestId::Number(99), &mut reply_rx, &outgoing)
            .await;
        assert!(
            settled.is_none(),
            "dropped reply_tx while transport is still Some must return None without panicking"
        );
        link.shutdown().await;
    });
}

#[test]
fn cancel_on_drop_does_not_abort_when_unwinding_past_interrupted_lock() {
    run_with_context(|run, context| async move {
        let (_remote, link, _outgoing, _outgoing_rx) = test_link_with_channel(&run, &context, 4);
        let enqueued = link
            .enqueue_call("page.add_init_script", json!({}), false, None, false)
            .expect("enqueue_call");

        let poison_link = Arc::clone(&link);
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _enqueued = enqueued;
            let _guard = poison_link.calls.lock();
            panic!("simulated panic while holding link calls lock");
        }));
        assert!(
            caught.is_err(),
            "unwind past interrupted lock must return Err without double-panicking"
        );
    });
}

#[test]
fn dropped_queued_request_is_never_written_and_leaks_zero_entries() {
    run_with_context(|run, context| async move {
        let (_remote, link, peer_conn) =
            test_link_with_in_memory_peer(HostKind::Hosted, &run, &context).await;
        let (mut peer_reader, _peer_writer) = peer_conn.split();

        let enqueued = link
            .enqueue_call(
                "page.route",
                json!({}),
                false,
                Some((RequestId::Number(7), context.client().clone())),
                true,
            )
            .expect("enqueue_call");
        drop(enqueued);

        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        {
            let calls = link.calls.lock();
            assert!(
                calls.pending.is_empty(),
                "dropped queued call must not leak pending entry"
            );
            assert!(
                calls.streams.is_empty(),
                "dropped queued call must not leak streams entry"
            );
            assert!(
                calls.handler_calls.is_empty(),
                "dropped queued call must not leak handler_calls entry"
            );
        }

        link.shutdown().await;
        let mut written = Vec::new();
        peer_reader
            .read_to_end(&mut written)
            .await
            .expect("read peer");
        assert!(
            written.is_empty(),
            "dropped queued request must never be written to wire, got: {}",
            String::from_utf8_lossy(&written)
        );
    });
}

#[test]
fn cancelled_queued_request_settles_immediately_without_writing() {
    run_with_context(|run, context| async move {
        let (_remote, link, peer_conn) =
            test_link_with_in_memory_peer(HostKind::Hosted, &run, &context).await;
        let (mut peer_reader, _peer_writer) = peer_conn.split();

        let enqueued = link
            .enqueue_call(
                "page.add_init_script",
                json!({}),
                false,
                Some((RequestId::Number(8), context.client().clone())),
                false,
            )
            .expect("enqueue_call");
        let cancel = CancellationToken::new();
        cancel.cancel();

        let started = link.clock.now();
        let err = link
            .await_call(enqueued, cancel, false)
            .await
            .expect_err("cancelled queued call must return call_cancelled");
        assert_eq!(err.code(), CALL_CANCELLED.name);
        assert_eq!(
            link.clock.now().duration_since(started),
            Duration::ZERO,
            "unsent cancelled call must settle immediately without waiting CANCEL_SETTLE_TIMEOUT"
        );

        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        {
            let calls = link.calls.lock();
            assert!(calls.pending.is_empty());
            assert!(calls.handler_calls.is_empty());
        }

        link.shutdown().await;
        let mut written = Vec::new();
        peer_reader
            .read_to_end(&mut written)
            .await
            .expect("read peer");
        assert!(
            written.is_empty(),
            "cancelled unsent request must never be written to wire, got: {}",
            String::from_utf8_lossy(&written)
        );
    });
}

#[test]
fn dropped_already_sent_request_sends_cancel_and_cleans_all_maps() {
    run_with_context(|run, context| async move {
        let (_remote, link, peer_conn) =
            test_link_with_in_memory_peer(HostKind::Hosted, &run, &context).await;
        let (peer_reader, _peer_writer) = peer_conn.split();
        let mut peer_lines = BufReader::new(peer_reader).lines();

        let enqueued = link
            .enqueue_call(
                "page.route",
                json!({}),
                false,
                Some((RequestId::Number(9), context.client().clone())),
                true,
            )
            .expect("enqueue_call");
        let req_id = enqueued.id.clone();

        // Wait until `spawn_writer` writes the request onto the wire.
        let first_line = peer_lines
            .next_line()
            .await
            .expect("read request")
            .expect("request line");
        let req_msg: Value = serde_json::from_str(&first_line).expect("json");
        assert_eq!(req_msg["method"], json!("page.route"));

        drop(enqueued);

        let cancel_line = peer_lines
            .next_line()
            .await
            .expect("read cancel")
            .expect("cancel line");
        let cancel_msg: Value = serde_json::from_str(&cancel_line).expect("json");
        assert_eq!(cancel_msg["method"], json!(CANCEL));
        assert_eq!(cancel_msg["params"]["id"], json!(req_id));

        {
            let calls = link.calls.lock();
            assert!(calls.pending.is_empty());
            assert!(calls.streams.is_empty());
            assert!(calls.handler_calls.is_empty());
        }
        link.shutdown().await;
    });
}

#[test]
fn old_transport_eof_does_not_clear_reconnected_generation_calls() {
    run_with_context(|run, context| async move {
        let (remote, link, peer1) =
            test_link_with_in_memory_peer(HostKind::Personal, &run, &context).await;
        let mut enqueued1 = link
            .enqueue_call("page.add_init_script", json!({}), false, None, false)
            .expect("enqueue on gen 1");

        // Reconnect before gen 1 reader exits.
        let (peer2, link2) = in_memory_pair().await;
        let (peer2_reader, _peer2_writer) = peer2.split();
        let mut peer2_lines = BufReader::new(peer2_reader).lines();
        link.attach_connection(link2, Arc::clone(&remote));
        drop(peer1);

        let mut enqueued2 = link
            .enqueue_call("page.reload", json!({}), false, None, false)
            .expect("enqueue on gen 2");
        let id2 = enqueued2.id.clone();

        let frame2 = peer2_lines
            .next_line()
            .await
            .expect("read gen 2 request")
            .expect("gen 2 request line");
        let msg2: Value = serde_json::from_str(&frame2).expect("json");
        assert_eq!(msg2["method"], json!("page.reload"));

        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        // Gen 1's call was closed, while gen 2's call and transport remain intact.
        assert!(matches!(
            enqueued1.reply_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        {
            let calls = link.calls.lock();
            assert!(calls.transport.is_some());
            assert!(calls.pending.contains_key(&id2));
        }
        enqueued2.cancel_on_drop.disarm();
        drop(enqueued1);
        link.shutdown().await;
    });
}

#[test]
fn reverse_cancels_isolate_colliding_request_ids_across_generations() {
    run_with_context(|run, context| async move {
        let (remote, link) = test_link(HostKind::Personal, &run, &context);
        let (gen1, gen2) = register_two_generation_handler_calls(&link, &context);
        let (out1, mut out1_rx) = mpsc::channel::<Outbound>(16);
        let (out2, _out2_rx) = mpsc::channel::<Outbound>(16);
        let reader1 = test_link_reader(&link, &remote, gen1, out1);
        let reader2 = test_link_reader(&link, &remote, gen2, out2);

        // 1) Colliding RequestId::Number(1) across gen 1 and gen 2 must not overwrite.
        reader1.dispatch(route_handle_frame(1, 101, false)).await;
        reader2.dispatch(route_handle_frame(1, 102, false)).await;
        let (token1, token2) = {
            let cancels = link.reverse_cancels.lock();
            let t1 = cancels
                .get(&(gen1, RequestId::Number(1)))
                .cloned()
                .expect("gen-1 entry must survive gen-2 insert of same id");
            let t2 = cancels
                .get(&(gen2, RequestId::Number(1)))
                .cloned()
                .expect("gen-2 entry must be present");
            (t1, t2)
        };
        assert!(!token1.is_cancelled());
        assert!(!token2.is_cancelled());

        // 2) Stale gen-1 $/cancel { id: 1 } must cancel/remove only gen 1, leaving gen 2 live.
        let cancel_frame = wire::notification_line(
            CANCEL,
            &CancelParams {
                id: RequestId::Number(1),
            },
        );
        reader1.dispatch(cancel_frame).await;
        assert!(token1.is_cancelled(), "gen-1 token must be cancelled");
        assert!(
            !token2.is_cancelled(),
            "gen-2 token must not be cancelled by gen-1 $/cancel"
        );
        {
            let cancels = link.reverse_cancels.lock();
            assert!(!cancels.contains_key(&(gen1, RequestId::Number(1))));
            assert!(cancels.contains_key(&(gen2, RequestId::Number(1))));
        }

        // 3) Gen-1 task-exit cleanup after gen-2 inserts id=2 must not remove gen 2's entry.
        reader1.dispatch(route_handle_frame(2, 101, true)).await;
        reader2.dispatch(route_handle_frame(2, 102, false)).await;
        let token2_b = link
            .reverse_cancels
            .lock()
            .get(&(gen2, RequestId::Number(2)))
            .cloned()
            .expect("gen-2 id=2 entry must be present");
        let _gen1_reply = tokio::time::timeout(Duration::from_secs(2), out1_rx.recv())
            .await
            .expect("gen-1 handler task should finish and reply")
            .expect("gen-1 reply frame");
        assert!(
            !token2_b.is_cancelled(),
            "gen-2 id=2 token must stay live after gen-1 task exits"
        );
        {
            let cancels = link.reverse_cancels.lock();
            assert!(!cancels.contains_key(&(gen1, RequestId::Number(2))));
            assert!(cancels.contains_key(&(gen2, RequestId::Number(2))));
        }

        link.shutdown().await;
    });
}

#[test]
fn reverse_cancels_teardown_retain_keeps_newer_generation_colliding_id() {
    run_with_context(|run, context| async move {
        let (remote, link, peer1) =
            test_link_with_in_memory_peer(HostKind::Personal, &run, &context).await;
        let (peer1_reader, mut peer1_writer) = peer1.split();
        let (gen1, gen2) = register_two_generation_handler_calls(&link, &context);
        let (out2, _out2_rx) = mpsc::channel::<Outbound>(16);
        let reader2 = test_link_reader(&link, &remote, gen2, out2);

        let frame1 = route_handle_frame(1, 101, false);
        peer1_writer
            .write_all(&frame1)
            .await
            .expect("write gen-1 route.handle");
        peer1_writer.flush().await.expect("flush gen-1");
        let token1 = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(tok) = link
                    .reverse_cancels
                    .lock()
                    .get(&(gen1, RequestId::Number(1)))
                    .cloned()
                {
                    return tok;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("gen-1 LinkReader should register (gen 1, id=1)");
        reader2.dispatch(route_handle_frame(1, 102, false)).await;
        let token2 = link
            .reverse_cancels
            .lock()
            .get(&(gen2, RequestId::Number(1)))
            .cloned()
            .expect("gen-2 id=1 entry must be present");

        drop(peer1_writer);
        drop(peer1_reader);
        tokio::time::timeout(Duration::from_secs(2), token1.cancelled())
            .await
            .expect("gen-1 teardown must cancel gen-1 reverse handler token");
        assert!(
            !token2.is_cancelled(),
            "gen-1 teardown must not cancel colliding gen-2 token"
        );
        {
            let cancels = link.reverse_cancels.lock();
            assert!(!cancels.contains_key(&(gen1, RequestId::Number(1))));
            assert!(cancels.contains_key(&(gen2, RequestId::Number(1))));
        }

        link.shutdown().await;
    });
}

#[test]
fn on_transport_lost_recovers_tracker_when_superseded_during_await() {
    run_with_context(|run, context| async move {
        let (remote, link, _peer1) =
            test_link_with_in_memory_peer(HostKind::Personal, &run, &context).await;
        let gen1 = TransportGeneration(1);
        link.tracker.set_lifecycle(SessionState::Open).await;

        // Simulate gen-2 reconnecting and running `on_host_back(true)` (a
        // late no-op while tracker is still `Open`) before gen-1's
        // `on_transport_lost` acquires the tracker lock and transitions it
        // to `Offline`.
        let (_peer2, link2) = in_memory_pair().await;
        link.attach_connection(link2, Arc::clone(&remote));
        let _ = link.tracker.on_host_back(true).await;
        assert_eq!(
            link.tracker.state().await,
            SessionState::Open,
            "on_host_back while Open leaves tracker Open before on_link_lost runs"
        );

        let effect = link
            .tracker
            .on_link_lost()
            .await
            .expect("personal Open transitions to Offline");
        assert!(matches!(
            link.tracker.state().await,
            SessionState::Offline(_)
        ));

        link.apply_offline_effect(gen1, effect, &remote).await;
        assert_eq!(
            link.tracker.state().await,
            SessionState::Open,
            "superseded on_transport_lost must restore tracker to Open"
        );
        assert_eq!(
            link.tracker.pause_reason().await,
            None,
            "superseded on_transport_lost must not leave an offline Human pause"
        );

        // A non-superseded transport loss on gen 2 still suspends normally.
        let gen2 = TransportGeneration(2);
        link.on_transport_lost(gen2, &remote).await;
        assert!(matches!(
            link.tracker.state().await,
            SessionState::Offline(_)
        ));
        assert_eq!(
            link.tracker.pause_reason().await,
            Some(OFFLINE_PAUSE_REASON)
        );

        link.shutdown().await;
    });
}

#[test]
fn stale_generation_reader_frames_are_ignored_against_newer_generation_calls() {
    run_with_context(|run, context| async move {
        let (remote, link) = test_link(HostKind::Personal, &run, &context);
        let gen1 = TransportGeneration(1);
        let gen2 = TransportGeneration(2);
        let (out1, _out1_rx) = mpsc::channel::<Outbound>(16);
        let (out2, _out2_rx) = mpsc::channel::<Outbound>(16);
        let reader1 = test_link_reader(&link, &remote, gen1, out1);
        let reader2 = test_link_reader(&link, &remote, gen2, out2);

        let shared_id = RequestId::Number(1);
        let (reply_tx, mut reply_rx) = oneshot::channel();
        let (stream_tx, mut stream_rx) = mpsc::channel(8);
        link.calls.lock().insert_call(
            shared_id.clone(),
            gen2,
            reply_tx,
            Some((RequestId::Number(77), context.client().clone())),
            Some(stream_tx),
        );

        // Stale gen-1 reply, $/events, and reverse handler frames must be ignored.
        let reply_frame =
            wire::success_line(&shared_id, &json!({ "stale": true })).expect("reply frame");
        let events_frame = wire::notification_line(
            EVENTS,
            &json!({
                "id": shared_id,
                "events": [{ "event": "page.console", "data": { "text": "stale" } }]
            }),
        );
        let handler_frame = wire::request_line(
            &RequestId::Number(5),
            ROUTE_HANDLE.name,
            &json!({ "id": shared_id }),
        )
        .expect("handler frame");

        reader1.dispatch(reply_frame.clone()).await;
        reader1.dispatch(events_frame.clone()).await;
        reader1.dispatch(handler_frame.clone()).await;

        assert!(
            link.calls.lock().pending.contains_key(&shared_id),
            "stale gen-1 reply must not remove gen-2 pending call"
        );
        assert!(
            matches!(
                reply_rx.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ),
            "stale gen-1 reply must not resolve gen-2 reply channel"
        );
        assert!(
            matches!(stream_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)),
            "stale gen-1 $/events must not deliver to gen-2 stream"
        );
        assert!(
            link.reverse_cancels.lock().is_empty(),
            "stale gen-1 handler request must not dispatch against gen-2 handler_calls"
        );

        // Matching gen-2 frames must succeed on all three paths.
        reader2.dispatch(events_frame).await;
        let delivered = stream_rx
            .try_recv()
            .expect("gen-2 $/events must reach gen-2 stream");
        assert_eq!(delivered.len(), 1);

        reader2.dispatch(handler_frame).await;
        assert_eq!(
            link.reverse_cancels.lock().len(),
            1,
            "gen-2 handler request must register in reverse_cancels"
        );

        reader2.dispatch(reply_frame).await;
        assert!(
            reply_rx.try_recv().is_ok(),
            "gen-2 reply must resolve gen-2 pending call"
        );
        assert!(!link.calls.lock().pending.contains_key(&shared_id));

        link.shutdown().await;
    });
}

#[test]
fn admit_new_page_cancel_reports_cancelled_by_client() {
    run_with_cancellable_context(false, |run, context, trigger_cancel, _resume| async move {
        let (_remote, link) = test_link(HostKind::Hosted, &run, &context);
        link.update_governor(
            &serde_json::to_value(pressure_system_info(1)).expect("system info json"),
        );
        let _held = link
            .run_share
            .try_admit(WorkKind::BrowserPage)
            .expect("take sole page permit");

        let (result, ()) = tokio::join!(link.admit_new_page(&context), async {
            tokio::task::yield_now().await;
            trigger_cancel.notify_one();
        });
        let err = result.expect_err("cancelled admit_new_page must error");
        assert_eq!(err.code(), CALL_CANCELLED.name);
        assert_eq!(
            err.details().and_then(|d| d.get("by")),
            Some(&json!("client")),
            "expected CancelledBy::Client, got details: {:?}",
            err.details()
        );
        link.shutdown().await;
    });
}

#[test]
fn await_streaming_cancel_unblocks_full_credit_send() {
    run_with_cancellable_context(
        true,
        |run, context, trigger_cancel, resume_reads| async move {
            let (remote, link, outgoing, _outgoing_rx) = test_link_with_channel(&run, &context, 2);
            let enqueued = link
                .enqueue_call("page.on", json!({}), false, None, true)
                .expect("enqueue_call");
            // Simulate `spawn_writer` having already sent the request and
            // then becoming wedged with a full `outgoing` queue.
            link.calls
                .lock()
                .pending
                .get_mut(&enqueued.id)
                .expect("pending entry")
                .sent = true;
            outgoing
                .try_send(Outbound::Bytes(b"wedge\n".to_vec()))
                .expect("fill outgoing channel");
            // Grant 1 credit so `await_streaming` suspends in `outgoing.send`
            // forwarding `$/credit`.
            context.stream().refund(1);

            let outcome = tokio::time::timeout(Duration::from_secs(10), async {
                let (res, ()) =
                    tokio::join!(link.await_streaming(enqueued, &context, &remote), async {
                        for _ in 0..8 {
                            tokio::task::yield_now().await;
                        }
                        trigger_cancel.notify_one();
                    });
                res
            })
            .await
            .expect("await_streaming must not hang when outgoing is full on cancel");

            let err = outcome.expect_err("wedged streaming cancel must return call_cancelled");
            assert_eq!(err.code(), CALL_CANCELLED.name);
            assert_eq!(
                err.details().and_then(|d| d.get("by")),
                Some(&json!("client"))
            );
            resume_reads.notify_one();
            link.shutdown().await;
        },
    );
}

#[test]
fn await_streaming_cancel_unblocks_stalled_client_forward() {
    run_with_cancellable_context(
        true,
        |run, context, trigger_cancel, resume_reads| async move {
            let (remote, link, _outgoing, _outgoing_rx) =
                test_link_with_channel(&run, &context, 16);
            let enqueued = link
                .enqueue_call("page.on", json!({}), false, None, true)
                .expect("enqueue_call");
            let stream_tx = link
                .calls
                .lock()
                .streams
                .get(&enqueued.id)
                .map(|(_, tx)| tx.clone())
                .expect("stream sender");

            // Feed enough large batches while the Client isn't reading so
            // `forward_event_batch` -> `stream.notify` fills the Client's
            // duplex buffer + 64-line outgoing channel and blocks.
            let payload = "x".repeat(4096);
            let feeder = async move {
                for i in 0..96_u64 {
                    let batch = vec![json!({
                        "event": "page.console",
                        "data": { "text": payload, "seq": i }
                    })];
                    if stream_tx.send(batch).await.is_err() {
                        break;
                    }
                }
            };

            let outcome = tokio::time::timeout(Duration::from_secs(10), async {
                let (res, (), ()) = tokio::join!(
                    link.await_streaming(enqueued, &context, &remote),
                    feeder,
                    async {
                        for _ in 0..32 {
                            tokio::task::yield_now().await;
                        }
                        trigger_cancel.notify_one();
                    }
                );
                res
            })
            .await
            .expect("await_streaming must not hang in forward_event_batch on cancel");

            let err =
                outcome.expect_err("stalled-client streaming cancel must return call_cancelled");
            assert_eq!(err.code(), CALL_CANCELLED.name);
            assert_eq!(
                err.details().and_then(|d| d.get("by")),
                Some(&json!("client"))
            );
            resume_reads.notify_one();
            link.shutdown().await;
        },
    );
}

/// Covers: story:5-109
#[test]
fn host_governor_throttles_new_page_until_open_page_permit_releases() {
    goodfetch_test_support::runtime().block_on(async {
        let host_governor = HostGovernor::new();
        let run_share = host_governor.join(100);
        host_governor.report(&pressure_system_info(1));

        let first = run_share
            .try_admit(WorkKind::BrowserPage)
            .expect("first page admitted at target=1");
        assert!(
            run_share.try_admit(WorkKind::BrowserPage).is_none(),
            "second page must wait while target=1 permit is held"
        );

        let mut waiting = std::pin::pin!(run_share.admit(WorkKind::BrowserPage));
        let immediate = tokio::select! {
            biased;
            _ = &mut waiting => true,
            () = tokio::task::yield_now() => false,
        };
        assert!(!immediate, "second page must stay queued until first drops");

        drop(first);
        let _second = tokio::time::timeout(Duration::from_secs(2), waiting)
            .await
            .expect("second page admitted once first permit released");
    });
}

#[test]
fn replace_known_ids_in_text_is_single_pass_and_handles_dotted_ids() {
    let mut state = RemoteState::default();
    // Equal-length chain that would cascade under sequential replace.
    state
        .remote_pages
        .insert((1, "page-1".to_owned()), PageId("page-2".to_owned()));
    state
        .remote_pages
        .insert((1, "page-2".to_owned()), PageId("page-3".to_owned()));
    state.remote_sessions.insert(
        (1, "run1.session-1".to_owned()),
        SessionId("run1.session-2".to_owned()),
    );
    // Different link must not leak into link 1's scan.
    state
        .remote_pages
        .insert((2, "page-10".to_owned()), PageId("bh-page-99".to_owned()));

    let mut text =
        "Page `page-1` and page-2. Session run1.session-1 kept page-10 intact.".to_owned();
    state.replace_known_ids_in_text(1, &mut text);
    assert_eq!(
        text,
        "Page `page-2` and page-3. Session run1.session-2 kept page-10 intact."
    );
}

#[test]
fn remote_allocators_use_disjoint_bh_prefixes() {
    let mut state = RemoteState::default();
    assert_eq!(state.alloc_page_id().0, "bh-page-1");
    assert_eq!(state.alloc_route_id(), "bh-route-1");
    assert_eq!(state.alloc_dialog_id(), "bh-dialog-1");
    assert_eq!(state.alloc_cdp_session_id(), "bh-cdp-session-1");
    assert_eq!(state.alloc_lend_id(), "bh-cdp-endpoint-1");
}

#[test]
fn translate_outbound_is_scoped_to_link_id() {
    run_with_context(|run, context| async move {
        let (remote, link) = test_link(HostKind::Hosted, &run, &context);
        let mut page = json!({ "page_id": "page-1" });
        remote.translate_event_data(&link, &mut page);
        let mut params = json!({"page_id": page["page_id"], "locator": page});
        let mut other = params.clone();

        remote
            .lock_state()
            .translate_outbound(link.link_id, &mut params);
        remote
            .lock_state()
            .translate_outbound(link.link_id + 1, &mut other);

        assert_eq!(params["page_id"], "page-1");
        assert_eq!(other["page_id"], "bh-page-1");
        assert_eq!(params["locator"]["page_id"], "page-1");
        assert_eq!(other["locator"]["page_id"], "bh-page-1");
        link.shutdown().await;
    });
}

#[test]
fn a_remote_session_keeps_its_local_position_when_the_host_repeats_it() {
    run_with_context(|run, context| async move {
        let (remote, link) = test_link(HostKind::Hosted, &run, &context);
        let mut opened = json!({"session_id": "elsewhere.session-19"});
        let mut repeated = opened.clone();
        let first = remote
            .register_and_translate_opened(&mut opened, &link, PageOpening::Program)
            .await;

        let again = remote
            .register_and_translate_opened(&mut repeated, &link, PageOpening::Program)
            .await;

        assert_eq!(first.0, Some(1));
        assert_eq!(again.0, None);
        assert_eq!(opened["session_id"], "bh-unit-run.session-1");
        assert_eq!(repeated, opened);
        link.shutdown().await;
    });
}

fn lend_result(remote: &RemoteSessions, link: &Arc<BrowserHostLink>, mut result: Value) -> Value {
    remote.record_forwarded_result(
        &PAGE_LEND,
        &RouteKey::Page(PageId("bh-page-1".to_owned())),
        link,
        false,
        None,
        &mut result,
    );
    result
}

#[test]
fn only_the_protocol_lending_handle_routes_and_translates_a_close() {
    use goodfetch_protocol::page::lend::{
        CdpEndpointCloseParams, CdpEndpointId, CdpEndpointOpened,
    };

    run_with_context(|run, context| async move {
        let (remote, link) = test_link(HostKind::Hosted, &run, &context);
        let opened = serde_json::to_value(CdpEndpointOpened {
            cdp_endpoint_id: CdpEndpointId("lend-7".to_owned()),
            url: "ws://localhost/devtools/browser/lend-7".to_owned(),
            headers: BTreeMap::new(),
        })
        .unwrap();
        let endpoint: CdpEndpointOpened =
            serde_json::from_value(lend_result(&remote, &link, opened)).unwrap();
        assert_eq!(endpoint.cdp_endpoint_id.0, "bh-cdp-endpoint-1");
        let mut params = serde_json::to_value(CdpEndpointCloseParams {
            cdp_endpoint_id: endpoint.cdp_endpoint_id,
        })
        .unwrap();
        let key = RouteKey::extract(&params).expect("a lending handle");
        assert!(remote.lock_state().matches(&key));
        let alias = json!({"endpoint_id": "bh-cdp-endpoint-1"});
        params["endpoint_id"] = alias["endpoint_id"].clone();

        remote
            .lock_state()
            .translate_outbound(link.link_id, &mut params);

        assert_eq!(params["cdp_endpoint_id"], "lend-7");
        assert_eq!(params["endpoint_id"], "bh-cdp-endpoint-1");
        assert!(RouteKey::extract(&alias).is_none());
        link.shutdown().await;
    });
}

#[test]
fn a_lend_result_without_the_wire_handle_cannot_mint_a_lending_id() {
    run_with_context(|run, context| async move {
        let (remote, link) = test_link(HostKind::Hosted, &run, &context);
        let trace = r#"{"cdp_endpoint_id":"lend-7"}"#;

        let result = lend_result(&remote, &link, json!({"endpoint_id": "lend-7"}));

        assert_eq!(result, json!({"endpoint_id": "lend-7"}));
        assert_eq!(remote.translate_trace_line(link.link_id, trace), trace);
        link.shutdown().await;
    });
}

#[test]
fn a_late_trace_translates_a_closed_lending_handle_only_for_its_link() {
    run_with_context(|run, context| async move {
        let (remote, link) = test_link(HostKind::Hosted, &run, &context);
        let opened = lend_result(&remote, &link, json!({"cdp_endpoint_id": "lend-7"}));
        let key = RouteKey::extract(&opened).expect("a lending handle");
        remote.record_forwarded_result(
            &CDP_ENDPOINT_CLOSE,
            &key,
            &link,
            false,
            None,
            &mut json!({}),
        );
        assert!(!remote.lock_state().matches(&key));
        let trace = "{\"cdp_endpoint_id\":\"lend-7\",\"endpoint_id\":\"lend-7\"}\n";

        let translated = remote.translate_trace_line(link.link_id, trace);

        assert!(translated.ends_with('\n'));
        assert_eq!(
            serde_json::from_str::<Value>(&translated).unwrap(),
            json!({"cdp_endpoint_id": "bh-cdp-endpoint-1", "endpoint_id": "lend-7"})
        );
        assert_eq!(remote.translate_trace_line(link.link_id + 1, trace), trace);
        link.shutdown().await;
    });
}

#[test]
fn start_remote_run_forwards_recipe_tag_only_for_recipe_runs() {
    run_with_context(|_run, context| async move {
        let recipe_tags = Tags::parse(["goodfetch.recipe:unit-test"]).expect("recipe tag");
        let recipe_run = start_unit_test_run_with_tags(&context, "bh-recipe-run", recipe_tags)
            .await
            .expect("start recipe run");
        let (_remote, recipe_link, peer) =
            test_link_with_in_memory_peer(HostKind::Hosted, &recipe_run, &context).await;
        let req = capture_remote_run_start(&recipe_link, peer).await;
        assert_eq!(req["method"], json!(RUN_START.name));
        assert_eq!(
            req["params"]["tags"],
            json!(["goodfetch.recipe:browser-host"])
        );
        recipe_link.shutdown().await;
        recipe_run.end.end(Ending::Finished(Vec::new())).await;

        // Control: non-recipe run omits tags.
        let plain_run = start_unit_test_run_with_tags(&context, "bh-plain-run", Tags::default())
            .await
            .expect("start plain run");
        let (_remote, plain_link, plain_peer) =
            test_link_with_in_memory_peer(HostKind::Hosted, &plain_run, &context).await;
        let plain_req = capture_remote_run_start(&plain_link, plain_peer).await;
        assert!(
            plain_req["params"].get("tags").is_none(),
            "plain run must omit recipe tags: {plain_req}"
        );
        plain_link.shutdown().await;
        plain_run.end.end(Ending::Finished(Vec::new())).await;
    });
}

#[test]
fn guard_refuses_file_goto_for_recipe_model_and_cloud_gateway_without_sending() {
    let version = goodfetch_protocol::catalog::PROTOCOL_VERSION.to_string();
    // 1) Recipe run on local SDK surface.
    assert_guard_refuses_file_goto_without_wire_send(
        json!({
            "protocol_version": version,
            "surface": "rust",
            "needs": "collie",
            "product_version": "1.4.0",
        }),
        Tags::parse(["goodfetch.recipe:unit-test"]).expect("recipe tag"),
        "recipe",
    );
    // 2) Model client (MCP surface).
    assert_guard_refuses_file_goto_without_wire_send(
        json!({
            "protocol_version": version,
            "surface": "mcp",
            "needs": "collie",
            "product_version": "1.4.0",
        }),
        Tags::default(),
        "model",
    );
    // 3) Cloud gateway (shared host).
    assert_guard_refuses_file_goto_without_wire_send(
        json!({
            "protocol_version": version,
            "surface": "cloud",
            "client_surface": "sdk_python",
            "needs": "collie",
            "product_version": "1.4.0",
        }),
        Tags::default(),
        "cloud_gateway",
    );
    // 4) Plain local SDK run targeting any remote Browser host (including LowerMinor hosts).
    assert_guard_refuses_file_goto_without_wire_send(
        json!({
            "protocol_version": version,
            "surface": "rust",
            "needs": "collie",
            "product_version": "1.4.0",
        }),
        Tags::default(),
        "plain_local_sdk",
    );
}

#[test]
fn guard_forwards_non_streaming_session_on_without_requiring_call_stream() {
    use goodfetch_engine::{Handler, transport};
    use goodfetch_protocol::catalog::Operation;
    use goodfetch_protocol::page::session_pages::SESSION_ON;
    use goodfetch_test_support::TestEnv;
    use serde_json::Map;

    static SETUP_OP: Operation = Operation {
        name: "test.bh_session_on_setup",
        description: "Registers a remote session on RemoteSessions for session.on guard testing.",
        cancellable: false,
        ..RUN_START
    };

    let env = TestEnv::new();
    let remote = Arc::new(RemoteSessions::default());
    let remote_for_setup = Arc::clone(&remote);
    let peer_holder: PeerSlot = Arc::new(crate::sync::Mutex::new(None));
    let peer_for_setup = Arc::clone(&peer_holder);
    let run_end_holder: RunEndSlot = Arc::new(crate::sync::Mutex::new(None));
    let run_end_for_setup = Arc::clone(&run_end_holder);

    let setup_handler = Handler::new(&SETUP_OP, move |_params: Value, context| {
        let remote = Arc::clone(&remote_for_setup);
        let peer_holder = Arc::clone(&peer_for_setup);
        let run_end_holder = Arc::clone(&run_end_for_setup);
        async move {
            let run = start_unit_test_run(&context).await?;
            let link = BrowserHostLink::construct(
                1,
                HostKind::Hosted,
                &run,
                Map::new(),
                context.events().clone(),
                context.engine().clone(),
                Arc::downgrade(&remote),
                None,
            );
            let (peer_conn, link_conn) = in_memory_pair().await;
            link.attach_connection(link_conn, Arc::clone(&remote));
            remote.lock_state().sessions.insert(
                SessionId("bh-session-1".to_owned()),
                (Arc::clone(&link), SessionId("remote-session-1".to_owned())),
            );
            *peer_holder.lock() = Some((link, peer_conn));
            *run_end_holder.lock() = Some(run.end);
            Ok(json!({}))
        }
    });
    // `SESSION_ON` has `OperationKind::Event` but is NOT `.streaming()` (it publishes
    // via `context.events()`), so `context.try_stream()` is `None`.
    let dummy_session_on =
        Handler::new::<Value, Value, _, _>(&SESSION_ON, |_params, _context| async {
            panic!("guard must forward remote session.on without falling through")
        });
    let guard = remote.guard();
    let engine = unit_test_engine(
        goodfetch_engine::Contribution::new("test")
            .with_handler(setup_handler)
            .with_handler(dummy_session_on)
            .guarded_settling_cancellation(&guard),
    );

    goodfetch_test_support::runtime().block_on(async {
        let deps = unit_test_deps(&env);
        let (network, dialer) = transport::in_memory();
        let client_fut = async move {
            let (reader, mut writer) = dialer.connect().await.unwrap().split();
            let mut lines = BufReader::new(reader).lines();
            let send = async |writer: &mut transport::ConnectionWriter, msg: Value| {
                let mut bytes = serde_json::to_vec(&msg).unwrap();
                bytes.push(b'\n');
                writer.write_all(&bytes).await.unwrap();
                writer.flush().await.unwrap();
            };

            send(
                &mut writer,
                json!({
                    "jsonrpc": "2.0",
                    "id": 0,
                    "method": "hello",
                    "params": {
                        "protocol_version": goodfetch_protocol::catalog::PROTOCOL_VERSION.to_string(),
                        "surface": "rust",
                        "needs": "collie",
                        "product_version": "1.4.0",
                    }
                }),
            )
            .await;
            let hello: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert!(hello.get("result").is_some(), "hello={hello}");

            send(
                &mut writer,
                json!({ "jsonrpc": "2.0", "id": 1, "method": SETUP_OP.name, "params": {} }),
            )
            .await;
            let setup: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert!(setup.get("result").is_some(), "setup={setup}");

            let (link, peer_conn) = peer_holder.lock().take().expect("peer");
            let (peer_reader, mut peer_writer) = peer_conn.split();
            let mut peer_lines = BufReader::new(peer_reader).lines();

            send(
                &mut writer,
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": SESSION_ON.name,
                    "params": { "session_id": "bh-session-1", "event": "session.page" }
                }),
            )
            .await;

            // Peer must receive the forwarded non-streaming `session.on` with translated session_id.
            let peer_line = tokio::time::timeout(Duration::from_secs(2), peer_lines.next_line())
                .await
                .expect("peer must receive forwarded session.on without client panic")
                .expect("peer read")
                .expect("peer line");
            let forwarded: Value = serde_json::from_str(&peer_line).unwrap();
            assert_eq!(forwarded["method"], json!(SESSION_ON.name));
            assert_eq!(forwarded["params"]["session_id"], json!("remote-session-1"));

            let mut peer_reply = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": forwarded["id"],
                "result": {}
            }))
            .unwrap();
            peer_reply.push(b'\n');
            peer_writer.write_all(&peer_reply).await.unwrap();
            peer_writer.flush().await.unwrap();

            let reply_line = tokio::time::timeout(Duration::from_secs(2), lines.next_line())
                .await
                .expect("client must receive session.on reply")
                .expect("client read")
                .expect("client line");
            let reply: Value = serde_json::from_str(&reply_line).unwrap();
            assert_eq!(reply["id"], json!(2));
            assert_eq!(reply["result"], json!({}), "session.on reply={reply}");

            link.shutdown().await;
            if let Some(run_end) = run_end_holder.lock().take() {
                run_end.end(Ending::Finished(Vec::new())).await;
            }
            writer.shutdown().await.unwrap();
        };

        let (served, ()) = tokio::join!(
            engine.run_attached(transport::Network::InMemory(network), deps),
            client_fut
        );
        served.unwrap();
    });
}
